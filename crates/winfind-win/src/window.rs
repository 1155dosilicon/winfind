//! Loop Win32, janela flutuante do launcher, foco confiável sobre janelas elevadas,
//! entrada de teclado/mouse e integração com threads de busca e ícones.

use std::cell::RefCell;
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, AtomicU32, Ordering::Relaxed};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, EndPaint, GetMonitorInfoW, HMONITOR, InvalidateRect, MONITOR_DEFAULTTONEAREST,
    MONITORINFO, MonitorFromPoint, MonitorFromWindow, PAINTSTRUCT,
};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows_sys::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    GetKeyState, SetFocus, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME,
    VK_LEFT, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT, VK_SHIFT, VK_TAB, VK_UP,
};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

use winfind_core::{Action, Config, ParsedQuery, SearchItem};

use crate::actions::{self, ActivationMode};
use crate::error::WinError;
use crate::hotkey::{
    HOTKEY_TOGGLE_ID, WM_APP_HOOK_TOGGLE, register_toggle_hotkey, start_optional_keyboard_hook,
    stop_optional_keyboard_hook, suppress_start_menu_on_win_release, unregister_toggle_hotkey,
};
use crate::icons::{IconLoader, WM_APP_ICON_READY};
use crate::input::TextInput;
use crate::instance::{
    CTRL_CLASS_NAME, LAUNCHER_CLASS_NAME, allow_uipi_message, show_instance_message, to_wide,
};
use crate::render::{
    FOOTER_HEIGHT, HEADER_HEIGHT, LIST_PAD_Y, ROW_HEIGHT, RenderState, Renderer, apply_dwm_style,
    compute_window_height_dip, row_at_y_dip,
};
use crate::tray::{TrayAction, TrayIcon, WM_APP_TRAY, load_app_icon, show_context_menu};

const WM_APP_INBOX: u32 = WM_APP + 13;
const ID_CARET_TIMER: usize = 1;
const CARET_BLINK_MS: u32 = 530;

static MSG_TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static MSG_SHOW_EXISTING: AtomicU32 = AtomicU32::new(0);

/// Retorno de chamadas que conectam a UI (`winfind-win`) ao motor de busca em `winfind-app`.
pub trait AppCallbacks: Send + Sync + 'static {
    fn on_query_changed(&self, query: &str, generation: u64);
    fn on_autocomplete(&self, raw: &str) -> Option<String>;
    fn on_activate(&self, query: &str, item: &SearchItem, mode: ActivationMode);
    fn on_reindex(&self);
    fn on_open_config(&self);
}

#[derive(Default)]
struct UiInbox {
    results: Option<(u64, Vec<SearchItem>, f32)>,
    status: Option<StatusUpdate>,
    request_show: bool,
}

#[derive(Clone)]
pub struct StatusUpdate {
    pub status_badge: String,
    pub footer_status: String,
    pub tray_tooltip: String,
    pub tray_menu_status: String,
}

/// Handle thread-safe usado pelas threads de busca e indexação para entregar snapshots à UI.
#[derive(Clone)]
pub struct UiHandle {
    ctrl_hwnd: Arc<AtomicPtr<c_void>>,
    inbox: Arc<Mutex<UiInbox>>,
}

impl UiHandle {
    pub fn new() -> Self {
        Self {
            ctrl_hwnd: Arc::new(AtomicPtr::new(null_mut())),
            inbox: Arc::new(Mutex::new(UiInbox::default())),
        }
    }

    fn attach(&self, ctrl_hwnd: HWND) {
        self.ctrl_hwnd.store(ctrl_hwnd, Relaxed);
        self.wake();
    }

    fn wake(&self) {
        let hwnd = self.ctrl_hwnd.load(Relaxed);
        if !hwnd.is_null() {
            // SAFETY: `PostMessageW` apenas acorda o loop de mensagens com uma mensagem customizada.
            unsafe {
                PostMessageW(hwnd, WM_APP_INBOX, 0, 0);
            }
        }
    }

    /// Entrega o snapshot de resultados para uma geração específica de consulta.
    pub fn post_results(&self, generation: u64, items: Vec<SearchItem>, elapsed_ms: f32) {
        if let Ok(mut inbox) = self.inbox.lock() {
            inbox.results = Some((generation, items, elapsed_ms));
        }
        self.wake();
    }

    /// Atualiza textos de status (header badge, rodapé, tooltip e menu da bandeja).
    pub fn post_status(&self, update: StatusUpdate) {
        if let Ok(mut inbox) = self.inbox.lock() {
            inbox.status = Some(update);
        }
        self.wake();
    }

    /// Pede para abrir/focar a janela do launcher.
    pub fn request_show(&self) {
        if let Ok(mut inbox) = self.inbox.lock() {
            inbox.request_show = true;
        }
        self.wake();
    }
}

impl Default for UiHandle {
    fn default() -> Self {
        Self::new()
    }
}

struct WindowState {
    ctrl_hwnd: HWND,
    launcher_hwnd: HWND,
    cfg: Config,
    callbacks: Arc<dyn AppCallbacks>,
    ui_handle: UiHandle,
    icons: IconLoader,
    renderer: Renderer,
    tray: TrayIcon,

    visible: bool,
    shown_at: Option<Instant>,
    anchor_x: i32,
    anchor_y: i32,
    work_area: RECT,
    dpi: u32,

