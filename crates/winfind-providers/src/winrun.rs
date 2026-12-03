//! Modo `Win+R` nativo do `winfind`.
//!
//! Cobre o comportamento esperado da caixa "Executar" do Windows, sem executar nada por
//! conta própria — apenas emite [`SearchItem`]s com a [`Action`] correta para a camada de
//! UI/App:
//!
//! - **Caminhos diretos:** `C:\`, `D:\winfind`, `\\servidor\pasta`, `%APPDATA%`, `~`.
//! - **URLs/URIs:** `https://...`, `www.exemplo.com`, `mailto:...`, `ms-settings:...`.
//! - **Applets e comandos:** `services.msc`, `ncpa.cpl`, `cmd`, `ping 8.8.8.8`, ...
//! - **Prefixo `>`:** executa o texto no shell configurado (mantendo a janela aberta).
//! - **`Tab`:** `WinRunProvider::autocomplete_path` completa caminhos no disco.
//!
//! Nenhum caminho deste módulo usa `unsafe`.

use std::path::{Path, PathBuf};

use winfind_core::{
    Action, BuiltinIcon, CancelToken, IconKey, ItemKind, ParsedQuery, Provider, QueryMode,
    SearchItem, fold_str,
};

/// Pontuação de um caminho direto que existe no disco (vence qualquer outro item).
const PATH_EXACT_SCORE: i64 = 2600;
/// Pontuação do primeiro filho listado ao completar uma pasta existente.
const CHILD_BASE_SCORE: i64 = 2500;
/// Passo de pontuação entre filhos consecutivos.
const CHILD_STEP: i64 = 10;
/// Máximo de filhos sugeridos ao completar uma pasta.
const MAX_CHILDREN: usize = 8;
/// Pontuação de uma URL/URI reconhecida.
const URL_SCORE: i64 = 2200;
/// Pontuação de um executável/applet cujo token casa exatamente com a consulta.
const COMMAND_EXACT_SCORE: i64 = 1800;
/// Pontuação de um executável/applet reconhecido sem match exato.
const COMMAND_SCORE: i64 = 1200;
/// Bônus somado a [`ItemKind::type_boost`] para o comando livre do modo `>`.
const TERMINAL_BONUS: i64 = 1000;

/// Extensões consideradas ao procurar um token executável no `PATH`/`System32`.
const EXECUTABLE_EXTENSIONS: [&str; 6] = ["exe", "com", "cmd", "bat", "msc", "cpl"];

/// Esquemas de URI aceitos diretamente na busca unificada.
const URL_SCHEMES: [&str; 4] = ["https://", "http://", "mailto:", "ms-settings:"];

#[derive(Default)]
pub struct WinRunProvider;

impl WinRunProvider {
    pub fn new() -> Self {
        Self
    }

    /// Tenta autocompletar o caminho digitado ou `%VAR%` ao pressionar `Tab`.
    ///
    /// Suporta:
    /// - `%PREFIX` -> completa nomes de variáveis de ambiente (`%APPDATA%\`).
    /// - Caminhos terminados em `\` (`C:\`, `%APPDATA%\`) -> sugere o primeiro filho.
    /// - Caminhos entre aspas (`"C:\Prog`) e barras `/` normalizadas para `\`.
    /// - Ignora caminhos UNC (`\\servidor\...`) para nunca bloquear a UI thread em rede offline.
    pub fn autocomplete_path(raw: &str) -> Option<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return None;
        }
        let quoted = trimmed.starts_with('"');
        let inner = trimmed.trim_matches('"');
        if inner.is_empty() {
            return None;
        }

        // Autocompletar `%VAR%` quando há um `%` aberto no final sem separador de pasta após ele.
        if let Some(completed_var) = autocomplete_env_var(inner) {
            return Some(if quoted {
                format!("\"{completed_var}\"")
            } else {
                completed_var
            });
        }

        let expanded = normalize_drive(&expand_env_vars(inner)).replace('/', "\\");
        if !is_windows_path(&expanded) || expanded.starts_with(r"\\") {
            return None;
        }

        let (dir, prefix) = split_dir_prefix(&expanded)?;
        let (path, is_dir) = list_entries(Path::new(&dir), &prefix, 1, &CancelToken::never())
            .into_iter()
            .next()?;
        let name = path.file_name()?.to_string_lossy().into_owned();

        let mut result = dir.replace('/', "\\");
        if !result.ends_with('\\') {
            result.push('\\');
        }
        result.push_str(&name);
        if is_dir {
            result.push('\\');
        }
        Some(if quoted {
            format!("\"{result}\"")
        } else {
            result
        })
    }

    /// Emite os itens do modo unificado (caminho, URL e comando), já ordenados.
    fn search_unified(&self, q: &ParsedQuery, cancel: &CancelToken, out: &mut Vec<SearchItem>) {
        let raw = q.text.trim();
        if raw.is_empty() || cancel.is_cancelled() {
            return;
        }
        let start = out.len();

        let unquoted_whole = strip_matching_quotes(raw);
        let expanded_whole = normalize_drive(&expand_env_vars(unquoted_whole));
        let emitted_direct_path = if is_windows_path(&expanded_whole) && !cancel.is_cancelled() {
            let before = out.len();
            emit_path_items(&expanded_whole, None, cancel, out);
            out.len() > before
        } else {
            false
        };

        // Suporte a caminho executável com argumentos (ex.: `C:\Windows\System32\notepad.exe C:\a.txt`
        // ou `"C:\Meus Programas\tool.exe" --flag`).
        if !emitted_direct_path && !cancel.is_cancelled() {
            let (head, args) = split_command_line(raw);
            if !args.is_empty() {
                let expanded_head = normalize_drive(&expand_env_vars(head));
                if is_windows_path(&expanded_head) && Path::new(&expanded_head).is_file() {
                    emit_path_items(&expanded_head, Some(args), cancel, out);
                }
            }
        }

        if cancel.is_cancelled() {
            return;
        }
        if let Some(url) = normalize_url(raw) {
            out.push(url_item(&url, raw));
        }

        if cancel.is_cancelled() {
            return;
        }
        emit_command_item(q, raw, cancel, out);

        out[start..].sort_by_key(|item| std::cmp::Reverse(item.score));
    }
}

