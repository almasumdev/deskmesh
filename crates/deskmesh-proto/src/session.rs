//! Messages for sharing the keyboard and mouse between two connected peers.
//!
//! The controller is the device whose keyboard and mouse are in use; the
//! target is the device being driven. Pointer motion travels as unreliable
//! datagrams ([`Motion`]); everything else uses the reliable control stream.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Edge {
    Left,
    Right,
    Top,
    Bottom,
}

impl Edge {
    pub fn opposite(self) -> Self {
        match self {
            Self::Left => Self::Right,
            Self::Right => Self::Left,
            Self::Top => Self::Bottom,
            Self::Bottom => Self::Top,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Button {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

/// One computer's cell on the shared layout map.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LayoutPlace {
    /// Its device ID in hex.
    pub device: String,
    pub name: String,
    pub col: i32,
    pub row: i32,
}

// New messages go at the end, and none is ever moved or removed: each travels
// as its place in this list, so anything else changes what every later message
// means to a version that doesn't have the change.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum Session {
    /// Controller → target: you are now being controlled. The pointer comes
    /// in through `edge` of the target's desktop, at `position` along it
    /// (0.0 = top or left end, 1.0 = bottom or right end). `held` lists the
    /// keys (USB HID usages) already held down, usually modifiers.
    Enter {
        edge: Edge,
        position: f64,
        held: Vec<u16>,
    },
    /// Controller → target: you are now being controlled, after a jump
    /// shortcut rather than an edge. The pointer goes back to where it was
    /// on the target. `facing` is the target's edge that faces the
    /// controller in the layout, if any, so the pointer can still come back
    /// through it.
    Jump {
        facing: Option<Edge>,
        held: Vec<u16>,
    },
    /// Controller → target: control ends; release everything.
    Leave,
    /// Target → controller: the pointer left the target through `edge`
    /// (the one facing the controller), at `position` along it.
    Exited {
        edge: Edge,
        position: f64,
    },
    /// Target → controller: the [`Session::Enter`] or [`Session::Jump`] was
    /// accepted. Until this arrives, the controller doesn't know its input is
    /// going anywhere.
    Entered,
    /// Target → controller: this computer can't be controlled right now, so
    /// the controller keeps its own pointer.
    Refused {
        reason: Refusal,
    },
    /// Both ways: where every computer sits, as this computer knows it. The
    /// highest version wins, so arranging screens on any computer applies to
    /// all of them.
    Arrangement {
        version: u64,
        places: Vec<LayoutPlace>,
    },
    /// Target → controller: someone used the target's own keyboard or
    /// mouse, so the target takes control back.
    Takeover,
    /// Controller → target: keep the pointer on this computer until told
    /// otherwise, moving it by relative amounts for full-screen apps and games.
    Lock {
        on: bool,
    },
    /// Target → controller: the pointer went past an edge with another computer
    /// beyond it, so carry on to that computer, entering by `edge`.
    Onward {
        /// Its device ID in hex.
        to: String,
        edge: Edge,
        position: f64,
    },
    /// A key by USB HID usage (keyboard page), independent of layout.
    Key {
        usage: u16,
        pressed: bool,
    },
    Button {
        button: Button,
        pressed: bool,
    },
    /// Controller → target, just before every [`Session::Button`]: where the
    /// pointer was and when. Movement travels separately and can be lost or
    /// late, and this makes sure the button acts at the spot the hand was at.
    /// `millis` is the controller's own clock: double clicks are counted by it,
    /// so two clicks the network delivers together are still two clicks. `seq`
    /// is the last [`Motion`] sent before it. A version that doesn't know this
    /// message skips it.
    ButtonAt {
        millis: u32,
        seq: u32,
        course: Course,
    },
    /// Scroll in wheel notches. Positive `dy` scrolls up, positive `dx` right.
    Scroll {
        dx: f32,
        dy: f32,
    },
    /// Ask the peer for its [`PeerStatus`] (diagnostics and tests).
    StatusRequest,
    Status(PeerStatus),
    /// Tests only: ask what is on the peer's clipboard, as a description that
    /// never contains the content. Answered only by a peer started for testing.
    ClipboardStatusRequest,
    ClipboardStatus {
        summary: String,
    },
    /// Target → controller, just before [`Session::Exited`] or
    /// [`Session::Onward`]: how far past the edge the movement that took the
    /// pointer out went, in logical units. The pointer carries on by that much
    /// where it lands, so leaving a computer loses no movement, the same as
    /// entering one.
    Overshoot {
        past: f32,
    },
    /// Target → controller, just before the pointer leaves it (before
    /// [`Session::Overshoot`]): how far it had followed the controller's
    /// movement. The controller goes on sending movement until it hears the
    /// pointer left, and whatever came after this goes on from where the pointer
    /// lands next, so none of it is lost.
    HandedBack {
        course: Course,
    },
    /// Both ways: how big this computer's desktop really is, in millimetres,
    /// so every computer can draw and cross the screens at real size. Sent on
    /// connecting and whenever the screens change. `measured` is false when
    /// nobody knows and the size is a guess from the system's scaling.
    Size {
        width_mm: f32,
        height_mm: f32,
        measured: bool,
    },
    /// Both ways, right after [`Session::Arrangement`] of the same `version`:
    /// how each screen is slid along its row or column, and the screen sizes
    /// people picked for computers that don't report theirs.
    Placement {
        version: u64,
        places: Vec<PlaceDetail>,
    },
    /// Watcher → watched: start sending pictures of `screen`, its place in
    /// the watched computer's [`crate::DeviceInfo::screens`]. The watched
    /// computer opens a new connection for them, starting with
    /// [`crate::Control::Watch`] of the same `watch`. Added in protocol 12.
    WatchStart {
        watch: u32,
        screen: u32,
        quality: WatchQuality,
    },
    /// Watcher → watched: stop sending pictures for `watch`.
    WatchStop {
        watch: u32,
    },
    /// Watched → watcher: pictures for `watch` stopped or never started, with
    /// why in words for the user.
    WatchEnded {
        watch: u32,
        reason: String,
    },
    /// Controller → target: you are now being controlled, because the pointer
    /// moved onto the picture of your `screen` (its place in your
    /// [`crate::DeviceInfo::screens`]) in a Watch window on the controller. The
    /// pointer goes to the matching spot, `x` and `y` along the screen's width
    /// and height (0.0 to 1.0). From then until control ends, movement, courses
    /// and [`Session::Overshoot`] are fractions of that screen's width and
    /// height, so the pointer keeps pace with the hand over the picture
    /// whatever size it is shown at. Every edge of that screen leads back, with
    /// [`Session::LeftView`]. Added in protocol 12; only sent to computers that
    /// can be watched.
    EnterView {
        screen: u32,
        x: f64,
        y: f64,
        held: Vec<u16>,
    },
    /// Target → controller, after [`Session::HandedBack`] and
    /// [`Session::Overshoot`]: the pointer left the watched screen through
    /// `edge`, at `position` along it, so it goes back to the controller just
    /// outside the picture at the matching spot.
    LeftView {
        edge: Edge,
        position: f64,
    },
    /// Watcher → watched: which windows could be watched? Answered with
    /// [`Session::WatchList`]. Sent every few seconds while the Watch page is
    /// open, so the list follows windows opening and closing.
    WatchListRequest,
    /// Watched → watcher: the windows that can be watched now, sorted by app.
    /// Only ordinary app windows that can be seen: never DeskMesh's own, the
    /// desktop, menu bars or windows with no size.
    WatchList {
        windows: Vec<WindowInfo>,
    },
    /// Watcher → watched: like [`Session::WatchStart`], but pictures of one
    /// window, by its `id` in [`Session::WatchList`].
    WatchStartWindow {
        watch: u32,
        window: u64,
        quality: WatchQuality,
    },
    /// Controller → target: like [`Session::EnterView`], but the pointer moved
    /// onto the picture of one of the target's windows, by its `id` in
    /// [`Session::WatchList`]. `x` and `y` are along the window's width and
    /// height (0.0 to 1.0), and so is movement until control ends. Leaving the
    /// window on any side goes back with [`Session::LeftView`], as does the
    /// window closing or being hidden. Added in protocol 13; only sent to
    /// computers that speak it.
    EnterWindowView {
        window: u64,
        x: f64,
        y: f64,
        held: Vec<u16>,
    },
    /// Watcher → watched, for a computer whose own pointer DeskMesh can't
    /// follow (a Linux desktop with Wayland): the pointer is over the picture
    /// for `watch`, at `x` and `y` along the watched screen's width and height
    /// (0.0 to 1.0), so it goes to that spot. The Watch window itself sends this
    /// and the three after it, only while it has the pointer or the keyboard.
    /// Added in protocol 13; only sent to computers that know it.
    ViewPointer {
        watch: u32,
        x: f64,
        y: f64,
    },
    /// Watcher → watched: a mouse button over the picture for `watch`.
    ViewButton {
        watch: u32,
        button: Button,
        pressed: bool,
    },
    /// Watcher → watched: scroll over the picture for `watch`, in wheel
    /// notches as in [`Session::Scroll`].
    ViewScroll {
        watch: u32,
        dx: f32,
        dy: f32,
    },
    /// Watcher → watched: a key typed into the Watch window for `watch`, by USB
    /// HID usage as in [`Session::Key`].
    ViewKey {
        watch: u32,
        usage: u16,
        pressed: bool,
    },
    /// Watched → watcher: where the watched computer's own pointer is on the
    /// picture for `watch`, at `x` and `y` along the watched screen's or
    /// window's width and height (0.0 to 1.0), so the Watch window can keep it
    /// in view when zoomed. `shown` is false while the pointer is off the
    /// picture or hidden. Sent only when it moves, at most 30 times a second.
    /// Added in protocol 14; only sent to computers that know it.
    WatchPointer {
        watch: u32,
        x: f32,
        y: f32,
        shown: bool,
    },
    /// Asker → runner: give `prompt` to Claude Code on the runner, in the
    /// way `target` says, and answer with [`Session::AgentAnswer`] of the
    /// same `ask`. Refused unless the runner's person turned this on. Added
    /// in protocol 15; only sent to computers that know it.
    AgentAsk {
        ask: u64,
        prompt: String,
        target: AgentTarget,
    },
    /// Runner → asker: how [`Session::AgentAsk`] `ask` went.
    AgentAnswer {
        ask: u64,
        outcome: AgentOutcome,
    },
    /// Asker → runner: which Claude Code conversations the runner has, newest
    /// first, answered with [`Session::AgentSessions`].
    AgentSessionsRequest {
        ask: u64,
    },
    /// Runner → asker: the conversations, or why not.
    AgentSessions {
        ask: u64,
        sessions: Result<Vec<AgentSession>, String>,
    },
    /// Asker → runner: which Claude Code chats are open on the runner now,
    /// answered with [`Session::AgentChats`]. Added in protocol 16; only sent
    /// to computers that know it.
    AgentChatsRequest {
        ask: u64,
    },
    /// Runner → asker: the open chats, or why not.
    AgentChats {
        ask: u64,
        chats: Result<Vec<AgentChat>, String>,
    },
}

/// Where on the runner a prompt goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentTarget {
    /// A new conversation, in `folder` or else the runner's own choice.
    New { folder: Option<String> },
    /// More of conversation `session`, which nothing else may be using.
    Continue { session: String },
    /// A copy of conversation `session`, with all of its history, leaving
    /// the conversation itself as it is (it may be open in a window).
    Copy { session: String },
    /// Typed into `chat`, a chat open on the runner (its id or its name), as
    /// a message from another Claude; its answer comes back. Protocol 16.
    Open { chat: String },
}

/// What came of a prompt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum AgentOutcome {
    /// Claude's answer, and the conversation it is in, for more of it.
    Answered {
        text: String,
        session: String,
        failed: bool,
    },
    /// It didn't get to Claude, with why in words for a person.
    Refused { reason: String },
}