    input: TextInput,
    high_surrogate: Option<u16>,
    query_gen: u64,
    items: Vec<SearchItem>,
    selected: usize,
    scroll_offset: usize,
    wheel_accum: i32,
    caret_visible: bool,
    /// Confirmação em 2 etapas (2º Enter) para ações destrutivas (`(item_id, prompt)`).
    pending_confirm: Option<(String, String)>,

    last_elapsed_ms: f32,
    status_badge: String,
    footer_status: String,
    tray_menu_status: String,
    hotkey_warning: Option<String>,
    shutting_down: bool,
}

/// Efeitos Win32 / callbacks executados FORA do borrow mutável de `STATE` para eliminar
/// reentrância em `RefCell` durante `ShowWindow`, `SetWindowPos`, `TrackPopupMenu` ou ações modais.
enum PostAction {
    None,
    Show {
        hwnd: HWND,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
        cb: Arc<dyn AppCallbacks>,
        query: String,
        generation: u64,
    },
    Hide {
        hwnd: HWND,
    },
    Resize {
        hwnd: HWND,
        x: i32,
        y: i32,
        w: i32,
        h: i32,
    },
    Query {
        cb: Arc<dyn AppCallbacks>,
        query: String,
        generation: u64,
    },
    Activate {
        hide_hwnd: Option<HWND>,
        cb: Arc<dyn AppCallbacks>,
        query: String,
        item: Box<SearchItem>,
        mode: ActivationMode,
    },
}

fn run_post_action(act: PostAction) {
    match act {
        PostAction::None => {}
        PostAction::Show {
            hwnd,
            x,
            y,
            w,
            h,
            cb,
            query,
            generation,
        } => {
            // SAFETY: executado fora do borrow de `STATE`; mensagens síncronas (`WM_SIZE`,
            // `WM_ACTIVATE`, `WM_DPICHANGED`) podem emprestar `STATE` normalmente.
            unsafe {
                SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
                ShowWindow(hwnd, SW_SHOW);
                SetWindowPos(hwnd, HWND_TOPMOST, x, y, 0, 0, SWP_NOSIZE | SWP_SHOWWINDOW);
                SetTimer(hwnd, ID_CARET_TIMER, CARET_BLINK_MS, None);
            }
            force_foreground(hwnd);
            // SAFETY: agenda repaint sem apagar fundo.
            unsafe {
                InvalidateRect(hwnd, null(), 0);
            }
            cb.on_query_changed(&query, generation);
        }
        PostAction::Hide { hwnd } => {
            // SAFETY: executado fora do borrow de `STATE`.
            unsafe {
                KillTimer(hwnd, ID_CARET_TIMER);
                ShowWindow(hwnd, SW_HIDE);
            }
        }
        PostAction::Resize { hwnd, x, y, w, h } => {
            // SAFETY: redimensiona e ancora a janela fora do borrow de `STATE`.
            unsafe {
                SetWindowPos(hwnd, HWND_TOPMOST, x, y, w, h, SWP_NOACTIVATE);
                InvalidateRect(hwnd, null(), 0);
            }
        }
        PostAction::Query {
            cb,
            query,
            generation,
        } => {
            cb.on_query_changed(&query, generation);
        }
        PostAction::Activate {
            hide_hwnd,
            cb,
            query,
            item,
            mode,
        } => {
            if let Some(hwnd) = hide_hwnd {
                // SAFETY: oculta a janela antes de disparar a ação do usuário.
                unsafe {
                    KillTimer(hwnd, ID_CARET_TIMER);
                    ShowWindow(hwnd, SW_HIDE);
                }
            }
            cb.on_activate(&query, &item, mode);
        }
    }
}

thread_local! {
    static STATE: RefCell<Option<WindowState>> = const { RefCell::new(None) };
}

fn with_state<R>(f: impl FnOnce(&mut WindowState) -> R) -> Option<R> {
    STATE.with(|s| s.try_borrow_mut().ok().and_then(|mut g| g.as_mut().map(f)))
}

fn toggle_window() {
    if let Some(act) = with_state(WindowState::prepare_toggle) {
        run_post_action(act);
    }
}

fn show_window() {
    if let Some(act) = with_state(WindowState::prepare_show) {
        run_post_action(act);
    }
}

fn hide_window() {
    if let Some(act) = with_state(WindowState::prepare_hide) {
        run_post_action(act);
    }
}

fn shutdown_app() {
    let hide_hwnd = with_state(WindowState::prepare_shutdown).flatten();
    if let Some(hwnd) = hide_hwnd {
        // SAFETY: oculta a janela fora do borrow de `STATE`.
        unsafe {
            KillTimer(hwnd, ID_CARET_TIMER);
            ShowWindow(hwnd, SW_HIDE);
        }
    }
    stop_optional_keyboard_hook();
    // SAFETY: encerra o loop `GetMessageW` da thread de UI.
    unsafe {
        PostQuitMessage(0);
    }
}

impl WindowState {
    /// Calcula quantas linhas cabem verticalmente na área de trabalho atual sem estourar `work_area.bottom`.
    fn effective_max_visible(&self) -> usize {
        let configured = self.cfg.appearance.max_visible_results;
        let scale = (self.dpi as f32 / 96.0).max(0.5);
        let avail_px = (self.work_area.bottom - self.anchor_y - 12).max(0);
        let avail_dip = avail_px as f32 / scale;
        let chrome_dip = HEADER_HEIGHT + 1.0 + LIST_PAD_Y * 2.0 + FOOTER_HEIGHT;
        if avail_dip <= chrome_dip + ROW_HEIGHT {
            return configured.min(1);
        }
        let fit = ((avail_dip - chrome_dip) / ROW_HEIGHT).floor() as usize;
        fit.clamp(1, configured)
    }

