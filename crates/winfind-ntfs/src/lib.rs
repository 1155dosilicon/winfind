//! Motor de indexação NTFS direta (MFT + USN Journal) e fallback automático de diretórios.

pub mod arena;
pub mod error;
pub mod fallback;
pub mod volume;

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use winfind_core::{CancelToken, ParsedQuery, Provider, QueryMode, SearchConfig, SearchItem};

use crate::arena::{VolumeIndex, normalize_dir_pattern};
use crate::error::NtfsError;
use crate::fallback::{FallbackState, spawn_fallback_watchers};
use crate::volume::{
    OwnedEvent, StopSignal, UsnEvent, detect_non_ntfs_explicit_roots, detect_ntfs_volumes,
    open_volume, scan_volume_mft_with_stop, wait_usn_batch,
};

/// Estado resumido do índice NTFS para UI, tooltip da bandeja e diagnósticos.
#[derive(Debug, Clone, Default)]
pub struct IndexStatus {
    pub volumes: Vec<String>,
    pub total_entries: usize,
    pub memory_bytes: usize,
    pub ntfs_active: bool,
    pub fallback_active: bool,
    pub indexing: bool,
    pub warning: Option<String>,
}

impl IndexStatus {
    /// Texto curto exibido no rodapé da janela.
    pub fn short_label(&self) -> String {
        if self.indexing && self.total_entries == 0 {
            return "Indexando...".into();
        }
        let count_str = format_count(self.total_entries);
        if self.ntfs_active && self.fallback_active {
            format!(
                "{count_str} arquivos ({} + fallback)",
                self.volumes.join(", ")
            )
        } else if self.ntfs_active {
            format!("{count_str} arquivos ({})", self.volumes.join(", "))
        } else if self.fallback_active {
            format!("{count_str} arquivos (fallback)")
        } else {
            "Índice vazio".into()
        }
    }

    /// Tooltip completo exibido na bandeja do sistema.
    pub fn tray_tooltip(&self) -> String {
        if self.indexing && self.total_entries == 0 {
            return "winfind — Indexando volumes NTFS...".into();
        }
        if self.ntfs_active {
            let mut tip = format!(
                "winfind — NTFS ativo ({}): {} entradas",
                self.volumes.join(", "),
                format_count(self.total_entries)
            );
            if let Some(warn) = &self.warning {
                tip.push_str(" — ");
                tip.push_str(warn);
            }
            tip
        } else if let Some(warn) = &self.warning {
            format!("winfind — {warn}")
        } else {
            format!(
                "winfind — Modo fallback ({} entradas)",
                format_count(self.total_entries)
            )
        }
    }
}

fn format_count(n: usize) -> String {
    if n >= 999_500 {
        format!("{:.1}M", n as f64 / 1_000_000.0)
    } else if n >= 1_000 {
        format!("{:.0}k", n as f64 / 1_000.0)
    } else {
        n.to_string()
    }
}

pub type StatusListener = Arc<dyn Fn(IndexStatus) + Send + Sync>;

struct SharedEngine {
    cfg: SearchConfig,
    excluded_lower: Vec<String>,
    deprioritized_lower: Vec<String>,
    ntfs_volumes: RwLock<Vec<Arc<RwLock<VolumeIndex>>>>,
    fallback: Arc<RwLock<Option<FallbackState>>>,
    status: RwLock<IndexStatus>,
    stop_signal: Mutex<StopSignal>,
    /// Geração monotônica de indexação: impede que reindexações antigas sobrescrevam snapshots novos.
    index_gen: AtomicU64,
    /// Serializa a publicação do índice/watchers entre reindexações concorrentes.
    reindex_lock: Mutex<()>,
    on_status_change: Mutex<Option<StatusListener>>,
}

/// Provedor de arquivos e pastas sustentado por MFT + USN Journal (ou fallback sem admin).
#[derive(Clone)]
pub struct NtfsIndexProvider {
    inner: Arc<SharedEngine>,
}

