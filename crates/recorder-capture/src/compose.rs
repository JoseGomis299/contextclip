//! Straight-alpha RGBA overlays composited over BGRA source frames.

use std::{fmt, mem::MaybeUninit, ptr, sync::OnceLock, time::Duration};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct FrameSize {
    pub width: u32,
    pub height: u32,
}

impl FrameSize {
    pub fn new(width: u32, height: u32) -> Self {
        Self { width, height }
    }

    /// Bytes of a tightly packed 4-byte-per-pixel image.
    pub fn byte_len(self) -> usize {
        self.width as usize * self.height as usize * 4
    }
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum FrameError {
    BufferLength { expected: usize, actual: usize },
    SizeMismatch { source: FrameSize, layer: FrameSize },
    TooSmall(FrameSize),
}

impl fmt::Display for FrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BufferLength { expected, actual } => {
                write!(f, "pixel buffer has {actual} bytes, expected {expected}")
            }
            Self::SizeMismatch { source, layer } => write!(
                f,
                "overlay is {}x{}, source is {}x{}",
                layer.width, layer.height, source.width, source.height
            ),
            Self::TooSmall(size) => write!(f, "{}x{} is too small to encode", size.width, size.height),
        }
    }
}

impl std::error::Error for FrameError {}

/// Straight (non-premultiplied) RGBA pixels, row-major, no padding.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct RgbaLayer {
    size: FrameSize,
    pixels: Vec<u8>,
}

impl RgbaLayer {
    pub fn new(size: FrameSize, pixels: Vec<u8>) -> Result<Self, FrameError> {
        let expected = size.byte_len();
        if pixels.len() != expected {
            return Err(FrameError::BufferLength { expected, actual: pixels.len() });
        }
        Ok(Self { size, pixels })
    }

    pub fn size(&self) -> FrameSize {
        self.size
    }

    pub fn pixels(&self) -> &[u8] {
        &self.pixels
    }
}

/// An owned composed frame: BGRA, row-major, no padding, opaque alpha.
#[derive(Clone, Debug, Eq, PartialEq)]
pub struct ComposedFrame {
    pub size: FrameSize,
    pub bgra: Vec<u8>,
    pub media_time: Duration,
}

pub(crate) fn check_overlay(source: FrameSize, layer: &RgbaLayer) -> Result<(), FrameError> {
    if layer.size != source {
        return Err(FrameError::SizeMismatch { source, layer: layer.size });
    }
    Ok(())
}

/// Blends `overlay` over the BGRA image `bgra` of `size` in place.
pub fn blend_over_bgra(bgra: &mut [u8], size: FrameSize, overlay: &RgbaLayer) -> Result<(), FrameError> {
    check_overlay(size, overlay)?;
    if bgra.len() != size.byte_len() {
        return Err(FrameError::BufferLength { expected: size.byte_len(), actual: bgra.len() });
    }
    blend_pixels(bgra, overlay.pixels());
    Ok(())
}

/// `dst` BGRA and `src` straight RGBA must cover the same pixels.
pub(crate) fn blend_pixels(dst: &mut [u8], src: &[u8]) {
    for (d, s) in dst.chunks_exact_mut(4).zip(src.chunks_exact(4)) {
        let alpha = u32::from(s[3]);
        if alpha == 0 {
            continue;
        }
        let keep = 255 - alpha;
        let mix = |over: u8, under: u8| ((u32::from(over) * alpha + u32::from(under) * keep + 127) / 255) as u8;
        d[0] = mix(s[2], d[0]);
        d[1] = mix(s[1], d[1]);
        d[2] = mix(s[0], d[2]);
        d[3] = 255;
    }
}

/// Pixel rows `y0..y1` and columns `x0..x1` holding every visible (alpha > 0)
/// pixel of an overlay; blending outside them changes nothing.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct OverlayBounds {
    pub x0: usize,
    pub x1: usize,
    pub y0: usize,
    pub y1: usize,
}

pub(crate) fn overlay_bounds(layer: &RgbaLayer) -> Option<OverlayBounds> {
    let row = layer.size.width as usize * 4;
    if row == 0 {
        return None;
    }
    let mut bounds: Option<OverlayBounds> = None;
    for (y, pixels) in layer.pixels.chunks_exact(row).enumerate() {
        let Some(first) = first_visible(pixels) else { continue };
        let last = last_visible(pixels).expect("a visible pixel");
        bounds = Some(match bounds {
            None => OverlayBounds { x0: first, x1: last + 1, y0: y, y1: y + 1 },
            Some(b) => OverlayBounds { x0: b.x0.min(first), x1: b.x1.max(last + 1), y0: b.y0, y1: y + 1 },
        });
    }
    bounds
}

