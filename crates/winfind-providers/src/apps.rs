//! Provedor de aplicativos: Menu Iniciar, `App Paths` do Registro e executáveis do `PATH`.
//!
//! O índice é carregado uma vez no construtor ([`AppsProvider::new`]) e recarregado por
//! [`Provider::refresh`]. Três fontes são reunidas, deduplicadas e ordenadas por prioridade:
//!
//! 1. **Menu Iniciar** (usuário + comum): varredura recursiva de `.lnk`, `.exe` e `.url`,
//!    ignorando atalhos de ruído (desinstaladores, readmes, licenças, ...).
//! 2. **`App Paths`** (`HKLM`/`HKCU`, somente leitura) — executáveis registrados.
//! 3. **`PATH`** — `.exe` de cada diretório existente (sem recursão).
//!
//! Nenhuma ação é executada aqui: apenas [`SearchItem`]s com [`Action::OpenPath`].

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::RwLock;

use winfind_core::{
    Action, CancelToken, IconKey, ItemKind, ParsedQuery, Provider, QueryMode, SearchItem, fold_str,
    fuzzy_match_terms,
};

/// Profundidade máxima de varredura dentro de cada raiz do Menu Iniciar.
const MAX_MENU_DEPTH: usize = 6;
/// Tamanho máximo lido de um `.lnk` (evita arquivos malformados gigantes).
const MAX_LNK_BYTES: u64 = 1024 * 1024;
/// Intervalo (em entradas) entre verificações de cancelamento na busca.
const CANCEL_CHECK_EVERY: usize = 128;

/// Palavras/frases inteiras (já normalizadas) que indicam atalhos de ruído no Menu Iniciar.
const NOISE_PHRASES: [&str; 17] = [
    "uninstall",
    "uninstaller",
    "desinstalar",
    "desinstalador",
    "readme",
    "read me",
    "leiame",
    "leia me",
    "help",
    "ajuda",
    "license",
    "licenca",
    "manual",
    "website",
    "documentation",
    "changelog",
    "release notes",
];

/// Bônus de prioridade por origem (Menu Iniciar > App Paths > PATH).
const MENU_BONUS: i64 = 120;
const APP_PATHS_BONUS: i64 = 80;
const PATH_BONUS: i64 = 0;

/// Origem de uma entrada de aplicativo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum AppSource {
    Path,
    AppPaths,
    StartMenu,
}

impl AppSource {
    /// Bônus somado à pontuação do item (define a prioridade entre fontes).
    const fn bonus(self) -> i64 {
        match self {
            Self::StartMenu => MENU_BONUS,
            Self::AppPaths => APP_PATHS_BONUS,
            Self::Path => PATH_BONUS,
        }
    }
}

/// Aplicativo indexado e pronto para busca.
#[derive(Debug, Clone)]
struct AppEntry {
    /// Nome exibido (nome do atalho ou do executável).
    title: String,
    /// Nome do executável normalizado (usado para casar `code` -> `Code.exe`, `notepad` -> `Bloco de Notas.lnk`).
    exe_stem: String,
    /// Alias adicional vindo de `App Paths` (nome da subchave do Registro quando difere do `.exe`).
    reg_alias: Option<String>,
    /// Caminho realmente aberto ao confirmar o item.
    target: PathBuf,
    /// Caminho usado pelo carregador de ícones (`.lnk` quando o alvo não existe).
    icon_path: PathBuf,
    args: Option<String>,
    working_dir: Option<PathBuf>,
    source: AppSource,
}

impl AppEntry {
    /// Entrada a partir de um executável simples (App Paths / PATH).
    fn from_exe(exe: PathBuf, source: AppSource) -> Self {
        Self::from_exe_with_alias(exe, source, None)
    }

    fn from_exe_with_alias(exe: PathBuf, source: AppSource, reg_alias: Option<String>) -> Self {
        let title = exe
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned())
            .unwrap_or_default();
        let exe_stem = fold_str(&title);
        let reg_alias = reg_alias
            .map(|a| fold_str(&a))
            .filter(|a| !a.is_empty() && *a != exe_stem);
        Self {
            exe_stem,
            reg_alias,
            title,
            icon_path: exe.clone(),
            target: exe,
            args: None,
            working_dir: None,
            source,
        }
    }

    /// Entrada a partir de um arquivo do Menu Iniciar (`.lnk`, `.exe` ou `.url`).
    fn title_for(path: &Path) -> Option<String> {
        let stem = path.file_stem()?.to_string_lossy().trim().to_string();
        (!stem.is_empty()).then_some(stem)
    }

    /// Chave de deduplicação pelo caminho alvo normalizado + argumentos (quando presentes).
    /// Preserva atalhos distintos que apontam para o mesmo `.exe` com argumentos diferentes
    /// (ex.: PWAs do Edge/Chrome, Developer Command Prompt vs Command Prompt).
    fn path_key(&self) -> String {
        let base = fold_str(
            self.target
                .to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\'),
        );
        match self
            .args
            .as_deref()
            .map(str::trim)
            .filter(|a| !a.is_empty())
        {
            Some(args) => format!("{base}|{}", fold_str(args)),
            None => base,
        }
    }

    /// Chave de deduplicação pelo nome normalizado.
    fn name_key(&self) -> String {
        fold_str(&self.title)
    }
}

/// Dados úteis extraídos de um atalho `.lnk`.
#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct LnkInfo {
    /// Caminho do executável apontado pelo atalho (quando declarado).
    pub target: Option<PathBuf>,
    /// Diretório de trabalho declarado.
    pub working_dir: Option<PathBuf>,
    /// Argumentos de linha de comando declarados.
    pub args: Option<String>,
}

