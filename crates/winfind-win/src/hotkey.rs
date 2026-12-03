//! Registro de atalho global (`RegisterHotKey`) e hook opcional `WH_KEYBOARD_LL`
//! para interceptar `Win+R` / `Win+S` (somente instalado quando habilitado na config).

use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU8, AtomicU32, Ordering};
use std::sync::mpsc;
use std::thread::JoinHandle;

use windows_sys::Win32::Foundation::{GetLastError, HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_HIGHEST,
};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, MOD_ALT, MOD_CONTROL,
    MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey, SendInput, UnregisterHotKey, VK_LCONTROL,
    VK_LMENU, VK_LSHIFT, VK_LWIN, VK_RCONTROL, VK_RMENU, VK_RSHIFT, VK_RWIN, VK_SPACE,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
    PM_NOREMOVE, PeekMessageW, PostMessageW, PostThreadMessageW, SetWindowsHookExW,
    TranslateMessage, UnhookWindowsHookEx, WH_KEYBOARD_LL, WM_APP, WM_KEYDOWN, WM_KEYUP, WM_QUIT,
    WM_SYSKEYDOWN, WM_SYSKEYUP, WM_USER,
};

use winfind_core::config::HotkeyConfig;
use winfind_core::fold_str;

use crate::error::WinError;

pub const HOTKEY_TOGGLE_ID: i32 = 1;
/// Mensagem postada pelo hook `WH_KEYBOARD_LL` para a janela de controle alternar o launcher.
pub const WM_APP_HOOK_TOGGLE: u32 = WM_APP + 10;

const FLAG_WIN_R: u8 = 0b01;
const FLAG_WIN_S: u8 = 0b10;

const MOD_BIT_LWIN: u8 = 1 << 0;
const MOD_BIT_RWIN: u8 = 1 << 1;
const MOD_BIT_LSHIFT: u8 = 1 << 2;
const MOD_BIT_RSHIFT: u8 = 1 << 3;
const MOD_BIT_LCTRL: u8 = 1 << 4;
const MOD_BIT_RCTRL: u8 = 1 << 5;
const MOD_BIT_LALT: u8 = 1 << 6;
const MOD_BIT_RALT: u8 = 1 << 7;
const MOD_WIN_MASK: u8 = MOD_BIT_LWIN | MOD_BIT_RWIN;

static HOOK_TARGET: AtomicPtr<c_void> = AtomicPtr::new(null_mut());
static HOOK_FLAGS: AtomicU8 = AtomicU8::new(0);
static HOOK_MODS: AtomicU8 = AtomicU8::new(0);
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static SWALLOW_R_UP: AtomicBool = AtomicBool::new(false);
static SWALLOW_S_UP: AtomicBool = AtomicBool::new(false);
static HOOK_THREAD: Mutex<Option<JoinHandle<()>>> = Mutex::new(None);

/// Atalho analisado para uso em `RegisterHotKey`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedHotkey {
    pub modifiers: u32,
    pub vk: u32,
}

