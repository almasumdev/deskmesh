//! Input from a Watch window itself, for computers whose own pointer DeskMesh
//! can't follow.
//!
//! Normally keyboard and mouse sharing sees the pointer move onto a picture and
//! hands control to the computer shown, as at the edge of a screen. A Linux
//! desktop with Wayland tells no app where the pointer is outside its own
//! windows, so there the Watch window sends what happens over its picture
//! instead: where the pointer is, as fractions of the watched screen, and
//! buttons, scrolling and keys. Everything pressed is let go again when the
//! window loses the keyboard, closes or stops taking input, so nothing stays
//! held on the other computer.

use std::collections::BTreeSet;

use deskmesh_core::Os;
use deskmesh_proto::keys;
use deskmesh_proto::{Button, Session};

/// Whether Watch windows send input themselves: where sharing can't follow
/// the pointer here (Wayland), or isn't running at all. `forced` is for trying
/// it anywhere.
pub fn wanted(sharing_runs: bool, sees_only_edge_arrivals: bool, forced: bool) -> bool {
    forced || !sharing_runs || sees_only_edge_arrivals
}

/// A rectangle in the window, in Slint's logical pixels.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Frame {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Frame {
    fn contains(&self, (x, y): (f64, f64)) -> bool {
        x >= self.x && x < self.x + self.width && y >= self.y && y < self.y + self.height
    }
}

/// Where the watched screen is drawn in the window, and the part of that which
/// can be seen and takes the pointer. With Fit there are bars beside or above
/// the picture, which aren't the screen; with Fill or Actual size its edges
/// can be cut off.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Picture {
    pub drawn: Frame,
    pub area: Frame,
}

impl Picture {
    /// Where a point of the window is on the watched screen, as fractions of
    /// its width and height (0.0 to 1.0), or `None` off the part that takes
    /// the pointer.
    pub fn fraction_at(&self, point: (f64, f64)) -> Option<(f64, f64)> {
        if self.drawn.width < 1.0 || self.drawn.height < 1.0 || !self.area.contains(point) {
            return None;
        }
        Some(self.clamped_fraction_at(point))
    }

    /// Like [`Self::fraction_at`], but anywhere, held to the screen's edges: a
    /// drag that goes off the picture keeps going on the watched screen.
    pub fn clamped_fraction_at(&self, (x, y): (f64, f64)) -> (f64, f64) {
        let along = |at: f64, start: f64, size: f64| {
            if size < 1.0 {
                0.5
            } else {
                ((at - start) / size).clamp(0.0, 1.0)
            }
        };
        (
            along(x, self.drawn.x, self.drawn.width),
            along(y, self.drawn.y, self.drawn.height),
        )
    }
}

/// A key's USB HID usage from the physical key number the window system gave
/// the window: an input event code on Linux (X11 keycodes are those plus 8),
/// a virtual key code on macOS, a scan code with 0xE000 for extended keys on
/// Windows. The same tables as sharing uses.
pub fn hid_from_scancode(os: Os, scancode: u32) -> Option<u16> {
    match os {
        Os::Linux => os.to_hid(scancode.checked_add(8)?),
        Os::Mac | Os::Windows => os.to_hid(scancode),
    }
}

/// How keys and scrolling go to the other computer, from the settings that
/// sharing uses too.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Options {
    /// Ctrl acts as Cmd/Windows on the other system, and the other way round,
    /// when one of the two is a Mac.
    pub swap_ctrl_cmd: bool,
    pub reverse_scroll: bool,
}

/// What one Watch window has sent and holds down on the other computer.
#[derive(Debug, Default)]
pub struct WindowInput {
    watch: u32,
    /// Keys down there, by the HID usage sent.
    keys: BTreeSet<u16>,
    buttons: Vec<Button>,
    /// Whether the pointer is over the picture.
    over: bool,
}

impl WindowInput {
    pub fn new(watch: u32) -> Self {
        Self {
            watch,
            ..Self::default()
        }
    }

    pub fn holds_anything(&self) -> bool {
        !self.keys.is_empty() || !self.buttons.is_empty()
    }

    /// The pointer moved to `point` in the window.
    pub fn pointer(&mut self, picture: &Picture, point: (f64, f64)) -> Option<Session> {
        let watch = self.watch;
        match picture.fraction_at(point) {
            Some((x, y)) => {
                self.over = true;
                Some(Session::ViewPointer { watch, x, y })
            }
            None => {
                self.over = false;
                // A drag that started on the picture follows the hand along
                // its edge.
                let (x, y) = picture.clamped_fraction_at(point);
                (!self.buttons.is_empty()).then_some(Session::ViewPointer { watch, x, y })
            }
        }
    }

    /// The pointer left the window.
    pub fn pointer_left(&mut self) {
        self.over = false;
    }