/// Provider de aplicativos.
pub struct AppsProvider {
    entries: RwLock<Vec<AppEntry>>,
}

impl AppsProvider {
    /// Cria o provider e carrega o índice completo (Menu Iniciar + Registro + PATH).
    pub fn new() -> Self {
        Self {
            entries: RwLock::new(load_entries()),
        }
    }

    /// Cria o provider vazio para inicialização assíncrona em background (`Provider::refresh`).
    pub fn new_deferred() -> Self {
        Self {
            entries: RwLock::new(Vec::new()),
        }
    }
}

impl Default for AppsProvider {
    fn default() -> Self {
        Self::new()
    }
}

impl Provider for AppsProvider {
    fn name(&self) -> &str {
        "apps"
    }

    fn search(&self, q: &ParsedQuery, cancel: &CancelToken, out: &mut Vec<SearchItem>) {
        if q.mode != QueryMode::Unified || q.terms.is_empty() {
            return;
        }

        let entries = self
            .entries
            .read()
            .unwrap_or_else(|poison| poison.into_inner());

        for (index, entry) in entries.iter().enumerate() {
            if index % CANCEL_CHECK_EVERY == 0 && cancel.is_cancelled() {
                return;
            }

            let title_match = fuzzy_match_terms(&q.terms, &entry.title);
            let stem_match = fuzzy_match_terms(&q.terms, &entry.exe_stem);
            let alias_match = entry
                .reg_alias
                .as_deref()
                .and_then(|alias| fuzzy_match_terms(&q.terms, alias));

            let mut best_score: Option<i64> = None;
            let mut positions: Vec<u16> = Vec::new();
            if let Some(title) = title_match {
                best_score = Some(title.score);
                // Preserva o destaque no título mesmo quando `stem`/`alias` pontuar mais alto.
                positions = title.positions;
            }
            if let Some(stem) = stem_match
                && best_score.is_none_or(|s| stem.score > s)
            {
                best_score = Some(stem.score);
            }
            if let Some(alias) = alias_match
                && best_score.is_none_or(|s| alias.score > s)
            {
                best_score = Some(alias.score);
            }
            let Some(best_score) = best_score else {
                continue;
            };

            out.push(SearchItem {
                id: format!("app:{}", entry.path_key()),
                title: entry.title.clone(),
                subtitle: entry.target.display().to_string(),
                kind: ItemKind::App,
                score: best_score
                    .saturating_add(ItemKind::App.type_boost())
                    .saturating_add(entry.source.bonus()),
                match_positions: positions,
                action: Action::OpenPath {
                    path: entry.target.clone(),
                    args: entry.args.clone(),
                    working_dir: entry.working_dir.clone(),
                },
                icon_key: IconKey::Path(entry.icon_path.clone()),
            });
        }
    }

    fn refresh(&self) {
        let reloaded = load_entries();
        *self
            .entries
            .write()
            .unwrap_or_else(|poison| poison.into_inner()) = reloaded;
    }
}

// --- Carregamento do índice -------------------------------------------------------

/// Reúne todas as fontes e deduplica por caminho e por nome.
fn load_entries() -> Vec<AppEntry> {
    let mut all = Vec::new();

    for root in start_menu_roots() {
        scan_menu_dir(&root, 1, &mut all);
    }

    for (alias, exe) in registry_app_paths() {
        if exe.is_file() {
            all.push(AppEntry::from_exe_with_alias(
                exe,
                AppSource::AppPaths,
                alias,
            ));
        }
    }

    for exe in path_executables() {
        all.push(AppEntry::from_exe(exe, AppSource::Path));
    }

    dedup_entries(all)
}

/// Raízes do Menu Iniciar (usuário e comum), quando presentes no ambiente.
fn start_menu_roots() -> Vec<PathBuf> {
    let mut roots = Vec::with_capacity(2);
    for var in ["APPDATA", "ProgramData"] {
        if let Some(base) = std::env::var_os(var) {
            let root = PathBuf::from(base)
                .join("Microsoft")
                .join("Windows")
                .join("Start Menu")
                .join("Programs");
            if root.is_dir() {
                roots.push(root);
            }
        }
    }
    roots
}

/// Varre `dir` recursivamente até [`MAX_MENU_DEPTH`], coletando `.lnk`, `.exe` e `.url`.
fn scan_menu_dir(dir: &Path, depth: usize, out: &mut Vec<AppEntry>) {
    if depth > MAX_MENU_DEPTH {
        return;
    }
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };

    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            scan_menu_dir(&path, depth + 1, out);
            continue;
        }

        let Some(extension) = path.extension().and_then(|ext| ext.to_str()) else {
            continue;
        };
        let extension = extension.to_ascii_lowercase();
        if !matches!(extension.as_str(), "lnk" | "exe" | "url") {
            continue;
        }
        let Some(title) = AppEntry::title_for(&path) else {
            continue;
        };
        if is_noise(&title) {
            continue;
        }

        match extension.as_str() {
            "lnk" => out.push(lnk_entry(&path, &title)),
            "exe" => {
                let mut entry = AppEntry::from_exe(path, AppSource::StartMenu);
                entry.title = title;
                entry.exe_stem = fold_str(&entry.title);
                out.push(entry);
            }
            _ => out.push(AppEntry {
                title: title.clone(),
                exe_stem: fold_str(&title),
                reg_alias: None,
                target: path.clone(),
                icon_path: path,
                args: None,
                working_dir: None,
                source: AppSource::StartMenu,
            }),
        }
    }
}

