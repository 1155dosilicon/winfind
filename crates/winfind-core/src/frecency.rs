//! Armazenamento persistente de *frecency* (frequência + recência por query e global).
//!
//! Persistido em `%LOCALAPPDATA%\winfind\frecency.json`. O banco é podado
//! automaticamente para nunca crescer indefinidamente.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

use crate::error::CoreError;
use crate::fuzzy::fold_str;

/// Teto de itens no índice global; acima disso o banco é podado.
const MAX_GLOBAL_ENTRIES: usize = 1000;
/// Quantidade de itens globais mantidos após uma poda (histerese evita podar a cada uso).
const KEEP_GLOBAL_ENTRIES: usize = 800;
/// Teto de queries registradas em `by_query`.
const MAX_QUERY_BUCKETS: usize = 500;
/// Quantidade de queries mantidas após uma poda.
const KEEP_QUERY_BUCKETS: usize = 400;
/// Teto de itens dentro de uma mesma query (evita uma única query dominar o arquivo).
const MAX_ITEMS_PER_QUERY: usize = 64;
/// Quantidade de itens mantidos por query após uma poda.
const KEEP_ITEMS_PER_QUERY: usize = 48;
/// Tamanho máximo aceito do arquivo em disco (proteção contra arquivo gigante/corrompido).
const MAX_FILE_BYTES: u64 = 16 * 1024 * 1024;
/// Bônus máximo devolvido por [`FrecencyStore::boost`].
const MAX_BOOST: i64 = 1500;
/// Multiplicador do bônus de *match* exato de query.
const EXACT_QUERY_MULTIPLIER: i64 = 3;
/// Multiplicador do bônus moderado quando a query digitada é prefixo de uma query registrada.
const PREFIX_QUERY_MULTIPLIER: i64 = 2;

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FrecencyEntry {
    pub count: u32,
    pub last_used_secs: u64,
}

/// Banco leve de *frecency* indexado por item global e por par `(query_normalizada, item_id)`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct FrecencyStore {
    #[serde(default)]
    pub global: HashMap<String, FrecencyEntry>,
    #[serde(default)]
    pub by_query: HashMap<String, HashMap<String, FrecencyEntry>>,
}

