//! Tightly packed top-down 24bpp BGR images and area-average scaling.

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    /// `width * height * 3` bytes, blue first, rows top to bottom.
    pub bgr: Vec<u8>,
}

impl Image {
    pub fn filled(width: u32, height: u32, color: [u8; 3]) -> Self {
        let bgr = color.repeat(width as usize * height as usize);
        Self { width, height, bgr }
    }

    /// Paints the part of the rectangle that lies inside the image.
    pub fn fill_rect(&mut self, x: u32, y: u32, width: u32, height: u32, color: [u8; 3]) {
        let x1 = x.saturating_add(width).min(self.width);
        let y1 = y.saturating_add(height).min(self.height);
        for row in y.min(y1)..y1 {
            let start = ((row * self.width + x.min(x1)) * 3) as usize;
            let end = ((row * self.width + x1) * 3) as usize;
            for px in self.bgr[start..end].chunks_exact_mut(3) {
                px.copy_from_slice(&color);
            }
        }
    }

    /// Exactly `width x height` (at least 1x1): each output pixel is the mean
    /// of the source pixels it covers (box filter; nearest when enlarging).
    pub fn resize(&self, width: u32, height: u32) -> Image {
        let (dw, dh) = (width.max(1) as usize, height.max(1) as usize);
        let (sw, sh) = (self.width as usize, self.height as usize);
        if sw == 0 || sh == 0 {
            return Image::filled(dw as u32, dh as u32, [0; 3]);
        }
        let span = |d: usize, source: usize, target: usize| {
            let start = d * source / target;
            (start, ((d + 1) * source / target).max(start + 1).min(source))
        };
        let columns: Vec<(usize, usize)> = (0..dw).map(|dx| span(dx, sw, dw)).collect();
        let mut out = vec![0u8; dw * dh * 3];
        let mut sums = vec![0u32; dw * 3];
        for dy in 0..dh {
            let (y0, y1) = span(dy, sh, dh);
            sums.fill(0);
            for y in y0..y1 {
                let row = &self.bgr[y * sw * 3..(y + 1) * sw * 3];
                for (sum, &(x0, x1)) in sums.chunks_exact_mut(3).zip(&columns) {
                    for px in row[x0 * 3..x1 * 3].chunks_exact(3) {
                        sum[0] += u32::from(px[0]);
                        sum[1] += u32::from(px[1]);
                        sum[2] += u32::from(px[2]);
                    }
                }
            }
            let rows = (y1 - y0) as u32;
            let line = &mut out[dy * dw * 3..(dy + 1) * dw * 3];
            for ((px, sum), &(x0, x1)) in line.chunks_exact_mut(3).zip(sums.chunks_exact(3)).zip(&columns) {
                let count = rows * (x1 - x0) as u32;
                for c in 0..3 {
                    px[c] = (sum[c] / count) as u8;
                }
            }
        }
        Image { width: dw as u32, height: dh as u32, bgr: out }
    }

    /// Scaled down (aspect kept) to fit `max_width x max_height`; an image
    /// that already fits is returned unchanged, never enlarged.
    pub fn scaled_to_fit(&self, max_width: u32, max_height: u32) -> Image {
        if self.width <= max_width && self.height <= max_height {
            return self.clone();
        }
        let (w, h) = (u64::from(self.width.max(1)), u64::from(self.height.max(1)));
        let (max_w, max_h) = (u64::from(max_width.max(1)), u64::from(max_height.max(1)));
        let (out_w, out_h) = if h * max_w / w <= max_h { (max_w, h * max_w / w) } else { (w * max_h / h, max_h) };
        self.resize(out_w.max(1) as u32, out_h.max(1) as u32)
    }

    /// Copies `source` with its top-left corner at `(x, y)`, clipped to this image.
    pub fn blit(&mut self, source: &Image, x: u32, y: u32) {
        let width = source.width.min(self.width.saturating_sub(x)) as usize;
        let rows = source.height.min(self.height.saturating_sub(y));
        for row in 0..rows {
            let from = (row * source.width) as usize * 3;
            let to = ((y + row) * self.width + x) as usize * 3;
            self.bgr[to..to + width * 3].copy_from_slice(&source.bgr[from..from + width * 3]);
        }
    }
}