impl Provider for WinRunProvider {
    fn name(&self) -> &str {
        "winrun"
    }

    fn search(&self, q: &ParsedQuery, cancel: &CancelToken, out: &mut Vec<SearchItem>) {
        match q.mode {
            QueryMode::Terminal => emit_terminal_item(q, cancel, out),
            QueryMode::Unified => self.search_unified(q, cancel, out),
            // `:`, `/` e `=` pertencem a outros provedores.
            QueryMode::System | QueryMode::Folders | QueryMode::Calculator => {}
        }
    }
}

// --- Expansão de ambiente ---------------------------------------------------------

/// Expande `%VAR%` e um `~` inicial (`~`, `~\pasta`, `~/pasta`) usando o ambiente atual.
///
/// Variáveis inexistentes são mantidas literalmente (`%NAO_EXISTE%`), evitando que um
/// caminho malformado vire algo inesperado.
pub fn expand_env_vars(input: &str) -> String {
    expand_percent_vars(&expand_tilde(input))
}

/// Substitui um `~` inicial por `USERPROFILE` quando o ambiente oferece essa variável.
fn expand_tilde(input: &str) -> String {
    let Some(rest) = input.strip_prefix('~') else {
        return input.to_string();
    };
    if !(rest.is_empty() || rest.starts_with('\\') || rest.starts_with('/')) {
        return input.to_string();
    }
    let Ok(home) = std::env::var("USERPROFILE") else {
        return input.to_string();
    };

    let mut out = home;
    let rest = rest.trim_start_matches(['\\', '/']);
    if !rest.is_empty() {
        if !out.ends_with('\\') && !out.ends_with('/') {
            out.push('\\');
        }
        out.push_str(rest);
    }
    out
}

/// Completa prefixos de variáveis de ambiente (`%APP` -> `%APPDATA%\`).
fn autocomplete_env_var(input: &str) -> Option<String> {
    let last_pct = input.rfind('%')?;
    // Só completa se o número de `%` for ímpar (existe um `%` aberto) e não houver separador após ele.
    if input
        .bytes()
        .filter(|&b| b == b'%')
        .count()
        .is_multiple_of(2)
    {
        return None;
    }
    let after = &input[last_pct + 1..];
    if after.is_empty() || after.contains(['\\', '/', ' ']) {
        return None;
    }
    let prefix_upper = after.to_ascii_uppercase();
    let mut matches: Vec<(String, String)> = std::env::vars()
        .filter(|(k, _)| k.to_ascii_uppercase().starts_with(&prefix_upper))
        .collect();
    matches.sort_by_key(|a| a.0.to_ascii_uppercase());
    let (var_name, var_val) = matches.into_iter().next()?;
    let mut out = String::with_capacity(last_pct + var_name.len() + 3);
    out.push_str(&input[..last_pct]);
    out.push('%');
    out.push_str(&var_name);
    out.push('%');
    let normalized_val = normalize_drive(&var_val);
    if Path::new(&normalized_val).is_dir() {
        out.push('\\');
    }
    Some(out)
}