impl FrecencyStore {
    pub fn now_secs() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_secs())
    }

    /// Carrega de disco; retorna banco vazio se o arquivo não existir, for grande
    /// demais, não for UTF-8 válido ou estiver com JSON corrompido. Nunca entra em pânico.
    pub fn load(path: &Path) -> Self {
        let Ok(meta) = fs::metadata(path) else {
            return Self::default();
        };
        if meta.len() > MAX_FILE_BYTES {
            return Self::default();
        }
        let Ok(text) = fs::read_to_string(path) else {
            return Self::default();
        };
        let text = text.strip_prefix('\u{FEFF}').unwrap_or(&text);
        serde_json::from_str(text).unwrap_or_default()
    }

    /// Salva de forma atômica: escreve um arquivo temporário único na mesma pasta e
    /// substitui o destino via rename com retentativas curtas (sem remover o destino antes).
    pub fn save(&self, path: &Path) -> Result<(), CoreError> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|source| CoreError::Io {
                path: parent.to_path_buf(),
                source,
            })?;
        }
        let body = serde_json::to_string_pretty(self).map_err(|source| CoreError::Json {
            path: path.to_path_buf(),
            source,
        })?;
        write_atomic(path, &body)
    }

    /// Registra o uso de `item_id` para `query` no instante `now_secs`.
    pub fn record(&mut self, query: &str, item_id: &str, now_secs: u64) {
        let g = self.global.entry(item_id.to_string()).or_default();
        g.count = g.count.saturating_add(1);
        g.last_used_secs = now_secs;

        let q = fold_str(query.trim());
        if !q.is_empty() {
            let bucket = self.by_query.entry(q).or_default();
            let e = bucket.entry(item_id.to_string()).or_default();
            e.count = e.count.saturating_add(1);
            e.last_used_secs = now_secs;
        }

        self.prune(now_secs);
    }

    /// Registra usando o relógio do sistema.
    pub fn record_now(&mut self, query: &str, item_id: &str) {
        self.record(query, item_id, Self::now_secs());
    }

    /// Calcula o bônus de pontuação de *frecency* para `item_id` na consulta `query`.
    ///
    /// Combina o histórico global com o maior bônus entre o *match* exato da query digitada
    /// e o melhor prefixo registrado (ex.: usar `"code"` e depois digitar `"co"` já sobe o VS Code,
    /// sem somar exato + prefixo em duplicidade).
    pub fn boost(&self, query: &str, item_id: &str, now_secs: u64) -> i64 {
        self.prepare_query(query, now_secs).boost(item_id)
    }

    /// Prepara uma consulta pré-indexada para pontuar vários itens em lote sem repetir
    /// `fold_str` nem varrer `by_query` para cada item.
    pub fn prepare_query<'a>(&'a self, query: &str, now_secs: u64) -> QueryFrecency<'a> {
        let q = fold_str(query.trim());
        if q.is_empty() {
            return QueryFrecency {
                store: self,
                now_secs,
                exact_bucket: None,
                prefix_buckets: Vec::new(),
            };
        }
        let exact_bucket = self.by_query.get(&q);
        let mut prefix_buckets = Vec::new();
        for (registered, bucket) in &self.by_query {
            if registered.len() > q.len() && registered.starts_with(q.as_str()) {
                prefix_buckets.push(bucket);
            }
        }
        QueryFrecency {
            store: self,
            now_secs,
            exact_bucket,
            prefix_buckets,
        }
    }

    /// Calcula o bônus usando o relógio do sistema.
    pub fn boost_now(&self, query: &str, item_id: &str) -> i64 {
        self.boost(query, item_id, Self::now_secs())
    }

    /// Poda leve e determinística: mantém as entradas mais relevantes/recentes.
    fn prune(&mut self, now_secs: u64) {
        if self.global.len() > MAX_GLOBAL_ENTRIES {
            retain_best(&mut self.global, now_secs, KEEP_GLOBAL_ENTRIES);
        }

        if self
            .by_query
            .values()
            .any(|bucket| bucket.len() > MAX_ITEMS_PER_QUERY)
        {
            for bucket in self.by_query.values_mut() {
                if bucket.len() > MAX_ITEMS_PER_QUERY {
                    retain_best(bucket, now_secs, KEEP_ITEMS_PER_QUERY);
                }
            }
        }

        if self.by_query.len() > MAX_QUERY_BUCKETS {
            let mut ranked: Vec<(i64, u64, String)> = self
                .by_query
                .iter()
                .map(|(query, bucket)| {
                    let total: i64 = bucket.values().map(|e| score_entry(e, now_secs)).sum();
                    let newest = bucket.values().map(|e| e.last_used_secs).max().unwrap_or(0);
                    (total, newest, query.clone())
                })
                .collect();
            ranked.sort_unstable_by(rank_desc);
            ranked.truncate(KEEP_QUERY_BUCKETS);
            let keep: HashSet<String> = ranked.into_iter().map(|(_, _, q)| q).collect();
            self.by_query.retain(|query, _| keep.contains(query));
        }
    }
}

/// Consulta pré-computada sobre [`FrecencyStore`] para pontuar múltiplos resultados em O(1 + prefixos).
pub struct QueryFrecency<'a> {
    store: &'a FrecencyStore,
    now_secs: u64,
    exact_bucket: Option<&'a HashMap<String, FrecencyEntry>>,
    prefix_buckets: Vec<&'a HashMap<String, FrecencyEntry>>,
}

impl QueryFrecency<'_> {
    pub fn boost(&self, item_id: &str) -> i64 {
        let mut total = 0i64;
        if let Some(g) = self.store.global.get(item_id) {
            total = total.saturating_add(score_entry(g, self.now_secs));
        }

        let exact_boost = self
            .exact_bucket
            .and_then(|bucket| bucket.get(item_id))
            .map_or(0, |e| {
                score_entry(e, self.now_secs).saturating_mul(EXACT_QUERY_MULTIPLIER)
            });

        let mut best_prefix = 0i64;
        for bucket in &self.prefix_buckets {
            if let Some(e) = bucket.get(item_id) {
                best_prefix = best_prefix.max(score_entry(e, self.now_secs));
            }
        }
        let prefix_boost = best_prefix.saturating_mul(PREFIX_QUERY_MULTIPLIER);

        total = total.saturating_add(exact_boost.max(prefix_boost));
        total.clamp(0, MAX_BOOST)
    }
}

