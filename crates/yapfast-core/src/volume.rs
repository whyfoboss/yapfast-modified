//! How loud each person sounds in calls, and their stream's sound, as the
//! gain they play at: 1.0 as they come, 0.0 silent, up to [`MAX`]. People are
//! named as their network does, by Discord user id or Matrix user id. The UI
//! remembers the choices and sets them here; the calls' audio reads them as
//! it plays. Its sliders show them on Discord's scale; see [`from_slider`].
//! The microphone's volume and the speakers' apply to every call on top:
//! everyone plays at their own volume times the speakers'. Muting someone's
//! soundboard here silences the sounds they play, not their voice.

use std::{
    collections::{HashMap, HashSet},
    sync::{
        LazyLock, RwLock,
        atomic::{AtomicBool, AtomicU32, Ordering},
    },
};

use tokio::sync::watch;

/// Twice as loud, for default per-user/stream limits, microphone and speakers.
pub const MAX: f32 = 2.0;
/// Up to 400% on Discord's slider curve (+18 dB ≈ 7.94x gain) when Extended Volume is enabled.
pub const MAX_VOICE: f32 = 8.0;
/// Alias for the 400% extended boost cap shared by both voice and stream playback.
pub const MAX_EXTENDED: f32 = MAX_VOICE;

/// Transparent up to 85% full scale; smoothly saturates peaks above that knee
/// so boosting quiet voices or streams up to 400% avoids harsh hard-clipping buzz.
pub fn soft_clip(total: f32) -> i16 {
    if !total.is_finite() {
        return if total.is_nan() {
            0
        } else if total.is_sign_positive() {
            i16::MAX
        } else {
            i16::MIN
        };
    }
    const LIMIT: f32 = 32767.0;
    const KNEE: f32 = LIMIT * 0.85;
    const HEADROOM: f32 = LIMIT - KNEE;
    let abs = total.abs();
    let limited = if abs <= KNEE {
        total
    } else {
        let excess = abs - KNEE;
        total.signum() * (KNEE + HEADROOM * (excess / (excess + HEADROOM)))
    };
    limited
        .round()
        .clamp(f32::from(i16::MIN), f32::from(i16::MAX)) as i16
}

/// The gain of a slider at `value`, from 0 to 400 (voice) or 200 (stream/devices),
/// as Discord's volume sliders map it: below 100 on a power curve, `(value / 100)^2.8`,
/// so 50 is about -17 dB; above it 6 dB more for each 100, so 200 is about twice as
/// loud and 400 is +18 dB (~7.94x). A linear slider made everything loud: 40 on
/// Discord's is 0.077, not 0.4.
pub fn from_slider(value: f32) -> f32 {
    let share = value.max(0.0) / 100.0;
    if share < 1.0 {
        share.powf(2.8)
    } else {
        10f32.powf((share - 1.0) * 6.0 / 20.0)
    }
}

/// The slider value that plays at `gain`; see [`from_slider`].
pub fn to_slider(gain: f32) -> f32 {
    if gain <= 0.0 {
        0.0
    } else if gain < 1.0 {
        gain.powf(1.0 / 2.8) * 100.0
    } else {
        (20.0 * gain.log10() / 6.0 + 1.0) * 100.0
    }
}

/// A person's voice, or their stream's sound.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Kind {
    Voice,
    Stream,
}

impl Kind {
    /// The gain unless one is chosen: voices as they come, and a stream's
    /// sound at Discord's default of 0.18, about 54 on the slider, since
    /// it's played as loud as the streamer's computer makes it.
    pub fn default_gain(self) -> f32 {
        match self {
            Kind::Voice => 1.0,
            Kind::Stream => 0.18,
        }
    }

    pub fn max_gain(self) -> f32 {
        match self {
            Kind::Voice | Kind::Stream => MAX_EXTENDED,
        }
    }
}

/// The volumes chosen, voices' then streams', by person; looked up by
/// borrowed id, as the calls' audio does for every frame.
static VOLUMES: LazyLock<[RwLock<HashMap<String, f32>>; 2]> = LazyLock::new(Default::default);
/// Those muted for this account alone, as Discord's local mute does.
static MUTED: LazyLock<RwLock<HashSet<String>>> = LazyLock::new(RwLock::default);
/// Those whose soundboard sounds this account doesn't hear.
static SOUNDBOARD_MUTED: LazyLock<RwLock<HashSet<String>>> = LazyLock::new(RwLock::default);
static CHANGED: LazyLock<watch::Sender<u64>> = LazyLock::new(|| watch::channel(0).0);
/// Whether the Extended Volume plugin unlocks 400% boost for voice and stream audio.
static EXTENDED: AtomicBool = AtomicBool::new(false);

