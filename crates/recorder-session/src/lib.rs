//! A recording's media timeline advances only while the recorder is active.

use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum RecordingState {
    Recording,
    Paused,
    Stopped,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum ClockError {
    InvalidTransition,
    TimeWentBackwards,
}

/// The recorder starts this clock only after the capture has been authorized.
/// Pass event times from the same monotonic clock, in transition order.
#[derive(Debug)]
pub struct RecordingClock {
    state: RecordingState,
    since: Instant,
    elapsed: Duration,
}

impl RecordingClock {
    pub fn start(at: Instant) -> Self {
        Self {
            state: RecordingState::Recording,
            since: at,
            elapsed: Duration::ZERO,
        }
    }

    pub fn state(&self) -> RecordingState {
        self.state
    }

    pub fn position(&self, at: Instant) -> Result<Duration, ClockError> {
        let since_transition = at
            .checked_duration_since(self.since)
            .ok_or(ClockError::TimeWentBackwards)?;
        Ok(match self.state {
            RecordingState::Recording => self.elapsed + since_transition,
            RecordingState::Paused | RecordingState::Stopped => self.elapsed,
        })
    }

    /// Use the chosen frame's instant when opening the selection, not the instant
    /// the user confirms the crop.
    pub fn screenshot_position(&self, at: Instant) -> Result<Option<Duration>, ClockError> {
        match self.state {
            RecordingState::Recording => self.position(at).map(Some),
            RecordingState::Paused | RecordingState::Stopped => Ok(None),
        }
    }

    pub fn pause(&mut self, at: Instant) -> Result<Duration, ClockError> {
        self.transition(RecordingState::Recording, RecordingState::Paused, at)
    }

    pub fn resume(&mut self, at: Instant) -> Result<Duration, ClockError> {
        self.transition(RecordingState::Paused, RecordingState::Recording, at)
    }

    pub fn stop(&mut self, at: Instant) -> Result<Duration, ClockError> {
        if self.state == RecordingState::Stopped {
            return Err(ClockError::InvalidTransition);
        }
        self.transition(self.state, RecordingState::Stopped, at)
    }

    fn transition(
        &mut self,
        expected: RecordingState,
        next: RecordingState,
        at: Instant,
    ) -> Result<Duration, ClockError> {
        if self.state != expected {
            return Err(ClockError::InvalidTransition);
        }
        let elapsed = self.position(at)?;
        self.state = next;
        self.since = at;
        self.elapsed = elapsed;
        Ok(elapsed)
    }
}