/// Alpha bytes of four RGBA pixels: overlays are mostly clear, so the scan
/// tests four pixels at a time.
const ALPHAS: u128 = u128::from_le_bytes([0, 0, 0, 0xFF, 0, 0, 0, 0xFF, 0, 0, 0, 0xFF, 0, 0, 0, 0xFF]);

fn any_visible(quad: &[u8]) -> bool {
    u128::from_le_bytes(quad.try_into().expect("16 bytes")) & ALPHAS != 0
}

fn first_visible(pixels: &[u8]) -> Option<usize> {
    let quads = pixels.chunks_exact(16);
    let rest = quads.remainder();
    let whole = (pixels.len() - rest.len()) / 4;
    let visible = |px: &[u8]| px[3] != 0;
    match pixels.chunks_exact(16).position(any_visible) {
        Some(q) => Some(q * 4 + pixels[q * 16..q * 16 + 16].chunks_exact(4).position(visible).expect("visible")),
        None => rest.chunks_exact(4).position(visible).map(|i| whole + i),
    }
}

fn last_visible(pixels: &[u8]) -> Option<usize> {
    let quads = pixels.chunks_exact(16);
    let rest = quads.remainder();
    let whole = (pixels.len() - rest.len()) / 4;
    let visible = |px: &[u8]| px[3] != 0;
    if let Some(i) = rest.chunks_exact(4).rposition(visible) {
        return Some(whole + i);
    }
    let q = pixels[..whole * 4].chunks_exact(16).rposition(any_visible)?;
    Some(q * 4 + pixels[q * 16..q * 16 + 16].chunks_exact(4).rposition(visible).expect("visible"))
}

/// An overlay whose bounds are found once, by the first frame that blends
/// it (the encoder thread, not the UI thread that sets it), so each encoded
/// frame blends only the area the overlay can change.
#[derive(Debug)]
pub(crate) struct PreparedOverlay {
    layer: RgbaLayer,
    bounds: OnceLock<Option<OverlayBounds>>,
}

impl PreparedOverlay {
    pub(crate) fn new(layer: RgbaLayer) -> Self {
        Self { layer, bounds: OnceLock::new() }
    }

    /// `None` for a fully clear overlay, which changes no frame.
    fn bounds(&self) -> Option<OverlayBounds> {
        *self.bounds.get_or_init(|| overlay_bounds(&self.layer))
    }

    /// Blends row `y` of the overlay inside `b` over `dst`, its first `dst.len()` bytes.
    fn blend_row(&self, b: OverlayBounds, y: usize, dst: &mut [u8]) {
        if !(b.y0..b.y1).contains(&y) {
            return;
        }
        let (x0, x1) = (b.x0 * 4, (b.x1 * 4).min(dst.len()));
        if x0 < x1 {
            let start = y * self.layer.size.width as usize * 4;
            blend_pixels(&mut dst[x0..x1], &self.layer.pixels[start + x0..start + x1]);
        }
    }
}

/// Blends `overlay` over a whole BGRA frame of the overlay's size.
pub(crate) fn blend_prepared(bgra: &mut [u8], overlay: Option<&PreparedOverlay>) {
    let Some((overlay, b)) = overlay.and_then(|o| Some((o, o.bounds()?))) else { return };
    let row = overlay.layer.size.width as usize * 4;
    for y in b.y0..b.y1 {
        overlay.blend_row(b, y, &mut bgra[y * row..(y + 1) * row]);
    }
}

/// Copies `dst.len() / row` rows of `row` bytes from a pitched mapping.
///
/// # Safety
/// For every row index `y`, `src + y * pitch` must be valid for reads of
/// `row` initialized bytes. Bytes between rows (padding) are never read.
pub(crate) unsafe fn copy_pitched_rows(dst: &mut [u8], src: *const u8, pitch: usize, row: usize) {
    for (y, line) in dst.chunks_exact_mut(row).enumerate() {
        // SAFETY: the caller guarantees these `row` bytes are initialized and readable.
        line.copy_from_slice(unsafe { std::slice::from_raw_parts(src.add(y * pitch), row) });
    }
}

