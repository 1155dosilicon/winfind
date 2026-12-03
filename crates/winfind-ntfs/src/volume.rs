//! Acesso direto a volumes NTFS via Win32 (`FSCTL_ENUM_USN_DATA` e `FSCTL_READ_USN_JOURNAL`).

use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_HANDLE_EOF, ERROR_INVALID_PARAMETER, ERROR_IO_PENDING,
    ERROR_JOURNAL_DELETE_IN_PROGRESS, ERROR_JOURNAL_ENTRY_DELETED, ERROR_JOURNAL_NOT_ACTIVE,
    ERROR_OPERATION_ABORTED, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
    INVALID_HANDLE_VALUE, WAIT_OBJECT_0,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_DIRECTORY, FILE_FLAG_OVERLAPPED, FILE_SHARE_DELETE,
    FILE_SHARE_READ, FILE_SHARE_WRITE, GetDriveTypeW, GetLogicalDrives, GetVolumeInformationW,
    OPEN_EXISTING,
};
use windows_sys::Win32::System::IO::{
    CancelIoEx, DeviceIoControl, GetOverlappedResult, OVERLAPPED,
};
use windows_sys::Win32::System::Ioctl::{
    CREATE_USN_JOURNAL_DATA, FSCTL_CREATE_USN_JOURNAL, FSCTL_ENUM_USN_DATA,
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_USN_JOURNAL, MFT_ENUM_DATA_V0, READ_USN_JOURNAL_DATA_V0,
    USN_JOURNAL_DATA_V0, USN_REASON_FILE_CREATE, USN_REASON_FILE_DELETE,
    USN_REASON_HARD_LINK_CHANGE, USN_REASON_RENAME_NEW_NAME, USN_RECORD_V2,
};
use windows_sys::Win32::System::Threading::{
    CreateEventW, INFINITE, ResetEvent, SetEvent, WaitForMultipleObjects, WaitForSingleObject,
};

use crate::arena::VolumeIndex;
use crate::error::NtfsError;

const DRIVE_REMOVABLE: u32 = 2;
const DRIVE_FIXED: u32 = 3;
const IO_BUF_U64_LEN: usize = 8192; // 64 KiB alinhado a 8 bytes
/// Deslocamento fixo do campo `FileName` dentro de `USN_RECORD_V2` (bytes 0..60 são cabeçalho).
const USN_RECORD_V2_FILENAME_MIN_OFFSET: usize = 60;

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Handle Win32 fechado no `Drop`.
pub struct VolumeHandle(HANDLE);

// SAFETY: handles de kernel Win32 podem ser movidos entre threads; não compartilhamos `&HANDLE` concorrente.
unsafe impl Send for VolumeHandle {}

impl Drop for VolumeHandle {
    fn drop(&mut self) {
        // SAFETY: handle válido e de propriedade exclusiva deste wrapper.
        unsafe {
            CloseHandle(self.0);
        }
    }
}

/// Evento manual-reset Win32 usado para encerrar threads bloqueadas em `WaitForMultipleObjects`.
#[derive(Clone)]
pub struct StopSignal {
    flag: Arc<AtomicBool>,
    event: Arc<OwnedEvent>,
}

/// Wrapper RAII para eventos Win32 (evita vazamento de handle e `CloseHandle(NULL)`).
pub(crate) struct OwnedEvent(HANDLE);
// SAFETY: handles de evento Win32 são thread-safe para `SetEvent`/`ResetEvent`/`WaitFor*`.
unsafe impl Send for OwnedEvent {}
// SAFETY: idem.
unsafe impl Sync for OwnedEvent {}

impl OwnedEvent {
    pub(crate) fn new_manual_reset() -> Option<Self> {
        // SAFETY: cria evento manual-reset inicialmente não sinalizado.
        let h = unsafe { CreateEventW(null(), 1, 0, null()) };
        if h.is_null() || h == INVALID_HANDLE_VALUE {
            None
        } else {
            Some(Self(h))
        }
    }