/// Interpreta uma string como `"Alt+Space"`, `"Ctrl+Space"`, `"Alt+Espaço"`, `"Ctrl+Alt+F"`.
pub fn parse_hotkey(spec: &str) -> Result<ParsedHotkey, WinError> {
    let mut modifiers = MOD_NOREPEAT;
    let mut vk: Option<u32> = None;

    let set_vk = |slot: &mut Option<u32>, code: u32| -> Result<(), WinError> {
        if slot.is_some() {
            return Err(WinError::InvalidHotkey(spec.to_string()));
        }
        *slot = Some(code);
        Ok(())
    };

    for raw_part in spec.split('+') {
        let part = fold_str(raw_part.trim());
        if part.is_empty() {
            return Err(WinError::InvalidHotkey(spec.to_string()));
        }
        match part.as_str() {
            "alt" => modifiers |= MOD_ALT,
            "ctrl" | "control" => modifiers |= MOD_CONTROL,
            "shift" => modifiers |= MOD_SHIFT,
            "win" | "super" | "meta" => modifiers |= MOD_WIN,
            "space" | "espaco" => set_vk(&mut vk, u32::from(VK_SPACE))?,
            "tab" => set_vk(&mut vk, 0x09)?,
            "enter" | "return" => set_vk(&mut vk, 0x0D)?,
            other => {
                if let Some(rest) = other.strip_prefix('f')
                    && let Ok(n) = rest.parse::<u32>()
                    && (1..=24).contains(&n)
                {
                    set_vk(&mut vk, 0x70 + n - 1)?;
                } else if other.len() == 1 {
                    let b = other.as_bytes()[0];
                    if b.is_ascii_alphanumeric() {
                        set_vk(&mut vk, u32::from(b.to_ascii_uppercase()))?;
                    } else {
                        return Err(WinError::InvalidHotkey(spec.to_string()));
                    }
                } else {
                    return Err(WinError::InvalidHotkey(spec.to_string()));
                }
            }
        }
    }

    let Some(vk) = vk else {
        return Err(WinError::InvalidHotkey(spec.to_string()));
    };
    if modifiers == MOD_NOREPEAT {
        return Err(WinError::InvalidHotkey(format!(
            "{spec} (precisa de ao menos um modificador)"
        )));
    }
    Ok(ParsedHotkey { modifiers, vk })
}

/// Registra o atalho principal na janela de controle.
pub(crate) fn register_toggle_hotkey(hwnd: HWND, spec: &str) -> Result<(), WinError> {
    let parsed = parse_hotkey(spec)?;
    // SAFETY: `hwnd` é uma janela válida desta thread; parâmetros numéricos validados acima.
    let ok = unsafe { RegisterHotKey(hwnd, HOTKEY_TOGGLE_ID, parsed.modifiers, parsed.vk) };
    if ok == 0 {
        // SAFETY: lê último erro da thread.
        let code = unsafe { GetLastError() };
        return Err(WinError::Win32 {
            api: "RegisterHotKey",
            code,
        });
    }
    Ok(())
}

/// Remove o atalho principal registrado.
pub(crate) fn unregister_toggle_hotkey(hwnd: HWND) {
    // SAFETY: `hwnd` é a janela de controle desta thread.
    unsafe {
        UnregisterHotKey(hwnd, HOTKEY_TOGGLE_ID);
    }
}

/// Envia uma tecla inócua (`0xFF`) para impedir o Menu Iniciar de abrir ao soltar `Win`
/// depois de interceptarmos `Win+R` ou `Win+S`. Chamada fora do callback `WH_KEYBOARD_LL`.
pub(crate) fn suppress_start_menu_on_win_release() {
    let inputs = [
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0xFF,
                    wScan: 0,
                    dwFlags: 0,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
        INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: 0xFF,
                    wScan: 0,
                    dwFlags: KEYEVENTF_KEYUP,
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        },
    ];
    // SAFETY: slice válido de 2 estruturas `INPUT`.
    unsafe {
        SendInput(
            inputs.len() as u32,
            inputs.as_ptr(),
            size_of::<INPUT>() as i32,
        );
    }
}

#[inline]
fn modifier_bit(vk: u32) -> u8 {
    match vk as u16 {
        x if x == VK_LWIN => MOD_BIT_LWIN,
        x if x == VK_RWIN => MOD_BIT_RWIN,
        x if x == VK_LSHIFT => MOD_BIT_LSHIFT,
        x if x == VK_RSHIFT => MOD_BIT_RSHIFT,
        x if x == VK_LCONTROL => MOD_BIT_LCTRL,
        x if x == VK_RCONTROL => MOD_BIT_RCTRL,
        x if x == VK_LMENU => MOD_BIT_LALT,
        x if x == VK_RMENU => MOD_BIT_RALT,
        _ => 0,
    }
}

#[inline]
fn only_win_modifier_down(mods: u8) -> bool {
    (mods & MOD_WIN_MASK) != 0 && (mods & !MOD_WIN_MASK) == 0
}