static TMP_COUNTER: AtomicU64 = AtomicU64::new(0);

/// Caminho temporário único na mesma pasta (`<arquivo>.<pid>.<seq>.tmp`).
fn unique_tmp_path(path: &Path) -> PathBuf {
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let pid = std::process::id();
    let mut os = path.as_os_str().to_os_string();
    os.push(format!(".{pid}.{seq}.tmp"));
    PathBuf::from(os)
}

/// Garante a remoção do arquivo temporário em qualquer saída de erro.
struct TmpCleanupGuard {
    path: Option<PathBuf>,
}

impl TmpCleanupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TmpCleanupGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = fs::remove_file(path);
        }
    }
}

/// Escreve e força a descarga em disco (best-effort no `sync_all`).
fn write_synced(path: &Path, body: &str) -> std::io::Result<()> {
    let mut file = fs::File::create(path)?;
    file.write_all(body.as_bytes())?;
    let _ = file.sync_all();
    Ok(())
}

/// Substitui `path` pelo conteúdo de `body` de forma atômica, sem remover `path` antes do rename
/// e limpando o arquivo temporário em qualquer caminho de erro.
pub(crate) fn write_atomic(path: &Path, body: &str) -> Result<(), CoreError> {
    let tmp = unique_tmp_path(path);
    let mut guard = TmpCleanupGuard::new(tmp.clone());

    write_synced(&tmp, body).map_err(|source| CoreError::Io {
        path: tmp.clone(),
        source,
    })?;

    // Em Windows modernos (Rust std), `fs::rename` sobrescreve o destino atomicamente via
    // `SetFileInformationByHandle` / `MoveFileExW(MOVEFILE_REPLACE_EXISTING)`.
    // Retentativas curtas absorvem locks transitórios de antivírus/indexadores.
    const DELAYS_MS: [u64; 4] = [5, 15, 30, 60];
    if fs::rename(&tmp, path).is_ok() {
        guard.disarm();
        return Ok(());
    }
    for &delay in &DELAYS_MS {
        std::thread::sleep(Duration::from_millis(delay));
        if fs::rename(&tmp, path).is_ok() {
            guard.disarm();
            return Ok(());
        }
    }

    // Último recurso sem deletar o arquivo anterior: sobrescreve direto o destino.
    // `guard` garante que `tmp` será removido mesmo se `write_synced` falhar.
    write_synced(path, body).map_err(|source| CoreError::Io {
        path: path.to_path_buf(),
        source,
    })?;
    Ok(())
}

/// Mantém as `keep` entradas com maior score, desempatando pela mais recente e pelo id.
fn retain_best(map: &mut HashMap<String, FrecencyEntry>, now_secs: u64, keep: usize) {
    let mut ranked: Vec<(i64, u64, String)> = map
        .iter()
        .map(|(id, entry)| {
            (
                score_entry(entry, now_secs),
                entry.last_used_secs,
                id.clone(),
            )
        })
        .collect();
    ranked.sort_unstable_by(rank_desc);
    ranked.truncate(keep);
    let keep_set: HashSet<&str> = ranked.iter().map(|(_, _, id)| id.as_str()).collect();
    map.retain(|id, _| keep_set.contains(id.as_str()));
}

/// Ordenação decrescente por score, depois por recência, e finalmente por id (estável).
fn rank_desc(a: &(i64, u64, String), b: &(i64, u64, String)) -> std::cmp::Ordering {
    b.0.cmp(&a.0)
        .then_with(|| b.1.cmp(&a.1))
        .then_with(|| a.2.cmp(&b.2))
}

