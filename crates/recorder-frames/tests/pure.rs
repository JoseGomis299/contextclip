//! Platform-free image scaling, near-duplicate / scene-change comparison and
//! overview grid composition, through the crate's public interface.

use recorder_frames::grid::{self, GridLayout};
use recorder_frames::similarity::{Fingerprint, NearDuplicateFilter};
use recorder_frames::Image;

const WHITE: [u8; 3] = [255, 255, 255];
const GREY: [u8; 3] = [128, 128, 128];

fn pixel(image: &Image, x: u32, y: u32) -> [u8; 3] {
    let i = ((y * image.width + x) * 3) as usize;
    [image.bgr[i], image.bgr[i + 1], image.bgr[i + 2]]
}

/// A 1920x1080 grey "screen" with a dark rectangle `(x, y, w, h)` on it.
fn screen_with_box(x: u32, y: u32, w: u32, h: u32) -> Image {
    let mut image = Image::filled(1920, 1080, GREY);
    image.fill_rect(x, y, w, h, [20, 20, 20]);
    image
}

#[test]
fn scaling_keeps_aspect_never_upscales_and_averages_areas() {
    let image = Image::filled(1920, 1080, [10, 20, 30]);
    let scaled = image.scaled_to_fit(768, u32::MAX);
    assert_eq!((scaled.width, scaled.height), (768, 432));
    assert_eq!(scaled.bgr.len(), 768 * 432 * 3);
    assert_eq!(pixel(&scaled, 400, 200), [10, 20, 30]);

    let small = Image::filled(300, 200, WHITE);
    let same = small.scaled_to_fit(768, u32::MAX);
    assert_eq!(same, small, "never upscales");

    let tall = Image::filled(400, 1600, WHITE).scaled_to_fit(387, 387);
    assert_eq!((tall.width, tall.height), (96, 387), "fits both bounds");

    // 2x2 checker of black and white averages to mid grey.
    let mut checker = Image::filled(2, 2, [0, 0, 0]);
    checker.fill_rect(0, 0, 1, 1, WHITE);
    checker.fill_rect(1, 1, 1, 1, WHITE);
    assert_eq!(checker.resize(1, 1).bgr, vec![127, 127, 127]);
}

#[test]
fn identical_frames_and_a_moved_cursor_are_near_duplicates() {
    let base = Fingerprint::of(&screen_with_box(100, 100, 400, 300));
    let same = Fingerprint::of(&screen_with_box(100, 100, 400, 300));
    assert_eq!(base.changed_fraction(&same), 0.0);
    assert!(base.is_near_duplicate(&same));

    // A 20x20 cursor-sized change somewhere else.
    let mut cursor = screen_with_box(100, 100, 400, 300);
    cursor.fill_rect(1500, 700, 20, 20, [0, 0, 0]);
    let cursor = Fingerprint::of(&cursor);
    assert!(base.is_near_duplicate(&cursor), "{}", base.changed_fraction(&cursor));
    assert!(!base.is_scene_change(&cursor));
}

#[test]
fn a_dialog_or_a_new_screen_is_a_scene_change_and_not_a_duplicate() {
    let base = Fingerprint::of(&Image::filled(1920, 1080, GREY));
    let dialog = Fingerprint::of(&screen_with_box(700, 350, 500, 400));
    assert!(!base.is_near_duplicate(&dialog));
    assert!(base.is_scene_change(&dialog), "{}", base.changed_fraction(&dialog));

    let other = Fingerprint::of(&Image::filled(1920, 1080, WHITE));
    assert_eq!(base.changed_fraction(&other), 1.0);
    assert!(base.is_scene_change(&other));

    // A small menu-sized change is neither a duplicate nor a scene change.
    let menu = Fingerprint::of(&screen_with_box(0, 0, 200, 200));
    assert!(!base.is_near_duplicate(&menu));
    assert!(!base.is_scene_change(&menu), "{}", base.changed_fraction(&menu));

    // Fingerprints are resolution independent.
    let half = Fingerprint::of(&Image::filled(960, 540, GREY));
    assert!(base.is_near_duplicate(&half));
}

