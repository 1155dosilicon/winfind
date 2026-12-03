//! Modo fallback (sem privilégio de admin ou volumes não-NTFS):
//! varredura recursiva das pastas configuradas + monitoramento ao vivo com `ReadDirectoryChangesW`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::{Arc, RwLock};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_INVALID_HANDLE, ERROR_IO_PENDING,
    ERROR_NOTIFY_ENUM_DIR, ERROR_OPERATION_ABORTED, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ACTION_ADDED, FILE_ACTION_REMOVED, FILE_ACTION_RENAMED_NEW_NAME,
    FILE_ACTION_RENAMED_OLD_NAME, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OVERLAPPED,
    FILE_LIST_DIRECTORY, FILE_NOTIFY_CHANGE_DIR_NAME, FILE_NOTIFY_CHANGE_FILE_NAME,
    FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING, ReadDirectoryChangesW,
};
use windows_sys::Win32::System::IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED};
use windows_sys::Win32::System::Threading::{INFINITE, WaitForMultipleObjects};

use winfind_core::fold_str;

use crate::arena::{VolumeIndex, is_path_excluded};
use crate::volume::{OwnedEvent, StopSignal};

/// Tamanho do cabeçalho fixo de `FILE_NOTIFY_INFORMATION` (NextEntryOffset + Action + FileNameLength).
const FILE_NOTIFY_FIXED_HEADER_LEN: usize = 12;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn normalize_root_path(root: &Path) -> String {
    let raw = root.to_string_lossy();
    let trimmed = raw.trim_end_matches(['\\', '/']);
    // Preserva "D:\" para raízes de unidade (no Windows, "D:" sem barra é relativo).
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        format!("{trimmed}\\")
    } else if trimmed.is_empty() {
        raw.into_owned()
    } else {
        trimmed.to_string()
    }
}

fn normalize_key(path: &str) -> String {
    let trimmed = path.trim_end_matches(['\\', '/']);
    if trimmed.len() == 2 && trimmed.as_bytes()[1] == b':' {
        fold_str(&format!("{trimmed}\\"))
    } else {
        fold_str(trimmed)
    }
}

/// Estado compartilhado do índice de fallback para aplicar atualizações incrementais.
pub struct FallbackState {
    pub index: VolumeIndex,
    path_to_ref: HashMap<String, u64>,
    next_ref: u64,
}

impl FallbackState {
    pub fn scan_dirs(roots: &[PathBuf], excluded_lower: &[String]) -> Self {
        Self::scan_dirs_with_stop(roots, excluded_lower, None)
    }

    pub(crate) fn scan_dirs_with_stop(
        roots: &[PathBuf],
        excluded_lower: &[String],
        stop: Option<&StopSignal>,
    ) -> Self {
        let mut state = Self {
            index: VolumeIndex::with_capacity("Fallback".into(), String::new(), false, 16_384),
            path_to_ref: HashMap::with_capacity(16_384),
            next_ref: 1,
        };

        for root in roots {
            if stop.is_some_and(StopSignal::is_stopped) {
                break;
            }
            if !root.is_dir() {
                continue;
            }
            let root_str = normalize_root_path(root);
            let root_ref = state.insert_entry(0, &root_str, &root_str, true);
            state.walk_dir(root, root_ref, excluded_lower, 0, stop);
        }
        state.index.shrink_to_fit();
        state
    }

    fn walk_dir(
        &mut self,
        dir: &Path,
        parent_ref: u64,
        excluded_lower: &[String],
        depth: usize,
        stop: Option<&StopSignal>,
    ) {
        if depth > 24 || stop.is_some_and(StopSignal::is_stopped) {
            return;
        }
        let Ok(read_dir) = std::fs::read_dir(dir) else {
            return;
        };
        for entry in read_dir.flatten() {
            if stop.is_some_and(StopSignal::is_stopped) {
                return;
            }
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() {
                continue;
            }
            let name = entry.file_name().to_string_lossy().into_owned();
            let full = entry.path();
            let full_str = full.to_string_lossy().into_owned();
            let folded = fold_str(&full_str);
            if is_path_excluded(&folded, excluded_lower) {
                continue;
            }
            let is_dir = ft.is_dir();
            let fref = self.insert_entry(parent_ref, &name, &full_str, is_dir);
            if is_dir {
                self.walk_dir(&full, fref, excluded_lower, depth + 1, stop);
            }
        }
    }

    fn insert_entry(
        &mut self,
        parent_ref: u64,
        display_name: &str,
        full_path: &str,
        is_dir: bool,
    ) -> u64 {
        let key = normalize_key(full_path);
        if let Some(&existing) = self.path_to_ref.get(&key) {
            self.index
                .upsert(existing, parent_ref, display_name, is_dir);
            return existing;
        }
        let fref = self.next_ref;
        self.next_ref = self.next_ref.wrapping_add(1).max(1);
        self.path_to_ref.insert(key, fref);
        self.index.upsert(fref, parent_ref, display_name, is_dir);
        fref
    }