/// Verdadeiro quando o nome do atalho contém alguma palavra/frase inteira de ruído
/// (respeitando fronteiras de palavra para não filtrar "Helper" ou "Emanuel").
fn is_noise(title: &str) -> bool {
    let folded = fold_str(title);
    let words: Vec<&str> = folded
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .collect();
    if words.is_empty() {
        return false;
    }
    let normalized = words.join(" ");
    let padded = format!(" {normalized} ");
    NOISE_PHRASES
        .iter()
        .any(|phrase| padded.contains(&format!(" {phrase} ")))
}

/// Monta a entrada de um `.lnk`, usando o alvo quando ele existe no disco.
fn lnk_entry(path: &Path, title: &str) -> AppEntry {
    let info = read_lnk(path);
    let valid_target = info.target.filter(|target| target.is_file());

    let (exe_stem, target, icon_path, args, working_dir) = match valid_target {
        Some(target) => {
            let stem = target
                .file_stem()
                .map(|s| fold_str(&s.to_string_lossy()))
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| fold_str(title));
            let icon = target.clone();
            let expanded_wd = info
                .working_dir
                .map(|wd| PathBuf::from(crate::winrun::expand_env_vars(&wd.to_string_lossy())));
            (stem, target, icon, info.args, expanded_wd)
        }
        // Atalhos UWP/MSI e alvos removidos: abre o próprio `.lnk` (o shell resolve).
        None => (
            fold_str(title),
            path.to_path_buf(),
            path.to_path_buf(),
            None,
            None,
        ),
    };

    AppEntry {
        title: title.to_string(),
        exe_stem,
        reg_alias: None,
        target,
        icon_path,
        args,
        working_dir,
        source: AppSource::StartMenu,
    }
}

/// Lê e interpreta um `.lnk` do disco, respeitando [`MAX_LNK_BYTES`].
fn read_lnk(path: &Path) -> LnkInfo {
    let Ok(metadata) = fs::metadata(path) else {
        return LnkInfo::default();
    };
    if metadata.len() > MAX_LNK_BYTES {
        return LnkInfo::default();
    }
    let Ok(bytes) = fs::read(path) else {
        return LnkInfo::default();
    };
    parse_lnk(&bytes).unwrap_or_default()
}

/// Deduplica mantendo a entrada de maior prioridade (Menu Iniciar > App Paths > PATH).
fn dedup_entries(mut entries: Vec<AppEntry>) -> Vec<AppEntry> {
    entries.sort_by_key(|entry| std::cmp::Reverse(entry.source.bonus()));

    let mut seen_paths: HashSet<String> = HashSet::with_capacity(entries.len());
    let mut seen_names: HashSet<String> = HashSet::with_capacity(entries.len());
    let mut out = Vec::with_capacity(entries.len());

    for entry in entries {
        let path_key = entry.path_key();
        let name_key = entry.name_key();
        if seen_paths.contains(&path_key) || seen_names.contains(&name_key) {
            continue;
        }
        seen_paths.insert(path_key);
        seen_names.insert(name_key);
        out.push(entry);
    }

    out
}

/// Executáveis `.exe` dos diretórios existentes do `PATH` (sem recursão).
fn path_executables() -> Vec<PathBuf> {
    let Some(path) = std::env::var_os("PATH") else {
        return Vec::new();
    };

    let mut out = Vec::new();
    let mut seen: HashSet<String> = HashSet::new();

    for dir in std::env::split_paths(&path) {
        if dir.as_os_str().is_empty() || !dir.is_dir() {
            continue;
        }
        let dir_key = fold_str(
            dir.to_string_lossy()
                .replace('/', "\\")
                .trim_end_matches('\\'),
        );
        if !seen.insert(dir_key) {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let file = entry.path();
            let is_exe = file
                .extension()
                .and_then(|ext| ext.to_str())
                .is_some_and(|ext| ext.eq_ignore_ascii_case("exe"));
            if is_exe && file.is_file() {
                out.push(file);
            }
        }
    }

    out
}

// --- Parser leve de `.lnk` --------------------------------------------------------

/// Tamanho fixo do `ShellLinkHeader`.
const LNK_HEADER_SIZE: usize = 76;
/// CLSID `{00021401-0000-0000-C000-000000000046}`.
const LNK_CLSID: [u8; 16] = [
    0x01, 0x14, 0x02, 0x00, 0x00, 0x00, 0x00, 0x00, 0xC0, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x46,
];

const HAS_IDLIST: u32 = 0x01;
const HAS_LINK_INFO: u32 = 0x02;
const HAS_NAME: u32 = 0x04;
const HAS_REL_PATH: u32 = 0x08;
const HAS_WORK_DIR: u32 = 0x10;
const HAS_ARGS: u32 = 0x20;
const IS_UNICODE: u32 = 0x80;

