//! Platform-free layout, tab state, scroll culling, hit-testing, and option
//! logic for the Discord-style capture source picker (`win::setup`).
//!
//! Kept free of Win32 / Direct2D types so every geometry, tab-switch,
//! viewport-visibility, keyboard-navigation, and remembered-option invariant
//! can be tested deterministically without a desktop.

use crate::remote_setup::{SetupAnswer, SetupChecks, SetupOptions, VideoQuality};
use crate::sources::{AudioSettings, Source, SourceKind};

/// Default logical window dimensions in 96-DPI DIPs.
pub const DEFAULT_WIDTH: f32 = 940.0;
pub const DEFAULT_HEIGHT: f32 = 690.0;

const OUTER_PAD: f32 = 24.0;
const HEADER_H: f32 = 54.0;
const TAB_BAR_H: f32 = 46.0;
const FOOTER_OPTIONS_H: f32 = 96.0;
const FOOTER_ACTION_H: f32 = 62.0;
const FOOTER_H: f32 = FOOTER_OPTIONS_H + FOOTER_ACTION_H;
const GRID_TOP_PAD: f32 = 18.0;
const GRID_BOTTOM_PAD: f32 = 18.0;
const SCROLLBAR_W: f32 = 8.0;
const SCROLLBAR_MARGIN: f32 = 8.0;
const MIN_THUMB_H: f32 = 36.0;

/// Top-level category tabs matching Discord's source picker order.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum SetupTab {
    Screens,
    Applications,
    Audio,
}

impl SetupTab {
    pub const ALL: [Self; 3] = [Self::Screens, Self::Applications, Self::Audio];

    pub const fn index(self) -> usize {
        match self {
            Self::Screens => 0,
            Self::Applications => 1,
            Self::Audio => 2,
        }
    }

    pub const fn label(self) -> &'static str {
        match self {
            Self::Screens => "Screens",
            Self::Applications => "Applications",
            Self::Audio => "Audio",
        }
    }

    pub fn of_source(source: &Source) -> Self {
        match source.kind {
            SourceKind::Monitor { .. } => Self::Screens,
            SourceKind::Window { .. } => Self::Applications,
            SourceKind::AudioOnly { .. } => Self::Audio,
        }
    }

    pub fn matches(self, source: &Source) -> bool {
        Self::of_source(source) == self
    }
}

/// Floating-point logical DIP rectangle.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct RectF {
    pub left: f32,
    pub top: f32,
    pub right: f32,
    pub bottom: f32,
}

impl RectF {
    pub const fn new(left: f32, top: f32, right: f32, bottom: f32) -> Self {
        Self { left, top, right, bottom }
    }

    pub const fn xywh(x: f32, y: f32, w: f32, h: f32) -> Self {
        Self { left: x, top: y, right: x + w, bottom: y + h }
    }

    pub fn width(self) -> f32 {
        (self.right - self.left).max(0.0)
    }

    pub fn height(self) -> f32 {
        (self.bottom - self.top).max(0.0)
    }

    pub fn contains(self, x: f32, y: f32) -> bool {
        x >= self.left && x < self.right && y >= self.top && y < self.bottom
    }

    pub fn intersects(self, other: Self) -> bool {
        self.left < other.right
            && self.right > other.left
            && self.top < other.bottom
            && self.bottom > other.top
    }
}

/// Bottom-dock toggle chips.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum OptionControl {
    Microphone,
    ApplicationAudio,
    SystemAudio,
    Camera,
    LiveTranscription,
    SaveTranscript,
}

impl OptionControl {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Microphone => "Microphone",
            Self::ApplicationAudio => "App audio",
            Self::SystemAudio => "System audio",
            Self::Camera => "Camera overlay",
            Self::LiveTranscription => "Live captions (Whisper)",
            Self::SaveTranscript => "Save transcript",
        }
    }
}

/// Interactive targets for hover, press, and click hit-testing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HitTarget {
    Tab(SetupTab),
    Card(usize),
    ScrollbarTrack,
    ScrollbarThumb,
    Quality(VideoQuality),
    Option(OptionControl),
    Start,
    Cancel,
}

/// Keyboard focus ring target.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FocusTarget {
    Tab(SetupTab),
    Grid,
    Quality(VideoQuality),
    Option(OptionControl),
    Start,
    Cancel,
}