    /// Reindexa uma raiz inteira (usado após overflow de buffer em `ReadDirectoryChangesW`).
    pub fn rescan_root(
        &mut self,
        root: &Path,
        excluded_lower: &[String],
        stop: Option<&StopSignal>,
    ) {
        let root_str = normalize_root_path(root);
        let root_key = normalize_key(&root_str);
        self.remove_subtree_by_key(&root_key);
        if root.is_dir() && !stop.is_some_and(StopSignal::is_stopped) {
            let root_ref = self.insert_entry(0, &root_str, &root_str, true);
            self.walk_dir(root, root_ref, excluded_lower, 0, stop);
        }
    }

    pub fn upsert_relative(
        &mut self,
        root: &Path,
        rel: &str,
        excluded_lower: &[String],
        stop: Option<&StopSignal>,
    ) {
        let full = root.join(rel);
        let full_str = full.to_string_lossy().into_owned();
        let folded = fold_str(&full_str);
        if is_path_excluded(&folded, excluded_lower) {
            return;
        }
        let Ok(meta) = std::fs::symlink_metadata(&full) else {
            return;
        };
        if meta.file_type().is_symlink() {
            return;
        }
        let is_dir = meta.is_dir();
        let parent_ref = self.ensure_parents(root, &full);
        let name = full
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| full_str.clone());
        let fref = self.insert_entry(parent_ref, &name, &full_str, is_dir);
        if is_dir {
            self.walk_dir(&full, fref, excluded_lower, 0, stop);
        }
    }

    pub fn remove_relative(&mut self, root: &Path, rel: &str) {
        let full = root.join(rel);
        let key = normalize_key(&full.to_string_lossy());
        self.remove_subtree_by_key(&key);
    }

    fn remove_subtree_by_key(&mut self, key: &str) {
        let prefix = if key.ends_with('\\') {
            key.to_string()
        } else {
            format!("{key}\\")
        };
        let keys_to_remove: Vec<String> = self
            .path_to_ref
            .keys()
            .filter(|k| k.as_str() == key || k.starts_with(&prefix))
            .cloned()
            .collect();
        for k in keys_to_remove {
            if let Some(fref) = self.path_to_ref.remove(&k) {
                self.index.remove(fref);
            }
        }
    }

    fn ensure_parents(&mut self, root: &Path, full: &Path) -> u64 {
        let Some(parent) = full.parent() else {
            return 0;
        };
        let parent_str = parent.to_string_lossy();
        let key = normalize_key(&parent_str);
        if let Some(&r) = self.path_to_ref.get(&key) {
            return r;
        }
        let root_norm = normalize_root_path(root);
        if parent == root || normalize_key(&parent_str) == normalize_key(&root_norm) {
            return self.insert_entry(0, &root_norm, &root_norm, true);
        }
        let grand = self.ensure_parents(root, parent);
        let name = parent
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| parent_str.into_owned());
        self.insert_entry(grand, &name, &parent.to_string_lossy(), true)
    }
}

struct OwnedHandle(HANDLE);

