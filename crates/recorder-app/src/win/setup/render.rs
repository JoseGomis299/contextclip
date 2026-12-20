//! Hardware-accelerated Direct2D + DirectWrite + DXGI flip-model renderer for
//! the Discord-style capture source picker (`win::setup`).

use std::collections::HashMap;
use std::mem::{ManuallyDrop, size_of};
use std::sync::Arc;

use recorder_interaction::Size;

use windows::Win32::Foundation::{E_FAIL, HMODULE, HWND, LPARAM, WPARAM};
use windows::Win32::Graphics::{
    Direct2D::{
        Common::{
            D2D_RECT_F, D2D_SIZE_U, D2D1_ALPHA_MODE_IGNORE, D2D1_ALPHA_MODE_PREMULTIPLIED,
            D2D1_COLOR_F, D2D1_PIXEL_FORMAT,
        },
        D2D1_ANTIALIAS_MODE_PER_PRIMITIVE, D2D1_BITMAP_OPTIONS_CANNOT_DRAW, D2D1_BITMAP_OPTIONS_NONE,
        D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1, D2D1_DEVICE_CONTEXT_OPTIONS_NONE,
        D2D1_DRAW_TEXT_OPTIONS_CLIP, D2D1_ELLIPSE, D2D1_FACTORY_TYPE_SINGLE_THREADED,
        D2D1_INTERPOLATION_MODE_LINEAR, D2D1_LAYER_OPTIONS1_NONE, D2D1_LAYER_PARAMETERS1, D2D1_ROUNDED_RECT,
        D2D1CreateFactory, ID2D1Bitmap1, ID2D1Device, ID2D1DeviceContext, ID2D1Factory1, ID2D1SolidColorBrush,
    },
    Direct3D::D3D_DRIVER_TYPE_HARDWARE,
    Direct3D11::*,
    DirectWrite::{
        DWRITE_FACTORY_TYPE_SHARED, DWRITE_FONT_STRETCH_NORMAL, DWRITE_FONT_STYLE_NORMAL,
        DWRITE_FONT_WEIGHT_BOLD, DWRITE_FONT_WEIGHT_MEDIUM, DWRITE_FONT_WEIGHT_REGULAR,
        DWRITE_FONT_WEIGHT_SEMI_BOLD, DWRITE_MEASURING_MODE_NATURAL, DWRITE_PARAGRAPH_ALIGNMENT_CENTER,
        DWRITE_PARAGRAPH_ALIGNMENT_NEAR, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_TEXT_ALIGNMENT_LEADING,
        DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
        DWRITE_WORD_WRAPPING_NO_WRAP, DWRITE_WORD_WRAPPING_WRAP, DWriteCreateFactory, IDWriteFactory,
        IDWriteTextFormat,
    },
    Dxgi::{
        Common::{DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
        DXGI_PRESENT, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_CHAIN_FLAG,
        DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT, IDXGIDevice, IDXGIFactory2,
        IDXGISurface, IDXGISwapChain1,
    },
    Gdi::{
        BI_RGB, BITMAPINFO, BITMAPINFOHEADER, CreateCompatibleDC, CreateDIBSection, DIB_RGB_COLORS, DeleteDC,
        DeleteObject, SelectObject,
    },
};
use windows::Win32::Storage::FileSystem::FILE_FLAGS_AND_ATTRIBUTES;
use windows::Win32::System::Threading::{
    OpenProcess, PROCESS_NAME_FORMAT, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW,
};
use windows::Win32::UI::Shell::{SHFILEINFOW, SHGFI_ICON, SHGFI_LARGEICON, SHGetFileInfoW};
use windows::Win32::UI::WindowsAndMessaging::{
    DI_NORMAL, DestroyIcon, DrawIconEx, GCLP_HICON, GCLP_HICONSM, GetClassLongPtrW,
    GetWindowThreadProcessId, HICON, ICON_BIG, ICON_SMALL2, SMTO_ABORTIFHUNG, SendMessageTimeoutW,
    WM_GETICON,
};
use windows::core::{Interface, PCWSTR, PWSTR, Result, w};
use windows_numerics::{Matrix3x2, Vector2};

use crate::camera::{CameraFrame, render_camera_window};
use crate::control::shown;
use crate::setup_ui::{
    CardLayout, FocusTarget, HitTarget, OptionControl, RectF, SetupLayout, SetupTab, SetupUiState,
    WhisperPrompt, WhisperPromptLayout, camera_preview_rect,
};
use crate::sources::{AudioOnlyMode, ScreenRect, Source, SourceKind};
use crate::theme;
use crate::whisper_install::WhisperModel;

use super::preview::{CardPreview, PreviewPool, PreviewStatus, Thumbnail, fit};

// Direct2D consumes straight, normalized RGBA. Media uploads keep their own format.
const BG_CHROME: D2D1_COLOR_F = solid(theme::SHELL);
const BG_BODY: D2D1_COLOR_F = solid(theme::WORK_AREA);
const BG_WELL: D2D1_COLOR_F = solid(theme::WELL);
const BG_BACKDROP: D2D1_COLOR_F = rgba(theme::WELL, 0.72);
const BG_PILL: D2D1_COLOR_F = solid(theme::CONTROL);
const BG_HOVER: D2D1_COLOR_F = solid(theme::HOVER);
const BG_SELECTED: D2D1_COLOR_F = solid(theme::SELECTED);
const BORDER: D2D1_COLOR_F = solid(theme::BORDER);
const BORDER_CARD_HOVER: D2D1_COLOR_F = rgba(theme::ACCENT, 0.58);
const ACCENT: D2D1_COLOR_F = solid(theme::ACCENT);
const BG_START: D2D1_COLOR_F = rgb(53, 77, 105);
const BG_START_HOVER: D2D1_COLOR_F = rgb(60, 85, 114);
const BG_START_PRESSED: D2D1_COLOR_F = rgb(44, 64, 87);
const TEXT_PRIMARY: D2D1_COLOR_F = solid(theme::TEXT);
const TEXT_SECONDARY: D2D1_COLOR_F = solid(theme::MUTED);
const TEXT_DISABLED: D2D1_COLOR_F = solid(theme::DISABLED);
const SCROLL_TRACK: D2D1_COLOR_F = rgba(theme::TEXT, 0.04);
const SCROLL_THUMB: D2D1_COLOR_F = rgba(theme::MUTED, 0.58);
const FOCUS_RING: D2D1_COLOR_F = solid(theme::FOCUS);

const fn rgb(r: u8, g: u8, b: u8) -> D2D1_COLOR_F {
    solid([r, g, b])
}

const fn solid(rgb: theme::Rgb) -> D2D1_COLOR_F {
    rgba(rgb, 1.0)
}

const fn rgba([r, g, b]: theme::Rgb, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r: r as f32 / 255.0, g: g as f32 / 255.0, b: b as f32 / 255.0, a }
}

fn pt(x: f32, y: f32) -> Vector2 {
    Vector2::new(x, y)
}

fn d2d_rect(r: RectF) -> D2D_RECT_F {
    D2D_RECT_F { left: r.left, top: r.top, right: r.right, bottom: r.bottom }
}