/// Remove um par externo de aspas (`"D:\winfind\README.md"` -> `D:\winfind\README.md`).
fn strip_matching_quotes(raw: &str) -> &str {
    if raw.len() >= 2 && raw.starts_with('"') && raw.ends_with('"') {
        let inner = &raw[1..raw.len() - 1];
        if !inner.contains('"') {
            return inner;
        }
    }
    raw
}

/// Separa a linha de comando em `(executável_ou_caminho_sem_aspas, argumentos)` respeitando aspas.
fn split_command_line(raw: &str) -> (&str, &str) {
    let trimmed = raw.trim();
    if let Some(after_quote) = trimmed.strip_prefix('"') {
        if let Some(close) = after_quote.find('"') {
            let head = &after_quote[..close];
            let rest = after_quote[close + 1..].trim();
            return (head, rest);
        }
        return (after_quote, "");
    }
    match trimmed.split_once(char::is_whitespace) {
        Some((head, rest)) => (head, rest.trim()),
        None => (trimmed, ""),
    }
}

/// Substitui todas as ocorrências de `%VAR%` presentes em `input`.
/// Um `%` isolado anterior (ex.: `"100% %USERPROFILE%"`) não impede a expansão do `%VAR%` seguinte.
fn expand_percent_vars(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;

    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let Some(end) = after.find('%') else {
            // `%` solto no fim: mantém o restante intacto.
            out.push('%');
            out.push_str(after);
            return out;
        };

        let name = &after[..end];
        if name.is_empty() {
            out.push_str("%%");
            rest = &after[end + 1..];
        } else if let Ok(value) = std::env::var(name) {
            out.push_str(&value);
            rest = &after[end + 1..];
        } else {
            // Não consumimos o segundo `%` para que `"100% %USERPROFILE%"` ainda expanda `%USERPROFILE%`.
            out.push('%');
            rest = after;
        }
    }

    out.push_str(rest);
    out
}

// --- Caminhos ---------------------------------------------------------------------

/// Verdadeiro para `X:\...`, `X:/...` ou caminhos UNC (`\\servidor\...`).
fn is_windows_path(path: &str) -> bool {
    if path.starts_with(r"\\") {
        return true;
    }
    let bytes = path.as_bytes();
    bytes.len() >= 3
        && bytes[0].is_ascii_alphabetic()
        && bytes[1] == b':'
        && matches!(bytes[2], b'\\' | b'/')
}

/// Normaliza `C:` (sem separador) para `C:\`, como o próprio `Win+R` faz.
fn normalize_drive(path: &str) -> String {
    let bytes = path.as_bytes();
    if bytes.len() == 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        let mut out = path.to_string();
        out.push('\\');
        return out;
    }
    path.to_string()
}

/// Separa `(diretório_com_separador, prefixo_do_nome)` no último `\` ou `/`.
fn split_dir_prefix(path: &str) -> Option<(String, String)> {
    let index = path.rfind(['\\', '/'])?;
    let dir = &path[..=index];
    let prefix = &path[index + 1..];
    if dir.is_empty() {
        return None;
    }
    Some((dir.to_string(), prefix.to_string()))
}

/// Rótulos `(título, subtítulo)` de um caminho existente.
fn path_labels(path: &Path, is_dir: bool) -> (String, String) {
    let title = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.is_empty())
        .unwrap_or_else(|| path.display().to_string());

    let kind = if is_dir { "Pasta" } else { "Arquivo" };
    let subtitle = match path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => {
            format!("{kind} · {}", parent.display())
        }
        _ => kind.to_string(),
    };

    (title, subtitle)
}

/// Identificador estável para um caminho (independente de caixa, acentos e barra final).
fn path_id(path: &str) -> String {
    let replaced = path.replace('/', "\\");
    let trimmed = replaced.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        fold_str(&format!("{trimmed}\\"))
    } else {
        fold_str(trimmed)
    }
}