impl Drop for OwnedHandle {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: handle válido de propriedade exclusiva deste struct.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

/// Inicia threads `ReadDirectoryChangesW` (Overlapped + 0% CPU em idle) para observar pastas de fallback.
pub fn spawn_fallback_watchers(
    roots: Vec<PathBuf>,
    excluded_lower: Vec<String>,
    shared: Arc<RwLock<Option<FallbackState>>>,
    on_change: Arc<dyn Fn() + Send + Sync>,
    stop: StopSignal,
) {
    for root in roots {
        if !root.is_dir() {
            continue;
        }
        let shared_clone = Arc::clone(&shared);
        let excluded_clone = excluded_lower.clone();
        let on_change_clone = Arc::clone(&on_change);
        let stop_clone = stop.clone();
        std::thread::Builder::new()
            .name("winfind-fallback-watch".into())
            .spawn(move || {
                watch_single_dir(
                    &root,
                    &excluded_clone,
                    &shared_clone,
                    &*on_change_clone,
                    &stop_clone,
                );
            })
            .ok();
    }
}

fn watch_single_dir(
    root: &Path,
    excluded_lower: &[String],
    shared: &Arc<RwLock<Option<FallbackState>>>,
    on_change: &(dyn Fn() + Send + Sync),
    stop: &StopSignal,
) {
    let wide = to_wide(&root.to_string_lossy());
    // SAFETY: abre diretório com `FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED` para `ReadDirectoryChangesW`.
    let h = unsafe {
        CreateFileW(
            wide.as_ptr(),
            FILE_LIST_DIRECTORY,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OVERLAPPED,
            null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE || h.is_null() {
        return;
    }
    let dir_handle = OwnedHandle(h);
    let Some(io_event) = OwnedEvent::new_manual_reset() else {
        return;
    };
    let mut buf = vec![0u32; 16_384]; // 64 KiB alinhado a 4 bytes (suporta rajadas maiores)
    let buf_byte_len = std::mem::size_of_val(buf.as_slice());
    let buf_byte_len_u32 = u32::try_from(buf_byte_len).unwrap_or(u32::MAX);
    let mut consecutive_errors = 0u32;

    while !stop.is_stopped() {
        io_event.reset();
        // SAFETY: `OVERLAPPED` é POD.
        let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
        ov.hEvent = io_event.raw();
        let mut returned = 0u32;

        // SAFETY: `dir_handle`, `buf` e `ov` vivem até `GetOverlappedResult` ou `CancelIoEx`.
        let ok = unsafe {
            ReadDirectoryChangesW(
                dir_handle.0,
                buf.as_mut_ptr().cast(),
                buf_byte_len_u32,
                1, // watch subtree
                FILE_NOTIFY_CHANGE_FILE_NAME | FILE_NOTIFY_CHANGE_DIR_NAME,
                &mut returned,
                &mut ov,
                None,
            )
        };
        if ok == 0 {
            // SAFETY: lê último erro da thread.
            let err = unsafe { GetLastError() };
            if err != ERROR_IO_PENDING {
                if err == ERROR_NOTIFY_ENUM_DIR {
                    rescan_fallback_root(root, excluded_lower, shared, on_change, stop);
                    continue;
                }
                break;
            }
        }

        let handles = [io_event.raw(), stop.raw_handle()];
        // SAFETY: ambos os handles são eventos Win32 válidos.
        let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
        if wait != WAIT_OBJECT_0 || stop.is_stopped() {
            // SAFETY: cancela a operação overlapped antes de sair do escopo.
            unsafe {
                CancelIoEx(dir_handle.0, &ov);
                let mut dummy = 0u32;
                GetOverlappedResult(dir_handle.0, &ov, &mut dummy, 1);
            }
            break;
        }
        // SAFETY: evento manual-reset já sinalizado; `bWait = FALSE` evita deadlock.
        let done = unsafe { GetOverlappedResult(dir_handle.0, &ov, &mut returned, 0) };
        if done == 0 {
            // SAFETY: lê código de erro.
            let code = unsafe { GetLastError() };
            if code == ERROR_OPERATION_ABORTED
                || code == ERROR_ACCESS_DENIED
                || code == ERROR_INVALID_HANDLE
            {
                break;
            }
            if code == ERROR_NOTIFY_ENUM_DIR {
                consecutive_errors = 0;
                rescan_fallback_root(root, excluded_lower, shared, on_change, stop);
                continue;
            }
            consecutive_errors = consecutive_errors.saturating_add(1);
            if consecutive_errors >= 10 {
                break;
            }
            if stop.wait_timeout(500) {
                break;
            }
            continue;
        }
        consecutive_errors = 0;

        let n = (returned as usize).min(buf_byte_len);
        if n == 0 {
            // `returned == 0` indica estouro do buffer interno do kernel: revarre a pasta raiz.
            rescan_fallback_root(root, excluded_lower, shared, on_change, stop);
            continue;
        }
        if n < FILE_NOTIFY_FIXED_HEADER_LEN {
            continue;
        }

        // SAFETY: `n <= buf_byte_len`, então os `n` bytes pertencem ao slice `buf`.
        let raw = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
        let changes = parse_notify_records(raw);
        if !changes.is_empty()
            && let Ok(mut guard) = shared.write()
            && let Some(state) = guard.as_mut()
        {
            for (action, rel) in changes {
                match action {
                    FILE_ACTION_ADDED | FILE_ACTION_RENAMED_NEW_NAME => {
                        state.upsert_relative(root, &rel, excluded_lower, Some(stop))
                    }
                    FILE_ACTION_REMOVED | FILE_ACTION_RENAMED_OLD_NAME => {
                        state.remove_relative(root, &rel)
                    }
                    _ => {}
                }
            }
            drop(guard);
            on_change();
        }
    }
}

fn rescan_fallback_root(
    root: &Path,
    excluded_lower: &[String],
    shared: &Arc<RwLock<Option<FallbackState>>>,
    on_change: &(dyn Fn() + Send + Sync),
    stop: &StopSignal,
) {
    if let Ok(mut guard) = shared.write()
        && let Some(state) = guard.as_mut()
    {
        state.rescan_root(root, excluded_lower, Some(stop));
        drop(guard);
        on_change();
    }
}

fn parse_notify_records(raw: &[u8]) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    let mut offset = 0usize;
    let fixed = FILE_NOTIFY_FIXED_HEADER_LEN;
    while offset
        .checked_add(fixed)
        .is_some_and(|end| end <= raw.len())
    {
        let next_off = u32::from_le_bytes(raw[offset..offset + 4].try_into().unwrap()) as usize;
        let action = u32::from_le_bytes(raw[offset + 4..offset + 8].try_into().unwrap());
        let name_len =
            u32::from_le_bytes(raw[offset + 8..offset + 12].try_into().unwrap()) as usize;
        let name_start = offset + fixed;
        if let Some(name_end) = name_start.checked_add(name_len)
            && name_end <= raw.len()
            && name_len.is_multiple_of(2)
            && name_len > 0
        {
            let units = raw[name_start..name_end]
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&p| u16::from_le_bytes(p));
            let rel: String = char::decode_utf16(units)
                .map(|r| r.unwrap_or(char::REPLACEMENT_CHARACTER))
                .collect();
            out.push((action, rel));
        }
        let Some(next) = offset.checked_add(next_off) else {
            break;
        };
        if next_off == 0 || next >= raw.len() {
            break;
        }
        offset = next;
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::arena::normalize_dir_pattern;
    use winfind_core::{CancelToken, ParsedQuery};

    #[test]
    fn parse_notify_records_accepts_single_char_filename_14_bytes() {
        let mut raw = vec![0u8; 14];
        raw[0..4].copy_from_slice(&0u32.to_le_bytes()); // NextEntryOffset = 0
        raw[4..8].copy_from_slice(&FILE_ACTION_ADDED.to_le_bytes());
        raw[8..12].copy_from_slice(&2u32.to_le_bytes()); // 1 UTF-16 code unit
        raw[12..14].copy_from_slice(&(b'a' as u16).to_le_bytes());

        assert!(raw.len() >= FILE_NOTIFY_FIXED_HEADER_LEN);
        let parsed = parse_notify_records(&raw);
        assert_eq!(parsed, vec![(FILE_ACTION_ADDED, "a".to_string())]);
    }

    #[test]
    fn fallback_excludes_by_segment_and_updates_subtrees_recursively() {
        let dir = tempfile::tempdir().expect("tempdir");
        let root = dir.path();
        std::fs::create_dir_all(root.join("bin")).expect("mkdir bin");
        std::fs::write(root.join("bin").join("tool.exe"), b"").expect("write");
        std::fs::write(root.join("combine.txt"), b"").expect("write");
        std::fs::create_dir_all(root.join("pasta").join("sub")).expect("mkdir pasta");
        std::fs::write(root.join("pasta").join("sub").join("notas.txt"), b"").expect("write");

        let excl = vec![normalize_dir_pattern("bin")];
        let mut fb = FallbackState::scan_dirs(&[root.to_path_buf()], &excl);

        // `combine.txt` NÃO pode ser excluído pelo padrão "bin", mas `bin\tool.exe` deve ser.
        let mut out = Vec::new();
        fb.index.search(
            &ParsedQuery::parse("combine"),
            &CancelToken::never(),
            &excl,
            &[],
            10,
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "combine.txt");

        out.clear();
        fb.index.search(
            &ParsedQuery::parse("tool.exe"),
            &CancelToken::never(),
            &excl,
            &[],
            10,
            &mut out,
        );
        assert!(out.is_empty());

        // Remover `pasta` deve remover também toda a subárvore (`pasta\sub\notas.txt`).
        fb.remove_relative(root, "pasta");
        out.clear();
        fb.index.search(
            &ParsedQuery::parse("notas.txt"),
            &CancelToken::never(),
            &excl,
            &[],
            10,
            &mut out,
        );
        assert!(
            out.is_empty(),
            "descendentes devem ser removidos junto com a pasta"
        );

        // Reinserir `pasta` via `upsert_relative` deve reindexar a subárvore inteira.
        fb.upsert_relative(root, "pasta", &excl, None);
        out.clear();
        fb.index.search(
            &ParsedQuery::parse("notas.txt"),
            &CancelToken::never(),
            &excl,
            &[],
            10,
            &mut out,
        );
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].title, "notas.txt");

        // `upsert_relative` deve respeitar `excluded_lower`.
        std::fs::write(root.join("bin").join("novo.exe"), b"").expect("write");
        fb.upsert_relative(root, r"bin\novo.exe", &excl, None);
        out.clear();
        fb.index.search(
            &ParsedQuery::parse("novo.exe"),
            &CancelToken::never(),
            &excl,
            &[],
            10,
            &mut out,
        );
        assert!(out.is_empty());
    }

    #[test]
    fn normalize_root_path_preserves_drive_root_backslash() {
        assert_eq!(normalize_root_path(Path::new(r"D:\")), r"D:\");
        assert_eq!(
            normalize_root_path(Path::new(r"C:\Users\Eli\")),
            r"C:\Users\Eli"
        );
    }
}