/// Initializes all of `dst` from `src` (same length) and returns it as bytes.
pub(crate) fn init_bytes<'a>(dst: &'a mut [MaybeUninit<u8>], src: &[u8]) -> &'a mut [u8] {
    assert_eq!(dst.len(), src.len(), "destination and source lengths differ");
    // SAFETY: equal lengths, distinct allocations (`&mut` vs `&`), and
    // `MaybeUninit<u8>` has the layout of `u8`; every byte is written before
    // the slice is reinterpreted as initialized.
    unsafe {
        ptr::copy_nonoverlapping(src.as_ptr(), dst.as_mut_ptr().cast::<u8>(), src.len());
        &mut *(dst as *mut [MaybeUninit<u8>] as *mut [u8])
    }
}

/// Writes every byte of `dst` (rows of `encoded_row`) from `base` rows of
/// `source_row` bytes, cropped to `encoded_row`, then blends `overlay` (laid
/// out like `base`) over each row inside its bounds.
pub(crate) fn compose_rows<'a>(
    dst: &'a mut [MaybeUninit<u8>],
    base: &[u8],
    overlay: Option<&PreparedOverlay>,
    source_row: usize,
    encoded_row: usize,
) -> &'a mut [u8] {
    assert_eq!(dst.len() % encoded_row, 0, "sample is not a whole number of rows");
    let overlay = overlay.and_then(|o| Some((o, o.bounds()?)));
    for (y, row) in dst.chunks_exact_mut(encoded_row).enumerate() {
        let start = y * source_row;
        let row = init_bytes(row, &base[start..start + encoded_row]);
        if let Some((overlay, bounds)) = overlay {
            overlay.blend_row(bounds, y, row);
        }
    }
    // SAFETY: every row of `dst` was initialized by `init_bytes` above.
    unsafe { &mut *(dst as *mut [MaybeUninit<u8>] as *mut [u8]) }
}

/// Capture surfaces may carry undefined alpha; screenshots are opaque.
pub(crate) fn make_opaque(bgra: &mut [u8]) {
    bgra.chunks_exact_mut(4).for_each(|pixel| pixel[3] = 255);
}