    #[inline]
    pub(crate) fn raw(&self) -> HANDLE {
        self.0
    }

    pub(crate) fn reset(&self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: handle válido pertencente a `self`.
            unsafe {
                ResetEvent(self.0);
            }
        }
    }
}

impl Drop for OwnedEvent {
    fn drop(&mut self) {
        if !self.0.is_null() && self.0 != INVALID_HANDLE_VALUE {
            // SAFETY: handle válido de propriedade exclusiva deste wrapper.
            unsafe {
                CloseHandle(self.0);
            }
        }
    }
}

impl StopSignal {
    pub fn new() -> Self {
        // SAFETY: cria evento manual-reset inicialmente não sinalizado.
        let h = unsafe { CreateEventW(null(), 1, 0, null()) };
        Self {
            flag: Arc::new(AtomicBool::new(false)),
            event: Arc::new(OwnedEvent(h)),
        }
    }

    pub fn trigger(&self) {
        self.flag.store(true, Relaxed);
        if !self.event.0.is_null() && self.event.0 != INVALID_HANDLE_VALUE {
            // SAFETY: handle válido pertencente a `self.event`.
            unsafe {
                SetEvent(self.event.0);
            }
        }
    }

    pub fn is_stopped(&self) -> bool {
        self.flag.load(Relaxed)
    }

    pub fn raw_handle(&self) -> HANDLE {
        self.event.0
    }

    /// Aguarda até `ms` milissegundos ou retorna imediatamente se o sinal de parada disparar.
    pub fn wait_timeout(&self, ms: u32) -> bool {
        if self.is_stopped() {
            return true;
        }
        if !self.event.0.is_null() && self.event.0 != INVALID_HANDLE_VALUE {
            // SAFETY: handle de evento válido; `WaitForSingleObject` aguarda até `ms` ms.
            let _ = unsafe { WaitForSingleObject(self.event.0, ms) };
        } else {
            std::thread::sleep(std::time::Duration::from_millis(u64::from(ms)));
        }
        self.is_stopped()
    }
}

impl Default for StopSignal {
    fn default() -> Self {
        Self::new()
    }
}

/// Extrai exatamente uma letra de unidade de um item de `index_volumes` (`"C"`, `"C:"`, `"C:\\"`).
/// Rejeita palavras arbitrárias como `"Data"`.
pub(crate) fn parse_drive_filter_letter(raw: &str) -> Option<char> {
    let trimmed = raw.trim().trim_end_matches(['\\', '/']);
    let trimmed = trimmed.strip_suffix(':').unwrap_or(trimmed);
    let mut chars = trimmed.chars();
    let ch = chars.next()?;
    if chars.next().is_none() && ch.is_ascii_alphabetic() {
        Some(ch.to_ascii_uppercase())
    } else {
        None
    }
}

/// Detecta letras de volumes formatados em NTFS (ex.: `['C', 'D']`).
/// Sem filtro, inclui somente drives fixos; com letras explícitas em `filter_letters`, aceita
/// também drives removíveis formatados em NTFS.
pub fn detect_ntfs_volumes(filter_letters: &[String]) -> Vec<char> {
    let explicit_letters: Vec<char> = filter_letters
        .iter()
        .filter_map(|s| parse_drive_filter_letter(s))
        .collect();
    if !filter_letters.is_empty() && explicit_letters.is_empty() {
        return Vec::new();
    }

    // SAFETY: `GetLogicalDrives` não recebe ponteiros.
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();

    for bit in 0..26u32 {
        if (mask & (1 << bit)) == 0 {
            continue;
        }
        let letter = (b'A' + bit as u8) as char;
        if !explicit_letters.is_empty() && !explicit_letters.contains(&letter) {
            continue;
        }

        let root = to_wide(&format!("{letter}:\\"));
        // SAFETY: `root` termina em nulo.
        let drive_type = unsafe { GetDriveTypeW(root.as_ptr()) };
        let allowed_type = if explicit_letters.is_empty() {
            drive_type == DRIVE_FIXED
        } else {
            drive_type == DRIVE_FIXED || drive_type == DRIVE_REMOVABLE
        };
        if !allowed_type {
            continue;
        }

        if is_ntfs_root(&root) {
            out.push(letter);
        }
    }
    out
}

