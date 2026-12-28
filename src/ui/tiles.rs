//! Which of the call's tiles are on screen, and how large, so a camera's
//! pictures are made only for tiles in sight, at their size; which tile
//! shows large; and what the corner shows while the call is off screen.

use yapfast_core::voice::{Participant, Watching};

/// The call grid's layout, in logical pixels, as `ParticipantGrid` reports it.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Tiles {
    pub columns: u32,
    pub width: f32,
    pub height: f32,
    pub gap: f32,
    /// The first row's top, and how far the grid is scrolled down.
    pub top: f32,
    pub scrolled: f32,
    /// The grid's height on screen.
    pub shown: f32,
    /// The tile shown large, and its size; the rows hold the others.
    pub focused: Option<usize>,
    pub focus_width: f32,
    pub focus_height: f32,
}

impl Tiles {
    /// The size in pixels the tile at `index` shows at, if any of it is in
    /// sight. `index` counts the tiles before it, such as a shared screen.
    pub(super) fn shown_at(&self, index: usize, scale: f32) -> Option<(u32, u32)> {
        let pixels = |side: f32| ((side * scale).round() as u32).max(2);
        let index = match self.focused {
            Some(focused) if index == focused => {
                return (self.focus_width > 0.0 && self.focus_height > 0.0)
                    .then(|| (pixels(self.focus_width), pixels(self.focus_height)));
            }
            Some(focused) if index > focused => index - 1,
            _ => index,
        };
        if self.columns == 0 || self.width <= 0.0 || self.height <= 0.0 {
            return None;
        }
        let row = (index / self.columns as usize) as f32;
        let top = self.top + row * (self.height + self.gap) - self.scrolled;
        let in_sight = top < self.shown && top + self.height > 0.0;
        in_sight.then(|| (pixels(self.width), pixels(self.height)))
    }
}

/// A weak handle distinguishes a replacement stream with the same user id.
pub(super) struct Surface {
    room: Option<String>,
    session: u64,
    id: String,
    watched: bool,
    source: Option<std::sync::Weak<yapfast_core::frames::Frames>>,
}

impl Surface {
    fn frames<'a>(
        voice: &'a yapfast_core::voice::State,
        id: &str,
    ) -> Option<&'a std::sync::Arc<yapfast_core::frames::Frames>> {
        if id == "__local__" {
            Some(&voice.sharing.as_ref()?.frames)
        } else {
            voice
                .watching
                .iter()
                .find(|w| w.user == id)?
                .frames
                .as_ref()
        }
    }
    pub(super) fn new(voice: &yapfast_core::voice::State, id: &str, watched: bool) -> Self {
        Self {
            room: voice.room.clone(),
            session: voice.media.session,
            id: id.into(),
            watched,
            source: Self::frames(voice, id).map(std::sync::Arc::downgrade),
        }
    }
    pub(super) fn alive(&self, voice: &yapfast_core::voice::State, id: &str) -> bool {
        self.id == id
            && voice.media.session == self.session
            && voice.room == self.room
            && self.room.is_some()
            && (if id == "__local__" {
                voice.sharing.is_some()
            } else {
                voice.watching.iter().any(|w| w.user == id) == self.watched
                    && voice
                        .participants
                        .iter()
                        .any(|p| p.id == id && (self.watched || p.streaming))
            })
            && self.source.as_ref().map(|s| s.as_ptr())
                == Self::frames(voice, id).map(std::sync::Arc::as_ptr)
    }
}

/// The tile the call shows large, as a click on it chose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Focus {
    /// Someone's tile, by participant id: their camera, or their picture.
    Person(String),
    /// Someone's stream, in its own tile.
    Stream(String),
    /// This account's shared screen.
    OwnScreen,
}

/// What shows in a corner while the call is off screen.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pip {
    None,
    Watched,
    Shared,
    /// The camera of the participant at this index.
    Camera(usize),
}

/// The call's tiles in order: this account's shared screen leads, then the
/// remote streams in tiles of their own (watched-only in server channels, or
/// all active remote streams in DM/group calls without auto-subscribing), then
/// everyone.
#[derive(Clone, Copy)]
pub(super) struct Stage<'a> {
    pub participants: &'a [Participant],
    pub sharing: bool,
    pub watching: &'a [Watching],
    pub include_unwatched_streams: bool,
}

