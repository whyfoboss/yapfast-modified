//! Slint bindings for the three independent call plugins. Only values persist.
use super::*;
use yapfast_core::media_fx::{self as fx, Action as Command, Preferences};
use yapfast_ui::Media;

fn view_video(p: fx::VideoFx) -> yapfast_ui::VideoFx {
    yapfast_ui::VideoFx {
        enabled: p.enabled,
        bypass: p.bypass,
        fps: p.fps,
        width: p.width,
        height: p.height,
        damage: p.damage,
        compression: p.compression,
        bleed: p.bleed,
        repeat: p.repeat,
        pixels: p.pixels,
        block: p.block,
        blur: p.blur,
        softness: p.softness,
        scale: p.scale,
        light: p.light,
        contrast: p.contrast,
        gamma: p.gamma,
        saturation: p.saturation,
        temperature: p.temperature,
        levels: p.levels,
        detail: p.detail,
        preset: p.preset,
    }
}

fn read_video(p: yapfast_ui::VideoFx) -> fx::VideoFx {
    fx::VideoFx {
        enabled: p.enabled,
        bypass: p.bypass,
        fps: p.fps,
        width: p.width,
        height: p.height,
        damage: p.damage,
        compression: p.compression,
        bleed: p.bleed,
        repeat: p.repeat,
        pixels: p.pixels,
        block: p.block,
        blur: p.blur,
        softness: p.softness,
        scale: p.scale,
        light: p.light,
        contrast: p.contrast,
        gamma: p.gamma,
        saturation: p.saturation,
        temperature: p.temperature,
        levels: p.levels,
        detail: p.detail,
        preset: p.preset,
    }
}

fn view_studio(p: fx::StudioFx) -> yapfast_ui::StudioFx {
    yapfast_ui::StudioFx {
        enabled: p.enabled,
        preset: p.preset,
        custom: p.custom,
        drive: p.drive,
        bass: p.bass,
        pitch: p.pitch,
        crush: p.crush,
        robot: p.robot,
        wobble: p.wobble,
        echo: p.echo,
        delay: p.delay,
        stutter: p.stutter,
        loss: p.loss,
        output: p.output,
        pads: p.pads,
        tone: p.tone,
        beep: p.beep,
        favorites: p.favorites,
    }
}

fn read_studio(p: yapfast_ui::StudioFx) -> fx::StudioFx {
    fx::StudioFx {
        enabled: p.enabled,
        preset: p.preset,
        custom: p.custom,
        drive: p.drive,
        bass: p.bass,
        pitch: p.pitch,
        crush: p.crush,
        robot: p.robot,
        wobble: p.wobble,
        echo: p.echo,
        delay: p.delay,
        stutter: p.stutter,
        loss: p.loss,
        output: p.output,
        pads: p.pads,
        tone: p.tone,
        beep: p.beep,
        favorites: p.favorites,
    }
}

fn view_call(p: fx::CallFx) -> yapfast_ui::CallFx {
    yapfast_ui::CallFx {
        echo: p.echo,
        delay: p.delay,
        level: p.level,
        monitor_self: p.monitor_self,
        monitor_echo: p.monitor_echo,
        game: p.game,
        mic: p.mic,
        people: p.people,
        chosen: p.chosen,
    }
}

fn read_call(p: yapfast_ui::CallFx) -> fx::CallFx {
    fx::CallFx {
        echo: p.echo,
        delay: p.delay,
        level: p.level,
        monitor_self: p.monitor_self,
        monitor_echo: p.monitor_echo,
        game: p.game,
        mic: p.mic,
        people: p.people,
        chosen: p.chosen,
    }
}

pub(super) fn show(window: &YapfastWindow, prefs: Preferences) {
    let prefs = prefs.validated();
    fx::set(prefs);
    let ui = window.global::<Media>();
    ui.set_video(view_video(prefs.video));
    ui.set_studio(view_studio(prefs.studio));
    ui.set_call(view_call(prefs.call));
    if !prefs.studio.enabled {
        ui.set_open(false);
    }
    if !prefs.call.echo {
        ui.set_candidate(Default::default());
    }
}

pub(super) fn status(window: &YapfastWindow, voice: &voice::State) {
    let ui = window.global::<Media>();
    let status = voice.media;
    let session = if voice.active() && status.session != 0 {
        status.session.to_string()
    } else {
        String::new()
    };
    if ui.get_session().as_str() != session {
        ui.set_session(session.into());
        ui.set_open(false);
        ui.set_candidate(Default::default());
    }
    ui.set_normal_rate(voice.quality.fps as i32);
    ui.set_beat(status.beat);
    ui.set_pad(status.pad);
    ui.set_censor(status.censor);
    let name = voice
        .participants
        .iter()
        .find(|p| status.relay != 0 && p.person.parse::<u64>().ok() == Some(status.relay))
        .map_or("", |p| p.user.as_str());
    if ui.get_relay() != name {
        ui.set_relay(name.into());
    }
}

