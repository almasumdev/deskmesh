//! The watched side of input sent from a Watch window itself.
//!
//! A computer whose own pointer DeskMesh can't follow (a Linux desktop with
//! Wayland) can't hand control over when the pointer moves onto a picture, so
//! its Watch window sends what happens over the picture instead:
//! [`Session::ViewPointer`] and the rest. This turns those into input here,
//! for watches that are live, from computers allowed to control this one, and
//! makes sure nothing they pressed stays held once they are gone.

use std::collections::{HashMap, HashSet};

use deskmesh_net::DeviceId;
use deskmesh_proto::{Button, Screen, Session};

use crate::engine::{Inject, Os, WindowFrame};

/// The most notches one scroll message can turn, as with sharing.
const LONGEST_SCROLL: f32 = 100.0;

/// What a computer watching this one is looking at.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum WatchedTarget {
    /// A screen, by its place in this computer's announced screens.
    Screen(u32),
    /// A window, by the id it has in the window list.
    Window(u64),
}

/// One computer watching this one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WatchedBy {
    pub peer: DeviceId,
    pub watch: u32,
    pub target: WatchedTarget,
}

/// What it takes to act on one message.
pub struct ViewInputContext<'a> {
    pub os: Os,
    pub screens: &'a [Screen],
    /// The sender may drive this computer now, and this computer can take input.
    pub allowed: bool,
    /// Where one of this computer's windows is, for watches of a single window.
    pub window_frame: Option<WindowFrame>,
}

type Key = (DeviceId, u32);

#[derive(Default)]
pub struct ViewInputs {
    watched: HashMap<Key, WatchedTarget>,
    /// Keys each watch has down here, by HID usage.
    keys: HashMap<Key, HashSet<u16>>,
    buttons: HashMap<Key, HashSet<Button>>,
}

impl ViewInputs {
    /// The watches that are live now. Whatever an ended one held is let go.
    pub fn set_watched(&mut self, os: Os, watched: &[WatchedBy]) -> Vec<Inject> {
        self.watched = watched
            .iter()
            .map(|w| ((w.peer, w.watch), w.target))
            .collect();
        let gone: Vec<Key> = self
            .keys
            .keys()
            .chain(self.buttons.keys())
            .filter(|k| !self.watched.contains_key(k))
            .copied()
            .collect();
        self.release(os, |k| gone.contains(k))
    }

    /// Lets go of everything `peer` holds here.
    pub fn release_peer(&mut self, os: Os, peer: DeviceId) -> Vec<Inject> {
        self.release(os, |(p, _)| *p == peer)
    }

    /// Lets go of everything held here from Watch windows.
    pub fn release_all(&mut self, os: Os) -> Vec<Inject> {
        self.release(os, |_| true)
    }

    /// Whether anything is held here from Watch windows.
    pub fn holds_anything(&self) -> bool {
        self.keys.values().any(|k| !k.is_empty()) || self.buttons.values().any(|b| !b.is_empty())
    }

    fn release(&mut self, os: Os, which: impl Fn(&Key) -> bool) -> Vec<Inject> {
        let mut out = Vec::new();
        self.buttons.retain(|k, held| {
            if !which(k) {
                return true;
            }
            let mut held: Vec<Button> = held.drain().collect();
            held.sort_by_key(|b| *b as u8);
            out.extend(held.into_iter().map(|b| Inject::Button(b, false)));
            false
        });
        self.keys.retain(|k, held| {
            if !which(k) {
                return true;
            }
            let mut held: Vec<u16> = held.drain().collect();
            held.sort_unstable();
            out.extend(
                held.into_iter()
                    .filter_map(|usage| os.from_hid(usage))
                    .map(|native| Inject::Key(native, false)),
            );
            false
        });
        out
    }