/// Retorna raízes de volumes explícitos em `filter_letters` que existem, mas NÃO são NTFS
/// (ex.: FAT32/exFAT ou pendrives) para serem indexados automaticamente no modo fallback.
pub(crate) fn detect_non_ntfs_explicit_roots(filter_letters: &[String]) -> Vec<std::path::PathBuf> {
    let explicit_letters: Vec<char> = filter_letters
        .iter()
        .filter_map(|s| parse_drive_filter_letter(s))
        .collect();
    if explicit_letters.is_empty() {
        return Vec::new();
    }
    // SAFETY: `GetLogicalDrives` não recebe ponteiros.
    let mask = unsafe { GetLogicalDrives() };
    let mut roots = Vec::new();
    for letter in explicit_letters {
        let bit = (letter as u8 - b'A') as u32;
        if (mask & (1 << bit)) == 0 {
            continue;
        }
        let root_str = format!("{letter}:\\");
        let root = to_wide(&root_str);
        if !is_ntfs_root(&root) {
            let p = std::path::PathBuf::from(root_str);
            if p.is_dir() && !roots.contains(&p) {
                roots.push(p);
            }
        }
    }
    roots
}

fn is_ntfs_root(root_wide: &[u16]) -> bool {
    let mut fs_name = [0u16; 32];
    // SAFETY: `root_wide` termina em nulo; `fs_name` tem tamanho exato informado.
    let ok = unsafe {
        GetVolumeInformationW(
            root_wide.as_ptr(),
            null_mut(),
            0,
            null_mut(),
            null_mut(),
            null_mut(),
            fs_name.as_mut_ptr(),
            fs_name.len() as u32,
        )
    };
    if ok == 0 {
        return false;
    }
    let len = fs_name
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(fs_name.len());
    let fs = String::from_utf16_lossy(&fs_name[..len]);
    fs.eq_ignore_ascii_case("NTFS")
}

/// Abre um handle para o volume NTFS (`\\.\X:`) com os direitos de acesso solicitados.
fn open_volume_with_access(
    letter: char,
    access: u32,
    overlapped: bool,
) -> Result<VolumeHandle, NtfsError> {
    let label = format!("{letter}:");
    let device = to_wide(&format!(r"\\.\{letter}:"));
    let flags = if overlapped { FILE_FLAG_OVERLAPPED } else { 0 };
    // SAFETY: `device` termina em nulo; abertura compartilhada do volume.
    let handle = unsafe {
        CreateFileW(
            device.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            null(),
            OPEN_EXISTING,
            flags,
            null_mut(),
        )
    };
    if handle == INVALID_HANDLE_VALUE || handle.is_null() {
        // SAFETY: lê código de erro da chamada anterior.
        let code = unsafe { GetLastError() };
        if code == ERROR_ACCESS_DENIED {
            return Err(NtfsError::AccessDenied { volume: label });
        }
        return Err(NtfsError::Win32 {
            volume: label,
            api: "CreateFileW",
            code,
        });
    }
    Ok(VolumeHandle(handle))
}

/// Abre um handle somente leitura para o volume NTFS (`\\.\X:`).
pub fn open_volume(letter: char, overlapped: bool) -> Result<VolumeHandle, NtfsError> {
    open_volume_with_access(letter, GENERIC_READ, overlapped)
}