fn rounded(r: RectF, radius: f32) -> D2D1_ROUNDED_RECT {
    D2D1_ROUNDED_RECT { rect: d2d_rect(r), radiusX: radius, radiusY: radius }
}

pub(super) struct CameraPip {
    pub(super) bounds: ScreenRect,
    pub(super) rect: ScreenRect,
    pub(super) frame: Option<Arc<CameraFrame>>,
}

struct CachedPreview {
    generation: u64,
    width: u32,
    height: u32,
    bitmap: ID2D1Bitmap1,
}

struct TextFormats {
    title: IDWriteTextFormat,
    tab: IDWriteTextFormat,
    card_title: IDWriteTextFormat,
    card_sub: IDWriteTextFormat,
    badge: IDWriteTextFormat,
    button: IDWriteTextFormat,
    center_muted: IDWriteTextFormat,
    audio_title: IDWriteTextFormat,
    prompt_body: IDWriteTextFormat,
}

pub(super) struct Renderer {
    _d3d_device: ID3D11Device,
    _d3d_context: ID3D11DeviceContext,
    swap_chain: IDXGISwapChain1,
    d2d_factory: ID2D1Factory1,
    _d2d_device: ID2D1Device,
    ctx: ID2D1DeviceContext,
    target: Option<ID2D1Bitmap1>,
    brush: ID2D1SolidColorBrush,
    fonts: TextFormats,
    previews: HashMap<usize, CachedPreview>,
    icons: HashMap<usize, Option<ID2D1Bitmap1>>,
    dpi: f32,
    phys_w: u32,
    phys_h: u32,
}

impl Renderer {
    pub(super) fn new(hwnd: HWND, phys_w: u32, phys_h: u32, dpi: f32) -> Result<Self> {
        let phys_w = phys_w.max(1);
        let phys_h = phys_h.max(1);
        // SAFETY: all COM interfaces belong solely to the UI thread of this modal window.
        unsafe {
            let (mut d3d_device, mut d3d_context) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut d3d_device),
                None,
                Some(&mut d3d_context),
            )?;
            let d3d_device = d3d_device.ok_or(E_FAIL)?;
            let d3d_context = d3d_context.ok_or(E_FAIL)?;
            let dxgi_device: IDXGIDevice = d3d_device.cast()?;
            let adapter = dxgi_device.GetAdapter()?;
            let factory: IDXGIFactory2 = adapter.GetParent()?;

            let swap_desc = DXGI_SWAP_CHAIN_DESC1 {
                Width: phys_w,
                Height: phys_h,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                Stereo: false.into(),
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                Flags: 0,
            };
            let swap_chain = factory.CreateSwapChainForHwnd(&d3d_device, hwnd, &swap_desc, None, None)?;

            let d2d_factory: ID2D1Factory1 = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let d2d_device = d2d_factory.CreateDevice(&dxgi_device)?;
            let ctx = d2d_device.CreateDeviceContext(D2D1_DEVICE_CONTEXT_OPTIONS_NONE)?;
            ctx.SetDpi(dpi, dpi);

            let brush = ctx.CreateSolidColorBrush(&TEXT_PRIMARY, None)?;
            let dwrite: IDWriteFactory = DWriteCreateFactory(DWRITE_FACTORY_TYPE_SHARED)?;
            let fonts = TextFormats::new(&dwrite)?;