    fn compute_size_px(&self) -> (i32, i32) {
        let scale = self.dpi as f32 / 96.0;
        let max_vis = self.effective_max_visible();
        let w_px = (self.cfg.appearance.window_width as f32 * scale).round() as i32;
        let h_dip = compute_window_height_dip(self.items.len(), max_vis);
        let h_px = (h_dip * scale).round() as i32;
        (w_px, h_px)
    }

    fn prepare_toggle(&mut self) -> PostAction {
        if self.visible {
            self.prepare_hide()
        } else {
            self.prepare_show()
        }
    }

    fn prepare_show(&mut self) -> PostAction {
        let (x, y, dpi, work_area) = compute_anchor_on_cursor_monitor(
            self.cfg.appearance.window_width,
            self.cfg.appearance.max_visible_results,
        );
        self.anchor_x = x;
        self.anchor_y = y;
        self.work_area = work_area;
        self.dpi = dpi;

        self.input.clear();
        self.high_surrogate = None;
        self.items.clear();
        self.selected = 0;
        self.scroll_offset = 0;
        self.wheel_accum = 0;
        self.pending_confirm = None;
        self.caret_visible = true;
        self.last_elapsed_ms = 0.0;

        self.visible = true;
        self.shown_at = Some(Instant::now());
        let (w, h) = self.compute_size_px();
        self.query_gen = self.query_gen.wrapping_add(1);
        PostAction::Show {
            hwnd: self.launcher_hwnd,
            x: self.anchor_x,
            y: self.anchor_y,
            w,
            h,
            cb: Arc::clone(&self.callbacks),
            query: String::new(),
            generation: self.query_gen,
        }
    }

    fn prepare_hide(&mut self) -> PostAction {
        if !self.visible {
            return PostAction::None;
        }
        self.visible = false;
        self.shown_at = None;
        self.pending_confirm = None;
        self.wheel_accum = 0;
        PostAction::Hide {
            hwnd: self.launcher_hwnd,
        }
    }

    fn prepare_query(&mut self) -> PostAction {
        self.pending_confirm = None;
        self.wheel_accum = 0;
        self.query_gen = self.query_gen.wrapping_add(1);
        PostAction::Query {
            cb: Arc::clone(&self.callbacks),
            query: self.input.text().to_string(),
            generation: self.query_gen,
        }
    }

    fn apply_inbox(&mut self) -> PostAction {
        let (results, status, req_show) = {
            let Ok(mut inbox) = self.ui_handle.inbox.lock() else {
                return PostAction::None;
            };
            (
                inbox.results.take(),
                inbox.status.take(),
                std::mem::take(&mut inbox.request_show),
            )
        };

        if let Some(st) = status {
            self.status_badge = st.status_badge;
            self.footer_status = st.footer_status;
            if let Some(warn) = &self.hotkey_warning {
                self.tray_menu_status = format!("{} — {warn}", st.tray_menu_status);
                self.tray
                    .set_tooltip(format!("{} — {warn}", st.tray_tooltip));
            } else {
                self.tray_menu_status = st.tray_menu_status;
                self.tray.set_tooltip(st.tray_tooltip);
            }
            if self.visible {
                self.request_repaint();
            }
        }

        let mut resize_act = PostAction::None;
        if let Some((generation, items, elapsed_ms)) = results
            && generation == self.query_gen
        {
            self.items = items;
            self.selected = 0;
            self.scroll_offset = 0;
            self.pending_confirm = None;
            self.last_elapsed_ms = elapsed_ms;
            if self.visible {
                let (w, h) = self.compute_size_px();
                resize_act = PostAction::Resize {
                    hwnd: self.launcher_hwnd,
                    x: self.anchor_x,
                    y: self.anchor_y,
                    w,
                    h,
                };
            }
        }

        if req_show {
            return self.prepare_show();
        }
        resize_act
    }

    fn request_repaint(&self) {
        // SAFETY: marca toda a área cliente como inválida sem apagar fundo (evita flicker).
        unsafe {
            InvalidateRect(self.launcher_hwnd, null(), 0);
        }
    }

    fn reset_caret_blink(&mut self) {
        self.caret_visible = true;
        if self.visible {
            // SAFETY: reinicia timer de piscar do caret.
            unsafe {
                SetTimer(self.launcher_hwnd, ID_CARET_TIMER, CARET_BLINK_MS, None);
            }
        }
    }

    fn move_selection(&mut self, delta: isize) {
        if self.items.is_empty() {
            return;
        }
        let len = self.items.len() as isize;
        let next = (self.selected as isize + delta).clamp(0, len - 1) as usize;
        if next != self.selected {
            self.selected = next;
            self.pending_confirm = None;
            self.ensure_selected_visible();
            self.request_repaint();
        }
    }

    fn ensure_selected_visible(&mut self) {
        let max_vis = self.effective_max_visible();
        if self.selected < self.scroll_offset {
            self.scroll_offset = self.selected;
        } else if self.selected >= self.scroll_offset + max_vis {
            self.scroll_offset = self.selected + 1 - max_vis;
        }
    }

    fn on_scroll_wheel(&mut self, wheel_delta: i16) {
        if self.items.is_empty() || wheel_delta == 0 {
            return;
        }
        // Acumula micro-deltas de Precision Touchpads e suporta múltiplos notches (WHEEL_DELTA = 120).
        self.wheel_accum = self.wheel_accum.saturating_add(i32::from(wheel_delta));
        let steps = self.wheel_accum / 120;
        if steps != 0 {
            self.wheel_accum %= 120;
            self.move_selection(-(steps as isize));
        }
    }