    /// A press counts only over the picture; a release only for a press sent.
    pub fn button(&mut self, button: Button, pressed: bool) -> Option<Session> {
        if pressed {
            if !self.over || self.buttons.contains(&button) {
                return None;
            }
            self.buttons.push(button);
        } else {
            let at = self.buttons.iter().position(|b| *b == button)?;
            self.buttons.remove(at);
        }
        Some(Session::ViewButton {
            watch: self.watch,
            button,
            pressed,
        })
    }

    /// Scrolling over the picture, in wheel notches. Positive `dy` scrolls up,
    /// positive `dx` right.
    pub fn scroll(&mut self, dx: f64, dy: f64, options: Options) -> Option<Session> {
        if !self.over || !dx.is_finite() || !dy.is_finite() || (dx == 0.0 && dy == 0.0) {
            return None;
        }
        let direction = if options.reverse_scroll { -1.0 } else { 1.0 };
        Some(Session::ViewScroll {
            watch: self.watch,
            dx: (dx * direction) as f32,
            dy: (dy * direction) as f32,
        })
    }

    /// A key, by HID usage, typed into the window while it has the keyboard.
    /// A repeat goes again as a press, as with sharing. A release only goes
    /// for a key whose press went.
    pub fn key(
        &mut self,
        usage: u16,
        pressed: bool,
        (here, there): (Os, Option<Os>),
        options: Options,
    ) -> Option<Session> {
        let differs = there.is_some_and(|there| (here == Os::Mac) != (there == Os::Mac));
        let usage = if options.swap_ctrl_cmd && differs {
            keys::swap_ctrl_meta(usage)
        } else {
            usage
        };
        if pressed {
            self.keys.insert(usage);
        } else if !self.keys.remove(&usage) {
            return None;
        }
        Some(Session::ViewKey {
            watch: self.watch,
            usage,
            pressed,
        })
    }

