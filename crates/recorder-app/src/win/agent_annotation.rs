//! Offscreen annotations for captured pixels only.

use recorder_capture::{FrameSize, RgbaLayer};
use recorder_interaction::annotation::Annotation;
use recorder_interaction::{Color, FramePoint, Mark, Size, render_marks};
use windows::Win32::Foundation::{COLORREF, RECT};
use windows::Win32::Graphics::Gdi::{
    ANTIALIASED_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, DEFAULT_CHARSET, DT_CALCRECT,
    DT_NOPREFIX, DT_SINGLELINE, DeleteObject, DrawTextW, FF_DONTCARE, FW_BOLD, GdiFlush,
    OUT_DEFAULT_PRECIS, SelectObject, SetBkMode, SetTextColor, TRANSPARENT,
};
use windows::core::{Error, w};

use super::layered::Dib;

const OUTLINE: Color = Color { r: 0, g: 0, b: 0 };
const INK: Color = Color { r: 255, g: 212, b: 64 };

pub(super) fn render(width: u32, height: u32, annotations: &[Annotation]) -> Result<RgbaLayer, String> {
    for annotation in annotations {
        annotation.validate()?;
    }
    let size = Size::new(width, height).ok_or("annotation frame cannot be empty")?;
    let bytes = (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(4));
    let bytes = bytes.filter(|&n| n <= isize::MAX as usize).ok_or("annotation frame is too large")?;
    if width > i32::MAX as u32 || height > i32::MAX as u32 {
        return Err("annotation frame is too large".into());
    }
    let mut pixels = vec![0; bytes];
    // Round to the nearest pixel center, including both edges. Only validated
    // coordinates enter this conversion.
    let map = |coordinate: i32, length: u32| ((coordinate as u64 * u64::from(length - 1) + 500) / 1000) as u32;
    let point = |[x, y]: [i32; 2]| FramePoint { x: map(x, width), y: map(y, height) };
    let ink_width = (width.min(height) / 180).clamp(4, 12);
    let styles = [(OUTLINE, ink_width + 4), (INK, ink_width)];
    let mut marks = Vec::new();
    for annotation in annotations {
        match annotation {
            Annotation::Stroke { points } => {
                let points: Vec<_> = points.iter().copied().map(point).collect();
                for (color, width) in styles {
                    marks.push(Mark::Pen { color, width, points: points.clone() });
                }
            }
            Annotation::Arrow { from, to } => {
                let (from, to) = (point(*from), point(*to));
                for (color, width) in styles {
                    marks.push(Mark::Arrow { color, width, from, to });
                }
            }
            Annotation::Text { at, text } => {
                flush_shapes(&mut marks, size, &mut pixels);
                draw_label(size, point(*at), text, &mut pixels).map_err(|error| error.to_string())?;
            }
        }
    }
    flush_shapes(&mut marks, size, &mut pixels);
    RgbaLayer::new(FrameSize::new(width, height), pixels).map_err(|error| error.to_string())
}

// Draw each consecutive batch together. A label is painted only after the marks
// below it, and later marks can replace its pixels. The shape rasterizer emits
// only opaque or transparent pixels for pen and arrow, so no alpha math is needed.
fn flush_shapes(marks: &mut Vec<Mark>, size: Size, pixels: &mut [u8]) {
    if marks.is_empty() {
        return;
    }
    let layer = render_marks(marks, size);
    for (dst, src) in pixels.chunks_exact_mut(4).zip(layer.pixels().chunks_exact(4)) {
        if src[3] != 0 {
            dst.copy_from_slice(src);
        }
    }
    marks.clear();
}

