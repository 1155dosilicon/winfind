//! Ícone discreto na bandeja do sistema (`Shell_NotifyIconW`) e menu de contexto.

use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{HWND, POINT};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::HiDpi::{GetDpiForSystem, GetSystemMetricsForDpi};
use windows_sys::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, DestroyMenu, GetCursorPos, HICON, IDI_APPLICATION, IMAGE_ICON,
    LR_DEFAULTCOLOR, LR_SHARED, LoadIconW, LoadImageW, MF_GRAYED, MF_SEPARATOR, MF_STRING,
    PostMessageW, SM_CXSMICON, SetForegroundWindow, TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON,
    TrackPopupMenu, WM_APP, WM_NULL,
};

use crate::instance::to_wide;

pub const WM_APP_TRAY: u32 = WM_APP + 11;

pub const CMD_OPEN: usize = 100;
pub const CMD_REINDEX: usize = 101;
pub const CMD_CONFIG: usize = 102;
pub const CMD_EXIT: usize = 103;

/// Ação escolhida pelo usuário no menu da bandeja.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayAction {
    Open,
    Reindex,
    EditConfig,
    Exit,
}

pub struct TrayIcon {
    ctrl_hwnd: HWND,
    icon: HICON,
    tooltip: String,
    added: bool,
}

impl TrayIcon {
    pub(crate) fn new(ctrl_hwnd: HWND, tooltip: impl Into<String>) -> Self {
        Self {
            ctrl_hwnd,
            icon: load_app_icon(),
            tooltip: tooltip.into(),
            added: false,
        }
    }

    fn build_nid(&self) -> NOTIFYICONDATAW {
        // SAFETY: `NOTIFYICONDATAW` é POD (zero é válido).
        let mut nid: NOTIFYICONDATAW = unsafe { std::mem::zeroed() };
        nid.cbSize = size_of::<NOTIFYICONDATAW>() as u32;
        nid.hWnd = self.ctrl_hwnd;
        nid.uID = 1;
        nid
    }

    /// Adiciona (ou readiciona após reinício do Explorer) o ícone na bandeja.
    pub fn show(&mut self) {
        let mut nid = self.build_nid();
        nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
        nid.uCallbackMessage = WM_APP_TRAY;
        nid.hIcon = self.icon;
        write_tip(&mut nid.szTip, &self.tooltip);
        // SAFETY: `nid` preenchido com `cbSize` válido.
        let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &nid) };
        if ok != 0 {
            self.added = true;
        }
    }

    /// Atualiza apenas o texto do tooltip (ex.: status do índice NTFS ou aviso fallback).
    pub fn set_tooltip(&mut self, tooltip: impl Into<String>) {
        self.tooltip = tooltip.into();
        if !self.added {
            return;
        }
        let mut nid = self.build_nid();
        nid.uFlags = NIF_TIP;
        write_tip(&mut nid.szTip, &self.tooltip);
        // SAFETY: `nid` identifica o ícone já adicionado.
        unsafe {
            Shell_NotifyIconW(NIM_MODIFY, &nid);
        }
    }

    /// Exibe o menu de contexto na posição do cursor.
    pub fn show_menu(&self, status_label: &str, hotkey_label: &str) -> Option<TrayAction> {
        show_context_menu(self.ctrl_hwnd, status_label, hotkey_label)
    }

    /// Remove o ícone da bandeja ao sair.
    pub fn remove(&mut self) {
        if !self.added {
            return;
        }
        let nid = self.build_nid();
        // SAFETY: `nid` identifica o ícone criado anteriormente.
        unsafe {
            Shell_NotifyIconW(NIM_DELETE, &nid);
        }
        self.added = false;
    }
}

impl Drop for TrayIcon {
    fn drop(&mut self) {
        self.remove();
    }
}