impl NtfsIndexProvider {
    pub fn new(cfg: SearchConfig) -> Self {
        let excluded_lower = cfg
            .excluded_dirs
            .iter()
            .map(|s| normalize_dir_pattern(s))
            .filter(|s| !s.is_empty())
            .collect();
        let deprioritized_lower = cfg
            .deprioritized_dirs
            .iter()
            .map(|s| normalize_dir_pattern(s))
            .filter(|s| !s.is_empty())
            .collect();
        Self {
            inner: Arc::new(SharedEngine {
                cfg,
                excluded_lower,
                deprioritized_lower,
                ntfs_volumes: RwLock::new(Vec::new()),
                fallback: Arc::new(RwLock::new(None)),
                status: RwLock::new(IndexStatus {
                    indexing: true,
                    ..Default::default()
                }),
                stop_signal: Mutex::new(StopSignal::new()),
                index_gen: AtomicU64::new(0),
                reindex_lock: Mutex::new(()),
                on_status_change: Mutex::new(None),
            }),
        }
    }

    /// Registra callback chamado sempre que o status da indexação muda.
    pub fn set_status_listener(&self, listener: StatusListener) {
        if let Ok(mut slot) = self.inner.on_status_change.lock() {
            *slot = Some(listener);
        }
    }

    /// Retorna snapshot atual do status do índice.
    pub fn status(&self) -> IndexStatus {
        self.inner
            .status
            .read()
            .map(|s| s.clone())
            .unwrap_or_default()
    }

    /// Inicia a carga da MFT (ou fallback) e os watchers em tempo real em background.
    pub fn start_background(&self) {
        let engine = Arc::clone(&self.inner);
        std::thread::Builder::new()
            .name("winfind-ntfs-init".into())
            .spawn(move || {
                run_full_index(&engine);
            })
            .ok();
    }

    /// Para watchers antigos e dispara uma reindexação completa em background.
    pub fn trigger_reindex(&self) {
        self.start_background();
    }

    /// Sinaliza parada limpa dos watchers de volume/fallback.
    pub fn stop(&self) {
        if let Ok(guard) = self.inner.stop_signal.lock() {
            guard.trigger();
        }
    }
}

impl Provider for NtfsIndexProvider {
    fn name(&self) -> &str {
        "ntfs"
    }

    fn search(&self, q: &ParsedQuery, cancel: &CancelToken, out: &mut Vec<SearchItem>) {
        if !matches!(q.mode, QueryMode::Unified | QueryMode::Folders) {
            return;
        }
        if cancel.is_cancelled() {
            return;
        }

        let max_per_source = self.inner.cfg.max_results.max(24);
        let vols: Vec<Arc<RwLock<VolumeIndex>>> = self
            .inner
            .ntfs_volumes
            .read()
            .map(|v| v.clone())
            .unwrap_or_default();

        for vol in &vols {
            if cancel.is_cancelled() {
                return;
            }
            if let Ok(guard) = vol.read() {
                guard.search(
                    q,
                    cancel,
                    &self.inner.excluded_lower,
                    &self.inner.deprioritized_lower,
                    max_per_source,
                    out,
                );
            }
        }

        if !cancel.is_cancelled()
            && let Ok(guard) = self.inner.fallback.read()
            && let Some(fb) = guard.as_ref()
        {
            fb.index.search(
                q,
                cancel,
                &self.inner.excluded_lower,
                &self.inner.deprioritized_lower,
                max_per_source,
                out,
            );
        }
    }

    fn refresh(&self) {
        self.trigger_reindex();
    }
}

fn publish_status(engine: &SharedEngine, st: IndexStatus) {
    if let Ok(mut guard) = engine.status.write() {
        *guard = st.clone();
    }
    if let Ok(listener) = engine.on_status_change.lock()
        && let Some(cb) = listener.as_ref()
    {
        cb(st);
    }
}