/// Enables or disables 400% extended boost for per-user voice and streams,
/// notifying active audio mixers immediately so gains clamp or unlock live.
pub fn set_extended(enabled: bool) {
    if EXTENDED.swap(enabled, Ordering::Relaxed) != enabled {
        CHANGED.send_modify(|changes| *changes += 1);
    }
}

/// Whether the Extended Volume plugin (400% boost) is currently enabled.
pub fn extended() -> bool {
    EXTENDED.load(Ordering::Relaxed)
}

/// Maximum effective linear gain allowed right now for per-user voice and streams.
pub fn effective_max_gain() -> f32 {
    if extended() { MAX_EXTENDED } else { MAX }
}

/// Maximum slider percentage allowed right now for per-user voice and streams.
pub fn effective_max_slider() -> i32 {
    if extended() { 400 } else { 200 }
}

/// The microphone's and the speakers' gains in every call, as f32 bits.
static MICROPHONE: AtomicU32 = AtomicU32::new(1f32.to_bits());
static SPEAKERS: AtomicU32 = AtomicU32::new(1f32.to_bits());

fn volumes(kind: Kind) -> &'static RwLock<HashMap<String, f32>> {
    &VOLUMES[kind as usize]
}

/// Sets how loud `person` sounds; the default gain forgets the choice.
pub fn set(kind: Kind, person: &str, volume: f32) {
    if !volume.is_finite() {
        return;
    }
    let volume = volume.clamp(0.0, kind.max_gain());
    {
        let mut volumes = volumes(kind).write().unwrap();
        if (volume - kind.default_gain()).abs() < f32::EPSILON {
            volumes.remove(person);
        } else {
            volumes.insert(person.to_owned(), volume);
        }
    }
    CHANGED.send_modify(|changes| *changes += 1);
}

/// How loud `person` sounds, safely clamped to [`effective_max_gain`].
pub fn get(kind: Kind, person: &str) -> f32 {
    volumes(kind)
        .read()
        .unwrap()
        .get(person)
        .copied()
        .unwrap_or(kind.default_gain())
        .min(effective_max_gain())
}

/// Mutes `person`'s voice for this account alone, keeping their volume
/// for when they're unmuted, or unmutes them.
pub fn mute(person: &str, muted: bool) {
    let changed = {
        let mut set = MUTED.write().unwrap();
        if muted {
            set.insert(person.to_owned())
        } else {
            set.remove(person)
        }
    };
    if changed {
        CHANGED.send_modify(|changes| *changes += 1);
    }
}

/// Whether `person` is muted for this account alone.
pub fn muted(person: &str) -> bool {
    MUTED.read().unwrap().contains(person)
}

/// Mutes the soundboard sounds `person` plays, for this account alone, or
/// unmutes them; the sounds they play from then on.
pub fn mute_soundboard(person: &str, muted: bool) {
    let mut set = SOUNDBOARD_MUTED.write().unwrap();
    if muted {
        set.insert(person.to_owned());
    } else {
        set.remove(person);
    }
}

/// Whether `person`'s soundboard sounds are muted for this account.
pub fn soundboard_muted(person: &str) -> bool {
    SOUNDBOARD_MUTED.read().unwrap().contains(person)
}

/// How loud `person` plays: as chosen, times the speakers' volume, or
/// silent while muted here.
pub fn heard(kind: Kind, person: &str) -> f32 {
    if kind == Kind::Voice && muted(person) {
        0.0
    } else {
        get(kind, person) * speakers()
    }
}

/// Sets how loud the microphone sends in every call, from 0.0 to [`MAX`].
pub fn set_microphone(gain: f32) {
    if !gain.is_finite() {
        return;
    }
    MICROPHONE.store(gain.clamp(0.0, MAX).to_bits(), Ordering::Relaxed);
}

/// How loud the microphone sends; 1.0, as it comes, unless set.
pub fn microphone() -> f32 {
    f32::from_bits(MICROPHONE.load(Ordering::Relaxed))
}