/// Exibe o menu de contexto modal fora do borrow de `WindowState` (evita reentrância de `RefCell`).
pub(crate) fn show_context_menu(
    ctrl_hwnd: HWND,
    status_label: &str,
    hotkey_label: &str,
) -> Option<TrayAction> {
    let open_text = format!("Abrir winfind ({hotkey_label})");
    let items: [(u32, usize, &str); 6] = [
        (MF_STRING | MF_GRAYED, 0, status_label),
        (MF_SEPARATOR, 0, ""),
        (MF_STRING, CMD_OPEN, &open_text),
        (MF_STRING, CMD_REINDEX, "Reindexar índice NTFS e apps"),
        (MF_STRING, CMD_CONFIG, "Editar configuração (config.toml)"),
        (MF_STRING, CMD_EXIT, "Sair"),
    ];

    let mut pt = POINT { x: 0, y: 0 };
    // SAFETY: `pt` é gravável.
    unsafe {
        GetCursorPos(&mut pt);
    }

    // SAFETY: cria menu popup temporário, exibe e destrói imediatamente após `TrackPopupMenu`.
    let cmd = unsafe {
        let menu = CreatePopupMenu();
        if menu.is_null() {
            return None;
        }
        for (flags, id, label) in items {
            let w = to_wide(label);
            AppendMenuW(
                menu,
                flags,
                id,
                if label.is_empty() { null() } else { w.as_ptr() },
            );
        }
        SetForegroundWindow(ctrl_hwnd);
        let chosen = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            ctrl_hwnd,
            null(),
        );
        PostMessageW(ctrl_hwnd, WM_NULL, 0, 0);
        DestroyMenu(menu);
        chosen
    };

    match cmd as usize {
        CMD_OPEN => Some(TrayAction::Open),
        CMD_REINDEX => Some(TrayAction::Reindex),
        CMD_CONFIG => Some(TrayAction::EditConfig),
        CMD_EXIT => Some(TrayAction::Exit),
        _ => None,
    }
}

/// Copia `text` em UTF-16 para `dst` com terminador nulo, sem cortar pares substitutos no meio.
fn write_tip(dst: &mut [u16], text: &str) {
    dst.fill(0);
    let max_units = dst.len().saturating_sub(1);
    let mut pos = 0usize;
    let mut buf = [0u16; 2];
    for ch in text.chars() {
        let encoded = ch.encode_utf16(&mut buf);
        if pos + encoded.len() > max_units {
            break;
        }
        dst[pos..pos + encoded.len()].copy_from_slice(encoded);
        pos += encoded.len();
    }
}

/// Carrega o recurso de ícone ID 1 embutido pelo `winresource` com `LR_SHARED` (evita vazamento
/// de `HICON` em `WNDCLASSEXW` e `TrayIcon`, com fallback para ícone padrão do sistema).
pub fn load_app_icon() -> HICON {
    // SAFETY: recurso ID 1 (`MAKEINTRESOURCEW(1)`) do módulo atual com `LR_SHARED`;
    // se ausente, usa `IDI_APPLICATION` (também compartilhado pelo sistema).
    unsafe {
        let size = GetSystemMetricsForDpi(SM_CXSMICON, GetDpiForSystem());
        let icon = LoadImageW(
            GetModuleHandleW(null()),
            1 as _,
            IMAGE_ICON,
            size,
            size,
            LR_DEFAULTCOLOR | LR_SHARED,
        ) as HICON;
        if !icon.is_null() {
            return icon;
        }
        LoadIconW(null_mut(), IDI_APPLICATION)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn write_tip_does_not_split_surrogate_pairs() {
        // Capacidade útil = 3 UTF-16 code units (slot 3 fica NUL).
        // "ab😀" precisa de 2 + 2 = 4 units -> o emoji não pode ser cortado ao meio!
        let mut dst = [0u16; 4];
        write_tip(&mut dst, "ab😀");
        assert_eq!(dst, [b'a' as u16, b'b' as u16, 0, 0]);
        assert!(char::decode_utf16(dst.iter().copied().take_while(|&u| u != 0)).all(|r| r.is_ok()));
    }
}
