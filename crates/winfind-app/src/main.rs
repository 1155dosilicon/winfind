#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

//! Binário principal do `winfind`: CLI (`--bench-ntfs`, `--teste-usuario`, `--show`),
//! gerenciamento de threads (UI, Search Worker, NTFS Indexer), deduplicação de resultados
//! e persistência de *frecency*.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use anyhow::Result;
use winfind_core::{
    Action, CancelSource, Config, FrecencyStore, ItemKind, ParsedQuery, Provider, SearchItem,
    SystemCommand, fold_str,
};
use winfind_ntfs::NtfsIndexProvider;
use winfind_providers::{AppsProvider, CalcProvider, SystemProvider, WinRunProvider};
use winfind_win::{
    ActivationMode, AppCallbacks, StatusUpdate, UiHandle, acquire_single_instance, execute_action,
    init_process_dpi, is_admin, run_deelevation_test, run_event_loop,
};

struct SearchJob {
    query: String,
    ui_gen: u64,
    token: winfind_core::CancelToken,
}

struct AppController {
    cfg: Config,
    cancel_source: CancelSource,
    search_tx: Sender<SearchJob>,
    frecency_tx: Sender<(String, String)>,
    ntfs: NtfsIndexProvider,
    apps: Arc<AppsProvider>,
}

impl AppCallbacks for AppController {
    fn on_query_changed(&self, query: &str, generation: u64) {
        let token = self.cancel_source.next_token();
        let _ = self.search_tx.send(SearchJob {
            query: query.to_string(),
            ui_gen: generation,
            token,
        });
    }

    fn on_autocomplete(&self, raw: &str) -> Option<String> {
        WinRunProvider::autocomplete_path(raw)
    }

    fn on_activate(&self, query: &str, item: &SearchItem, mode: ActivationMode) {
        // Grava *frecency* assincronamente (zero I/O ou lock pesado na UI thread),
        // usando o texto normalizado sem prefixo (`ParsedQuery::parse(query).text`)
        // e sem poluir o banco com resultados efêmeros da calculadora.
        if mode != ActivationMode::CopyValue && item.kind != ItemKind::Calculator {
            let normalized = ParsedQuery::parse(query).text;
            let _ = self.frecency_tx.send((normalized, item.id.clone()));
        }

        // Respeita `ActivationMode` inclusive para ações internas (`ReindexNtfs`, `OpenConfig`).
        if mode == ActivationMode::CopyValue {
            let _ = execute_action(&item.action, mode, &self.cfg.terminal);
            return;
        }

        if let Action::System(SystemCommand::ReindexNtfs) = item.action {
            if matches!(mode, ActivationMode::Normal | ActivationMode::Elevated) {
                self.on_reindex();
            }
            return;
        }
        if let Action::System(SystemCommand::OpenConfig) = item.action {
            let cfg_action = Action::OpenPath {
                path: Config::config_path(),
                args: None,
                working_dir: None,
            };
            let _ = execute_action(&cfg_action, mode, &self.cfg.terminal);
            return;
        }
        let _ = execute_action(&item.action, mode, &self.cfg.terminal);
    }

    fn on_reindex(&self) {
        self.ntfs.trigger_reindex();
        let apps = Arc::clone(&self.apps);
        std::thread::Builder::new()
            .name("winfind-apps-refresh".into())
            .spawn(move || {
                apps.refresh();
            })
            .ok();
    }

    fn on_open_config(&self) {
        let _ = winfind_win::actions::open_path_deelevated(&Config::config_path(), None, None);
    }
}

/// Normaliza caminho para deduplicação consistente entre provedores (`/` -> `\`, sem `\` final).
fn normalize_dedup_path(path: &Path) -> String {
    let replaced = path.to_string_lossy().replace('/', "\\");
    let trimmed = replaced.trim_end_matches('\\');
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        fold_str(&format!("{trimmed}\\"))
    } else {
        fold_str(trimmed)
    }
}