/// Placed card geometry in window DIP coordinates (already offset by `-scroll_y`).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CardLayout {
    pub source_index: usize,
    pub rect: RectF,
    pub thumb_rect: RectF,
    pub meta_rect: RectF,
}

/// Placed option toggle chip.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct OptionChipLayout {
    pub control: OptionControl,
    pub rect: RectF,
    pub checked: bool,
    pub enabled: bool,
}

/// Complete computed layout for one frame of the Discord-style capture picker.
#[derive(Clone, Debug, PartialEq)]
pub struct SetupLayout {
    pub width: f32,
    pub height: f32,
    pub header_rect: RectF,
    pub tab_bar_rect: RectF,
    pub tabs: [(SetupTab, RectF, usize); 3],
    pub viewport_rect: RectF,
    pub cards: Vec<CardLayout>,
    pub columns: usize,
    pub content_height: f32,
    pub max_scroll: f32,
    pub scrollbar_track: Option<RectF>,
    pub scrollbar_thumb: Option<RectF>,
    pub footer_rect: RectF,
    pub options_band: RectF,
    pub action_band: RectF,
    pub quality_label_rect: Option<RectF>,
    pub quality_group_rect: Option<RectF>,
    pub quality_pills: Option<[(VideoQuality, RectF); 3]>,
    pub option_chips: Vec<OptionChipLayout>,
    pub cancel_rect: RectF,
    pub start_rect: RectF,
}

impl SetupLayout {
    /// Source indices whose cards currently intersect the visible scroll viewport.
    pub fn visible_source_indices(&self) -> Vec<usize> {
        self.cards
            .iter()
            .filter(|card| card.rect.intersects(self.viewport_rect))
            .map(|card| card.source_index)
            .collect()
    }

    /// Resolves a window-relative DIP cursor position to an interactive target.
    pub fn hit_test(&self, x: f32, y: f32) -> Option<HitTarget> {
        if self.start_rect.contains(x, y) {
            return Some(HitTarget::Start);
        }
        if self.cancel_rect.contains(x, y) {
            return Some(HitTarget::Cancel);
        }
        for &(tab, rect, _) in &self.tabs {
            if rect.contains(x, y) {
                return Some(HitTarget::Tab(tab));
            }
        }
        if let Some(pills) = &self.quality_pills {
            for &(quality, rect) in pills {
                if rect.contains(x, y) {
                    return Some(HitTarget::Quality(quality));
                }
            }
        }
        for chip in &self.option_chips {
            if chip.enabled && chip.rect.contains(x, y) {
                return Some(HitTarget::Option(chip.control));
            }
        }
        if let Some(thumb) = self.scrollbar_thumb
            && thumb.contains(x, y)
        {
            return Some(HitTarget::ScrollbarThumb);
        }
        if let Some(track) = self.scrollbar_track
            && track.contains(x, y)
        {
            return Some(HitTarget::ScrollbarTrack);
        }
        if self.viewport_rect.contains(x, y) {
            for card in &self.cards {
                if card.rect.contains(x, y) {
                    return Some(HitTarget::Card(card.source_index));
                }
            }
        }
        None
    }
}

/// Interactive state of the capture setup dialog.
#[derive(Clone, Debug, PartialEq)]
pub struct SetupUiState {
    pub tab: SetupTab,
    pub selected_by_tab: [Option<usize>; 3],
    pub scroll_y: f32,
    pub hover: Option<HitTarget>,
    pub pressed: Option<HitTarget>,
    pub focus: FocusTarget,
    /// Remembered checks across all tabs. Switching to Audio never overwrites
    /// video-only checks (`microphone`, `application`, `system`, `camera`).
    pub checks: SetupChecks,
    pub quality: VideoQuality,
}

impl SetupUiState {
    pub fn new(sources: &[Source], initial: Option<usize>, checks: SetupChecks) -> Self {
        let mut selected_by_tab = [None; 3];
        for tab in SetupTab::ALL {
            selected_by_tab[tab.index()] = sources.iter().position(|source| tab.matches(source));
        }
        let tab = if let Some(index) = initial.filter(|&i| i < sources.len()) {
            let active_tab = SetupTab::of_source(&sources[index]);
            selected_by_tab[active_tab.index()] = Some(index);
            active_tab
        } else {
            SetupTab::ALL
                .into_iter()
                .find(|tab| selected_by_tab[tab.index()].is_some())
                .unwrap_or(SetupTab::Screens)
        };
        Self {
            tab,
            selected_by_tab,
            scroll_y: 0.0,
            hover: None,
            pressed: None,
            // Cancel is the safe initial focus so a stray Enter never starts capture.
            focus: FocusTarget::Cancel,
            checks,
            quality: VideoQuality::Original,
        }
    }