fn query_journal_only(handle: HANDLE) -> Result<USN_JOURNAL_DATA_V0, u32> {
    // SAFETY: `USN_JOURNAL_DATA_V0` é POD.
    let mut journal: USN_JOURNAL_DATA_V0 = unsafe { std::mem::zeroed() };
    let mut returned = 0u32;

    // SAFETY: `handle` é um volume NTFS aberto; `journal` é gravável e tem tamanho informado.
    let ok = unsafe {
        DeviceIoControl(
            handle,
            FSCTL_QUERY_USN_JOURNAL,
            null(),
            0,
            (&mut journal as *mut USN_JOURNAL_DATA_V0).cast(),
            size_of::<USN_JOURNAL_DATA_V0>() as u32,
            &mut returned,
            null_mut(),
        )
    };
    if ok != 0 {
        Ok(journal)
    } else {
        // SAFETY: lê erro da chamada acima.
        Err(unsafe { GetLastError() })
    }
}

fn query_or_create_journal(
    handle: HANDLE,
    letter: char,
    label: &str,
) -> Result<USN_JOURNAL_DATA_V0, NtfsError> {
    match query_journal_only(handle) {
        Ok(journal) => return Ok(journal),
        Err(err) if err != ERROR_JOURNAL_NOT_ACTIVE => {
            return Err(NtfsError::Win32 {
                volume: label.to_string(),
                api: "FSCTL_QUERY_USN_JOURNAL",
                code: err,
            });
        }
        Err(_) => {}
    }

    // `FSCTL_CREATE_USN_JOURNAL` exige `GENERIC_READ | GENERIC_WRITE` no handle do volume.
    let rw_handle = open_volume_with_access(letter, GENERIC_READ | GENERIC_WRITE, false)?;
    let create = CREATE_USN_JOURNAL_DATA {
        MaximumSize: 32 * 1024 * 1024,
        AllocationDelta: 4 * 1024 * 1024,
    };
    let mut dummy = 0u32;
    // SAFETY: `rw_handle` aberto com leitura/escrita; `create` é válido pelo tempo da chamada.
    let created = unsafe {
        DeviceIoControl(
            rw_handle.0,
            FSCTL_CREATE_USN_JOURNAL,
            std::ptr::from_ref(&create).cast(),
            size_of::<CREATE_USN_JOURNAL_DATA>() as u32,
            null_mut(),
            0,
            &mut dummy,
            null_mut(),
        )
    };
    if created == 0 {
        // SAFETY: lê erro de `FSCTL_CREATE_USN_JOURNAL`.
        let code = unsafe { GetLastError() };
        return Err(NtfsError::Win32 {
            volume: label.to_string(),
            api: "FSCTL_CREATE_USN_JOURNAL",
            code,
        });
    }
    drop(rw_handle);

    query_journal_only(handle).map_err(|code| NtfsError::Win32 {
        volume: label.to_string(),
        api: "FSCTL_QUERY_USN_JOURNAL",
        code,
    })
}

/// Carrega toda a MFT de um volume NTFS via `FSCTL_ENUM_USN_DATA` na arena compacta.
/// Aceita opcionalmente um [`StopSignal`] para interromper varreduras obsoletas rapidamente.
pub fn scan_volume_mft(letter: char) -> Result<VolumeIndex, NtfsError> {
    scan_volume_mft_with_stop(letter, None)
}

