// Only linked into disposable benchmark binaries by the drag replay workflow.
use egui::{Event, Key, PointerButton};
use std::time::{Duration, Instant};

std::thread_local! {
    static PATH: std::cell::Cell<Option<(Instant, bool, bool, u32)>> = const { std::cell::Cell::new(None) };
}

fn point(group: bool, reverse: bool, step: u32) -> egui::Pos2 {
    let n = if reverse { 60 - step.min(60) } else { step.min(60) } as f32;
    egui::pos2(if group { 230.0 } else { 402.0 }, 405.0) + egui::vec2(1.6 * n, 0.8 * n)
}

// In the isolated background replay the driver posts plain F7/F8 messages.
// Windows can attach modifier state from the foreground application. Only
// normalize these events, never the global input state or focused shortcuts.
fn replay_history_modifiers(key: Key, focused: bool, mods: egui::Modifiers) -> egui::Modifiers {
    if !focused && matches!(key, Key::F7 | Key::F8) {
        egui::Modifiers::NONE
    } else {
        mods
    }
}

pub fn feed(ctx: &egui::Context, raw: &mut egui::RawInput) {
    static ENABLED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    if !*ENABLED.get_or_init(|| std::env::var_os("TRACEDRAW_REPLAY_DRAG").as_deref() == Some(std::ffi::OsStr::new("1"))) {
        return;
    }
    static REPORT: std::sync::Once = std::sync::Once::new();
    REPORT.call_once(|| eprintln!("drag replay revision={}", option_env!("GITHUB_SHA").unwrap_or("local")));
    PATH.with(|path| {
        let focused = raw.focused;
        raw.events.retain_mut(|event| {
            if let Event::Key { key, pressed, repeat, modifiers, .. } = event {
                if matches!(*key, Key::F7 | Key::F8) {
                    let original = *modifiers;
                    *modifiers = replay_history_modifiers(*key, focused, original);
                    eprintln!("drag replay history key={key:?} pressed={pressed} repeat={repeat} modified={} focused={focused} normalized={}",
                        original != egui::Modifiers::NONE, original != *modifiers);
                    return true;
                }
                let (group, reverse) = match *key {
                    Key::F9 => (false, false),
                    Key::F10 => (false, true),
                    Key::F11 => (true, false),
                    Key::F12 => (true, true),
                    _ => return true,
                };
                if *pressed && path.get().is_none() {
                    path.set(Some((Instant::now(), group, reverse, 0)));
                }
                return false;
            }
            true
        });
        let Some((start, group, reverse, phase)) = path.get() else { return };
        let ms = start.elapsed().as_millis() as u64;
        let step = (ms.saturating_sub(500) / 50).min(60) as u32;
        let pos = point(group, reverse, step);
        let press = phase == 1 && ms >= 300;
        let release = phase >= 2 && ms >= 3700;
        if phase == 0 || press || release || step + 2 > phase && phase >= 2 {
            raw.events.push(Event::PointerMoved(pos));
        }
        if press || release {
            raw.events.push(Event::PointerButton {
                pos, button: PointerButton::Primary, pressed: press, modifiers: Default::default(),
            });
            eprintln!("drag replay group={group} reverse={reverse} pressed={press} elapsed={ms}");
        }
        if release {
            path.set(None);
        } else {
            let next = if phase == 0 || (phase == 1 && !press) { 1 } else { step + 2 };
            path.set(Some((start, group, reverse, next)));
            ctx.request_repaint_after(Duration::from_millis(8));
        }
    });
}

#[test]
fn replay_returns_to_the_same_point() {
    for group in [true, false] {
        for step in 0..=60 {
            assert_eq!(point(group, false, step), point(group, true, 60 - step));
        }
    }
}

#[test]
fn background_history_replay_ignores_foreground_modifiers_only_for_driver_keys() {
    use egui::Modifiers;
    for mods in [Modifiers::SHIFT, Modifiers::CTRL, Modifiers::ALT, Modifiers::NONE] {
        for key in [Key::F7, Key::F8] {
            assert_eq!(replay_history_modifiers(key, false, mods), Modifiers::NONE);
            assert_eq!(replay_history_modifiers(key, true, mods), mods);
        }
        assert_eq!(replay_history_modifiers(Key::Z, false, mods), mods);
    }
}