/// Remove duplicatas entre provedores (ex.: mesmo `.exe` encontrado em Apps, WinRun e NTFS),
/// preservando o item com maior pontuação — e promovendo `ItemKind::App` (título localizado e
/// ícone real) sobre `ItemKind::Command` do WinRun quando apontam para o mesmo `.exe` sem args.
fn deduplicate_results(items: &mut Vec<SearchItem>) {
    // Se um mesmo executável (sem args) aparece como `Command` (WinRun) e `App` (AppsProvider),
    // transfere o maior score para o `App` para que ele vença a deduplicação por caminho.
    let mut best_score_by_path: HashMap<String, i64> = HashMap::new();
    let mut has_app_for_path: HashSet<String> = HashSet::new();
    for item in items.iter() {
        if let Action::OpenPath {
            path, args: None, ..
        } = &item.action
        {
            let key = normalize_dedup_path(path);
            best_score_by_path
                .entry(key.clone())
                .and_modify(|s| *s = (*s).max(item.score))
                .or_insert(item.score);
            if item.kind == ItemKind::App {
                has_app_for_path.insert(key);
            }
        }
    }
    if !has_app_for_path.is_empty() {
        for item in items.iter_mut() {
            if item.kind == ItemKind::App
                && let Action::OpenPath {
                    path, args: None, ..
                } = &item.action
            {
                let key = normalize_dedup_path(path);
                if let Some(&best) = best_score_by_path.get(&key) {
                    item.score = item.score.max(best);
                }
            }
        }
        items.sort_unstable_by(|a, b| {
            b.score
                .cmp(&a.score)
                .then_with(|| (b.kind == ItemKind::App).cmp(&(a.kind == ItemKind::App)))
                .then_with(|| a.title.cmp(&b.title))
        });
    }

    let mut seen_ids: HashSet<String> = HashSet::with_capacity(items.len());
    let mut seen_paths: HashSet<String> = HashSet::with_capacity(items.len());

    items.retain(|item| {
        if !seen_ids.insert(item.id.clone()) {
            return false;
        }
        if let Action::OpenPath {
            path, args: None, ..
        } = &item.action
        {
            let key = normalize_dedup_path(path);
            if !seen_paths.insert(key) {
                return false;
            }
        }
        true
    });
}

fn apply_display_prefs(items: &mut [SearchItem], show_extensions: bool) {
    if show_extensions {
        return;
    }
    for item in items {
        if item.kind == ItemKind::File
            && let Some((stem, _)) = item.title.rsplit_once('.')
            && !stem.is_empty()
        {
            let new_char_len = stem.chars().count();
            item.title = stem.to_string();
            // Mantém o contrato de `SearchItem::match_positions` dentro dos limites do novo `title`.
            item.match_positions
                .retain(|&pos| usize::from(pos) < new_char_len);
        }
    }
}

fn run_bench_ntfs_cli(cfg: &Config, synthetic: bool) {
    attach_console_if_needed();
    println!(
        "=== winfind --bench-ntfs{} ===",
        if synthetic { " --synthetic" } else { "" }
    );
    if !synthetic {
        println!(
            "Privilégio administrador: {}",
            if is_admin() {
                "sim"
            } else {
                "não (cairá em fallback)"
            }
        );
    }
    let queries = ["plano", "cargo.toml", "notepad", "winfind main", "/windows"];
    let report = if synthetic {
        winfind_ntfs::run_synthetic_benchmark(500_000, &queries)
    } else {
        winfind_ntfs::run_benchmark(&cfg.search, &queries)
    };
    for v in &report.volumes {
        println!(
            "  Volume {:<22} {:>8} entradas | {:>6.2} MB | carga: {:>7.1} ms",
            v.label,
            v.entries,
            v.memory_bytes as f64 / (1024.0 * 1024.0),
            v.load_ms
        );
    }
    println!(
        "Total: {} entradas | {:.2} MB RAM (arena+mapa) | carga total: {:.1} ms{}",
        report.total_entries,
        report.total_memory_bytes as f64 / (1024.0 * 1024.0),
        report.total_load_ms,
        if report.used_fallback {
            " [FALLBACK]"
        } else {
            " [NTFS MFT]"
        }
    );
    println!("Latência de busca:");
    for (q, hits, ms) in &report.query_benchmarks {
        println!(
            "  query {:<16} -> {:>2} resultados em {:>6.2} ms",
            format!("{q:?}"),
            hits,
            ms
        );
    }
}