pub(crate) fn scan_volume_mft_with_stop(
    letter: char,
    stop: Option<&StopSignal>,
) -> Result<VolumeIndex, NtfsError> {
    let label = format!("{letter}:");
    let vol_handle = open_volume(letter, false)?;

    // Captura `NextUsn` ANTES do scan para o watcher reaplicar eventos concorrentes, mas
    // passa `HighUsn: i64::MAX` em `MFT_ENUM_DATA_V0` para não omitir arquivos pré-existentes
    // que sofram escrita (`DATA_OVERWRITE`) durante a enumeração.
    let (journal_id, start_usn) = match query_or_create_journal(vol_handle.0, letter, &label) {
        Ok(j) => (j.UsnJournalID, j.NextUsn),
        Err(_) => (0, 0),
    };

    let mut med = MFT_ENUM_DATA_V0 {
        StartFileReferenceNumber: 0,
        LowUsn: 0,
        HighUsn: i64::MAX,
    };

    let mut buf = vec![0u64; IO_BUF_U64_LEN];
    let buf_byte_len = buf.len() * size_of::<u64>();
    let buf_byte_len_u32 = u32::try_from(buf_byte_len).unwrap_or(u32::MAX);
    let mut index = VolumeIndex::with_capacity(label.clone(), label.clone(), true, 65_536);
    index.journal_id = journal_id;
    index.last_usn = start_usn;

    loop {
        if stop.is_some_and(StopSignal::is_stopped) {
            break;
        }
        let mut bytes_returned = 0u32;
        // SAFETY: `med` é um `MFT_ENUM_DATA_V0` válido; `buf` tem 64 KiB alinhados a 8 bytes.
        let ok = unsafe {
            DeviceIoControl(
                vol_handle.0,
                FSCTL_ENUM_USN_DATA,
                std::ptr::from_ref(&med).cast(),
                size_of::<MFT_ENUM_DATA_V0>() as u32,
                buf.as_mut_ptr().cast(),
                buf_byte_len_u32,
                &mut bytes_returned,
                null_mut(),
            )
        };

        if ok == 0 {
            // SAFETY: lê código de erro da chamada anterior.
            let code = unsafe { GetLastError() };
            if code == ERROR_HANDLE_EOF {
                break;
            }
            if code == ERROR_ACCESS_DENIED {
                return Err(NtfsError::AccessDenied { volume: label });
            }
            return Err(NtfsError::Win32 {
                volume: label,
                api: "FSCTL_ENUM_USN_DATA",
                code,
            });
        }

        let n = (bytes_returned as usize).min(buf_byte_len);
        if n < size_of::<u64>() {
            break;
        }

        // Os primeiros 8 bytes são o próximo `StartFileReferenceNumber`.
        let next_frn = buf[0];
        if n == size_of::<u64>() {
            if next_frn == med.StartFileReferenceNumber {
                break;
            }
            med.StartFileReferenceNumber = next_frn;
            continue;
        }
        med.StartFileReferenceNumber = next_frn;

        // SAFETY: `n <= buf_byte_len`, então os `n` bytes pertencem ao buffer alinhado de 64 KiB.
        let raw_bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
        parse_usn_records(&raw_bytes[8..n], |rec, name| {
            let is_dir = (rec.FileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
            index.upsert(
                rec.FileReferenceNumber,
                rec.ParentFileReferenceNumber,
                name,
                is_dir,
            );
        });
    }

    index.shrink_to_fit();
    Ok(index)
}

/// Evento incremental decodificado do USN Journal.
#[derive(Debug, Clone)]
pub enum UsnEvent {
    Upsert {
        file_ref: u64,
        parent_ref: u64,
        name: String,
        is_dir: bool,
    },
    Delete {
        file_ref: u64,
    },
    HardLinkChange {
        file_ref: u64,
        parent_ref: u64,
        name: String,
        is_dir: bool,
    },
}

fn is_journal_reset_code(code: u32) -> bool {
    code == ERROR_JOURNAL_ENTRY_DELETED
        || code == ERROR_JOURNAL_NOT_ACTIVE
        || code == ERROR_JOURNAL_DELETE_IN_PROGRESS
}

fn classify_read_journal_error(
    handle: HANDLE,
    label: &str,
    expected_journal_id: u64,
    code: u32,
) -> NtfsError {
    if is_journal_reset_code(code) {
        return NtfsError::JournalReset {
            volume: label.to_string(),
        };
    }
    // Quando o USN Journal é recriado com novo `UsnJournalID`, o Windows retorna `ERROR_INVALID_PARAMETER` (87).
    if code == ERROR_INVALID_PARAMETER {
        match query_journal_only(handle) {
            Ok(j) if j.UsnJournalID != expected_journal_id => {
                return NtfsError::JournalReset {
                    volume: label.to_string(),
                };
            }
            Err(qerr) if is_journal_reset_code(qerr) => {
                return NtfsError::JournalReset {
                    volume: label.to_string(),
                };
            }
            _ => {}
        }
    }
    NtfsError::Win32 {
        volume: label.to_string(),
        api: "FSCTL_READ_USN_JOURNAL",
        code,
    }
}

/// Aguarda (com 0% CPU via Overlapped I/O + `WaitForMultipleObjects`) o próximo lote de eventos
/// do USN Journal de um volume NTFS.
pub(crate) fn wait_usn_batch(
    handle: &VolumeHandle,
    label: &str,
    journal_id: u64,
    start_usn: &mut i64,
    stop: &StopSignal,
    io_event: &OwnedEvent,
    buf: &mut [u64],
) -> Result<Vec<UsnEvent>, NtfsError> {
    let reason_mask = USN_REASON_FILE_CREATE
        | USN_REASON_FILE_DELETE
        | USN_REASON_RENAME_NEW_NAME
        | USN_REASON_HARD_LINK_CHANGE;
    let input = READ_USN_JOURNAL_DATA_V0 {
        StartUsn: *start_usn,
        ReasonMask: reason_mask,
        ReturnOnlyOnClose: 0,
        Timeout: 0,
        BytesToWaitFor: 1,
        UsnJournalID: journal_id,
    };

    io_event.reset();
    let io_event_raw = io_event.raw();

    // SAFETY: `OVERLAPPED` é POD (zero é válido); associamos nosso evento manual-reset de I/O.
    let mut ov: OVERLAPPED = unsafe { std::mem::zeroed() };
    ov.hEvent = io_event_raw;
    let mut bytes_returned = 0u32;
    let buf_byte_len = std::mem::size_of_val(buf);
    let buf_byte_len_u32 = u32::try_from(buf_byte_len).unwrap_or(u32::MAX);

    // SAFETY: `handle` aberto com `FILE_FLAG_OVERLAPPED`; `input`, `buf` e `ov` vivem até
    // o retorno de `GetOverlappedResult` ou `CancelIoEx`.
    let ok = unsafe {
        DeviceIoControl(
            handle.0,
            FSCTL_READ_USN_JOURNAL,
            std::ptr::from_ref(&input).cast(),
            size_of::<READ_USN_JOURNAL_DATA_V0>() as u32,
            buf.as_mut_ptr().cast(),
            buf_byte_len_u32,
            &mut bytes_returned,
            &mut ov,
        )
    };

    if ok == 0 {
        // SAFETY: lê erro imediato.
        let err = unsafe { GetLastError() };
        if err == ERROR_IO_PENDING {
            let handles = [io_event_raw, stop.raw_handle()];
            // SAFETY: ambos os handles são eventos Win32 válidos.
            let wait = unsafe { WaitForMultipleObjects(2, handles.as_ptr(), 0, INFINITE) };
            if wait != WAIT_OBJECT_0 || stop.is_stopped() {
                // SAFETY: cancela o I/O pendente antes de liberar `ov` e `buf` da pilha!
                unsafe {
                    CancelIoEx(handle.0, &ov);
                    let mut dummy = 0u32;
                    GetOverlappedResult(handle.0, &ov, &mut dummy, 1);
                }
                if wait == WAIT_OBJECT_0 + 1 || stop.is_stopped() {
                    return Ok(Vec::new());
                }
                // SAFETY: lê código de erro de `WaitForMultipleObjects` (`WAIT_FAILED`).
                let code = unsafe { GetLastError() };
                return Err(NtfsError::Win32 {
                    volume: label.to_string(),
                    api: "WaitForMultipleObjects",
                    code,
                });
            }
            // SAFETY: evento manual-reset de I/O já foi sinalizado; `bWait = FALSE` evita deadlock.
            let done = unsafe { GetOverlappedResult(handle.0, &ov, &mut bytes_returned, 0) };
            if done == 0 {
                // SAFETY: lê erro da conclusão overlapped.
                let code = unsafe { GetLastError() };
                if code == ERROR_OPERATION_ABORTED {
                    return Ok(Vec::new());
                }
                return Err(classify_read_journal_error(
                    handle.0, label, journal_id, code,
                ));
            }
        } else {
            return Err(classify_read_journal_error(
                handle.0, label, journal_id, err,
            ));
        }
    }

    let n = (bytes_returned as usize).min(buf_byte_len);
    if n < size_of::<i64>() {
        return Ok(Vec::new());
    }

    // Os primeiros 8 bytes retornados por `FSCTL_READ_USN_JOURNAL` são o próximo USN (`i64`).
    // Avança o cursor mesmo quando `n == 8` (sem registros no lote) para evitar busy-loop.
    *start_usn = buf[0] as i64;
    if n == size_of::<i64>() {
        return Ok(Vec::new());
    }

    let mut events = Vec::new();
    // SAFETY: `n <= buf_byte_len`, portanto os `n` bytes pertencem ao slice `buf`.
    let raw_bytes = unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), n) };
    parse_usn_records(&raw_bytes[8..n], |rec, name| {
        if (rec.Reason & USN_REASON_FILE_DELETE) != 0 {
            events.push(UsnEvent::Delete {
                file_ref: rec.FileReferenceNumber,
            });
        } else if (rec.Reason & (USN_REASON_FILE_CREATE | USN_REASON_RENAME_NEW_NAME)) != 0 {
            let is_dir = (rec.FileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
            events.push(UsnEvent::Upsert {
                file_ref: rec.FileReferenceNumber,
                parent_ref: rec.ParentFileReferenceNumber,
                name: name.to_string(),
                is_dir,
            });
        } else if (rec.Reason & USN_REASON_HARD_LINK_CHANGE) != 0 {
            let is_dir = (rec.FileAttributes & FILE_ATTRIBUTE_DIRECTORY) != 0;
            events.push(UsnEvent::HardLinkChange {
                file_ref: rec.FileReferenceNumber,
                parent_ref: rec.ParentFileReferenceNumber,
                name: name.to_string(),
                is_dir,
            });
        }
    });

    Ok(events)
}