/// Interpreta um `.lnk` completo o bastante para obter alvo, diretório e argumentos.
///
/// Retorna `None` para qualquer buffer inválido ou truncado — nunca entra em pânico.
pub(crate) fn parse_lnk(bytes: &[u8]) -> Option<LnkInfo> {
    if bytes.len() < LNK_HEADER_SIZE {
        return None;
    }
    if read_u32(bytes, 0)? != 0x4C {
        return None;
    }
    if bytes.get(4..20)? != LNK_CLSID {
        return None;
    }

    let flags = read_u32(bytes, 20)?;
    let mut pos = LNK_HEADER_SIZE;

    if flags & HAS_IDLIST != 0 {
        let size = usize::from(read_u16(bytes, pos)?);
        pos = pos.checked_add(2)?.checked_add(size)?;
        if pos > bytes.len() {
            return None;
        }
    }

    let mut info = LnkInfo::default();
    if flags & HAS_LINK_INFO != 0 {
        let (target, next) = parse_link_info(bytes, pos)?;
        info.target = target;
        pos = next;
    }

    let unicode = flags & IS_UNICODE != 0;

    if flags & HAS_NAME != 0 {
        let (_name, next) = read_string_data(bytes, pos, unicode)?;
        pos = next;
    }
    if flags & HAS_REL_PATH != 0 {
        let (_rel, next) = read_string_data(bytes, pos, unicode)?;
        pos = next;
    }
    if flags & HAS_WORK_DIR != 0 {
        let (work_dir, next) = read_string_data(bytes, pos, unicode)?;
        pos = next;
        let work_dir = work_dir.trim();
        if !work_dir.is_empty() {
            info.working_dir = Some(PathBuf::from(work_dir));
        }
    }
    if flags & HAS_ARGS != 0 {
        let (args, next) = read_string_data(bytes, pos, unicode)?;
        pos = next;
        let args = args.trim();
        if !args.is_empty() {
            info.args = Some(args.to_string());
        }
    }
    let _ = pos;

    Some(info)
}

/// Extrai o alvo do bloco `LinkInfo` e devolve também a posição seguinte.
fn parse_link_info(bytes: &[u8], start: usize) -> Option<(Option<PathBuf>, usize)> {
    let size = read_u32(bytes, start)? as usize;
    let header_size = read_u32(bytes, start.checked_add(4)?)? as usize;
    if size < 0x1C || header_size < 0x1C || header_size > size {
        return None;
    }
    let end = start.checked_add(size)?;
    if end > bytes.len() {
        return None;
    }

    let link_info_flags = read_u32(bytes, start.checked_add(8)?)?;
    // Bit 0x01 (`VolumeIDAndLocalBasePath`) indica presença de caminho local.
    if (link_info_flags & 0x01) == 0 {
        return Some((None, end));
    }

    let base_ansi = read_u32(bytes, start.checked_add(16)?)? as usize;
    let suffix_ansi = read_u32(bytes, start.checked_add(24)?)? as usize;
    let (base_utf16, suffix_utf16) = if header_size >= 0x24 {
        (
            read_u32(bytes, start.checked_add(28)?)? as usize,
            read_u32(bytes, start.checked_add(32)?)? as usize,
        )
    } else {
        (0, 0)
    };

    let valid_rel = |rel: usize| -> Option<usize> {
        if rel >= header_size && rel < size {
            start.checked_add(rel)
        } else {
            None
        }
    };

    let base = if let Some(off) = valid_rel(base_utf16) {
        read_cstr_utf16(bytes, off, end)
    } else if let Some(off) = valid_rel(base_ansi) {
        read_cstr_ansi(bytes, off, end)
    } else {
        None
    };

    let suffix = if let Some(off) = valid_rel(suffix_utf16) {
        read_cstr_utf16(bytes, off, end)
    } else if let Some(off) = valid_rel(suffix_ansi) {
        read_cstr_ansi(bytes, off, end)
    } else {
        None
    };

    let target = match base {
        Some(base) if !base.is_empty() => {
            let mut joined = base;
            if let Some(suffix) = suffix
                && !suffix.is_empty()
            {
                if !joined.ends_with(['\\', '/']) && !suffix.starts_with(['\\', '/']) {
                    joined.push('\\');
                }
                joined.push_str(&suffix);
            }
            Some(PathBuf::from(joined))
        }
        _ => None,
    };

    Some((target, end))
}

/// Tabela Windows-1252 para bytes `0x80..=0x9F` (fora disso coincide com Unicode U+0000..U+00FF).
const WIN1252_80_9F: [char; 32] = [
    '\u{20AC}', '\u{0081}', '\u{201A}', '\u{0192}', '\u{201E}', '\u{2026}', '\u{2020}', '\u{2021}',
    '\u{02C6}', '\u{2030}', '\u{0160}', '\u{2039}', '\u{0152}', '\u{008D}', '\u{017D}', '\u{008F}',
    '\u{0090}', '\u{2018}', '\u{2019}', '\u{201C}', '\u{201D}', '\u{2022}', '\u{2013}', '\u{2014}',
    '\u{02DC}', '\u{2122}', '\u{0161}', '\u{203A}', '\u{0153}', '\u{009D}', '\u{017E}', '\u{0178}',
];

fn decode_windows_1252(bytes: &[u8]) -> String {
    bytes
        .iter()
        .map(|&b| {
            if (0x80..=0x9F).contains(&b) {
                WIN1252_80_9F[(b - 0x80) as usize]
            } else {
                b as char
            }
        })
        .collect()
}

/// Lê um `StringData`: `u16` com a contagem de caracteres seguida dos caracteres.
fn read_string_data(bytes: &[u8], pos: usize, unicode: bool) -> Option<(String, usize)> {
    let count = usize::from(read_u16(bytes, pos)?);
    let start = pos.checked_add(2)?;

    if unicode {
        let width = count.checked_mul(2)?;
        let data = bytes.get(start..start.checked_add(width)?)?;
        let units: Vec<u16> = data
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| u16::from_le_bytes(pair))
            .collect();
        let end = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        Some((String::from_utf16_lossy(&units[..end]), start + width))
    } else {
        let data = bytes.get(start..start.checked_add(count)?)?;
        let end = data
            .iter()
            .position(|&byte| byte == 0)
            .unwrap_or(data.len());
        Some((decode_windows_1252(&data[..end]), start + count))
    }
}

