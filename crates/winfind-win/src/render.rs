//! Renderizador nativo Direct2D + DirectWrite + DWM (cantos arredondados, dark mode,
//! Mica/Acrylic com fallback sólido, texto HiDPI nítido, destaque de match e ícones).

use std::collections::HashMap;
use std::ffi::c_void;
use std::ptr::null_mut;

use windows::Win32::Foundation::RECT as WinRect;
use windows::Win32::Graphics::Direct2D::Common::{
    D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
};
use windows::Win32::Graphics::Direct2D::{
    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR, D2D1_BITMAP_PROPERTIES, D2D1_DRAW_TEXT_OPTIONS_CLIP,
    D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED, D2D1_RENDER_TARGET_PROPERTIES,
    D2D1_RENDER_TARGET_TYPE_DEFAULT, D2D1_RENDER_TARGET_USAGE_NONE, D2D1_ROUNDED_RECT,
    D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE, D2D1CreateFactory, ID2D1Bitmap, ID2D1DCRenderTarget,
    ID2D1Factory, ID2D1SolidColorBrush,
};
use windows::Win32::Graphics::DirectWrite::{
    DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
    DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_NORMAL, DWRITE_FONT_WEIGHT_SEMI_BOLD,
    DWRITE_HIT_TEST_METRICS, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_CENTER,
    DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TEXT_RANGE,
    DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER, DWRITE_WORD_WRAPPING_NO_WRAP,
    DWriteCreateFactory, IDWriteFactory, IDWriteTextFormat, IDWriteTextLayout,
};
use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM;
use windows::Win32::Graphics::Gdi::HDC as WinHdc;
use windows::core::{PCWSTR, w};
use windows_numerics::Vector2;
use windows_sys::Win32::Foundation::HWND;
use windows_sys::Win32::Graphics::Dwm::{
    DWMWA_BORDER_COLOR, DWMWA_SYSTEMBACKDROP_TYPE, DWMWA_USE_IMMERSIVE_DARK_MODE,
    DWMWA_WINDOW_CORNER_PREFERENCE, DWMWCP_ROUND, DwmExtendFrameIntoClientArea,
    DwmSetWindowAttribute,
};
use windows_sys::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CreateCompatibleDC, CreateDIBSection,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, GetDC, HBITMAP, HDC, HGDIOBJ, ReleaseDC, SRCCOPY,
    SelectObject,
};
use windows_sys::Win32::UI::Controls::MARGINS;

use winfind_core::{BackdropMode, BuiltinIcon, IconKey, QueryMode, SearchItem};

use crate::error::WinError;
use crate::icons::IconLoader;
use crate::input::TextInput;

pub const HEADER_HEIGHT: f32 = 60.0;
pub const ROW_HEIGHT: f32 = 52.0;
pub const LIST_PAD_Y: f32 = 8.0;
pub const FOOTER_HEIGHT: f32 = 30.0;
pub const PAD_X: f32 = 18.0;
pub const INPUT_LEFT: f32 = 54.0;
pub const INPUT_RIGHT_PAD: f32 = 112.0;
pub const ICON_SIZE: f32 = 28.0;

const DWMSBT_NONE: u32 = 1;
const DWMSBT_MAINWINDOW: u32 = 2; // Mica
const DWMSBT_TRANSIENTWINDOW: u32 = 3; // Acrylic
/// Código HRESULT `D2DERR_RECREATE_TARGET` indicando perda de dispositivo Direct2D (Win+L, RDP, TDR).
const D2DERR_RECREATE_TARGET: windows::core::HRESULT =
    windows::core::HRESULT(0x8899_000Cu32 as i32);

/// Estado visual consumido pelo renderizador a cada frame.
pub struct RenderState<'a> {
    pub input: &'a TextInput,
    pub query_mode: QueryMode,
    pub items: &'a [SearchItem],
    pub selected: usize,
    pub scroll_offset: usize,
    pub max_visible: usize,
    pub caret_visible: bool,
    pub status_badge: &'a str,
    pub footer_right: &'a str,
    pub hotkey_hint: &'a str,
    pub confirm_prompt: Option<&'a str>,
}

/// Calcula a altura total da janela em DIPs conforme a quantidade de resultados visíveis.
pub fn compute_window_height_dip(item_count: usize, max_visible: usize) -> f32 {
    let visible = item_count.min(max_visible);
    if visible == 0 {
        HEADER_HEIGHT
    } else {
        HEADER_HEIGHT + 1.0 + LIST_PAD_Y * 2.0 + (visible as f32) * ROW_HEIGHT + FOOTER_HEIGHT
    }
}

/// Converte uma coordenada `y` em DIPs para o índice relativo da linha visível (se dentro da lista).
pub fn row_at_y_dip(y_dip: f32, visible_rows: usize) -> Option<usize> {
    if visible_rows == 0 {
        return None;
    }
    let list_top = HEADER_HEIGHT + 1.0 + LIST_PAD_Y;
    if y_dip < list_top {
        return None;
    }
    let idx = ((y_dip - list_top) / ROW_HEIGHT) as usize;
    (idx < visible_rows).then_some(idx)
}