    pub fn selected_index(&self) -> Option<usize> {
        self.selected_by_tab[self.tab.index()]
    }

    pub fn selected_source<'a>(&self, sources: &'a [Source]) -> Option<(usize, &'a Source)> {
        let index = self.selected_index()?;
        sources.get(index).map(|source| (index, source))
    }

    pub fn set_tab(&mut self, tab: SetupTab, sources: &[Source]) {
        if self.tab == tab {
            return;
        }
        self.tab = tab;
        self.scroll_y = 0.0;
        let slot = &mut self.selected_by_tab[tab.index()];
        if slot.is_none_or(|i| sources.get(i).is_none_or(|s| !tab.matches(s))) {
            *slot = sources.iter().position(|source| tab.matches(source));
        }
        if !self.focus_order(sources).contains(&self.focus) {
            self.focus = FocusTarget::Tab(tab);
        }
    }

    pub fn select_card(&mut self, source_index: usize, sources: &[Source]) {
        let Some(source) = sources.get(source_index) else { return };
        let tab = SetupTab::of_source(source);
        self.tab = tab;
        self.selected_by_tab[tab.index()] = Some(source_index);
    }

    pub fn toggle_option(&mut self, control: OptionControl) {
        match control {
            OptionControl::Microphone => self.checks.microphone = !self.checks.microphone,
            OptionControl::ApplicationAudio => self.checks.application = !self.checks.application,
            OptionControl::SystemAudio => self.checks.system = !self.checks.system,
            OptionControl::Camera => self.checks.camera = !self.checks.camera,
            OptionControl::LiveTranscription => self.checks.live_transcription = !self.checks.live_transcription,
            OptionControl::SaveTranscript => self.checks.save_transcript = !self.checks.save_transcript,
        }
    }

    pub fn set_quality(&mut self, quality: VideoQuality) {
        self.quality = quality;
    }

    pub fn scroll_by(&mut self, delta_y: f32, max_scroll: f32) {
        self.scroll_y = (self.scroll_y + delta_y).clamp(0.0, max_scroll.max(0.0));
    }

    pub fn clamp_scroll(&mut self, max_scroll: f32) {
        self.scroll_y = self.scroll_y.clamp(0.0, max_scroll.max(0.0));
    }

    pub fn layout(&self, sources: &[Source], width: f32, height: f32) -> SetupLayout {
        compute_layout(sources, self, width, height)
    }

    /// Scrolls the active tab just enough to bring the selected card fully into view.
    pub fn ensure_selected_visible(&mut self, sources: &[Source], width: f32, height: f32) {
        let layout = self.layout(sources, width, height);
        let Some(selected) = self.selected_index() else { return };
        let Some(card) = layout.cards.iter().find(|c| c.source_index == selected) else { return };
        let pad = 12.0;
        if card.rect.top < layout.viewport_rect.top + pad {
            self.scroll_by(card.rect.top - (layout.viewport_rect.top + pad), layout.max_scroll);
        } else if card.rect.bottom > layout.viewport_rect.bottom - pad {
            self.scroll_by(card.rect.bottom - (layout.viewport_rect.bottom - pad), layout.max_scroll);
        }
    }

    /// Moves card selection within the active tab's grid and scrolls it into view.
    pub fn move_grid_selection(&mut self, dx: i32, dy: i32, sources: &[Source], width: f32, height: f32) {
        let layout = self.layout(sources, width, height);
        if layout.cards.is_empty() {
            return;
        }
        let cols = layout.columns.max(1) as isize;
        let len = layout.cards.len() as isize;
        let current_pos = self
            .selected_index()
            .and_then(|idx| layout.cards.iter().position(|c| c.source_index == idx))
            .map(|p| p as isize)
            .unwrap_or(0);
        let next_pos = (current_pos + dx as isize + dy as isize * cols).clamp(0, len - 1) as usize;
        self.selected_by_tab[self.tab.index()] = Some(layout.cards[next_pos].source_index);
        self.ensure_selected_visible(sources, width, height);
    }

    /// Cycles keyboard focus across tabs, grid, bottom options, Start, and Cancel.
    pub fn cycle_focus(&mut self, reverse: bool, sources: &[Source]) {
        let order = self.focus_order(sources);
        if order.is_empty() {
            return;
        }
        let current = order.iter().position(|&t| t == self.focus);
        let next = match current {
            Some(idx) if reverse => (idx + order.len() - 1) % order.len(),
            Some(idx) => (idx + 1) % order.len(),
            None => 0,
        };
        self.focus = order[next];
    }

    fn focus_order(&self, sources: &[Source]) -> Vec<FocusTarget> {
        let mut order = vec![
            FocusTarget::Tab(SetupTab::Screens),
            FocusTarget::Tab(SetupTab::Applications),
            FocusTarget::Tab(SetupTab::Audio),
            FocusTarget::Grid,
        ];
        let video = self.tab != SetupTab::Audio;
        if video {
            order.push(FocusTarget::Quality(VideoQuality::Original));
            order.push(FocusTarget::Quality(VideoQuality::P1080));
            order.push(FocusTarget::Quality(VideoQuality::P720));
            order.push(FocusTarget::Option(OptionControl::Microphone));
            if self.tab == SetupTab::Screens {
                order.push(FocusTarget::Option(OptionControl::SystemAudio));
            } else {
                order.push(FocusTarget::Option(OptionControl::ApplicationAudio));
            }
            order.push(FocusTarget::Option(OptionControl::Camera));
        }
        order.push(FocusTarget::Option(OptionControl::LiveTranscription));
        order.push(FocusTarget::Option(OptionControl::SaveTranscript));
        if self.selected_source(sources).is_some() {
            order.push(FocusTarget::Start);
        }
        order.push(FocusTarget::Cancel);
        order
    }

    /// Produces the final `SetupAnswer` when the user clicks Start Recording.
    pub fn build_answer(&self, sources: &[Source]) -> Option<SetupAnswer> {
        let (index, source) = self.selected_source(sources)?;
        let video = (!source.is_audio_only()).then(|| SetupOptions {
            audio: AudioSettings {
                microphone: self.checks.microphone,
                application: matches!(source.kind, SourceKind::Window { .. }) && self.checks.application,
                system: matches!(source.kind, SourceKind::Monitor { .. }) && self.checks.system,
            },
            camera: self.checks.camera,
            quality: self.quality,
        });
        Some(SetupAnswer {
            index,
            video,
            live_transcription: self.checks.live_transcription,
            save_transcript: self.checks.save_transcript,
        })
    }
}