/// Lê uma string ANSI (Windows-1252) terminada em NUL limitada a `end`.
fn read_cstr_ansi(bytes: &[u8], offset: usize, end: usize) -> Option<String> {
    if offset == 0 || offset >= end {
        return None;
    }
    let data = bytes.get(offset..end)?;
    let stop = data
        .iter()
        .position(|&byte| byte == 0)
        .unwrap_or(data.len());
    Some(decode_windows_1252(&data[..stop]))
}

/// Lê uma string UTF-16LE terminada em NUL limitada a `end`.
fn read_cstr_utf16(bytes: &[u8], offset: usize, end: usize) -> Option<String> {
    if offset == 0 || offset + 2 > end {
        return None;
    }
    let data = bytes.get(offset..end)?;
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair))
        .collect();
    let stop = units
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(units.len());
    Some(String::from_utf16_lossy(&units[..stop]))
}

fn read_u16(bytes: &[u8], offset: usize) -> Option<u16> {
    let slice = bytes.get(offset..offset.checked_add(2)?)?;
    Some(u16::from_le_bytes([slice[0], slice[1]]))
}

fn read_u32(bytes: &[u8], offset: usize) -> Option<u32> {
    let slice = bytes.get(offset..offset.checked_add(4)?)?;
    Some(u32::from_le_bytes([slice[0], slice[1], slice[2], slice[3]]))
}

// --- Registro (`App Paths`) -------------------------------------------------------

#[cfg(windows)]
fn registry_app_paths() -> Vec<(Option<String>, PathBuf)> {
    registry::app_paths()
}

#[cfg(not(windows))]
fn registry_app_paths() -> Vec<(Option<String>, PathBuf)> {
    Vec::new()
}

/// Enumeração somente-leitura de `HKLM`/`HKCU\...\App Paths`.
#[cfg(windows)]
mod registry {
    use std::path::PathBuf;

    use windows_sys::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
    use windows_sys::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ, REG_SZ, RegCloseKey,
        RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW,
    };

    use crate::winrun::expand_env_vars;

    const APP_PATHS_SUBKEY: &str = r"SOFTWARE\Microsoft\Windows\CurrentVersion\App Paths";
    /// Teto de segurança para valores lidos do Registro.
    const MAX_VALUE_BYTES: u32 = 32 * 1024;
    /// Teto de caracteres de um nome de subchave.
    const MAX_NAME_CHARS: usize = 512;
    /// Teto de subchaves enumeradas por raiz.
    const MAX_SUBKEYS: u32 = 4096;

    /// Chave do Registro fechada automaticamente no `Drop`.
    struct RegKey(HKEY);

    impl RegKey {
        /// Abre `subkey` sob `root` com acesso de leitura.
        fn open(root: HKEY, subkey: &str) -> Option<Self> {
            let wide = wide(subkey);
            let mut handle: HKEY = std::ptr::null_mut();
            // SAFETY: `wide` é uma string UTF-16 terminada em NUL que permanece viva durante
            // toda a chamada; `handle` é um local válido onde a API escreve a chave aberta.
            let status = unsafe { RegOpenKeyExW(root, wide.as_ptr(), 0, KEY_READ, &mut handle) };
            if status != ERROR_SUCCESS || handle.is_null() {
                return None;
            }
            Some(Self(handle))
        }

        /// Enumera os nomes das subchaves diretas.
        fn subkeys(&self) -> Vec<String> {
            let mut names = Vec::new();
            let mut buffer = vec![0u16; MAX_NAME_CHARS];
            let mut index = 0u32;

            while index < MAX_SUBKEYS {
                let mut len = buffer.len() as u32;
                // SAFETY: `self.0` é uma chave válida; `buffer` oferece `len` `u16`s graváveis
                // e os parâmetros opcionais restantes são nulos, como a API permite.
                let status = unsafe {
                    RegEnumKeyExW(
                        self.0,
                        index,
                        buffer.as_mut_ptr(),
                        &mut len,
                        std::ptr::null(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                        std::ptr::null_mut(),
                    )
                };
                if status == ERROR_NO_MORE_ITEMS || status != ERROR_SUCCESS {
                    break;
                }
                let len = (len as usize).min(buffer.len());
                names.push(String::from_utf16_lossy(&buffer[..len]));
                index += 1;
            }

            names
        }

        /// Lê o valor padrão (`""`) como texto (`REG_SZ`/`REG_EXPAND_SZ`).
        fn default_value(&self) -> Option<String> {
            const EMPTY_NAME: [u16; 1] = [0];

            let mut kind: u32 = 0;
            let mut bytes: u32 = 0;
            // SAFETY: `self.0` é uma chave válida; `EMPTY_NAME` é o nome UTF-16 vazio do valor
            // padrão; com `lpdata` nulo a API apenas informa o tamanho em `bytes`.
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    EMPTY_NAME.as_ptr(),
                    std::ptr::null(),
                    &mut kind,
                    std::ptr::null_mut(),
                    &mut bytes,
                )
            };
            if status != ERROR_SUCCESS
                || !(kind == REG_SZ || kind == REG_EXPAND_SZ)
                || !(2..=MAX_VALUE_BYTES).contains(&bytes)
            {
                return None;
            }

            let mut buffer = vec![0u16; bytes as usize / 2 + 1];
            let mut read = (buffer.len() * 2) as u32;
            // SAFETY: `buffer` tem `read` bytes graváveis a partir de `as_mut_ptr`; a API
            // escreve no máximo `read` bytes e não retém os ponteiros após retornar.
            let status = unsafe {
                RegQueryValueExW(
                    self.0,
                    EMPTY_NAME.as_ptr(),
                    std::ptr::null(),
                    &mut kind,
                    buffer.as_mut_ptr().cast::<u8>(),
                    &mut read,
                )
            };
            if status != ERROR_SUCCESS {
                return None;
            }

            let stop = buffer
                .iter()
                .position(|&unit| unit == 0)
                .unwrap_or(buffer.len());
            let text = String::from_utf16_lossy(&buffer[..stop]);
            (!text.trim().is_empty()).then_some(text)
        }
    }

    impl Drop for RegKey {
        fn drop(&mut self) {
            // SAFETY: `self.0` foi aberto por `RegOpenKeyExW` e é fechado exatamente uma vez,
            // já que `RegKey` não é `Copy` nem expõe o handle para outros fechamentos.
            unsafe { RegCloseKey(self.0) };
        }
    }

    /// Converte para UTF-16 terminada em NUL.
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16().chain(std::iter::once(0)).collect()
    }

    /// Executáveis válidos declarados em `App Paths` (HKCU antes de HKLM), já expandidos,
    /// preservando o alias da subchave do Registro.
    pub(super) fn app_paths() -> Vec<(Option<String>, PathBuf)> {
        let mut out = Vec::new();

        for root in [HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE] {
            let Some(key) = RegKey::open(root, APP_PATHS_SUBKEY) else {
                continue;
            };
            for name in key.subkeys() {
                let Some(subkey) = RegKey::open(key.0, &name) else {
                    continue;
                };
                let Some(value) = subkey.default_value() else {
                    continue;
                };
                let cleaned = value.trim().trim_matches('"').trim();
                if cleaned.is_empty() {
                    continue;
                }
                let path = PathBuf::from(expand_env_vars(cleaned));
                if path.is_file() {
                    let alias = std::path::Path::new(&name)
                        .file_stem()
                        .map(|s| s.to_string_lossy().into_owned())
                        .filter(|s| !s.is_empty());
                    out.push((alias, path));
                }
            }
        }

        out
    }
}