/// Lista até `limit` entradas de `dir` cujo nome começa com `prefix`
/// (case-insensitive), com diretórios primeiro e ordem alfabética.
fn list_entries(
    dir: &Path,
    prefix: &str,
    limit: usize,
    cancel: &CancelToken,
) -> Vec<(PathBuf, bool)> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };

    let prefix_lower = prefix.to_lowercase();
    let mut dirs: Vec<(String, PathBuf, bool)> = Vec::new();
    let mut files: Vec<(String, PathBuf, bool)> = Vec::new();

    for (idx, entry) in entries.flatten().enumerate() {
        if (idx & 63) == 0 && cancel.is_cancelled() {
            return Vec::new();
        }
        let name = entry.file_name().to_string_lossy().into_owned();
        if !name.to_lowercase().starts_with(&prefix_lower) {
            continue;
        }
        let path = entry.path();
        // `file_type().is_dir()` retorna `false` para junctions/symlinks de pasta no Windows;
        // nesses casos `ft.is_file()` também é `false`, então checamos `path.is_dir()`.
        let is_dir = entry
            .file_type()
            .map(|t| t.is_dir() || (!t.is_file() && path.is_dir()))
            .unwrap_or_else(|_| path.is_dir());
        if is_dir {
            dirs.push((name, path, true));
        } else {
            files.push((name, path, false));
        }
    }

    let by_name = |a: &(String, PathBuf, bool), b: &(String, PathBuf, bool)| {
        a.0.to_lowercase().cmp(&b.0.to_lowercase())
    };
    dirs.sort_by(by_name);
    files.sort_by(by_name);

    let mut result: Vec<(PathBuf, bool)> = Vec::with_capacity(limit);
    for (_, path, is_dir) in dirs.into_iter().chain(files) {
        if result.len() >= limit {
            break;
        }
        result.push((path, is_dir));
    }
    result
}

/// Emite o item do caminho direto e, quando aplicável, até [`MAX_CHILDREN`] filhos.
fn emit_path_items(
    expanded: &str,
    args: Option<&str>,
    cancel: &CancelToken,
    out: &mut Vec<SearchItem>,
) {
    let path = PathBuf::from(expanded);
    let trailing_sep = expanded.ends_with('\\') || expanded.ends_with('/');

    if let Ok(metadata) = std::fs::metadata(&path) {
        let is_dir = metadata.is_dir();
        let (title, base_subtitle) = path_labels(&path, is_dir);
        let subtitle = match args {
            Some(a) => format!("{base_subtitle} · args: {a}"),
            None => base_subtitle,
        };
        let id = match args {
            Some(a) => format!("winrun:path:{}|{}", path_id(expanded), fold_str(a)),
            None => format!("winrun:path:{}", path_id(expanded)),
        };
        out.push(SearchItem {
            id,
            title,
            subtitle,
            kind: if is_dir {
                ItemKind::Folder
            } else {
                ItemKind::File
            },
            score: PATH_EXACT_SCORE,
            match_positions: Vec::new(),
            action: Action::OpenPath {
                path: path.clone(),
                args: args.map(str::to_string),
                working_dir: None,
            },
            icon_key: IconKey::for_path(&path, is_dir),
        });

        if args.is_none()
            && is_dir
            && trailing_sep
            && !cancel.is_cancelled()
            && let Some((dir, _)) = split_dir_prefix(expanded)
        {
            push_children(Path::new(&dir), "", cancel, out);
        }
        return;
    }

    // Caminho ainda incompleto: completa pelo diretório pai, mas só sem separador final nem args.
    if trailing_sep || args.is_some() {
        return;
    }
    let Some((dir, prefix)) = split_dir_prefix(expanded) else {
        return;
    };
    if prefix.is_empty() {
        return;
    }
    let dir_path = Path::new(&dir);
    if dir_path.is_dir() {
        push_children(dir_path, &prefix, cancel, out);
    }
}

/// Emite os filhos de `dir` que começam com `prefix`.
fn push_children(dir: &Path, prefix: &str, cancel: &CancelToken, out: &mut Vec<SearchItem>) {
    for (index, (path, is_dir)) in list_entries(dir, prefix, MAX_CHILDREN, cancel)
        .into_iter()
        .enumerate()
    {
        if cancel.is_cancelled() {
            return;
        }
        let (title, _) = path_labels(&path, is_dir);
        out.push(SearchItem {
            id: format!("winrun:sub:{}", path_id(&path.to_string_lossy())),
            title,
            subtitle: path.display().to_string(),
            kind: if is_dir {
                ItemKind::Folder
            } else {
                ItemKind::File
            },
            score: CHILD_BASE_SCORE - index as i64 * CHILD_STEP,
            match_positions: Vec::new(),
            action: Action::OpenPath {
                path: path.clone(),
                args: None,
                working_dir: None,
            },
            icon_key: IconKey::for_path(&path, is_dir),
        });
    }
}

// --- URLs -------------------------------------------------------------------------