fn compute_layout(sources: &[Source], state: &SetupUiState, width: f32, height: f32) -> SetupLayout {
    let width = width.max(600.0);
    let height = height.max(320.0);
    let compact = width < 700.0;
    let pad = if compact { 16.0 } else { OUTER_PAD };

    let header_rect = RectF::xywh(0.0, 0.0, width, HEADER_H);
    let tab_bar_rect = RectF::xywh(0.0, HEADER_H, width, TAB_BAR_H);

    // 3 Discord-style tabs across the top bar (Screens, Applications, Audio).
    let tab_counts = [
        sources.iter().filter(|s| SetupTab::Screens.matches(s)).count(),
        sources.iter().filter(|s| SetupTab::Applications.matches(s)).count(),
        sources.iter().filter(|s| SetupTab::Audio.matches(s)).count(),
    ];
    let tab_widths = [132.0_f32, 162.0_f32, 122.0_f32];
    let mut tab_x = pad;
    let mut tabs = [(SetupTab::Screens, RectF::default(), 0); 3];
    for (i, tab) in SetupTab::ALL.into_iter().enumerate() {
        let w = tab_widths[i];
        tabs[i] = (tab, RectF::xywh(tab_x, HEADER_H + 4.0, w, TAB_BAR_H - 4.0), tab_counts[i]);
        tab_x += w + 12.0;
    }

    let viewport_top = HEADER_H + TAB_BAR_H;
    // Keep the bottom options and action bar strictly inside `0..height`, even
    // on compact / 200%-DPI laptop displays where client height is ~400 DIPs.
    let footer_top = (height - FOOTER_H).max(viewport_top + 60.0);
    let actual_footer_h = (height - footer_top).max(0.0);
    let action_h = FOOTER_ACTION_H.min(actual_footer_h);
    let options_h = (actual_footer_h - action_h).max(0.0);
    let viewport_rect = RectF::new(0.0, viewport_top, width, footer_top);
    let footer_rect = RectF::new(0.0, footer_top, width, height);
    let options_band = RectF::xywh(0.0, footer_top, width, options_h);
    let action_band = RectF::new(0.0, footer_top + options_h, width, height);

    let tab_indices: Vec<usize> = sources
        .iter()
        .enumerate()
        .filter_map(|(i, s)| state.tab.matches(s).then_some(i))
        .collect();

    let (columns, gap, card_h, meta_h) = match state.tab {
        SetupTab::Screens => (2usize, 18.0_f32, 268.0_f32, 56.0_f32),
        SetupTab::Applications => (3usize, 14.0_f32, 206.0_f32, 56.0_f32),
        SetupTab::Audio => (3usize, 18.0_f32, 210.0_f32, 0.0_f32),
    };

    let rows = tab_indices.len().div_ceil(columns);
    let raw_content_h = if rows == 0 {
        0.0
    } else {
        GRID_TOP_PAD + GRID_BOTTOM_PAD + rows as f32 * card_h + (rows.saturating_sub(1) as f32) * gap
    };
    let viewport_h = viewport_rect.height();
    let max_scroll = (raw_content_h - viewport_h).max(0.0);
    let scroll_y = state.scroll_y.clamp(0.0, max_scroll);
    let has_scrollbar = max_scroll > 0.5;

    let right_gutter = if has_scrollbar {
        pad + SCROLLBAR_W + SCROLLBAR_MARGIN
    } else {
        pad
    };
    let usable_w = (width - pad - right_gutter).max(240.0);
    let card_w = ((usable_w - gap * (columns.saturating_sub(1) as f32)) / columns as f32).floor();

    // Vertically center the 3 Audio cards when they easily fit inside the viewport.
    let start_y = if state.tab == SetupTab::Audio && !has_scrollbar && rows == 1 {
        viewport_top + ((viewport_h - card_h) * 0.45).max(GRID_TOP_PAD)
    } else {
        viewport_top + GRID_TOP_PAD - scroll_y
    };

    let mut cards = Vec::with_capacity(tab_indices.len());
    for (slot, &source_index) in tab_indices.iter().enumerate() {
        let col = slot % columns;
        let row = slot / columns;
        let x = pad + col as f32 * (card_w + gap);
        let y = start_y + row as f32 * (card_h + gap);
        let rect = RectF::xywh(x, y, card_w, card_h);
        let thumb_h = (card_h - meta_h).max(0.0);
        let thumb_rect = RectF::xywh(x, y, card_w, thumb_h);
        let meta_rect = RectF::xywh(x, y + thumb_h, card_w, meta_h);
        cards.push(CardLayout { source_index, rect, thumb_rect, meta_rect });
    }

    let (scrollbar_track, scrollbar_thumb) = if has_scrollbar {
        let track = RectF::new(
            width - SCROLLBAR_MARGIN - SCROLLBAR_W,
            viewport_top + 10.0,
            width - SCROLLBAR_MARGIN,
            footer_top - 10.0,
        );
        let track_h = track.height();
        let thumb_h = ((viewport_h / raw_content_h) * track_h).clamp(MIN_THUMB_H, track_h);
        let ratio = if max_scroll > 0.0 { scroll_y / max_scroll } else { 0.0 };
        let thumb_top = track.top + ratio * (track_h - thumb_h);
        (Some(track), Some(RectF::xywh(track.left, thumb_top, SCROLLBAR_W, thumb_h)))
    } else {
        (None, None)
    };

    // Bottom options dock: Row 1 (video quality + audio/camera) & Row 2 (transcription).
    let row1_y = options_band.top + 12.0;
    let row2_y = options_band.top + 54.0;
    let chip_h = 32.0;

    let mut option_chips = Vec::with_capacity(6);
    let (quality_label_rect, quality_group_rect, quality_pills) = if state.tab != SetupTab::Audio {
        let q_label = RectF::xywh(pad, row1_y, if compact { 44.0 } else { 48.0 }, chip_h);
        let pill_w = if compact { 52.0 } else { 58.0 };
        let q_x = q_label.right + if compact { 4.0 } else { 6.0 };
        let group = RectF::xywh(q_x, row1_y, pill_w * 3.0 + 4.0, chip_h);
        let pills = [
            (VideoQuality::Original, RectF::xywh(q_x + 2.0, row1_y + 2.0, pill_w, chip_h - 4.0)),
            (VideoQuality::P1080, RectF::xywh(q_x + 2.0 + pill_w, row1_y + 2.0, pill_w, chip_h - 4.0)),
            (VideoQuality::P720, RectF::xywh(q_x + 2.0 + pill_w * 2.0, row1_y + 2.0, pill_w, chip_h - 4.0)),
        ];

        let chip_gap = if compact { 6.0 } else { 8.0 };
        let mut cx = group.right + if compact { 10.0 } else { 14.0 };
        let video_chips: [(OptionControl, f32, bool); 3] = match state.tab {
            SetupTab::Screens => [
                (OptionControl::Microphone, if compact { 108.0 } else { 114.0 }, state.checks.microphone),
                (OptionControl::SystemAudio, if compact { 116.0 } else { 124.0 }, state.checks.system),
                (OptionControl::Camera, if compact { 126.0 } else { 134.0 }, state.checks.camera),
            ],
            SetupTab::Applications => [
                (OptionControl::Microphone, if compact { 108.0 } else { 114.0 }, state.checks.microphone),
                (OptionControl::ApplicationAudio, if compact { 106.0 } else { 112.0 }, state.checks.application),
                (OptionControl::Camera, if compact { 126.0 } else { 134.0 }, state.checks.camera),
            ],
            SetupTab::Audio => unreachable!(),
        };
        for (control, w, checked) in video_chips {
            option_chips.push(OptionChipLayout {
                control,
                rect: RectF::xywh(cx, row1_y, w, chip_h),
                checked,
                enabled: true,
            });
            cx += w + chip_gap;
        }
        (Some(q_label), Some(group), Some(pills))
    } else {
        (None, None, None)
    };

    // Row 2: always-available transcription options.
    let live_w = 196.0;
    let save_w = 156.0;
    option_chips.push(OptionChipLayout {
        control: OptionControl::LiveTranscription,
        rect: RectF::xywh(pad, row2_y, live_w, chip_h),
        checked: state.checks.live_transcription,
        enabled: true,
    });
    option_chips.push(OptionChipLayout {
        control: OptionControl::SaveTranscript,
        rect: RectF::xywh(pad + live_w + 10.0, row2_y, save_w, chip_h),
        checked: state.checks.save_transcript,
        enabled: true,
    });

    // Bottom action bar: Cancel + Start Recording right-aligned.
    let btn_h = 38.0;
    let btn_y = action_band.top + (action_band.height() - btn_h) * 0.5;
    let start_w = 148.0;
    let cancel_w = 96.0;
    let start_rect = RectF::xywh(width - pad - start_w, btn_y, start_w, btn_h);
    let cancel_rect = RectF::xywh(start_rect.left - 12.0 - cancel_w, btn_y, cancel_w, btn_h);

    SetupLayout {
        width,
        height,
        header_rect,
        tab_bar_rect,
        tabs,
        viewport_rect,
        cards,
        columns,
        content_height: raw_content_h,
        max_scroll,
        scrollbar_track,
        scrollbar_thumb,
        footer_rect,
        options_band,
        action_band,
        quality_label_rect,
        quality_group_rect,
        quality_pills,
        option_chips,
        cancel_rect,
        start_rect,
    }
}

