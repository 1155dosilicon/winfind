//! Carregador assíncrono de ícones do Shell (`SHGetFileInfoW`) com cache LRU em BGRA pré-multiplicado.

use std::collections::{HashMap, HashSet, VecDeque};
use std::ffi::c_void;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicPtr, Ordering::Relaxed};
use std::sync::mpsc::{self, Sender};
use std::sync::{Arc, Mutex};

use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAP, BITMAPINFO, BITMAPINFOHEADER, DIB_RGB_COLORS, DeleteObject, GetDC, GetDIBits,
    GetObjectW, ReleaseDC,
};
use windows_sys::Win32::Storage::FileSystem::{FILE_ATTRIBUTE_DIRECTORY, FILE_ATTRIBUTE_NORMAL};
use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows_sys::Win32::UI::Shell::{
    SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGFI_USEFILEATTRIBUTES, SHGetFileInfoW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DestroyIcon, GetIconInfo, HICON, ICONINFO, PostMessageW, WM_APP,
};

use winfind_core::IconKey;

use crate::instance::to_wide;

pub const WM_APP_ICON_READY: u32 = WM_APP + 12;
const MAX_CACHED_ICONS: usize = 512;

/// Bitmap 32-bit BGRA pré-multiplicado pronto para virar `ID2D1Bitmap`.
#[derive(Debug, Clone)]
pub struct IconBitmap {
    pub width: u32,
    pub height: u32,
    pub bgra: Vec<u8>,
}

struct CacheState {
    entries: HashMap<IconKey, Option<Arc<IconBitmap>>>,
    order: VecDeque<IconKey>,
    pending: HashSet<IconKey>,
}

impl CacheState {
    fn new() -> Self {
        Self {
            entries: HashMap::with_capacity(128),
            order: VecDeque::with_capacity(128),
            pending: HashSet::new(),
        }
    }

    fn get(&mut self, key: &IconKey) -> Option<Option<Arc<IconBitmap>>> {
        let found = self.entries.get(key).cloned()?;
        // Promove a chave acessada para o fim da fila (política LRU real).
        if let Some(pos) = self.order.iter().position(|k| k == key)
            && let Some(k) = self.order.remove(pos)
        {
            self.order.push_back(k);
        }
        Some(found)
    }

    fn insert(&mut self, key: IconKey, bmp: Option<Arc<IconBitmap>>) {
        self.pending.remove(&key);
        if !self.entries.contains_key(&key) {
            if self.order.len() >= MAX_CACHED_ICONS
                && let Some(evict) = self.order.pop_front()
            {
                self.entries.remove(&evict);
            }
            self.order.push_back(key.clone());
        }
        self.entries.insert(key, bmp);
    }
}

/// Cache assíncrono compartilhado entre a UI e a thread dedicada de ícones.
pub struct IconLoader {
    state: Arc<Mutex<CacheState>>,
    tx: Sender<IconKey>,
    notify_hwnd: Arc<AtomicPtr<c_void>>,
}

impl IconLoader {
    pub fn new() -> Self {
        let state = Arc::new(Mutex::new(CacheState::new()));
        let notify_hwnd = Arc::new(AtomicPtr::new(null_mut()));
        let (tx, rx) = mpsc::channel::<IconKey>();

        let worker_state = Arc::clone(&state);
        let worker_hwnd = Arc::clone(&notify_hwnd);

        std::thread::Builder::new()
            .name("winfind-icons".into())
            .spawn(move || {
                // SAFETY: inicializa COM (STA) nesta thread dedicada para `SHGetFileInfoW`.
                let com_ok =
                    unsafe { CoInitializeEx(null(), COINIT_APARTMENTTHREADED as u32) >= 0 };

                while let Ok(key) = rx.recv() {
                    let bmp = resolve_icon(&key).map(Arc::new);
                    if let Ok(mut guard) = worker_state.lock() {
                        guard.insert(key, bmp);
                    }
                    let hwnd: HWND = worker_hwnd.load(Relaxed);
                    if !hwnd.is_null() {
                        // SAFETY: `PostMessageW` apenas enfileira a notificação de redesenho.
                        unsafe {
                            PostMessageW(hwnd, WM_APP_ICON_READY, 0, 0);
                        }
                    }
                }

                if com_ok {
                    // SAFETY: equilibra `CoInitializeEx` nesta mesma thread.
                    unsafe {
                        CoUninitialize();
                    }
                }
            })
            .ok();

        Self {
            state,
            tx,
            notify_hwnd,
        }
    }

    /// Define o `HWND` que recebe `WM_APP_ICON_READY` quando um ícone termina de carregar.
    pub(crate) fn set_notify_hwnd(&self, hwnd: HWND) {
        self.notify_hwnd.store(hwnd, Relaxed);
    }

