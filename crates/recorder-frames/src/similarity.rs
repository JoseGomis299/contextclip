//! Cheap perceptual comparison of frames: a fixed 64x36 grid of mean luma
//! per cell, whatever the frame size, compared cell by cell.
//!
//! A cell counts as changed when its mean luma moves by more than
//! [`CELL_THRESHOLD`], which ignores compression noise. Two frames are near
//! duplicates when at most [`NEAR_DUPLICATE_MAX_CHANGED`] of the cells
//! changed (a moved cursor), and a scene change when at least
//! [`SCENE_CHANGE_MIN_CHANGED`] did (a dialog, a new page or window).

use crate::Image;

pub const FINGERPRINT_COLUMNS: u32 = 64;
pub const FINGERPRINT_ROWS: u32 = 36;
/// Mean luma difference (0..=255) above which a cell changed.
pub const CELL_THRESHOLD: u8 = 12;
/// About 6 of 2304 cells: a cursor or a caret, not new content.
pub const NEAR_DUPLICATE_MAX_CHANGED: f32 = 0.003;
/// About 92 of 2304 cells: a dialog-sized region or more.
pub const SCENE_CHANGE_MIN_CHANGED: f32 = 0.04;

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct Fingerprint(Vec<u8>);

impl Fingerprint {
    pub fn of(image: &Image) -> Self {
        let cells = image.resize(FINGERPRINT_COLUMNS, FINGERPRINT_ROWS);
        Self(
            cells
                .bgr
                .chunks_exact(3)
                .map(|px| ((29 * u32::from(px[0]) + 150 * u32::from(px[1]) + 77 * u32::from(px[2]) + 128) >> 8) as u8)
                .collect(),
        )
    }

    /// Fraction (0.0..=1.0) of cells whose luma changed.
    pub fn changed_fraction(&self, other: &Fingerprint) -> f32 {
        if self.0.len() != other.0.len() || self.0.is_empty() {
            return 1.0;
        }
        let changed = self.0.iter().zip(&other.0).filter(|(a, b)| a.abs_diff(**b) > CELL_THRESHOLD).count();
        changed as f32 / self.0.len() as f32
    }

    pub fn is_near_duplicate(&self, other: &Fingerprint) -> bool {
        self.changed_fraction(other) <= NEAR_DUPLICATE_MAX_CHANGED
    }

    pub fn is_scene_change(&self, other: &Fingerprint) -> bool {
        self.changed_fraction(other) >= SCENE_CHANGE_MIN_CHANGED
    }
}

/// Keeps a frame only when it is not a near duplicate of the last kept one,
/// so a run of identical frames yields one, and counts what it dropped.
#[derive(Debug, Default)]
pub struct NearDuplicateFilter {
    last: Option<Fingerprint>,
    dropped: u32,
}

impl NearDuplicateFilter {
    pub fn keep(&mut self, fingerprint: &Fingerprint) -> bool {
        if self.last.as_ref().is_some_and(|last| last.is_near_duplicate(fingerprint)) {
            self.dropped += 1;
            return false;
        }
        self.last = Some(fingerprint.clone());
        true
    }

    pub fn dropped(&self) -> u32 {
        self.dropped
    }
}
