use recorder_session::{RecordingClock, RecordingState};
use std::time::{Duration, Instant};

#[test]
fn markers_use_media_time_across_pause_and_resume() {
    let start = Instant::now();
    let at = |seconds| start + Duration::from_secs(seconds);
    let mut clock = RecordingClock::start(start);

    assert_eq!(clock.pause(at(12)).unwrap(), Duration::from_secs(12));
    assert_eq!(clock.state(), RecordingState::Paused);
    assert_eq!(clock.position(at(20)).unwrap(), Duration::from_secs(12));
    assert_eq!(clock.screenshot_position(at(20)).unwrap(), None);

    assert_eq!(clock.resume(at(22)).unwrap(), Duration::from_secs(12));
    assert_eq!(clock.state(), RecordingState::Recording);
    assert_eq!(
        clock.screenshot_position(at(25)).unwrap(),
        Some(Duration::from_secs(15))
    );
    assert_eq!(clock.stop(at(28)).unwrap(), Duration::from_secs(18));
    assert_eq!(clock.state(), RecordingState::Stopped);
}

#[test]
fn stopping_while_paused_finalizes_at_the_last_recorded_position() {
    let start = Instant::now();
    let mut clock = RecordingClock::start(start);

    clock.pause(start + Duration::from_secs(4)).unwrap();
    assert_eq!(
        clock.stop(start + Duration::from_secs(9)).unwrap(),
        Duration::from_secs(4)
    );
    assert_eq!(clock.state(), RecordingState::Stopped);
    assert_eq!(
        clock.position(start + Duration::from_secs(11)).unwrap(),
        Duration::from_secs(4)
    );
    assert_eq!(
        clock
            .screenshot_position(start + Duration::from_secs(11))
            .unwrap(),
        None
    );
}