    /// Retorna o bitmap em cache imediatamente ou enfileira o carregamento em background.
    pub fn get_or_request(&self, key: &IconKey) -> Option<Arc<IconBitmap>> {
        if matches!(key, IconKey::Builtin(_)) {
            return None;
        }
        let Ok(mut guard) = self.state.lock() else {
            return None;
        };
        if let Some(found) = guard.get(key) {
            return found;
        }
        if guard.pending.insert(key.clone()) {
            let _ = self.tx.send(key.clone());
        }
        None
    }
}

impl Default for IconLoader {
    fn default() -> Self {
        Self::new()
    }
}

fn resolve_icon(key: &IconKey) -> Option<IconBitmap> {
    let (query, attrs, extra_flags) = match key {
        IconKey::Path(p) => {
            let s = p.to_string_lossy();
            // Evita bloquear a fila única de ícones com I/O de rede em caminhos UNC offline:
            // resolve o ícone genérico pela extensão com `SHGFI_USEFILEATTRIBUTES`.
            if s.starts_with(r"\\") || s.starts_with("//") {
                let dummy = p
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| format!("file.{e}"))
                    .unwrap_or_else(|| "file".to_string());
                (dummy, FILE_ATTRIBUTE_NORMAL, SHGFI_USEFILEATTRIBUTES)
            } else {
                (s.into_owned(), 0u32, 0u32)
            }
        }
        IconKey::Extension(ext) => {
            let dummy = if ext.starts_with('.') {
                format!("file{ext}")
            } else {
                format!("file.{ext}")
            };
            (dummy, FILE_ATTRIBUTE_NORMAL, SHGFI_USEFILEATTRIBUTES)
        }
        IconKey::Folder => (
            "folder".to_string(),
            FILE_ATTRIBUTE_DIRECTORY,
            SHGFI_USEFILEATTRIBUTES,
        ),
        IconKey::Builtin(_) => return None,
    };

    let wide = to_wide(&query);
    // SAFETY: `SHFILEINFOW` é POD (zero é válido).
    let mut sfi: SHFILEINFOW = unsafe { std::mem::zeroed() };
    let flags = SHGFI_ICON | SHGFI_LARGEICON | extra_flags;
    // SAFETY: `wide` termina em nulo; `sfi` tem tamanho exato informado.
    let res = unsafe {
        SHGetFileInfoW(
            wide.as_ptr(),
            attrs,
            &mut sfi,
            size_of::<SHFILEINFOW>() as u32,
            flags,
        )
    };
    if res == 0 || sfi.hIcon.is_null() {
        return None;
    }
    let bmp = hicon_to_bgra(sfi.hIcon);
    // SAFETY: `sfi.hIcon` foi criado por `SHGetFileInfoW` com `SHGFI_ICON` e precisa ser liberado.
    unsafe {
        DestroyIcon(sfi.hIcon);
    }
    bmp
}

fn make_bgra_bitmap_info(width: u32, height: u32) -> BITMAPINFO {
    // SAFETY: `BITMAPINFO` é POD.
    let mut bi: BITMAPINFO = unsafe { std::mem::zeroed() };
    bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
    bi.bmiHeader.biWidth = width as i32;
    bi.bmiHeader.biHeight = -(height as i32); // top-down
    bi.bmiHeader.biPlanes = 1;
    bi.bmiHeader.biBitCount = 32;
    bi.bmiHeader.biCompression = BI_RGB;
    bi
}

