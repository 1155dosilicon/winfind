//! Utilitários UTF-16 e controle de instância única via Named Mutex.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_ACCESS_DENIED, ERROR_ALREADY_EXISTS, GetLastError, HANDLE, HWND,
};
use windows_sys::Win32::System::Threading::CreateMutexW;
use windows_sys::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    FindWindowW, MSGFLT_ALLOW, PostMessageW, RegisterWindowMessageW,
};

pub const CTRL_CLASS_NAME: &str = "WinFindControlWindow";
pub const LAUNCHER_CLASS_NAME: &str = "WinFindLauncherWindow";
const SHOW_MSG_NAME: &str = "WinFindShowExistingInstance";
const MUTEX_NAME: &str = r"Local\WinFindSingleInstance";

/// Converte `&str` para UTF-16 terminado em nulo.
pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Configura Per-Monitor DPI Awareness v2 para o processo inteiro.
pub fn init_process_dpi() {
    // SAFETY: constante de contexto válida da Win32 API; seguro chamar no início do processo.
    unsafe {
        SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }
}

/// Mensagem registrada para acordar/exibir a instância já aberta do `winfind`.
pub fn show_instance_message() -> u32 {
    let name = to_wide(SHOW_MSG_NAME);
    // SAFETY: `name` termina em nulo e vive durante a chamada.
    unsafe { RegisterWindowMessageW(name.as_ptr()) }
}

/// Permite que instâncias não elevadas enviem `msg` para uma instância elevada (UIPI).
pub(crate) fn allow_uipi_message(hwnd: HWND, msg: u32) {
    // `ChangeWindowMessageFilterEx` reside em user32.dll; declaramos o símbolo via windows_sys.
    use windows_sys::Win32::UI::WindowsAndMessaging::ChangeWindowMessageFilterEx;
    // SAFETY: `hwnd` é uma janela válida do processo atual; `pChangeFilterStruct` nulo é aceito.
    unsafe {
        ChangeWindowMessageFilterEx(hwnd, msg, MSGFLT_ALLOW, null_mut());
    }
}

/// Guarda do mutex de instância única; fechado automaticamente no `Drop`.
pub struct SingleInstance {
    handle: HANDLE,
}

impl Drop for SingleInstance {
    fn drop(&mut self) {
        // SAFETY: `self.handle` foi criado por `CreateMutexW` e só é fechado aqui.
        unsafe {
            CloseHandle(self.handle);
        }
    }
}

/// Tenta adquirir o mutex de instância única.
/// Se já existir outra instância, envia a mensagem para exibir a janela existente e retorna `None`.
pub fn acquire_single_instance() -> Option<SingleInstance> {
    let name = to_wide(MUTEX_NAME);
    // SAFETY: `name` termina em nulo; atributos nulos = padrão; `GetLastError` lê o erro imediato.
    let (mutex, err) = unsafe { (CreateMutexW(null(), 0, name.as_ptr()), GetLastError()) };
    if mutex.is_null() {
        notify_existing_instance();
        return None;
    }
    if err == ERROR_ALREADY_EXISTS || err == ERROR_ACCESS_DENIED {
        // SAFETY: `mutex` não é nulo e não será mais usado.
        unsafe {
            CloseHandle(mutex);
        }
        notify_existing_instance();
        return None;
    }
    Some(SingleInstance { handle: mutex })
}

/// Localiza a janela de controle da instância já aberta e pede para ela se exibir.
pub fn notify_existing_instance() {
    let class = to_wide(CTRL_CLASS_NAME);
    // SAFETY: `class` termina em nulo; `FindWindowW` aceita título nulo.
    let hwnd = unsafe { FindWindowW(class.as_ptr(), null()) };
    if !hwnd.is_null() {
        let msg = show_instance_message();
        // SAFETY: `PostMessageW` apenas enfileira a mensagem sem risco de UB.
        unsafe {
            PostMessageW(hwnd, msg, 0, 0);
        }
    }
}