    fn handle_key_down(&mut self, vk: u16) -> PostAction {
        let ctrl = is_ctrl_only();
        let shift = is_key_down(VK_SHIFT);

        match vk {
            x if x == VK_ESCAPE => {
                if self.pending_confirm.take().is_some() {
                    self.request_repaint();
                    return PostAction::None;
                }
                self.prepare_hide()
            }
            x if x == VK_DOWN => {
                self.move_selection(1);
                PostAction::None
            }
            x if x == VK_UP => {
                self.move_selection(-1);
                PostAction::None
            }
            x if x == VK_NEXT => {
                self.move_selection(self.effective_max_visible() as isize);
                PostAction::None
            }
            x if x == VK_PRIOR => {
                self.move_selection(-(self.effective_max_visible() as isize));
                PostAction::None
            }
            x if x == VK_TAB => {
                let raw = self.input.text().to_string();
                let cb = Arc::clone(&self.callbacks);
                if let Some(completed) = cb.on_autocomplete(&raw) {
                    self.input.set_text(completed);
                    self.reset_caret_blink();
                    self.request_repaint();
                    return self.prepare_query();
                }
                PostAction::None
            }
            x if x == VK_RETURN => {
                let mode = if ctrl && shift {
                    ActivationMode::Elevated
                } else if ctrl {
                    ActivationMode::RevealInExplorer
                } else {
                    ActivationMode::Normal
                };
                self.prepare_activate_selected(mode)
            }
            x if x == VK_BACK => {
                let changed = if ctrl {
                    self.input.delete_word_back()
                } else {
                    self.input.backspace()
                };
                if changed {
                    self.reset_caret_blink();
                    self.request_repaint();
                    return self.prepare_query();
                }
                PostAction::None
            }
            x if x == VK_DELETE => {
                let changed = if ctrl {
                    self.input.delete_word_forward()
                } else {
                    self.input.delete_forward()
                };
                if changed {
                    self.reset_caret_blink();
                    self.request_repaint();
                    return self.prepare_query();
                }
                PostAction::None
            }
            x if x == VK_LEFT => {
                if ctrl {
                    self.input.move_word_left(shift);
                } else {
                    self.input.move_left(shift);
                }
                self.reset_caret_blink();
                self.request_repaint();
                PostAction::None
            }
            x if x == VK_RIGHT => {
                if ctrl {
                    self.input.move_word_right(shift);
                } else {
                    self.input.move_right(shift);
                }
                self.reset_caret_blink();
                self.request_repaint();
                PostAction::None
            }
            x if x == VK_HOME => {
                self.input.move_home(shift);
                self.reset_caret_blink();
                self.request_repaint();
                PostAction::None
            }
            x if x == VK_END => {
                self.input.move_end(shift);
                self.reset_caret_blink();
                self.request_repaint();
                PostAction::None
            }
            // Ctrl+A
            0x41 if ctrl => {
                self.input.select_all();
                self.reset_caret_blink();
                self.request_repaint();
                PostAction::None
            }
            // Ctrl+V
            0x56 if ctrl => {
                if let Some(clip) = actions::read_clipboard_text()
                    && self.input.insert_str(&clip)
                {
                    self.reset_caret_blink();
                    self.request_repaint();
                    return self.prepare_query();
                }
                PostAction::None
            }
            // Ctrl+X
            0x58 if ctrl => {
                if let Some(cut) = self.input.cut() {
                    let _ = actions::copy_to_clipboard(&cut);
                    self.reset_caret_blink();
                    self.request_repaint();
                    return self.prepare_query();
                }
                PostAction::None
            }
            // Ctrl+C
            0x43 if ctrl => {
                if let Some(sel) = self.input.selected_text() {
                    let _ = actions::copy_to_clipboard(sel);
                    PostAction::None
                } else {
                    self.prepare_activate_selected(ActivationMode::CopyValue)
                }
            }
            _ => PostAction::None,
        }
    }

    fn handle_char(&mut self, unit: u16) -> PostAction {
        // Permite AltGr (VK_CONTROL + VK_MENU juntos em ABNT2: `/`, `?`, `°`, `¹²³£¢¬`, `§`).
        if is_ctrl_only() {
            return PostAction::None;
        }
        // Decodifica pares substitutos UTF-16 (ex.: emojis).
        if (0xD800..=0xDBFF).contains(&unit) {
            self.high_surrogate = Some(unit);
            return PostAction::None;
        }
        let ch = if (0xDC00..=0xDFFF).contains(&unit) {
            let Some(high) = self.high_surrogate.take() else {
                return PostAction::None;
            };
            let code = 0x10000 + ((u32::from(high) - 0xD800) << 10) + (u32::from(unit) - 0xDC00);
            char::from_u32(code)
        } else {
            self.high_surrogate = None;
            char::from_u32(u32::from(unit))
        };

        let Some(c) = ch else {
            return PostAction::None;
        };
        if self.input.insert_char(c) {
            self.reset_caret_blink();
            self.request_repaint();
            return self.prepare_query();
        }
        PostAction::None
    }

