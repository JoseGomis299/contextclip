//! Straight-alpha RGBA overlays composited over BGRA source frames.

use std::{fmt, time::Duration};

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
    fn encoded_size_crops_odd_dimensions_and_rejects_tiny_sources() {
        assert_eq!(encoded_size(FrameSize::new(1921, 1081)), Ok(FrameSize::new(1920, 1080)));
        assert_eq!(encoded_size(FrameSize::new(1920, 1080)), Ok(FrameSize::new(1920, 1080)));
        assert_eq!(encoded_size(FrameSize::new(1, 400)), Err(FrameError::TooSmall(FrameSize::new(1, 400))));
    }
}
