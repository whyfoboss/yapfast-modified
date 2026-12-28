//! Single-call audio. Only the sender clock drains these sources.
use crate::{
    conversation::History,
    media_fx::{self, Action, Preferences, Status, StudioFx},
    volume,
};
use std::{
    collections::VecDeque,
    f32::consts::TAU,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};
const N: usize = 960;
const HZ: f32 = 48000.;
static FENCE: AtomicU64 = AtomicU64::new(0);
static SESSION: AtomicU64 = AtomicU64::new(1);
pub fn fence() -> u64 {
    FENCE.load(Ordering::Acquire)
}
fn limit(x: f32) -> f32 {
    volume::soft_clip(x * 32767.) as f32 / 32767.
}
fn permitted() -> bool {
    !crate::push_to_talk::muting() && (!crate::push_to_talk::on() || crate::push_to_talk::held())
}

#[derive(Default)]
pub struct Bus {
    pub status: Status,
    pub history: History,
    pub feedback: bool,
    prefs: Preferences,
    allowed: bool,
    relay_id: String,
    delay: VecDeque<(Instant, Box<[f32; N]>)>,
    recent: VecDeque<(Instant, [f32; 32])>,
    repeats: u8,
    voice: Voice,
    pads: Pads,
    monitor: Pads,
    // The speaker tick consumes at most one outgoing block. Never queue a delayed
    // monitor behind a stalled device or feed its samples back into capture.
    sidetone: Vec<f32>,
    tone_phase: f32,
}

impl Bus {
    pub fn reset(&mut self) {
        self.stop();
        *self = Self::default();
        self.status.session = SESSION.fetch_add(1, Ordering::Relaxed);
        media_fx::measure(0.);
    }
    pub fn configure(&mut self, p: Preferences, allowed: bool, record: bool) {
        if self.prefs.call.monitor_self != p.call.monitor_self
            || self.prefs.call.monitor_echo != p.call.monitor_echo
        {
            self.sidetone.clear();
        }
        if self.allowed && !allowed {
            self.stop();
        }
        self.allowed = allowed;
        if self.status.relay != 0 && !p.call.echo {
            self.relay(0);
        }
        if self.prefs.call.delay != p.call.delay {
            self.delay.clear();
        }
        if !p.studio.enabled && self.prefs.studio.enabled {
            self.bypass();
        }
        if p.studio.preset != self.prefs.studio.preset {
            self.voice = Voice::default();
        }
        self.history.configure(record, p.call);
        self.prefs = p;
    }
    fn relay(&mut self, id: u64) {
        self.sidetone.clear();
        if self.status.relay != id {
            self.status.relay = id;
            media_fx::notify_status();
        }
        self.relay_id = if id == 0 {
            String::new()
        } else {
            id.to_string()
        };
        self.delay.clear();
        self.recent.clear();
        self.repeats = 0;
    }
    fn censor(&mut self, down: bool) {
        if self.status.censor != down {
            self.sidetone.clear();
            self.status.censor = down;
            FENCE.fetch_add(1, Ordering::AcqRel);
            self.voice = Voice::default();
            self.tone_phase = 0.;
            media_fx::notify_status();
        }
    }
    fn bypass(&mut self) {
        self.sidetone.clear();
        self.censor(false);
        self.pads = Pads::default();
        self.monitor = Pads::default();
        self.voice = Voice::default();
        if self.status.beat != 0 || self.status.pad != 0 {
            self.status.beat = 0;
            self.status.pad = 0;
            media_fx::notify_status();
        }
    }
    pub fn stop(&mut self) {
        self.bypass();
        self.relay(0);
    }
    pub fn act(&mut self, action: Action) {
        let p = self.prefs;
        match action {
            Action::Relay(0) => self.relay(0),
            Action::Bypass => self.bypass(),
            Action::Censor(false) => self.censor(false),
            Action::Stop => {
                self.sidetone.clear();
                self.pads = Pads::default();
                self.monitor = Pads::default();
                if self.status.beat != 0 || self.status.pad != 0 {
                    self.status.beat = 0;
                    self.status.pad = 0;
                    media_fx::notify_status();
                }
            }
            Action::Preview(id) if p.studio.enabled => self.monitor.play(id),
            _ if !self.allowed => (),
            Action::Relay(id) if p.call.echo && !volume::muted(&id.to_string()) => self.relay(id),
            Action::Censor(true) if p.studio.enabled && permitted() => self.censor(true),
            Action::Pad(id) if p.studio.enabled && permitted() => self.pads.play(id),
            _ => (),
        }
    }