fn rate(text: SharedString, previous: i32) -> i32 {
    let input = text.trim();
    if !input.is_empty() && input.bytes().all(|n| n.is_ascii_digit()) {
        input.parse::<i32>().unwrap_or(60).clamp(1, 60)
    } else {
        previous.clamp(0, 60)
    }
}

fn choice(prev: yapfast_ui::VideoFx, id: i32) -> yapfast_ui::VideoFx {
    view_video(read_video(prev).preset(id))
}

pub(super) fn detached(popout: &yapfast_ui::StreamPopoutWindow, window: &YapfastWindow) {
    let ui = popout.global::<Media>();
    let main = window.global::<Media>();
    ui.set_video(main.get_video());
    ui.set_call(main.get_call());
    ui.on_rate(rate);
    ui.on_video_choice(choice);
    popout.set_frame_rate(window.get_share_fps());
    let weak = window.as_weak();
    let detached = popout.as_weak();
    ui.on_apply(move |commit| {
        if let (Some(win), Some(panel)) = (weak.upgrade(), detached.upgrade()) {
            let main = win.global::<Media>();
            if main.get_video().enabled {
                main.set_video(panel.global::<Media>().get_video());
                main.invoke_apply(commit);
            }
        }
    });
}

pub(super) fn bind(window: &YapfastWindow, adapter: &Rc<RefCell<Adapter>>) {
    let ui = window.global::<Media>();
    ui.on_level(fx::level);
    ui.on_rate(rate);
    ui.on_video_choice(choice);
    ui.on_favorites(|mask| {
        let ids: Vec<i32> = (1..=fx::PAD_COUNT)
            .filter(|id| mask & (1 << (id - 1)) != 0)
            .collect();
        slint::ModelRc::new(slint::VecModel::from(ids))
    });
    ui.on_favorite(|mask, id| (1..=fx::PAD_COUNT).contains(&id) && mask & (1 << (id - 1)) != 0);
    let weak = window.as_weak();
    let state = adapter.clone();
    ui.on_apply(move |commit| {
        let Some(win) = weak.upgrade() else { return };
        let ui = win.global::<Media>();
        let p = Preferences {
            video: read_video(ui.get_video()),
            call: read_call(ui.get_call()),
            studio: read_studio(ui.get_studio()),
        }
        .validated();
        fx::set(p);
        let mut ad = state.borrow_mut();
        ad.popout.update_effects(&win);
        if commit {
            show(&win, p);
            ad.layout.media_fx = p;
            ad.layout.write(&ad.root);
        }
    });
    let weak = window.as_weak();
    let state = adapter.clone();
    ui.on_action(move |action, id| {
        let Some(win) = weak.upgrade() else { return };
        let ui = win.global::<Media>();
        let mut p = read_studio(ui.get_studio());
        let action = action.as_str();
        if matches!(action, "preset" | "random" | "favorite" | "bypass") {
            match action {
                "favorite" if (1..=fx::PAD_COUNT).contains(&id) => p.favorites ^= 1 << (id - 1),
                "random" => {
                    let seed = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .subsec_nanos();
                    let mut random = seed;
                    let mut pick = |n| {
                        random = random.wrapping_mul(1664525).wrapping_add(1013904223);
                        (random % n) as i32
                    };
                    p.pitch = pick(15) - 7;
                    p.crush = pick(50);
                    p.robot = pick(80);
                    p.wobble = pick(45);
                    p.bass = pick(55);
                    p.echo = pick(42);
                    p.loss = 0;
                    p.stutter = 0;
                    p.custom = true;
                }
                _ => p.choose(id),
            }
            ui.set_studio(view_studio(p));
            ui.invoke_apply(true);
            if action != "bypass" {
                return;
            }
        }
        let cmd = match action {
            "relay" if id == 0 => Command::Relay(0),
            "relay" => {
                let Ok(person) = ui.get_candidate().parse::<u64>() else {
                    return;
                };
                Command::Relay(person)
            }
            "bypass" => Command::Bypass,
            "stop" => Command::Stop,
            "censor" => Command::Censor(id != 0),
            "pad" => Command::Pad(id),
            "preview" => Command::Preview(id),
            _ => return,
        };
        let Ok(session) = ui.get_session().parse::<u64>() else {
            return;
        };
        let mut ad = state.borrow_mut();
        if ad.app.state.voice.media.session == session {
            ad.action(&win, Action::Voice(voice::Command::Media(session, cmd)));
        }
    });
}