fn attach_console_if_needed() {
    use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
    use windows_sys::Win32::System::Console::{
        ATTACH_PARENT_PROCESS, AttachConsole, GetStdHandle, STD_OUTPUT_HANDLE,
    };
    // SAFETY: consulta handle padrão; só anexa ao console pai se ainda não houver saída redirecionada.
    unsafe {
        let h = GetStdHandle(STD_OUTPUT_HANDLE);
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
enum CliCommand {
    Help,
    BenchNtfs { synthetic: bool },
    TestUser(String),
    Gui { show_on_start: bool },
}

fn parse_cli_args(args: &[String]) -> std::result::Result<CliCommand, String> {
    if args.is_empty() {
        return Ok(CliCommand::Gui {
            show_on_start: false,
        });
    }

    let mut help = false;
    let mut show = false;
    let mut bench = false;
    let mut synthetic = false;
    let mut test_user: Option<String> = None;

    let mut i = 0usize;
    while i < args.len() {
        match args[i].as_str() {
            "--help" | "-h" => help = true,
            "--show" => show = true,
            "--bench-ntfs" => bench = true,
            "--synthetic" => synthetic = true,
            "--teste-usuario" => {
                let Some(next) = args.get(i + 1) else {
                    return Err("Faltou o caminho do arquivo de saída após --teste-usuario".into());
                };
                if next.starts_with('-') || next.trim().is_empty() {
                    return Err(format!("Caminho inválido para --teste-usuario: {next:?}"));
                }
                test_user = Some(next.clone());
                i += 1;
            }
            other => {
                return Err(format!("Argumento desconhecido: {other:?}"));
            }
        }
        i += 1;
    }

    if help {
        return Ok(CliCommand::Help);
    }
    if synthetic && !bench {
        return Err("--synthetic só pode ser usado junto com --bench-ntfs".into());
    }
    let modes = usize::from(bench) + usize::from(test_user.is_some()) + usize::from(show);
    if modes > 1 {
        return Err("Combinação de flags CLI incompatível".into());
    }
    if bench {
        return Ok(CliCommand::BenchNtfs { synthetic });
    }
    if let Some(path) = test_user {
        return Ok(CliCommand::TestUser(path));
    }
    Ok(CliCommand::Gui {
        show_on_start: show,
    })
}

fn main() -> Result<()> {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let cli = match parse_cli_args(&args) {
        Ok(cmd) => cmd,
        Err(msg) => {
            attach_console_if_needed();
            eprintln!("Erro: {msg}");
            eprintln!(
                "Uso: winfind.exe [--show] [--bench-ntfs [--synthetic]] [--teste-usuario <arquivo>]"
            );
            std::process::exit(2);
        }
    };

    let show_on_start = match cli {
        CliCommand::Help => {
            attach_console_if_needed();
            println!(
                "winfind {} — Launcher rápido e indexador NTFS",
                env!("CARGO_PKG_VERSION")
            );
            println!(
                "Uso: winfind.exe [--show] [--bench-ntfs [--synthetic]] [--teste-usuario <arquivo>]"
            );
            return Ok(());
        }
        CliCommand::BenchNtfs { synthetic } => {
            // Não cria/modifica `%LOCALAPPDATA%\winfind\config.toml` ao rodar benchmark CLI.
            let cfg = if synthetic {
                Config::default()
            } else {
                Config::load_from_path(&Config::config_path()).unwrap_or_default()
            };
            run_bench_ntfs_cli(&cfg, synthetic);
            return Ok(());
        }
        CliCommand::TestUser(out_path) => {
            if let Err(err) = run_deelevation_test(&out_path) {
                attach_console_if_needed();
                eprintln!("Falha em --teste-usuario: {err}");
                std::process::exit(1);
            }
            return Ok(());
        }
        CliCommand::Gui { show_on_start } => show_on_start,
    };

    init_process_dpi();

    let Some(_instance) = acquire_single_instance() else {
        // Outra instância já está ativa e recebeu sinal para se exibir.
        return Ok(());
    };

    let cfg = Config::load_or_create();
    let ui_handle = UiHandle::new();
    let frecency = Arc::new(Mutex::new(FrecencyStore::load(&Config::frecency_path())));
    let cancel_source = CancelSource::new();
    let (search_tx, search_rx) = mpsc::channel::<SearchJob>();
    let (frecency_tx, frecency_rx) = mpsc::channel::<(String, String)>();

    // Thread dedicada para gravar *frecency* sem bloquear a UI thread nem segurar o Mutex em I/O.
    {
        let frec = Arc::clone(&frecency);
        std::thread::Builder::new()
            .name("winfind-frecency-io".into())
            .spawn(move || {
                while let Ok((query, item_id)) = frecency_rx.recv() {
                    let snapshot = {
                        let Ok(mut store) = frec.lock() else {
                            continue;
                        };
                        store.record_now(&query, &item_id);
                        store.clone()
                    };
                    let _ = snapshot.save(&Config::frecency_path());
                }
            })
            .ok();
    }

    // Posta o status inicial ANTES de disparar `ntfs.start_background()` para impedir que
    // uma indexação rápida seja sobrescrita tardiamente por "Indexando...".
    let admin_str = if is_admin() {
        "admin"
    } else {
        "usuário padrão"
    };
    ui_handle.post_status(StatusUpdate {
        status_badge: "Indexando...".into(),
        footer_status: format!("winfind ({admin_str})"),
        tray_tooltip: format!("winfind — Inicializando ({admin_str})"),
        tray_menu_status: format!("winfind — Inicializando ({admin_str})"),
    });

    let ntfs = NtfsIndexProvider::new(cfg.search.clone());
    {
        let ui_status = ui_handle.clone();
        ntfs.set_status_listener(Arc::new(move |st| {
            let badge = if st.indexing {
                "Indexando...".into()
            } else if st.fallback_active && !st.ntfs_active {
                "Fallback".into()
            } else {
                String::new()
            };
            ui_status.post_status(StatusUpdate {
                status_badge: badge,
                footer_status: st.short_label(),
                tray_tooltip: st.tray_tooltip(),
                tray_menu_status: st.tray_tooltip(),
            });
        }));
    }
    ntfs.start_background();

    // Carrega aplicativos (Menu Iniciar + Registro + PATH) em background para startup instantâneo.
    let apps = Arc::new(AppsProvider::new_deferred());
    {
        let apps_bg = Arc::clone(&apps);
        std::thread::Builder::new()
            .name("winfind-apps-init".into())
            .spawn(move || {
                apps_bg.refresh();
            })
            .ok();
    }

    let providers: Vec<Arc<dyn Provider>> = vec![
        Arc::new(CalcProvider::new()),
        Arc::new(SystemProvider::new()),
        Arc::new(WinRunProvider::new()),
        Arc::clone(&apps) as Arc<dyn Provider>,
        Arc::new(ntfs.clone()),
    ];

    // Thread dedicada de busca com coalescência de fila, cancelamento cooperativo e frecency.
    {
        let ui = ui_handle.clone();
        let frec = Arc::clone(&frecency);
        let max_results = cfg.search.max_results;
        let show_extensions = cfg.appearance.show_extensions;
        std::thread::Builder::new()
            .name("winfind-search".into())
            .spawn(move || {
                while let Ok(mut job) = search_rx.recv() {
                    while let Ok(newer) = search_rx.try_recv() {
                        job = newer;
                    }
                    if job.token.is_cancelled() {
                        continue;
                    }
                    let t0 = Instant::now();
                    let parsed = ParsedQuery::parse(&job.query);
                    let mut results = Vec::with_capacity(64);
                    for provider in &providers {
                        if job.token.is_cancelled() {
                            break;
                        }
                        provider.search(&parsed, &job.token, &mut results);
                    }
                    if job.token.is_cancelled() {
                        continue;
                    }
                    if let Ok(store) = frec.lock() {
                        let now = FrecencyStore::now_secs();
                        let prepared = store.prepare_query(&parsed.text, now);
                        for item in &mut results {
                            item.score += prepared.boost(&item.id);
                        }
                    }
                    results.sort_unstable_by(|a, b| {
                        b.score.cmp(&a.score).then_with(|| a.title.cmp(&b.title))
                    });
                    deduplicate_results(&mut results);
                    results.truncate(max_results);
                    apply_display_prefs(&mut results, show_extensions);
                    ui.post_results(job.ui_gen, results, t0.elapsed().as_secs_f32() * 1000.0);
                }
            })
            .ok();
    }

    let controller = Arc::new(AppController {
        cfg: cfg.clone(),
        cancel_source,
        search_tx,
        frecency_tx,
        ntfs: ntfs.clone(),
        apps,
    });

    run_event_loop(cfg, ui_handle, controller, show_on_start)?;
    ntfs.stop();
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use winfind_core::{BuiltinIcon, IconKey};

    use super::*;

    #[test]
    fn deduplicates_same_path_keeping_higher_score() {
        let path = PathBuf::from(r"C:\Windows\System32\notepad.exe");
        let mut items = vec![
            SearchItem {
                id: "app:notepad".into(),
                title: "Bloco de Notas".into(),
                subtitle: "App".into(),
                kind: ItemKind::App,
                score: 900,
                match_positions: vec![],
                action: Action::OpenPath {
                    path: path.clone(),
                    args: None,
                    working_dir: None,
                },
                icon_key: IconKey::Path(path.clone()),
            },
            SearchItem {
                id: r"fs:c:\windows\system32\notepad.exe".into(),
                title: "notepad.exe".into(),
                subtitle: r"C:\Windows\System32".into(),
                kind: ItemKind::File,
                score: 300,
                match_positions: vec![],
                action: Action::OpenPath {
                    path: path.clone(),
                    args: None,
                    working_dir: None,
                },
                icon_key: IconKey::Builtin(BuiltinIcon::File),
            },
        ];
        deduplicate_results(&mut items);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].kind, ItemKind::App);
    }

    #[test]
    fn deduplicate_normalizes_slashes_and_prefers_app_over_winrun_command() {
        let p1 = PathBuf::from("C:/Windows/");
        let p2 = PathBuf::from(r"C:\Windows");
        let mut folders = vec![
            SearchItem {
                id: "winrun:path:c:/windows/".into(),
                title: "Windows".into(),
                subtitle: "Pasta".into(),
                kind: ItemKind::Folder,
                score: 2600,
                match_positions: vec![],
                action: Action::OpenPath {
                    path: p1,
                    args: None,
                    working_dir: None,
                },
                icon_key: IconKey::Folder,
            },
            SearchItem {
                id: r"fs:c:\windows".into(),
                title: "Windows".into(),
                subtitle: "C:\\".into(),
                kind: ItemKind::Folder,
                score: 500,
                match_positions: vec![],
                action: Action::OpenPath {
                    path: p2,
                    args: None,
                    working_dir: None,
                },
                icon_key: IconKey::Folder,
            },
        ];
        deduplicate_results(&mut folders);
        assert_eq!(folders.len(), 1);

        let exe = PathBuf::from(r"C:\Windows\System32\notepad.exe");
        let mut apps = vec![
            SearchItem {
                id: "winrun:cmd:notepad".into(),
                title: "notepad".into(),
                subtitle: "Comando".into(),
                kind: ItemKind::Command,
                score: 1800,
                match_positions: vec![],
                action: Action::OpenPath {
                    path: exe.clone(),
                    args: None,
                    working_dir: None,
                },
                icon_key: IconKey::Builtin(BuiltinIcon::Terminal),
            },
            SearchItem {
                id: r"app:c:\windows\system32\notepad.exe".into(),
                title: "Bloco de Notas".into(),
                subtitle: "App".into(),
                kind: ItemKind::App,
                score: 900,
                match_positions: vec![],
                action: Action::OpenPath {
                    path: exe.clone(),
                    args: None,
                    working_dir: None,
                },
                icon_key: IconKey::Path(exe),
            },
        ];
        deduplicate_results(&mut apps);
        assert_eq!(apps.len(), 1);
        assert_eq!(apps[0].kind, ItemKind::App);
        assert_eq!(apps[0].title, "Bloco de Notas");
        assert_eq!(apps[0].score, 1800);
    }

    #[test]
    fn apply_display_prefs_filters_out_of_bounds_match_positions() {
        let mut items = vec![SearchItem {
            id: "fs:a".into(),
            title: "nota.txt".into(),
            subtitle: r"C:\".into(),
            kind: ItemKind::File,
            score: 100,
            match_positions: vec![0, 3, 5, 7],
            action: Action::OpenPath {
                path: PathBuf::from(r"C:\nota.txt"),
                args: None,
                working_dir: None,
            },
            icon_key: IconKey::Builtin(BuiltinIcon::File),
        }];
        apply_display_prefs(&mut items, false);
        assert_eq!(items[0].title, "nota");
        assert_eq!(items[0].match_positions, vec![0, 3]);
    }

    #[test]
    fn parse_cli_args_rejects_unknown_and_misused_flags() {
        let s = |v: &[&str]| -> Vec<String> { v.iter().map(|x| (*x).to_string()).collect() };
        assert_eq!(
            parse_cli_args(&s(&[])),
            Ok(CliCommand::Gui {
                show_on_start: false
            })
        );
        assert_eq!(
            parse_cli_args(&s(&["--show"])),
            Ok(CliCommand::Gui {
                show_on_start: true
            })
        );
        assert_eq!(
            parse_cli_args(&s(&["--bench-ntfs", "--synthetic"])),
            Ok(CliCommand::BenchNtfs { synthetic: true })
        );
        assert_eq!(
            parse_cli_args(&s(&["--teste-usuario", r"C:\temp\out.txt"])),
            Ok(CliCommand::TestUser(r"C:\temp\out.txt".into()))
        );
        assert!(parse_cli_args(&s(&["--synthetic"])).is_err());
        assert!(parse_cli_args(&s(&["--teste-usuario", "--show"])).is_err());
        assert!(parse_cli_args(&s(&["--desconhecida"])).is_err());
    }
}
