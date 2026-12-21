//! Pure control-channel decisions shared with the GTK dispatcher.

use crate::control::{Decision, RecordingMode};
use crate::remote_setup::{ConfirmedStart, mode_source};
use crate::sources::Source;

pub fn prepare_regular_start(mode: RecordingMode, selected: Option<&Source>) -> Result<ConfirmedStart, Decision> {
    let audio_source = mode_source(mode);
    if audio_source.is_none() && selected.is_none() {
        return Err(Decision::Failed("no recording source is selected in the app".into()));
    }
    Ok(ConfirmedStart::without_setup(audio_source))
}
