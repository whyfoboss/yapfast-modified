//! Persistent controls only. Audio buffers and authorizations belong to a single call.
use serde::{Deserialize, Serialize};
pub const PAD_COUNT: i32 = 30;

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct VideoFx {
    pub enabled: bool,
    pub bypass: bool,
    pub fps: i32,
    /// With width zero, height is an aspect-preserving cap. Otherwise the
    /// output has exactly these dimensions, independent of the source ratio.
    pub width: i32,
    pub height: i32,
    pub damage: i32,
    pub compression: i32,
    pub bleed: i32,
    pub repeat: bool,
    pub pixels: bool,
    pub block: i32,
    pub blur: bool,
    pub softness: i32,
    pub scale: i32,
    pub light: i32,
    pub contrast: i32,
    pub gamma: i32,
    pub saturation: i32,
    pub temperature: i32,
    pub levels: i32,
    pub detail: i32,
    pub preset: i32,
}
impl Default for VideoFx {
    fn default() -> Self {
        Self {
            enabled: false,
            bypass: false,
            fps: 0,
            width: 0,
            height: 0,
            damage: 0,
            compression: 45,
            bleed: 25,
            repeat: false,
            pixels: false,
            block: 18,
            blur: false,
            softness: 30,
            scale: 100,
            light: 100,
            contrast: 100,
            gamma: 100,
            saturation: 100,
            temperature: 0,
            levels: 256,
            detail: 0,
            preset: 0,
        }
    }
}
impl VideoFx {
    pub fn validated(mut self) -> Self {
        self.fps = self.fps.clamp(0, 60);
        if self.width != 0 {
            if !(64..=3840).contains(&self.width)
                || !(64..=2160).contains(&self.height)
                || (self.width | self.height) & 1 != 0
            {
                self.width = 0;
                self.height = 0;
            }
        } else if !matches!(self.height, 0 | 144 | 360 | 480 | 720 | 1080) {
            self.height = 0;
        }
        self.damage = self.damage.clamp(0, 2);
        self.compression = self.compression.clamp(0, 100);
        self.bleed = self.bleed.clamp(0, 100);
        self.block = self.block.clamp(0, 96);
        self.softness = self.softness.clamp(0, 100);
        self.scale = self.scale.clamp(5, 100);
        self.light = self.light.clamp(10, 200);
        self.contrast = self.contrast.clamp(0, 200);
        self.gamma = self.gamma.clamp(20, 250);
        self.saturation = self.saturation.clamp(0, 200);
        self.temperature = self.temperature.clamp(-100, 100);
        self.levels = self.levels.clamp(3, 256);
        self.detail = self.detail.clamp(0, 100);
        self.preset = self.preset.clamp(0, 6);
        self
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct StudioFx {
    pub enabled: bool,
    pub preset: i32,
    pub custom: bool,
    pub drive: i32,
    pub bass: i32,
    pub pitch: i32,
    pub crush: i32,
    pub robot: i32,
    pub wobble: i32,
    pub echo: i32,
    pub delay: i32,
    pub stutter: i32,
    pub loss: i32,
    pub output: i32,
    pub pads: i32,
    pub tone: i32,
    pub beep: i32,
    pub favorites: i32,
}
impl Default for StudioFx {
    fn default() -> Self {
        Self {
            enabled: false,
            preset: 0,
            custom: false,
            drive: 0,
            bass: 0,
            pitch: 0,
            crush: 0,
            robot: 0,
            wobble: 0,
            echo: 0,
            delay: 160,
            stutter: 0,
            loss: 0,
            output: 100,
            pads: 70,
            tone: 880,
            beep: 50,
            favorites: 0,
        }
    }
}
impl StudioFx {
    pub fn validated(mut self) -> Self {
        self.preset = self.preset.clamp(0, 11);
        self.drive = self.drive.clamp(0, 30);
        self.bass = self.bass.clamp(0, 100);
        self.pitch = self.pitch.clamp(-12, 12);
        self.crush = self.crush.clamp(0, 100);
        self.robot = self.robot.clamp(0, 100);
        self.wobble = self.wobble.clamp(0, 100);
        self.echo = self.echo.clamp(0, 90);
        self.delay = self.delay.clamp(35, 800);
        self.stutter = self.stutter.clamp(0, 100);
        self.loss = self.loss.clamp(0, 100);
        self.output = self.output.clamp(0, 150);
        self.pads = self.pads.clamp(0, 100);
        self.tone = self.tone.clamp(220, 1800);
        self.beep = self.beep.clamp(0, 100);
        self.favorites = self.favorites.clamp(0, (1 << PAD_COUNT) - 1);
        self
    }
}
#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct CallFx {
    pub echo: bool,
    pub monitor_self: bool,
    pub monitor_echo: bool,
    pub delay: i32,
    pub level: i32,
    pub game: bool,
    pub mic: bool,
    pub people: bool,
    pub chosen: bool,
}
impl Default for CallFx {
    fn default() -> Self {
        Self {
            echo: false,
            monitor_self: false,
            monitor_echo: false,
            delay: 800,
            level: 65,
            game: true,
            mic: false,
            people: false,
            chosen: false,
        }
    }
}
impl CallFx {
    pub fn validated(mut self) -> Self {
        self.delay = self.delay.clamp(200, 3000);
        self.level = self.level.clamp(0, 100);
        self
    }
}

impl VideoFx {
    /// Quick looks remain ordinary editable controls; reset only the requested group.
    pub fn preset(self, id: i32) -> Self {
        let plain = Self {
            enabled: self.enabled,
            width: if id == 0 { 0 } else { self.width },
            height: if id == 0 { 0 } else { self.height },
            ..Self::default()
        };
        match id {
            1 => Self {
                fps: 7,
                damage: 1,
                compression: 84,
                bleed: 68,
                scale: 35,
                detail: 35,
                preset: 1,
                ..plain
            },
            2 => Self {
                fps: 10,
                damage: 2,
                compression: 95,
                bleed: 96,
                repeat: true,
                scale: 100,
                light: 78,
                gamma: 88,
                levels: 8,
                saturation: 148,
                contrast: 122,
                detail: 86,
                preset: 2,
                ..plain
            },
            3 => Self {
                light: 57,
                preset: 3,
                ..plain
            },
            4 => Self {
                saturation: 0,
                preset: 4,
                ..plain
            },
            5 => Self {
                damage: 0,
                compression: plain.compression,
                bleed: plain.bleed,
                repeat: false,
                preset: 0,
                ..self
            },
            6 => Self {
                scale: 100,
                light: 100,
                contrast: 100,
                gamma: 100,
                saturation: 100,
                temperature: 0,
                levels: 256,
                detail: 0,
                preset: 0,
                ..self
            },
            _ => plain,
        }
    }
    pub fn rate(self, normal: u32) -> u32 {
        if self.enabled && !self.bypass && self.fps > 0 {
            self.fps.clamp(1, 60) as u32
        } else {
            normal.clamp(1, 60)
        }
    }
    pub fn filters(self) -> bool {
        (self.enabled && !self.bypass && self.height > 0) || self.pixel_effects()
    }
    pub fn pixel_effects(self) -> bool {
        self.enabled
            && !self.bypass
            && (self.damage != 0
                || self.pixels && self.block > 0
                || self.blur && self.softness > 0
                || self.scale != 100
                || self.detail != 0
                || self.levels != 256
                || self.light != 100
                || self.contrast != 100
                || self.gamma != 100
                || self.saturation != 100
                || self.temperature != 0)
    }
}
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Preferences {
    pub video: VideoFx,
    pub studio: StudioFx,
    pub call: CallFx,
}
impl Preferences {
    pub fn validated(self) -> Self {
        Self {
            video: self.video.validated(),
            studio: self.studio.validated(),
            call: self.call.validated(),
        }
    }
}

static CURRENT: std::sync::LazyLock<tokio::sync::watch::Sender<Preferences>> =
    std::sync::LazyLock::new(|| tokio::sync::watch::channel(Preferences::default()).0);
pub fn set(prefs: Preferences) {
    let new = prefs.validated();
    CURRENT.send_if_modified(|p| {
        if *p == new {
            false
        } else {
            *p = new;
            true
        }
    });
}
pub fn current() -> Preferences {
    *CURRENT.borrow()
}
#[cfg(feature = "discord")]
pub(crate) fn changes() -> tokio::sync::watch::Receiver<Preferences> {
    CURRENT.subscribe()
}

#[cfg(feature = "discord")]
static STATUS_NOTIFY: std::sync::LazyLock<tokio::sync::Notify> =
    std::sync::LazyLock::new(tokio::sync::Notify::new);
#[cfg(feature = "discord")]
pub(crate) fn status_notify() -> &'static tokio::sync::Notify {
    &STATUS_NOTIFY
}
#[cfg(feature = "discord")]
pub(crate) fn notify_status() {
    STATUS_NOTIFY.notify_one();
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Status {
    pub session: u64,
    pub relay: u64,
    pub beat: i32,
    pub pad: i32,
    pub censor: bool,
}
#[derive(Clone, Copy, Debug)]
pub enum Action {
    Relay(u64),
    Pad(i32),
    Preview(i32),
    Censor(bool),
    Stop,
    Bypass,
}
static METER: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
pub fn level() -> i32 {
    METER.load(std::sync::atomic::Ordering::Relaxed) as i32
}
#[cfg(feature = "discord")]
pub(crate) fn measure(value: f32) {
    METER.store(
        (value * 100.).clamp(0., 100.) as u32,
        std::sync::atomic::Ordering::Relaxed,
    );
}

impl StudioFx {
    pub fn choose(&mut self, id: i32) {
        let old = *self;
        *self = Self {
            enabled: old.enabled,
            preset: id.clamp(0, 11),
            pads: old.pads,
            tone: old.tone,
            beep: old.beep,
            favorites: old.favorites,
            ..Self::default()
        };
        match self.preset {
            1 => {
                self.drive = 9;
                self.crush = 20;
            }
            2 => {
                self.pitch = -5;
                self.bass = 90;
                self.drive = 17;
                self.wobble = 60;
            }
            3 => {
                self.pitch = -8;
                self.drive = 6;
                self.bass = 70;
                self.echo = 28;
            }
            4 => self.pitch = 8,
            5 => self.robot = 88,
            6 => {
                self.stutter = 80;
                self.loss = 55;
                self.crush = 33;
            }
            7 => {
                self.echo = 56;
                self.delay = 68;
                self.bass = 55;
            }
            8 => {
                self.wobble = 32;
                self.crush = 30;
                self.drive = 3;
            }
            9 => {
                self.robot = 42;
                self.pitch = 5;
                self.wobble = 92;
            }
            10 => {
                self.echo = 74;
                self.delay = 380;
            }
            11 => self.crush = 94,
            _ => {}
        }
    }
}