            let mut renderer = Self {
                _d3d_device: d3d_device,
                _d3d_context: d3d_context,
                swap_chain,
                d2d_factory,
                _d2d_device: d2d_device,
                ctx,
                target: None,
                brush,
                fonts,
                previews: HashMap::new(),
                icons: HashMap::new(),
                dpi,
                phys_w,
                phys_h,
            };
            renderer.bind_backbuffer()?;
            Ok(renderer)
        }
    }

    pub(super) fn resize(&mut self, phys_w: u32, phys_h: u32, dpi: f32) -> Result<()> {
        let phys_w = phys_w.max(1);
        let phys_h = phys_h.max(1);
        if phys_w == self.phys_w && phys_h == self.phys_h && (dpi - self.dpi).abs() < 0.1 && self.target.is_some() {
            return Ok(());
        }
        self.recover(phys_w, phys_h, dpi)
    }

    pub(super) fn recover(&mut self, phys_w: u32, phys_h: u32, dpi: f32) -> Result<()> {
        let phys_w = phys_w.max(1);
        let phys_h = phys_h.max(1);
        // SAFETY: unbind the backbuffer bitmap before resizing swapchain buffers.
        unsafe {
            self.ctx.SetTarget(None);
            self.target = None;
            self.swap_chain.ResizeBuffers(
                0,
                phys_w,
                phys_h,
                DXGI_FORMAT_B8G8R8A8_UNORM,
                DXGI_SWAP_CHAIN_FLAG(0),
            )?;
            self.ctx.SetDpi(dpi, dpi);
        }
        self.dpi = dpi;
        self.phys_w = phys_w;
        self.phys_h = phys_h;
        self.bind_backbuffer()
    }

    fn bind_backbuffer(&mut self) -> Result<()> {
        // SAFETY: buffer 0 is the flip-model swapchain backbuffer.
        unsafe {
            let surface: IDXGISurface = self.swap_chain.GetBuffer(0)?;
            let props = D2D1_BITMAP_PROPERTIES1 {
                pixelFormat: D2D1_PIXEL_FORMAT {
                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    alphaMode: D2D1_ALPHA_MODE_IGNORE,
                },
                dpiX: self.dpi,
                dpiY: self.dpi,
                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                colorContext: ManuallyDrop::new(None),
            };
            let bitmap = self.ctx.CreateBitmapFromDxgiSurface(&surface, Some(&props))?;
            self.ctx.SetTarget(&bitmap);
            self.target = Some(bitmap);
        }
        Ok(())
    }

    /// Pre-caches crisp 32x32 application icons for window sources (bounded by
    /// short SendMessageTimeoutW so hung apps never stall the modal).
    pub(super) fn ensure_icons(&mut self, sources: &[Source]) {
        for (idx, source) in sources.iter().enumerate() {
            if self.icons.contains_key(&idx) {
                continue;
            }
            let bitmap = match source.kind {
                SourceKind::Window { process_id, .. } => {
                    extract_window_icon_bgra(HWND(source.handle as *mut _), process_id)
                        .and_then(|bgra| self.upload_premultiplied_icon(32, 32, &bgra).ok())
                }
                _ => None,
            };
            self.icons.insert(idx, bitmap);
        }
    }

    fn upload_premultiplied_icon(&self, w: u32, h: u32, bgra: &[u8]) -> Result<ID2D1Bitmap1> {
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        // SAFETY: bgra contains w * h * 4 premultiplied BGRA bytes.
        unsafe {
            self.ctx.CreateBitmap(
                D2D_SIZE_U { width: w, height: h },
                Some(bgra.as_ptr().cast()),
                w * 4,
                &props,
            )
        }
    }

    fn sync_preview_bitmap(&mut self, source_index: usize, generation: u64, frame: &Thumbnail) -> Option<ID2D1Bitmap1> {
        if let Some(cached) = self.previews.get_mut(&source_index) {
            if cached.generation == generation {
                return Some(cached.bitmap.clone());
            }
            if cached.width == frame.width && cached.height == frame.height {
                // SAFETY: frame.bgra is tightly packed with stride width * 4.
                let ok = unsafe {
                    cached
                        .bitmap
                        .CopyFromMemory(None, frame.bgra.as_ptr().cast(), frame.width * 4)
                        .is_ok()
                };
                if ok {
                    cached.generation = generation;
                    return Some(cached.bitmap.clone());
                }
            }
        }
        let props = D2D1_BITMAP_PROPERTIES1 {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.0,
            dpiY: 96.0,
            bitmapOptions: D2D1_BITMAP_OPTIONS_NONE,
            colorContext: ManuallyDrop::new(None),
        };
        // SAFETY: frame.bgra has width * height * 4 bytes.
        let bitmap = unsafe {
            self.ctx.CreateBitmap(
                D2D_SIZE_U { width: frame.width, height: frame.height },
                Some(frame.bgra.as_ptr().cast()),
                frame.width * 4,
                &props,
            )
        }
        .ok()?;
        let cloned = bitmap.clone();
        self.previews.insert(
            source_index,
            CachedPreview { generation, width: frame.width, height: frame.height, bitmap },
        );
        Some(cloned)
    }

    pub(super) fn draw(
        &mut self,
        sources: &[Source],
        state: &SetupUiState,
        layout: &SetupLayout,
        previews: &PreviewPool,
        camera: Option<CameraPip>,
    ) -> Result<()> {
        // Upload any newly arrived thumbnails before BeginDraw so GPU state stays clean.
        let mut live_bitmaps: HashMap<usize, ID2D1Bitmap1> = HashMap::new();
        for card in &layout.cards {
            if !card.rect.intersects(layout.viewport_rect) {
                continue;
            }
            if let Some(CardPreview::Image { frame, generation }) = previews.card(card.source_index)
                && let Some(bmp) = self.sync_preview_bitmap(card.source_index, *generation, frame)
            {
                live_bitmaps.insert(card.source_index, bmp);
            }
        }

        // Rasterize the same camera surface used by the recording overlay.
        // Its native-sized mask scales along with the PiP in the thumbnail.
        let camera_bitmap = camera.as_ref().and_then(|pip| {
            let size = Size::new(pip.rect.width, pip.rect.height)?;
            let bgra = render_camera_window(pip.frame.as_deref(), size, false, None);
            self.upload_premultiplied_icon(size.width(), size.height(), &bgra)
                .ok().map(|bitmap| (pip, bitmap))
        });

        // SAFETY: BeginDraw/EndDraw paired on the bound backbuffer bitmap.
        unsafe {
            self.ctx.BeginDraw();
            self.ctx.Clear(Some(&BG_BODY));

            self.draw_header(layout);
            self.draw_tabs(state, layout);
            self.draw_viewport(sources, state, layout, previews, &live_bitmaps, camera_bitmap.as_ref());
            self.draw_footer(sources, state, layout);
            if let (Some(prompt), Some(prompt_layout)) = (&state.whisper_prompt, layout.whisper_prompt) {
                self.draw_whisper_prompt(prompt, prompt_layout, state);
            }

            self.ctx.EndDraw(None, None)?;
            self.swap_chain.Present(1, DXGI_PRESENT(0)).ok()?;
        }
        Ok(())
    }

    unsafe fn set_color(&self, color: D2D1_COLOR_F) {
        unsafe { self.brush.SetColor(&color) };
    }

    unsafe fn fill_rect(&self, rect: RectF, color: D2D1_COLOR_F) {
        unsafe {
            self.set_color(color);
            self.ctx.FillRectangle(&d2d_rect(rect), &self.brush);
        }
    }

    unsafe fn fill_round(&self, rect: RectF, radius: f32, color: D2D1_COLOR_F) {
        unsafe {
            self.set_color(color);
            self.ctx.FillRoundedRectangle(&rounded(rect, radius), &self.brush);
        }
    }

    unsafe fn stroke_round(&self, rect: RectF, radius: f32, stroke: f32, color: D2D1_COLOR_F) {
        unsafe {
            self.set_color(color);
            self.ctx.DrawRoundedRectangle(&rounded(rect, radius), &self.brush, stroke, None);
        }
    }

    unsafe fn draw_text(&self, text: &str, fmt: &IDWriteTextFormat, rect: RectF, color: D2D1_COLOR_F) {
        let wide: Vec<u16> = text.encode_utf16().collect();
        unsafe {
            self.set_color(color);
            self.ctx.DrawText(
                &wide,
                fmt,
                &d2d_rect(rect),
                &self.brush,
                D2D1_DRAW_TEXT_OPTIONS_CLIP,
                DWRITE_MEASURING_MODE_NATURAL,
            );
        }
    }

    unsafe fn draw_focus_ring(&self, rect: RectF, pad: f32, radius: f32) {
        let ring = RectF::new(rect.left - pad, rect.top - pad, rect.right + pad, rect.bottom + pad);
        unsafe { self.stroke_round(ring, radius, 1.5, FOCUS_RING) };
    }

    unsafe fn draw_selected_badge(&self, cx: f32, cy: f32) {
        unsafe {
            self.set_color(ACCENT);
            self.ctx.FillEllipse(
                &D2D1_ELLIPSE { point: pt(cx, cy), radiusX: 11.0, radiusY: 11.0 },
                &self.brush,
            );
            self.draw_checkmark(cx, cy, 4.5, BG_WELL, 2.0);
        }
    }

    unsafe fn draw_header(&self, layout: &SetupLayout) {
        unsafe {
            self.fill_rect(layout.header_rect, BG_CHROME);
            let title_rect = RectF::xywh(layout.tabs[0].1.left, 12.0, 212.0, 32.0);
            self.draw_text("Choose what to record", &self.fonts.title, title_rect, TEXT_PRIMARY);

        }
    }

    unsafe fn draw_tabs(&self, state: &SetupUiState, layout: &SetupLayout) {
        unsafe {
            self.fill_rect(layout.tab_bar_rect, BG_CHROME);
            // Bottom hairline divider across tab bar.
            self.fill_rect(
                RectF::xywh(0.0, layout.tab_bar_rect.bottom - 1.0, layout.width, 1.0),
                BORDER,
            );

            for &(tab, rect) in &layout.tabs {
                let active = state.tab == tab;
                let hovered = state.hover == Some(HitTarget::Tab(tab));
                let focused = state.focus == FocusTarget::Tab(tab);

                if hovered && !active {
                    self.fill_round(
                        RectF::new(rect.left, rect.top + 2.0, rect.right, rect.bottom - 5.0),
                        7.0,
                        BG_BODY,
                    );
                }

                let text_color = if active || hovered {
                    TEXT_PRIMARY
                } else {
                    TEXT_SECONDARY
                };

                let icon_cx = rect.left + 18.0;
                let icon_cy = rect.top + (rect.height() - 4.0) * 0.5;
                self.draw_tab_icon(tab, icon_cx, icon_cy, if active { ACCENT } else { text_color });

                let label_rect = RectF::new(rect.left + 32.0, rect.top, rect.right - 8.0, rect.bottom - 4.0);
                self.draw_text(tab.label(), &self.fonts.tab, label_rect, text_color);

                if active {
                    self.fill_round(
                        RectF::xywh(rect.left + 6.0, layout.tab_bar_rect.bottom - 3.5, rect.width() - 12.0, 3.5),
                        1.75,
                        ACCENT,
                    );
                }

                if focused {
                    self.stroke_round(
                        RectF::new(rect.left + 1.0, rect.top + 2.0, rect.right - 1.0, rect.bottom - 4.0),
                        7.0,
                        1.5,
                        FOCUS_RING,
                    );
                }
            }
        }
    }

    unsafe fn draw_tab_icon(&self, tab: SetupTab, cx: f32, cy: f32, color: D2D1_COLOR_F) {
        unsafe {
            self.set_color(color);
            match tab {
                SetupTab::Screens => {
                    let screen = RectF::xywh(cx - 7.5, cy - 6.0, 15.0, 10.0);
                    self.ctx.DrawRoundedRectangle(&rounded(screen, 1.8), &self.brush, 1.5, None);
                    self.ctx.DrawLine(
                        pt(cx - 3.5, cy + 6.5),
                        pt(cx + 3.5, cy + 6.5),
                        &self.brush,
                        1.5,
                        None,
                    );
                    self.ctx.DrawLine(
                        pt(cx, cy + 4.0),
                        pt(cx, cy + 6.5),
                        &self.brush,
                        1.5,
                        None,
                    );
                }
                SetupTab::Applications => {
                    let back = RectF::xywh(cx - 5.0, cy - 6.5, 12.0, 9.5);
                    self.ctx.DrawRoundedRectangle(&rounded(back, 1.8), &self.brush, 1.3, None);
                    let front = RectF::xywh(cx - 7.5, cy - 3.0, 12.0, 9.5);
                    self.set_color(BG_CHROME);
                    self.ctx.FillRoundedRectangle(&rounded(front, 1.8), &self.brush);
                    self.set_color(color);
                    self.ctx.DrawRoundedRectangle(&rounded(front, 1.8), &self.brush, 1.5, None);
                    self.ctx.DrawLine(
                        pt(front.left + 1.0, front.top + 3.0),
                        pt(front.right - 1.0, front.top + 3.0),
                        &self.brush,
                        1.2,
                        None,
                    );
                }
                SetupTab::Audio => {
                    // Clean 4-bar waveform icon.
                    for (dx, h) in [(-5.0_f32, 6.0_f32), (-1.7, 12.0), (1.7, 9.0), (5.0, 5.0)] {
                        self.ctx.DrawLine(
                            pt(cx + dx, cy - h * 0.5),
                            pt(cx + dx, cy + h * 0.5),
                            &self.brush,
                            1.8,
                            None,
                        );
                    }
                }
            }
        }
    }

    unsafe fn draw_viewport(
        &self,
        sources: &[Source],
        state: &SetupUiState,
        layout: &SetupLayout,
        previews: &PreviewPool,
        live_bitmaps: &HashMap<usize, ID2D1Bitmap1>,
        camera: Option<&(&CameraPip, ID2D1Bitmap1)>,
    ) {
        unsafe {
            self.ctx
                .PushAxisAlignedClip(&d2d_rect(layout.viewport_rect), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);

            if layout.cards.is_empty() {
                let empty_msg = match state.tab {
                    SetupTab::Screens => "No displays available to capture",
                    SetupTab::Applications => "No open application windows found",
                    SetupTab::Audio => "No audio-only sources available",
                };
                self.draw_text(empty_msg, &self.fonts.center_muted, layout.viewport_rect, TEXT_SECONDARY);
            } else {
                for card in &layout.cards {
                    if !card.rect.intersects(layout.viewport_rect) {
                        continue;
                    }
                    let Some(source) = sources.get(card.source_index) else { continue };
                    let selected = state.selected_index() == Some(card.source_index);
                    let hovered = state.hover == Some(HitTarget::Card(card.source_index));
                    if state.tab == SetupTab::Audio {
                        self.draw_audio_card(card, source, selected, hovered, state.focus == FocusTarget::Grid && selected);
                    } else {
                        self.draw_video_card(
                            card,
                            source,
                            selected,
                            hovered,
                            state.focus == FocusTarget::Grid && selected,
                            previews.card(card.source_index),
                            live_bitmaps.get(&card.source_index),
                            self.icons.get(&card.source_index).and_then(|o| o.as_ref()),
                            camera.filter(|_| selected),
                        );
                    }
                }
            }

            if let (Some(track), Some(thumb)) = (layout.scrollbar_track, layout.scrollbar_thumb) {
                self.fill_round(track, 4.0, SCROLL_TRACK);
                let active = matches!(
                    state.hover,
                    Some(HitTarget::ScrollbarThumb | HitTarget::ScrollbarTrack)
                ) || state.pressed == Some(HitTarget::ScrollbarThumb);
                self.fill_round(thumb, 4.0, if active { TEXT_SECONDARY } else { SCROLL_THUMB });
            }

            self.ctx.PopAxisAlignedClip();
        }
    }

    #[allow(clippy::too_many_arguments)]
    unsafe fn draw_video_card(
        &self,
        card: &CardLayout,
        source: &Source,
        selected: bool,
        hovered: bool,
        focused: bool,
        preview: Option<&CardPreview>,
        bitmap: Option<&ID2D1Bitmap1>,
        icon: Option<&ID2D1Bitmap1>,
        camera: Option<&(&CameraPip, ID2D1Bitmap1)>,
    ) {
        let bg = if selected {
            BG_SELECTED
        } else if hovered {
            BG_PILL
        } else {
            BG_CHROME
        };
        let border = if selected {
            ACCENT
        } else if hovered {
            BORDER_CARD_HOVER
        } else {
            BORDER
        };

        unsafe {
            self.fill_round(card.rect, 11.0, bg);

            // Inset thumbnail well with rounded corners.
            let pad = 6.0;
            let well = RectF::new(
                card.thumb_rect.left + pad,
                card.thumb_rect.top + pad,
                card.thumb_rect.right - pad,
                card.thumb_rect.bottom - 2.0,
            );
            self.fill_round(well, 7.0, BG_WELL);

            let image_size = bitmap.map(|bmp| {
                let size = bmp.GetPixelSize();
                (size.width, size.height)
            }).or_else(|| camera.map(|(pip, _)| (pip.bounds.width, pip.bounds.height)));
            let image = image_size.map(|(w, h)| {
                let (w, h) = fit(w as i32, h as i32, well.width().round() as i32, well.height().round() as i32);
                RectF::xywh(
                    well.left + (well.width() - w as f32) * 0.5,
                    well.top + (well.height() - h as f32) * 0.5,
                    w as f32, h as f32,
                )
            });

            if bitmap.is_none() {
                // Placeholder with the app/monitor icon; a pill only when the
                // source cannot be previewed.
                let cx = well.left + well.width() * 0.5;
                let cy = well.top + well.height() * 0.44;
                if let Some(app_icon) = icon {
                    let icon_rect = RectF::xywh(cx - 18.0, cy - 18.0, 36.0, 36.0);
                    self.ctx.DrawBitmap(
                        app_icon,
                        Some(&d2d_rect(icon_rect)),
                        0.92,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                } else {
                    self.set_color(BG_PILL);
                    self.ctx.FillEllipse(
                        &D2D1_ELLIPSE { point: pt(cx, cy), radiusX: 20.0, radiusY: 20.0 },
                        &self.brush,
                    );
                    let tab_kind = SetupTab::of_source(source);
                    self.draw_tab_icon(tab_kind, cx, cy, TEXT_SECONDARY);
                }

                if let Some(status_text) = preview_status_label(preview) {
                    let pill_w = (status_text.chars().count() as f32 * 6.4 + 20.0).clamp(80.0, well.width() - 20.0);
                    let pill = RectF::xywh(cx - pill_w * 0.5, cy + 26.0, pill_w, 20.0);
                    self.fill_round(pill, 10.0, BG_PILL);
                    self.draw_text(status_text, &self.fonts.badge, pill, TEXT_SECONDARY);
                }
            }

            if let Some(image) = image {
                let pip_image = camera.and_then(|(pip, bmp)| {
                    camera_preview_rect(pip.bounds, image, pip.rect).map(|rect| (bmp, rect))
                });
                if bitmap.is_some() || pip_image.is_some() {
                    self.draw_preview_images(well, image, bitmap, pip_image);
                }
            }

            if selected {
                self.draw_selected_badge(well.right - 16.0, well.top + 16.0);
            }

            // Bottom metadata strip: real icon + full name + app/monitor subtitle.
            let meta = card.meta_rect;
            let icon_box = RectF::xywh(meta.left + 10.0, meta.top + (meta.height() - 28.0) * 0.5, 28.0, 28.0);
            if let Some(app_icon) = icon {
                let draw_icon = RectF::xywh(icon_box.left + 2.0, icon_box.top + 2.0, 24.0, 24.0);
                self.ctx.DrawBitmap(
                    app_icon,
                    Some(&d2d_rect(draw_icon)),
                    1.0,
                    D2D1_INTERPOLATION_MODE_LINEAR,
                    None,
                    None,
                );
            } else {
                self.fill_round(icon_box, 7.0, BG_PILL);
                self.draw_tab_icon(
                    SetupTab::of_source(source),
                    icon_box.left + 14.0,
                    icon_box.top + 14.0,
                    if selected { ACCENT } else { TEXT_SECONDARY },
                );
            }

            let text_left = icon_box.right + 10.0;
            let text_right = meta.right - 10.0;
            let (primary_text, secondary_text) = card_labels(source);
            let title_r = RectF::new(text_left, meta.top + 9.0, text_right, meta.top + 29.0);
            let sub_r = RectF::new(text_left, meta.top + 29.0, text_right, meta.bottom - 6.0);
            self.draw_text(&primary_text, &self.fonts.card_title, title_r, TEXT_PRIMARY);
            self.draw_text(&secondary_text, &self.fonts.card_sub, sub_r, TEXT_SECONDARY);

            let border_w = if selected { 2.5 } else { 1.0 };
            self.stroke_round(card.rect, 11.0, border_w, border);
            if focused {
                self.draw_focus_ring(card.rect, 2.0, 12.5);
            }
        }
    }

    unsafe fn draw_preview_images(
        &self,
        well: RectF,
        image: RectF,
        source: Option<&ID2D1Bitmap1>,
        camera: Option<(&ID2D1Bitmap1, RectF)>,
    ) {
        unsafe {
            let mask = self.d2d_factory.CreateRoundedRectangleGeometry(&rounded(well, 7.0)).ok()
                .map(|geom| D2D1_LAYER_PARAMETERS1 {
                    contentBounds: d2d_rect(well),
                    geometricMask: ManuallyDrop::new(Some(geom.into())),
                    maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                    maskTransform: Matrix3x2::identity(),
                    opacity: 1.0,
                    opacityBrush: ManuallyDrop::new(None),
                    layerOptions: D2D1_LAYER_OPTIONS1_NONE,
                });
            if let Some(params) = &mask {
                self.ctx.PushLayer(params, None);
            }
            if let Some(bitmap) = source {
                self.ctx.DrawBitmap(bitmap, Some(&d2d_rect(image)), 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None);
            }
            if let Some((bitmap, rect)) = camera {
                self.ctx.PushAxisAlignedClip(&d2d_rect(image), D2D1_ANTIALIAS_MODE_PER_PRIMITIVE);
                self.ctx.DrawBitmap(bitmap, Some(&d2d_rect(rect)), 1.0, D2D1_INTERPOLATION_MODE_LINEAR, None, None);
                self.ctx.PopAxisAlignedClip();
            }
            if let Some(params) = mask {
                self.ctx.PopLayer();
                drop(ManuallyDrop::into_inner(params.geometricMask));
            }
        }
    }

    unsafe fn draw_audio_card(
        &self,
        card: &CardLayout,
        source: &Source,
        selected: bool,
        hovered: bool,
        focused: bool,
    ) {
        let mode = match source.kind {
            SourceKind::AudioOnly { mode } => mode,
            _ => AudioOnlyMode::Microphone,
        };
        let title = mode.name();
        let bg = if selected {
            BG_SELECTED
        } else if hovered {
            BG_PILL
        } else {
            BG_CHROME
        };
        let border = if selected {
            ACCENT
        } else if hovered {
            BORDER_CARD_HOVER
        } else {
            BORDER
        };

        unsafe {
            self.fill_round(card.rect, 12.0, bg);

            if selected {
                self.draw_selected_badge(card.rect.right - 20.0, card.rect.top + 20.0);
            }

            let cx = card.rect.left + card.rect.width() * 0.5;
            let icon_cy = card.rect.top + 76.0;
            self.set_color(if selected { BG_CHROME } else { BG_PILL });
            self.ctx.FillEllipse(
                &D2D1_ELLIPSE { point: pt(cx, icon_cy), radiusX: 30.0, radiusY: 30.0 },
                &self.brush,
            );
            let icon_color = if selected { ACCENT } else { TEXT_PRIMARY };
            match mode {
                AudioOnlyMode::Microphone => self.draw_mic_icon(cx, icon_cy, icon_color),
                AudioOnlyMode::MicrophoneAndSystem => {
                    self.draw_mic_icon(cx - 10.0, icon_cy, icon_color);
                    self.draw_speaker_icon(cx + 11.0, icon_cy, icon_color);
                }
                AudioOnlyMode::System => self.draw_speaker_icon(cx, icon_cy, icon_color),
            }

            let title_r = RectF::new(card.rect.left + 14.0, card.rect.top + 122.0, card.rect.right - 14.0, card.rect.top + 152.0);
            self.draw_text(title, &self.fonts.audio_title, title_r, TEXT_PRIMARY);

            self.stroke_round(card.rect, 12.0, if selected { 2.5 } else { 1.0 }, border);
            if focused {
                self.draw_focus_ring(card.rect, 2.0, 13.5);
            }
        }
    }

    unsafe fn draw_mic_icon(&self, cx: f32, cy: f32, color: D2D1_COLOR_F) {
        unsafe {
            self.set_color(color);
            let capsule = RectF::xywh(cx - 4.0, cy - 11.0, 8.0, 13.0);
            self.ctx.DrawRoundedRectangle(&rounded(capsule, 4.0), &self.brush, 1.8, None);
            let arc = RectF::xywh(cx - 7.5, cy - 4.0, 15.0, 10.0);
            self.ctx.DrawLine(
                pt(arc.left, cy + 1.0),
                pt(arc.left, cy + 5.0),
                &self.brush,
                1.6,
                None,
            );
            self.ctx.DrawLine(
                pt(arc.right, cy + 1.0),
                pt(arc.right, cy + 5.0),
                &self.brush,
                1.6,
                None,
            );
            self.ctx.DrawLine(
                pt(arc.left, cy + 5.0),
                pt(arc.right, cy + 5.0),
                &self.brush,
                1.6,
                None,
            );
            self.ctx.DrawLine(
                pt(cx, cy + 5.0),
                pt(cx, cy + 10.0),
                &self.brush,
                1.8,
                None,
            );
            self.ctx.DrawLine(
                pt(cx - 4.5, cy + 10.0),
                pt(cx + 4.5, cy + 10.0),
                &self.brush,
                1.8,
                None,
            );
        }
    }

    unsafe fn draw_speaker_icon(&self, cx: f32, cy: f32, color: D2D1_COLOR_F) {
        unsafe {
            self.set_color(color);
            let body = RectF::xywh(cx - 8.5, cy - 4.0, 5.5, 8.0);
            self.ctx.DrawRoundedRectangle(&rounded(body, 1.2), &self.brush, 1.6, None);
            self.ctx.DrawLine(
                pt(cx - 3.0, cy - 4.0),
                pt(cx + 2.5, cy - 9.0),
                &self.brush,
                1.7,
                None,
            );
            self.ctx.DrawLine(
                pt(cx - 3.0, cy + 4.0),
                pt(cx + 2.5, cy + 9.0),
                &self.brush,
                1.7,
                None,
            );
            self.ctx.DrawLine(
                pt(cx + 2.5, cy - 9.0),
                pt(cx + 2.5, cy + 9.0),
                &self.brush,
                1.7,
                None,
            );
            // Sound wave ticks.
            self.ctx.DrawLine(
                pt(cx + 6.0, cy - 4.0),
                pt(cx + 6.0, cy + 4.0),
                &self.brush,
                1.7,
                None,
            );
            self.ctx.DrawLine(
                pt(cx + 9.0, cy - 7.0),
                pt(cx + 9.0, cy + 7.0),
                &self.brush,
                1.7,
                None,
            );
        }
    }

    unsafe fn draw_checkmark(&self, cx: f32, cy: f32, r: f32, color: D2D1_COLOR_F, stroke: f32) {
        unsafe {
            self.set_color(color);
            self.ctx.DrawLine(
                pt(cx - r, cy + 0.5),
                pt(cx - r * 0.2, cy + r * 0.75),
                &self.brush,
                stroke,
                None,
            );
            self.ctx.DrawLine(
                pt(cx - r * 0.2, cy + r * 0.75),
                pt(cx + r * 1.05, cy - r * 0.75),
                &self.brush,
                stroke,
                None,
            );
        }
    }

    unsafe fn draw_option_icon(&self, control: OptionControl, rect: RectF, color: D2D1_COLOR_F) {
        let x = rect.left + rect.width() * 0.5;
        let y = rect.top + rect.height() * 0.5;
        unsafe {
            self.set_color(color);
            let line = |x1, y1, x2, y2| {
                self.ctx.DrawLine(pt(x + x1, y + y1), pt(x + x2, y + y2), &self.brush, 1.5, None);
            };
            match control {
                OptionControl::Microphone => self.draw_mic_icon(x, y, color),
                OptionControl::ApplicationAudio | OptionControl::SystemAudio => {
                    let display = RectF::xywh(x - 10.0, y - 9.0, 20.0, 15.0);
                    self.stroke_round(display, 2.0, 1.5, color);
                    if control == OptionControl::ApplicationAudio {
                        line(-9.0, -5.0, 9.0, -5.0);
                    } else {
                        line(0.0, 6.0, 0.0, 10.0);
                        line(-5.0, 10.0, 5.0, 10.0);
                    }
                    line(-4.0, 0.0, -1.0, 0.0);
                    line(-1.0, 0.0, 2.0, -2.0);
                    line(2.0, -2.0, 2.0, 4.0);
                    line(2.0, 4.0, -1.0, 2.0);
                    line(-1.0, 2.0, -4.0, 2.0);
                    line(-4.0, 2.0, -4.0, 0.0);
                    line(5.0, -1.0, 5.0, 3.0);
                }
                OptionControl::Camera => {
                    self.stroke_round(RectF::xywh(x - 10.0, y - 7.0, 14.0, 14.0), 2.5, 1.5, color);
                    line(4.0, -2.0, 10.0, -6.0);
                    line(10.0, -6.0, 10.0, 6.0);
                    line(10.0, 6.0, 4.0, 2.0);
                }
                OptionControl::SaveTranscript => {
                    self.stroke_round(RectF::xywh(x - 8.0, y - 10.0, 16.0, 20.0), 2.0, 1.5, color);
                    for dy in [-4.0, 0.0, 4.0] {
                        line(-4.0, dy, 4.0, dy);
                    }
                }
            }
        }
    }

    unsafe fn draw_footer(&self, sources: &[Source], state: &SetupUiState, layout: &SetupLayout) {
        unsafe {
            self.fill_rect(layout.footer_rect, BG_CHROME);
            self.fill_rect(RectF::xywh(0.0, layout.footer_rect.top, layout.width, 1.0), BORDER);
            for button in &layout.option_buttons {
                let target = HitTarget::Option(button.control);
                let hovered = state.hover == Some(target);
                let pressed = hovered && state.pressed == Some(target);
                let bg = if pressed { BG_WELL } else if button.checked { BG_SELECTED }
                    else if hovered { BG_HOVER } else { BG_PILL };
                let border = if button.checked || hovered { BORDER_CARD_HOVER } else { BORDER };
                let color = if button.checked { ACCENT } else { TEXT_SECONDARY };
                self.fill_round(button.rect, 8.0, bg);
                self.stroke_round(button.rect, 8.0, 1.0, border);
                self.draw_option_icon(button.control, button.rect, color);
                if state.focus == FocusTarget::Option(button.control) {
                    self.draw_focus_ring(button.rect, 1.5, 9.5);
                }
            }

            let cancel_hover = state.hover == Some(HitTarget::Cancel);
            self.fill_round(
                layout.cancel_rect,
                8.0,
                if cancel_hover { BG_HOVER } else { BG_PILL },
            );
            self.stroke_round(layout.cancel_rect, 8.0, 1.0, BORDER);
            self.draw_text("Cancel", &self.fonts.button, layout.cancel_rect, TEXT_PRIMARY);
            if state.focus == FocusTarget::Cancel {
                self.draw_focus_ring(layout.cancel_rect, 2.0, 9.5);
            }

            let can_start = state.selected_source(sources).is_some();
            let start_hover = can_start && state.hover == Some(HitTarget::Start);
            let start_pressed = can_start && state.pressed == Some(HitTarget::Start);
            let start_bg = if !can_start {
                BG_PILL
            } else if start_pressed {
                BG_START_PRESSED
            } else if start_hover {
                BG_START_HOVER
            } else {
                BG_START
            };
            self.fill_round(layout.start_rect, 8.0, start_bg);
            let ink = if can_start { rgb(0xFF, 0x5C, 0x5C) } else { TEXT_DISABLED };
            let center = pt(
                layout.start_rect.left + 18.0,
                layout.start_rect.top + layout.start_rect.height() * 0.5,
            );
            // Cut both rings out with the current button fill, including hover and press.
            for (radius, color) in [(9.0, ink), (7.5, start_bg), (6.0, ink), (5.0, start_bg), (3.5, ink)] {
                self.set_color(color);
                self.ctx.FillEllipse(
                    &D2D1_ELLIPSE { point: center, radiusX: radius, radiusY: radius },
                    &self.brush,
                );
            }
            let start_label = RectF::new(
                layout.start_rect.left + 30.0,
                layout.start_rect.top,
                layout.start_rect.right - 8.0,
                layout.start_rect.bottom,
            );
            self.draw_text(
                "Start Recording",
                &self.fonts.button,
                start_label,
                if can_start { TEXT_PRIMARY } else { TEXT_DISABLED },
            );
            if state.focus == FocusTarget::Start {
                self.draw_focus_ring(layout.start_rect, 2.0, 9.5);
            }
        }
    }

    unsafe fn draw_whisper_prompt(
        &self,
        prompt: &WhisperPrompt,
        layout: WhisperPromptLayout,
        state: &SetupUiState,
    ) {
        unsafe {
            self.fill_rect(layout.backdrop_rect, BG_BACKDROP);
            self.fill_round(layout.card_rect, 12.0, BG_CHROME);
            self.stroke_round(layout.card_rect, 12.0, 1.0, BORDER);

            let (title, body, install_label) = match prompt {
                WhisperPrompt::Missing => (
                    "Whisper is not installed",
                    "Transcription requires local Whisper. Choose a model to install, or keep transcription off.",
                    Some("Install Whisper"),
                ),
                WhisperPrompt::Installing { status } => (
                    "Installing Whisper…",
                    status.as_str(),
                    None,
                ),
                WhisperPrompt::Failed { error } => (
                    "Whisper installation failed",
                    error.as_str(),
                    Some("Retry install"),
                ),
            };

            self.draw_text(title, &self.fonts.title, layout.title_rect, TEXT_PRIMARY);
            self.draw_text(body, &self.fonts.prompt_body, layout.body_rect, TEXT_SECONDARY);

            if let Some(models) = layout.models {
                for (model, rect) in models {
                    let label = match model {
                        WhisperModel::Tiny => "Tiny",
                        WhisperModel::Small => "Small",
                        WhisperModel::Turbo => "Turbo (recommended)",
                    };
                    let target = HitTarget::WhisperModel(model);
                    let selected = state.whisper_model == model;
                    let fill = if state.hover == Some(target) && state.pressed == Some(target) {
                        BG_WELL
                    } else if selected {
                        BG_SELECTED
                    } else if state.hover == Some(target) {
                        BG_HOVER
                    } else {
                        BG_PILL
                    };
                    self.fill_round(rect, 8.0, fill);
                    self.stroke_round(rect, 8.0, 1.0, if selected { ACCENT } else { BORDER });
                    self.draw_text(label, &self.fonts.button, rect, TEXT_PRIMARY);
                    if state.focus == FocusTarget::WhisperModel(model) {
                        self.draw_focus_ring(rect, 2.0, 9.5);
                    }
                }
            }

            let (dismiss_label, dismiss_hit, dismiss_focus) = if install_label.is_some() {
                ("Keep transcription off", HitTarget::WhisperKeepOff, FocusTarget::WhisperKeepOff)
            } else {
                ("Cancel download", HitTarget::WhisperCancelDownload, FocusTarget::WhisperCancelDownload)
            };
            let dismiss_hover = state.hover == Some(dismiss_hit);
            let dismiss_bg = if dismiss_hover && state.pressed == Some(dismiss_hit) {
                BG_WELL
            } else if dismiss_hover {
                BG_HOVER
            } else {
                BG_PILL
            };
            self.fill_round(layout.dismiss_rect, 8.0, dismiss_bg);
            self.stroke_round(layout.dismiss_rect, 8.0, 1.0, BORDER);
            self.draw_text(dismiss_label, &self.fonts.button, layout.dismiss_rect, TEXT_PRIMARY);
            if state.focus == dismiss_focus {
                self.draw_focus_ring(layout.dismiss_rect, 2.0, 9.5);
            }

            if let (Some(install_rect), Some(label)) = (layout.install_rect, install_label) {
                let install_hover = state.hover == Some(HitTarget::WhisperInstall);
                let install_pressed = install_hover && state.pressed == Some(HitTarget::WhisperInstall);
                let install_bg = if install_pressed {
                    BG_START_PRESSED
                } else if install_hover {
                    BG_START_HOVER
                } else {
                    BG_START
                };
                self.fill_round(install_rect, 8.0, install_bg);
                self.draw_text(label, &self.fonts.button, install_rect, TEXT_PRIMARY);
                if state.focus == FocusTarget::WhisperInstall {
                    self.draw_focus_ring(install_rect, 2.0, 9.5);
                }
            }
        }
    }
}