/// Sets how loud every call plays, from 0.0 to [`MAX`].
pub fn set_speakers(gain: f32) {
    if !gain.is_finite() {
        return;
    }
    let gain = gain.clamp(0.0, MAX).to_bits();
    if SPEAKERS.swap(gain, Ordering::Relaxed) != gain {
        CHANGED.send_modify(|changes| *changes += 1);
    }
}

/// How loud every call plays; 1.0 unless set.
pub fn speakers() -> f32 {
    f32::from_bits(SPEAKERS.load(Ordering::Relaxed))
}

/// Changes whenever a volume or a mute does.
pub fn changes() -> watch::Receiver<u64> {
    CHANGED.subscribe()
}

#[cfg(test)]
pub(crate) struct ExtendedTestGuard {
    _lock: std::sync::MutexGuard<'static, ()>,
}

#[cfg(test)]
impl Drop for ExtendedTestGuard {
    fn drop(&mut self) {
        set_extended(false);
    }
}

#[cfg(test)]
pub(crate) fn with_extended_test_lock(enabled: bool) -> ExtendedTestGuard {
    static EXTENDED_SET: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let lock = EXTENDED_SET.lock().unwrap_or_else(|e| e.into_inner());
    set_extended(enabled);
    ExtendedTestGuard { _lock: lock }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Held by the tests that set the speakers' volume or depend on it.
    static SPEAKERS_SET: std::sync::Mutex<()> = std::sync::Mutex::new(());

    #[test]
    fn remembers_each_persons_voice_and_stream() {
        let _extended = with_extended_test_lock(false);
        let mut changes = changes();
        set(Kind::Voice, "volume-test-1", 0.5);
        set(Kind::Stream, "volume-test-1", 3.0);
        assert!(changes.has_changed().unwrap());
        changes.mark_unchanged();
        assert_eq!(get(Kind::Voice, "volume-test-1"), 0.5);
        assert_eq!(
            get(Kind::Stream, "volume-test-1"),
            MAX,
            "at most twice as loud when Extended Volume is off"
        );
        assert_eq!(
            get(Kind::Voice, "volume-test-2"),
            1.0,
            "unchanged by default"
        );
        set(Kind::Voice, "volume-test-1", 1.0);
        assert_eq!(get(Kind::Voice, "volume-test-1"), 1.0);
        assert!(changes.has_changed().unwrap());
    }

    #[test]
    fn extended_volume_unlocks_400_percent_for_voice_and_stream_and_clamps_when_disabled() {
        let _speakers = SPEAKERS_SET.lock().unwrap();
        let _extended = with_extended_test_lock(true);
        set_speakers(1.0);
        assert_eq!(effective_max_slider(), 400);
        assert_eq!(effective_max_gain(), MAX_EXTENDED);

        let boost_350 = from_slider(350.0);
        let boost_400 = from_slider(400.0);
        assert!(boost_350 > MAX && boost_350 < MAX_EXTENDED);
        assert!(boost_400 > 7.9 && boost_400 <= MAX_EXTENDED);

        set(Kind::Voice, "ext-vol-user", boost_350);
        set(Kind::Stream, "ext-vol-user", boost_400);
        assert!((get(Kind::Voice, "ext-vol-user") - boost_350).abs() < 1e-4);
        assert!((get(Kind::Stream, "ext-vol-user") - boost_400).abs() < 1e-4);
        assert!((heard(Kind::Stream, "ext-vol-user") - boost_400).abs() < 1e-4);

        let mut watch = changes();
        watch.mark_unchanged();
        set_extended(false);
        assert!(
            watch.has_changed().unwrap(),
            "turning off notifies active mixers"
        );
        assert_eq!(effective_max_slider(), 200);
        assert_eq!(get(Kind::Voice, "ext-vol-user"), MAX);
        assert_eq!(get(Kind::Stream, "ext-vol-user"), MAX);
        assert_eq!(heard(Kind::Voice, "ext-vol-user"), MAX);
        assert_eq!(heard(Kind::Stream, "ext-vol-user"), MAX);

        // Soft limiter stays transparent below the knee and saturates smoothly at 400%.
        assert_eq!(soft_clip(10_000.0), 10_000);
        assert_eq!(soft_clip(-10_000.0), -10_000);
        let peak = soft_clip(30_000.0 * boost_400);
        assert!(peak > 30_000 && peak < i16::MAX);
        assert_eq!(soft_clip(-30_000.0 * boost_400), -peak);
    }

    #[test]
    fn a_local_mute_silences_the_voice_and_keeps_its_volume() {
        let _speakers = SPEAKERS_SET.lock().unwrap();
        set(Kind::Voice, "volume-test-3", 0.5);
        let changes = changes();
        mute("volume-test-3", true);
        assert!(changes.has_changed().unwrap());
        assert!(muted("volume-test-3"));
        assert_eq!(heard(Kind::Voice, "volume-test-3"), 0.0);
        assert_eq!(
            heard(Kind::Stream, "volume-test-3"),
            Kind::Stream.default_gain(),
            "their stream plays"
        );
        assert_eq!(
            get(Kind::Voice, "volume-test-3"),
            0.5,
            "the slider keeps it"
        );
        mute("volume-test-3", false);
        assert_eq!(heard(Kind::Voice, "volume-test-3"), 0.5);
    }

    #[test]
    fn muting_the_soundboard_leaves_the_voice() {
        mute_soundboard("volume-test-6", true);
        assert!(soundboard_muted("volume-test-6"));
        assert!(!muted("volume-test-6"), "their voice plays");
        mute_soundboard("volume-test-6", false);
        assert!(!soundboard_muted("volume-test-6"));
    }

    #[test]
    fn the_speakers_volume_scales_everyone() {
        let _speakers = SPEAKERS_SET.lock().unwrap();
        set(Kind::Voice, "volume-test-5", 0.5);
        let changes = changes();
        set_speakers(1.5);
        assert!(changes.has_changed().unwrap(), "calls play it at once");
        assert_eq!(heard(Kind::Voice, "volume-test-5"), 0.75);
        assert_eq!(
            heard(Kind::Stream, "volume-test-5"),
            Kind::Stream.default_gain() * 1.5,
            "streams too"
        );
        assert_eq!(get(Kind::Voice, "volume-test-5"), 0.5, "their own stays");
        set_speakers(1.0);
    }

    #[test]
    fn sliders_follow_discords_curve() {
        let close = |a: f32, b: f32| (a - b).abs() < 1e-3;
        assert_eq!(from_slider(0.0), 0.0, "silent");
        assert!(close(from_slider(100.0), 1.0), "as they come");
        assert!(close(from_slider(50.0), 0.143), "about -17 dB");
        assert!(close(from_slider(40.0), 0.077));
        assert!(close(from_slider(200.0), 1.995), "6 dB louder");
        for value in [1.0, 18.0, 40.0, 99.0, 100.0, 150.0, 200.0] {
            assert!(close(to_slider(from_slider(value)), value), "{value}");
        }
        // A stream's default shows at about 54, as on Discord.
        assert_eq!(to_slider(Kind::Stream.default_gain()).round(), 54.0);
        assert_eq!(get(Kind::Stream, "volume-test-4"), 0.18);
    }

    #[test]
    fn non_finite_values_saturate_in_soft_clip_and_are_ignored_by_setters() {
        let _speakers = SPEAKERS_SET.lock().unwrap();
        let _extended = with_extended_test_lock(true);

        assert_eq!(soft_clip(f32::NAN), 0);
        assert_eq!(soft_clip(f32::INFINITY), i16::MAX);
        assert_eq!(soft_clip(f32::NEG_INFINITY), i16::MIN);

        set(Kind::Voice, "volume-non-finite", 0.75);
        set(Kind::Stream, "volume-non-finite", 0.5);
        set_microphone(1.25);
        set_speakers(1.5);

        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY] {
            set(Kind::Voice, "volume-non-finite", bad);
            set(Kind::Stream, "volume-non-finite", bad);
            set_microphone(bad);
            set_speakers(bad);
        }

        assert_eq!(get(Kind::Voice, "volume-non-finite"), 0.75);
        assert_eq!(get(Kind::Stream, "volume-non-finite"), 0.5);
        assert_eq!(microphone(), 1.25);
        assert_eq!(speakers(), 1.5);
        assert_eq!(heard(Kind::Voice, "volume-non-finite"), 0.75 * 1.5);

        set_microphone(1.0);
        set_speakers(1.0);
    }
}