    pub fn hear(&mut self, voices: &[(u64, &[i16])], now: Instant) {
        if self.history.people() {
            let mut mix = [0.; N];
            for (id, pcm) in voices {
                let gain = volume::heard(volume::Kind::Voice, &id.to_string()) / 65536.;
                for (dst, lr) in mix.iter_mut().zip(pcm.chunks_exact(2)) {
                    *dst += (lr[0] as f32 + lr[1] as f32) * gain;
                }
            }
            self.history.push(now, false, &mix);
        }
        let id = self.status.relay;
        if id == 0 {
            return;
        }
        if !self.allowed || volume::muted(&self.relay_id) {
            self.relay(0);
            return;
        }
        if !permitted() {
            self.delay.clear();
            return;
        }
        if let Some((_, pcm)) = voices.iter().find(|(uid, _)| *uid == id) {
            let mut block = Box::new([0.; N]);
            for (x, lr) in block.iter_mut().zip(pcm.chunks_exact(2)) {
                *x = (lr[0] as f32 + lr[1] as f32) / 65536.;
            }
            if self.delay.len() >= 152 {
                self.delay.pop_front();
            }
            self.delay.push_back((now, block));
        }
    }

    fn delayed(&mut self, now: Instant) -> Option<Box<[f32; N]>> {
        if self.status.relay == 0 {
            return None;
        }
        if volume::muted(&self.relay_id) {
            self.relay(0);
            return None;
        }
        let delay = self.prefs.call.delay as u128;
        // Sender and playback use the same 20 ms clock. Small scheduling jitter
        // must not turn two due blocks into one or insert silence between them.
        while let Some((t, _)) = self.delay.front() {
            let age = now.saturating_duration_since(*t).as_millis();
            if age + 9 < delay {
                return None;
            }
            if age < delay + 40 {
                break;
            }
            self.delay.pop_front();
        }
        let (_, block) = self.delay.pop_front()?;
        // Match a recurring speech envelope against the last few seconds.
        let mut mark = [0.; 32];
        for (v, part) in mark.iter_mut().zip(block.chunks_exact(30)) {
            *v = part.iter().map(|s| s.abs()).sum::<f32>() / 30.;
        }
        let mean = mark.iter().sum::<f32>() / 32.;
        for x in &mut mark {
            *x -= mean;
        }
        let norm = mark.iter().map(|v| v * v).sum::<f32>().sqrt();
        if norm > 0.02 {
            for x in &mut mark {
                *x /= norm;
            }
            let repeated = self.recent.iter().any(|(at, a)| {
                now.saturating_duration_since(*at).as_millis() >= delay
                    && a.iter().zip(mark).map(|(x, y)| x * y).sum::<f32>() > 0.97
            });
            self.repeats = if repeated { self.repeats + 1 } else { 0 };
            if self.repeats >= 10 {
                self.relay(0);
                self.feedback = true;
                media_fx::notify_status();
                return None;
            }
            if self.recent.len() == 320 {
                self.recent.pop_front();
            }
            self.recent.push_back((now, mark));
        }
        Some(block)
    }