// --- Testes -----------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::fs;

    use tempfile::tempdir;

    use super::*;

    /// Monta um `.lnk` sintético: header válido + `LinkInfo` ANSI + `StringData` Unicode.
    fn synthetic_lnk(target: &str, work_dir: &str, args: &str) -> Vec<u8> {
        let flags = HAS_LINK_INFO | HAS_WORK_DIR | HAS_ARGS | IS_UNICODE;
        let mut bytes = Vec::new();

        bytes.extend_from_slice(&0x4Cu32.to_le_bytes());
        bytes.extend_from_slice(&LNK_CLSID);
        bytes.extend_from_slice(&flags.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 52]);
        assert_eq!(bytes.len(), LNK_HEADER_SIZE);

        let base = target.as_bytes();
        let header_size: u32 = 0x1C;
        let base_offset = header_size as usize;
        let suffix_offset = base_offset + base.len() + 1;
        let link_info_size = suffix_offset + 1;

        bytes.extend_from_slice(&(link_info_size as u32).to_le_bytes());
        bytes.extend_from_slice(&header_size.to_le_bytes());
        bytes.extend_from_slice(&1u32.to_le_bytes()); // VolumeIDAndLocalBasePath
        bytes.extend_from_slice(&0u32.to_le_bytes()); // VolumeIDOffset
        bytes.extend_from_slice(&(base_offset as u32).to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes()); // CommonNetworkRelativeLinkOffset
        bytes.extend_from_slice(&(suffix_offset as u32).to_le_bytes());
        bytes.extend_from_slice(base);
        bytes.push(0);
        bytes.push(0); // CommonPathSuffix vazio + NUL

        push_utf16_string(&mut bytes, work_dir);
        push_utf16_string(&mut bytes, args);
        bytes
    }

    fn push_utf16_string(bytes: &mut Vec<u8>, text: &str) {
        let units: Vec<u16> = text.encode_utf16().collect();
        bytes.extend_from_slice(&(units.len() as u16).to_le_bytes());
        for unit in units {
            bytes.extend_from_slice(&unit.to_le_bytes());
        }
    }

    fn provider_with(entries: Vec<AppEntry>) -> AppsProvider {
        AppsProvider {
            entries: RwLock::new(entries),
        }
    }

    fn run(provider: &AppsProvider, query: &str) -> Vec<SearchItem> {
        let q = ParsedQuery::parse(query);
        let mut out = Vec::new();
        provider.search(&q, &CancelToken::never(), &mut out);
        out
    }

    #[test]
    fn provider_name_is_stable() {
        let provider = provider_with(Vec::new());
        assert_eq!(provider.name(), "apps");
        assert!(run(&provider, "qualquer").is_empty());
    }

    #[test]
    fn parse_lnk_extracts_target_workdir_and_args() {
        let tmp = tempdir().expect("tempdir");
        let exe = tmp.path().join("MeuApp.exe");
        fs::write(&exe, b"x").expect("criar exe");

        let raw = synthetic_lnk(exe.to_str().expect("utf-8"), r"C:\Trabalho", "--flag 42");
        let info = parse_lnk(&raw).expect("parse deve funcionar");

        assert_eq!(info.target.as_deref(), Some(exe.as_path()));
        assert_eq!(info.working_dir.as_deref(), Some(Path::new(r"C:\Trabalho")));
        assert_eq!(info.args.as_deref(), Some("--flag 42"));
    }

    #[test]
    fn parse_lnk_rejects_invalid_buffers() {
        assert_eq!(parse_lnk(&[]), None);
        assert_eq!(parse_lnk(&[0u8; 76]), None);

        let mut wrong_header = synthetic_lnk(r"C:\x.exe", "", "");
        wrong_header[0] = 0x4D;
        assert_eq!(parse_lnk(&wrong_header), None);

        let mut wrong_clsid = synthetic_lnk(r"C:\x.exe", "", "");
        wrong_clsid[8] = 0x01;
        assert_eq!(parse_lnk(&wrong_clsid), None);

        let truncated_header = synthetic_lnk(r"C:\x.exe", "", "");
        assert_eq!(parse_lnk(&truncated_header[..40]), None);
    }

    #[test]
    fn parse_lnk_rejects_truncated_sections() {
        let raw = synthetic_lnk(r"C:\x.exe", r"C:\dir", "--flag");
        assert_eq!(parse_lnk(&raw[..LNK_HEADER_SIZE]), None);
        assert_eq!(parse_lnk(&raw[..raw.len() - 4]), None);
        assert_eq!(parse_lnk(&raw[..LNK_HEADER_SIZE + 4]), None);
    }

    #[test]
    fn start_menu_scan_skips_noise_and_collects_apps() {
        let tmp = tempdir().expect("tempdir");
        let exe = tmp.path().join("Programas").join("MeuApp.exe");
        fs::create_dir_all(exe.parent().expect("pai")).expect("criar dir");
        fs::write(&exe, b"x").expect("criar exe");

        let root = tmp.path().join("Menu");
        let nested = root.join("Ferramentas");
        fs::create_dir_all(&nested).expect("criar menu");
        fs::write(
            root.join("Uninstall App.lnk"),
            synthetic_lnk(exe.to_str().expect("utf-8"), "", ""),
        )
        .expect("criar lnk ruído");
        fs::write(
            root.join("MeuApp.lnk"),
            synthetic_lnk(exe.to_str().expect("utf-8"), r"C:\Trabalho", "--x"),
        )
        .expect("criar lnk válido");
        fs::write(nested.join("Ajuda.txt"), b"x").expect("criar txt");
        fs::write(nested.join("Sub.lnk"), synthetic_lnk("", "", "")).expect("criar lnk sem alvo");

        let mut collected = Vec::new();
        scan_menu_dir(&root, 1, &mut collected);

        assert_eq!(collected.len(), 2, "ruído deve ser ignorado: {collected:?}");
        let main = collected
            .iter()
            .find(|entry| entry.title == "MeuApp")
            .expect("app principal");
        assert_eq!(main.target, exe);
        assert_eq!(main.source, AppSource::StartMenu);
        assert_eq!(main.args.as_deref(), Some("--x"));
        assert_eq!(main.working_dir.as_deref(), Some(Path::new(r"C:\Trabalho")));

        let without_target = collected
            .iter()
            .find(|entry| entry.title == "Sub")
            .expect("atalho sem alvo");
        assert_eq!(without_target.target, nested.join("Sub.lnk"));
    }

    #[test]
    fn noise_filter_is_case_insensitive_and_accented() {
        assert!(is_noise("Uninstall Foo"));
        assert!(is_noise("DESINSTALAR app"));
        assert!(is_noise("Leia-me (leiame)"));
        assert!(is_noise("Licença de uso"));
        assert!(!is_noise("Visual Studio Code"));
        assert!(!is_noise("Calculadora"));
    }

    #[test]
    fn dedup_prefers_start_menu_over_path() {
        let tmp = tempdir().expect("tempdir");
        let exe = tmp.path().join("MeuApp.exe");
        fs::write(&exe, b"x").expect("criar exe");

        let from_path = AppEntry::from_exe(exe.clone(), AppSource::Path);
        let from_menu = AppEntry::from_exe(exe.clone(), AppSource::StartMenu);
        let deduped = dedup_entries(vec![from_path, from_menu]);

        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].source, AppSource::StartMenu);
        assert_eq!(deduped[0].target, exe);
    }

    #[test]
    fn dedup_merges_same_name_from_different_sources() {
        let tmp = tempdir().expect("tempdir");
        let menu_exe = tmp.path().join("menu").join("Ferramenta.exe");
        let path_exe = tmp.path().join("bin").join("Ferramenta.exe");
        fs::create_dir_all(menu_exe.parent().expect("pai")).expect("criar menu");
        fs::create_dir_all(path_exe.parent().expect("pai")).expect("criar bin");
        fs::write(&menu_exe, b"x").expect("criar menu exe");
        fs::write(&path_exe, b"x").expect("criar bin exe");

        let deduped = dedup_entries(vec![
            AppEntry::from_exe(path_exe, AppSource::Path),
            AppEntry::from_exe(menu_exe.clone(), AppSource::StartMenu),
        ]);

        assert_eq!(deduped.len(), 1);
        assert_eq!(deduped[0].target, menu_exe);
    }

    #[test]
    fn search_matches_by_title_and_exe_stem() {
        let tmp = tempdir().expect("tempdir");
        let code = tmp.path().join("code.exe");
        let editor = tmp.path().join("editorescritor.exe");
        fs::write(&code, b"x").expect("criar code");
        fs::write(&editor, b"x").expect("criar editor");

        let provider = provider_with(vec![
            AppEntry {
                title: "Visual Studio Code".to_string(),
                exe_stem: fold_str("code"),
                reg_alias: None,
                target: code.clone(),
                icon_path: code.clone(),
                args: None,
                working_dir: None,
                source: AppSource::StartMenu,
            },
            AppEntry {
                title: "Editor Alternativo".to_string(),
                exe_stem: fold_str("editorescritor"),
                reg_alias: None,
                target: editor.clone(),
                icon_path: editor.clone(),
                args: None,
                working_dir: None,
                source: AppSource::AppPaths,
            },
        ]);

        let by_title = run(&provider, "visual studio");
        assert!(
            by_title
                .iter()
                .any(|item| item.title == "Visual Studio Code"),
            "esperava match por título: {by_title:?}"
        );

        let by_stem = run(&provider, "code");
        let item = by_stem
            .iter()
            .find(|item| item.title == "Visual Studio Code")
            .expect("esperava match pelo nome do executável");
        assert_eq!(item.kind, ItemKind::App);
        assert_eq!(
            item.id,
            format!("app:{}", fold_str(&code.to_string_lossy()))
        );
        assert_eq!(item.icon_key, IconKey::Path(code.clone()));
        assert!(matches!(
            &item.action,
            Action::OpenPath { path, args: None, working_dir: None } if path == &code
        ));
        assert!(item.score > ItemKind::App.type_boost() + MENU_BONUS);

        let by_stem_only = run(&provider, "editorescritor");
        assert!(
            by_stem_only
                .iter()
                .any(|item| item.title == "Editor Alternativo"),
            "esperava match por exe_stem: {by_stem_only:?}"
        );
    }

    #[test]
    fn search_is_silent_outside_unified_mode() {
        let tmp = tempdir().expect("tempdir");
        let exe = tmp.path().join("MeuApp.exe");
        fs::write(&exe, b"x").expect("criar exe");

        let provider = provider_with(vec![AppEntry::from_exe(exe, AppSource::StartMenu)]);

        for query in [":app", "=1+1", "/app", "> MeuApp", "", "   "] {
            assert!(
                run(&provider, query).is_empty(),
                "modo sem apps não deve emitir itens: {query:?}"
            );
        }
        assert!(!run(&provider, "meuapp").is_empty());
    }

    #[test]
    fn parse_link_info_ignores_zero_offsets_and_network_only_flags() {
        // Monta `.lnk` com `LinkInfoFlags = 0x02` (rede, sem caminho local) e `base_ansi = 0`, `suffix_ansi = 0`.
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0x4Cu32.to_le_bytes());
        bytes.extend_from_slice(&LNK_CLSID);
        bytes.extend_from_slice(&HAS_LINK_INFO.to_le_bytes());
        bytes.extend_from_slice(&[0u8; 52]);
        let header_size: u32 = 0x1C;
        bytes.extend_from_slice(&header_size.to_le_bytes()); // size = 0x1C
        bytes.extend_from_slice(&header_size.to_le_bytes()); // header_size = 0x1C
        bytes.extend_from_slice(&2u32.to_le_bytes()); // CommonNetworkRelativeLinkAndPathSuffix
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes()); // base_ansi = 0
        bytes.extend_from_slice(&0u32.to_le_bytes());
        bytes.extend_from_slice(&0u32.to_le_bytes()); // suffix_ansi = 0

        let info = parse_lnk(&bytes).expect("parse válido sem target local");
        assert_eq!(info.target, None);

        // Mesmo com bit 0x01 ligado, `base_ansi = 0` não pode ler bytes do cabeçalho.
        bytes[LNK_HEADER_SIZE + 8..LNK_HEADER_SIZE + 12].copy_from_slice(&1u32.to_le_bytes());
        let info2 = parse_lnk(&bytes).expect("base_ansi = 0 deve retornar None em target");
        assert_eq!(info2.target, None);
    }

    #[test]
    fn lnk_entry_extracts_exe_stem_and_preserves_distinct_args() {
        let tmp = tempdir().expect("tempdir");
        let exe = tmp.path().join("notepad.exe");
        fs::write(&exe, b"x").expect("exe");
        let lnk1 = tmp.path().join("Bloco de Notas.lnk");
        let lnk2 = tmp.path().join("Bloco Dev.lnk");
        fs::write(
            &lnk1,
            synthetic_lnk(exe.to_str().unwrap(), "%USERPROFILE%", ""),
        )
        .unwrap();
        fs::write(
            &lnk2,
            synthetic_lnk(exe.to_str().unwrap(), "", "--profile dev"),
        )
        .unwrap();

        let e1 = lnk_entry(&lnk1, "Bloco de Notas");
        let e2 = lnk_entry(&lnk2, "Bloco Dev");
        assert_eq!(e1.exe_stem, "notepad");
        assert!(
            e1.working_dir
                .as_ref()
                .is_some_and(|p| !p.to_string_lossy().contains("%USERPROFILE%"))
        );

        let deduped = dedup_entries(vec![e1, e2]);
        assert_eq!(
            deduped.len(),
            2,
            "atalhos com args distintos devem coexistir"
        );
    }

    #[test]
    fn noise_filter_respects_word_boundaries_and_hyphenated_readme() {
        assert!(is_noise("Leia-me"));
        assert!(is_noise("Read Me"));
        assert!(!is_noise("Helper Tool"));
        assert!(!is_noise("Emanuel Studio"));
    }
}