#[cfg(test)]
mod tests {
    use crate::sources::{AudioOnlyMode, ScreenRect};

    use super::*;

    fn sample_sources(window_count: usize) -> Vec<Source> {
        let mut sources = vec![
            Source {
                handle: 10,
                name: "Display 1".into(),
                kind: SourceKind::Monitor { primary: true },
                bounds: ScreenRect { x: 0, y: 0, width: 1920, height: 1080 },
            },
            Source {
                handle: 11,
                name: "Display 2".into(),
                kind: SourceKind::Monitor { primary: false },
                bounds: ScreenRect { x: 1920, y: 0, width: 2560, height: 1440 },
            },
        ];
        for i in 0..window_count {
            sources.push(Source {
                handle: 100 + i as isize,
                name: format!("Window {i}"),
                kind: SourceKind::Window {
                    process_id: 1000 + i as u32,
                    process_name: Some(format!("app{i}.exe")),
                },
                bounds: ScreenRect { x: 0, y: 0, width: 1280, height: 720 },
            });
        }
        sources.extend(AudioOnlyMode::ALL.map(Source::audio_only));
        sources
    }

    #[test]
    fn initial_selection_activates_matching_tab_and_preserves_safe_cancel_focus() {
        let sources = sample_sources(4);
        let state = SetupUiState::new(&sources, Some(3), SetupChecks::default());
        assert_eq!(state.tab, SetupTab::Applications);
        assert_eq!(state.selected_index(), Some(3));
        assert_eq!(state.focus, FocusTarget::Cancel);

        let audio_idx = sources.iter().position(|s| s.is_audio_only()).unwrap();
        let audio_state = SetupUiState::new(&sources, Some(audio_idx), SetupChecks::default());
        assert_eq!(audio_state.tab, SetupTab::Audio);
        assert_eq!(audio_state.selected_index(), Some(audio_idx));
    }