/// Faz parse seguro (com checagem de limites e suporte a registros não-V2) de registros USN.
fn parse_usn_records(bytes: &[u8], mut on_record: impl FnMut(&USN_RECORD_V2, &str)) {
    let mut offset = 0usize;
    let common_header_size = 8usize; // RecordLength (4) + MajorVersion (2) + MinorVersion (2)
    let v2_size = size_of::<USN_RECORD_V2>();
    let mut name_buf = String::with_capacity(128);

    while offset
        .checked_add(common_header_size)
        .is_some_and(|end| end <= bytes.len())
    {
        let rec_len = u32::from_le_bytes(bytes[offset..offset + 4].try_into().unwrap()) as usize;
        let major_version = u16::from_le_bytes(bytes[offset + 4..offset + 6].try_into().unwrap());
        if rec_len < common_header_size {
            break;
        }
        let Some(rec_end) = offset.checked_add(rec_len) else {
            break;
        };
        if rec_end > bytes.len() {
            break;
        }

        if major_version == 2 && rec_len >= v2_size {
            // SAFETY: validamos `offset + v2_size <= rec_end <= bytes.len()`; `read_unaligned` elimina requisito de alinhamento.
            let rec: USN_RECORD_V2 = unsafe {
                std::ptr::read_unaligned(bytes.as_ptr().add(offset).cast::<USN_RECORD_V2>())
            };
            let fn_off = rec.FileNameOffset as usize;
            let fn_len = rec.FileNameLength as usize;
            if fn_off >= USN_RECORD_V2_FILENAME_MIN_OFFSET
                && fn_len > 0
                && fn_len.is_multiple_of(2)
                && fn_off.checked_add(fn_len).is_some_and(|end| end <= rec_len)
            {
                let start = offset + fn_off;
                let slice = &bytes[start..start + fn_len];
                name_buf.clear();
                decode_utf16le_into(slice, &mut name_buf);
                on_record(&rec, &name_buf);
            }
        }
        offset = rec_end;
    }
}