fn recompute_and_publish_status(engine: &SharedEngine, indexing: bool, warning: Option<String>) {
    let mut volumes = Vec::new();
    let mut total_entries = 0usize;
    let mut memory_bytes = 0usize;
    let mut ntfs_active = false;
    let mut fallback_active = false;

    if let Ok(vols) = engine.ntfs_volumes.read() {
        for v in vols.iter() {
            if let Ok(g) = v.read() {
                ntfs_active = true;
                volumes.push(g.label.clone());
                total_entries += g.live_len();
                memory_bytes += g.memory_bytes();
            }
        }
    }
    if let Ok(fb) = engine.fallback.read()
        && let Some(state) = fb.as_ref()
    {
        fallback_active = true;
        total_entries += state.index.live_len();
        memory_bytes += state.index.memory_bytes();
    }

    publish_status(
        engine,
        IndexStatus {
            volumes,
            total_entries,
            memory_bytes,
            ntfs_active,
            fallback_active,
            indexing,
            warning,
        },
    );
}

fn current_warning(engine: &SharedEngine) -> Option<String> {
    engine.status.read().ok().and_then(|s| s.warning.clone())
}

fn drive_letter_of_path(path: &Path) -> Option<char> {
    let s = path.to_string_lossy();
    let bytes = s.as_bytes();
    if bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':' {
        Some((bytes[0] as char).to_ascii_uppercase())
    } else {
        None
    }
}