/// One Claude Code conversation on the runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentSession {
    pub id: String,
    /// The folder it works in.
    pub folder: String,
    /// The start of its first prompt, to tell it by.
    pub title: String,
    /// Seconds since 1970 when it last changed.
    pub changed: u64,
}

/// One Claude Code chat open on the runner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentChat {
    /// Its conversation id.
    pub session: String,
    /// Its name, as shown in its window.
    pub name: String,
    /// The folder it works in.
    pub folder: String,
    /// Whether it is answering something now.
    pub busy: bool,
}

/// A window that can be watched, as [`Session::WatchList`] gives it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WindowInfo {
    /// The system's own number for the window, which stays the same while it
    /// is open.
    pub id: u64,
    /// The app it belongs to, like "Mail".
    pub app: String,
    pub title: String,
    /// Its size in pixels.
    pub width: u32,
    pub height: u32,
}

impl Session {
    /// Whether this is about Watch, which the app handles, rather than the
    /// keyboard and mouse.
    pub fn is_watch(&self) -> bool {
        matches!(
            self,
            Self::WatchStart { .. }
                | Self::WatchStop { .. }
                | Self::WatchEnded { .. }
                | Self::WatchListRequest
                | Self::WatchList { .. }
                | Self::WatchStartWindow { .. }
                | Self::WatchPointer { .. }
        )
    }