/// Card status worth showing: why a source cannot be previewed, never loading.
fn preview_status_label(preview: Option<&CardPreview>) -> Option<&'static str> {
    match preview {
        Some(CardPreview::Status(PreviewStatus::Minimized)) => Some("Minimized"),
        Some(CardPreview::Status(PreviewStatus::Unavailable)) => Some("Preview unavailable"),
        _ => None,
    }
}

fn card_labels(source: &Source) -> (String, String) {
    match &source.kind {
        SourceKind::Monitor { primary } => {
            let name = shown(&source.name, false);
            let res = format!("{} × {}", source.bounds.width, source.bounds.height);
            let sub = if *primary { format!("{res}  ·  Primary display") } else { res };
            (name, sub)
        }
        SourceKind::Window { process_name, .. } => {
            let title = shown(&source.name, false);
            let app = process_name
                .as_deref()
                .map(|p| shown(p, false))
                .unwrap_or_else(|| "Application window".into());
            (title, app)
        }
        SourceKind::AudioOnly { mode } => (mode.name().to_owned(), String::new()),
    }
}

impl TextFormats {
    unsafe fn new(dwrite: &IDWriteFactory) -> Result<Self> {
        let make = |weight, size, h_align, v_align, wrap: bool| -> Result<IDWriteTextFormat> {
            unsafe {
                let fmt = dwrite.CreateTextFormat(
                    w!("Segoe UI"),
                    None,
                    weight,
                    DWRITE_FONT_STYLE_NORMAL,
                    DWRITE_FONT_STRETCH_NORMAL,
                    size,
                    w!("en-US"),
                )?;
                fmt.SetTextAlignment(h_align)?;
                fmt.SetParagraphAlignment(v_align)?;
                fmt.SetWordWrapping(if wrap {
                    DWRITE_WORD_WRAPPING_WRAP
                } else {
                    DWRITE_WORD_WRAPPING_NO_WRAP
                })?;
                if !wrap {
                    let ellipsis = dwrite.CreateEllipsisTrimmingSign(&fmt)?;
                    let trim = DWRITE_TRIMMING {
                        granularity: DWRITE_TRIMMING_GRANULARITY_CHARACTER,
                        delimiter: 0,
                        delimiterCount: 0,
                    };
                    fmt.SetTrimming(&trim, &ellipsis)?;
                }
                Ok(fmt)
            }
        };
        Ok(Self {
            title: make(DWRITE_FONT_WEIGHT_SEMI_BOLD, 18.0, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, false)?,
            tab: make(DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.5, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, false)?,
            card_title: make(DWRITE_FONT_WEIGHT_SEMI_BOLD, 13.0, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, false)?,
            card_sub: make(DWRITE_FONT_WEIGHT_REGULAR, 11.5, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, false)?,
            badge: make(DWRITE_FONT_WEIGHT_BOLD, 10.5, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, false)?,
            button: make(DWRITE_FONT_WEIGHT_SEMI_BOLD, 12.5, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, false)?,
            center_muted: make(DWRITE_FONT_WEIGHT_MEDIUM, 14.0, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, true)?,
            audio_title: make(DWRITE_FONT_WEIGHT_SEMI_BOLD, 15.0, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, false)?,
            prompt_body: make(DWRITE_FONT_WEIGHT_REGULAR, 13.0, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_NEAR, true)?,
        })
    }
}