    pub fn send(&mut self, pcm: &mut [f32], playing: bool, now: Instant) -> bool {
        self.sidetone.clear();
        let p = self.prefs.studio;
        let active = p.enabled || self.status.relay != 0 || self.history.mic();
        if !active {
            return playing;
        }
        if !self.allowed || !permitted() {
            self.delay.clear();
            self.bypass();
            pcm.fill(0.);
            media_fx::measure(0.);
            return false;
        }
        let echo = self.delayed(now);
        let hear_self = p.enabled && self.prefs.call.monitor_self;
        let hear_echo = echo.is_some() && self.prefs.call.monitor_echo;
        if hear_self || hear_echo {
            self.sidetone.resize(N, 0.);
        }
        let censored = self.status.censor;
        let mut own = [0.; N];
        let mut level = 0f32;
        let mut sending = playing;
        let process = p.enabled && !censored && (p.preset != 0 || p.custom || p.output != 100);
        if process {
            self.voice.prepare(p);
        }
        for (i, lr) in pcm.chunks_exact_mut(2).take(N).enumerate() {
            let mut dry = if playing && !censored { lr[0] } else { 0. };
            if censored {
                dry = self.tone_phase.sin() * p.beep as f32 * 0.004;
                self.tone_phase = (self.tone_phase + TAU * p.tone as f32 / HZ) % TAU;
            } else if process {
                dry = self.voice.sample(dry, p);
            }
            if p.enabled {
                dry += self.pads.sample(p);
            }
            own[i] = dry;
            let repeated = echo
                .as_ref()
                .map_or(0., |v| v[i] * self.prefs.call.level as f32 / 100.);
            if hear_self || hear_echo {
                self.sidetone[i] =
                    (if hear_self { dry } else { 0. }) + (if hear_echo { repeated } else { 0. });
            }
            let out = dry + repeated;
            level = level.max(out.abs());
            if process || censored || out != lr[0] || !playing {
                lr.fill(limit(out));
            }
        }
        sending |= level > 0.0001;
        if self.history.mic() {
            self.history.push(now, true, &own);
        }
        if self.status.beat != self.pads.beat || self.status.pad != self.pads.hit {
            self.status.beat = self.pads.beat;
            self.status.pad = self.pads.hit;
            media_fx::notify_status();
        }
        if p.enabled {
            media_fx::measure(level);
        }
        sending
    }
    pub fn preview(&mut self, out: &mut [i16]) {
        if !self.sidetone.is_empty()
            && (!permitted() || (!self.relay_id.is_empty() && volume::muted(&self.relay_id)))
        {
            self.sidetone.clear();
        }
        if self.monitor.hit == 0 && self.monitor.beat == 0 && self.sidetone.is_empty() {
            return;
        }
        let gain = volume::speakers() * 32767.;
        for (i, lr) in out.chunks_exact_mut(2).enumerate() {
            let value = (self.monitor.sample(self.prefs.studio)
                + self.sidetone.get(i).copied().unwrap_or_default())
                * gain;
            for sample in lr {
                *sample = volume::soft_clip(*sample as f32 + value);
            }
        }
        self.sidetone.clear();
    }
}

impl Drop for Bus {
    fn drop(&mut self) {
        if self.status.censor {
            self.censor(false);
        }
    }
}

