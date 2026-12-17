//! Hardware-accelerated Direct2D + DirectWrite + DXGI flip-model renderer for
//! the Discord-style capture source picker (`win::setup`).

use std::collections::HashMap;
use std::mem::{ManuallyDrop, size_of};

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
        DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_TRIMMING, DWRITE_TRIMMING_GRANULARITY_CHARACTER,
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

use crate::control::shown;
use crate::remote_setup::VideoQuality;
use crate::setup_ui::{
    CardLayout, FocusTarget, HitTarget, RectF, SetupLayout, SetupTab, SetupUiState,
};
use crate::sources::{AudioOnlyMode, Source, SourceKind};

use super::preview::{CardPreview, PreviewPool, PreviewStatus, Thumbnail, fit};

// Discord-inspired dark palette (Onyx / Charcoal / Blurple).
const BG_CHROME: D2D1_COLOR_F = rgb(0x1E, 0x1F, 0x22);
const BG_BODY: D2D1_COLOR_F = rgb(0x2B, 0x2D, 0x31);
const BG_ACTION_BAR: D2D1_COLOR_F = rgb(0x18, 0x19, 0x1C);
const BG_CARD: D2D1_COLOR_F = rgb(0x23, 0x24, 0x28);
const BG_CARD_HOVER: D2D1_COLOR_F = rgb(0x2C, 0x2E, 0x36);
const BG_CARD_SELECTED: D2D1_COLOR_F = rgb(0x2C, 0x2F, 0x42);
const BG_WELL: D2D1_COLOR_F = rgb(0x11, 0x12, 0x14);
const BG_WELL_EMPTY: D2D1_COLOR_F = rgb(0x18, 0x19, 0x1E);
const BG_PILL: D2D1_COLOR_F = rgb(0x31, 0x33, 0x38);
const BG_PILL_HOVER: D2D1_COLOR_F = rgb(0x3B, 0x3D, 0x45);
const BG_CHIP_ON: D2D1_COLOR_F = rgba(0x58, 0x65, 0xF2, 0.20);
const BG_CHIP_ON_HOVER: D2D1_COLOR_F = rgba(0x58, 0x65, 0xF2, 0.28);
const BG_GREEN_SOFT: D2D1_COLOR_F = rgba(0x23, 0xA5, 0x5A, 0.16);
const BG_GLASS: D2D1_COLOR_F = rgba(0x11, 0x12, 0x14, 0.78);
const BG_BLURPLE_SOFT: D2D1_COLOR_F = rgba(0x58, 0x65, 0xF2, 0.24);
const BG_BLURPLE_GLASS: D2D1_COLOR_F = rgba(0x58, 0x65, 0xF2, 0.88);
const BORDER_SUBTLE: D2D1_COLOR_F = rgb(0x38, 0x3A, 0x40);
const BORDER_CARD: D2D1_COLOR_F = rgb(0x3A, 0x3D, 0x45);
const BORDER_CARD_HOVER: D2D1_COLOR_F = rgba(0x58, 0x65, 0xF2, 0.58);
const BORDER_BUTTON: D2D1_COLOR_F = rgb(0x4E, 0x50, 0x58);
const ACCENT: D2D1_COLOR_F = rgb(0x58, 0x65, 0xF2);
const ACCENT_HOVER: D2D1_COLOR_F = rgb(0x47, 0x52, 0xC4);
const ACCENT_ACTIVE: D2D1_COLOR_F = rgb(0x3C, 0x45, 0xA5);
const ACCENT_DISABLED: D2D1_COLOR_F = rgb(0x3A, 0x3D, 0x4A);
const ACCENT_TEXT_SOFT: D2D1_COLOR_F = rgb(0xDE, 0xE0, 0xFC);
const GREEN: D2D1_COLOR_F = rgb(0x23, 0xA5, 0x5A);
const GREEN_TEXT: D2D1_COLOR_F = rgb(0x7D, 0xE2, 0xA4);
const TEXT_PRIMARY: D2D1_COLOR_F = rgb(0xF2, 0xF3, 0xF5);
const TEXT_SECONDARY: D2D1_COLOR_F = rgb(0xB5, 0xBA, 0xC1);
const TEXT_MUTED: D2D1_COLOR_F = rgb(0x80, 0x84, 0x8E);
const TEXT_DISABLED: D2D1_COLOR_F = rgb(0x6D, 0x6F, 0x78);
const WHITE: D2D1_COLOR_F = rgb(0xFF, 0xFF, 0xFF);
const SCROLL_TRACK: D2D1_COLOR_F = rgba(0xFF, 0xFF, 0xFF, 0.04);
const SCROLL_THUMB: D2D1_COLOR_F = rgb(0x4E, 0x50, 0x58);
const SCROLL_THUMB_HOVER: D2D1_COLOR_F = rgb(0x6D, 0x6F, 0x78);
const FOCUS_RING: D2D1_COLOR_F = rgb(0x94, 0x9C, 0xF7);