/// Best-effort 32x32 premultiplied BGRA application icon extraction.
fn extract_window_icon_bgra(hwnd: HWND, process_id: u32) -> Option<Vec<u8>> {
    // SAFETY: Win32 icon lookups with PID recheck and short SendMessageTimeoutW; owned HICONs are destroyed.
    unsafe {
        let mut actual_pid = 0;
        if GetWindowThreadProcessId(hwnd, Some(&mut actual_pid)) == 0 || actual_pid != process_id {
            return None;
        }
        let mut owned_icon: Option<HICON> = None;
        let mut icon = HICON::default();

        for kind in [ICON_BIG, ICON_SMALL2] {
            let mut result = 0usize;
            if SendMessageTimeoutW(
                hwnd,
                WM_GETICON,
                WPARAM(kind as usize),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                40,
                Some(&mut result),
            )
            .0 != 0
                && result != 0
            {
                icon = HICON(result as *mut _);
                break;
            }
        }
        if icon.is_invalid() {
            let class_icon = GetClassLongPtrW(hwnd, GCLP_HICON);
            if class_icon != 0 {
                icon = HICON(class_icon as *mut _);
            } else {
                let small_icon = GetClassLongPtrW(hwnd, GCLP_HICONSM);
                if small_icon != 0 {
                    icon = HICON(small_icon as *mut _);
                }
            }
        }
        if icon.is_invalid()
            && let Some(shell_icon) = process_shell_icon(process_id)
        {
            icon = shell_icon;
            owned_icon = Some(shell_icon);
        }

        if icon.is_invalid() {
            return None;
        }
        let bgra = rasterize_hicon(icon, 32, 32);
        if let Some(h) = owned_icon {
            let _ = DestroyIcon(h);
        }
        bgra
    }
}