    fn prepare_activate_selected(&mut self, mode: ActivationMode) -> PostAction {
        let Some(item) = self.items.get(self.selected).cloned() else {
            return PostAction::None;
        };
        // `Ctrl+Enter` em itens sem caminho (Calculadora, URL, `>`, sistema) não deve ocultar
        // a janela nem gravar *frecency*.
        if mode == ActivationMode::RevealInExplorer && item.action.reveal_path().is_none() {
            return PostAction::None;
        }
        // Exige 2º `Enter` explícito para ações destrutivas (Desligar, Reiniciar, Suspender, Hibernar, Lixeira).
        if matches!(mode, ActivationMode::Normal | ActivationMode::Elevated)
            && matches!(item.action, Action::System(cmd) if cmd.is_destructive())
        {
            let already_armed = self
                .pending_confirm
                .as_ref()
                .is_some_and(|(id, _)| id == &item.id);
            if !already_armed {
                let prompt = format!(
                    "Confirmar \"{}\": pressione Enter novamente (Esc cancela)",
                    item.title
                );
                self.pending_confirm = Some((item.id.clone(), prompt));
                self.request_repaint();
                return PostAction::None;
            }
        }
        self.pending_confirm = None;
        let query = self.input.text().to_string();
        let cb = Arc::clone(&self.callbacks);
        let hide_hwnd = if self.visible {
            self.visible = false;
            self.shown_at = None;
            self.wheel_accum = 0;
            Some(self.launcher_hwnd)
        } else {
            None
        };
        PostAction::Activate {
            hide_hwnd,
            cb,
            query,
            item: Box::new(item),
            mode,
        }
    }

    fn handle_mouse_click(&mut self, x_px: i16, y_px: i16, double_click: bool) -> PostAction {
        let scale = self.dpi as f32 / 96.0;
        let x_dip = f32::from(x_px) / scale;
        let y_dip = f32::from(y_px) / scale;

        if y_dip < HEADER_HEIGHT {
            let utf16_pos = self.renderer.hit_test_input(self.input.text(), x_dip);
            self.input
                .set_cursor_utf16(utf16_pos, is_key_down(VK_SHIFT));
            self.reset_caret_blink();
            self.request_repaint();
            return PostAction::None;
        }

        let visible_rows = self
            .items
            .len()
            .saturating_sub(self.scroll_offset)
            .min(self.effective_max_visible());
        if let Some(slot) = row_at_y_dip(y_dip, visible_rows) {
            let idx = self.scroll_offset + slot;
            if idx < self.items.len() {
                if self.selected != idx {
                    self.pending_confirm = None;
                }
                self.selected = idx;
                self.request_repaint();
                if double_click {
                    return self.prepare_activate_selected(ActivationMode::Normal);
                }
            }
        }
        PostAction::None
    }

    fn paint(&mut self) {
        // SAFETY: `PAINTSTRUCT` é POD; pareado com `EndPaint` ao final.
        let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
        // SAFETY: `launcher_hwnd` é a janela em pintura de `WM_PAINT`.
        let hdc = unsafe { BeginPaint(self.launcher_hwnd, &mut ps) };
        if hdc.is_null() {
            return;
        }

        let mut rc = RECT {
            left: 0,
            top: 0,
            right: 0,
            bottom: 0,
        };
        // SAFETY: `rc` é gravável.
        unsafe {
            GetClientRect(self.launcher_hwnd, &mut rc);
            let current_dpi = GetDpiForWindow(self.launcher_hwnd);
            if current_dpi > 0 {
                self.dpi = current_dpi;
            }
        }

        let parsed = ParsedQuery::parse(self.input.text());
        let footer_right = if self.last_elapsed_ms > 0.0 {
            if self.footer_status.is_empty() {
                format!(
                    "{} itens · {:.1} ms",
                    self.items.len(),
                    self.last_elapsed_ms
                )
            } else {
                format!("{} · {:.1} ms", self.footer_status, self.last_elapsed_ms)
            }
        } else {
            self.footer_status.clone()
        };

        let render_state = RenderState {
            input: &self.input,
            query_mode: parsed.mode,
            items: &self.items,
            selected: self.selected,
            scroll_offset: self.scroll_offset,
            max_visible: self.effective_max_visible(),
            caret_visible: self.caret_visible,
            status_badge: &self.status_badge,
            footer_right: &footer_right,
            hotkey_hint: &self.cfg.hotkey.toggle,
            confirm_prompt: self.pending_confirm.as_ref().map(|(_, p)| p.as_str()),
        };

        let _ = self.renderer.paint(
            hdc,
            rc.right - rc.left,
            rc.bottom - rc.top,
            self.dpi,
            &render_state,
            &self.icons,
        );

        // SAFETY: equilibra `BeginPaint`.
        unsafe {
            EndPaint(self.launcher_hwnd, &ps);
        }
    }

    fn prepare_shutdown(&mut self) -> Option<HWND> {
        if self.shutting_down {
            return None;
        }
        self.shutting_down = true;
        unregister_toggle_hotkey(self.ctrl_hwnd);
        self.tray.remove();
        self.icons.set_notify_hwnd(null_mut());
        actions::set_clipboard_owner(null_mut());
        if self.visible {
            self.visible = false;
            self.shown_at = None;
            Some(self.launcher_hwnd)
        } else {
            None
        }
    }
}

fn is_key_down(vk: u16) -> bool {
    // SAFETY: `GetKeyState` não recebe ponteiros e consulta estado síncrono da fila da UI.
    unsafe { GetKeyState(i32::from(vk)) < 0 }
}