fn score_entry(entry: &FrecencyEntry, now_secs: u64) -> i64 {
    // `saturating_sub` protege contra timestamps no futuro (relógio ajustado/arquivo editado).
    let age = now_secs.saturating_sub(entry.last_used_secs);
    let recency_weight = if age < 3600 {
        100
    } else if age < 86_400 {
        70
    } else if age < 7 * 86_400 {
        40
    } else if age < 30 * 86_400 {
        20
    } else {
        10
    };
    let freq = i64::from(entry.count.min(50));
    (freq * recency_weight) / 10
}

#[cfg(test)]
mod tests {
    use super::*;

    const DAY: u64 = 86_400;

    fn store_with_history() -> FrecencyStore {
        let mut store = FrecencyStore::default();
        store.record("  Código ", "app:vscode", 1_000);
        store.record("  Código ", "app:vscode", 2_000);
        store.record("code", "app:notepad", 3_000);
        store
    }

    fn has_any_tmp(dir: &Path) -> bool {
        fs::read_dir(dir)
            .expect("read_dir")
            .flatten()
            .any(|e| e.file_name().to_string_lossy().ends_with(".tmp"))
    }

    #[test]
    fn save_load_roundtrip_preserves_data() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("frecency.json");

        let store = store_with_history();
        store.save(&path).expect("save");