    /// Lets go of everything this window holds on the other computer: buttons
    /// first, then keys, modifiers last, so a held modifier never changes what
    /// the others do.
    pub fn release_all(&mut self) -> Vec<Session> {
        let watch = self.watch;
        let mut out: Vec<Session> = self
            .buttons
            .drain(..)
            .map(|button| Session::ViewButton {
                watch,
                button,
                pressed: false,
            })
            .collect();
        out.extend(
            std::mem::take(&mut self.keys)
                .into_iter()
                .map(|usage| Session::ViewKey {
                    watch,
                    usage,
                    pressed: false,
                }),
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A 1920x1080 screen fitted into an 800x600 window below a 44 px bar:
    /// 800x450 with bars above and below.
    fn fitted() -> Picture {
        let drawn = Frame {
            x: 0.0,
            y: 44.0 + (556.0 - 450.0) / 2.0,
            width: 800.0,
            height: 450.0,
        };
        Picture { drawn, area: drawn }
    }

    #[test]
    fn a_point_on_the_picture_is_the_same_spot_on_the_watched_screen() {
        let picture = fitted();
        assert_eq!(picture.fraction_at((400.0, 97.0 + 225.0)), Some((0.5, 0.5)));
        assert_eq!(picture.fraction_at((0.0, 97.0)), Some((0.0, 0.0)));
        assert_eq!(
            picture.fraction_at((200.0, 97.0 + 337.5)),
            Some((0.25, 0.75))
        );
    }

    #[test]
    fn the_bars_beside_a_fitted_picture_are_not_the_screen() {
        let picture = fitted();
        // Above and below the picture, and the bar at the top.
        assert_eq!(picture.fraction_at((400.0, 60.0)), None);
        assert_eq!(picture.fraction_at((400.0, 590.0)), None);
        assert_eq!(picture.fraction_at((400.0, 10.0)), None);
        // Past the right edge.
        assert_eq!(picture.fraction_at((800.0, 300.0)), None);
        // A drag there stays at the edge of the screen.
        assert_eq!(picture.clamped_fraction_at((900.0, 60.0)), (1.0, 0.0));
    }

    #[test]
    fn a_filled_window_counts_only_the_part_that_shows() {
        // The 16:10 screen fills a 16:9 window: 1600x1000 drawn at y -100,
        // of which 1600x900 shows below the bar.
        let picture = Picture {
            drawn: Frame {
                x: 0.0,
                y: -56.0,
                width: 1600.0,
                height: 1000.0,
            },
            area: Frame {
                x: 0.0,
                y: 44.0,
                width: 1600.0,
                height: 856.0,
            },
        };
        assert_eq!(picture.fraction_at((800.0, 444.0)), Some((0.5, 0.5)));
        assert_eq!(picture.fraction_at((800.0, 20.0)), None, "under the bar");
        let (_, top) = picture.fraction_at((0.0, 44.0)).unwrap();
        assert!((top - 0.1).abs() < 1e-9);
    }

    #[test]
    fn nothing_is_taken_before_there_is_a_picture() {
        let empty = Frame {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 0.0,
        };
        let picture = Picture {
            drawn: empty,
            area: empty,
        };
        assert_eq!(picture.fraction_at((0.0, 0.0)), None);
        assert_eq!(picture.clamped_fraction_at((10.0, 10.0)), (0.5, 0.5));
    }

    #[test]
    fn physical_keys_become_the_usages_sharing_sends() {
        // A: input event code 30 on Linux, virtual key 0 on a Mac, scan code
        // 0x1E on Windows.
        assert_eq!(hid_from_scancode(Os::Linux, 30), Some(0x04));
        assert_eq!(hid_from_scancode(Os::Mac, 0x00), Some(0x04));
        assert_eq!(hid_from_scancode(Os::Windows, 0x1E), Some(0x04));
        // Left Shift and Right Ctrl, an extended key on Windows.
        assert_eq!(
            hid_from_scancode(Os::Linux, 42),
            Some(keys::usage::LEFT_SHIFT)
        );
        assert_eq!(
            hid_from_scancode(Os::Windows, 0xE01D),
            Some(keys::usage::RIGHT_CTRL)
        );
        assert_eq!(hid_from_scancode(Os::Linux, u32::MAX), None);
    }

    #[test]
    fn ctrl_and_cmd_swap_only_between_a_mac_and_another_system() {
        let swap = Options {
            swap_ctrl_cmd: true,
            reverse_scroll: false,
        };
        let mut input = WindowInput::new(1);
        let sent = input.key(
            keys::usage::LEFT_CTRL,
            true,
            (Os::Linux, Some(Os::Mac)),
            swap,
        );
        assert_eq!(
            sent,
            Some(Session::ViewKey {
                watch: 1,
                usage: keys::usage::LEFT_META,
                pressed: true
            })
        );
        // Its release is swapped the same way, so the press is let go.
        assert!(
            input
                .key(
                    keys::usage::LEFT_CTRL,
                    false,
                    (Os::Linux, Some(Os::Mac)),
                    swap
                )
                .is_some()
        );
        assert!(!input.holds_anything());
        let same = input.key(
            keys::usage::LEFT_CTRL,
            true,
            (Os::Linux, Some(Os::Windows)),
            swap,
        );
        assert!(matches!(
            same,
            Some(Session::ViewKey { usage, .. }) if usage == keys::usage::LEFT_CTRL
        ));
    }

    #[test]
    fn buttons_and_scrolling_count_only_over_the_picture() {
        let picture = fitted();
        let options = Options::default();
        let mut input = WindowInput::new(4);
        assert_eq!(input.pointer(&picture, (400.0, 10.0)), None, "on the bar");
        assert_eq!(input.button(Button::Left, true), None);
        assert_eq!(input.scroll(0.0, 1.0, options), None);
        assert!(input.pointer(&picture, (400.0, 300.0)).is_some());
        assert!(input.over);
        assert!(input.button(Button::Left, true).is_some());
        assert_eq!(input.button(Button::Left, true), None, "already down");
        // Dragged off the picture, the pointer stays at its edge there.
        assert_eq!(
            input.pointer(&picture, (400.0, 10.0)),
            Some(Session::ViewPointer {
                watch: 4,
                x: 0.5,
                y: 0.0
            })
        );
        assert!(input.button(Button::Left, false).is_some());
        assert_eq!(input.button(Button::Left, false), None, "already up");
        input.pointer(&picture, (400.0, 300.0));
        let reversed = Options {
            swap_ctrl_cmd: false,
            reverse_scroll: true,
        };
        assert_eq!(
            input.scroll(0.5, 1.0, reversed),
            Some(Session::ViewScroll {
                watch: 4,
                dx: -0.5,
                dy: -1.0
            })
        );
    }

    #[test]
    fn everything_held_is_let_go_when_the_window_loses_the_keyboard() {
        let picture = fitted();
        let options = Options::default();
        let oses = (Os::Linux, Some(Os::Mac));
        let mut input = WindowInput::new(9);
        input.pointer(&picture, (400.0, 300.0));
        input.key(keys::usage::LEFT_SHIFT, true, oses, options);
        input.key(0x04, true, oses, options);
        input.key(0x04, true, oses, options); // a repeat
        input.button(Button::Right, true);
        assert!(input.holds_anything());
        assert_eq!(
            input.release_all(),
            vec![
                Session::ViewButton {
                    watch: 9,
                    button: Button::Right,
                    pressed: false
                },
                Session::ViewKey {
                    watch: 9,
                    usage: 0x04,
                    pressed: false
                },
                Session::ViewKey {
                    watch: 9,
                    usage: keys::usage::LEFT_SHIFT,
                    pressed: false
                },
            ]
        );
        assert!(!input.holds_anything());
        assert!(input.release_all().is_empty(), "nothing twice");
        // The real releases that come later aren't sent again.
        assert_eq!(input.key(0x04, false, oses, options), None);
        assert_eq!(input.button(Button::Right, false), None);
    }

    #[test]
    fn windows_send_input_only_where_sharing_cannot_follow_the_pointer() {
        assert!(!wanted(true, false, false), "a Mac or Windows PC, or X11");
        assert!(wanted(true, true, false), "Wayland");
        assert!(wanted(false, false, false), "sharing isn't running");
        assert!(wanted(true, false, true), "asked for");
    }
}