/// Aplica cantos arredondados, dark mode e Mica/Acrylic na janela via DWM.
/// Retorna `true` se um backdrop translúcido (Mica/Acrylic) foi aceito pelo DWM.
pub(crate) fn apply_dwm_style(hwnd: HWND, backdrop: BackdropMode) -> bool {
    let dark: u32 = 1;
    let corner: u32 = DWMWCP_ROUND as u32;
    // COLORREF em formato 0x00BBGGRR: borda discreta cinza-azulada escura.
    let border: u32 = 0x0046_3B35;

    // SAFETY: `hwnd` é uma janela top-level válida criada por nós; todos os ponteiros apontam para u32 locais.
    unsafe {
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            std::ptr::from_ref(&dark).cast(),
            size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE as u32,
            std::ptr::from_ref(&corner).cast(),
            size_of::<u32>() as u32,
        );
        let _ = DwmSetWindowAttribute(
            hwnd,
            DWMWA_BORDER_COLOR as u32,
            std::ptr::from_ref(&border).cast(),
            size_of::<u32>() as u32,
        );
    }

    let backdrop_val = match backdrop {
        BackdropMode::Mica => DWMSBT_MAINWINDOW,
        BackdropMode::Acrylic => DWMSBT_TRANSIENTWINDOW,
        BackdropMode::Solid => DWMSBT_NONE,
    };

    if backdrop == BackdropMode::Solid {
        // SAFETY: desativa backdrop translúcido quando configurado como sólido.
        unsafe {
            let _ = DwmSetWindowAttribute(
                hwnd,
                DWMWA_SYSTEMBACKDROP_TYPE as u32,
                std::ptr::from_ref(&backdrop_val).cast(),
                size_of::<u32>() as u32,
            );
        }
        return false;
    }

    let margins = MARGINS {
        cxLeftWidth: -1,
        cxRightWidth: -1,
        cyTopHeight: -1,
        cyBottomHeight: -1,
    };
    // SAFETY: estende a moldura DWM para toda a área cliente e ativa Mica/Acrylic no Win11.
    let hr_ext = unsafe { DwmExtendFrameIntoClientArea(hwnd, &margins) };
    // SAFETY: `backdrop_val` é um u32 válido para `DWMWA_SYSTEMBACKDROP_TYPE`.
    let hr_bt = unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_SYSTEMBACKDROP_TYPE as u32,
            std::ptr::from_ref(&backdrop_val).cast(),
            size_of::<u32>() as u32,
        )
    };
    hr_ext >= 0 && hr_bt >= 0
}

/// DIB de 32 bits BGRA (top-down) usado como backing buffer sem flicker para o `ID2D1DCRenderTarget`.
struct OffscreenDib {
    dc: HDC,
    bmp: HBITMAP,
    old: HGDIOBJ,
    width: i32,
    height: i32,
}

impl OffscreenDib {
    fn new(width: i32, height: i32) -> Result<Self, WinError> {
        let w = width.max(1);
        let h = height.max(1);
        // SAFETY: obtém e libera imediatamente o DC da tela; cria DC de memória exclusivo.
        let dc = unsafe {
            let screen = GetDC(null_mut());
            let mem = CreateCompatibleDC(screen);
            ReleaseDC(null_mut(), screen);
            mem
        };
        if dc.is_null() {
            return Err(WinError::Message("CreateCompatibleDC falhou".into()));
        }
        // SAFETY: `BITMAPINFO` é POD.
        let mut bi: BITMAPINFO = unsafe { std::mem::zeroed() };
        bi.bmiHeader.biSize = size_of::<BITMAPINFOHEADER>() as u32;
        bi.bmiHeader.biWidth = w;
        bi.bmiHeader.biHeight = -h; // top-down
        bi.bmiHeader.biPlanes = 1;
        bi.bmiHeader.biBitCount = 32;
        bi.bmiHeader.biCompression = BI_RGB;

        let mut bits: *mut c_void = null_mut();
        // SAFETY: cria DIB section de 32 bits BGRA pertencente a este struct.
        let bmp = unsafe { CreateDIBSection(dc, &bi, DIB_RGB_COLORS, &mut bits, null_mut(), 0) };
        if bmp.is_null() || bits.is_null() {
            // SAFETY: limpa o DC criado acima em caso de erro.
            unsafe {
                DeleteDC(dc);
            }
            return Err(WinError::Message("CreateDIBSection falhou".into()));
        }
        // SAFETY: seleciona `bmp` em `dc`; o objeto original é restaurado no `Drop`.
        let old = unsafe { SelectObject(dc, bmp) };
        Ok(Self {
            dc,
            bmp,
            old,
            width: w,
            height: h,
        })
    }
}

impl Drop for OffscreenDib {
    fn drop(&mut self) {
        // SAFETY: restaura o objeto antigo antes de liberar bitmap e DC.
        unsafe {
            SelectObject(self.dc, self.old);
            DeleteObject(self.bmp);
            DeleteDC(self.dc);
        }
    }
}

struct Brushes {
    text_primary: ID2D1SolidColorBrush,
    text_secondary: ID2D1SolidColorBrush,
    text_muted: ID2D1SolidColorBrush,
    accent: ID2D1SolidColorBrush,
    accent_soft: ID2D1SolidColorBrush,
    selection_bg: ID2D1SolidColorBrush,
    row_selected_bg: ID2D1SolidColorBrush,
    badge_bg: ID2D1SolidColorBrush,
    separator: ID2D1SolidColorBrush,
    pill_bg: ID2D1SolidColorBrush,
    calc_bg: ID2D1SolidColorBrush,
    term_bg: ID2D1SolidColorBrush,
    sys_bg: ID2D1SolidColorBrush,
    url_bg: ID2D1SolidColorBrush,
}