/// `true` apenas quando `Ctrl` está pressionado SEM `Alt` (no Windows, `AltGr` ativa
/// `VK_CONTROL` e `VK_MENU` simultaneamente em teclados ABNT2 e internacionais).
fn is_ctrl_only() -> bool {
    is_key_down(VK_CONTROL) && !is_key_down(VK_MENU)
}

fn compute_anchor_for_monitor(
    mon: HMONITOR,
    window_width_dip: u32,
    max_visible: usize,
) -> (i32, i32, u32, RECT) {
    // SAFETY: `MONITORINFO` é POD.
    let mut mi: MONITORINFO = unsafe { std::mem::zeroed() };
    mi.cbSize = size_of::<MONITORINFO>() as u32;
    // SAFETY: `mi` tem `cbSize` válido.
    unsafe {
        GetMonitorInfoW(mon, &mut mi);
    }
    let (mut dx, mut dy) = (96u32, 96u32);
    // SAFETY: `dx` e `dy` são graváveis.
    if unsafe { GetDpiForMonitor(mon, MDT_EFFECTIVE_DPI, &mut dx, &mut dy) } != 0 || dx == 0 {
        dx = 96;
    }

    let work = mi.rcWork;
    let work_w = work.right - work.left;
    let work_h = work.bottom - work.top;
    let scale = dx as f32 / 96.0;
    let win_w = (window_width_dip as f32 * scale).round() as i32;
    let max_h_px = (compute_window_height_dip(max_visible, max_visible) * scale).round() as i32;

    let x = work.left + ((work_w - win_w) / 2).max(0);
    let ideal_y = work.top + ((work_h as f32 * 0.20).round() as i32);
    let max_y = (work.bottom - max_h_px - 12).max(work.top + 12);
    let y = ideal_y.min(max_y).max(work.top + 12);
    (x, y, dx, work)
}

fn compute_anchor_on_cursor_monitor(
    window_width_dip: u32,
    max_visible: usize,
) -> (i32, i32, u32, RECT) {
    let mut cursor = POINT { x: 0, y: 0 };
    // SAFETY: `cursor` é gravável.
    unsafe {
        GetCursorPos(&mut cursor);
    }
    // SAFETY: `MONITOR_DEFAULTTONEAREST` sempre retorna um monitor válido.
    let mon: HMONITOR = unsafe { MonitorFromPoint(cursor, MONITOR_DEFAULTTONEAREST) };
    compute_anchor_for_monitor(mon, window_width_dip, max_visible)
}

/// Garante o foco de teclado para o launcher mesmo quando outra janela (inclusive elevada) está ativa.
fn force_foreground(hwnd: HWND) {
    // SAFETY: `GetForegroundWindow`, `GetWindowThreadProcessId`, `AttachThreadInput` e `SetForegroundWindow`
    // lidam apenas com HWNDs/IDs de thread e devolvem erro sem UB se o alvo não aceitar foco.
    unsafe {
        if SetForegroundWindow(hwnd) != 0 {
            BringWindowToTop(hwnd);
            SetFocus(hwnd);
            return;
        }
        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if fg.is_null() {
            0
        } else {
            GetWindowThreadProcessId(fg, null_mut())
        };
        if fg_tid != 0 && fg_tid != cur_tid {
            let attached = AttachThreadInput(fg_tid, cur_tid, 1) != 0;
            SetForegroundWindow(hwnd);
            BringWindowToTop(hwnd);
            SetFocus(hwnd);
            if attached {
                AttachThreadInput(fg_tid, cur_tid, 0);
            }
        } else {
            BringWindowToTop(hwnd);
            SetFocus(hwnd);
        }
    }
}