unsafe extern "system" fn keyboard_hook_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if code == HC_ACTION as i32 {
        // SAFETY: com `HC_ACTION`, `lparam` aponta para um `KBDLLHOOKSTRUCT` válido (contrato `WH_KEYBOARD_LL`).
        let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
        // Ignora teclas injetadas (inclusive nosso próprio `SendInput(0xFF)`), evitando reentrância.
        if (info.flags & LLKHF_INJECTED) != 0 {
            // SAFETY: repassa ao próximo hook da cadeia.
            return unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) };
        }

        let msg = wparam as u32;
        let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
        let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

        let mbit = modifier_bit(info.vkCode);
        if mbit != 0 {
            if is_down {
                HOOK_MODS.fetch_or(mbit, Ordering::Relaxed);
            } else if is_up {
                HOOK_MODS.fetch_and(!mbit, Ordering::Relaxed);
            }
            // SAFETY: repassa modificadores normalmente.
            return unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) };
        }

        let flags = HOOK_FLAGS.load(Ordering::Relaxed);
        let mods = HOOK_MODS.load(Ordering::Relaxed);

        if is_down && only_win_modifier_down(mods) {
            if info.vkCode == 0x52 && (flags & FLAG_WIN_R != 0) {
                // Só envia toggle no primeiro keydown (ignora auto-repeat enquanto segura a tecla).
                if !SWALLOW_R_UP.swap(true, Ordering::Relaxed) {
                    let target = HOOK_TARGET.load(Ordering::Acquire);
                    if !target.is_null() {
                        // SAFETY: `PostMessageW` apenas enfileira na janela de controle sem bloquear o hook.
                        unsafe {
                            PostMessageW(target, WM_APP_HOOK_TOGGLE, 0, 0);
                        }
                    }
                }
                return 1;
            }
            if info.vkCode == 0x53 && (flags & FLAG_WIN_S != 0) {
                if !SWALLOW_S_UP.swap(true, Ordering::Relaxed) {
                    let target = HOOK_TARGET.load(Ordering::Acquire);
                    if !target.is_null() {
                        // SAFETY: `PostMessageW` apenas enfileira na janela de controle sem bloquear o hook.
                        unsafe {
                            PostMessageW(target, WM_APP_HOOK_TOGGLE, 0, 0);
                        }
                    }
                }
                return 1;
            }
        } else if is_up {
            if info.vkCode == 0x52 && SWALLOW_R_UP.swap(false, Ordering::Relaxed) {
                return 1;
            }
            if info.vkCode == 0x53 && SWALLOW_S_UP.swap(false, Ordering::Relaxed) {
                return 1;
            }
        }
    }
    // SAFETY: repassa os mesmos argumentos ao próximo hook da cadeia.
    unsafe { CallNextHookEx(null_mut(), code, wparam, lparam) }
}