        let loaded = FrecencyStore::load(&path);
        assert_eq!(loaded.global.len(), store.global.len());
        assert_eq!(loaded.global["app:vscode"].count, 2);
        assert_eq!(loaded.global["app:vscode"].last_used_secs, 2_000);
        // Queries são normalizadas (trim + folding de caixa/diacríticos).
        assert_eq!(loaded.by_query.len(), 2);
        assert!(loaded.by_query.contains_key("codigo"));
        assert!(loaded.by_query.contains_key("code"));
        assert!(
            !has_any_tmp(dir.path()),
            "nenhum arquivo temporário deve sobrar"
        );
    }

    #[test]
    fn repeated_saves_overwrite_on_windows() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("frecency.json");

        for i in 1..=5u32 {
            let mut store = FrecencyStore::default();
            for _ in 0..i {
                store.record("code", "app:vscode", 10_000);
            }
            // Sobrescrever o destino existente não pode falhar no Windows.
            store.save(&path).expect("save sobrescrevendo");
            let loaded = FrecencyStore::load(&path);
            assert_eq!(loaded.global["app:vscode"].count, i);
            assert!(
                !has_any_tmp(dir.path()),
                "nenhum arquivo temporário deve sobrar"
            );
        }
    }

    #[test]
    fn load_handles_utf8_bom() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("frecency.json");
        let store = store_with_history();
        let json = serde_json::to_string(&store).expect("serialize");
        fs::write(&path, format!("\u{FEFF}{json}")).expect("write bom");
        let loaded = FrecencyStore::load(&path);
        assert_eq!(loaded.global["app:vscode"].count, 2);
    }

    #[test]
    fn exact_and_prefix_do_not_double_count() {
        let mut store = FrecencyStore::default();
        store.record("co", "app:vscode", 10_000);
        store.record("code", "app:vscode", 10_000);
        let now = 10_000 + 60;
        let short = store.boost("co", "app:vscode", now);
        let full = store.boost("code", "app:vscode", now);
        assert!(
            full >= short,
            "query completa ({full}) não pode pontuar menos que prefixo curto ({short})"
        );
        let prepared = store.prepare_query("co", now);
        assert_eq!(prepared.boost("app:vscode"), short);
    }

    #[test]
    fn load_missing_file_returns_empty_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let loaded = FrecencyStore::load(&dir.path().join("nao_existe.json"));
        assert!(loaded.global.is_empty());
        assert!(loaded.by_query.is_empty());
        assert_eq!(loaded.boost("code", "app:vscode", 10_000), 0);
    }

    #[test]
    fn load_corrupted_json_returns_empty_store() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("frecency.json");
        fs::write(&path, "{ isto nao é json valido ").expect("escrever lixo");
        let loaded = FrecencyStore::load(&path);
        assert!(loaded.global.is_empty());
        assert!(loaded.by_query.is_empty());

        // JSON válido com o tipo errado também cai no default sem pânico.
        fs::write(&path, "[1, 2, 3]").expect("escrever json errado");
        assert!(FrecencyStore::load(&path).global.is_empty());
    }

    #[test]
    fn recency_decay_reduces_boost() {
        let mut store = FrecencyStore::default();
        for _ in 0..5 {
            store.record("code", "app:vscode", 1_000_000);
        }
        let fresh = store.boost("code", "app:vscode", 1_000_000 + 60);
        let one_day = store.boost("code", "app:vscode", 1_000_000 + DAY);
        let one_month = store.boost("code", "app:vscode", 1_000_000 + 45 * DAY);
        assert!(fresh > one_day, "fresh={fresh} dia={one_day}");
        assert!(one_day > one_month, "dia={one_day} mes={one_month}");
        assert!(one_month > 0);
    }

    #[test]
    fn exact_query_boost_beats_prefix_boost_beats_global_only() {
        let mut store = FrecencyStore::default();
        store.record("codebase", "app:vscode", 10_000);
        store.record("outra coisa", "app:excel", 10_000);
        let now = 10_000 + 60;

        let exact = store.boost("codebase", "app:vscode", now);
        let prefix = store.boost("code", "app:vscode", now);
        let global_only = store.boost("outra", "app:vscode", now);
        assert!(exact > prefix, "exato={exact} prefixo={prefix}");
        assert!(
            prefix > global_only,
            "prefixo={prefix} global={global_only}"
        );
        assert!(global_only > 0);
    }

    #[test]
    fn short_query_prefix_ranks_previously_used_item() {
        let mut store = FrecencyStore::default();
        store.record("code", "app:vscode", 10_000);
        store.record("calculadora", "app:calc", 10_000);
        let now = 10_000 + 120;

        let vscode = store.boost("co", "app:vscode", now);
        let calc = store.boost("co", "app:calc", now);
        assert!(vscode > calc, "vscode={vscode} calc={calc}");
        // Prefixo não é tão forte quanto repetir a query inteira.
        assert!(store.boost("code", "app:vscode", now) > vscode);
    }

    #[test]
    fn future_timestamps_do_not_underflow() {
        let mut store = FrecencyStore::default();
        let future = FrecencyStore::now_secs().saturating_add(10 * DAY);
        store.record("code", "app:vscode", future);
        // `now` antes do registro: a idade satura em 0 e o bônus é o máximo de recência.
        let boost = store.boost("code", "app:vscode", FrecencyStore::now_secs());
        let reference = store.boost("code", "app:vscode", future);
        assert!(boost > 0);
        assert_eq!(boost, reference);
    }

    #[test]
    fn pruning_bounds_global_and_query_growth() {
        let mut store = FrecencyStore::default();
        for i in 0..1500u32 {
            store.record(&format!("query {i}"), &format!("item:{i}"), 10_000);
        }
        assert!(
            store.global.len() <= MAX_GLOBAL_ENTRIES,
            "global={}",
            store.global.len()
        );
        assert!(
            store.by_query.len() <= MAX_QUERY_BUCKETS,
            "queries={}",
            store.by_query.len()
        );

        // Muitos itens numa única query também é limitado.
        let mut single = FrecencyStore::default();
        for i in 0..200u32 {
            single.record("code", &format!("item:{i}"), 10_000);
        }
        let bucket = &single.by_query["code"];
        assert!(
            bucket.len() <= MAX_ITEMS_PER_QUERY,
            "bucket={}",
            bucket.len()
        );
    }

    #[test]
    fn pruning_keeps_most_relevant_entries() {
        let mut store = FrecencyStore::default();
        for _ in 0..60 {
            store.record("code", "app:vscode", 10_000);
        }
        // Muitos itens de uso único, mais antigos, para disparar a poda.
        for i in 0..1200u32 {
            store.record("junk", &format!("junk:{i}"), 1_000);
        }
        assert!(store.global.len() <= MAX_GLOBAL_ENTRIES);
        assert!(store.global.contains_key("app:vscode"));
        assert!(store.global["app:vscode"].count >= 60);
        assert!(store.boost("code", "app:vscode", 10_000) > 0);
    }
}