fn run_full_index(engine: &Arc<SharedEngine>) {
    // Marca nova geração e sinaliza parada imediata de qualquer scan/watcher anterior.
    let my_gen = engine.index_gen.fetch_add(1, Ordering::AcqRel) + 1;
    let stop = {
        let mut guard = engine.stop_signal.lock().unwrap_or_else(|e| e.into_inner());
        guard.trigger();
        let next = StopSignal::new();
        *guard = next.clone();
        next
    };

    // Serializa execução para evitar publicação fora de ordem em `trigger_reindex()` concorrentes.
    let _serial = engine
        .reindex_lock
        .lock()
        .unwrap_or_else(|e| e.into_inner());

    if stop.is_stopped() || engine.index_gen.load(Ordering::Acquire) != my_gen {
        return;
    }

    recompute_and_publish_status(engine, true, None);

    let letters = detect_ntfs_volumes(&engine.cfg.index_volumes);
    let mut loaded: Vec<(char, Arc<RwLock<VolumeIndex>>)> = Vec::new();
    let mut any_denied = false;

    for letter in letters {
        if stop.is_stopped() || engine.index_gen.load(Ordering::Acquire) != my_gen {
            return;
        }
        match scan_volume_mft_with_stop(letter, Some(&stop)) {
            Ok(vol) => {
                if stop.is_stopped() || engine.index_gen.load(Ordering::Acquire) != my_gen {
                    return;
                }
                loaded.push((letter, Arc::new(RwLock::new(vol))));
            }
            Err(NtfsError::AccessDenied { .. }) => {
                any_denied = true;
            }
            Err(_) => {}
        }
    }

    if stop.is_stopped() || engine.index_gen.load(Ordering::Acquire) != my_gen {
        return;
    }

    if !loaded.is_empty() {
        let loaded_letters: Vec<char> = loaded.iter().map(|(l, _)| *l).collect();

        // Suporte híbrido para volumes não-NTFS (FAT32/exFAT/pendrives/UNC):
        // inclui pastas de `fallback_dirs` que estejam fora dos volumes NTFS indexados e
        // volumes não-NTFS citados explicitamente em `index_volumes`.
        let mut extra_fallback_roots: Vec<PathBuf> = engine
            .cfg
            .fallback_dirs
            .iter()
            .filter(|dir| {
                dir.is_dir()
                    && drive_letter_of_path(dir).is_none_or(|l| !loaded_letters.contains(&l))
            })
            .cloned()
            .collect();
        for non_ntfs in detect_non_ntfs_explicit_roots(&engine.cfg.index_volumes) {
            if !extra_fallback_roots.contains(&non_ntfs) {
                extra_fallback_roots.push(non_ntfs);
            }
        }

        let extra_fb = if !extra_fallback_roots.is_empty() {
            let fb = FallbackState::scan_dirs_with_stop(
                &extra_fallback_roots,
                &engine.excluded_lower,
                Some(&stop),
            );
            if stop.is_stopped() || engine.index_gen.load(Ordering::Acquire) != my_gen {
                return;
            }
            Some(fb)
        } else {
            None
        };

        if let Ok(mut guard) = engine.ntfs_volumes.write() {
            *guard = loaded.iter().map(|(_, v)| Arc::clone(v)).collect();
        }
        if let Ok(mut fb) = engine.fallback.write() {
            *fb = extra_fb;
        }
        let warn = if any_denied {
            Some("Alguns volumes NTFS exigem privilégio admin".into())
        } else {
            None
        };
        recompute_and_publish_status(engine, false, warn);

        // Inicia uma thread dedicada de USN Journal por volume NTFS indexado.
        for (letter, vol_arc) in loaded {
            let eng = Arc::clone(engine);
            let stop_v = stop.clone();
            std::thread::Builder::new()
                .name(format!("winfind-usn-{letter}"))
                .spawn(move || {
                    watch_usn_volume(letter, vol_arc, eng, stop_v);
                })
                .ok();
        }
        if !extra_fallback_roots.is_empty() {
            let eng_fb = Arc::clone(engine);
            let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
                recompute_and_publish_status(&eng_fb, false, current_warning(&eng_fb));
            });
            spawn_fallback_watchers(
                extra_fallback_roots,
                engine.excluded_lower.clone(),
                Arc::clone(&engine.fallback),
                on_change,
                stop,
            );
        }
        return;
    }

    // Fallback automático (sem admin ou sem volumes NTFS acessíveis).
    let warning = if any_denied {
        Some("Modo fallback (sem admin — pastas configuradas)".into())
    } else {
        Some("Modo fallback (nenhum volume NTFS disponível)".into())
    };
    let mut fb_roots = engine.cfg.fallback_dirs.clone();
    for non_ntfs in detect_non_ntfs_explicit_roots(&engine.cfg.index_volumes) {
        if !fb_roots.contains(&non_ntfs) {
            fb_roots.push(non_ntfs);
        }
    }
    let fb_state =
        FallbackState::scan_dirs_with_stop(&fb_roots, &engine.excluded_lower, Some(&stop));
    if stop.is_stopped() || engine.index_gen.load(Ordering::Acquire) != my_gen {
        return;
    }
    if let Ok(mut guard) = engine.fallback.write() {
        *guard = Some(fb_state);
    }
    if let Ok(mut guard) = engine.ntfs_volumes.write() {
        guard.clear();
    }
    recompute_and_publish_status(engine, false, warning);
    let eng_fb = Arc::clone(engine);
    let on_change: Arc<dyn Fn() + Send + Sync> = Arc::new(move || {
        recompute_and_publish_status(&eng_fb, false, current_warning(&eng_fb));
    });
    spawn_fallback_watchers(
        fb_roots,
        engine.excluded_lower.clone(),
        Arc::clone(&engine.fallback),
        on_change,
        stop,
    );
}