    /// Whether the app handles this rather than keyboard and mouse sharing:
    /// Watch, and prompts for Claude Code between computers.
    pub fn is_for_app(&self) -> bool {
        self.is_watch()
            || matches!(
                self,
                Self::AgentAsk { .. }
                    | Self::AgentAnswer { .. }
                    | Self::AgentSessionsRequest { .. }
                    | Self::AgentSessions { .. }
                    | Self::AgentChatsRequest { .. }
                    | Self::AgentChats { .. }
            )
    }

    /// Whether this is input sent from a Watch window itself, for the picture
    /// it shows, rather than by keyboard and mouse sharing.
    pub fn is_view_input(&self) -> bool {
        matches!(
            self,
            Self::ViewPointer { .. }
                | Self::ViewButton { .. }
                | Self::ViewScroll { .. }
                | Self::ViewKey { .. }
        )
    }

    /// The watch a [`Self::is_view_input`] message is for.
    pub fn view_input_watch(&self) -> Option<u32> {
        match self {
            Self::ViewPointer { watch, .. }
            | Self::ViewButton { watch, .. }
            | Self::ViewScroll { watch, .. }
            | Self::ViewKey { watch, .. } => Some(*watch),
            _ => None,
        }
    }
}

/// What a watcher wants the pictures to be like.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchQuality {
    /// Largest picture, in pixels; a bigger screen is made smaller to fit.
    pub max_width: u16,
    pub max_height: u16,
    /// Pictures a second, at most.
    pub fps: u8,
    /// Thousands of bits a second to aim for.
    pub kbps: u32,
    /// Draw the watched computer's pointer into the pictures.
    pub show_pointer: bool,
}