#[test]
fn the_filter_drops_frames_like_the_last_kept_one_and_counts_them() {
    let a = Fingerprint::of(&Image::filled(64, 36, GREY));
    let b = Fingerprint::of(&Image::filled(64, 36, WHITE));
    let mut filter = NearDuplicateFilter::default();
    let kept: Vec<bool> = [&a, &a, &a, &b, &b, &a].iter().map(|fp| filter.keep(fp)).collect();
    assert_eq!(kept, [true, false, false, true, false, true], "A-B-A returns are kept");
    assert_eq!(filter.dropped(), 3);
}

#[test]
fn a_full_grid_is_1568_wide_four_by_four_with_label_strips() {
    let layout = GridLayout::new(16, 1920, 1080);
    assert_eq!(layout.width, grid::GRID_WIDTH);
    assert_eq!(layout.width, 1568);
    assert_eq!((layout.columns, layout.rows), (4, 4));
    assert_eq!(layout.tile_width, (1568 - 5 * grid::GRID_GAP) / 4);
    assert_eq!(layout.tile_height, 218);
    assert_eq!(layout.height, 4 * (218 + grid::LABEL_HEIGHT) + 5 * grid::GRID_GAP);
    assert_eq!(layout.tile_origin(0), (grid::GRID_GAP, grid::GRID_GAP));
    let step_x = layout.tile_width + grid::GRID_GAP;
    let step_y = layout.tile_height + grid::LABEL_HEIGHT + grid::GRID_GAP;
    assert_eq!(layout.tile_origin(5), (grid::GRID_GAP + step_x, grid::GRID_GAP + step_y));
    assert_eq!(layout.tile_origin(15), (grid::GRID_GAP + 3 * step_x, grid::GRID_GAP + 3 * step_y));

    // A partial page only has the rows it needs; portrait sources are capped square.
    assert_eq!(GridLayout::new(5, 1920, 1080).rows, 2);
    assert_eq!(GridLayout::new(1, 1920, 1080).rows, 1);
    let portrait = GridLayout::new(16, 1080, 1920);
    assert_eq!(portrait.tile_height, portrait.tile_width);
}

#[test]
fn labels_are_minutes_and_seconds() {
    assert_eq!(grid::timestamp_label(0), "00:00");
    assert_eq!(grid::timestamp_label(61_999), "01:01");
    assert_eq!(grid::timestamp_label(599_000), "09:59");
    assert_eq!(grid::timestamp_label(3_600_000), "60:00");
    assert_eq!(grid::timestamp_label(6_000_000), "100:00");
}

#[test]
fn a_composed_grid_places_each_tile_and_draws_its_label() {
    let red = Image::filled(1920, 1080, [0, 0, 255]);
    let blue = Image::filled(768, 432, [255, 0, 0]);
    let page = grid::compose(&[(red, 0), (blue, 83_000)]).expect("tiles");
    let layout = GridLayout::new(2, 1920, 1080);
    assert_eq!((page.width, page.height), (layout.width, layout.height));

    let (x0, y0) = layout.tile_origin(0);
    let (x1, y1) = layout.tile_origin(1);
    assert_eq!(pixel(&page, x0 + 10, y0 + 10), [0, 0, 255]);
    assert_eq!(pixel(&page, x1 + 10, y1 + 10), [255, 0, 0]);
    assert_eq!(pixel(&page, 0, 0), grid::BACKGROUND, "gaps stay background");

    // "00:00": the top row of a '0' glyph is lit from its second column.
    let (lx, ly) = (x0 + grid::LABEL_PADDING, y0 + layout.tile_height + grid::LABEL_TOP);
    assert_eq!(pixel(&page, lx, ly), grid::BACKGROUND);
    assert_eq!(pixel(&page, lx + grid::LABEL_SCALE, ly), grid::LABEL_COLOR);
    // "01:23": the second glyph '1' differs from '0' in its first row.
    let (lx1, ly1) = (x1 + grid::LABEL_PADDING, y1 + layout.tile_height + grid::LABEL_TOP);
    let advance = 6 * grid::LABEL_SCALE;
    assert_eq!(pixel(&page, lx1 + advance + grid::LABEL_SCALE, ly1), grid::BACKGROUND);
    assert_eq!(pixel(&page, lx1 + advance + 2 * grid::LABEL_SCALE, ly1), grid::LABEL_COLOR);

    assert!(grid::compose(&[]).is_none());
}