fn watch_usn_volume(
    letter: char,
    vol_arc: Arc<RwLock<VolumeIndex>>,
    engine: Arc<SharedEngine>,
    stop: StopSignal,
) {
    let label = format!("{letter}:");
    let (mut journal_id, mut start_usn) = match vol_arc.read() {
        Ok(v) => (v.journal_id, v.last_usn),
        Err(_) => return,
    };
    if journal_id == 0 {
        return;
    }

    let Ok(mut handle) = open_volume(letter, true) else {
        return;
    };
    let Some(io_event) = OwnedEvent::new_manual_reset() else {
        return;
    };

    let mut buf = vec![0u64; 8192]; // 64 KiB
    let mut last_status_publish = Instant::now();
    let mut consecutive_errors = 0u32;

    while !stop.is_stopped() {
        if journal_id == 0 {
            if stop.wait_timeout(2_000) {
                break;
            }
            if let Ok(fresh) = scan_volume_mft_with_stop(letter, Some(&stop))
                && !stop.is_stopped()
            {
                journal_id = fresh.journal_id;
                start_usn = fresh.last_usn;
                if let Ok(mut vol) = vol_arc.write() {
                    *vol = fresh;
                }
                recompute_and_publish_status(&engine, false, current_warning(&engine));
            }
            continue;
        }

        match wait_usn_batch(
            &handle,
            &label,
            journal_id,
            &mut start_usn,
            &stop,
            &io_event,
            &mut buf,
        ) {
            Ok(events) => {
                consecutive_errors = 0;
                if events.is_empty() {
                    continue;
                }
                let mut count_changed = false;
                if let Ok(mut vol) = vol_arc.write() {
                    let before_len = vol.live_len();
                    for ev in events {
                        match ev {
                            UsnEvent::Upsert {
                                file_ref,
                                parent_ref,
                                name,
                                is_dir,
                            } => {
                                vol.upsert(file_ref, parent_ref, &name, is_dir);
                            }
                            UsnEvent::Delete { file_ref } => {
                                vol.remove(file_ref);
                            }
                            UsnEvent::HardLinkChange {
                                file_ref,
                                parent_ref,
                                name,
                                is_dir,
                            } => {
                                if let Some(path) =
                                    vol.reconstruct_path_for_parent(parent_ref, &name)
                                {
                                    if Path::new(&path).exists() {
                                        vol.upsert_hardlink(file_ref, parent_ref, &name, is_dir);
                                    } else {
                                        vol.remove_hardlink(file_ref, parent_ref, &name);
                                    }
                                }
                            }
                        }
                    }
                    vol.last_usn = start_usn;
                    count_changed = vol.live_len() != before_len;
                }
                if count_changed && last_status_publish.elapsed() >= Duration::from_secs(2) {
                    last_status_publish = Instant::now();
                    recompute_and_publish_status(&engine, false, current_warning(&engine));
                }
            }
            Err(NtfsError::JournalReset { .. }) => {
                consecutive_errors = 0;
                // Journal girou ou mudou de `UsnJournalID`: recarrega este volume e reabre handle se necessário.
                if let Ok(fresh) = scan_volume_mft_with_stop(letter, Some(&stop))
                    && !stop.is_stopped()
                {
                    journal_id = fresh.journal_id;
                    start_usn = fresh.last_usn;
                    if let Ok(mut vol) = vol_arc.write() {
                        *vol = fresh;
                    }
                    if let Ok(reopened) = open_volume(letter, true) {
                        handle = reopened;
                    }
                    recompute_and_publish_status(&engine, false, current_warning(&engine));
                } else if stop.wait_timeout(2_000) {
                    break;
                }
            }
            Err(_) => {
                consecutive_errors = consecutive_errors.saturating_add(1);
                if stop.wait_timeout(2_000) {
                    break;
                }
                // Tenta reabrir o handle caso o volume tenha sido desmontado/remontado.
                if consecutive_errors >= 2
                    && let Ok(reopened) = open_volume(letter, true)
                {
                    handle = reopened;
                }
            }
        }
    }
}

/// Relatório detalhado gerado pelo subcomando `--bench-ntfs`.
#[derive(Debug, Clone)]
pub struct BenchReport {
    pub volumes: Vec<VolumeBench>,
    pub used_fallback: bool,
    pub total_entries: usize,
    pub total_memory_bytes: usize,
    pub total_load_ms: f64,
    pub query_benchmarks: Vec<(String, usize, f64)>,
}