struct TextFormats {
    input: IDWriteTextFormat,
    title: IDWriteTextFormat,
    subtitle: IDWriteTextFormat,
    badge: IDWriteTextFormat,
    footer: IDWriteTextFormat,
    footer_right: IDWriteTextFormat,
    icon_glyph: IDWriteTextFormat,
}

pub struct Renderer {
    d2d_factory: ID2D1Factory,
    dwrite_factory: IDWriteFactory,
    rt: ID2D1DCRenderTarget,
    brushes: Brushes,
    formats: TextFormats,
    dib: Option<OffscreenDib>,
    icon_bitmaps: HashMap<IconKey, ID2D1Bitmap>,
    backdrop: BackdropMode,
    translucent_active: bool,
    last_input_scroll_x: f32,
}

fn create_rt_and_brushes(
    d2d_factory: &ID2D1Factory,
) -> Result<(ID2D1DCRenderTarget, Brushes), WinError> {
    let rt_props = D2D1_RENDER_TARGET_PROPERTIES {
        r#type: D2D1_RENDER_TARGET_TYPE_DEFAULT,
        pixelFormat: D2D1_PIXEL_FORMAT {
            format: DXGI_FORMAT_B8G8R8A8_UNORM,
            alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
        },
        dpiX: 96.0,
        dpiY: 96.0,
        usage: D2D1_RENDER_TARGET_USAGE_NONE,
        minLevel: Default::default(),
    };
    // SAFETY: `rt_props` é uma estrutura válida para `CreateDCRenderTarget`.
    let rt =
        unsafe { d2d_factory.CreateDCRenderTarget(&rt_props) }.map_err(|source| WinError::Com {
            context: "CreateDCRenderTarget",
            source,
        })?;
    // SAFETY: grayscale antialiasing preserva canal alfa sobre Mica/Acrylic sem halos.
    unsafe {
        rt.SetTextAntialiasMode(D2D1_TEXT_ANTIALIAS_MODE_GRAYSCALE);
    }

    let brushes = Brushes {
        text_primary: make_brush(&rt, rgba(243, 245, 250, 1.0))?,
        text_secondary: make_brush(&rt, rgba(162, 171, 190, 1.0))?,
        text_muted: make_brush(&rt, rgba(118, 127, 146, 1.0))?,
        accent: make_brush(&rt, rgba(108, 178, 255, 1.0))?,
        accent_soft: make_brush(&rt, rgba(108, 178, 255, 0.22))?,
        selection_bg: make_brush(&rt, rgba(96, 165, 250, 0.36))?,
        row_selected_bg: make_brush(&rt, rgba(255, 255, 255, 0.095))?,
        badge_bg: make_brush(&rt, rgba(255, 255, 255, 0.08))?,
        separator: make_brush(&rt, rgba(255, 255, 255, 0.09))?,
        pill_bg: make_brush(&rt, rgba(108, 178, 255, 0.16))?,
        calc_bg: make_brush(&rt, rgba(52, 211, 153, 0.20))?,
        term_bg: make_brush(&rt, rgba(251, 191, 36, 0.20))?,
        sys_bg: make_brush(&rt, rgba(167, 139, 250, 0.20))?,
        url_bg: make_brush(&rt, rgba(56, 189, 248, 0.20))?,
    };
    Ok((rt, brushes))
}

impl Renderer {
    pub fn new(backdrop: BackdropMode, translucent_active: bool) -> Result<Self, WinError> {
        // SAFETY: cria fábrica Direct2D single-threaded (usada apenas na thread de UI).
        let d2d_factory: ID2D1Factory =
            unsafe { D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None) }.map_err(
                |source| WinError::Com {
                    context: "D2D1CreateFactory",
                    source,
                },
            )?;