unsafe extern "system" fn ctrl_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_HOTKEY if wparam as i32 == HOTKEY_TOGGLE_ID => {
            toggle_window();
            0
        }
        WM_APP_HOOK_TOGGLE => {
            // `SendInput(0xFF)` roda aqui (assíncrono ao hook `WH_KEYBOARD_LL`) sem risco de timeout.
            suppress_start_menu_on_win_release();
            toggle_window();
            0
        }
        WM_APP_INBOX => {
            if let Some(act) = with_state(WindowState::apply_inbox) {
                run_post_action(act);
            }
            0
        }
        WM_APP_ICON_READY => {
            with_state(|s| {
                if s.visible {
                    s.request_repaint();
                }
            });
            0
        }
        WM_APP_TRAY => {
            let ev = (lparam & 0xFFFF) as u32;
            if ev == WM_LBUTTONUP || ev == WM_LBUTTONDBLCLK {
                show_window();
            } else if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                // Clona os dados e solta o borrow de `STATE` ANTES de entrar no loop modal de `TrackPopupMenu`.
                let menu_data = with_state(|s| {
                    (
                        s.ctrl_hwnd,
                        s.tray_menu_status.clone(),
                        s.cfg.hotkey.toggle.clone(),
                    )
                });
                if let Some((ctrl, status, hotkey)) = menu_data
                    && let Some(act) = show_context_menu(ctrl, &status, &hotkey)
                {
                    match act {
                        TrayAction::Open => show_window(),
                        TrayAction::Reindex => {
                            if let Some(cb) = with_state(|s| Arc::clone(&s.callbacks)) {
                                cb.on_reindex();
                            }
                        }
                        TrayAction::EditConfig => {
                            if let Some(cb) = with_state(|s| Arc::clone(&s.callbacks)) {
                                cb.on_open_config();
                            }
                        }
                        TrayAction::Exit => shutdown_app(),
                    }
                }
            }
            0
        }
        WM_CLOSE => {
            shutdown_app();
            0
        }
        WM_ENDSESSION if wparam != 0 => {
            shutdown_app();
            0
        }
        WM_DESTROY => {
            shutdown_app();
            0
        }
        m if m != 0 && m == MSG_SHOW_EXISTING.load(Relaxed) => {
            show_window();
            0
        }
        m if m != 0 && m == MSG_TASKBAR_CREATED.load(Relaxed) => {
            with_state(|s| s.tray.show());
            0
        }
        // SAFETY: repassa mensagens não tratadas ao procedimento padrão do Windows.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe extern "system" fn launcher_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_ERASEBKGND => 1,
        WM_PAINT => {
            if with_state(WindowState::paint).is_none() {
                // Garante validação da região de pintura caso haja reentrância, evitando loop 100% CPU.
                // SAFETY: encaminha `WM_PAINT` para validação padrão do Windows.
                return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
            }
            0
        }
        WM_TIMER if wparam == ID_CARET_TIMER => {
            with_state(|s| {
                s.caret_visible = !s.caret_visible;
                s.request_repaint();
            });
            0
        }
        WM_KEYDOWN => {
            if let Some(act) = with_state(|s| s.handle_key_down(wparam as u16)) {
                run_post_action(act);
            }
            0
        }
        WM_CHAR => {
            if let Some(act) = with_state(|s| s.handle_char(wparam as u16)) {
                run_post_action(act);
            }
            0
        }
        WM_LBUTTONDOWN => {
            let x = (lparam & 0xFFFF) as i16;
            let y = ((lparam >> 16) & 0xFFFF) as i16;
            if let Some(act) = with_state(|s| s.handle_mouse_click(x, y, false)) {
                run_post_action(act);
            }
            0
        }
        WM_LBUTTONDBLCLK => {
            let x = (lparam & 0xFFFF) as i16;
            let y = ((lparam >> 16) & 0xFFFF) as i16;
            if let Some(act) = with_state(|s| s.handle_mouse_click(x, y, true)) {
                run_post_action(act);
            }
            0
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam >> 16) & 0xFFFF) as i16;
            with_state(|s| s.on_scroll_wheel(delta));
            0
        }
        WM_DPICHANGED => {
            let new_dpi = (wparam & 0xFFFF) as u32;
            let act = with_state(|s| {
                if new_dpi > 0 {
                    // Recalcula âncora e `work_area` no monitor de destino.
                    // SAFETY: `hwnd` é uma janela válida.
                    let mon = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
                    let (x, y, _, work) = compute_anchor_for_monitor(
                        mon,
                        s.cfg.appearance.window_width,
                        s.cfg.appearance.max_visible_results,
                    );
                    s.dpi = new_dpi;
                    s.anchor_x = x;
                    s.anchor_y = y;
                    s.work_area = work;
                    let (w, h) = s.compute_size_px();
                    return PostAction::Resize { hwnd, x, y, w, h };
                }
                PostAction::None
            });
            if let Some(act) = act {
                run_post_action(act);
            }
            0
        }
        WM_THEMECHANGED => {
            with_state(|s| {
                let translucent = apply_dwm_style(s.launcher_hwnd, s.cfg.appearance.backdrop);
                s.renderer.set_translucent(translucent);
                if s.visible {
                    s.request_repaint();
                }
            });
            0
        }
        WM_ACTIVATE => {
            let state = (wparam & 0xFFFF) as u32;
            if state == WA_INACTIVE {
                let should_hide = with_state(|s| {
                    // Evita fechar durante o handshake inicial de foco (< 120 ms após abrir).
                    let grace = s
                        .shown_at
                        .is_some_and(|t| t.elapsed() < Duration::from_millis(120));
                    !grace
                })
                .unwrap_or(false);
                if should_hide {
                    hide_window();
                }
            }
            // Deixa `DefWindowProcW` chamar `SetFocus` em `WA_ACTIVE` / `WA_CLICKACTIVE`.
            // SAFETY: repassa ao procedimento padrão do Windows.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
        WM_CLOSE => {
            hide_window();
            0
        }
        // SAFETY: repassa mensagens não tratadas ao procedimento padrão do Windows.
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: equilibra `CoInitializeEx` nesta thread.
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct HwndGuard(HWND);

impl HwndGuard {
    fn raw(&self) -> HWND {
        self.0
    }
}

impl Drop for HwndGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            // SAFETY: janela criada por nós em `run_event_loop`.
            unsafe {
                DestroyWindow(self.0);
            }
        }
    }
}

fn register_class(class_name: &[u16], style: u32, wnd_proc: WNDPROC) -> Result<(), WinError> {
    // SAFETY: obtém handle do executável e cursor padrão do sistema.
    let (hinst, cursor) = unsafe { (GetModuleHandleW(null()), LoadCursorW(null_mut(), IDC_ARROW)) };
    let wc = WNDCLASSEXW {
        cbSize: size_of::<WNDCLASSEXW>() as u32,
        style,
        lpfnWndProc: wnd_proc,
        hInstance: hinst,
        hIcon: load_app_icon(),
        hCursor: cursor,
        lpszClassName: class_name.as_ptr(),
        // SAFETY: `WNDCLASSEXW` é POD.
        ..unsafe { std::mem::zeroed() }
    };
    // SAFETY: `wc` válido; `class_name` termina em nulo.
    if unsafe { RegisterClassExW(&wc) } == 0 {
        return Err(WinError::Message("RegisterClassExW falhou".into()));
    }
    Ok(())
}