#[derive(Debug, Clone)]
pub struct VolumeBench {
    pub label: String,
    pub entries: usize,
    pub memory_bytes: usize,
    pub load_ms: f64,
}

/// Executa o benchmark completo (`--bench-ntfs`) nos volumes NTFS reais (ou fallback se sem admin).
pub fn run_benchmark(cfg: &SearchConfig, sample_queries: &[&str]) -> BenchReport {
    let excluded_lower: Vec<String> = cfg
        .excluded_dirs
        .iter()
        .map(|s| normalize_dir_pattern(s))
        .filter(|s| !s.is_empty())
        .collect();
    let deprioritized_lower: Vec<String> = cfg
        .deprioritized_dirs
        .iter()
        .map(|s| normalize_dir_pattern(s))
        .filter(|s| !s.is_empty())
        .collect();

    let letters = detect_ntfs_volumes(&cfg.index_volumes);
    let mut vol_indices = Vec::new();
    let mut vol_reports = Vec::new();
    let mut any_denied = false;
    let t_total = Instant::now();

    for letter in letters {
        let t0 = Instant::now();
        match scan_volume_mft_with_stop(letter, None) {
            Ok(vol) => {
                let load_ms = t0.elapsed().as_secs_f64() * 1000.0;
                vol_reports.push(VolumeBench {
                    label: vol.label.clone(),
                    entries: vol.live_len(),
                    memory_bytes: vol.memory_bytes(),
                    load_ms,
                });
                vol_indices.push(vol);
            }
            Err(NtfsError::AccessDenied { .. }) => {
                any_denied = true;
            }
            Err(_) => {}
        }
    }

    let mut used_fallback = false;
    if vol_indices.is_empty() {
        used_fallback = true;
        let t0 = Instant::now();
        let fb = FallbackState::scan_dirs(&cfg.fallback_dirs, &excluded_lower);
        let load_ms = t0.elapsed().as_secs_f64() * 1000.0;
        let label = if any_denied {
            "Fallback (sem admin)"
        } else {
            "Fallback (sem volume NTFS)"
        };
        vol_reports.push(VolumeBench {
            label: label.into(),
            entries: fb.index.live_len(),
            memory_bytes: fb.index.memory_bytes(),
            load_ms,
        });
        vol_indices.push(fb.index);
    }

    let total_load_ms = t_total.elapsed().as_secs_f64() * 1000.0;
    let total_entries: usize = vol_reports.iter().map(|v| v.entries).sum();
    let total_memory_bytes: usize = vol_reports.iter().map(|v| v.memory_bytes).sum();

    let mut query_benchmarks = Vec::new();
    let never = CancelToken::never();
    for &raw in sample_queries {
        let parsed = ParsedQuery::parse(raw);
        let tq = Instant::now();
        let mut results = Vec::with_capacity(64);
        for vol in &vol_indices {
            vol.search(
                &parsed,
                &never,
                &excluded_lower,
                &deprioritized_lower,
                cfg.max_results,
                &mut results,
            );
        }
        results.sort_unstable_by_key(|a| std::cmp::Reverse(a.score));
        results.truncate(cfg.max_results);
        let q_ms = tq.elapsed().as_secs_f64() * 1000.0;
        query_benchmarks.push((raw.to_string(), results.len(), q_ms));
    }

    BenchReport {
        volumes: vol_reports,
        used_fallback,
        total_entries,
        total_memory_bytes,
        total_load_ms,
        query_benchmarks,
    }
}