/// Reconhece e normaliza uma URL/URI digitada (`www.exemplo.com` vira `https://...`),
/// rejeitando esquemas vazios (`"https://"`, `"mailto:"`, `"ms-:"`, `"www.."`).
fn normalize_url(text: &str) -> Option<String> {
    let text = text.trim();
    if text.is_empty() || text.chars().any(char::is_whitespace) {
        return None;
    }

    let lower = text.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("www.") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or("");
        let valid_host = !host.is_empty()
            && host.contains('.')
            && !host.starts_with('.')
            && !host.ends_with('.')
            && !host.contains("..")
            && host.split('.').all(|lbl| !lbl.is_empty());
        return valid_host.then(|| format!("https://{text}"));
    }
    for scheme in URL_SCHEMES {
        if let Some(rest) = lower.strip_prefix(scheme) {
            let valid = match scheme {
                "https://" | "http://" => {
                    let host = rest.split(['/', '?', '#']).next().unwrap_or("");
                    !host.is_empty() && host.chars().any(|c| c.is_ascii_alphanumeric())
                }
                "mailto:" => {
                    let (local, domain) = rest.split_once('@').unwrap_or(("", ""));
                    !local.is_empty() && !domain.is_empty() && domain.contains('.')
                }
                "ms-settings:" => true, // `ms-settings:` abre a tela inicial das Configurações do Win11
                _ => !rest.is_empty(),
            };
            return valid.then(|| text.to_string());
        }
    }
    // Outros manipuladores `ms-*:`, ex.: `ms-windows-store:...` (rejeita `ms-:`).
    if let Some(after_ms) = lower.strip_prefix("ms-")
        && let Some((scheme_suffix, _)) = after_ms.split_once(':')
        && !scheme_suffix.is_empty()
        && scheme_suffix
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '+' | '.'))
    {
        return Some(text.to_string());
    }
    None
}

/// Item de URL/URI reconhecida.
fn url_item(url: &str, raw: &str) -> SearchItem {
    SearchItem {
        id: format!("winrun:url:{}", fold_str(raw)),
        title: raw.to_string(),
        subtitle: "Abrir no aplicativo padrão".to_string(),
        kind: ItemKind::Url,
        score: URL_SCORE,
        match_positions: Vec::new(),
        action: Action::OpenUrl(url.to_string()),
        icon_key: IconKey::Builtin(BuiltinIcon::Url),
    }
}

// --- Comandos e applets -----------------------------------------------------------

/// Diretórios onde um token executável é procurado: `PATH` do usuário primeiro (precedência
/// padrão do Windows para `curl`, `ssh`, `python`, `tar`), depois fallback em `System32`.
fn search_dirs() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    let mut seen = std::collections::HashSet::new();

    let mut push_unique = |dir: PathBuf| {
        if dir.as_os_str().is_empty() {
            return;
        }
        let key = path_id(&dir.to_string_lossy());
        if seen.insert(key) {
            dirs.push(dir);
        }
    };

    if let Some(path) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path) {
            push_unique(dir);
        }
    }

    let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".to_string());
    let system32 = Path::new(&system_root).join("System32");
    push_unique(system32.clone());
    push_unique(system32.join("Wbem"));
    push_unique(system32.join("WindowsPowerShell").join("v1.0"));
    dirs
}

fn has_executable_extension(token: &str) -> bool {
    Path::new(token)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            EXECUTABLE_EXTENSIONS
                .iter()
                .any(|allowed| ext.eq_ignore_ascii_case(allowed))
        })
}

/// Localiza um token como `.exe/.cmd/.bat/.com/.msc/.cpl` nos diretórios fornecidos,
/// rejeitando extensões não-executáveis (`kernel32.dll`, `desktop.ini`) e aceitando nomes
/// com ponto (`python3.12` -> `python3.12.exe`).
fn resolve_executable_in_dirs(
    token: &str,
    dirs: &[PathBuf],
    cancel: &CancelToken,
) -> Option<PathBuf> {
    let explicit_exec_ext = has_executable_extension(token);

    for dir in dirs {
        if cancel.is_cancelled() {
            return None;
        }
        if explicit_exec_ext {
            let candidate = dir.join(token);
            if candidate.is_file() {
                return Some(candidate);
            }
            continue;
        }
        for extension in EXECUTABLE_EXTENSIONS {
            if cancel.is_cancelled() {
                return None;
            }
            let candidate = dir.join(format!("{token}.{extension}"));
            if candidate.is_file() {
                return Some(candidate);
            }
        }
    }
    None
}

fn resolve_executable(token: &str, cancel: &CancelToken) -> Option<PathBuf> {
    let dirs = search_dirs();
    resolve_executable_in_dirs(token, &dirs, cancel)
}

/// Verdadeiro para applets de painel de controle (`.msc`, `.cpl`).
fn is_applet_path(path: &Path) -> bool {
    path.extension()
        .and_then(|extension| extension.to_str())
        .is_some_and(|extension| {
            extension.eq_ignore_ascii_case("msc") || extension.eq_ignore_ascii_case("cpl")
        })
}

