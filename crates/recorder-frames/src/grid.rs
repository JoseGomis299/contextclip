//! Overview grids: up to 16 frames per page, 4 columns, chronological, each
//! tile above a strip labelled with its `mm:ss` media time. 1568 px wide so a
//! full page stays legible and costs one model image.

use crate::Image;

pub const GRID_WIDTH: u32 = 1568;
pub const GRID_COLUMNS: u32 = 4;
pub const TILES_PER_GRID: usize = 16;
/// Space around and between tiles.
pub const GRID_GAP: u32 = 4;
/// Height of the label strip under each tile.
pub const LABEL_HEIGHT: u32 = 20;
/// Label glyphs are 5x7 cells of `LABEL_SCALE` pixels.
pub const LABEL_SCALE: u32 = 2;
/// Label offset from the strip's left edge and top edge.
pub const LABEL_PADDING: u32 = 4;
pub const LABEL_TOP: u32 = 3;
pub const BACKGROUND: [u8; 3] = [24, 24, 24];
pub const LABEL_COLOR: [u8; 3] = [255, 255, 255];

/// Pixel geometry of one page; tiles keep the source aspect, capped between
/// a quarter of and exactly the tile width in height.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct GridLayout {
    pub width: u32,
    pub height: u32,
    pub columns: u32,
    pub rows: u32,
    pub tile_width: u32,
    pub tile_height: u32,
}

impl GridLayout {
    pub fn new(count: usize, source_width: u32, source_height: u32) -> Self {
        let count = count.clamp(1, TILES_PER_GRID) as u32;
        let rows = count.div_ceil(GRID_COLUMNS);
        let tile_width = (GRID_WIDTH - (GRID_COLUMNS + 1) * GRID_GAP) / GRID_COLUMNS;
        let tile_height = if source_width == 0 {
            tile_width * 9 / 16
        } else {
            let scaled = (u64::from(tile_width) * u64::from(source_height) + u64::from(source_width) / 2)
                / u64::from(source_width);
            (scaled.min(u64::from(tile_width)) as u32).max(tile_width / 4)
        };
        Self {
            width: GRID_WIDTH,
            height: rows * (tile_height + LABEL_HEIGHT) + (rows + 1) * GRID_GAP,
            columns: GRID_COLUMNS,
            rows,
            tile_width,
            tile_height,
        }
    }

    /// Top-left corner of tile `index`'s image area; its label strip follows below.
    pub fn tile_origin(&self, index: usize) -> (u32, u32) {
        let (column, row) = (index as u32 % self.columns, index as u32 / self.columns);
        (
            GRID_GAP + column * (self.tile_width + GRID_GAP),
            GRID_GAP + row * (self.tile_height + LABEL_HEIGHT + GRID_GAP),
        )
    }
}

/// `mm:ss` of a media time; minutes keep counting past an hour.
pub fn timestamp_label(ms: u64) -> String {
    let seconds = ms / 1000;
    format!("{:02}:{:02}", seconds / 60, seconds % 60)
}

/// One page from up to 16 `(frame, media time)` tiles in the given order;
/// the first frame's aspect sets the tile shape. `None` without tiles.
pub fn compose(tiles: &[(Image, u64)]) -> Option<Image> {
    let first = &tiles.first()?.0;
    let tiles = &tiles[..tiles.len().min(TILES_PER_GRID)];
    let layout = GridLayout::new(tiles.len(), first.width, first.height);
    let mut page = Image::filled(layout.width, layout.height, BACKGROUND);
    for (index, (frame, media_time_ms)) in tiles.iter().enumerate() {
        let (x, y) = layout.tile_origin(index);
        let fitted = frame.scaled_to_fit(layout.tile_width, layout.tile_height);
        page.blit(
            &fitted,
            x + (layout.tile_width - fitted.width) / 2,
            y + (layout.tile_height - fitted.height) / 2,
        );
        draw_text(&mut page, x + LABEL_PADDING, y + layout.tile_height + LABEL_TOP, &timestamp_label(*media_time_ms));
    }
    Some(page)
}

/// 5x7 glyphs, one byte per row, bit 4 = leftmost column.
fn glyph(c: char) -> Option<[u8; 7]> {
    Some(match c {
        '0' => [0b01110, 0b10001, 0b10011, 0b10101, 0b11001, 0b10001, 0b01110],
        '1' => [0b00100, 0b01100, 0b00100, 0b00100, 0b00100, 0b00100, 0b01110],
        '2' => [0b01110, 0b10001, 0b00001, 0b00010, 0b00100, 0b01000, 0b11111],
        '3' => [0b11110, 0b00001, 0b00001, 0b01110, 0b00001, 0b00001, 0b11110],
        '4' => [0b00010, 0b00110, 0b01010, 0b10010, 0b11111, 0b00010, 0b00010],
        '5' => [0b11111, 0b10000, 0b11110, 0b00001, 0b00001, 0b10001, 0b01110],
        '6' => [0b00110, 0b01000, 0b10000, 0b11110, 0b10001, 0b10001, 0b01110],
        '7' => [0b11111, 0b00001, 0b00010, 0b00100, 0b01000, 0b01000, 0b01000],
        '8' => [0b01110, 0b10001, 0b10001, 0b01110, 0b10001, 0b10001, 0b01110],
        '9' => [0b01110, 0b10001, 0b10001, 0b01111, 0b00001, 0b00010, 0b01100],
        ':' => [0b00000, 0b01100, 0b01100, 0b00000, 0b01100, 0b01100, 0b00000],
        _ => return None,
    })
}

/// Draws digits and colons with a 6-cell advance; other characters leave a gap.
fn draw_text(page: &mut Image, x: u32, y: u32, text: &str) {
    for (index, c) in text.chars().enumerate() {
        let Some(rows) = glyph(c) else { continue };
        let left = x + index as u32 * 6 * LABEL_SCALE;
        for (row, bits) in rows.iter().enumerate() {
            for column in 0..5 {
                if bits & (0b10000 >> column) != 0 {
                    page.fill_rect(
                        left + column * LABEL_SCALE,
                        y + row as u32 * LABEL_SCALE,
                        LABEL_SCALE,
                        LABEL_SCALE,
                        LABEL_COLOR,
                    );
                }
            }
        }
    }
}