/// Watcher → watched, on a picture connection's first stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum VideoDown {
    /// Picture `frame` arrived. The watched computer keeps only a picture or
    /// two on the way, so a slow network gets fewer pictures, never late ones.
    Got { frame: u32 },
    /// A picture was lost or couldn't be shown: send a whole one next.
    Keyframe,
    /// From now on, pictures like this.
    Quality(WatchQuality),
}

/// The part of a computer's place that older versions don't know.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PlaceDetail {
    /// Its device ID in hex.
    pub device: String,
    /// How far its screen's middle sits right of its column's middle, in
    /// millimetres. Matters for the computers above and below it.
    pub x_mm: f32,
    /// How far its screen's middle sits below its row's middle, in
    /// millimetres. Matters for the computers left and right of it.
    pub y_mm: f32,
    /// The screen's diagonal in inches as someone picked it, or 0.
    pub inches: f32,
}

/// Why a computer won't be controlled.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Refusal {
    /// DeskMesh there lacks the OS permissions it needs to act on input. If
    /// neither is missing, it has them now but hasn't restarted yet.
    NoPermission {
        accessibility_missing: bool,
        input_monitoring_missing: bool,
    },
    /// Sharing is turned off there.
    Paused,
    /// A Linux desktop without the input portals DeskMesh needs.
    UnsupportedDesktop,
    /// This computer isn't allowed to control that one.
    NotAllowed,
    /// It can't act on input right now: its screen is locked, or its desktop
    /// hasn't let DeskMesh in yet.
    NotReady,
}

/// A copied item travelling to another computer, on a QUIC stream of its own.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ClipboardData {
    Text(String),
    Png(Vec<u8>),
    /// Formatted text, with plain text for apps that can't use it.
    Html {
        html: String,
        text: String,
    },
}