    #[test]
    fn switching_tabs_changes_content_and_preserves_remembered_video_checks() {
        let sources = sample_sources(3);
        let mut state = SetupUiState::new(&sources, Some(0), SetupChecks::default());
        state.toggle_option(OptionControl::Camera); // false -> true
        state.toggle_option(OptionControl::SystemAudio); // true -> false
        state.set_quality(VideoQuality::P1080);

        // Switch to Audio tab: answer has video = None, transcription preserved.
        state.set_tab(SetupTab::Audio, &sources);
        let audio_layout = state.layout(&sources, DEFAULT_WIDTH, DEFAULT_HEIGHT);
        assert_eq!(audio_layout.cards.len(), 3);
        assert!(audio_layout.quality_pills.is_none());
        let audio_answer = state.build_answer(&sources).unwrap();
        assert!(audio_answer.video.is_none());
        assert!(audio_answer.live_transcription);
        assert!(audio_answer.save_transcript);

        // Switch back to Screens: all video options & quality are preserved untouched.
        state.set_tab(SetupTab::Screens, &sources);
        let screen_answer = state.build_answer(&sources).unwrap();
        let video = screen_answer.video.unwrap();
        assert_eq!(video.quality, VideoQuality::P1080);
        assert!(video.camera);
        assert!(video.audio.microphone);
        assert!(!video.audio.system);
        assert!(!video.audio.application);

        // Switch to Applications: application audio is enabled, system is false.
        state.set_tab(SetupTab::Applications, &sources);
        let app_answer = state.build_answer(&sources).unwrap();
        let video = app_answer.video.unwrap();
        assert!(video.audio.application);
        assert!(!video.audio.system);
        assert!(video.camera);
    }