fn draw_label(size: Size, at: FramePoint, text: &str, pixels: &mut [u8]) -> windows::core::Result<()> {
    const PAD: i32 = 4;
    const FLAGS: windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT =
        windows::Win32::Graphics::Gdi::DRAW_TEXT_FORMAT(DT_SINGLELINE.0 | DT_NOPREFIX.0);
    let font_height = (size.height() / 45).clamp(16, 48) as i32;
    let scratch_height = size.height().min((2 * font_height + 2 * PAD) as u32);
    let mut dib = Dib::new(Size::new(size.width(), scratch_height).expect("non-empty scratch"), None)?;
    let mut utf16: Vec<u16> = text.encode_utf16().collect();
    let dc = dib.dc();

    // SAFETY: this selects a font into a live offscreen DIB, restores the old
    // font on all paths, and flushes GDI before reading any bitmap bytes.
    let (label_width, label_height) = unsafe {
        let font = CreateFontW(-font_height, 0, 0, 0, FW_BOLD.0 as i32, 0, 0, 0, DEFAULT_CHARSET,
            OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS, ANTIALIASED_QUALITY, FF_DONTCARE.0 as u32, w!("Segoe UI"));
        if font.is_invalid() {
            return Err(Error::from_win32());
        }
        let previous = SelectObject(dc, font.into());
        let result = if previous.is_invalid() {
            Err(Error::from_win32())
        } else {
            let result = (|| {
                let mut measured = RECT::default();
                if DrawTextW(dc, &mut utf16, &mut measured, FLAGS | DT_CALCRECT) == 0 {
                    return Err(Error::from_win32());
                }
                let width = measured.right.saturating_add(2 * PAD).min(size.width() as i32);
                let height = measured.bottom.saturating_add(2 * PAD).min(scratch_height as i32);
                let (pad_x, pad_y) = (PAD.min((width - 1) / 2), PAD.min((height - 1) / 2));
                let mut rect = RECT { left: pad_x, top: pad_y, right: width - pad_x, bottom: height - pad_y };
                if SetBkMode(dc, TRANSPARENT) == 0 || SetTextColor(dc, COLORREF(0x00ff_ffff)).0 == u32::MAX
                    || DrawTextW(dc, &mut utf16, &mut rect, FLAGS) == 0
                {
                    return Err(Error::from_win32());
                }
                GdiFlush().ok()?;
                Ok((width as usize, height as usize))
            })();
            SelectObject(dc, previous);
            result
        };
        let _ = DeleteObject(font.into());
        result?
    };

    // The label grows down and right from its anchor when possible. Slide it
    // inside the frame at the edges; overlong glyph runs are clipped by GDI.
    let frame_width = size.width() as usize;
    let left = (at.x as usize).min(frame_width - label_width);
    let top = (at.y as usize).min(size.height() as usize - label_height);
    // GDI ignores alpha. The cropped black label and all its white glyphs are
    // deliberately opaque; outside this rectangle we keep the prior layer.
    for (y, row) in dib.pixels_mut().chunks_exact(frame_width * 4).take(label_height).enumerate() {
        let start = ((top + y) * frame_width + left) * 4;
        let end = start + label_width * 4;
        for (dst, src) in pixels[start..end].chunks_exact_mut(4).zip(row.chunks_exact(4)) {
            dst.copy_from_slice(&[src[2], src[1], src[0], 255]);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use recorder_capture::blend_over_bgra;
    use recorder_interaction::annotation::CaptureKind;
    use serde_json::{Value, json};

    fn pixel(layer: &RgbaLayer, x: usize, y: usize) -> [u8; 4] {
        let i = (y * layer.size().width as usize + x) * 4;
        layer.pixels()[i..i + 4].try_into().unwrap()
    }

    #[test]
    fn annotation_wire_objects_are_strict_and_payloads_remain_data_only() {
        for (kind, name) in [(CaptureKind::Screenshot, "screenshot"), (CaptureKind::Video, "video")] {
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(name));
            assert_eq!(serde_json::from_value::<CaptureKind>(json!(name)).unwrap(), kind);
        }
        assert!(serde_json::from_value::<CaptureKind>(json!("ScreenShot")).is_err());

        for (annotation, wire) in [
            (Annotation::Stroke { points: vec![[0, 0], [1000, 1000]] }, json!({"kind":"stroke","points":[[0,0],[1000,1000]]})),
            (Annotation::Arrow { from: [0, 0], to: [1000, 1000] }, json!({"kind":"arrow","from":[0,0],"to":[1000,1000]})),
            (Annotation::Text { at: [1000, 0], text: "Señal".into() }, json!({"kind":"text","at":[1000,0],"text":"Señal"})),
        ] {
            assert_eq!(serde_json::to_value(&annotation).unwrap(), wire);
            let decoded = serde_json::from_value::<Annotation>(wire).unwrap();
            assert_eq!(decoded, annotation);
            assert_eq!(decoded.validate(), Ok(()));
        }
        for wire in [
            json!({"kind":"text","at":[0,0],"text":"caption","path":"file.png"}),
            json!({"kind":"arrow","from":[0,0],"to":[1,1],"command":"open"}),
            json!({"kind":"stroke","points":[[0,0],[1,1]],"click":true}),
            json!({"kind":"click","at":[0,0]}),
            json!({"kind":"arrow","from":[0,0]}),
            json!({"kind":"text","at":[0.5,0],"text":"caption"}),
            json!({"kind":"text","at":[0,0,0],"text":"caption"}),
            json!(["text", [0, 0], "caption"]),
        ] {
            assert!(serde_json::from_value::<Annotation>(wire.clone()).is_err(), "{wire}");
        }
        let invalid = serde_json::from_value::<Annotation>(json!({"kind":"text","at":[-1,0],"text":"caption"})).unwrap();
        assert_eq!(invalid.validate(), Err("annotation coordinates must be between 0 and 1000"));
        assert!(serde_json::from_value::<Annotation>(Value::Null).is_err());
    }

    #[test]
    fn shapes_use_frame_relative_points_and_leave_other_pixels_transparent() {
        let layer = render(101, 81, &[
            Annotation::Stroke { points: vec![[0, 0], [500, 250], [1000, 0]] },
            Annotation::Arrow { from: [0, 750], to: [1000, 750] },
        ]).unwrap();
        assert_eq!(layer.size(), FrameSize::new(101, 81));
        for (x, y) in [(0, 0), (50, 20), (100, 0), (48, 60), (84, 67), (100, 60)] {
            assert_eq!(pixel(&layer, x, y)[3], 255, "missing ink at {x},{y}");
        }
        assert_eq!(pixel(&layer, 50, 40), [0; 4]);
    }

    #[test]
    fn unicode_labels_are_visible_at_edges_and_blend_into_captured_pixels() {
        let layer = render(160, 80, &[Annotation::Text { at: [1000, 1000], text: "Señal & Ω".into() }]).unwrap();
        assert_eq!(pixel(&layer, 0, 0), [0; 4]);
        assert_eq!(pixel(&layer, 159, 79), [0, 0, 0, 255]);
        assert!(layer.pixels().chunks_exact(4).any(|p| p[0] > 200 && p[1] > 200 && p[2] > 200 && p[3] == 255));
        assert!(layer.pixels().chunks_exact(4).all(|p| p[3] == 255 || p == [0; 4]));

        let mut frame = [20, 40, 60, 255].repeat(160 * 80);
        blend_over_bgra(&mut frame, layer.size(), &layer).unwrap();
        assert_eq!(&frame[..4], &[20, 40, 60, 255]);
        assert_eq!(&frame[frame.len() - 4..], &[0, 0, 0, 255]);
        assert!(frame.chunks_exact(4).any(|p| p[0] > 200 && p[1] > 200 && p[2] > 200));
    }

    #[test]
    fn later_annotations_cover_earlier_annotations_in_both_orders() {
        let stroke = Annotation::Stroke { points: vec![[0, 0], [1000, 0]] };
        let text = Annotation::Text { at: [0, 0], text: "Caption".into() };
        let label_on_top = render(160, 80, &[stroke.clone(), text.clone()]).unwrap();
        let line_on_top = render(160, 80, &[text, stroke.clone()]).unwrap();
        let line = render(160, 80, &[stroke]).unwrap();
        assert_eq!(pixel(&label_on_top, 0, 0), [0, 0, 0, 255]);
        assert_eq!(pixel(&line_on_top, 0, 0), pixel(&line, 0, 0));
        assert_ne!(pixel(&line_on_top, 0, 0), pixel(&label_on_top, 0, 0));
    }

    #[test]
    fn invalid_annotations_are_rejected_before_rendering() {
        let invalid = Annotation::Text { at: [1001, 0], text: "caption".into() };
        assert_eq!(render(64, 32, &[invalid.clone()]).unwrap_err(), invalid.validate().unwrap_err());
        assert!(render(0, 32, &[]).is_err());
        assert_eq!(render(2, 1, &[]).unwrap().pixels(), &[0; 8]);
    }
}