/// Inicia a janela nativa, registra hotkeys/bandeja e roda o loop de mensagens Win32 até sair.
pub fn run_event_loop(
    cfg: Config,
    ui_handle: UiHandle,
    callbacks: Arc<dyn AppCallbacks>,
    show_on_start: bool,
) -> Result<(), WinError> {
    // SAFETY: inicializa COM (STA) na thread de UI para Direct2D/DirectWrite/Shell.
    let _com_guard =
        ComGuard(unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) >= 0 });

    let c_ctrl = to_wide(CTRL_CLASS_NAME);
    let c_launcher = to_wide(LAUNCHER_CLASS_NAME);
    let title = to_wide("winfind");

    register_class(&c_ctrl, 0, Some(ctrl_wnd_proc))?;
    register_class(&c_launcher, CS_DBLCLKS, Some(launcher_wnd_proc))?;

    // SAFETY: classes registradas acima; todas as strings terminam em nulo.
    let (ctrl_raw, launcher_raw) = unsafe {
        let hinst = GetModuleHandleW(null());
        let ctrl = CreateWindowExW(
            0,
            c_ctrl.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            0,
            0,
            null_mut(),
            null_mut(),
            hinst,
            null(),
        );
        let launcher = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            c_launcher.as_ptr(),
            title.as_ptr(),
            WS_POPUP,
            0,
            0,
            cfg.appearance.window_width as i32,
            HEADER_HEIGHT as i32,
            null_mut(),
            null_mut(),
            hinst,
            null(),
        );
        (ctrl, launcher)
    };
    let ctrl_guard = HwndGuard(ctrl_raw);
    let launcher_guard = HwndGuard(launcher_raw);

    if ctrl_guard.raw().is_null() || launcher_guard.raw().is_null() {
        return Err(WinError::Message("Falha ao criar janelas Win32".into()));
    }
    let ctrl_hwnd = ctrl_guard.raw();
    let launcher_hwnd = launcher_guard.raw();

    let taskbar_msg_name = to_wide("TaskbarCreated");
    // SAFETY: `taskbar_msg_name` termina em nulo.
    let taskbar_msg = unsafe { RegisterWindowMessageW(taskbar_msg_name.as_ptr()) };
    MSG_TASKBAR_CREATED.store(taskbar_msg, Relaxed);
    if taskbar_msg != 0 {
        // Permite receber `TaskbarCreated` do Explorer (nível Médio) mesmo quando `winfind` roda elevado.
        allow_uipi_message(ctrl_hwnd, taskbar_msg);
    }
    let show_msg = show_instance_message();
    MSG_SHOW_EXISTING.store(show_msg, Relaxed);
    allow_uipi_message(ctrl_hwnd, show_msg);
    actions::set_clipboard_owner(ctrl_hwnd);

    let translucent = apply_dwm_style(launcher_hwnd, cfg.appearance.backdrop);
    let renderer = Renderer::new(cfg.appearance.backdrop, translucent)?;

    let icons = IconLoader::new();
    icons.set_notify_hwnd(ctrl_hwnd);

    let hotkey_warning = match register_toggle_hotkey(ctrl_hwnd, &cfg.hotkey.toggle) {
        Ok(()) => None,
        Err(_) => Some(format!(
            "Atalho \"{}\" indisponível (edite config.toml)",
            cfg.hotkey.toggle
        )),
    };

    let initial_status = match &hotkey_warning {
        Some(warn) => format!("winfind — {warn}"),
        None => "winfind — Inicializando...".into(),
    };
    let mut tray = TrayIcon::new(ctrl_hwnd, initial_status.clone());
    tray.show();

    start_optional_keyboard_hook(ctrl_hwnd, &cfg.hotkey);

    ui_handle.attach(ctrl_hwnd);

    let (init_x, init_y, init_dpi, init_work) = compute_anchor_on_cursor_monitor(
        cfg.appearance.window_width,
        cfg.appearance.max_visible_results,
    );

    let state = WindowState {
        ctrl_hwnd,
        launcher_hwnd,
        cfg,
        callbacks,
        ui_handle,
        icons,
        renderer,
        tray,
        visible: false,
        shown_at: None,
        anchor_x: init_x,
        anchor_y: init_y,
        work_area: init_work,
        dpi: init_dpi,
        input: TextInput::new(),
        high_surrogate: None,
        query_gen: 0,
        items: Vec::new(),
        selected: 0,
        scroll_offset: 0,
        wheel_accum: 0,
        caret_visible: true,
        pending_confirm: None,
        last_elapsed_ms: 0.0,
        status_badge: String::new(),
        footer_status: String::new(),
        tray_menu_status: initial_status,
        hotkey_warning,
        shutting_down: false,
    };
    STATE.with(|s| *s.borrow_mut() = Some(state));

    if show_on_start {
        show_window();
    }

    // SAFETY: loop de mensagens padrão da thread de UI; `MSG` é POD.
    unsafe {
        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    // Zera referências aos HWNDs ANTES de destruir as janelas (evita `PostMessageW` para HWND destruído).
    with_state(|s| {
        s.icons.set_notify_hwnd(null_mut());
        unregister_toggle_hotkey(s.ctrl_hwnd);
        s.tray.remove();
    });
    actions::set_clipboard_owner(null_mut());
    stop_optional_keyboard_hook();

    drop(launcher_guard);
    drop(ctrl_guard);
    STATE.with(|s| *s.borrow_mut() = None);
    Ok(())
}