    /// What to do here for a message from `from`'s Watch window.
    pub fn on_session(
        &mut self,
        from: DeviceId,
        msg: &Session,
        ctx: &ViewInputContext,
    ) -> Vec<Inject> {
        let Some(watch) = msg.view_input_watch() else {
            return Vec::new();
        };
        let key = (from, watch);
        let target = self.watched.get(&key).copied();
        // A release always goes through, so nothing stays held whatever changed
        // since the press. Anything else needs a live watch and permission.
        let live = ctx.allowed && target.is_some();
        match *msg {
            Session::ViewPointer { x, y, .. } if live => {
                let spot = match target {
                    Some(WatchedTarget::Screen(screen)) => point_on(ctx.screens, screen, x, y),
                    Some(WatchedTarget::Window(window)) => ctx
                        .window_frame
                        .and_then(|frame| frame(window))
                        .and_then(|frame| point_in(frame, x, y)),
                    None => None,
                };
                match spot {
                    Some((x, y)) => vec![Inject::MoveTo(x, y)],
                    None => Vec::new(),
                }
            }
            Session::ViewButton {
                button,
                pressed: true,
                ..
            } if live => {
                self.buttons.entry(key).or_default().insert(button);
                vec![Inject::Button(button, true)]
            }
            Session::ViewButton {
                button,
                pressed: false,
                ..
            } => {
                let held = self
                    .buttons
                    .get_mut(&key)
                    .is_some_and(|held| held.remove(&button));
                if held {
                    vec![Inject::Button(button, false)]
                } else {
                    Vec::new()
                }
            }
            Session::ViewScroll { dx, dy, .. } if live => {
                if !dx.is_finite() || !dy.is_finite() {
                    return Vec::new();
                }
                let (dx, dy) = (
                    dx.clamp(-LONGEST_SCROLL, LONGEST_SCROLL),
                    dy.clamp(-LONGEST_SCROLL, LONGEST_SCROLL),
                );
                vec![Inject::Scroll(dx.into(), dy.into())]
            }
            Session::ViewKey {
                usage,
                pressed: true,
                ..
            } if live => {
                let Some(native) = ctx.os.from_hid(usage) else {
                    return Vec::new();
                };
                self.keys.entry(key).or_default().insert(usage);
                vec![Inject::Key(native, true)]
            }
            Session::ViewKey {
                usage,
                pressed: false,
                ..
            } => {
                let held = self
                    .keys
                    .get_mut(&key)
                    .is_some_and(|held| held.remove(&usage));
                match ctx.os.from_hid(usage) {
                    Some(native) if held => vec![Inject::Key(native, false)],
                    _ => Vec::new(),
                }
            }
            _ => Vec::new(),
        }
    }
}

/// The spot `x` and `y` along screen `index` (fractions, 0.0 to 1.0), in this
/// computer's desktop coordinates. `None` for a screen that isn't there.
/// The desktop spot at `x` and `y` (0.0 to 1.0) along a window's frame,
/// kept inside it.
fn point_in(
    (left, top, width, height): (f64, f64, f64, f64),
    x: f64,
    y: f64,
) -> Option<(f64, f64)> {
    if !(x.is_finite() && y.is_finite()) || width < 1.0 || height < 1.0 {
        return None;
    }
    Some((
        left + x.clamp(0.0, 1.0) * (width - 1.0),
        top + y.clamp(0.0, 1.0) * (height - 1.0),
    ))
}