#[derive(Default)]
struct Voice {
    history: Vec<f32>,
    tail: Vec<f32>,
    pos: usize,
    phase: f32,
    step: f32,
    low: f32,
    radio: f32,
    drive: f32,
    quant: f32,
    last: f32,
    gain: f32,
    s_drive: f32,
    s_bass: f32,
    s_robot: f32,
    s_echo: f32,
}
impl Voice {
    fn prepare(&mut self, p: StudioFx) {
        if self.history.is_empty() {
            self.history.resize(4096, 0.);
            self.tail.resize(48000, 0.);
            self.gain = p.output as f32 / 100.;
            self.s_drive = 10f32.powf(p.drive as f32 / 20.);
            self.s_bass = p.bass as f32 * 0.017;
            self.s_robot = p.robot as f32 / 100.;
            self.s_echo = p.echo as f32 / 100.;
        }
        self.step = (1. - 2f32.powf(p.pitch as f32 / 12.)) / 2048.;
        self.drive = 10f32.powf(p.drive as f32 / 20.);
        self.quant = 2f32.powf(14. - p.crush as f32 * 0.11);
    }
    fn sample(&mut self, mut x: f32, p: StudioFx) -> f32 {
        let k = self.pos;
        self.pos = k.wrapping_add(1);
        let t = (k % 48000) as f32 / HZ;
        self.history[k % 4096] = x;
        if p.pitch != 0 || p.wobble != 0 {
            let wobble = p.wobble as f32 * 0.65 * (TAU * 6. * t).sin();
            let tap = |phase: f32| {
                let delay = 80. + phase * 2048. + wobble;
                let i = k.wrapping_sub(delay as usize);
                let a = self.history[i % 4096];
                a + (self.history[i.wrapping_sub(1) % 4096] - a) * delay.fract()
            };
            let weight = 1. - (self.phase * 2. - 1.).abs();
            x = tap(self.phase) * weight + tap((self.phase + 0.5) % 1.) * (1. - weight);
            self.phase = (self.phase + self.step).rem_euclid(1.);
        }
        self.low += 0.03 * (x - self.low);
        if p.preset == 1 {
            self.radio += 0.28 * (x - self.low - self.radio);
            x = self.radio;
        }
        self.s_bass += 0.006 * (p.bass as f32 * 0.017 - self.s_bass);
        x += self.low * self.s_bass;
        self.s_drive += 0.006 * (self.drive - self.s_drive);
        if p.drive > 0 || self.s_drive > 1.01 {
            x = (x * self.s_drive).tanh() * 0.72;
        }
        if p.preset == 2 {
            x *= if (t * 24.).fract() < 0.45 { 0.12 } else { 1. };
        }
        self.s_robot += 0.006 * (p.robot as f32 / 100. - self.s_robot);
        if p.robot != 0 || self.s_robot > 0.005 {
            x *= 1. + ((t * TAU * 79.).sin() - 1.) * self.s_robot;
        }
        if p.crush > 0 {
            if k.is_multiple_of(1 + p.crush as usize / 9) {
                self.last = (x * self.quant).round() / self.quant;
            }
            x = self.last;
        }
        if p.stutter != 0 && k % 14400 < (p.stutter as usize * 78) && k > 4800 {
            x = self.tail[(k + 48000 - 3840) % 48000];
        }
        if p.loss != 0 && (k / 2880 * 37) % 100 < p.loss as usize / 2 {
            x = 0.;
        }
        let delayed = self.tail[(k + 48000 - p.delay as usize * 48) % 48000];
        self.s_echo += 0.006 * (p.echo as f32 / 100. - self.s_echo);
        x += delayed * self.s_echo;
        self.tail[k % 48000] = x.clamp(-1., 1.);
        self.gain += 0.006 * (p.output as f32 / 100. - self.gain);
        x * self.gain
    }
}

// Procedural percussion and short one-shots. One phase clock per backing
// track, and one replaceable hit: no allocations or decoding on the mixer.
#[derive(Default)]
struct Pads {
    beat: i32,
    next: i32,
    hit: i32,
    step: usize,
    at: usize,
    noise: u32,
}
impl Pads {
    fn play(&mut self, id: i32) {
        if (1..=4).contains(&id) {
            if self.beat == id {
                self.beat = 0;
                self.next = 0;
            } else if self.beat == 0 {
                self.beat = id;
                self.step = 0;
            } else {
                self.next = id;
            }
        } else if (5..=media_fx::PAD_COUNT).contains(&id) {
            self.hit = id;
            self.at = 0;
        }
    }
    fn sample(&mut self, p: StudioFx) -> f32 {
        if self.beat == 0 && self.hit == 0 {
            return 0.;
        }
        self.noise = self.noise.wrapping_mul(1664525).wrapping_add(1013904223);
        let noise = self.noise as i32 as f32 / i32::MAX as f32;
        let mut value = 0.;
        if self.beat > 0 {
            let bpm = [0, 96, 80, 125, 174][self.beat as usize];
            let beat = 2880000 / bpm;
            let step = self.step * 4 / beat;
            let t = (self.step - step * beat / 4) as f32 / HZ;
            let mask = [0, 0x0941, 0x0481, 0x1111, 0x0841][self.beat as usize];
            if (1 << step) & mask != 0 {
                value += hit(5, t, noise, p);
            }
            if step % 8 == 4 {
                value += hit(if self.beat == 3 { 7 } else { 6 }, t, noise, p);
            }
            if step % 2 == 0 || self.beat == 4 {
                value += hit(8, t, noise, p) * 0.44;
            }
            self.step = (self.step + 1) % (beat * 4);
            if self.next > 0 && self.step.is_multiple_of(beat) {
                self.beat = self.next;
                self.next = 0;
                self.step = 0;
            }
        }
        if self.hit > 0 {
            let t = self.at as f32 / HZ;
            let end = match self.hit {
                10 => 7200,
                11 => 16800,
                12 | 14 | 15 | 24 | 27 | 30 => 67200,
                _ => 38400,
            };
            let release = ((end - self.at) as f32 / 240.).min(1.);
            value += hit(self.hit, t, noise, p) * release;
            self.at += 1;
            if self.at >= end {
                self.hit = 0;
            }
        }
        value * p.pads as f32 * 0.004
    }
}