        // SAFETY: cria fábrica DirectWrite compartilhada.
        let dwrite_factory: IDWriteFactory = unsafe {
            DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)
        }
        .map_err(|source| WinError::Com {
            context: "DWriteCreateFactory",
            source,
        })?;

        let (rt, brushes) = create_rt_and_brushes(&d2d_factory)?;

        let formats = TextFormats {
            input: make_format(
                &dwrite_factory,
                20.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                false,
            )?,
            title: make_format(
                &dwrite_factory,
                14.5,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                true,
            )?,
            subtitle: make_format(
                &dwrite_factory,
                11.5,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                true,
            )?,
            badge: make_format(
                &dwrite_factory,
                10.0,
                DWRITE_FONT_WEIGHT_SEMI_BOLD,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                false,
            )?,
            footer: make_format(
                &dwrite_factory,
                11.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_LEADING,
                true,
            )?,
            footer_right: make_format(
                &dwrite_factory,
                11.0,
                DWRITE_FONT_WEIGHT_NORMAL,
                DWRITE_TEXT_ALIGNMENT_TRAILING,
                false,
            )?,
            icon_glyph: make_format(
                &dwrite_factory,
                13.0,
                DWRITE_FONT_WEIGHT_BOLD,
                DWRITE_TEXT_ALIGNMENT_CENTER,
                false,
            )?,
        };

        Ok(Self {
            d2d_factory,
            dwrite_factory,
            rt,
            brushes,
            formats,
            dib: None,
            icon_bitmaps: HashMap::new(),
            backdrop,
            translucent_active,
            last_input_scroll_x: 0.0,
        })
    }

    /// Recria o `ID2D1DCRenderTarget`, brushes e invalida bitmaps dependentes após *device lost*.
    fn recreate_device_resources(&mut self) -> Result<(), WinError> {
        let (rt, brushes) = create_rt_and_brushes(&self.d2d_factory)?;
        self.icon_bitmaps.clear();
        self.rt = rt;
        self.brushes = brushes;
        Ok(())
    }

    pub fn set_translucent(&mut self, active: bool) {
        self.translucent_active = active;
    }

    /// Converte um clique no campo de busca (`x_dip`) em posição UTF-16 dentro do texto atual.
    pub fn hit_test_input(&self, text: &str, x_dip: f32) -> u32 {
        if text.is_empty() {
            return 0;
        }
        let Ok(layout) = self.create_layout(text, &self.formats.input, 10_000.0, HEADER_HEIGHT)
        else {
            return text.encode_utf16().count() as u32;
        };
        // Clampa `x_dip - INPUT_LEFT` em 0 para que clicar sobre a lupa nunca mova o cursor
        // para texto oculto à esquerda do scroll horizontal.
        let rel_x = (x_dip - INPUT_LEFT).max(0.0) + self.last_input_scroll_x;
        let mut is_trailing = windows::core::BOOL(0);
        let mut is_inside = windows::core::BOOL(0);
        let mut metrics = DWRITE_HIT_TEST_METRICS::default();
        // SAFETY: todos os ponteiros de saída são variáveis locais válidas.
        if unsafe {
            layout.HitTestPoint(
                rel_x,
                HEADER_HEIGHT * 0.5,
                &mut is_trailing,
                &mut is_inside,
                &mut metrics,
            )
        }
        .is_ok()
        {
            if is_trailing.as_bool() {
                metrics.textPosition + metrics.length
            } else {
                metrics.textPosition
            }
        } else {
            text.encode_utf16().count() as u32
        }
    }

    /// Renderiza o quadro inteiro no DIB offscreen e copia para `paint_hdc` via `BitBlt`.
    pub(crate) fn paint(
        &mut self,
        paint_hdc: HDC,
        width_px: i32,
        height_px: i32,
        dpi: u32,
        state: &RenderState<'_>,
        icons: &IconLoader,
    ) -> Result<(), WinError> {
        if width_px <= 0 || height_px <= 0 {
            return Ok(());
        }
        let needs_new_dib = self
            .dib
            .as_ref()
            .is_none_or(|d| d.width != width_px || d.height != height_px);
        if needs_new_dib {
            self.dib = Some(OffscreenDib::new(width_px, height_px)?);
        }
        let dib_dc = self.dib.as_ref().expect("dib initialized").dc;

        let subrect = WinRect {
            left: 0,
            top: 0,
            right: width_px,
            bottom: height_px,
        };

        for attempt in 0..2 {
            // SAFETY: `dib_dc` é um DC de memória válido com DIB de 32 bits do tamanho `subrect`.
            let bind_res = unsafe { self.rt.BindDC(WinHdc(dib_dc), &subrect) };
            if let Err(err) = bind_res {
                if attempt == 0 && err.code() == D2DERR_RECREATE_TARGET {
                    self.recreate_device_resources()?;
                    continue;
                }
                return Err(WinError::Com {
                    context: "BindDC",
                    source: err,
                });
            }

            // SAFETY: `BindDC` bem-sucedido; configura DPI e inicia frame Direct2D.
            unsafe {
                self.rt.SetDpi(dpi as f32, dpi as f32);
                self.rt.BeginDraw();
            }

            let scale = dpi as f32 / 96.0;
            let width_dip = width_px as f32 / scale;
            let height_dip = height_px as f32 / scale;

            let bg = if self.translucent_active {
                match self.backdrop {
                    BackdropMode::Mica => rgba(20, 22, 28, 0.72),
                    BackdropMode::Acrylic => rgba(20, 22, 28, 0.76),
                    BackdropMode::Solid => rgba(24, 26, 34, 1.0),
                }
            } else {
                rgba(24, 26, 34, 1.0)
            };

            // SAFETY: estamos entre `BeginDraw` e `EndDraw`.
            unsafe {
                self.rt.Clear(Some(&bg));
            }

            self.draw_header(width_dip, state);
            self.draw_results(width_dip, state, icons);
            if !state.items.is_empty() {
                self.draw_footer(width_dip, height_dip, state);
            }

            // SAFETY: encerra o frame Direct2D iniciado acima e trata `D2DERR_RECREATE_TARGET`.
            let end_res = unsafe { self.rt.EndDraw(None, None) };
            if let Err(err) = end_res {
                if attempt == 0 && err.code() == D2DERR_RECREATE_TARGET {
                    self.recreate_device_resources()?;
                    continue;
                }
                return Err(WinError::Com {
                    context: "EndDraw",
                    source: err,
                });
            }

            // SAFETY: frame Direct2D concluído com sucesso no `dib_dc`; copia para `paint_hdc`.
            unsafe {
                BitBlt(paint_hdc, 0, 0, width_px, height_px, dib_dc, 0, 0, SRCCOPY);
            }
            return Ok(());
        }
        Ok(())
    }

    fn draw_header(&mut self, width_dip: f32, state: &RenderState<'_>) {
        // Ícone da esquerda: lupa no modo unificado ou badge colorido do prefixo.
        match state.query_mode {
            QueryMode::Unified => {
                let circle = D2D1_ELLIPSE {
                    point: Vector2 { X: 29.0, Y: 28.0 },
                    radiusX: 7.5,
                    radiusY: 7.5,
                };
                // SAFETY: dentro de `BeginDraw`/`EndDraw`.
                unsafe {
                    self.rt
                        .DrawEllipse(&circle, &self.brushes.text_secondary, 1.8, None);
                    self.rt.DrawLine(
                        Vector2 { X: 34.6, Y: 33.6 },
                        Vector2 { X: 40.5, Y: 39.5 },
                        &self.brushes.text_secondary,
                        2.0,
                        None,
                    );
                }
            }
            mode => {
                let (label, bg) = match mode {
                    QueryMode::Terminal => (">", &self.brushes.term_bg),
                    QueryMode::System => (":", &self.brushes.sys_bg),
                    QueryMode::Folders => ("/", &self.brushes.accent_soft),
                    QueryMode::Calculator => ("=", &self.brushes.calc_bg),
                    QueryMode::Unified => unreachable!(),
                };
                let pill = D2D1_ROUNDED_RECT {
                    rect: rect_f(18.0, 17.0, 44.0, 43.0),
                    radiusX: 7.0,
                    radiusY: 7.0,
                };
                // SAFETY: dentro de `BeginDraw`/`EndDraw`.
                unsafe {
                    self.rt.FillRoundedRectangle(&pill, bg);
                }
                if let Ok(layout) = self.create_layout(label, &self.formats.icon_glyph, 26.0, 26.0)
                {
                    // SAFETY: `layout` válido dentro de `BeginDraw`.
                    unsafe {
                        self.rt.DrawTextLayout(
                            Vector2 { X: 18.0, Y: 17.0 },
                            &layout,
                            &self.brushes.text_primary,
                            D2D1_DRAW_TEXT_OPTIONS_CLIP,
                        );
                    }
                }
            }
        }

        // Badge discreto à direita (ex.: "Indexando..." ou dica do atalho quando vazio).
        let right_label = if !state.status_badge.is_empty() {
            state.status_badge
        } else if state.input.is_empty() {
            state.hotkey_hint
        } else {
            ""
        };
        if !right_label.is_empty() {
            let badge_w = 96.0;
            let badge_x = width_dip - PAD_X - badge_w;
            let pill = D2D1_ROUNDED_RECT {
                rect: rect_f(badge_x, 19.0, badge_x + badge_w, 41.0),
                radiusX: 6.0,
                radiusY: 6.0,
            };
            // SAFETY: dentro de `BeginDraw`/`EndDraw`.
            unsafe {
                self.rt.FillRoundedRectangle(&pill, &self.brushes.badge_bg);
            }
            if let Ok(layout) = self.create_layout(right_label, &self.formats.badge, badge_w, 22.0)
            {
                // SAFETY: dentro de `BeginDraw`.
                unsafe {
                    self.rt.DrawTextLayout(
                        Vector2 {
                            X: badge_x,
                            Y: 19.0,
                        },
                        &layout,
                        &self.brushes.text_secondary,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }
            }
        }

        // Campo de texto de busca (só reserva espaço do badge direito quando ele estiver visível).
        let right_pad = if right_label.is_empty() {
            PAD_X
        } else {
            INPUT_RIGHT_PAD
        };
        let input_w = (width_dip - INPUT_LEFT - right_pad).max(80.0);
        let clip_rect = rect_f(
            INPUT_LEFT - 2.0,
            8.0,
            INPUT_LEFT + input_w + 2.0,
            HEADER_HEIGHT - 8.0,
        );
        // SAFETY: pareado com `PopAxisAlignedClip` logo abaixo.
        unsafe {
            self.rt.PushAxisAlignedClip(
                &clip_rect,
                windows::Win32::Graphics::Direct2D::D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
            );
        }

        if state.input.is_empty() {
            self.last_input_scroll_x = 0.0;
            if let Ok(layout) = self.create_layout(
                "Pesquisar apps, arquivos, contas ou comandos...",
                &self.formats.input,
                input_w,
                HEADER_HEIGHT,
            ) {
                // SAFETY: dentro de `BeginDraw`.
                unsafe {
                    self.rt.DrawTextLayout(
                        Vector2 {
                            X: INPUT_LEFT,
                            Y: 0.0,
                        },
                        &layout,
                        &self.brushes.text_muted,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }
            }
            if state.caret_visible {
                // SAFETY: desenha cursor inicial no campo vazio.
                unsafe {
                    self.rt.DrawLine(
                        Vector2 {
                            X: INPUT_LEFT,
                            Y: 17.0,
                        },
                        Vector2 {
                            X: INPUT_LEFT,
                            Y: 43.0,
                        },
                        &self.brushes.accent,
                        1.6,
                        None,
                    );
                }
            }
        } else if let Ok(layout) = self.create_layout(
            state.input.text(),
            &self.formats.input,
            10_000.0,
            HEADER_HEIGHT,
        ) {
            let caret_x = measure_utf16_x(&layout, state.input.cursor_utf16());
            let total_w =
                measure_utf16_x(&layout, state.input.text().encode_utf16().count() as u32);
            let margin = 12.0;
            let mut scroll_x = self.last_input_scroll_x;
            if caret_x < scroll_x + margin {
                scroll_x = (caret_x - margin).max(0.0);
            } else if caret_x > scroll_x + input_w - margin {
                scroll_x = (caret_x - input_w + margin).max(0.0);
            }
            let max_scroll = (total_w - input_w + margin).max(0.0);
            scroll_x = scroll_x.min(max_scroll).max(0.0);
            self.last_input_scroll_x = scroll_x;

            if let Some((sel_start, sel_end)) = state.input.selection_utf16() {
                let x0 = INPUT_LEFT + measure_utf16_x(&layout, sel_start) - scroll_x;
                let x1 = INPUT_LEFT + measure_utf16_x(&layout, sel_end) - scroll_x;
                let sel_rect = D2D1_ROUNDED_RECT {
                    rect: rect_f(x0.min(x1), 16.0, x0.max(x1), 44.0),
                    radiusX: 4.0,
                    radiusY: 4.0,
                };
                // SAFETY: dentro de `BeginDraw`.
                unsafe {
                    self.rt
                        .FillRoundedRectangle(&sel_rect, &self.brushes.selection_bg);
                }
            }

            // SAFETY: dentro de `BeginDraw`.
            unsafe {
                self.rt.DrawTextLayout(
                    Vector2 {
                        X: INPUT_LEFT - scroll_x,
                        Y: 0.0,
                    },
                    &layout,
                    &self.brushes.text_primary,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                );
            }

            if state.caret_visible {
                let cx = INPUT_LEFT + caret_x - scroll_x;
                // SAFETY: desenha caret na posição exata medida pelo DirectWrite.
                unsafe {
                    self.rt.DrawLine(
                        Vector2 { X: cx, Y: 17.0 },
                        Vector2 { X: cx, Y: 43.0 },
                        &self.brushes.accent,
                        1.6,
                        None,
                    );
                }
            }
        }

        // SAFETY: equilibra `PushAxisAlignedClip`.
        unsafe {
            self.rt.PopAxisAlignedClip();
        }
    }

    fn draw_results(&mut self, width_dip: f32, state: &RenderState<'_>, icons: &IconLoader) {
        if state.items.is_empty() {
            return;
        }
        // Linha separadora abaixo do campo de busca.
        // SAFETY: dentro de `BeginDraw`.
        unsafe {
            self.rt.DrawLine(
                Vector2 {
                    X: 12.0,
                    Y: HEADER_HEIGHT + 0.5,
                },
                Vector2 {
                    X: width_dip - 12.0,
                    Y: HEADER_HEIGHT + 0.5,
                },
                &self.brushes.separator,
                1.0,
                None,
            );
        }

        let list_top = HEADER_HEIGHT + 1.0 + LIST_PAD_Y;
        let visible_end = (state.scroll_offset + state.max_visible).min(state.items.len());

        for (slot, idx) in (state.scroll_offset..visible_end).enumerate() {
            let item = &state.items[idx];
            let y = list_top + (slot as f32) * ROW_HEIGHT;
            let is_selected = idx == state.selected;

            if is_selected {
                let bg = D2D1_ROUNDED_RECT {
                    rect: rect_f(10.0, y + 2.0, width_dip - 10.0, y + ROW_HEIGHT - 2.0),
                    radiusX: 8.0,
                    radiusY: 8.0,
                };
                let bar = D2D1_ROUNDED_RECT {
                    rect: rect_f(12.0, y + 11.0, 15.0, y + ROW_HEIGHT - 11.0),
                    radiusX: 1.5,
                    radiusY: 1.5,
                };
                // SAFETY: dentro de `BeginDraw`.
                unsafe {
                    self.rt
                        .FillRoundedRectangle(&bg, &self.brushes.row_selected_bg);
                    self.rt.FillRoundedRectangle(&bar, &self.brushes.accent);
                }
            }

            // Ícone à esquerda (28x28 DIPs).
            let icon_x = 24.0;
            let icon_y = y + (ROW_HEIGHT - ICON_SIZE) * 0.5;
            self.draw_item_icon(item, icon_x, icon_y, icons);

            // Badge de tipo à direita.
            let badge_w = 50.0;
            let badge_x = width_dip - PAD_X - badge_w;
            let badge_rect = D2D1_ROUNDED_RECT {
                rect: rect_f(badge_x, y + 16.0, badge_x + badge_w, y + 36.0),
                radiusX: 5.0,
                radiusY: 5.0,
            };
            // SAFETY: dentro de `BeginDraw`.
            unsafe {
                self.rt
                    .FillRoundedRectangle(&badge_rect, &self.brushes.badge_bg);
            }
            if let Ok(layout) =
                self.create_layout(item.kind.badge(), &self.formats.badge, badge_w, 20.0)
            {
                // SAFETY: dentro de `BeginDraw`.
                unsafe {
                    self.rt.DrawTextLayout(
                        Vector2 {
                            X: badge_x,
                            Y: y + 16.0,
                        },
                        &layout,
                        &self.brushes.text_muted,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }
            }

            // Título (com caracteres que deram match destacados) e subtítulo.
            let text_x = 64.0;
            let text_w = (badge_x - text_x - 12.0).max(80.0);

            if let Ok(title_layout) =
                self.create_layout(&item.title, &self.formats.title, text_w, 22.0)
            {
                apply_match_highlights(
                    &title_layout,
                    &item.title,
                    &item.match_positions,
                    &self.brushes.accent,
                );
                // SAFETY: dentro de `BeginDraw`.
                unsafe {
                    self.rt.DrawTextLayout(
                        Vector2 {
                            X: text_x,
                            Y: y + 7.0,
                        },
                        &title_layout,
                        &self.brushes.text_primary,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }
            }

            if !item.subtitle.is_empty()
                && let Ok(sub_layout) =
                    self.create_layout(&item.subtitle, &self.formats.subtitle, text_w, 18.0)
            {
                // SAFETY: dentro de `BeginDraw`.
                unsafe {
                    self.rt.DrawTextLayout(
                        Vector2 {
                            X: text_x,
                            Y: y + 29.0,
                        },
                        &sub_layout,
                        &self.brushes.text_secondary,
                        D2D1_DRAW_TEXT_OPTIONS_CLIP,
                    );
                }
            }
        }
    }

    fn draw_item_icon(&mut self, item: &SearchItem, x: f32, y: f32, icons: &IconLoader) {
        if let Some(d2d_bmp) = self.resolve_d2d_bitmap(&item.icon_key, icons) {
            let dst = rect_f(x, y, x + ICON_SIZE, y + ICON_SIZE);
            // SAFETY: `d2d_bmp` foi criado neste mesmo `ID2D1DCRenderTarget`.
            unsafe {
                self.rt.DrawBitmap(
                    &d2d_bmp,
                    Some(&dst),
                    1.0,
                    D2D1_BITMAP_INTERPOLATION_MODE_LINEAR,
                    None,
                );
            }
            return;
        }

        // Ícone vetorial limpo (enquanto carrega do Shell ou para ícones embutidos).
        let (glyph, bg) = match item.icon_key {
            IconKey::Builtin(BuiltinIcon::Calculator) => ("=", &self.brushes.calc_bg),
            IconKey::Builtin(BuiltinIcon::Terminal) => (">_", &self.brushes.term_bg),
            IconKey::Builtin(BuiltinIcon::System) => ("SYS", &self.brushes.sys_bg),
            IconKey::Builtin(BuiltinIcon::Url) => ("WEB", &self.brushes.url_bg),
            IconKey::Folder => ("DIR", &self.brushes.pill_bg),
            _ => ("APP", &self.brushes.badge_bg),
        };
        let box_rect = D2D1_ROUNDED_RECT {
            rect: rect_f(x, y, x + ICON_SIZE, y + ICON_SIZE),
            radiusX: 7.0,
            radiusY: 7.0,
        };
        // SAFETY: dentro de `BeginDraw`.
        unsafe {
            self.rt.FillRoundedRectangle(&box_rect, bg);
        }
        let fmt = if glyph.len() > 2 {
            &self.formats.badge
        } else {
            &self.formats.icon_glyph
        };
        if let Ok(layout) = self.create_layout(glyph, fmt, ICON_SIZE, ICON_SIZE) {
            // SAFETY: dentro de `BeginDraw`.
            unsafe {
                self.rt.DrawTextLayout(
                    Vector2 { X: x, Y: y },
                    &layout,
                    &self.brushes.text_primary,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                );
            }
        }
    }

    fn resolve_d2d_bitmap(&mut self, key: &IconKey, icons: &IconLoader) -> Option<ID2D1Bitmap> {
        if let Some(existing) = self.icon_bitmaps.get(key) {
            return Some(existing.clone());
        }
        let raw = icons.get_or_request(key)?;
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        let size = D2D_SIZE_U {
            width: raw.width,
            height: raw.height,
        };
        let pitch = raw.width * 4;
        // SAFETY: `raw.bgra` contém exatamente `width * height * 4` bytes BGRA pré-multiplicados.
        let bmp = unsafe {
            self.rt
                .CreateBitmap(size, Some(raw.bgra.as_ptr().cast()), pitch, &props)
        }
        .ok()?;
        if self.icon_bitmaps.len() >= 256 {
            self.icon_bitmaps.clear();
        }
        self.icon_bitmaps.insert(key.clone(), bmp.clone());
        Some(bmp)
    }

    fn draw_footer(&self, width_dip: f32, height_dip: f32, state: &RenderState<'_>) {
        let top = height_dip - FOOTER_HEIGHT;
        // SAFETY: dentro de `BeginDraw`.
        unsafe {
            self.rt.DrawLine(
                Vector2 {
                    X: 12.0,
                    Y: top + 0.5,
                },
                Vector2 {
                    X: width_dip - 12.0,
                    Y: top + 0.5,
                },
                &self.brushes.separator,
                1.0,
                None,
            );
        }

        let (left_hints, left_brush) = if let Some(confirm) = state.confirm_prompt {
            (confirm, &self.brushes.accent)
        } else {
            (
                "Enter Abrir  ·  Ctrl+Enter Pasta  ·  Ctrl+Shift+Enter Admin  ·  Ctrl+C Copiar  ·  Tab Completar",
                &self.brushes.text_muted,
            )
        };
        let right_w = 170.0;
        let left_w = (width_dip - PAD_X * 2.0 - right_w - 8.0).max(120.0);

        if let Ok(l) = self.create_layout(left_hints, &self.formats.footer, left_w, FOOTER_HEIGHT) {
            // SAFETY: dentro de `BeginDraw`.
            unsafe {
                self.rt.DrawTextLayout(
                    Vector2 { X: PAD_X, Y: top },
                    &l,
                    left_brush,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                );
            }
        }

        if !state.footer_right.is_empty()
            && let Ok(r) = self.create_layout(
                state.footer_right,
                &self.formats.footer_right,
                right_w,
                FOOTER_HEIGHT,
            )
        {
            // SAFETY: dentro de `BeginDraw`.
            unsafe {
                self.rt.DrawTextLayout(
                    Vector2 {
                        X: width_dip - PAD_X - right_w,
                        Y: top,
                    },
                    &r,
                    &self.brushes.text_muted,
                    D2D1_DRAW_TEXT_OPTIONS_CLIP,
                );
            }
        }
    }

    fn create_layout(
        &self,
        text: &str,
        fmt: &IDWriteTextFormat,
        max_w: f32,
        max_h: f32,
    ) -> Result<IDWriteTextLayout, WinError> {
        let utf16: Vec<u16> = text.encode_utf16().collect();
        // SAFETY: `utf16` slice válido; `fmt` válido.
        unsafe {
            self.dwrite_factory
                .CreateTextLayout(&utf16, fmt, max_w, max_h)
        }
        .map_err(|source| WinError::Com {
            context: "CreateTextLayout",
            source,
        })
    }
}

fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F {
        r: f32::from(r) / 255.0,
        g: f32::from(g) / 255.0,
        b: f32::from(b) / 255.0,
        a,
    }
}

fn rect_f(left: f32, top: f32, right: f32, bottom: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left,
        top,
        right,
        bottom,
    }
}

fn make_brush(
    rt: &ID2D1DCRenderTarget,
    color: D2D1_COLOR_F,
) -> Result<ID2D1SolidColorBrush, WinError> {
    // SAFETY: `color` é um struct local válido.
    unsafe { rt.CreateSolidColorBrush(&color, None) }.map_err(|source| WinError::Com {
        context: "CreateSolidColorBrush",
        source,
    })
}

fn make_format(
    factory: &IDWriteFactory,
    size: f32,
    weight: windows::Win32::Graphics::DirectWrite::DWRITE_FONT_WEIGHT,
    align: windows::Win32::Graphics::DirectWrite::DWRITE_TEXT_ALIGNMENT,
    ellipsis: bool,
) -> Result<IDWriteTextFormat, WinError> {
    // SAFETY: strings literais UTF-16 estáticas (`w!(...)`).
    let fmt = unsafe {
        factory.CreateTextFormat(
            w!("Segoe UI"),
            None,
            weight,
            DWRITE_FONT_STYLE_NORMAL,
            DWRITE_FONT_STRETCH_NORMAL,
            size,
            PCWSTR(w!("pt-BR").as_ptr()),
        )
    }
    .map_err(|source| WinError::Com {
        context: "CreateTextFormat",
        source,
    })?;

    // SAFETY: configura alinhamento, quebra e reticências no formato recém-criado.
    unsafe {
        let _ = fmt.SetTextAlignment(align);
        let _ = fmt.SetParagraphAlignment(DWRITE_PARAGRAPH_ALIGNMENT_CENTER);
        let _ = fmt.SetWordWrapping(DWRITE_WORD_WRAPPING_NO_WRAP);
        if ellipsis && let Ok(sign) = factory.CreateEllipsisTrimmingSign(&fmt) {
            let trim = DWRITE_TRIMMING {
                granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                delimiter: 0,
                delimiterCount: 0,
            };
            let _ = fmt.SetTrimming(&trim, &sign);
        }
    }
    Ok(fmt)
}

fn measure_utf16_x(layout: &IDWriteTextLayout, utf16_pos: u32) -> f32 {
    let mut x = 0.0f32;
    let mut y = 0.0f32;
    let mut metrics = DWRITE_HIT_TEST_METRICS::default();
    // SAFETY: ponteiros de saída locais válidos.
    let _ = unsafe { layout.HitTestTextPosition(utf16_pos, false, &mut x, &mut y, &mut metrics) };
    x
}

fn apply_match_highlights(
    layout: &IDWriteTextLayout,
    title: &str,
    positions: &[u16],
    accent: &ID2D1SolidColorBrush,
) {
    if positions.is_empty() {
        return;
    }
    // Mapeia índice de `char` -> (offset UTF-16, len UTF-16).
    let mut utf16_spans = Vec::new();
    let mut offset = 0u32;
    for ch in title.chars() {
        let len = ch.len_utf16() as u32;
        utf16_spans.push((offset, len));
        offset += len;
    }
    for &pos in positions {
        if let Some(&(start, len)) = utf16_spans.get(usize::from(pos)) {
            let range = DWRITE_TEXT_RANGE {
                startPosition: start,
                length: len,
            };
            // SAFETY: `range` está dentro do texto de `layout`; `accent` implementa `IUnknown`.
            unsafe {
                let _ = layout.SetFontWeight(DWRITE_FONT_WEIGHT_SEMI_BOLD, range);
                let _ = layout.SetDrawingEffect(accent, range);
            }
        }
    }
}