fn decode_utf16le_into(bytes: &[u8], dst: &mut String) {
    let units = bytes
        .as_chunks::<2>()
        .0
        .iter()
        .map(|&pair| u16::from_le_bytes(pair));
    for ch in char::decode_utf16(units) {
        dst.push(ch.unwrap_or(char::REPLACEMENT_CHARACTER));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn build_v2_record(frn: u64, parent: u64, reason: u32, name: &str) -> Vec<u8> {
        let name_units: Vec<u16> = name.encode_utf16().collect();
        let name_bytes_len = name_units.len() * 2;
        let raw_len = 60 + name_bytes_len;
        let rec_len = (raw_len + 7) & !7; // alinhado a 8 bytes
        let mut buf = vec![0u8; rec_len];
        buf[0..4].copy_from_slice(&(rec_len as u32).to_le_bytes());
        buf[4..6].copy_from_slice(&2u16.to_le_bytes()); // MajorVersion = 2
        buf[8..16].copy_from_slice(&frn.to_le_bytes());
        buf[16..24].copy_from_slice(&parent.to_le_bytes());
        buf[40..44].copy_from_slice(&reason.to_le_bytes());
        buf[56..58].copy_from_slice(&(name_bytes_len as u16).to_le_bytes());
        buf[58..60].copy_from_slice(&60u16.to_le_bytes());
        for (i, u) in name_units.iter().enumerate() {
            let off = 60 + i * 2;
            buf[off..off + 2].copy_from_slice(&u.to_le_bytes());
        }
        buf
    }

    #[test]
    fn parse_drive_filter_letter_rejects_words() {
        assert_eq!(parse_drive_filter_letter("c"), Some('C'));
        assert_eq!(parse_drive_filter_letter("D:"), Some('D'));
        assert_eq!(parse_drive_filter_letter(r" E:\ "), Some('E'));
        assert_eq!(parse_drive_filter_letter("f:/"), Some('F'));
        assert_eq!(parse_drive_filter_letter("Data"), None);
        assert_eq!(parse_drive_filter_letter(""), None);
        assert_eq!(parse_drive_filter_letter("1:"), None);
    }

    #[test]
    fn parse_usn_records_skips_smaller_v4_and_rejects_bad_offsets() {
        let mut stream = Vec::new();
        // Registro V4 sintético de 40 bytes (< size_of::<USN_RECORD_V2>() = 64).
        let mut v4 = vec![0u8; 40];
        v4[0..4].copy_from_slice(&40u32.to_le_bytes());
        v4[4..6].copy_from_slice(&4u16.to_le_bytes());
        stream.extend_from_slice(&v4);

        // Registro V2 malformado com FileNameOffset < 60 (deve ser ignorado sem quebrar o stream).
        let mut bad = build_v2_record(10, 5, USN_REASON_FILE_CREATE, "bad.txt");
        bad[58..60].copy_from_slice(&12u16.to_le_bytes());
        stream.extend_from_slice(&bad);

        // Registro V2 válido logo em seguida.
        stream.extend_from_slice(&build_v2_record(42, 5, USN_REASON_FILE_CREATE, "ok.txt"));

        let mut names = Vec::new();
        parse_usn_records(&stream, |rec, name| {
            names.push((rec.FileReferenceNumber, name.to_string()));
        });
        assert_eq!(names, vec![(42, "ok.txt".to_string())]);
    }
}
