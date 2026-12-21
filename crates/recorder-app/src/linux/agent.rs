//! Rendering for annotated-capture MCP commands, using the same portable
//! rasterizer for shapes and native Pango text for labels.

use gtk::cairo::{Format, ImageSurface};
use recorder_interaction::annotation::Annotation;
use recorder_interaction::{Color, FramePoint, Mark, RgbaLayer, Size, render_marks};

use crate::pixels::blend_over;

const OUTLINE: Color = Color { r: 0, g: 0, b: 0 };
const INK: Color = Color { r: 255, g: 212, b: 64 };

pub fn render(width: u32, height: u32, annotations: &[Annotation]) -> Result<RgbaLayer, String> {
    for annotation in annotations {
        annotation.validate()?;
    }
    let size = Size::new(width, height).ok_or("annotation frame cannot be empty")?;
    let bytes = (width as usize).checked_mul(height as usize).and_then(|n| n.checked_mul(4))
        .filter(|&n| n <= isize::MAX as usize).ok_or("annotation frame is too large")?;
    let mut pixels = vec![0; bytes];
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
                draw_label(size, point(*at), text, &mut pixels)?;
            }
        }
    }
    flush_shapes(&mut marks, size, &mut pixels);
    RgbaLayer::from_pixels(size, pixels).ok_or_else(|| "invalid annotation layer".into())
}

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

fn draw_label(size: Size, at: FramePoint, text: &str, pixels: &mut [u8]) -> Result<(), String> {
    let width = size.width() as i32;
    let height = size.height() as i32;
    let surface = ImageSurface::create(Format::ARgb32, width, height).map_err(|error| error.to_string())?;
    let font_height = (size.height() / 45).clamp(16, 48) as i32;
    let cairo = gtk::cairo::Context::new(&surface).map_err(|error| error.to_string())?;
    let layout = pangocairo::functions::create_layout(&cairo);
    layout.set_text(text);
    layout.set_single_paragraph_mode(true);
    let mut font = gtk::pango::FontDescription::new();
    font.set_weight(gtk::pango::Weight::Bold);
    font.set_size(font_height * gtk::pango::SCALE);
    layout.set_font_description(Some(&font));
    let (_, logical) = layout.pixel_extents();
    let label_width = (logical.width() + 8).clamp(1, width);
    let label_height = (logical.height() + 8).clamp(1, height);
    let left = (at.x as i32).min(width - label_width).max(0);
    let top = (at.y as i32).min(height - label_height).max(0);
    cairo.set_source_rgb(0.0, 0.0, 0.0);
    cairo.rectangle(left as f64, top as f64, label_width as f64, label_height as f64);
    cairo.fill().map_err(|error| error.to_string())?;
    cairo.set_source_rgb(1.0, 1.0, 1.0);
    cairo.move_to((left + 4) as f64, (top + 4) as f64);
    pangocairo::functions::show_layout(&cairo, &layout);
    drop(layout);
    drop(cairo);
    surface.flush();
    let stride = surface.stride() as usize;
    let data = surface.take_data().map_err(|error| error.to_string())?;
    let mut layer = vec![0; size.width() as usize * size.height() as usize * 4];
    for y in 0..size.height() as usize {
        for x in 0..size.width() as usize {
            let source = y * stride + x * 4;
            let target = (y * size.width() as usize + x) * 4;
            let alpha = data[source + 3];
            if alpha == 0 {
                continue;
            }
            layer[target + 3] = alpha;
            for channel in 0..3 {
                let premultiplied = data[source + 2 - channel];
                layer[target + channel] = if alpha == 255 {
                    premultiplied
                } else {
                    ((u32::from(premultiplied) * 255 + u32::from(alpha) / 2) / u32::from(alpha)).min(255) as u8
                };
            }
        }
    }
    drop(data);
    let text = RgbaLayer::from_pixels(size, layer).ok_or("invalid text annotation layer")?;
    let base = RgbaLayer::from_pixels(size, pixels.to_vec()).ok_or("invalid annotation base")?;
    pixels.copy_from_slice(&blend_over(&base, &text).into_pixels());
    Ok(())
}