pub fn point_on(screens: &[Screen], index: u32, x: f64, y: f64) -> Option<(f64, f64)> {
    let screen = screens.get(usize::try_from(index).ok()?)?;
    let part = |f: f64| {
        if f.is_finite() {
            f.clamp(0.0, 1.0)
        } else {
            0.5
        }
    };
    Some((
        screen.x + part(x) * (screen.width - 1.0).max(0.0),
        screen.y + part(y) * (screen.height - 1.0).max(0.0),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use deskmesh_proto::keys;

    fn id(name: &str) -> DeviceId {
        DeviceId::of_certificate(name.as_bytes())
    }

    fn screens() -> Vec<Screen> {
        vec![
            Screen {
                x: 0.0,
                y: 0.0,
                width: 1921.0,
                height: 1081.0,
                scale: 1.0,
                primary: true,
            },
            Screen {
                x: 1921.0,
                y: -200.0,
                width: 1001.0,
                height: 801.0,
                scale: 2.0,
                primary: false,
            },
        ]
    }

    fn watching(peer: DeviceId, target: WatchedTarget) -> ViewInputs {
        let mut inputs = ViewInputs::default();
        inputs.set_watched(
            Os::Linux,
            &[WatchedBy {
                peer,
                watch: 3,
                target,
            }],
        );
        inputs
    }

    #[test]
    fn the_pointer_goes_to_the_same_spot_on_the_watched_screen() {
        let laptop = id("laptop");
        let mut inputs = watching(laptop, WatchedTarget::Screen(1));
        let screens = screens();
        let ctx = ViewInputContext {
            os: Os::Linux,
            screens: &screens,
            allowed: true,
            window_frame: None,
        };
        let msg = |x, y| Session::ViewPointer { watch: 3, x, y };
        assert_eq!(
            inputs.on_session(laptop, &msg(0.5, 0.25), &ctx),
            vec![Inject::MoveTo(2421.0, 0.0)]
        );
        // Off the picture or nonsense stays on the screen.
        assert_eq!(
            inputs.on_session(laptop, &msg(2.0, f64::NAN), &ctx),
            vec![Inject::MoveTo(2921.0, 200.0)]
        );
        // Another watch, another computer, or no permission: nothing.
        let other = Session::ViewPointer {
            watch: 4,
            x: 0.5,
            y: 0.5,
        };
        assert!(inputs.on_session(laptop, &other, &ctx).is_empty());
        assert!(
            inputs
                .on_session(id("stranger"), &msg(0.5, 0.5), &ctx)
                .is_empty()
        );
        let refused = ViewInputContext {
            allowed: false,
            window_frame: None,
            ..ctx
        };
        assert!(
            inputs
                .on_session(laptop, &msg(0.5, 0.5), &refused)
                .is_empty()
        );
    }

    #[test]
    fn a_window_watch_moves_nothing_until_its_place_is_known() {
        let laptop = id("laptop");
        let mut inputs = watching(laptop, WatchedTarget::Window(77));
        let screens = screens();
        let ctx = ViewInputContext {
            os: Os::Linux,
            screens: &screens,
            allowed: true,
            window_frame: None,
        };
        let msg = Session::ViewPointer {
            watch: 3,
            x: 0.5,
            y: 0.5,
        };
        assert!(inputs.on_session(laptop, &msg, &ctx).is_empty());
    }

    #[test]
    fn a_window_watch_moves_the_pointer_into_that_window() {
        fn frame(id: u64) -> Option<(f64, f64, f64, f64)> {
            (id == 77).then_some((100.0, 50.0, 801.0, 401.0))
        }
        let laptop = id("laptop");
        let mut inputs = watching(laptop, WatchedTarget::Window(77));
        let screens = screens();
        let ctx = ViewInputContext {
            os: Os::Linux,
            screens: &screens,
            allowed: true,
            window_frame: Some(frame),
        };
        let msg = Session::ViewPointer {
            watch: 3,
            x: 0.5,
            y: 0.25,
        };
        assert_eq!(
            inputs.on_session(laptop, &msg, &ctx),
            vec![Inject::MoveTo(500.0, 150.0)]
        );
    }

    #[test]
    fn keys_and_buttons_held_by_an_ended_watch_are_let_go() {
        let laptop = id("laptop");
        let mut inputs = watching(laptop, WatchedTarget::Screen(0));
        let screens = screens();
        let ctx = ViewInputContext {
            os: Os::Linux,
            screens: &screens,
            allowed: true,
            window_frame: None,
        };
        let shift = keys::linux::from_hid(keys::usage::LEFT_SHIFT).unwrap();
        let key = |usage, pressed| Session::ViewKey {
            watch: 3,
            usage,
            pressed,
        };
        assert_eq!(
            inputs.on_session(laptop, &key(keys::usage::LEFT_SHIFT, true), &ctx),
            vec![Inject::Key(shift, true)]
        );
        let click = Session::ViewButton {
            watch: 3,
            button: Button::Left,
            pressed: true,
        };
        assert_eq!(
            inputs.on_session(laptop, &click, &ctx),
            vec![Inject::Button(Button::Left, true)]
        );
        assert!(inputs.holds_anything());
        assert_eq!(
            inputs.set_watched(Os::Linux, &[]),
            vec![
                Inject::Button(Button::Left, false),
                Inject::Key(shift, false)
            ]
        );
        assert!(!inputs.holds_anything());
        // A late release has nothing left to let go, and a press isn't taken.
        assert!(
            inputs
                .on_session(laptop, &key(keys::usage::LEFT_SHIFT, false), &ctx)
                .is_empty()
        );
        assert!(inputs.on_session(laptop, &click, &ctx).is_empty());
    }

    #[test]
    fn a_release_goes_through_even_after_permission_is_taken_away() {
        let laptop = id("laptop");
        let mut inputs = watching(laptop, WatchedTarget::Screen(0));
        let screens = screens();
        let ctx = ViewInputContext {
            os: Os::Mac,
            screens: &screens,
            allowed: true,
            window_frame: None,
        };
        let a = keys::mac::from_hid(0x04).unwrap();
        let key = |pressed| Session::ViewKey {
            watch: 3,
            usage: 0x04,
            pressed,
        };
        assert_eq!(
            inputs.on_session(laptop, &key(true), &ctx),
            vec![Inject::Key(a, true)]
        );
        let refused = ViewInputContext {
            allowed: false,
            window_frame: None,
            ..ctx
        };
        assert_eq!(
            inputs.on_session(laptop, &key(false), &refused),
            vec![Inject::Key(a, false)]
        );
        assert!(!inputs.holds_anything());
    }

    #[test]
    fn a_computer_that_goes_away_leaves_nothing_held() {
        let (laptop, desk) = (id("laptop"), id("desk"));
        let mut inputs = ViewInputs::default();
        inputs.set_watched(
            Os::Windows,
            &[
                WatchedBy {
                    peer: laptop,
                    watch: 1,
                    target: WatchedTarget::Screen(0),
                },
                WatchedBy {
                    peer: desk,
                    watch: 1,
                    target: WatchedTarget::Screen(0),
                },
            ],
        );
        let screens = screens();
        let ctx = ViewInputContext {
            os: Os::Windows,
            screens: &screens,
            allowed: true,
            window_frame: None,
        };
        let press = |button| Session::ViewButton {
            watch: 1,
            button,
            pressed: true,
        };
        inputs.on_session(laptop, &press(Button::Right), &ctx);
        inputs.on_session(desk, &press(Button::Middle), &ctx);
        assert_eq!(
            inputs.release_peer(Os::Windows, laptop),
            vec![Inject::Button(Button::Right, false)]
        );
        assert_eq!(
            inputs.release_all(Os::Windows),
            vec![Inject::Button(Button::Middle, false)]
        );
    }

    #[test]
    fn scrolling_is_kept_to_a_sensible_amount() {
        let laptop = id("laptop");
        let mut inputs = watching(laptop, WatchedTarget::Screen(0));
        let screens = screens();
        let ctx = ViewInputContext {
            os: Os::Linux,
            screens: &screens,
            allowed: true,
            window_frame: None,
        };
        let scroll = |dx, dy| Session::ViewScroll { watch: 3, dx, dy };
        assert_eq!(
            inputs.on_session(laptop, &scroll(-1.0, 1e9), &ctx),
            vec![Inject::Scroll(-1.0, 100.0)]
        );
        assert!(
            inputs
                .on_session(laptop, &scroll(f32::NAN, 1.0), &ctx)
                .is_empty()
        );
    }
}