    #[test]
    fn viewport_culling_limits_visible_cards_and_scroll_advances_window() {
        let sources = sample_sources(15);
        let mut state = SetupUiState::new(&sources, Some(2), SetupChecks::default());
        assert_eq!(state.tab, SetupTab::Applications);

        let top = state.layout(&sources, DEFAULT_WIDTH, DEFAULT_HEIGHT);
        assert!(top.max_scroll > 0.0);
        assert!(top.scrollbar_track.is_some());
        assert!(top.scrollbar_thumb.is_some());
        let visible_top = top.visible_source_indices();
        assert!(visible_top.len() < 15, "off-screen cards must be culled: {visible_top:?}");
        assert!(visible_top.contains(&2));
        assert!(!visible_top.contains(&16));

        state.scroll_by(top.max_scroll, top.max_scroll);
        let bottom = state.layout(&sources, DEFAULT_WIDTH, DEFAULT_HEIGHT);
        let visible_bottom = bottom.visible_source_indices();
        assert!(visible_bottom.contains(&16));
        assert!(!visible_bottom.contains(&2));
    }

    #[test]
    fn hit_test_resolves_tabs_cards_quality_options_and_buttons() {
        let sources = sample_sources(2);
        let state = SetupUiState::new(&sources, Some(0), SetupChecks::default());
        let layout = state.layout(&sources, DEFAULT_WIDTH, DEFAULT_HEIGHT);

        let (tab, rect, count) = layout.tabs[1];
        assert_eq!(tab, SetupTab::Applications);
        assert_eq!(count, 2);
        assert_eq!(layout.hit_test(rect.left + 10.0, rect.top + 10.0), Some(HitTarget::Tab(SetupTab::Applications)));

        let card = layout.cards[0];
        assert_eq!(layout.hit_test(card.rect.left + 12.0, card.rect.top + 12.0), Some(HitTarget::Card(0)));

        let (q, q_rect) = layout.quality_pills.unwrap()[2];
        assert_eq!(q, VideoQuality::P720);
        assert_eq!(layout.hit_test(q_rect.left + 8.0, q_rect.top + 8.0), Some(HitTarget::Quality(VideoQuality::P720)));

        let chip = layout.option_chips.iter().find(|c| c.control == OptionControl::SaveTranscript).unwrap();
        assert_eq!(
            layout.hit_test(chip.rect.left + 8.0, chip.rect.top + 8.0),
            Some(HitTarget::Option(OptionControl::SaveTranscript)),
        );

        assert_eq!(
            layout.hit_test(layout.start_rect.left + 8.0, layout.start_rect.top + 8.0),
            Some(HitTarget::Start),
        );
        assert_eq!(
            layout.hit_test(layout.cancel_rect.left + 8.0, layout.cancel_rect.top + 8.0),
            Some(HitTarget::Cancel),
        );
    }