impl ClipboardData {
    /// Formatted text goes after a plain copy of itself. A version that doesn't
    /// know about formatting reads the plain copy and stops there, so a copy still
    /// reaches it.
    pub fn encode(&self) -> Vec<u8> {
        let mut bytes = Vec::new();
        if let Self::Html { text, .. } = self {
            bytes = postcard::to_stdvec(&Self::Text(text.clone())).unwrap_or_default();
        }
        bytes.extend(postcard::to_stdvec(self).unwrap_or_default());
        bytes
    }

    /// Takes the fullest version it can read.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (first, rest) = postcard::take_from_bytes::<Self>(bytes).ok()?;
        match postcard::from_bytes::<Self>(rest) {
            Ok(fuller) if !rest.is_empty() => Some(fuller),
            _ => Some(first),
        }
    }
}

/// A peer's view of the session, for diagnostics and tests.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PeerStatus {
    /// "local", "sending" or "receiving".
    pub mode: String,
    /// Where the peer's pointer is, in its own desktop coordinates.
    pub pointer: (f64, f64),
    /// Keys the peer is holding down on behalf of a controller.
    pub held: Vec<u16>,
}

/// Pointer movement, sent as a datagram. Movement is in logical units (one
/// unit is about one pixel at 100% scaling), so it feels the same on screens
/// with different scaling. A zero movement is a heartbeat that keeps the
/// connection, and Wi-Fi radios on the way, awake.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Motion {
    /// Increases with every datagram, so late or reordered ones are dropped.
    pub seq: u32,
    pub dx: f32,
    pub dy: f32,
}

/// How far the pointer has moved in all since it arrived on the target, sent
/// after a [`Motion`] in the same datagram. Each datagram carries the whole
/// distance so far, so one that is lost or late on the network costs nothing:
/// the next one, even a heartbeat, makes up for it. Versions that don't know it
/// read the `Motion` and ignore the rest.
#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct Course {
    /// Counts the controller's visits, so a datagram from an earlier one that
    /// turns up late is never taken for this one.
    pub visit: u32,
    pub x: f64,
    pub y: f64,
}

impl Motion {
    pub fn encode(&self) -> Vec<u8> {
        postcard::to_stdvec(self).unwrap_or_default()
    }

    /// The datagram for this movement and, if known, the course so far.
    pub fn encode_with(&self, course: Option<Course>) -> Vec<u8> {
        let mut bytes = self.encode();
        if let Some(course) = course {
            bytes.extend(postcard::to_stdvec(&course).unwrap_or_default());
        }
        bytes
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        postcard::from_bytes(bytes).ok()
    }

    /// Reads a datagram, with the course if the sender included one.
    pub fn decode_with(bytes: &[u8]) -> Option<(Self, Option<Course>)> {
        let (motion, rest) = postcard::take_from_bytes::<Self>(bytes).ok()?;
        let course = postcard::from_bytes::<Course>(rest)
            .ok()
            .filter(|c| c.x.is_finite() && c.y.is_finite());
        Some((motion, course))
    }

    /// This movement merged with an earlier one that has not been sent.
    pub fn after(self, earlier: Self) -> Self {
        Self {
            seq: self.seq,
            dx: earlier.dx + self.dx,
            dy: earlier.dy + self.dy,
        }
    }