/// H.264 needs even dimensions: drop the last odd column/row, never pad.
pub(crate) fn encoded_size(source: FrameSize) -> Result<FrameSize, FrameError> {
    let even = FrameSize::new(source.width & !1, source.height & !1);
    if even.width < 2 || even.height < 2 {
        return Err(FrameError::TooSmall(source));
    }
    Ok(even)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn layer(width: u32, height: u32, rgba: &[u8]) -> RgbaLayer {
        RgbaLayer::new(FrameSize::new(width, height), rgba.to_vec()).unwrap()
    }

    #[test]
    fn opaque_overlay_replaces_base_pixel_in_bgra_order() {
        let mut base = vec![0, 0, 255, 255]; // red, BGRA
        let blue = layer(1, 1, &[0, 0, 255, 255]); // blue, RGBA
        blend_over_bgra(&mut base, FrameSize::new(1, 1), &blue).unwrap();
        assert_eq!(base, [255, 0, 0, 255]);
    }

    #[test]
    fn transparent_overlay_leaves_base_unchanged() {
        let mut base = vec![10, 20, 30, 255, 40, 50, 60, 255];
        let clear = layer(2, 1, &[255, 255, 255, 0, 9, 9, 9, 0]);
        blend_over_bgra(&mut base, FrameSize::new(2, 1), &clear).unwrap();
        assert_eq!(base, [10, 20, 30, 255, 40, 50, 60, 255]);
    }

    #[test]
    fn half_alpha_white_over_black_is_mid_grey() {
        let mut base = vec![0, 0, 0, 255];
        let white = layer(1, 1, &[255, 255, 255, 128]);
        blend_over_bgra(&mut base, FrameSize::new(1, 1), &white).unwrap();
        assert_eq!(base, [128, 128, 128, 255]);
    }

    #[test]
    fn layer_rejects_wrong_buffer_length() {
        let err = RgbaLayer::new(FrameSize::new(2, 2), vec![0; 15]).unwrap_err();
        assert_eq!(err, FrameError::BufferLength { expected: 16, actual: 15 });
    }

    #[test]
    fn overlay_must_match_source_size() {
        let mut base = vec![0; 16];
        let small = layer(1, 1, &[1, 2, 3, 255]);
        let err = blend_over_bgra(&mut base, FrameSize::new(2, 2), &small).unwrap_err();
        assert_eq!(
            err,
            FrameError::SizeMismatch { source: FrameSize::new(2, 2), layer: FrameSize::new(1, 1) }
        );
        assert_eq!(base, vec![0; 16], "rejected overlay must not touch the frame");
    }

    #[test]
    fn pitched_rows_copy_only_pixel_bytes_and_never_read_row_padding() {
        // 2x2 BGRA rows (8 bytes) in a 12-byte pitch; padding stays uninitialized.
        let (row, pitch) = (8, 12);
        let mut mapped = vec![std::mem::MaybeUninit::<u8>::uninit(); pitch + row];
        for (y, line) in [[1u8, 2, 3, 4, 5, 6, 7, 8], [9, 10, 11, 12, 13, 14, 15, 16]].iter().enumerate() {
            for (x, byte) in line.iter().enumerate() {
                mapped[y * pitch + x].write(*byte);
            }
        }
        let mut live = vec![0u8; row * 2];
        // SAFETY: each row start + 8 bytes is initialized and inside `mapped`.
        unsafe { copy_pitched_rows(&mut live, mapped.as_ptr().cast(), pitch, row) };
        assert_eq!(live, (1..=16).collect::<Vec<u8>>());
    }

    #[test]
    fn composed_rows_fill_an_uninitialized_sample_cropped_and_blended() {
        // 3x2 source cropped to 2x2; overlay paints pixel (1,1) opaque blue.
        let base: Vec<u8> = (0..24).collect();
        let mut overlay = vec![0u8; 24];
        overlay[16..20].copy_from_slice(&[0, 0, 255, 255]);
        let overlay = PreparedOverlay::new(layer(3, 2, &overlay));
        let mut sample = vec![std::mem::MaybeUninit::<u8>::uninit(); 16];
        let filled = compose_rows(&mut sample, &base, Some(&overlay), 12, 8);
        assert_eq!(filled, &[0, 1, 2, 3, 4, 5, 6, 7, 12, 13, 14, 15, 255, 0, 0, 255][..]);
        let mut plain = vec![std::mem::MaybeUninit::<u8>::uninit(); 16];
        assert_eq!(compose_rows(&mut plain, &base, None, 12, 8), &[0, 1, 2, 3, 4, 5, 6, 7, 12, 13, 14, 15, 16, 17, 18, 19][..]);
    }

    /// The composition every encoded frame got before bounds: copy each row,
    /// then blend the whole overlay row over it.
    fn reference_rows(base: &[u8], overlay: &[u8], source_row: usize, encoded_row: usize, rows: usize) -> Vec<u8> {
        let mut out = Vec::with_capacity(rows * encoded_row);
        for y in 0..rows {
            let start = y * source_row;
            let mut row = base[start..start + encoded_row].to_vec();
            blend_pixels(&mut row, &overlay[start..start + encoded_row]);
            out.extend_from_slice(&row);
        }
        out
    }

    /// A `width`x`height` overlay painting `rects` (x, y, w, h) with varied alpha.
    fn painted(width: u32, height: u32, rects: &[(u32, u32, u32, u32)]) -> RgbaLayer {
        let mut pixels = vec![0u8; FrameSize::new(width, height).byte_len()];
        for (n, &(x, y, w, h)) in rects.iter().enumerate() {
            for py in y..y + h {
                for px in x..x + w {
                    let i = (py * width + px) as usize * 4;
                    pixels[i..i + 4].copy_from_slice(&[px as u8, py as u8, n as u8 * 40, [255, 128, 1][(px + py) as usize % 3]]);
                }
            }
        }
        layer(width, height, &pixels)
    }

    #[test]
    fn overlay_bounds_are_the_tight_box_of_its_visible_pixels() {
        assert_eq!(overlay_bounds(&painted(9, 7, &[])), None, "a clear overlay changes nothing");
        assert_eq!(overlay_bounds(&painted(9, 7, &[(3, 2, 1, 1)])), Some(OverlayBounds { x0: 3, x1: 4, y0: 2, y1: 3 }));
        assert_eq!(
            overlay_bounds(&painted(9, 7, &[(1, 5, 2, 2), (6, 1, 3, 1)])),
            Some(OverlayBounds { x0: 1, x1: 9, y0: 1, y1: 7 })
        );
        // Colour under zero alpha is not visible.
        let mut ghost = vec![0u8; 4 * 3 * 4];
        ghost[0..3].copy_from_slice(&[255, 255, 255]);
        assert_eq!(overlay_bounds(&layer(4, 3, &ghost)), None);
    }

    #[test]
    fn bounded_composition_matches_blending_the_whole_overlay() {
        // 11x6 source cropped to 10x6, overlays touching every edge, the crop and none.
        let (width, height) = (11u32, 6u32);
        let (source_row, encoded_row) = (width as usize * 4, 10 * 4);
        let base: Vec<u8> = (0..FrameSize::new(width, height).byte_len()).map(|i| (i * 31 % 256) as u8).collect();
        for rects in [
            vec![],
            vec![(4, 2, 2, 2)],
            vec![(0, 0, 1, 1), (10, 5, 1, 1)],
            vec![(10, 0, 1, 6)], // only the cropped-off column
            vec![(0, 0, 11, 6)],
            vec![(2, 1, 3, 1), (7, 4, 4, 2)],
        ] {
            let overlay = painted(width, height, &rects);
            let prepared = PreparedOverlay::new(overlay.clone());
            let mut sample = vec![MaybeUninit::<u8>::uninit(); encoded_row * height as usize];
            let got = compose_rows(&mut sample, &base, Some(&prepared), source_row, encoded_row).to_vec();
            assert_eq!(got, reference_rows(&base, overlay.pixels(), source_row, encoded_row, height as usize), "{rects:?}");

            let mut whole = base.clone();
            blend_prepared(&mut whole, Some(&prepared));
            let mut expected = base.clone();
            blend_pixels(&mut expected, overlay.pixels());
            assert_eq!(whole, expected, "{rects:?}");
        }
    }

    /// One encoded 1080p frame under a camera-sized overlay: before (blend the
    /// whole overlay) vs after (only its bounds). Timing only; run with
    /// `--release -- --ignored --nocapture`.
    #[test]
    #[ignore = "micro-benchmark"]
    fn bench_compose_rows_at_1080p() {
        let (width, height) = (1920u32, 1080u32);
        let row = width as usize * 4;
        let base = vec![90u8; FrameSize::new(width, height).byte_len()];
        let overlay = painted(width, height, &[(1500, 850, 320, 180), (900, 500, 40, 40)]);
        let mut sample = vec![MaybeUninit::<u8>::uninit(); base.len()];
        const RUNS: u32 = 30;
        let started = std::time::Instant::now();
        for _ in 0..RUNS {
            for (y, dst) in sample.chunks_exact_mut(row).enumerate() {
                let start = y * row;
                let dst = init_bytes(dst, &base[start..start + row]);
                blend_pixels(dst, &overlay.pixels()[start..start + row]);
            }
            std::hint::black_box(&sample);
        }
        let before = started.elapsed() / RUNS;
        // Worst case: a new overlay every frame pays its bounds scan each time.
        let fresh: Vec<PreparedOverlay> = (0..RUNS).map(|_| PreparedOverlay::new(overlay.clone())).collect();
        let started = std::time::Instant::now();
        for prepared in &fresh {
            std::hint::black_box(compose_rows(&mut sample, &base, Some(prepared), row, row));
        }
        let churn = started.elapsed() / RUNS;
        let prepared = PreparedOverlay::new(overlay);
        let started = std::time::Instant::now();
        for _ in 0..RUNS {
            std::hint::black_box(compose_rows(&mut sample, &base, Some(&prepared), row, row));
        }
        let after = started.elapsed() / RUNS;
        println!("compose 1080p frame: before {before:?}; after {after:?} same overlay, {churn:?} new overlay every frame");
    }

    #[test]
    fn init_bytes_copies_into_uninitialized_memory() {
        let mut buffer = [std::mem::MaybeUninit::<u8>::uninit(); 3];
        assert_eq!(init_bytes(&mut buffer, &[7, 8, 9]), &[7, 8, 9]);
    }

    #[test]
    fn encoded_size_crops_odd_dimensions_and_rejects_tiny_sources() {
        assert_eq!(encoded_size(FrameSize::new(1921, 1081)), Ok(FrameSize::new(1920, 1080)));
        assert_eq!(encoded_size(FrameSize::new(1920, 1080)), Ok(FrameSize::new(1920, 1080)));
        assert_eq!(encoded_size(FrameSize::new(1, 400)), Err(FrameError::TooSmall(FrameSize::new(1, 400))));
    }
}