const fn rgb(r: u8, g: u8, b: u8) -> D2D1_COLOR_F {
    rgba(r, g, b, 1.0)
}

const fn rgba(r: u8, g: u8, b: u8, a: f32) -> D2D1_COLOR_F {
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
    chip: IDWriteTextFormat,
    badge: IDWriteTextFormat,
    button: IDWriteTextFormat,
    label_right: IDWriteTextFormat,
    center_muted: IDWriteTextFormat,
    audio_title: IDWriteTextFormat,
    audio_sub: IDWriteTextFormat,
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
        client: &str,
        sources: &[Source],
        state: &SetupUiState,
        layout: &SetupLayout,
        previews: &PreviewPool,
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

        // SAFETY: BeginDraw/EndDraw paired on the bound backbuffer bitmap.
        unsafe {
            self.ctx.BeginDraw();
            self.ctx.Clear(Some(&BG_BODY));

            self.draw_header(client, layout);
            self.draw_tabs(state, layout);
            self.draw_viewport(sources, state, layout, previews, &live_bitmaps);
            self.draw_footer(sources, state, layout);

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

    unsafe fn draw_header(&self, client: &str, layout: &SetupLayout) {
        unsafe {
            self.fill_rect(layout.header_rect, BG_CHROME);
            let title_rect = RectF::xywh(24.0, 12.0, 212.0, 32.0);
            self.draw_text("Choose what to record", &self.fonts.title, title_rect, TEXT_PRIMARY);

            // Requester pill next to title.
            let requester = format!("via {}", shown(client, false));
            let pill_w = (requester.chars().count() as f32 * 6.8 + 22.0).clamp(64.0, 180.0);
            let pill_rect = RectF::xywh(240.0, 18.0, pill_w, 22.0);
            self.fill_round(pill_rect, 11.0, BG_PILL);
            self.draw_text(&requester, &self.fonts.badge, pill_rect, TEXT_SECONDARY);

            // Right-aligned privacy badge.
            let badge_w = 136.0;
            let badge_rect = RectF::xywh(layout.width - 24.0 - badge_w, 17.0, badge_w, 24.0);
            self.fill_round(badge_rect, 12.0, BG_GREEN_SOFT);
            self.set_color(GREEN);
            self.ctx.FillEllipse(
                &D2D1_ELLIPSE {
                    point: pt(badge_rect.left + 13.0, badge_rect.top + 12.0),
                    radiusX: 3.5,
                    radiusY: 3.5,
                },
                &self.brush,
            );
            let label_rect = RectF::new(badge_rect.left + 22.0, badge_rect.top, badge_rect.right - 8.0, badge_rect.bottom);
            self.draw_text("Local preview only", &self.fonts.badge, label_rect, GREEN_TEXT);
        }
    }

    unsafe fn draw_tabs(&self, state: &SetupUiState, layout: &SetupLayout) {
        unsafe {
            self.fill_rect(layout.tab_bar_rect, BG_CHROME);
            // Bottom hairline divider across tab bar.
            self.fill_rect(
                RectF::xywh(0.0, layout.tab_bar_rect.bottom - 1.0, layout.width, 1.0),
                BORDER_SUBTLE,
            );

            for &(tab, rect, count) in &layout.tabs {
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

                let text_color = if active {
                    TEXT_PRIMARY
                } else if hovered {
                    rgb(0xDB, 0xDE, 0xE1)
                } else {
                    TEXT_SECONDARY
                };

                // Crisp vector icon inside the tab.
                let icon_cx = rect.left + 18.0;
                let icon_cy = rect.top + (rect.height() - 4.0) * 0.5;
                self.draw_tab_icon(tab, icon_cx, icon_cy, if active { ACCENT } else { text_color });

                // Tab label.
                let label_rect = RectF::new(rect.left + 32.0, rect.top, rect.right - 34.0, rect.bottom - 4.0);
                self.draw_text(tab.label(), &self.fonts.tab, label_rect, text_color);

                // Count pill badge.
                let count_str = count.to_string();
                let count_w = if count >= 10 { 26.0 } else { 22.0 };
                let count_rect = RectF::xywh(rect.right - count_w - 8.0, icon_cy - 9.0, count_w, 18.0);
                self.fill_round(count_rect, 9.0, if active { BG_BLURPLE_SOFT } else { BG_PILL });
                self.draw_text(
                    &count_str,
                    &self.fonts.badge,
                    count_rect,
                    if active { ACCENT_TEXT_SOFT } else { TEXT_MUTED },
                );

                // Discord Blurple bottom indicator on active tab.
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
                self.draw_text(empty_msg, &self.fonts.center_muted, layout.viewport_rect, TEXT_MUTED);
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
                self.fill_round(thumb, 4.0, if active { SCROLL_THUMB_HOVER } else { SCROLL_THUMB });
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
    ) {
        let bg = if selected {
            BG_CARD_SELECTED
        } else if hovered {
            BG_CARD_HOVER
        } else {
            BG_CARD
        };
        let border = if selected {
            ACCENT
        } else if hovered {
            BORDER_CARD_HOVER
        } else {
            BORDER_CARD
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
            let has_live_image = bitmap.is_some();
            self.fill_round(well, 7.0, if has_live_image { BG_WELL } else { BG_WELL_EMPTY });

            if let Some(bmp) = bitmap {
                let bmp_size = bmp.GetPixelSize();
                let (fit_w, fit_h) = fit(
                    bmp_size.width as i32,
                    bmp_size.height as i32,
                    well.width().round() as i32,
                    well.height().round() as i32,
                );
                let dst = RectF::xywh(
                    well.left + (well.width() - fit_w as f32) * 0.5,
                    well.top + (well.height() - fit_h as f32) * 0.5,
                    fit_w as f32,
                    fit_h as f32,
                );
                // Clip live thumbnail cleanly to rounded well corners via a geometry mask.
                if let Ok(geom) = self.d2d_factory.CreateRoundedRectangleGeometry(&rounded(well, 7.0)) {
                    let params = D2D1_LAYER_PARAMETERS1 {
                        contentBounds: d2d_rect(well),
                        geometricMask: ManuallyDrop::new(Some(geom.into())),
                        maskAntialiasMode: D2D1_ANTIALIAS_MODE_PER_PRIMITIVE,
                        maskTransform: Matrix3x2::identity(),
                        opacity: 1.0,
                        opacityBrush: ManuallyDrop::new(None),
                        layerOptions: D2D1_LAYER_OPTIONS1_NONE,
                    };
                    self.ctx.PushLayer(&params, None);
                    self.ctx.DrawBitmap(
                        bmp,
                        Some(&d2d_rect(dst)),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                    self.ctx.PopLayer();
                    // Release ManuallyDrop mask cleanly.
                    drop(ManuallyDrop::into_inner(params.geometricMask));
                } else {
                    self.ctx.DrawBitmap(
                        bmp,
                        Some(&d2d_rect(dst)),
                        1.0,
                        D2D1_INTERPOLATION_MODE_LINEAR,
                        None,
                        None,
                    );
                }
            } else {
                // Clean placeholder with app/monitor icon + subtle status pill.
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

                let status_text = match preview {
                    Some(CardPreview::Status(PreviewStatus::Minimized)) => "Minimized",
                    Some(CardPreview::Status(PreviewStatus::Unavailable)) => "Preview unavailable",
                    _ => "Loading preview...",
                };
                let pill_w = (status_text.chars().count() as f32 * 6.4 + 20.0).clamp(80.0, well.width() - 20.0);
                let pill = RectF::xywh(cx - pill_w * 0.5, cy + 26.0, pill_w, 20.0);
                self.fill_round(pill, 10.0, BG_PILL);
                self.draw_text(status_text, &self.fonts.badge, pill, TEXT_SECONDARY);
            }

            // Top-left floating glass badges inside the preview well.
            let mut badge_x = well.left + 8.0;
            let badge_y = well.top + 8.0;
            if matches!(source.kind, SourceKind::Monitor { primary: true }) {
                let p_rect = RectF::xywh(badge_x, badge_y, 62.0, 20.0);
                self.fill_round(p_rect, 6.0, BG_BLURPLE_GLASS);
                self.draw_text("PRIMARY", &self.fonts.badge, p_rect, WHITE);
                badge_x += 68.0;
            }
            if has_live_image {
                let live_rect = RectF::xywh(badge_x, badge_y, 48.0, 20.0);
                self.fill_round(live_rect, 6.0, BG_GLASS);
                self.set_color(GREEN);
                self.ctx.FillEllipse(
                    &D2D1_ELLIPSE {
                        point: pt(live_rect.left + 10.0, live_rect.top + 10.0),
                        radiusX: 3.0,
                        radiusY: 3.0,
                    },
                    &self.brush,
                );
                let l_txt = RectF::new(live_rect.left + 16.0, live_rect.top, live_rect.right - 4.0, live_rect.bottom);
                self.draw_text("LIVE", &self.fonts.badge, l_txt, TEXT_PRIMARY);
            }

            // Top-right selection checkmark circle.
            if selected {
                let check_cx = well.right - 16.0;
                let check_cy = well.top + 16.0;
                self.set_color(ACCENT);
                self.ctx.FillEllipse(
                    &D2D1_ELLIPSE { point: pt(check_cx, check_cy), radiusX: 11.0, radiusY: 11.0 },
                    &self.brush,
                );
                self.draw_checkmark(check_cx, check_cy, 4.5, WHITE, 2.0);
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
                    if selected { ACCENT_TEXT_SOFT } else { TEXT_SECONDARY },
                );
            }

            let text_left = icon_box.right + 10.0;
            let text_right = meta.right - 10.0;
            let (primary_text, secondary_text) = card_labels(source);
            let title_r = RectF::new(text_left, meta.top + 9.0, text_right, meta.top + 29.0);
            let sub_r = RectF::new(text_left, meta.top + 29.0, text_right, meta.bottom - 6.0);
            self.draw_text(&primary_text, &self.fonts.card_title, title_r, TEXT_PRIMARY);
            self.draw_text(&secondary_text, &self.fonts.card_sub, sub_r, TEXT_SECONDARY);

            // Outer card border + optional keyboard focus ring.
            let border_w = if selected { 2.5 } else { 1.0 };
            self.stroke_round(card.rect, 11.0, border_w, border);
            if focused {
                let ring = RectF::new(card.rect.left - 2.0, card.rect.top - 2.0, card.rect.right + 2.0, card.rect.bottom + 2.0);
                self.stroke_round(ring, 12.5, 1.5, FOCUS_RING);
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
        let (title, subtitle) = match mode {
            AudioOnlyMode::Microphone => ("Microphone", "Record your voice only\nNo screen or desktop audio"),
            AudioOnlyMode::MicrophoneAndSystem => ("Microphone + System", "Record your voice together\nwith everything playing on PC"),
            AudioOnlyMode::System => ("System Audio", "Record desktop & app audio\nwithout your microphone"),
        };
        let bg = if selected {
            BG_CARD_SELECTED
        } else if hovered {
            BG_CARD_HOVER
        } else {
            BG_CARD
        };
        let border = if selected {
            ACCENT
        } else if hovered {
            BORDER_CARD_HOVER
        } else {
            BORDER_CARD
        };

        unsafe {
            self.fill_round(card.rect, 12.0, bg);

            if selected {
                let check_cx = card.rect.right - 20.0;
                let check_cy = card.rect.top + 20.0;
                self.set_color(ACCENT);
                self.ctx.FillEllipse(
                    &D2D1_ELLIPSE { point: pt(check_cx, check_cy), radiusX: 11.0, radiusY: 11.0 },
                    &self.brush,
                );
                self.draw_checkmark(check_cx, check_cy, 4.5, WHITE, 2.0);
            }

            let cx = card.rect.left + card.rect.width() * 0.5;
            let icon_cy = card.rect.top + 64.0;
            self.set_color(if selected { BG_BLURPLE_SOFT } else { BG_PILL });
            self.ctx.FillEllipse(
                &D2D1_ELLIPSE { point: pt(cx, icon_cy), radiusX: 30.0, radiusY: 30.0 },
                &self.brush,
            );
            let icon_color = if selected { ACCENT_TEXT_SOFT } else { TEXT_PRIMARY };
            match mode {
                AudioOnlyMode::Microphone => self.draw_mic_icon(cx, icon_cy, icon_color),
                AudioOnlyMode::MicrophoneAndSystem => {
                    self.draw_mic_icon(cx - 10.0, icon_cy, icon_color);
                    self.draw_speaker_icon(cx + 11.0, icon_cy, icon_color);
                }
                AudioOnlyMode::System => self.draw_speaker_icon(cx, icon_cy, icon_color),
            }

            let title_r = RectF::new(card.rect.left + 14.0, card.rect.top + 108.0, card.rect.right - 14.0, card.rect.top + 134.0);
            let sub_r = RectF::new(card.rect.left + 16.0, card.rect.top + 138.0, card.rect.right - 16.0, card.rect.bottom - 14.0);
            self.draw_text(title, &self.fonts.audio_title, title_r, TEXT_PRIMARY);
            self.draw_text(subtitle, &self.fonts.audio_sub, sub_r, TEXT_SECONDARY);

            self.stroke_round(card.rect, 12.0, if selected { 2.5 } else { 1.0 }, border);
            if focused {
                let ring = RectF::new(card.rect.left - 2.0, card.rect.top - 2.0, card.rect.right + 2.0, card.rect.bottom + 2.0);
                self.stroke_round(ring, 13.5, 1.5, FOCUS_RING);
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

    unsafe fn draw_footer(&self, sources: &[Source], state: &SetupUiState, layout: &SetupLayout) {
        unsafe {
            self.fill_rect(layout.options_band, BG_CHROME);
            self.fill_rect(
                RectF::xywh(0.0, layout.options_band.top, layout.width, 1.0),
                BORDER_SUBTLE,
            );

            // Row 1: Quality segmented control (Screens / Applications) OR audio-only info strip.
            if let (Some(q_label), Some(q_group), Some(pills)) =
                (layout.quality_label_rect, layout.quality_group_rect, layout.quality_pills)
            {
                self.draw_text("Quality", &self.fonts.label_right, q_label, TEXT_SECONDARY);
                self.fill_round(q_group, 8.0, BG_WELL);
                self.stroke_round(q_group, 8.0, 1.0, BORDER_SUBTLE);
                for (quality, rect) in pills {
                    let active = state.quality == quality;
                    let hovered = state.hover == Some(HitTarget::Quality(quality));
                    let focused = state.focus == FocusTarget::Quality(quality);
                    if active {
                        self.fill_round(rect, 6.0, ACCENT);
                    } else if hovered {
                        self.fill_round(rect, 6.0, BG_PILL);
                    }
                    let label = match quality {
                        VideoQuality::Original => "Original",
                        VideoQuality::P1080 => "1080p",
                        VideoQuality::P720 => "720p",
                    };
                    self.draw_text(
                        label,
                        &self.fonts.button,
                        rect,
                        if active { WHITE } else { TEXT_SECONDARY },
                    );
                    if focused {
                        self.stroke_round(rect, 6.0, 1.5, FOCUS_RING);
                    }
                }
            } else {
                // Audio-only mode informative pill strip in Row 1.
                let info_rect = RectF::xywh(24.0, layout.options_band.top + 12.0, 310.0, 32.0);
                self.fill_round(info_rect, 8.0, BG_GREEN_SOFT);
                let tracks_text = match state.selected_source(sources).map(|(_, s)| &s.kind) {
                    Some(SourceKind::AudioOnly { mode: AudioOnlyMode::Microphone }) => {
                        "Audio only  ·  Recording: Microphone"
                    }
                    Some(SourceKind::AudioOnly { mode: AudioOnlyMode::MicrophoneAndSystem }) => {
                        "Audio only  ·  Recording: Microphone + System"
                    }
                    Some(SourceKind::AudioOnly { mode: AudioOnlyMode::System }) => {
                        "Audio only  ·  Recording: System audio"
                    }
                    _ => "Audio-only mode  ·  No video track",
                };
                self.draw_text(
                    tracks_text,
                    &self.fonts.chip,
                    RectF::new(info_rect.left + 12.0, info_rect.top, info_rect.right - 10.0, info_rect.bottom),
                    GREEN_TEXT,
                );
            }

            // Option toggle chips (Row 1 video switches + Row 2 Whisper switches).
            for chip in &layout.option_chips {
                let hovered = state.hover == Some(HitTarget::Option(chip.control));
                let focused = state.focus == FocusTarget::Option(chip.control);
                let bg = if chip.checked {
                    if hovered { BG_CHIP_ON_HOVER } else { BG_CHIP_ON }
                } else if hovered {
                    BG_PILL_HOVER
                } else {
                    BG_PILL
                };
                let border = if chip.checked {
                    ACCENT
                } else if hovered {
                    BORDER_BUTTON
                } else {
                    BORDER_SUBTLE
                };
                self.fill_round(chip.rect, 8.0, bg);
                self.stroke_round(chip.rect, 8.0, 1.0, border);

                // Check indicator circle on left of chip.
                let dot_cx = chip.rect.left + 15.0;
                let dot_cy = chip.rect.top + chip.rect.height() * 0.5;
                if chip.checked {
                    self.set_color(ACCENT);
                    self.ctx.FillEllipse(
                        &D2D1_ELLIPSE { point: pt(dot_cx, dot_cy), radiusX: 7.5, radiusY: 7.5 },
                        &self.brush,
                    );
                    self.draw_checkmark(dot_cx, dot_cy, 3.2, WHITE, 1.6);
                } else {
                    self.set_color(TEXT_MUTED);
                    self.ctx.DrawEllipse(
                        &D2D1_ELLIPSE { point: pt(dot_cx, dot_cy), radiusX: 7.0, radiusY: 7.0 },
                        &self.brush,
                        1.4,
                        None,
                    );
                }

                let text_r = RectF::new(chip.rect.left + 29.0, chip.rect.top, chip.rect.right - 8.0, chip.rect.bottom);
                self.draw_text(
                    chip.control.label(),
                    &self.fonts.chip,
                    text_r,
                    if chip.checked { TEXT_PRIMARY } else { TEXT_SECONDARY },
                );

                if focused {
                    let ring = RectF::new(chip.rect.left - 1.5, chip.rect.top - 1.5, chip.rect.right + 1.5, chip.rect.bottom + 1.5);
                    self.stroke_round(ring, 9.5, 1.5, FOCUS_RING);
                }
            }

            // Bottom action bar.
            self.fill_rect(layout.action_band, BG_ACTION_BAR);
            self.fill_rect(
                RectF::xywh(0.0, layout.action_band.top, layout.width, 1.0),
                BORDER_SUBTLE,
            );

            // Selected source summary on the left of the action bar.
            let summary = match state.selected_source(sources) {
                Some((_, source)) => {
                    let (title, sub) = card_labels(source);
                    if sub.is_empty() {
                        format!("Selected: {title}")
                    } else {
                        format!("Selected: {title}  ·  {sub}")
                    }
                }
                None => "Select a screen, application, or audio source to start".into(),
            };
            let summary_rect = RectF::new(
                24.0,
                layout.action_band.top + 8.0,
                layout.cancel_rect.left - 18.0,
                layout.action_band.bottom - 8.0,
            );
            self.draw_text(&summary, &self.fonts.chip, summary_rect, TEXT_SECONDARY);

            // Cancel button.
            let cancel_hover = state.hover == Some(HitTarget::Cancel);
            self.fill_round(
                layout.cancel_rect,
                8.0,
                if cancel_hover { BG_PILL_HOVER } else { BG_PILL },
            );
            self.stroke_round(layout.cancel_rect, 8.0, 1.0, BORDER_BUTTON);
            self.draw_text("Cancel", &self.fonts.button, layout.cancel_rect, TEXT_PRIMARY);
            if state.focus == FocusTarget::Cancel {
                let ring = RectF::new(
                    layout.cancel_rect.left - 2.0,
                    layout.cancel_rect.top - 2.0,
                    layout.cancel_rect.right + 2.0,
                    layout.cancel_rect.bottom + 2.0,
                );
                self.stroke_round(ring, 9.5, 1.5, FOCUS_RING);
            }

            // Primary Start Recording CTA button.
            let can_start = state.selected_source(sources).is_some();
            let start_hover = can_start && state.hover == Some(HitTarget::Start);
            let start_pressed = can_start && state.pressed == Some(HitTarget::Start);
            let start_bg = if !can_start {
                ACCENT_DISABLED
            } else if start_pressed {
                ACCENT_ACTIVE
            } else if start_hover {
                ACCENT_HOVER
            } else {
                ACCENT
            };
            self.fill_round(layout.start_rect, 8.0, start_bg);
            self.set_color(if can_start { rgb(0xFF, 0x5C, 0x5C) } else { TEXT_DISABLED });
            self.ctx.FillEllipse(
                &D2D1_ELLIPSE {
                    point: pt(
                        layout.start_rect.left + 20.0,
                        layout.start_rect.top + layout.start_rect.height() * 0.5,
                    ),
                    radiusX: 4.5,
                    radiusY: 4.5,
                },
                &self.brush,
            );
            let start_label = RectF::new(
                layout.start_rect.left + 24.0,
                layout.start_rect.top,
                layout.start_rect.right - 8.0,
                layout.start_rect.bottom,
            );
            self.draw_text(
                "Start Recording",
                &self.fonts.button,
                start_label,
                if can_start { WHITE } else { TEXT_DISABLED },
            );
            if state.focus == FocusTarget::Start {
                let ring = RectF::new(
                    layout.start_rect.left - 2.0,
                    layout.start_rect.top - 2.0,
                    layout.start_rect.right + 2.0,
                    layout.start_rect.bottom + 2.0,
                );
                self.stroke_round(ring, 9.5, 1.5, FOCUS_RING);
            }
        }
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
            chip: make(DWRITE_FONT_WEIGHT_MEDIUM, 12.5, DWRITE_TEXT_ALIGNMENT_LEADING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, false)?,
            badge: make(DWRITE_FONT_WEIGHT_BOLD, 10.5, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, false)?,
            button: make(DWRITE_FONT_WEIGHT_SEMI_BOLD, 12.5, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, false)?,
            label_right: make(DWRITE_FONT_WEIGHT_MEDIUM, 12.0, DWRITE_TEXT_ALIGNMENT_TRAILING, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, false)?,
            center_muted: make(DWRITE_FONT_WEIGHT_MEDIUM, 14.0, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, true)?,
            audio_title: make(DWRITE_FONT_WEIGHT_SEMI_BOLD, 15.0, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_CENTER, false)?,
            audio_sub: make(DWRITE_FONT_WEIGHT_REGULAR, 12.0, DWRITE_TEXT_ALIGNMENT_CENTER, DWRITE_PARAGRAPH_ALIGNMENT_NEAR, true)?,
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
        if icon.is_invalid() && process_id != 0 {
            if let Ok(proc_handle) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, process_id) {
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
                if ok && len > 0 {
                    let mut sfi = SHFILEINFOW::default();
                    if SHGetFileInfoW(
                        PCWSTR(buf.as_ptr()),
                        FILE_FLAGS_AND_ATTRIBUTES(0),
                        Some(&mut sfi),
                        size_of::<SHFILEINFOW>() as u32,
                        SHGFI_ICON | SHGFI_LARGEICON,
                    ) != 0
                        && !sfi.hIcon.is_invalid()
                    {
                        icon = sfi.hIcon;
                        owned_icon = Some(sfi.hIcon);
                    }
                }
            }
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