/// Inicia a thread de `WH_KEYBOARD_LL` somente se `intercept_win_r` ou `intercept_win_s` estiver ativo.
pub(crate) fn start_optional_keyboard_hook(ctrl_hwnd: HWND, cfg: &HotkeyConfig) {
    let mut flags = 0u8;
    if cfg.intercept_win_r {
        flags |= FLAG_WIN_R;
    }
    if cfg.intercept_win_s {
        flags |= FLAG_WIN_S;
    }
    if flags == 0 {
        return;
    }
    stop_optional_keyboard_hook();

    HOOK_TARGET.store(ctrl_hwnd, Ordering::Release);
    HOOK_FLAGS.store(flags, Ordering::Relaxed);
    HOOK_MODS.store(0, Ordering::Relaxed);
    SWALLOW_R_UP.store(false, Ordering::Relaxed);
    SWALLOW_S_UP.store(false, Ordering::Relaxed);

    let (ready_tx, ready_rx) = mpsc::sync_channel::<u32>(1);
    let Ok(handle) = std::thread::Builder::new()
        .name("winfind-kbd-hook".into())
        .spawn(move || {
            // SAFETY: garante a criação da fila de mensagens da thread ANTES de publicar `HOOK_THREAD_ID`.
            let tid = unsafe {
                SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
                let mut msg: MSG = std::mem::zeroed();
                PeekMessageW(&mut msg, null_mut(), WM_USER, WM_USER, PM_NOREMOVE);
                GetCurrentThreadId()
            };
            // SAFETY: `keyboard_hook_proc` tem assinatura `HOOKPROC` válida pelo tempo de vida do processo.
            let hook = unsafe {
                SetWindowsHookExW(
                    WH_KEYBOARD_LL,
                    Some(keyboard_hook_proc),
                    GetModuleHandleW(null()),
                    0,
                )
            };
            if hook.is_null() {
                let _ = ready_tx.send(0);
                return;
            }
            HOOK_THREAD_ID.store(tid, Ordering::Release);
            let _ = ready_tx.send(tid);

            // SAFETY: `MSG` é POD (zero é válido) e exclusivo desta thread.
            unsafe {
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                UnhookWindowsHookEx(hook);
            }
            HOOK_THREAD_ID.store(0, Ordering::Release);
        })
    else {
        return;
    };

    let started_tid = ready_rx.recv().unwrap_or(0);
    if started_tid != 0 {
        if let Ok(mut slot) = HOOK_THREAD.lock() {
            *slot = Some(handle);
        }
    } else {
        let _ = handle.join();
    }
}

/// Encerra a thread do hook global de teclado com segurança (aguarda `join`).
pub(crate) fn stop_optional_keyboard_hook() {
    HOOK_TARGET.store(null_mut(), Ordering::Release);
    HOOK_FLAGS.store(0, Ordering::Relaxed);
    HOOK_MODS.store(0, Ordering::Relaxed);
    SWALLOW_R_UP.store(false, Ordering::Relaxed);
    SWALLOW_S_UP.store(false, Ordering::Relaxed);

    let tid = HOOK_THREAD_ID.swap(0, Ordering::AcqRel);
    if tid != 0 {
        // SAFETY: a fila de mensagens da thread foi criada antes de `HOOK_THREAD_ID` ser publicado.
        unsafe {
            PostThreadMessageW(tid, WM_QUIT, 0, 0);
        }
    }
    if let Ok(mut slot) = HOOK_THREAD.lock()
        && let Some(handle) = slot.take()
    {
        let _ = handle.join();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_hotkeys() {
        let hk = parse_hotkey("Alt+Space").expect("Alt+Space");
        assert_eq!(hk.modifiers, MOD_ALT | MOD_NOREPEAT);
        assert_eq!(hk.vk, u32::from(VK_SPACE));

        let hk_pt = parse_hotkey("Alt+ESPAÇO").expect("Alt+ESPAÇO maiúsculo");
        assert_eq!(hk_pt.modifiers, MOD_ALT | MOD_NOREPEAT);
        assert_eq!(hk_pt.vk, u32::from(VK_SPACE));

        let hk2 = parse_hotkey("Ctrl+Shift+F12").expect("Ctrl+Shift+F12");
        assert_eq!(hk2.modifiers, MOD_CONTROL | MOD_SHIFT | MOD_NOREPEAT);
        assert_eq!(hk2.vk, 0x7B);

        assert!(parse_hotkey("Space").is_err());
        assert!(parse_hotkey("Alt+Invalido").is_err());
        assert!(parse_hotkey("Alt+A+B").is_err());
        assert!(parse_hotkey("Alt++Space").is_err());
    }

    #[test]
    fn only_win_modifier_down_rejects_win_shift_s() {
        assert!(only_win_modifier_down(MOD_BIT_LWIN));
        assert!(only_win_modifier_down(MOD_BIT_RWIN));
        assert!(!only_win_modifier_down(0));
        assert!(!only_win_modifier_down(MOD_BIT_LWIN | MOD_BIT_LSHIFT));
        assert!(!only_win_modifier_down(MOD_BIT_LWIN | MOD_BIT_LCTRL));
        assert!(!only_win_modifier_down(MOD_BIT_LWIN | MOD_BIT_LALT));
    }
}