fn hicon_to_bgra(hicon: HICON) -> Option<IconBitmap> {
    // SAFETY: `ICONINFO` é POD.
    let mut info: ICONINFO = unsafe { std::mem::zeroed() };
    // SAFETY: `hicon` é válido; `info` é gravável.
    if unsafe { GetIconInfo(hicon, &mut info) } == 0 {
        return None;
    }

    let result = (|| -> Option<IconBitmap> {
        // Ícones monocromáticos possuem apenas `hbmMask` com altura dupla (metade superior = AND, inferior = XOR).
        if info.hbmColor.is_null() {
            if info.hbmMask.is_null() {
                return None;
            }
            // SAFETY: `BITMAP` é POD.
            let mut bm: BITMAP = unsafe { std::mem::zeroed() };
            // SAFETY: `info.hbmMask` é um HBITMAP válido retornado por `GetIconInfo`.
            if unsafe {
                GetObjectW(
                    info.hbmMask,
                    size_of::<BITMAP>() as i32,
                    (&mut bm as *mut BITMAP).cast(),
                )
            } == 0
            {
                return None;
            }
            let width = u32::try_from(bm.bmWidth).ok()?;
            let full_h = u32::try_from(bm.bmHeight.abs()).ok()?;
            let height = full_h / 2;
            if width == 0 || height == 0 || width > 256 || height > 256 {
                return None;
            }
            let mut bi = make_bgra_bitmap_info(width, full_h);
            let mut raw = vec![0u8; (width * full_h * 4) as usize];
            // SAFETY: DC da tela obtido e liberado logo abaixo; `raw` comporta `width * full_h * 4`.
            let lines = unsafe {
                let hdc = GetDC(null_mut());
                let n = GetDIBits(
                    hdc,
                    info.hbmMask,
                    0,
                    full_h,
                    raw.as_mut_ptr().cast(),
                    &mut bi,
                    DIB_RGB_COLORS,
                );
                ReleaseDC(null_mut(), hdc);
                n
            };
            if lines == 0 {
                return None;
            }
            let half = (width * height * 4) as usize;
            let (and_plane, xor_plane) = raw.split_at(half);
            let mut pixels = vec![0u8; half];
            for ((dst, and_px), xor_px) in pixels
                .as_chunks_mut::<4>()
                .0
                .iter_mut()
                .zip(and_plane.as_chunks::<4>().0.iter())
                .zip(xor_plane.as_chunks::<4>().0.iter())
            {
                let transparent = and_px[0] != 0 && xor_px[0] == 0;
                if transparent {
                    *dst = [0, 0, 0, 0];
                } else {
                    let c = if xor_px[0] != 0 { 255 } else { 0 };
                    *dst = [c, c, c, 255];
                }
            }
            return Some(IconBitmap {
                width,
                height,
                bgra: pixels,
            });
        }

        // SAFETY: `BITMAP` é POD.
        let mut bm: BITMAP = unsafe { std::mem::zeroed() };
        // SAFETY: `info.hbmColor` é um HBITMAP válido retornado por `GetIconInfo`.
        if unsafe {
            GetObjectW(
                info.hbmColor,
                size_of::<BITMAP>() as i32,
                (&mut bm as *mut BITMAP).cast(),
            )
        } == 0
        {
            return None;
        }
        let width = u32::try_from(bm.bmWidth).ok()?;
        let height = u32::try_from(bm.bmHeight.abs()).ok()?;
        if width == 0 || height == 0 || width > 256 || height > 256 {
            return None;
        }

        let mut color_bi = make_bgra_bitmap_info(width, height);
        let mut pixels = vec![0u8; (width * height * 4) as usize];
        // SAFETY: DC da tela obtido e liberado logo abaixo; `pixels` tem tamanho exato para `width*height*4`.
        let lines = unsafe {
            let hdc = GetDC(null_mut());
            let n = GetDIBits(
                hdc,
                info.hbmColor,
                0,
                height,
                pixels.as_mut_ptr().cast(),
                &mut color_bi,
                DIB_RGB_COLORS,
            );
            ReleaseDC(null_mut(), hdc);
            n
        };
        if lines == 0 {
            return None;
        }

        // Alguns ícones antigos (sem canal alfa) vêm com todos os bytes alpha == 0.
        // Nesse caso, aplicamos o `hbmMask` com um `BITMAPINFO` novo para construir a transparência.
        let has_alpha = pixels.as_chunks::<4>().0.iter().any(|px| px[3] != 0);
        if !has_alpha && !info.hbmMask.is_null() {
            let mut mask_bi = make_bgra_bitmap_info(width, height);
            let mut mask = vec![0u8; (width * height * 4) as usize];
            // SAFETY: lê a máscara com `BITMAPINFO` top-down de 32 bits recém-inicializado.
            let mask_lines = unsafe {
                let hdc = GetDC(null_mut());
                let n = GetDIBits(
                    hdc,
                    info.hbmMask,
                    0,
                    height,
                    mask.as_mut_ptr().cast(),
                    &mut mask_bi,
                    DIB_RGB_COLORS,
                );
                ReleaseDC(null_mut(), hdc);
                n
            };
            if mask_lines > 0 {
                for (px, m) in pixels
                    .as_chunks_mut::<4>()
                    .0
                    .iter_mut()
                    .zip(mask.as_chunks::<4>().0.iter())
                {
                    // Na máscara do Windows, branco (255) = transparente, preto (0) = opaco.
                    px[3] = if m[0] == 0 { 255 } else { 0 };
                }
            }
        }

        // Converte BGRA straight -> BGRA pré-multiplicado (esperado por Direct2D).
        for px in pixels.as_chunks_mut::<4>().0 {
            let a = u16::from(px[3]);
            if a < 255 {
                px[0] = ((u16::from(px[0]) * a + 127) / 255) as u8;
                px[1] = ((u16::from(px[1]) * a + 127) / 255) as u8;
                px[2] = ((u16::from(px[2]) * a + 127) / 255) as u8;
            }
        }

        Some(IconBitmap {
            width,
            height,
            bgra: pixels,
        })
    })();

    // SAFETY: `GetIconInfo` cria bitmaps próprios que o chamador deve liberar.
    unsafe {
        if !info.hbmColor.is_null() {
            DeleteObject(info.hbmColor);
        }
        if !info.hbmMask.is_null() {
            DeleteObject(info.hbmMask);
        }
    }

    result
}
