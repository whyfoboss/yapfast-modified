//! How long the call has lasted, under its status in the voice dock. Its
//! one timer runs only during a call, ticking once a second.

use std::time::{Duration, Instant};

use slint::{ComponentHandle, Timer, TimerMode};

use super::{Adapter, YapfastWindow};

/// How long a solo participant stays alone in a DM call before auto-leaving.
pub(super) const SOLO_DM_LEAVE: Duration = Duration::from_secs(180);

/// The call it's timing and when it connected.
#[derive(Default)]
pub(super) struct CallTimer {
    since: Option<(String, Instant)>,
    timer: Timer,
    /// Room id of the solo DM call currently armed for auto-leave.
    pub(super) solo_dm_room: Option<String>,
    solo_dm_timer: Timer,
}

impl CallTimer {
    /// Pauses UI ticking while the surface is paused/occluded, keeping `since`
    /// intact so elapsed call duration stays exact when the window wakes.
    pub(super) fn pause(&mut self) {
        self.timer.stop();
    }

    /// Resumes ticking after leaving low-memory visibility mode and syncs the
    /// displayed call duration immediately.
    pub(super) fn resume(&mut self, window: &YapfastWindow) {
        let Some((_, started)) = self.since else {
            if !window.get_voice_time().is_empty() {
                window.set_voice_time(Default::default());
            }
            return;
        };
        window.set_voice_time(elapsed(started.elapsed()).into());
        if self.timer.running() {
            return;
        }
        let weak = window.as_weak();
        self.timer
            .start(TimerMode::Repeated, Duration::from_secs(1), move || {
                if !super::SURFACE_PAUSED.get()
                    && let Some(window) = weak.upgrade()
                {
                    window.set_voice_time(elapsed(started.elapsed()).into());
                }
            });
    }
}

impl Adapter {
    /// Starts timing the call in `room` once it connects, and stops when it
    /// ends; a call that moves to another room starts again.
    pub(super) fn time_call(&mut self, window: &YapfastWindow, room: Option<&str>) {
        let same = match (&self.call_timer.since, room) {
            (Some((timed, _)), Some(room)) => timed == room,
            (None, None) => true,
            _ => false,
        };
        if same {
            return;
        }
        let Some(room) = room else {
            self.call_timer.since = None;
            self.call_timer.timer.stop();
            if !super::SURFACE_PAUSED.get() {
                window.set_voice_time(Default::default());
            }
            return;
        };
        let started = Instant::now();
        self.call_timer.since = Some((room.to_owned(), started));
        if super::SURFACE_PAUSED.get() {
            self.call_timer.timer.stop();
            return;
        }
        window.set_voice_time(elapsed(Duration::ZERO).into());
        let window = window.as_weak();
        self.call_timer
            .timer
            .start(TimerMode::Repeated, Duration::from_secs(1), move || {
                if !super::SURFACE_PAUSED.get()
                    && let Some(window) = window.upgrade()
                {
                    window.set_voice_time(elapsed(started.elapsed()).into());
                }
            });
    }

    /// Arms a 3-minute auto-leave timer strictly while connected alone in a DM call;
    /// cancels immediately when anyone joins, ringing starts, or the call ends.
    pub(super) fn sync_solo_dm_leave(&mut self, window: &YapfastWindow) {
        let solo_room = self
            .app
            .state
            .solo_dm_call()
            .then_some(self.app.state.voice.room.as_deref())
            .flatten();
        if self.call_timer.solo_dm_room.as_deref() == solo_room {
            return;
        }
        self.call_timer.solo_dm_timer.stop();
        self.call_timer.solo_dm_room = solo_room.map(str::to_owned);
        if solo_room.is_some() {
            let weak = window.as_weak();
            let adapter = self.weak.clone();
            self.call_timer
                .solo_dm_timer
                .start(TimerMode::SingleShot, SOLO_DM_LEAVE, move || {
                    if let Some(window) = weak.upgrade() {
                        window.invoke_leave_voice();
                        let notice = super::i18n::tr(
                            "Left the DM call after 3 minutes alone.",
                            "Вы отключены от звонка в ЛС после 3 минут в одиночестве.",
                        );
                        if let Some(adapter) = adapter.upgrade() {
                            adapter.borrow_mut().app.state.notice = Some(notice.to_owned());
                        }
                        window.set_notice(notice.into());
                    }
                });
        }
    }
}

/// `0:42`, `12:05`, or `1:02:03`.
fn elapsed(time: Duration) -> String {
    let seconds = time.as_secs();
    let (hours, minutes, seconds) = (seconds / 3600, seconds / 60 % 60, seconds % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes}:{seconds:02}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shows_minutes_then_hours() {
        assert_eq!(elapsed(Duration::from_secs(42)), "0:42");
        assert_eq!(elapsed(Duration::from_secs(12 * 60 + 5)), "12:05");
        assert_eq!(elapsed(Duration::from_secs(3723)), "1:02:03");
    }
}