    #[test]
    fn keyboard_grid_navigation_moves_selection_and_scrolls_card_into_view() {
        let sources = sample_sources(12);
        let mut state = SetupUiState::new(&sources, Some(2), SetupChecks::default());
        state.move_grid_selection(0, 3, &sources, DEFAULT_WIDTH, DEFAULT_HEIGHT);
        assert_eq!(state.selected_index(), Some(11));
        let layout = state.layout(&sources, DEFAULT_WIDTH, DEFAULT_HEIGHT);
        assert!(layout.visible_source_indices().contains(&11));
    }

    #[test]
    fn first_run_defaults_check_everything_except_camera() {
        let sources = sample_sources(1);
        let state = SetupUiState::new(&sources, Some(0), SetupChecks::default());
        let answer = state.build_answer(&sources).unwrap();
        assert!(answer.live_transcription);
        assert!(answer.save_transcript);
        let video = answer.video.unwrap();
        assert!(video.audio.microphone);
        assert!(video.audio.system);
        assert!(!video.audio.application);
        assert!(!video.camera);
        assert_eq!(video.quality, VideoQuality::Original);
    }

    #[test]
    fn bottom_controls_fit_without_overflow_at_compact_high_dpi_and_default_sizes() {
        let sources = sample_sources(3);
        for (w, h) in [(640.0, 400.0), (680.0, 520.0), (DEFAULT_WIDTH, DEFAULT_HEIGHT)] {
            for tab in SetupTab::ALL {
                let mut state = SetupUiState::new(&sources, Some(0), SetupChecks::default());
                state.set_tab(tab, &sources);
                let layout = state.layout(&sources, w, h);
                for chip in &layout.option_chips {
                    assert!(chip.rect.right <= w - 8.0, "chip {:?} overflowed width {w}", chip.control);
                    assert!(chip.rect.top >= layout.footer_rect.top);
                    assert!(chip.rect.bottom <= layout.action_band.top + 1.0);
                }
                assert!(layout.cancel_rect.right < layout.start_rect.left);
                assert!(layout.start_rect.right <= w);
                assert!(layout.cancel_rect.bottom <= h, "Cancel clipped at height {h}");
                assert!(layout.start_rect.bottom <= h, "Start clipped at height {h}");
            }
        }
    }

    #[test]
    fn switching_to_audio_tab_clamps_stale_video_option_focus() {
        let sources = sample_sources(2);
        let mut state = SetupUiState::new(&sources, Some(0), SetupChecks::default());
        state.focus = FocusTarget::Option(OptionControl::SystemAudio);
        state.set_tab(SetupTab::Audio, &sources);
        assert_eq!(state.focus, FocusTarget::Tab(SetupTab::Audio));
    }
}