/// Benchmark sintético em memória (ex.: 500k arquivos) para validar orçamento de RAM e latência
/// mesmo sem privilégio de administrador.
pub fn run_synthetic_benchmark(count: usize, sample_queries: &[&str]) -> BenchReport {
    use crate::arena::NTFS_ROOT_MFT_INDEX;

    let t0 = Instant::now();
    let mut vol = VolumeIndex::with_capacity("SIM:".into(), "C:".into(), true, count);
    let root = NTFS_ROOT_MFT_INDEX | (5u64 << 48);
    let top_dirs = [
        "Users",
        "Program Files",
        "Windows",
        "Projects",
        "Games",
        "Documents",
        "Tools",
        "Media",
    ];
    let mut dir_refs = Vec::new();
    let mut next_ref = 100u64;
    for d in top_dirs {
        vol.upsert(next_ref, root, d, true);
        dir_refs.push(next_ref);
        next_ref += 1;
    }
    let sub_dirs = [
        "src", "assets", "bin", "docs", "winfind", "roleta", "cache", "configs",
    ];
    let mut leaf_dirs = Vec::new();
    for &parent in &dir_refs {
        for s in sub_dirs {
            vol.upsert(next_ref, parent, s, true);
            leaf_dirs.push(next_ref);
            next_ref += 1;
        }
    }
    let exts = [
        "rs", "toml", "md", "exe", "dll", "png", "json", "txt", "ps1", "log",
    ];
    let stems = [
        "main", "config", "window", "render", "index", "readme", "plano", "cargo", "utils",
        "handler", "notepad", "service", "module", "packet", "shader", "driver",
    ];
    let remaining = count.saturating_sub(vol.live_len());
    for i in 0..remaining {
        let parent = leaf_dirs[(i / stems.len()) % leaf_dirs.len()];
        let name = if i == remaining / 2 {
            "PLANO.md".to_string()
        } else {
            format!(
                "{}_{:06}.{}",
                stems[i % stems.len()],
                i,
                exts[i % exts.len()]
            )
        };
        vol.upsert(next_ref, parent, &name, false);
        next_ref += 1;
    }
    vol.shrink_to_fit();
    let load_ms = t0.elapsed().as_secs_f64() * 1000.0;

    let entries = vol.live_len();
    let memory_bytes = vol.memory_bytes();
    let mut query_benchmarks = Vec::new();
    let never = CancelToken::never();
    for &raw in sample_queries {
        let parsed = ParsedQuery::parse(raw);
        let tq = Instant::now();
        let mut results = Vec::with_capacity(64);
        vol.search(&parsed, &never, &[], &[], 30, &mut results);
        results.sort_unstable_by_key(|a| std::cmp::Reverse(a.score));
        results.truncate(30);
        let q_ms = tq.elapsed().as_secs_f64() * 1000.0;
        query_benchmarks.push((raw.to_string(), results.len(), q_ms));
    }

    BenchReport {
        volumes: vec![VolumeBench {
            label: format!("Sintético ({entries})"),
            entries,
            memory_bytes,
            load_ms,
        }],
        used_fallback: false,
        total_entries: entries,
        total_memory_bytes: memory_bytes,
        total_load_ms: load_ms,
        query_benchmarks,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn format_count_avoids_1000k_boundary() {
        assert_eq!(format_count(999), "999");
        assert_eq!(format_count(1_000), "1k");
        assert_eq!(format_count(999_499), "999k");
        assert_eq!(format_count(999_600), "1.0M");
        assert_eq!(format_count(1_500_000), "1.5M");
    }

    #[test]
    fn tray_tooltip_includes_warning_when_ntfs_active() {
        let st = IndexStatus {
            volumes: vec!["C:".into()],
            total_entries: 12_000,
            memory_bytes: 0,
            ntfs_active: true,
            fallback_active: false,
            indexing: false,
            warning: Some("Alguns volumes NTFS exigem privilégio admin".into()),
        };
        let tip = st.tray_tooltip();
        assert!(tip.contains("NTFS ativo"));
        assert!(tip.contains("privilégio admin"));
    }
}