unsafe fn process_shell_icon(process_id: u32) -> Option<HICON> {
    if process_id == 0 {
        return None;
    }
    unsafe {
        let proc_handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id).ok()?;
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            proc_handle,
            PROCESS_NAME_FORMAT(0),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = windows::Win32::Foundation::CloseHandle(proc_handle);
        if !ok || len == 0 {
            return None;
        }
        let mut sfi = SHFILEINFOW::default();
        let found = SHGetFileInfoW(
            PCWSTR(buf.as_ptr()),
            FILE_FLAGS_AND_ATTRIBUTES(0),
            Some(&mut sfi),
            size_of::<SHFILEINFOW>() as u32,
            SHGFI_ICON | SHGFI_LARGEICON,
        );
        (found != 0 && !sfi.hIcon.is_invalid()).then_some(sfi.hIcon)
    }
}

unsafe fn rasterize_hicon(icon: HICON, w: i32, h: i32) -> Option<Vec<u8>> {
    unsafe {
        let dc = CreateCompatibleDC(None);
        if dc.is_invalid() {
            return None;
        }
        let info = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: w,
                biHeight: -h,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits = std::ptr::null_mut();
        let Ok(dib) = CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0) else {
            let _ = DeleteDC(dc);
            return None;
        };
        if bits.is_null() {
            let _ = DeleteObject(dib.into());
            let _ = DeleteDC(dc);
            return None;
        }
        let prev = SelectObject(dc, dib.into());
        let byte_len = (w as usize) * (h as usize) * 4;
        std::ptr::write_bytes(bits.cast::<u8>(), 0, byte_len);
        let drawn = DrawIconEx(dc, 0, 0, icon, w, h, 0, None, DI_NORMAL).is_ok();
        let mut out = if drawn {
            std::slice::from_raw_parts(bits.cast::<u8>(), byte_len).to_vec()
        } else {
            Vec::new()
        };
        SelectObject(dc, prev);
        let _ = DeleteObject(dib.into());
        let _ = DeleteDC(dc);
        if out.is_empty() {
            return None;
        }
        // Premultiply straight alpha for Direct2D `D2D1_ALPHA_MODE_PREMULTIPLIED`.
        let any_alpha = out.chunks_exact(4).any(|px| px[3] != 0);
        if any_alpha {
            for px in out.chunks_exact_mut(4) {
                let a = u16::from(px[3]);
                px[0] = ((u16::from(px[0]) * a + 127) / 255) as u8;
                px[1] = ((u16::from(px[1]) * a + 127) / 255) as u8;
                px[2] = ((u16::from(px[2]) * a + 127) / 255) as u8;
            }
        } else {
            // Legacy 1-bit-mask icons leave alpha at 0; mark drawn non-black pixels opaque.
            for px in out.chunks_exact_mut(4) {
                if px[0] != 0 || px[1] != 0 || px[2] != 0 {
                    px[3] = 255;
                }
            }
        }
        Some(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn source_cards_label_only_states_that_matter_for_choosing() {
        assert_eq!(preview_status_label(None), None);
        assert_eq!(preview_status_label(Some(&CardPreview::Status(PreviewStatus::Pending))), None);
        assert_eq!(preview_status_label(Some(&CardPreview::Status(PreviewStatus::Minimized))), Some("Minimized"));
        assert_eq!(
            preview_status_label(Some(&CardPreview::Status(PreviewStatus::Unavailable))),
            Some("Preview unavailable"),
        );
    }
}