    /// True if `self` came after `previous`, allowing for wrap-around.
    pub fn is_newer_than(&self, previous: u32) -> bool {
        let gap = self.seq.wrapping_sub(previous);
        gap != 0 && gap < u32::MAX / 2
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prompts_for_claude_go_to_the_app() {
        let target = AgentTarget::New { folder: None };
        for msg in [
            Session::AgentAsk {
                ask: 1,
                prompt: "x".into(),
                target,
            },
            Session::AgentAnswer {
                ask: 1,
                outcome: AgentOutcome::Refused {
                    reason: String::new(),
                },
            },
            Session::AgentSessionsRequest { ask: 1 },
            Session::AgentSessions {
                ask: 1,
                sessions: Ok(Vec::new()),
            },
            Session::AgentChatsRequest { ask: 1 },
            Session::AgentChats {
                ask: 1,
                chats: Ok(Vec::new()),
            },
            Session::WatchListRequest,
        ] {
            assert!(msg.is_for_app(), "{msg:?}");
        }
        assert!(!Session::Leave.is_for_app());
    }

    /// Each message travels as its place in the list. 0.1.14 put a new one in
    /// the middle, which made scrolling from 0.1.13 mean something else.
    #[test]
    fn every_message_keeps_its_place() {
        let place = |msg: Session| postcard::to_stdvec(&msg).unwrap()[0];
        let course = Course {
            visit: 0,
            x: 0.0,
            y: 0.0,
        };
        assert_eq!(place(Session::Leave), 2);
        assert_eq!(place(Session::Entered), 4);
        assert_eq!(place(Session::Takeover), 7);
        assert_eq!(
            place(Session::Key {
                usage: 0,
                pressed: true
            }),
            10
        );
        assert_eq!(
            place(Session::Button {
                button: Button::Left,
                pressed: true
            }),
            11
        );
        assert_eq!(
            place(Session::ButtonAt {
                millis: 0,
                seq: 0,
                course
            }),
            12
        );
        assert_eq!(place(Session::Scroll { dx: 0.0, dy: 0.0 }), 13);
        assert_eq!(place(Session::StatusRequest), 14);
        assert_eq!(place(Session::ClipboardStatusRequest), 16);
        assert_eq!(place(Session::Overshoot { past: 0.0 }), 18);
        assert_eq!(place(Session::HandedBack { course }), 19);
        assert_eq!(
            place(Session::Size {
                width_mm: 0.0,
                height_mm: 0.0,
                measured: false
            }),
            20
        );
        assert_eq!(
            place(Session::Placement {
                version: 0,
                places: Vec::new()
            }),
            21
        );
        let quality = WatchQuality {
            max_width: 0,
            max_height: 0,
            fps: 0,
            kbps: 0,
            show_pointer: false,
        };
        assert_eq!(
            place(Session::WatchStart {
                watch: 0,
                screen: 0,
                quality
            }),
            22
        );
        assert_eq!(place(Session::WatchStop { watch: 0 }), 23);
        assert_eq!(
            place(Session::EnterView {
                screen: 0,
                x: 0.0,
                y: 0.0,
                held: Vec::new()
            }),
            25
        );
        assert_eq!(
            place(Session::LeftView {
                edge: Edge::Left,
                position: 0.0
            }),
            26
        );
        assert_eq!(place(Session::WatchListRequest), 27);
        assert_eq!(
            place(Session::WatchList {
                windows: Vec::new()
            }),
            28
        );
        assert_eq!(
            place(Session::WatchStartWindow {
                watch: 0,
                window: 0,
                quality
            }),
            29
        );
        assert_eq!(
            place(Session::EnterWindowView {
                window: 0,
                x: 0.0,
                y: 0.0,
                held: Vec::new()
            }),
            30
        );
        assert_eq!(
            place(Session::ViewPointer {
                watch: 0,
                x: 0.0,
                y: 0.0
            }),
            31
        );
        assert_eq!(
            place(Session::ViewButton {
                watch: 0,
                button: Button::Left,
                pressed: true
            }),
            32
        );
        assert_eq!(
            place(Session::ViewScroll {
                watch: 0,
                dx: 0.0,
                dy: 0.0
            }),
            33
        );
        assert_eq!(
            place(Session::ViewKey {
                watch: 0,
                usage: 0,
                pressed: true
            }),
            34
        );
        assert_eq!(
            place(Session::WatchPointer {
                watch: 0,
                x: 0.0,
                y: 0.0,
                shown: true
            }),
            35
        );
        assert_eq!(place(Session::AgentSessionsRequest { ask: 0 }), 38);
        assert_eq!(place(Session::AgentChatsRequest { ask: 0 }), 40);
    }

    /// A new place for a prompt goes at the end, so older targets keep theirs.
    #[test]
    fn prompt_targets_keep_their_places() {
        let place = |target: AgentTarget| postcard::to_stdvec(&target).unwrap()[0];
        assert_eq!(place(AgentTarget::New { folder: None }), 0);
        assert_eq!(
            place(AgentTarget::Copy {
                session: String::new()
            }),
            2
        );
        assert_eq!(
            place(AgentTarget::Open {
                chat: String::new()
            }),
            3
        );
    }

    #[test]
    fn the_watched_pointer_reads_back_as_sent() {
        for msg in [
            Session::WatchPointer {
                watch: 3,
                x: 0.125,
                y: 0.875,
                shown: true,
            },
            Session::WatchPointer {
                watch: 3,
                x: 0.0,
                y: 0.0,
                shown: false,
            },
        ] {
            let bytes = postcard::to_stdvec(&msg).unwrap();
            assert_eq!(postcard::from_bytes::<Session>(&bytes).unwrap(), msg);
            assert!(msg.is_watch(), "the app's Watch hub takes it");
            assert!(!msg.is_view_input());
        }
    }

    #[test]
    fn input_from_a_watch_window_reads_back_as_sent() {
        let messages = [
            Session::ViewPointer {
                watch: 7,
                x: 0.25,
                y: 0.75,
            },
            Session::ViewButton {
                watch: 7,
                button: Button::Right,
                pressed: false,
            },
            Session::ViewScroll {
                watch: 7,
                dx: -1.0,
                dy: 2.5,
            },
            Session::ViewKey {
                watch: 7,
                usage: 0x04,
                pressed: true,
            },
            Session::EnterWindowView {
                window: 9,
                x: 0.5,
                y: 0.5,
                held: vec![0xE1],
            },
        ];
        for msg in messages {
            let bytes = postcard::to_stdvec(&msg).unwrap();
            assert_eq!(postcard::from_bytes::<Session>(&bytes).unwrap(), msg);
            let input = !matches!(msg, Session::EnterWindowView { .. });
            assert_eq!(msg.is_view_input(), input);
            assert_eq!(msg.view_input_watch(), input.then_some(7));
            assert!(
                !msg.is_watch(),
                "the app hands them to sharing, which injects"
            );
        }
    }

    #[test]
    fn entering_a_watched_window_reads_back_the_same() {
        let msg = Session::EnterWindowView {
            window: 0x1234_5678_9abc,
            x: 0.25,
            y: 0.75,
            held: vec![0xE1, 0xE3],
        };
        let bytes = postcard::to_stdvec(&msg).unwrap();
        assert_eq!(postcard::from_bytes::<Session>(&bytes).unwrap(), msg);
        assert!(
            !msg.is_watch(),
            "pointer handoff is the keyboard and mouse's"
        );
    }

    #[test]
    fn watch_messages_go_to_the_app_and_the_rest_to_the_keyboard_and_mouse() {
        assert!(Session::WatchListRequest.is_watch());
        assert!(
            Session::WatchList {
                windows: Vec::new()
            }
            .is_watch()
        );
        assert!(Session::WatchStop { watch: 1 }.is_watch());
        assert!(!Session::Leave.is_watch());
        assert!(!Session::Scroll { dx: 0.0, dy: 1.0 }.is_watch());
        assert!(
            !Session::LeftView {
                edge: Edge::Left,
                position: 0.0
            }
            .is_watch(),
            "pointer handoff is the keyboard and mouse's"
        );
    }

    #[test]
    fn a_version_that_knows_no_formatting_still_gets_the_text() {
        let copy = ClipboardData::Html {
            html: "<b>bold</b>".to_string(),
            text: "bold".to_string(),
        };
        let bytes = copy.encode();
        // What older versions do: read one item and ignore the rest.
        let older: ClipboardData = postcard::from_bytes(&bytes).unwrap();
        assert_eq!(older, ClipboardData::Text("bold".to_string()));
        assert_eq!(ClipboardData::decode(&bytes), Some(copy));
    }

    #[test]
    fn older_versions_read_movement_that_carries_a_course() {
        let motion = Motion {
            seq: 7,
            dx: 3.0,
            dy: -2.0,
        };
        let course = Course {
            visit: 4,
            x: 120.5,
            y: -40.0,
        };
        let bytes = motion.encode_with(Some(course));
        // What older versions do: read a Motion and ignore the rest.
        assert_eq!(Motion::decode(&bytes), Some(motion));
        assert_eq!(Motion::decode_with(&bytes), Some((motion, Some(course))));
        // And movement from an older version still reads.
        assert_eq!(Motion::decode_with(&motion.encode()), Some((motion, None)));
    }

    #[test]
    fn plain_copies_read_as_they_always_did() {
        for copy in [
            ClipboardData::Text("hello".to_string()),
            ClipboardData::Png(vec![1, 2, 3]),
        ] {
            assert_eq!(ClipboardData::decode(&copy.encode()), Some(copy));
        }
        assert_eq!(ClipboardData::decode(&[]), None);
    }
}