/// Emite o item de executável/applet quando o primeiro token da consulta é resolvido.
fn emit_command_item(q: &ParsedQuery, raw: &str, cancel: &CancelToken, out: &mut Vec<SearchItem>) {
    if cancel.is_cancelled() {
        return;
    }

    let (token, args) = split_command_line(raw);
    if token.is_empty() || token.contains(['\\', '/', ':', '%', '~']) || is_windows_path(token) {
        return;
    }

    let Some(path) = resolve_executable(token, cancel) else {
        return;
    };

    let applet = is_applet_path(&path);
    let subtitle = if applet {
        format!("Applet do Windows · {}", path.display())
    } else {
        format!("Comando · {}", path.display())
    };
    let exact = q.folded == fold_str(token);
    let icon_key = match path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("exe" | "msc" | "cpl") => IconKey::Path(path.clone()),
        _ => IconKey::Builtin(BuiltinIcon::Terminal),
    };

    out.push(SearchItem {
        id: format!("winrun:cmd:{}", fold_str(raw)),
        title: raw.to_string(),
        subtitle,
        kind: ItemKind::Command,
        score: if exact {
            COMMAND_EXACT_SCORE
        } else {
            COMMAND_SCORE
        },
        match_positions: Vec::new(),
        action: Action::OpenPath {
            path,
            args: (!args.is_empty()).then(|| args.to_string()),
            working_dir: None,
        },
        icon_key,
    });
}

// --- Modo terminal ----------------------------------------------------------------