fn hit(id: i32, t: f32, n: f32, p: StudioFx) -> f32 {
    let sin = |f: f32| (TAU * f * t).sin();
    let decay = |k: f32| (-k * t).exp();
    let burst = |f: f32, k: f32| (-k * (t * f).fract()).exp();
    let attack = (t * 500.).min(1.);
    attack
        * match id {
            5 => sin(52. + 95. * decay(20.)) * decay(17.),
            6 => (0.75 * n + 0.35 * sin(190.)) * decay(22.),
            7 => n * burst(32., 4.) * decay(14.),
            8 => n * decay(64.),
            9 => sin(46.) * decay(6.),
            10 | 11 => {
                if t < 0.14 || (id == 11 && t > 0.20 && t < 0.34) {
                    sin(p.tone as f32) * p.beep as f32 / 100.
                } else {
                    0.
                }
            }
            12 => n * (0.4 + 0.4 * burst(19., 2.) + 0.2 * burst(14., 1.)) * decay(1.8),
            13 => {
                if t < 0.27 {
                    n * burst(8., 4.)
                } else {
                    (n + sin(68.)) * decay(3.)
                }
            }
            14 => sin(3960.) * burst(21., 2.) * burst(3., 3.) * 0.75,
            15 => (sin(255. - 50. * t) + 0.3 * sin(510. - 100. * t)) * 0.6 * decay(1.5),
            16 => (sin(370.) + sin(461.) + sin(555.)) * 0.37 * decay(4.),
            17 => (sin(530. + 200. * (t * TAU * 4.).sin()) + n * 0.3) * decay(5.),
            18 => sin(124.).signum() * decay(4.) * 0.58,
            19 => (sin(790.) + sin(1185.)) * 0.45 * decay(6.),
            20 => (sin(70. - 22. * t) + 0.4 * n * decay(28.)) * decay(6.),
            21 => (TAU * (120. * t + 105. * (1. - decay(17.)))).sin() * decay(6.),
            22 => sin(530. + 1250. * t) * decay(13.),
            23 => (TAU * 136. * t + 11. * sin(11.) * decay(4.)).sin() * decay(5.),
            24 => (TAU * 690. * t + 72. * sin(2.)).sin() * 0.52,
            25 => (sin(1580.) + 0.5 * sin(3205.) + 0.25 * sin(5570.)) * 0.55 * decay(7.),
            26 => (TAU * (1800. - 730. * t) * t + 0.9 * sin(23.)).sin() * decay(3.) * 0.7,
            27 => n * (std::f32::consts::PI * t / 1.4).sin() * 0.58,
            28 => sin(1200.) * burst(3., 7.) * decay(2.),
            29 => n * burst(38., 4.) * decay(7.) + sin(85.) * decay(21.) * 0.35,
            30 => (sin(115.) + 0.7 * sin(173.) + 0.3 * sin(309.)) * decay(2.) * 0.5,
            _ => 0.,
        }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use yapfast_discord::opus;
    fn tone(freq: f32) -> [f32; N] {
        std::array::from_fn(|i| 0.18 * (TAU * freq * i as f32 / HZ).sin())
    }
    fn pcm(freq: f32) -> [i16; N * 2] {
        let t = tone(freq);
        std::array::from_fn(|i| (t[i / 2] * 32767.) as i16)
    }
    fn power(samples: &[i16], freq: f32) -> f32 {
        let (mut s, mut c) = (0., 0.);
        for (i, &sample) in samples.iter().step_by(2).enumerate() {
            let phase = i as f32 * TAU * freq / HZ;
            s += sample as f32 * phase.sin();
            c += sample as f32 * phase.cos();
        }
        s.hypot(c) / samples.len() as f32
    }

    #[test]
    fn selected_speaker_after_exact_delay_through_opus_and_no_other_source() {
        let mut p = Preferences::default();
        p.call.echo = true;
        p.call.delay = 200;
        let mut bus = Bus::default();
        bus.reset();
        bus.configure(p, true, false);
        bus.act(Action::Relay(40001));
        let (a, b, mic) = (pcm(400.), pcm(950.), tone(650.));
        let now = Instant::now();
        let mut enc = opus::Encoder::new(2, opus::Application::Audio, 128000).unwrap();
        let mut dec = opus::Decoder::new(2).unwrap();
        let mut packet = [0; 4000];
        let mut decoded = [0; 2 * N];
        for tick in 0..32 {
            let at = now + Duration::from_millis(tick * 20);
            let play = (14..18).contains(&tick);
            let mut frame = [0.; N * 2];
            if play {
                for (lr, x) in frame.chunks_exact_mut(2).zip(mic) {
                    lr.fill(x);
                }
            }
            if tick < 8 {
                bus.hear(&[(40001, &a), (40002, &b)], at);
            }
            let sending = bus.send(&mut frame, play, at);
            assert_eq!(sending, (10..18).contains(&tick), "tick {tick}");
            let n = enc.encode_float(&frame, &mut packet).unwrap();
            assert_eq!(dec.decode(&packet[..n], &mut decoded, false).unwrap(), N);
            if (11..18).contains(&tick) {
                assert!(power(&decoded, 400.) > 300.);
                assert!(power(&decoded, 950.) < 70.);
                if tick >= 15 {
                    assert!(power(&decoded, 650.) > 400.);
                }
            }
        }
        for event in 0..5 {
            bus.configure(p, true, false);
            bus.act(Action::Relay(40001));
            bus.hear(&[(40001, &a)], now);
            match event {
                0 => bus.act(Action::Relay(40002)),
                1 => bus.act(Action::Relay(0)),
                2 => bus.configure(p, false, false),
                3 => bus.reset(),
                _ => {
                    volume::mute("40001", true);
                    bus.hear(&[], now);
                    volume::mute("40001", false);
                }
            }
            assert!(bus.delay.is_empty());
        }
    }

    #[test]
    fn scheduler_jitter_keeps_each_delayed_block_once() {
        let mut p = Preferences::default();
        p.call.echo = true;
        p.call.delay = 200;
        p.call.level = 100;
        let mut bus = Bus::default();
        bus.configure(p, true, false);
        bus.act(Action::Relay(40020));
        let start = Instant::now();
        for tick in 0..15 {
            if tick < 5 {
                bus.hear(
                    &[(40020, &[1000 + tick as i16 * 500; N * 2])],
                    start + Duration::from_millis(tick * 20 + if tick % 2 == 0 { 6 } else { 0 }),
                );
            }
            let mut frame = [0.; N * 2];
            let sent = bus.send(&mut frame, false, start + Duration::from_millis(tick * 20));
            assert_eq!(sent, tick >= 10);
            if sent {
                assert!((frame[0] * 32768. - (1000. + (tick - 10) as f32 * 500.)).abs() < 2.);
            }
        }
        assert!(bus.delay.is_empty());
    }

    #[test]
    fn independent_monitor_taps_leave_the_transmitted_mix_unchanged() {
        let now = Instant::now();
        let mut reference = None;
        for mask in 0..4 {
            let mut p = Preferences::default();
            p.call.echo = true;
            p.call.delay = 200;
            p.call.monitor_self = mask & 1 != 0;
            p.call.monitor_echo = mask & 2 != 0;
            p.studio.enabled = true;
            p.studio.output = 60;
            let mut bus = Bus::default();
            bus.configure(p, true, false);
            bus.act(Action::Relay(40001));
            bus.hear(&[(40001, &pcm(400.))], now);
            let mut outgoing = pcm(650.).map(|s| s as f32 / 32767.);
            assert!(bus.send(&mut outgoing, true, now + Duration::from_millis(200)));
            assert_eq!(*reference.get_or_insert(outgoing), outgoing);
            let mut local = [0; 2 * N];
            bus.preview(&mut local);
            assert_eq!(power(&local, 650.) > 100., p.call.monitor_self);
            assert_eq!(power(&local, 400.) > 100., p.call.monitor_echo);
            local.fill(0);
            bus.preview(&mut local);
            assert_eq!(local, [0; 2 * N]);
            bus.act(Action::Pad(21));
            bus.send(&mut outgoing, false, now);
            bus.stop();
            bus.preview(&mut local);
            assert_eq!(local, [0; 2 * N]);
        }
    }

    #[test]
    fn studio_preview_mute_stop_reconnect_and_censor_do_not_leak() {
        let mut p = Preferences::default();
        p.studio.enabled = true;
        p.studio.choose(10);
        p.studio.tone = 900;
        p.call.mic = true;
        let mut bus = Bus::default();
        bus.reset();
        bus.configure(p, true, true);
        let now = Instant::now();
        let mut out = [0.; 2 * N];
        bus.act(Action::Preview(10));
        let mut monitor = [0; 2 * N];
        bus.preview(&mut monitor);
        assert!(power(&monitor, 900.) > 150.);
        assert!(!bus.send(&mut out, false, now));
        assert!(out.iter().all(|&x| x == 0.));
        bus.act(Action::Pad(1));
        bus.act(Action::Pad(5));
        assert!(bus.send(&mut out, false, now));
        assert_eq!(bus.status.beat, 1);
        assert!(out.iter().all(|x| x.abs() <= 1.));
        bus.act(Action::Stop);
        out.fill(0.);
        assert!(!bus.send(&mut out, false, now));
        assert_eq!(bus.status.beat, 0);
        bus.act(Action::Censor(true));
        let marker = tone(450.);
        for lr in out.chunks_exact_mut(2).zip(marker) {
            lr.0.fill(lr.1);
        }
        assert!(bus.send(&mut out, true, now));
        let checked = out.map(|x| (x * 32767.) as i16);
        assert!(power(&checked, 450.) < 1. && power(&checked, 900.) > 1000.);
        bus.act(Action::Censor(false));
        for _ in 0..42 {
            out.fill(0.);
            assert!(!bus.send(&mut out, false, now));
        }
        bus.act(Action::Pad(4));
        bus.configure(p, false, true);
        assert!(!bus.send(&mut out, true, now));
        bus.configure(p, true, true);
        assert!(!bus.send(&mut out, false, now));
        bus.act(Action::Pad(1));
        bus.reset();
        bus.configure(p, true, true);
        assert!(!bus.send(&mut out, false, now));
        p.studio.enabled = false;
        bus.configure(p, true, false);
        out.fill(0.123);
        assert!(bus.send(&mut out, true, now));
        assert_eq!(out, [0.123; 2 * N]);
    }

    #[test]
    fn pitch_direction_echo_time_and_every_pad_sound() {
        for (id, range) in [(3, 200..340), (4, 580..780)] {
            let mut p = StudioFx::default();
            p.choose(id);
            let mut voice = Voice::default();
            voice.prepare(p);
            let mut previous = 0.;
            let mut count = 0;
            for i in 0..52800 {
                let y = voice.sample(0.18 * (TAU * 440. * i as f32 / HZ).sin(), p);
                if i >= 4800 && previous < 0. && y >= 0. {
                    count += 1;
                }
                previous = y;
            }
            assert!(range.contains(&count), "preset {id} crossings {count}");
        }
        let p = StudioFx {
            echo: 50,
            delay: 100,
            ..Default::default()
        };
        let mut voice = Voice::default();
        voice.prepare(p);
        voice.sample(1., p);
        for _ in 1..4800 {
            assert_eq!(voice.sample(0., p), 0.);
        }
        assert_eq!(voice.sample(0., p), 0.5);
        for id in 1..=media_fx::PAD_COUNT {
            let mut pad = Pads::default();
            pad.play(id);
            let peak = (0..72000).map(|_| pad.sample(p).abs()).fold(0., f32::max);
            assert!(peak > 0.02 && peak < 1.0, "pad {id} peak {peak}");
            if id > 4 {
                assert_eq!(pad.hit, 0);
            }
        }
    }

    #[test]
    fn feedback_guard_stall_survival_ptt_flush_and_cpu_overhead() {
        let mut p = Preferences::default();
        p.call.echo = true;
        p.call.delay = 200;
        let mut bus = Bus::default();
        bus.reset();
        bus.configure(p, true, false);
        bus.act(Action::Relay(40099));
        let start = Instant::now();
        let mut frame = [0.; 2 * N];
        // A >150 ms scheduling stall must not silently kill an active relay or beat.
        p.studio.enabled = true;
        bus.configure(p, true, false);
        bus.act(Action::Pad(1));
        assert!(bus.send(&mut frame, false, start));
        assert!(bus.send(&mut frame, false, start + Duration::from_millis(250)));
        assert_eq!(bus.status.relay, 40099);
        assert_eq!(bus.status.beat, 1);
        bus.act(Action::Stop);

        // Repeated identical speech envelopes trigger the feedback guard and notify.
        let mut env_block = [0i16; 2 * N];
        for (i, lr) in env_block.chunks_exact_mut(2).enumerate() {
            let envelope = 0.5 + 0.5 * (TAU * 5. * i as f32 / N as f32).sin();
            let v = (envelope * 0.25 * (TAU * 500. * i as f32 / HZ).sin() * 32767.) as i16;
            lr.fill(v);
        }
        let mut fired = false;
        for tick in 0..80 {
            let at = start + Duration::from_millis(500 + tick * 20);
            bus.hear(&[(40099, &env_block)], at);
            frame.fill(0.);
            bus.send(&mut frame, false, at);
            if std::mem::take(&mut bus.feedback) {
                fired = true;
                break;
            }
        }
        assert!(fired, "feedback guard must stop recurring loop");
        assert_eq!(bus.status.relay, 0);
        assert!(bus.delay.is_empty());

        // PTT release flushes queued relay audio and never replays withheld speech.
        let a = pcm(400.);
        crate::push_to_talk::set_on(true);
        crate::push_to_talk::hold(true);
        bus.act(Action::Relay(40099));
        bus.hear(&[(40099, &a)], start + Duration::from_secs(3));
        assert_eq!(bus.delay.len(), 1);
        crate::push_to_talk::hold(false);
        frame.fill(0.2);
        assert!(!bus.send(
            &mut frame,
            true,
            start + Duration::from_secs(3) + Duration::from_millis(200)
        ));
        assert!(bus.delay.is_empty());
        assert!(frame.iter().all(|&x| x == 0.));
        crate::push_to_talk::set_on(false);

        // Compare bypass vs active voice-effect cost on a short synthetic burst.
        let mut clean_p = Preferences::default();
        clean_p.studio.enabled = false;
        bus.configure(clean_p, true, false);
        let t0 = Instant::now();
        for tick in 0..200 {
            frame.fill(0.1);
            let _ = bus.send(&mut frame, true, start + Duration::from_millis(tick * 20));
        }
        let bypass_us = t0.elapsed().as_micros();
        let mut fx_p = Preferences::default();
        fx_p.studio.enabled = true;
        fx_p.studio.choose(5);
        bus.configure(fx_p, true, false);
        let t1 = Instant::now();
        for tick in 0..200 {
            frame.fill(0.1);
            let _ = bus.send(&mut frame, true, start + Duration::from_millis(tick * 20));
        }
        let active_us = t1.elapsed().as_micros();
        // 200 blocks = 4 seconds of audio; active processing must stay well below real-time.
        assert!(
            active_us < 2_000_000,
            "active={active_us}us bypass={bypass_us}us"
        );
    }
}