impl Stage<'_> {
    /// The streams with tiles of their own, as indexes of their participants.
    pub(super) fn streams(&self) -> impl Iterator<Item = usize> + '_ {
        self.participants
            .iter()
            .enumerate()
            .filter(|(_, person)| {
                person.streaming
                    && !person.local
                    && (self.include_unwatched_streams
                        || self.watching.iter().any(|watch| watch.user == person.id))
            })
            .map(|(index, _)| index)
    }

    /// How many tiles come before the participants' own.
    pub(super) fn before(&self) -> usize {
        usize::from(self.sharing) + self.streams().count()
    }

    fn index(&self, id: &str) -> Option<usize> {
        self.participants.iter().position(|person| person.id == id)
    }

    /// The place of the tile `focus` shows, if it's in the call.
    pub(super) fn slot(&self, focus: &Focus) -> Option<usize> {
        match focus {
            Focus::OwnScreen => self.sharing.then_some(0),
            Focus::Person(id) => Some(self.before() + self.index(id)?),
            Focus::Stream(id) => {
                let person = self.index(id)?;
                self.streams()
                    .position(|stream| stream == person)
                    .map(|stream| usize::from(self.sharing) + stream)
            }
        }
    }

    /// The tile shown large in Focus mode: the explicitly focused tile when it
    /// is still present, else this account's shared screen, else the primary
    /// watched stream (or the first active watched stream in stage order).
    /// Matches `ParticipantGrid.large-slot` in `ui/voice.slint`.
    pub(super) fn large_focus(
        &self,
        focus: Option<&Focus>,
        primary_watching: Option<&str>,
    ) -> Option<Focus> {
        if let Some(focus) = focus
            && self.slot(focus).is_some()
        {
            return Some(focus.clone());
        }
        if self.sharing {
            return Some(Focus::OwnScreen);
        }
        if let Some(user) = primary_watching {
            let candidate = Focus::Stream(user.to_owned());
            if self.slot(&candidate).is_some() {
                return Some(candidate);
            }
        }
        self.streams()
            .find(|&person| {
                let id = &self.participants[person].id;
                self.watching.iter().any(|watch| &watch.user == id)
            })
            .map(|person| Focus::Stream(self.participants[person].id.clone()))
    }

    /// What a click on the tile at `slot` shows large.
    pub(super) fn focus_at(&self, slot: usize) -> Option<Focus> {
        let sharing = usize::from(self.sharing);
        if slot < sharing {
            return Some(Focus::OwnScreen);
        }
        let before = self.before();
        if slot < before {
            let person = self.streams().nth(slot - sharing)?;
            return Some(Focus::Stream(self.participants[person].id.clone()));
        }
        let person = self.participants.get(slot - before)?;
        let id = person.id.clone();
        Some(Focus::Person(id))
    }

    /// What the corner shows: what's large, if it moves; else the stream
    /// watched or shared; else the first camera of someone else.
    pub(super) fn pip(&self, focus: Option<&Focus>, watching: Option<&str>) -> Pip {
        match focus {
            Some(Focus::OwnScreen) if self.sharing => return Pip::Shared,
            Some(Focus::Stream(id)) if watching == Some(id.as_str()) => return Pip::Watched,
            Some(Focus::Person(id)) => {
                if let Some(person) = self.index(id)
                    && self.participants[person].video.is_some()
                {
                    return Pip::Camera(person);
                }
            }
            _ => {}
        }
        if watching.is_some() {
            Pip::Watched
        } else if self.sharing {
            Pip::Shared
        } else {
            self.participants
                .iter()
                .position(|person| !person.local && person.video.is_some())
                .map_or(Pip::None, Pip::Camera)
        }
    }

    /// The place of the tile the corner shows, which a click on it shows large.
    pub(super) fn pip_slot(&self, pip: Pip, watching: Option<&str>) -> Option<usize> {
        match pip {
            Pip::None => None,
            Pip::Watched => self.slot(&Focus::Stream(watching?.to_owned())),
            Pip::Shared => self.slot(&Focus::OwnScreen),
            Pip::Camera(person) => Some(self.before() + person),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_tiles_in_sight_are_shown() {
        let tiles = Tiles {
            columns: 2,
            width: 300.0,
            height: 168.75,
            gap: 12.0,
            top: 24.0,
            scrolled: 0.0,
            shown: 380.0,
            ..Tiles::default()
        };
        assert_eq!(tiles.shown_at(0, 2.0), Some((600, 338)));
        assert!(tiles.shown_at(3, 1.0).is_some(), "the second row shows");
        assert_eq!(tiles.shown_at(4, 1.0), None, "the third starts below");
        let scrolled = Tiles {
            scrolled: 220.0,
            ..tiles
        };
        assert_eq!(scrolled.shown_at(0, 1.0), None, "scrolled away");
        assert!(scrolled.shown_at(4, 1.0).is_some());
        assert_eq!(Tiles::default().shown_at(0, 1.0), None);
    }

    #[test]
    fn the_focused_tile_shows_large_and_the_others_in_its_rows() {
        let tiles = Tiles {
            columns: 3,
            width: 192.0,
            height: 108.0,
            gap: 12.0,
            top: 500.0,
            scrolled: 0.0,
            shown: 600.0,
            focused: Some(1),
            focus_width: 800.0,
            focus_height: 450.0,
        };
        assert_eq!(tiles.shown_at(1, 1.0), Some((800, 450)));
        assert_eq!(tiles.shown_at(0, 1.0), Some((192, 108)));
        assert_eq!(tiles.shown_at(3, 1.0), Some((192, 108)), "third in the row");
        assert_eq!(tiles.shown_at(4, 1.0), None, "the second row is below");
        let alone = Tiles {
            columns: 0,
            ..tiles
        };
        assert_eq!(alone.shown_at(1, 1.0), Some((800, 450)));
        assert_eq!(alone.shown_at(0, 1.0), None, "full screen shows one");
    }

    fn person(id: &str, local: bool, streaming: bool, filming: bool) -> Participant {
        Participant {
            id: id.into(),
            user: id.into(),
            person: id.into(),
            local,
            muted: false,
            deafened: false,
            server_muted: false,
            server_deafened: false,
            speaking: false,
            connected: true,
            problem: None,
            streaming,
            video: filming.then(yapfast_core::picture::Feed::new),
            avatar: None,
            color: None,
        }
    }

    fn watching(id: &str) -> Watching {
        Watching {
            user: id.into(),
            name: id.into(),
            opening: true,
            frames: None,
            viewers: vec![],
        }
    }

    #[test]
    fn only_watched_streams_have_separate_tiles() {
        let people = [
            person("me", true, true, true),
            person("ana", false, true, false),
            person("bo", false, true, true),
            person("cy", false, false, true),
        ];
        let watching = [watching("ana")];
        let stage = Stage {
            participants: &people,
            sharing: true,
            watching: &watching,
            include_unwatched_streams: false,
        };
        assert_eq!(stage.streams().collect::<Vec<_>>(), [1]);
        assert_eq!(stage.before(), 2);
        assert_eq!(stage.slot(&Focus::OwnScreen), Some(0));
        assert_eq!(stage.slot(&Focus::Stream("bo".into())), None);
        assert_eq!(
            stage.slot(&Focus::Stream("ana".into())),
            Some(1),
            "separate from her participant tile"
        );
        assert_eq!(
            stage.slot(&Focus::Stream("cy".into())),
            None,
            "not streaming"
        );
        assert_eq!(stage.slot(&Focus::Person("cy".into())), Some(5));
        for slot in 0..6 {
            let focus = stage.focus_at(slot).unwrap();
            assert_eq!(stage.slot(&focus), Some(slot), "{focus:?}");
        }
        assert_eq!(stage.focus_at(3), Some(Focus::Person("ana".into())));
        assert_eq!(stage.focus_at(6), None);
    }

    #[test]
    fn the_corner_shows_what_is_large_or_else_a_stream_or_a_camera() {
        let people = [
            person("me", true, false, true),
            person("ana", false, true, false),
            person("cy", false, false, true),
        ];
        let watching = [watching("ana")];
        let stage = Stage {
            participants: &people,
            sharing: false,
            watching: &watching,
            include_unwatched_streams: false,
        };
        let cy = Focus::Person("cy".into());
        assert_eq!(stage.pip(Some(&cy), Some("ana")), Pip::Camera(2));
        assert_eq!(stage.pip(None, Some("ana")), Pip::Watched);
        assert_eq!(stage.pip_slot(Pip::Watched, Some("ana")), Some(0));
        assert_eq!(
            stage.pip(None, None),
            Pip::Camera(2),
            "not this account's own"
        );
        let sharing = Stage {
            sharing: true,
            ..stage
        };
        assert_eq!(
            sharing.pip(Some(&Focus::OwnScreen), Some("ana")),
            Pip::Shared
        );
        assert_eq!(sharing.pip_slot(Pip::Shared, None), Some(0));
    }

    #[test]
    fn strip_layout_keeps_all_participants_visible_even_with_four_plus_users() {
        // Go Live stream in focus (slot 0) + 4 participant tiles (slots 1..=4) in the bottom strip.
        let strip = Tiles {
            columns: 5,
            width: 140.0,
            height: 82.0,
            gap: 8.0,
            top: 510.0,
            scrolled: 0.0,
            shown: 600.0,
            focused: Some(0),
            focus_width: 900.0,
            focus_height: 490.0,
        };
        assert_eq!(strip.shown_at(0, 1.0), Some((900, 490)));
        for slot in 1..=4 {
            assert_eq!(
                strip.shown_at(slot, 1.0),
                Some((140, 82)),
                "strip participant slot {slot} must stay visible"
            );
        }

        // Fullscreen mode (`columns == 0`) focuses a single webcam and pauses background feeds.
        let full_webcam = Tiles {
            columns: 0,
            width: 0.0,
            height: 0.0,
            focused: Some(3),
            focus_width: 1280.0,
            focus_height: 720.0,
            ..strip
        };
        assert_eq!(full_webcam.shown_at(3, 1.0), Some((1280, 720)));
        for other in [0, 1, 2, 4] {
            assert_eq!(full_webcam.shown_at(other, 1.0), None);
        }
    }

    #[test]
    fn large_focus_matches_stage_when_sharing_and_watching_simultaneously() {
        let people = [
            person("me", true, true, false),
            person("ana", false, true, false),
            person("bo", false, true, false),
        ];
        let watching = [watching("ana"), watching("bo")];
        let stage = Stage {
            participants: &people,
            sharing: true,
            watching: &watching,
            include_unwatched_streams: false,
        };
        // With no explicit focus while sharing + watching, Your screen (slot 0) is large.
        assert_eq!(stage.large_focus(None, Some("ana")), Some(Focus::OwnScreen));
        assert_eq!(stage.slot(&Focus::OwnScreen), Some(0));
        // Explicit focus on Ana's stream overrides Your screen.
        let ana = Focus::Stream("ana".into());
        assert_eq!(stage.large_focus(Some(&ana), Some("ana")), Some(ana));
        // Stale focus falls back to OwnScreen when sharing, or primary watched when not sharing.
        let stale = Focus::Stream("gone".into());
        assert_eq!(
            stage.large_focus(Some(&stale), Some("ana")),
            Some(Focus::OwnScreen)
        );
        let watch_only = Stage {
            sharing: false,
            ..stage
        };
        assert_eq!(
            watch_only.large_focus(None, Some("bo")),
            Some(Focus::Stream("bo".into()))
        );
        assert_eq!(
            watch_only.large_focus(Some(&stale), Some("ana")),
            Some(Focus::Stream("ana".into()))
        );
    }

    #[test]
    fn dm_call_stage_gives_unwatched_streams_dedicated_tiles_without_auto_focusing() {
        let people = [
            person("me", true, false, false),
            person("ana", false, true, false),
            person("bo", false, false, false),
        ];
        let stage = Stage {
            participants: &people,
            sharing: false,
            watching: &[],
            include_unwatched_streams: true,
        };
        // Ana's available unwatched stream gets dedicated slot 0, while Ana's participant tile stays separate.
        assert_eq!(stage.streams().collect::<Vec<_>>(), [1]);
        assert_eq!(stage.before(), 1);
        assert_eq!(stage.slot(&Focus::Stream("ana".into())), Some(0));
        assert_eq!(stage.slot(&Focus::Person("ana".into())), Some(2));
        // Unwatched stream must NOT be auto-focused in Focus mode.
        assert_eq!(stage.large_focus(None, None), None);
    }
}