/// Emite o item do prefixo `>` (comando no shell configurado, janela mantida aberta).
fn emit_terminal_item(q: &ParsedQuery, cancel: &CancelToken, out: &mut Vec<SearchItem>) {
    if q.text.is_empty() || cancel.is_cancelled() {
        return;
    }

    out.push(SearchItem {
        id: format!("run:term:{}", q.folded),
        title: format!("Executar no terminal: {}", q.text),
        subtitle: "Enter abre no shell configurado · Ctrl+Shift+Enter como Admin".to_string(),
        kind: ItemKind::Command,
        score: ItemKind::Command.type_boost() + TERMINAL_BONUS,
        match_positions: Vec::new(),
        action: Action::RunCommand {
            command: q.text.clone(),
            keep_open: true,
        },
        icon_key: IconKey::Builtin(BuiltinIcon::Terminal),
    });
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;
    use tempfile::tempdir;

    /// Executa o provedor e devolve todos os itens emitidos.
    fn items(query: &str) -> Vec<SearchItem> {
        let q = ParsedQuery::parse(query);
        let mut out = Vec::new();
        WinRunProvider::new().search(&q, &CancelToken::never(), &mut out);
        out
    }

    #[test]
    fn provider_name_is_stable() {
        assert_eq!(WinRunProvider::new().name(), "winrun");
    }

    #[test]
    fn expand_env_vars_resolves_known_and_keeps_unknown() {
        let home = std::env::var("USERPROFILE").expect("USERPROFILE definido no Windows");
        assert_eq!(expand_env_vars("%USERPROFILE%"), home);
        assert_eq!(
            expand_env_vars("%USERPROFILE%\\Documents"),
            format!("{home}\\Documents")
        );
        assert_eq!(expand_env_vars("~"), home);
        assert_eq!(
            expand_env_vars("~\\Documents"),
            format!("{home}\\Documents")
        );

        let unknown = "%WINFIND_TEST_VAR_INEXISTENTE%\\x";
        assert_eq!(expand_env_vars(unknown), unknown);
    }

    #[test]
    fn terminal_prefix_emits_run_command_keep_open() {
        let out = items("> ipconfig /all");
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].id, "run:term:ipconfig /all");
        assert_eq!(out[0].kind, ItemKind::Command);
        assert_eq!(out[0].icon_key, IconKey::Builtin(BuiltinIcon::Terminal));
        assert_eq!(
            out[0].score,
            ItemKind::Command.type_boost() + TERMINAL_BONUS
        );
        assert!(matches!(
            &out[0].action,
            Action::RunCommand { command, keep_open: true } if command == "ipconfig /all"
        ));
        assert!(items(">   ").is_empty());
    }

    #[test]
    fn urls_and_uris_are_normalized() {
        let https = items("https://example.com");
        assert_eq!(https[0].kind, ItemKind::Url);
        assert!(matches!(
            &https[0].action,
            Action::OpenUrl(url) if url == "https://example.com"
        ));

        let www = items("www.rust-lang.org");
        assert_eq!(www[0].kind, ItemKind::Url);
        assert!(matches!(
            &www[0].action,
            Action::OpenUrl(url) if url == "https://www.rust-lang.org"
        ));

        let ms = items("ms-settings:display");
        assert!(matches!(
            &ms[0].action,
            Action::OpenUrl(url) if url == "ms-settings:display"
        ));

        let mail = items("mailto:alguem@exemplo.com");
        assert!(matches!(
            &mail[0].action,
            Action::OpenUrl(url) if url == "mailto:alguem@exemplo.com"
        ));
    }

    #[test]
    fn direct_folder_and_file_paths_are_opened() {
        let tmp = tempdir().expect("tempdir");
        let folder = tmp.path().join("meu_projeto");
        fs::create_dir(&folder).expect("criar pasta");
        let file = tmp.path().join("nota.txt");
        fs::write(&file, b"conteudo").expect("criar arquivo");

        let out = items(folder.to_str().expect("utf-8"));
        assert_eq!(out[0].kind, ItemKind::Folder);
        assert_eq!(out[0].score, PATH_EXACT_SCORE);
        assert!(matches!(
            &out[0].action,
            Action::OpenPath { path, args: None, working_dir: None } if path == &folder
        ));

        let out = items(file.to_str().expect("utf-8"));
        assert_eq!(out[0].kind, ItemKind::File);
        assert!(matches!(
            &out[0].action,
            Action::OpenPath { path, args: None, working_dir: None } if path == &file
        ));
    }

    #[test]
    fn trailing_separator_lists_children_directories_first() {
        let tmp = tempdir().expect("tempdir");
        let base = tmp.path().join("pasta");
        fs::create_dir(&base).expect("criar base");
        fs::create_dir(base.join("alfa")).expect("criar alfa");
        fs::create_dir(base.join("beta")).expect("criar beta");
        fs::write(base.join("zeta.txt"), b"z").expect("criar arquivo");

        let mut raw = base.to_str().expect("utf-8").to_string();
        raw.push('\\');
        let out = items(&raw);

        assert_eq!(out[0].kind, ItemKind::Folder);
        assert_eq!(out[0].score, PATH_EXACT_SCORE);

        let children = &out[1..];
        assert_eq!(children.len(), 3);
        assert_eq!(children[0].title, "alfa");
        assert_eq!(children[1].title, "beta");
        assert_eq!(children[2].title, "zeta.txt");
        assert!(children[..2].iter().all(|i| i.kind == ItemKind::Folder));
        for pair in children.windows(2) {
            assert!(pair[0].score > pair[1].score);
        }
    }

    #[test]
    fn incomplete_path_lists_matching_children() {
        let tmp = tempdir().expect("tempdir");
        fs::create_dir(tmp.path().join("projeto")).expect("criar pasta");

        let mut raw = tmp.path().to_str().expect("utf-8").to_string();
        raw.push_str("\\pro");
        let out = items(&raw);
        assert!(out.iter().any(|item| item.title == "projeto"));
    }

    #[test]
    fn autocomplete_completes_case_insensitive_directory() {
        let tmp = tempdir().expect("tempdir");
        let sub = tmp.path().join("SubPasta");
        fs::create_dir(&sub).expect("criar subpasta");
        fs::write(tmp.path().join("SubArquivo.txt"), b"x").expect("criar arquivo");

        let mut raw = tmp.path().to_str().expect("utf-8").to_string();
        raw.push_str("\\sub");
        let completed = WinRunProvider::autocomplete_path(&raw).expect("autocompletar");
        assert!(completed.ends_with('\\'), "pasta deve terminar com \\");
        assert_eq!(
            completed.trim_end_matches('\\'),
            sub.to_str().expect("utf-8")
        );

        let mut raw_file = tmp.path().to_str().expect("utf-8").to_string();
        raw_file.push_str("\\SubArq");
        let completed_file = WinRunProvider::autocomplete_path(&raw_file).expect("autocompletar");
        assert!(!completed_file.ends_with('\\'));
    }

    #[test]
    fn autocomplete_returns_none_for_plain_text() {
        assert_eq!(WinRunProvider::autocomplete_path("apenas um texto"), None);
        assert_eq!(WinRunProvider::autocomplete_path("servicos"), None);
        assert_eq!(WinRunProvider::autocomplete_path(""), None);
    }

    #[test]
    fn autocomplete_returns_none_without_match() {
        let tmp = tempdir().expect("tempdir");
        let mut raw = tmp.path().to_str().expect("utf-8").to_string();
        raw.push_str("\\zzz_inexistente");
        assert_eq!(WinRunProvider::autocomplete_path(&raw), None);
    }

    #[test]
    fn system_applets_are_recognized() {
        for query in ["services.msc", "ncpa.cpl"] {
            let out = items(query);
            let item = out
                .iter()
                .find(|item| item.kind == ItemKind::Command)
                .unwrap_or_else(|| panic!("nenhum item para {query}"));
            assert_eq!(item.score, COMMAND_EXACT_SCORE);
            assert!(matches!(
                &item.action,
                Action::OpenPath { path, .. }
                    if path.to_string_lossy().to_ascii_lowercase().ends_with(query)
            ));
        }
    }

    #[test]
    fn console_commands_and_arguments_are_recognized() {
        let out = items("cmd");
        assert!(out.iter().any(|item| matches!(
            &item.action,
            Action::OpenPath { path, args: None, .. }
                if path.file_name().is_some_and(|name| name.eq_ignore_ascii_case("cmd.exe"))
        )));

        let out = items("ping 8.8.8.8");
        assert!(out.iter().any(|item| matches!(
            &item.action,
            Action::OpenPath { path, args: Some(args), .. }
                if args == "8.8.8.8"
                    && path.file_name().is_some_and(|name| name.eq_ignore_ascii_case("ping.exe"))
        )));
    }

    #[test]
    fn other_modes_emit_nothing() {
        for query in [":servicos", "/projetos", "=1+1", "=1920/16*9"] {
            assert!(items(query).is_empty(), "modo não deveria emitir: {query}");
        }
    }

    #[test]
    fn cancellation_aborts_emission() {
        let source = winfind_core::CancelSource::new();
        let token = source.next_token();
        source.cancel_all();
        let mut out = Vec::new();
        WinRunProvider::new().search(&ParsedQuery::parse("> cmd"), &token, &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn expand_percent_handles_lone_percent_before_var() {
        let home = std::env::var("USERPROFILE").expect("USERPROFILE definido");
        assert_eq!(
            expand_env_vars("100% %USERPROFILE%"),
            format!("100% {home}")
        );
    }

    #[test]
    fn autocomplete_supports_trailing_slash_env_var_and_skips_unc() {
        let tmp = tempdir().expect("tempdir");
        fs::create_dir(tmp.path().join("alpha")).expect("mkdir");
        let dir_with_slash = format!("{}\\", tmp.path().display());
        let first = WinRunProvider::autocomplete_path(&dir_with_slash).expect("sugerir 1o filho");
        assert!(first.ends_with(r"\alpha\"));

        let env_done = WinRunProvider::autocomplete_path("%USERPRO").expect("completar %USERPRO");
        assert!(env_done.to_ascii_uppercase().starts_with("%USERPROFILE%"));

        // UNC não deve executar I/O síncrono na UI thread.
        assert_eq!(
            WinRunProvider::autocomplete_path(r"\\servidor-offline\compartilhamento\a"),
            None
        );
    }

    #[test]
    fn quoted_paths_and_paths_with_args_are_supported() {
        let tmp = tempdir().expect("tempdir");
        let exe = tmp.path().join("minha ferramenta.exe");
        fs::write(&exe, b"x").expect("exe");

        let quoted = format!("\"{}\"", exe.display());
        let out = items(&quoted);
        assert!(out.iter().any(|i| matches!(
            &i.action,
            Action::OpenPath { path, args: None, .. } if path == &exe
        )));

        let with_args = format!("\"{}\" --flag 1", exe.display());
        let out2 = items(&with_args);
        assert!(out2.iter().any(|i| matches!(
            &i.action,
            Action::OpenPath { path, args: Some(a), .. } if path == &exe && a == "--flag 1"
        )));
    }

    #[test]
    fn resolve_executable_rejects_dll_and_handles_dotted_names() {
        let tmp = tempdir().expect("tempdir");
        fs::write(tmp.path().join("kernel32.dll"), b"").expect("dll");
        fs::write(tmp.path().join("desktop.ini"), b"").expect("ini");
        fs::write(tmp.path().join("python3.12.exe"), b"").expect("py");

        let dirs = vec![tmp.path().to_path_buf()];
        let never = CancelToken::never();
        assert_eq!(
            resolve_executable_in_dirs("kernel32.dll", &dirs, &never),
            None
        );
        assert_eq!(
            resolve_executable_in_dirs("desktop.ini", &dirs, &never),
            None
        );
        assert_eq!(
            resolve_executable_in_dirs("python3.12", &dirs, &never),
            Some(tmp.path().join("python3.12.exe"))
        );
    }

    #[test]
    fn normalize_url_rejects_empty_schemes() {
        for bad in [
            "https://", "http://", "mailto:", "ms-:", "www.", "www..", "www..com",
        ] {
            assert_eq!(normalize_url(bad), None, "deveria rejeitar {bad:?}");
        }
        assert_eq!(
            normalize_url("ms-settings:"),
            Some("ms-settings:".to_string())
        );
    }
}
