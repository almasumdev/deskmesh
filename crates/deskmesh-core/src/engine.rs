//! The control state machine. It decides which computer the keyboard and
//! mouse drive, and turns input and peer messages into actions. It does no
//! I/O itself, so all of its behavior is unit-tested.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use deskmesh_net::DeviceId;
use deskmesh_proto::keys::{self, usage};
use deskmesh_proto::{Button, Course, Edge, Motion, PeerStatus, Refusal, Screen, Session};

use crate::layout::Reach;
use crate::view::{Shown, ViewArea};

/// Asks the system which window is in front at a point of the desktop, by the
/// id it gives windows. `None` when it can't tell.
pub type WindowProbe = fn(f64, f64) -> Option<u64>;

/// Asks the system where one of this computer's windows is now, by the id it
/// gives windows: x, y, width and height in the same desktop coordinates as
/// the screens. `None` when it is closed, hidden or can't be found.
pub type WindowFrame = fn(u64) -> Option<(f64, f64, f64, f64)>;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Os {
    Mac,
    Windows,
    Linux,
}

impl Os {
    pub fn from_name(name: &str) -> Self {
        match name {
            "macOS" => Self::Mac,
            "Windows" => Self::Windows,
            _ => Self::Linux,
        }
    }

    pub fn to_hid(self, code: u32) -> Option<u16> {
        match self {
            Self::Mac => keys::mac::to_hid(code),
            Self::Windows => keys::windows::to_hid(code),
            Self::Linux => keys::linux::to_hid(code),
        }
    }

    pub fn from_hid(self, usage: u16) -> Option<u32> {
        match self {
            Self::Mac => keys::mac::from_hid(usage),
            Self::Windows => keys::windows::from_hid(usage),
            Self::Linux => keys::linux::from_hid(usage),
        }
    }

    /// Desktop units per logical unit at a screen's scale. macOS already
    /// works in logical points; Windows works in physical pixels.
    pub(crate) fn units_per_logical(self, scale: f64) -> f64 {
        match self {
            Self::Windows => scale.max(0.5),
            _ => 1.0,
        }
    }
}

/// Desktop units per logical unit on a screen whose real width is known, taking
/// a logical unit as a 96th of an inch of the picture itself. Movement sent in
/// those covers the same distance on every screen, whatever its size and
/// sharpness, as it would across one big screen.
pub fn units_per_logical_by_size(width_units: f64, width_mm: f64) -> Option<f64> {
    let per_inch = width_units / (width_mm / 25.4);
    let units = per_inch / 96.0;
    (units.is_finite() && (0.25..=8.0).contains(&units)).then_some(units)
}

/// Input from this computer's own keyboard and mouse. Key codes are native.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum LocalInput {
    Motion { x: f64, y: f64, dx: f64, dy: f64 },
    Button { button: Button, pressed: bool },
    Scroll { dx: f64, dy: f64 },
    Key { code: u32, pressed: bool },
}

/// Something to do to this computer's input. Key codes are native.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum Inject {
    MoveTo(f64, f64),
    MoveBy(f64, f64),
    Button(Button, bool),
    Scroll(f64, f64),
    Key(u32, bool),
    /// When the controller's next button press was made, on its own clock.
    PressTime(u32),
    ReleaseAll,
    /// Nothing to do but be ready: a pointer is nearing this computer.
    Warm,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Action {
    Send(DeviceId, Session),
    Motion(DeviceId, Motion),
    Inject(Inject),
    /// Block (true) or pass (false) this computer's own input.
    Block(bool),
    /// Where this computer's hidden pointer has to be before it is shown again,
    /// so it never appears somewhere else first.
    LandAt(f64, f64),
    /// Hide this computer's pointer, or show it again. For when the pointer has
    /// moved on and left this one sitting at the edge.
    HidePointer(bool),
    ModeChanged(Mode),
    PeerStatus(DeviceId, PeerStatus),
    /// Something to tell the user once.
    Info(String),
    /// A line for the log, explaining why control moved. Never holds typed
    /// text.
    Log(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    /// Using its own keyboard and mouse.
    Local,
    /// Forwarding its keyboard and mouse to a peer.
    Sending(DeviceId),
    /// Driven by a peer.
    Receiving(DeviceId),
}

#[derive(Debug, Clone, Copy)]
pub struct PeerInfo {
    pub os: Os,
    /// Swap Ctrl and Cmd/Windows keys when the two systems differ.
    pub swap_ctrl_meta: bool,
    /// Pointer speed multiplier for this peer.
    pub speed: f64,
    /// Whether this peer may control this computer.
    pub may_control: bool,
}

pub struct Engine {
    os: Os,
    screens: Vec<Screen>,
    /// Desktop units per logical unit for each of `screens` whose real size is
    /// known, in the same order.
    by_size: Vec<Option<f64>>,
    layout: HashMap<Edge, DeviceId>,
    /// Where a spot on each edge lands on the computer beyond it, at real size.
    reach: HashMap<Edge, (DeviceId, Reach)>,
    peers: HashMap<DeviceId, PeerInfo>,
    mode: Mode,
    /// Keys held on this keyboard (HID), for the release shortcut and for
    /// carrying held modifiers across.
    local_held: HashSet<u16>,
    /// The key pressed last while forwarding, to tell repeats from new presses
    /// in the log.
    last_key_down: Option<u16>,
    /// Native codes of locally held keys, to release them locally when
    /// control moves away.
    local_native: HashMap<u16, u32>,
    last_local: (f64, f64),
    /// Whether `last_local` is where the pointer really is. Not before the first
    /// report, and not after another computer has been moving it.
    local_known: bool,
    /// Where the pointer was when control moved away; it comes back here.
    return_to: (f64, f64),
    sending_edge: Edge,
    /// The edge of the computer being controlled that the pointer went in
    /// by, which is its way back towards this one. None for a Watch window.
    target_entry: Option<Edge>,
    /// Forwarding, but the peer hasn't accepted yet.
    awaiting_answer: bool,
    /// Peers that refused, and when. The pointer doesn't try them again until
    /// it has moved away from the edge or the refusal has run out.
    refused: HashMap<DeviceId, Instant>,
    /// Keys and buttons whose press this computer's system saw too, and when. The
    /// system's own idea of what is held can be asked about these, to catch a
    /// release that never arrived here.
    local_seen_keys: HashMap<u16, (u32, Instant)>,
    local_seen_buttons: HashMap<Button, Instant>,
    /// Mouse buttons held on this computer.
    local_buttons: HashSet<Button>,
    /// How long the pointer must push against an edge here before crossing.
    local_edge_delay: Duration,
    /// This computer only hears about input at an edge and while forwarding,
    /// so it never sees what is let go after coming home.
    arrivals_only: bool,
    seq_out: u32,
    /// Counts the times control went to another computer from here, so movement
    /// from an earlier visit is never taken for this one.
    visit: u32,
    /// How far the pointer has moved on the computer being controlled since
    /// this visit began, in logical units.
    course_out: (f64, f64),
    // Receiving side.
    pointer: (f64, f64),
    /// The edge facing the controller; leaving through it hands control back.
    entry_edge: Option<Edge>,
    /// False until the pointer has been placed once, so a jump knows whether
    /// there is a remembered position.
    pointer_known: bool,
    /// Peers in jump-shortcut order: Ctrl+Alt+Shift+2 is the first.
    jump_order: Vec<DeviceId>,
    /// Pointer movements forwarded so far (diagnostics).
    motions_sent: u64,
    /// Sharing turned off: no crossing, no jumps, no incoming control.
    paused: bool,
    remote_held: HashSet<u16>,
    seq_in: Option<u32>,
    /// The controller's course as far as it has been followed here.
    course_in: Option<Course>,
    /// The newest visit followed from each connected controller.
    visits_seen: HashMap<DeviceId, u32>,
    /// A course from a visit before this one is left alone.
    visit_floor: Option<u32>,
    /// This computer's own mouse moving while being controlled: since when, and
    /// how far.
    own_motion: Option<(Instant, f64)>,
    /// Asked the controller to carry on to the next computer.
    asked_onward: bool,
    /// Mouse buttons the controller holds here.
    remote_buttons: HashSet<Button>,
    /// How long the pointer must push against an edge while being controlled.
    remote_edge_delay: Duration,
    /// The current push against an edge: which edge, since when, last seen when.
    edge_push: Option<(Edge, Instant, Instant)>,
    /// When the pointer last arrived on this computer.
    arrived_at: Option<Instant>,
    /// How long after arriving the pointer has to stay.
    arrival_guard: Duration,
    /// The pointer stays where it is, whichever computer that is.
    locked: bool,
    /// The controller asked for the pointer to stay on this computer.
    locked_by_controller: bool,
    /// Scroll the other way when forwarding.
    reverse_scroll: bool,
    /// The pointer has moved on from here, so this one is hidden until it's used.
    pointer_parked: bool,
    /// The edge the pointer came back home through, and how much more pushing
    /// into it would send the pointer away again.
    home_slack: Option<(Edge, f64)>,
    /// The same for the edge the pointer came in through while controlled.
    entry_slack: Option<(Edge, f64)>,
    /// What button press times sent to other computers are counted from.
    started: Instant,
    /// How far past its edge the controlled computer says the pointer went as it
    /// left, in logical units. Used by the message that follows it.
    carried: Option<f64>,
    /// How far the controlled computer says it had followed this visit's
    /// movement when the pointer left it. Movement sent after that never moved
    /// any pointer, and goes on from where the pointer lands next.
    consumed: Option<Course>,
    /// The pictures in Watch windows here, where the pointer goes on to the
    /// computer they show.
    views: Vec<ViewArea>,
    /// Pictures the pointer is on without having moved onto them: it landed
    /// there coming back, or the picture appeared under it. They don't take
    /// the pointer until it has been off them once.
    view_blocked: HashSet<u32>,
    /// The picture control went through, while it lasts. Kept up to date as
    /// the window moves, so the pointer comes back beside it where it is now.
    viewing: Option<ViewArea>,
    /// Tells whether another window is in front of a picture.
    window_probe: Option<WindowProbe>,
    /// A picture found to be behind another window, and when. Asking the
    /// system takes a moment, so the answer stands for a little while.
    covered: Option<(u32, Instant)>,
    /// Receiving side: the screen being watched by the controller, when control
    /// came in through its picture. Every edge of it leads back. When a single
    /// window is watched, that window's rectangle.
    view_screen: Option<Screen>,
    /// Receiving side: the window being watched, when control came in through
    /// its picture, and when the system was last asked where it is.
    view_window: Option<(u64, Instant)>,
    /// Tells where a window of this computer is.
    window_frame: Option<WindowFrame>,
}

/// How control came in, and so where the pointer goes.
enum Landing {
    /// Through this computer's edge, at a place along it.
    Edge(Edge, f64),
    /// By a jump shortcut: where the pointer was, with the edge facing the
    /// controller if there is one.
    Remembered(Option<Edge>),
    /// Through the picture of one of this computer's screens or windows in a
    /// Watch window, at the matching spot of `area`. `window` is the window's
    /// id when it is a window.
    View {
        area: Screen,
        window: Option<u64>,
        x: f64,
        y: f64,
    },
}

/// Movement this small on a computer being controlled is ignored, so a
/// desk bump does not take control back. It adds up over `TAKEOVER_WITHIN`,
/// because a fast mouse moves only a unit or two in each report.
const TAKEOVER_DISTANCE: f64 = 8.0;
const TAKEOVER_WITHIN: Duration = Duration::from_millis(300);

/// A pause this long in pushing against an edge starts the push again.
const EDGE_PUSH_GAP: Duration = Duration::from_millis(100);

/// How close to a corner an edge doesn't lead anywhere, so corners stay reachable.
const CORNER: f64 = 8.0;

/// After arriving on a computer, the pointer can't leave for this long. Whatever
/// hand motion carried it here shouldn't carry it straight back. Crossing a whole
/// screen takes far longer, so nobody meaning to do that runs into it.
pub const ARRIVAL_GUARD: Duration = Duration::from_millis(250);

/// The furthest a single pointer movement or scroll from another computer can
/// go. Bigger values, and values that aren't numbers, are damage.
const LONGEST_MOTION: f32 = 20_000.0;
const LONGEST_SCROLL: f32 = 100.0;

/// How long a refusal stands. Some desktops only report the pointer at an edge,
/// so moving away can't always be what clears it.
const REFUSAL_LASTS: Duration = Duration::from_secs(3);

/// After any crossing the pointer lands just inside the edge, and the movement
/// that carried it past the edge carries on from there, so crossing feels like
/// one screen. Going straight back is held off by `ARRIVAL_GUARD` instead.
const LANDING_MARGIN: f64 = 1.0;
/// Where the desktop only reports the pointer reaching an edge, it lands further
/// in, clear of the spot where that report is set off.
const ARRIVALS_ONLY_MARGIN: f64 = 12.0;

/// How far the pointer has to push into the edge it just came through before it
/// goes back, so the small reversal a hand makes as it stops doesn't send it
/// straight back. Once the pointer is this far from that edge, it's an edge like
/// any other again.
const COMEBACK_SLACK: f64 = 12.0;

/// The most movement past an edge carried over to the next computer. One report
/// from a mouse doesn't go further; a bigger figure comes from a stale position.
const MOST_OVERSHOOT: f64 = 64.0;

/// A report this far from where the last one and its own movement put the
/// pointer is out of date. Systems speed movement up differently from how they
/// report it, which accounts for less than this.
const OUT_OF_PLACE: f64 = 64.0;

/// The most movement past an edge carried over when the pointer leaves a
/// controlled computer. That movement can be several reports in one, after the
/// network made up for a pause, so it can be longer than one report.
const MOST_CARRIED: f64 = 400.0;

/// How close to an edge leading to another computer the pointer gets before that
/// computer is woken up. Wi-Fi and the system there doze between uses, and the
/// first packets after a pause can take a tenth of a second or more to arrive.
const WAKE_DISTANCE: f64 = 200.0;

/// How far outside a Watch window's picture the pointer lands when it comes
/// back from the computer shown there. Just enough that a window a pixel off
/// where the system says it is doesn't take the pointer straight back.
const VIEW_MARGIN: f64 = 3.0;

/// How long a picture found behind another window stays that way before the
/// system is asked again.
const COVERED_FOR: Duration = Duration::from_millis(100);

/// How often a watched window the pointer is in is looked up again, as it can
/// move, change size, close or be hidden. Asking costs the system a little, so
/// not on every movement.
const WINDOW_FRAME_EVERY: Duration = Duration::from_millis(100);

fn refusal_text(reason: Refusal) -> String {
    let missing = match reason {
        Refusal::Paused => return "That computer has sharing turned off.".to_string(),
        Refusal::UnsupportedDesktop => {
            return "That computer can't be controlled yet: DeskMesh doesn't support its \
                    Linux desktop session."
                .to_string();
        }
        Refusal::NotAllowed => {
            return "That computer doesn't allow control from this one.".to_string();
        }
        Refusal::NotReady => {
            return "That computer is locked or still starting up, so the pointer stayed here."
                .to_string();
        }
        Refusal::NoPermission {
            accessibility_missing: true,
            input_monitoring_missing: true,
        } => "Accessibility and Input Monitoring",
        Refusal::NoPermission {
            accessibility_missing: true,
            ..
        } => "Accessibility",
        Refusal::NoPermission {
            input_monitoring_missing: true,
            ..
        } => "Input Monitoring",
        Refusal::NoPermission { .. } => {
            return "That computer can't be controlled yet: DeskMesh there needs restarting."
                .to_string();
        }
    };
    format!("That computer can't be controlled yet: DeskMesh there needs {missing} turned on.")
}

impl Engine {
    pub fn new(os: Os, screens: Vec<Screen>) -> Self {
        Self {
            os,
            screens,
            by_size: Vec::new(),
            layout: HashMap::new(),
            reach: HashMap::new(),
            peers: HashMap::new(),
            mode: Mode::Local,
            local_held: HashSet::new(),
            last_key_down: None,
            local_native: HashMap::new(),
            last_local: (0.0, 0.0),
            local_known: false,
            return_to: (0.0, 0.0),
            sending_edge: Edge::Right,
            target_entry: None,
            awaiting_answer: false,
            refused: HashMap::new(),
            local_seen_keys: HashMap::new(),
            local_seen_buttons: HashMap::new(),
            local_buttons: HashSet::new(),
            local_edge_delay: Duration::ZERO,
            arrivals_only: false,
            seq_out: 0,
            visit: 0,
            course_out: (0.0, 0.0),
            pointer: (0.0, 0.0),
            entry_edge: None,
            pointer_known: false,
            jump_order: Vec::new(),
            motions_sent: 0,
            paused: false,
            remote_held: HashSet::new(),
            seq_in: None,
            course_in: None,
            visits_seen: HashMap::new(),
            visit_floor: None,
            own_motion: None,
            asked_onward: false,
            remote_buttons: HashSet::new(),
            remote_edge_delay: Duration::ZERO,
            edge_push: None,
            arrived_at: None,
            arrival_guard: Duration::ZERO,
            locked: false,
            locked_by_controller: false,
            reverse_scroll: false,
            pointer_parked: false,
            home_slack: None,
            entry_slack: None,
            started: Instant::now(),
            carried: None,
            consumed: None,
            views: Vec::new(),
            view_blocked: HashSet::new(),
            viewing: None,
            window_probe: None,
            covered: None,
            view_screen: None,
            view_window: None,
            window_frame: None,
        }
    }

    /// How to find out whether another window is in front of a Watch window.
    /// Without one, a picture always counts as in view.
    pub fn set_window_probe(&mut self, probe: WindowProbe) {
        self.window_probe = Some(probe);
    }

    /// How to find out where one of this computer's windows is, so a computer
    /// watching it can move the pointer into it. Without one, such a computer
    /// is told this one isn't ready.
    pub fn set_window_frame(&mut self, frame: WindowFrame) {
        self.window_frame = Some(frame);
    }

    /// How this computer finds where one of its windows is, once set.
    pub fn window_frame(&self) -> Option<WindowFrame> {
        self.window_frame
    }

    /// The pictures in Watch windows here, sent whenever one opens, closes,
    /// moves or changes. A picture taken away while control went through it
    /// brings the pointer back.
    pub fn set_views(&mut self, views: Vec<ViewArea>) -> Vec<Action> {
        // A picture that appears under the pointer, as a window opening there
        // or view only turned off, waits for the pointer to move onto it.
        if self.local_known {
            for view in &views {
                let new = !self.views.iter().any(|old| old.id == view.id);
                if new && view.area.contains(self.last_local) {
                    self.view_blocked.insert(view.id);
                }
            }
        }
        self.views = views;
        let Some(active) = self.viewing.clone() else {
            return Vec::new();
        };
        if let Some(now) = self
            .views
            .iter()
            .find(|v| v.id == active.id && v.peer == active.peer)
        {
            self.viewing = Some(now.clone());
            return Vec::new();
        }
        let mut actions = vec![Action::Log(
            "the Watch window control went through closed, so the pointer came back".into(),
        )];
        if let Mode::Sending(peer) = self.mode {
            actions.push(Action::Send(peer, Session::Leave));
        }
        let at = self.clamp_to_screens(active.center());
        actions.extend(self.return_home(Some(at)));
        actions
    }

    /// Whether `from` may drive this computer now: sharing is on and that
    /// computer is allowed to control this one. Input from a Watch window
    /// itself goes by the same rules as control by sharing.
    pub fn may_be_driven_by(&self, from: DeviceId) -> bool {
        !self.paused && self.peers.get(&from).is_some_and(|p| p.may_control)
    }

    /// This computer's system, which says how its keys are numbered.
    pub fn os(&self) -> Os {
        self.os
    }

    /// This computer's screens, in the order it announced them.
    pub fn screens(&self) -> &[Screen] {
        &self.screens
    }

    pub fn mode(&self) -> Mode {
        self.mode
    }

    /// Pointer movements forwarded so far.
    pub fn motions_sent(&self) -> u64 {
        self.motions_sent
    }

    /// How long the pointer must push against an edge before it crosses. Where
    /// the desktop only reports reaching an edge, it can't be held back here.
    pub fn set_edge_delay(&mut self, delay: Duration, arrivals_only: bool) {
        self.remote_edge_delay = delay;
        self.local_edge_delay = if arrivals_only { Duration::ZERO } else { delay };
        self.arrivals_only = arrivals_only;
    }

    /// How long after arriving the pointer has to stay.
    pub fn set_arrival_guard(&mut self, guard: Duration) {
        self.arrival_guard = guard;
    }

    /// Scrolls the other way on other computers.
    pub fn set_reverse_scroll(&mut self, on: bool) {
        self.reverse_scroll = on;
    }

    /// The screens, and for each one whose real size is known, how many
    /// desktop units make a logical unit there. Without that, the system's own
    /// scaling stands in for it.
    pub fn set_screens_by_size(&mut self, screens: Vec<Screen>, by_size: Vec<Option<f64>>) {
        self.screens = screens;
        self.by_size = by_size;
    }

    pub fn set_screens(&mut self, screens: Vec<Screen>) {
        self.set_screens_by_size(screens, Vec::new());
    }

    /// Which peer sits beyond each edge of this computer's desktop.
    /// How far the pointer moves on every connected peer, 1.0 being the same
    /// distance as here.
    pub fn set_pointer_speed(&mut self, speed: f64) {
        for info in self.peers.values_mut() {
            info.speed = speed;
        }
    }

    /// Swap Ctrl and Cmd/Windows keys for every connected peer.
    pub fn set_swap_ctrl_meta(&mut self, on: bool) {
        for info in self.peers.values_mut() {
            info.swap_ctrl_meta = on;
        }
    }

    /// Which peer each jump shortcut goes to: Ctrl+Alt+Shift+1 is this
    /// computer, +2 the first peer in `order`, and so on.
    pub fn set_jump_order(&mut self, order: Vec<DeviceId>) {
        self.jump_order = order;
    }

    pub fn set_layout(&mut self, layout: HashMap<Edge, DeviceId>) {
        self.layout = layout;
    }

    /// How the screens line up at real size, for each edge with a computer
    /// beyond it. An edge left out stretches end to end.
    pub fn set_reach(&mut self, reach: HashMap<Edge, (DeviceId, Reach)>) {
        self.reach = reach;
    }

    /// Where `position` along this computer's `edge` is on `to`, the computer
    /// beyond it.
    fn across(&self, edge: Edge, to: DeviceId, position: f64) -> f64 {
        match self.reach.get(&edge) {
            Some((device, reach)) if *device == to => reach.across(position),
            _ => position,
        }
    }

    pub fn status(&self) -> PeerStatus {
        let (mode, pointer) = match self.mode {
            Mode::Local => ("local", self.last_local),
            Mode::Sending(_) => ("sending", self.return_to),
            Mode::Receiving(_) => ("receiving", self.pointer),
        };
        let mut held: Vec<u16> = self.remote_held.iter().copied().collect();
        held.sort_unstable();
        PeerStatus {
            mode: mode.to_string(),
            pointer,
            held,
        }
    }

    pub fn peer_connected(&mut self, id: DeviceId, info: PeerInfo) {
        self.peers.insert(id, info);
        // It may have restarted and be counting its visits from the start again.
        self.visits_seen.remove(&id);
    }

    pub fn peer_disconnected(&mut self, id: DeviceId) -> Vec<Action> {
        self.peers.remove(&id);
        match self.mode {
            Mode::Sending(peer) if peer == id => self.return_home(None),
            Mode::Receiving(peer) if peer == id => self.release_remote(),
            _ => Vec::new(),
        }
    }

    /// Turns sharing off or on. Turning it off hands any active control back.
    pub fn set_paused(&mut self, paused: bool) -> Vec<Action> {
        self.paused = paused;
        if !paused {
            return Vec::new();
        }
        match self.mode {
            Mode::Sending(peer) => {
                let mut actions = vec![Action::Send(peer, Session::Leave)];
                actions.extend(self.return_home(None));
                actions
            }
            Mode::Receiving(peer) => {
                let mut actions = vec![Action::Send(peer, Session::Takeover)];
                actions.extend(self.release_remote());
                actions
            }
            Mode::Local => Vec::new(),
        }
    }

    /// Changes whether a connected peer may control this computer. Taking
    /// the permission away ends its control right now.
    pub fn set_may_control(&mut self, id: DeviceId, may_control: bool) -> Vec<Action> {
        if let Some(peer) = self.peers.get_mut(&id) {
            peer.may_control = may_control;
        }
        if !may_control && self.mode == Mode::Receiving(id) {
            let mut actions = vec![Action::Send(id, Session::Takeover)];
            actions.extend(self.release_remote());
            return actions;
        }
        Vec::new()
    }

    /// A zero movement while forwarding, to keep the link and Wi-Fi awake. It
    /// carries the course too, so it makes up for movement lost on the way.
    pub fn heartbeat(&mut self) -> Vec<Action> {
        match self.mode {
            Mode::Sending(peer) => vec![Action::Motion(peer, self.next_motion(0.0, 0.0))],
            _ => Vec::new(),
        }
    }

    /// How far the pointer has gone on `to` since this visit began, to send with
    /// each movement. Only while `to` is the computer being controlled.
    pub fn course(&self, to: DeviceId) -> Option<Course> {
        (self.mode == Mode::Sending(to)).then_some(Course {
            visit: self.visit,
            x: self.course_out.0,
            y: self.course_out.1,
        })
    }

    /// The computer beyond an edge the pointer is getting close to, so it can be
    /// woken in time to take over without a pause.
    pub fn approaching(&self) -> Option<DeviceId> {
        if self.mode != Mode::Local || self.arrivals_only || self.paused || self.locked {
            return None;
        }
        let near_view = self.views.iter().find(|v| {
            v.distance_to(self.last_local) < WAKE_DISTANCE / 2.0
                && !self.view_blocked.contains(&v.id)
                && self.peers.contains_key(&v.peer)
        });
        if let Some(view) = near_view {
            return Some(view.peer);
        }
        let (x, y) = self.last_local;
        let (min_x, min_y, max_x, max_y) = self.bounds();
        [
            (Edge::Left, x - min_x),
            (Edge::Right, max_x - x),
            (Edge::Top, y - min_y),
            (Edge::Bottom, max_y - y),
        ]
        .into_iter()
        .filter(|(_, distance)| *distance < WAKE_DISTANCE)
        .find_map(|(edge, _)| {
            self.layout
                .get(&edge)
                .filter(|peer| self.peers.contains_key(peer))
                .copied()
        })
    }

    /// Nothing has come from the computer in control for a while: it may have
    /// crashed, lost power or dropped off the network. Everything it held is let
    /// go, so this computer can be used again.
    pub fn controller_silent(&mut self) -> Vec<Action> {
        let Mode::Receiving(peer) = self.mode else {
            return Vec::new();
        };
        // If it's only the network that paused, the controller hears this when it
        // comes back, and doesn't go on sending input to a computer that stopped
        // listening.
        let mut actions = vec![
            Action::Log("the controlling computer went quiet, so control ended here".into()),
            Action::Send(peer, Session::Takeover),
        ];
        actions.extend(self.release_remote());
        actions
    }

    /// This computer can't act on input any more, as when its screen locks, so
    /// whoever is controlling it gets the pointer back.
    pub fn cannot_be_controlled(&mut self) -> Vec<Action> {
        let Mode::Receiving(peer) = self.mode else {
            return Vec::new();
        };
        let mut actions = vec![
            Action::Log("this computer can't take input right now, so control ended".into()),
            Action::Send(peer, Session::Takeover),
        ];
        actions.extend(self.release_remote());
        actions
    }

    /// `from` keeps sending input as if it were in control here, and it isn't.
    /// Tells it so, and the pointer goes back to it.
    pub fn not_controlled_by(&self, from: DeviceId) -> Vec<Action> {
        if self.mode == Mode::Receiving(from) {
            return Vec::new();
        }
        vec![
            Action::Log("a computer went on sending input after control ended; told it".into()),
            Action::Send(from, Session::Takeover),
        ]
    }

    /// Forgets every key and button held on this computer's own keyboard and
    /// mouse. For when their releases can't be seen, as behind a lock screen.
    pub fn forget_local_input(&mut self) {
        self.local_held.clear();
        self.local_native.clear();
        self.local_buttons.clear();
        self.local_seen_keys.clear();
        self.local_seen_buttons.clear();
        self.last_key_down = None;
    }

    /// Keys this computer's system saw pressed at least `for_at_least` ago and
    /// that still count as held: the wire code and this system's own.
    pub fn local_keys_seen(&self, for_at_least: Duration) -> Vec<(u16, u32)> {
        self.local_seen_keys
            .iter()
            .filter(|(_, (_, at))| at.elapsed() >= for_at_least)
            .map(|(hid, (code, _))| (*hid, *code))
            .collect()
    }

    /// Whether a mouse button the system saw pressed that long ago still counts
    /// as held.
    pub fn local_button_seen(&self, for_at_least: Duration) -> bool {
        self.local_seen_buttons
            .values()
            .any(|at| at.elapsed() >= for_at_least)
    }

    /// The system says this key isn't down, so its release was missed.
    pub fn forget_local_key(&mut self, hid: u16) {
        self.local_held.remove(&hid);
        self.local_native.remove(&hid);
        self.local_seen_keys.remove(&hid);
        if self.last_key_down == Some(hid) {
            self.last_key_down = None;
        }
    }

    /// The system says no mouse button is down, so a release was missed.
    pub fn forget_local_buttons(&mut self) {
        self.local_buttons.clear();
        self.local_seen_buttons.clear();
    }

    /// Nothing has come back from the computer being controlled for a while, so
    /// the pointer comes home rather than stay stuck there. The connection stays,
    /// and crossing again works as soon as that computer answers.
    pub fn target_silent(&mut self) -> Vec<Action> {
        let Mode::Sending(peer) = self.mode else {
            return Vec::new();
        };
        let mut actions = vec![
            Action::Log("the controlled computer went quiet, so the pointer came back".into()),
            Action::Info("That computer stopped answering, so the pointer came back here.".into()),
            Action::Send(peer, Session::Leave),
        ];
        actions.extend(self.return_home(None));
        actions
    }

    // ------------------------------------------------------- local input

    /// Input from a real keyboard or mouse on this computer.
    pub fn on_local(&mut self, input: LocalInput) -> Vec<Action> {
        self.on_local_from(input, true)
    }

    /// Input on this computer; `physical` is false when another program
    /// generated it. Only physical input takes control back from a peer.
    pub fn on_local_from(&mut self, input: LocalInput, physical: bool) -> Vec<Action> {
        let mut actions = self.handle_local(input, physical);
        // Anything done on this computer means someone wants to see the pointer.
        if std::mem::take(&mut self.pointer_parked) {
            actions.insert(0, Action::HidePointer(false));
        }
        actions
    }

    fn handle_local(&mut self, input: LocalInput, physical: bool) -> Vec<Action> {
        // While forwarding, this computer's system never sees the input, so it
        // can't be asked about it later.
        let system_sees_it = !matches!(self.mode, Mode::Sending(_)) && !self.arrivals_only;
        if let LocalInput::Button { button, pressed } = input {
            if pressed {
                self.local_buttons.insert(button);
                if system_sees_it {
                    self.local_seen_buttons
                        .entry(button)
                        .or_insert_with(Instant::now);
                }
            } else {
                self.local_buttons.remove(&button);
                self.local_seen_buttons.remove(&button);
            }
        }
        if let LocalInput::Key { code, pressed } = input
            && let Some(hid) = self.os.to_hid(code)
        {
            // Only ordinary keys repeat. Modifiers and Caps Lock would change
            // state on the other computer each time.
            if pressed
                && self.local_held.contains(&hid)
                && (keys::is_modifier(hid) || hid == usage::CAPS_LOCK)
            {
                return Vec::new();
            }
            if pressed {
                self.local_held.insert(hid);
                self.local_native.insert(hid, code);
                if system_sees_it {
                    self.local_seen_keys
                        .entry(hid)
                        .or_insert_with(|| (code, Instant::now()));
                }
            } else {
                self.local_held.remove(&hid);
                self.local_native.remove(&hid);
                self.local_seen_keys.remove(&hid);
            }
        }
        if let LocalInput::Key {
            code,
            pressed: true,
        } = input
            && let Some(hid) = self.os.to_hid(code)
            && (hid == usage::SCROLL_LOCK || (hid == usage::L && self.release_shortcut_held()))
            && !matches!(self.mode, Mode::Receiving(_))
        {
            return self.toggle_lock();
        }
        if let LocalInput::Key {
            code,
            pressed: true,
        } = input
            && let Some(index) = self.os.to_hid(code).and_then(jump_index)
            && self.release_shortcut_held()
            && !matches!(self.mode, Mode::Receiving(_))
        {
            return self.jump(index);
        }
        match self.mode {
            Mode::Local => self.local_while_local(input),
            Mode::Sending(peer) => self.local_while_sending(peer, input),
            Mode::Receiving(peer) if physical => self.local_while_receiving(peer, input),
            Mode::Receiving(_) => Vec::new(),
        }
    }

    fn local_while_local(&mut self, input: LocalInput) -> Vec<Action> {
        let LocalInput::Motion { x, y, dx, dy } = input else {
            return Vec::new();
        };
        let before = std::mem::replace(&mut self.last_local, (x, y));
        let known = std::mem::replace(&mut self.local_known, true);
        // A report that doesn't follow from the place before it is out of date,
        // such as one made before the pointer was put somewhere else. It says
        // nothing about where the pointer is now.
        let fits = !known || self.arrivals_only || self.follows_on(before, (x, y), (dx, dy));
        if fits {
            self.home_slack = self.slack_left(self.home_slack, (x, y));
        }
        self.unblock_views((x, y));
        if fits && let Some(actions) = self.onto_view((x, y)) {
            return actions;
        }
        let Some((edge, peer)) = self.edge_crossed(x, y, dx, dy) else {
            self.refused.clear();
            self.edge_push = None;
            return Vec::new();
        };
        if !fits {
            return Vec::new();
        }
        // Pushing already done against the edge just come through. It goes
        // across with the pointer, so the push costs no movement.
        let mut pushed = 0.0;
        if let Some((slack_edge, left)) = self.home_slack
            && slack_edge == edge
        {
            let past = self.past_edge(edge, before, (x, y), (dx, dy));
            if past < left {
                self.home_slack = Some((edge, left - past));
                return Vec::new();
            }
            pushed = COMEBACK_SLACK - left;
            self.home_slack = None;
        }
        if self.is_refused(&peer) {
            return Vec::new();
        }
        // A held button is someone dragging, often a window to snap at this
        // edge. Letting go there has to reach this computer.
        if !self.local_buttons.is_empty()
            || self.just_arrived()
            || !self.pushed_long_enough(edge, self.local_edge_delay)
        {
            return Vec::new();
        }
        let Some(info) = self.peers.get(&peer).copied() else {
            return Vec::new();
        };

        let position = self.position_along(edge, (x, y));
        let held = self.held_modifiers(&info);
        let past = self.overshoot(edge, before, (x, y), (dx, dy)) + pushed;
        self.mode = Mode::Sending(peer);
        self.awaiting_answer = true;
        self.sending_edge = edge;
        self.target_entry = Some(edge.opposite());
        self.return_to = self.inside(
            self.point_on_edge(edge, position),
            edge,
            self.landing_margin(),
        );
        self.begin_visit();

        let mut actions = vec![
            Action::Log(format!(
                "the pointer crossed the {edge:?} edge at {x:.0},{y:.0}, moving {dx:+.0},{dy:+.0}"
            )),
            Action::Block(true),
        ];
        self.let_go_of_local_keys(&mut actions);
        actions.push(Action::Send(
            peer,
            Session::Enter {
                edge: edge.opposite(),
                position: self.across(edge, peer, position),
                held,
            },
        ));
        actions.push(Action::ModeChanged(self.mode));
        // The rest of the movement that went past the edge carries on there.
        if past > 0.0 {
            let factor = info.speed / self.units_at(self.return_to);
            let (along_x, along_y) = match edge {
                Edge::Left => (-past, 0.0),
                Edge::Right => (past, 0.0),
                Edge::Top => (0.0, -past),
                Edge::Bottom => (0.0, past),
            };
            actions.push(Action::Motion(
                peer,
                self.next_motion(along_x * factor, along_y * factor),
            ));
        }
        actions
    }

    /// Pictures the pointer has moved off take it again.
    fn unblock_views(&mut self, at: (f64, f64)) {
        if self.view_blocked.is_empty() {
            return;
        }
        let views = &self.views;
        self.view_blocked
            .retain(|id| views.iter().any(|v| v.id == *id && v.area.contains(at)));
    }

    /// Hands control to the computer shown in a Watch window, if the pointer
    /// has just moved onto its picture. It goes to the same spot on that
    /// screen, the way it would cross onto a screen of this computer.
    fn onto_view(&mut self, at: (f64, f64)) -> Option<Vec<Action>> {
        // A held button is a drag here, which has to end here too.
        if self.paused || self.locked || !self.local_buttons.is_empty() || self.just_arrived() {
            return None;
        }
        let view = self
            .views
            .iter()
            .find(|v| {
                v.area.contains(at)
                    && !self.view_blocked.contains(&v.id)
                    && self.peers.contains_key(&v.peer)
            })?
            .clone();
        if self.is_refused(&view.peer) || !self.in_front(&view, at) {
            return None;
        }
        let info = self.peers.get(&view.peer).copied()?;
        let held = self.held_modifiers(&info);
        let (x, y) = view.fraction_at(at);
        let peer = view.peer;
        self.mode = Mode::Sending(peer);
        self.awaiting_answer = true;
        self.target_entry = None;
        // Should that computer hand the pointer back by the edge facing this
        // one after all, it comes back through that edge.
        self.sending_edge = self
            .layout
            .iter()
            .find(|(_, p)| **p == peer)
            .map_or(Edge::Right, |(edge, _)| *edge);
        self.return_to = at;
        self.begin_visit();
        self.viewing = Some(view.clone());
        let mut actions = vec![
            Action::Log(format!(
                "the pointer moved onto the Watch window's picture at {:.0},{:.0}, {:.0}% across \
                 and {:.0}% down",
                at.0,
                at.1,
                x * 100.0,
                y * 100.0
            )),
            Action::Block(true),
        ];
        self.let_go_of_local_keys(&mut actions);
        actions.push(Action::Send(
            peer,
            match view.shows {
                Shown::Screen(screen) => Session::EnterView { screen, x, y, held },
                Shown::Window(window) => Session::EnterWindowView { window, x, y, held },
            },
        ));
        actions.push(Action::ModeChanged(self.mode));
        Some(actions)
    }

    /// Whether a picture can be seen at a point, rather than another window in
    /// front of it there.
    fn in_front(&mut self, view: &ViewArea, (x, y): (f64, f64)) -> bool {
        let (Some(window), Some(probe)) = (view.window, self.window_probe) else {
            return true;
        };
        if let Some((id, at)) = self.covered
            && id == view.id
            && at.elapsed() < COVERED_FOR
        {
            return false;
        }
        let seen = probe(x, y).is_none_or(|front| front == window);
        self.covered = (!seen).then(|| (view.id, Instant::now()));
        seen
    }

    /// The pointer left the screen shown in a Watch window, so it comes back
    /// beside the picture, at the spot level with where it left and as far
    /// past as it went.
    fn back_from_view(&mut self, edge: Edge, position: f64) -> Vec<Action> {
        let Some(view) = self.viewing.clone() else {
            return self.return_home(None);
        };
        let position = if position.is_finite() { position } else { 0.5 };
        let past = self.carried.take().unwrap_or(0.0);
        // Movement sent while the pointer was already on its way back.
        let (later_x, later_y) = self.unconsumed();
        let (later_x, later_y) = view.fraction_to_units(later_x, later_y);
        let (x, y) = view.way_back(edge, position, past, VIEW_MARGIN);
        // Where nothing is beyond that side, the pointer stays on the picture,
        // which waits for it to move off before taking it again.
        let at = self.clamp_to_screens((x + later_x, y + later_y));
        let mut actions = vec![Action::Log(format!(
            "the pointer left the watched screen through its {edge:?} edge, landing beside the \
             picture at {:.0},{:.0}",
            at.0, at.1
        ))];
        actions.extend(self.return_home(Some(at)));
        actions
    }

    /// Whether a report of the pointer at `at`, having moved by `moved`, fits it
    /// having been at `before`.
    fn follows_on(&self, before: (f64, f64), at: (f64, f64), moved: (f64, f64)) -> bool {
        let before = self.clamp_to_screens(before);
        let expected = self.clamp_to_screens((before.0 + moved.0, before.1 + moved.1));
        let at = self.clamp_to_screens(at);
        (at.0 - expected.0).abs() <= OUT_OF_PLACE && (at.1 - expected.1).abs() <= OUT_OF_PLACE
    }

    /// How far a movement went past `edge`, in this computer's units. Some
    /// systems report the point the pointer tried to reach, and others stop it at
    /// the edge and report the movement, so both are looked at.
    fn overshoot(&self, edge: Edge, before: (f64, f64), at: (f64, f64), moved: (f64, f64)) -> f64 {
        // The edge pixel itself counts as reached, not passed.
        (self.past_edge(edge, before, at, moved) - 1.0).clamp(0.0, MOST_OVERSHOOT)
    }

    /// How far a movement from `before` tried to go past `edge`.
    fn past_edge(
        &self,
        edge: Edge,
        before: (f64, f64),
        (x, y): (f64, f64),
        (dx, dy): (f64, f64),
    ) -> f64 {
        if self.arrivals_only {
            return 0.0;
        }
        let (on_x, on_y) = self.clamp_to_screens((x, y));
        // Where the pointer really was: the place reported before this one may
        // itself have been past the edge.
        let before = self.clamp_to_screens(before);
        let past = match edge {
            Edge::Right => x.max(before.0 + dx) - on_x,
            Edge::Left => on_x - x.min(before.0 + dx),
            Edge::Bottom => y.max(before.1 + dy) - on_y,
            Edge::Top => on_y - y.min(before.1 + dy),
        };
        past.max(0.0)
    }

    /// What is left of a comeback slack with the pointer at `at`: nothing once
    /// it has moved far enough from that edge.
    fn slack_left(&self, slack: Option<(Edge, f64)>, at: (f64, f64)) -> Option<(Edge, f64)> {
        let (edge, left) = slack?;
        let (min_x, min_y, max_x, max_y) = self.bounds();
        let away = match edge {
            Edge::Left => at.0 - min_x,
            Edge::Right => max_x - 1.0 - at.0,
            Edge::Top => at.1 - min_y,
            Edge::Bottom => max_y - 1.0 - at.1,
        };
        (away < COMEBACK_SLACK && left > 0.0).then_some((edge, left))
    }

    /// A slack for the edge just come through, where the pointer lands next to
    /// it. Where only edge arrivals are reported, nothing could use it up.
    ///
    /// Only when a pause at edges was chosen. Without one, all the screens are
    /// one surface: holding the pointer at the edge it came through, even for a
    /// moment, is felt as sticking, and the movement it held as a jump after.
    /// A hand coming to rest right on the border may then cross back, as it
    /// would between two screens of one computer.
    fn comeback_slack(&self, edge: Edge) -> Option<(Edge, f64)> {
        let paused = !self.local_edge_delay.is_zero() || !self.remote_edge_delay.is_zero();
        (paused && !self.arrivals_only).then_some((edge, COMEBACK_SLACK))
    }

    /// How far inside an edge the pointer lands after crossing.
    fn landing_margin(&self) -> f64 {
        if self.arrivals_only {
            ARRIVALS_ONLY_MARGIN
        } else {
            LANDING_MARGIN
        }
    }

    /// Movement sent to the controlled computer that it never followed, in
    /// logical units: what was sent after the course it says it had followed
    /// when the pointer left. Nothing, if it didn't say.
    fn unconsumed(&mut self) -> (f64, f64) {
        let Some(consumed) = self.consumed.take() else {
            return (0.0, 0.0);
        };
        let (x, y) = (
            self.course_out.0 - consumed.x,
            self.course_out.1 - consumed.y,
        );
        // More than a hand moves in the time it takes to hear back is damage.
        let most = MOST_CARRIED;
        if !x.is_finite() || !y.is_finite() {
            return (0.0, 0.0);
        }
        (x.clamp(-most, most), y.clamp(-most, most))
    }

    /// Control is going to another computer: a new visit, with its own course.
    fn begin_visit(&mut self) {
        self.visit = self.visit.wrapping_add(1);
        self.course_out = (0.0, 0.0);
        self.carried = None;
        self.consumed = None;
        self.viewing = None;
    }

    fn toggle_lock(&mut self) -> Vec<Action> {
        self.locked = !self.locked;
        let mut actions = vec![Action::Info(
            if self.locked {
                "The pointer is locked to this computer. Press the same keys to unlock it."
            } else {
                "The pointer is unlocked."
            }
            .to_string(),
        )];
        if let Mode::Sending(peer) = self.mode {
            actions.push(Action::Send(peer, Session::Lock { on: self.locked }));
        }
        actions
    }

    fn local_while_sending(&mut self, peer: DeviceId, input: LocalInput) -> Vec<Action> {
        let Some(info) = self.peers.get(&peer).copied() else {
            return self.return_home(None);
        };
        match input {
            LocalInput::Motion { dx, dy, .. } => {
                if dx == 0.0 && dy == 0.0 {
                    return Vec::new();
                }
                // Over a picture, the pointer there keeps pace with the hand
                // here, whatever size the picture is.
                let (dx, dy) = match &self.viewing {
                    Some(view) => view.units_to_fraction(dx, dy),
                    None => {
                        let factor = info.speed / self.units_at(self.return_to);
                        (dx * factor, dy * factor)
                    }
                };
                vec![Action::Motion(peer, self.next_motion(dx, dy))]
            }
            LocalInput::Key { code, pressed } => {
                let Some(hid) = self.os.to_hid(code) else {
                    return Vec::new();
                };
                let repeat = self.last_key_down == Some(hid);
                self.last_key_down = pressed.then_some(hid);
                if pressed && hid == usage::ESCAPE && self.release_shortcut_held() {
                    let mut actions = vec![
                        Action::Log("Ctrl+Alt+Shift+Esc pressed, taking control back".into()),
                        Action::Send(peer, Session::Leave),
                    ];
                    // Mid-screen, where it is easy to spot and a small
                    // movement cannot carry it straight back across.
                    actions.extend(self.return_home(Some(self.primary_center())));
                    return actions;
                }
                let usage = self.outgoing_key(&info, hid);
                let mut actions = Vec::new();
                if pressed && !repeat {
                    if hid == usage::ESCAPE {
                        actions.push(Action::Log(format!(
                            "Esc pressed without the whole shortcut: {}",
                            self.shortcut_modifiers()
                        )));
                    } else if keys::is_modifier(hid) && self.release_shortcut_held() {
                        actions.push(Action::Log("Ctrl, Alt and Shift all held".into()));
                    }
                }
                actions.push(Action::Send(peer, Session::Key { usage, pressed }));
                actions
            }
            LocalInput::Button { button, pressed } => {
                let at = Session::ButtonAt {
                    millis: self.started.elapsed().as_millis() as u32,
                    seq: self.seq_out,
                    course: Course {
                        visit: self.visit,
                        x: self.course_out.0,
                        y: self.course_out.1,
                    },
                };
                vec![
                    Action::Send(peer, at),
                    Action::Send(peer, Session::Button { button, pressed }),
                ]
            }
            LocalInput::Scroll { dx, dy } => {
                let direction = if self.reverse_scroll { -1.0 } else { 1.0 };
                vec![Action::Send(
                    peer,
                    Session::Scroll {
                        dx: (dx * direction) as f32,
                        dy: (dy * direction) as f32,
                    },
                )]
            }
        }
    }

    fn local_while_receiving(&mut self, peer: DeviceId, input: LocalInput) -> Vec<Action> {
        let physical_use = match input {
            LocalInput::Motion { x, y, dx, dy } => {
                self.last_local = (x, y);
                let moved = dx.abs() + dy.abs();
                let total = match self.own_motion {
                    Some((since, so_far)) if since.elapsed() < TAKEOVER_WITHIN => {
                        self.own_motion = Some((since, so_far + moved));
                        so_far + moved
                    }
                    _ => {
                        self.own_motion = Some((Instant::now(), moved));
                        moved
                    }
                };
                (total >= TAKEOVER_DISTANCE).then(|| format!("the mouse moved {total:.0} units"))
            }
            LocalInput::Key { pressed, .. } => pressed.then(|| "a key".to_string()),
            LocalInput::Button { pressed, .. } => pressed.then(|| "a button".to_string()),
            LocalInput::Scroll { .. } => Some("scrolling".to_string()),
        };
        let Some(what) = physical_use else {
            return Vec::new();
        };
        let mut actions = vec![
            Action::Log(format!("this computer's own input took over: {what}")),
            Action::Send(peer, Session::Takeover),
        ];
        actions.extend(self.release_remote());
        actions
    }

    // ----------------------------------------------------- peer messages

    pub fn on_session(&mut self, from: DeviceId, msg: Session) -> Vec<Action> {
        let msg = finite_positions(msg);
        match msg {
            Session::Enter {
                edge,
                position,
                held,
            } => self.take_control(from, Landing::Edge(edge, position), held),
            Session::Jump { facing, held } => {
                self.take_control(from, Landing::Remembered(facing), held)
            }
            Session::EnterView { screen, x, y, held } => {
                let area = self.watched_screen(screen);
                let landing = Landing::View {
                    area,
                    window: None,
                    x,
                    y,
                };
                self.take_control(from, landing, held)
            }
            Session::EnterWindowView { window, x, y, held } => {
                let Some(area) = self.where_window_is(window) else {
                    return vec![
                        Action::Log(format!(
                            "the controller moved onto the picture of window {window}, which \
                             can't be found here, so its pointer stays there"
                        )),
                        Action::Send(
                            from,
                            Session::Refused {
                                reason: Refusal::NotReady,
                            },
                        ),
                    ];
                };
                let landing = Landing::View {
                    area,
                    window: Some(window),
                    x,
                    y,
                };
                self.take_control(from, landing, held)
            }
            Session::LeftView { edge, position } if self.mode == Mode::Sending(from) => {
                self.back_from_view(edge, position)
            }
            Session::StatusRequest => vec![Action::Send(from, Session::Status(self.status()))],
            Session::Status(status) => vec![Action::PeerStatus(from, status)],
            Session::HandedBack { course }
                if self.mode == Mode::Sending(from) && course.visit == self.visit =>
            {
                self.consumed = Some(course);
                Vec::new()
            }
            Session::Overshoot { past } if self.mode == Mode::Sending(from) => {
                let past = f64::from(past);
                self.carried = past.is_finite().then_some(past.clamp(0.0, MOST_CARRIED));
                Vec::new()
            }
            Session::Exited { edge, position } if self.mode == Mode::Sending(from) => {
                // After a jump or going on through another computer, the edge
                // the pointer left by isn't the one it comes back through.
                self.sending_edge = edge.opposite();
                let at = self.landing_back_from(from, position);
                let mut actions = vec![Action::Log(format!(
                    "the pointer came back through the {:?} edge, landing at {:.0},{:.0}",
                    self.sending_edge, at.0, at.1
                ))];
                actions.extend(self.return_home(Some(at)));
                actions
            }
            Session::Entered if self.mode == Mode::Sending(from) => {
                self.awaiting_answer = false;
                Vec::new()
            }
            Session::Refused { reason } if self.mode == Mode::Sending(from) => {
                self.refused.insert(from, Instant::now());
                let mut actions = vec![Action::Info(refusal_text(reason))];
                actions.extend(self.return_home(None));
                actions
            }
            Session::Takeover if self.mode == Mode::Sending(from) => {
                let mut actions = vec![Action::Log(
                    "the other computer's own input took over".into(),
                )];
                actions.extend(self.return_home(None));
                actions
            }
            Session::Onward { to, edge, position } if self.mode == Mode::Sending(from) => {
                self.carry_on(from, &to, edge, position)
            }
            Session::Lock { on } if self.mode == Mode::Receiving(from) => {
                self.locked_by_controller = on;
                Vec::new()
            }
            Session::Leave if self.mode == Mode::Receiving(from) => {
                let mut actions = self.release_remote();
                actions.extend(self.park_pointer());
                actions
            }
            Session::Key { usage, pressed } if self.mode == Mode::Receiving(from) => {
                let Some(native) = self.os.from_hid(usage) else {
                    return Vec::new();
                };
                if pressed {
                    self.remote_held.insert(usage);
                } else {
                    self.remote_held.remove(&usage);
                }
                vec![Action::Inject(Inject::Key(native, pressed))]
            }
            Session::ButtonAt {
                millis,
                seq,
                course,
            } if self.mode == Mode::Receiving(from) => {
                let mut actions = self.catch_up(from, seq, course);
                // Catching up can carry the pointer out through an edge.
                if self.mode == Mode::Receiving(from) {
                    actions.push(Action::Inject(Inject::PressTime(millis)));
                }
                actions
            }
            Session::Button { button, pressed } if self.mode == Mode::Receiving(from) => {
                if pressed {
                    self.remote_buttons.insert(button);
                } else {
                    self.remote_buttons.remove(&button);
                }
                vec![Action::Inject(Inject::Button(button, pressed))]
            }
            Session::Scroll { dx, dy } if self.mode == Mode::Receiving(from) => {
                if !dx.is_finite() || !dy.is_finite() {
                    return Vec::new();
                }
                let (dx, dy) = (
                    dx.clamp(-LONGEST_SCROLL, LONGEST_SCROLL),
                    dy.clamp(-LONGEST_SCROLL, LONGEST_SCROLL),
                );
                vec![Action::Inject(Inject::Scroll(dx.into(), dy.into()))]
            }
            _ => Vec::new(),
        }
    }

    pub fn on_motion(&mut self, from: DeviceId, motion: Motion) -> Vec<Action> {
        self.on_motion_along(from, motion, None)
    }

    /// Pointer movement from the controller. With a course, the movement is what
    /// the course has added since the last one followed, so whatever the network
    /// lost on the way is made up for.
    pub fn on_motion_along(
        &mut self,
        from: DeviceId,
        motion: Motion,
        course: Option<Course>,
    ) -> Vec<Action> {
        if self.mode != Mode::Receiving(from) {
            return Vec::new();
        }
        if self
            .seq_in
            .is_some_and(|previous| !motion.is_newer_than(previous))
        {
            return Vec::new();
        }
        let (dx, dy) = match course {
            Some(course) => match self.follow(from, course) {
                Some(moved) => moved,
                // From a visit before this one, delayed on the network. Its
                // movement happened on another screen.
                None => return Vec::new(),
            },
            None => (f64::from(motion.dx), f64::from(motion.dy)),
        };
        self.seq_in = Some(motion.seq);
        self.moved_by_controller(from, dx, dy)
    }

    /// Brings the pointer to where the controller had it when a button was
    /// pressed or let go, in case the movement before it was lost or is still
    /// on its way. Movement that has overtaken this message already says more.
    fn catch_up(&mut self, from: DeviceId, seq: u32, course: Course) -> Vec<Action> {
        let at = Motion {
            seq,
            dx: 0.0,
            dy: 0.0,
        };
        if self
            .seq_in
            .is_some_and(|previous| previous != seq && !at.is_newer_than(previous))
        {
            return Vec::new();
        }
        self.seq_in = Some(seq);
        match self.follow(from, course) {
            Some((dx, dy)) => self.moved_by_controller(from, dx, dy),
            None => Vec::new(),
        }
    }

    /// Moves the pointer for the controller, by logical units.
    fn moved_by_controller(&mut self, from: DeviceId, dx: f64, dy: f64) -> Vec<Action> {
        if dx == 0.0 && dy == 0.0 {
            return Vec::new();
        }
        if !dx.is_finite() || !dy.is_finite() {
            return Vec::new();
        }
        if let Some(actions) = self.follow_view_window(from) {
            return actions;
        }
        if let Some(screen) = self.view_screen.clone() {
            return self.moved_in_view(from, &screen, dx, dy);
        }
        let longest = f64::from(LONGEST_MOTION);
        let (dx, dy) = (dx.clamp(-longest, longest), dy.clamp(-longest, longest));
        let units = self.units_at(self.pointer);
        // A locked pointer has no edges to find, and a game may keep moving the
        // pointer itself, so only the movement is passed on.
        if self.locked_by_controller {
            return vec![Action::Inject(Inject::MoveBy(dx * units, dy * units))];
        }
        let (moved_x, moved_y) = self.less_what_was_owed(dx * units, dy * units);
        let target = (self.pointer.0 + moved_x, self.pointer.1 + moved_y);
        if let Some(actions) = self.leaving(from, (dx, dy), target) {
            return actions;
        }
        self.pointer = self.clamp_to_screens(target);
        self.entry_slack = self.slack_left(self.entry_slack, self.pointer);
        vec![Action::Inject(Inject::MoveTo(
            self.pointer.0,
            self.pointer.1,
        ))]
    }

    /// Moves the pointer for a controller watching this computer's `screen`,
    /// by fractions of its width and height. The pointer stays on that screen,
    /// as it is all the controller can see, and leaving it on any side goes
    /// back to the controller.
    fn moved_in_view(&mut self, from: DeviceId, screen: &Screen, dx: f64, dy: f64) -> Vec<Action> {
        let (dx, dy) = (
            dx.clamp(-1.0, 1.0) * screen.width,
            dy.clamp(-1.0, 1.0) * screen.height,
        );
        if self.locked_by_controller {
            return vec![Action::Inject(Inject::MoveBy(dx, dy))];
        }
        let target = (self.pointer.0 + dx, self.pointer.1 + dy);
        if let Some(actions) = self.leaving_view(from, screen, target) {
            return actions;
        }
        self.pointer = self.clamp_to_screens(within(screen, target));
        vec![Action::Inject(Inject::MoveTo(
            self.pointer.0,
            self.pointer.1,
        ))]
    }

    /// What to do if the pointer has gone past an edge of the watched screen:
    /// tell the controller where, with what went past, so it carries on beside
    /// the picture there.
    fn leaving_view(
        &mut self,
        from: DeviceId,
        screen: &Screen,
        target: (f64, f64),
    ) -> Option<Vec<Action>> {
        let (right, bottom) = (screen.x + screen.width, screen.y + screen.height);
        let (edge, past) = if target.0 < screen.x {
            (Edge::Left, screen.x - target.0)
        } else if target.0 >= right {
            (Edge::Right, target.0 - (right - 1.0))
        } else if target.1 < screen.y {
            (Edge::Top, screen.y - target.1)
        } else if target.1 >= bottom {
            (Edge::Bottom, target.1 - (bottom - 1.0))
        } else {
            self.edge_push = None;
            return None;
        };
        // A window being dragged must be able to snap at the edge, and a brief
        // touch stays here, as at any edge.
        let delay = self.remote_edge_delay;
        if !self.remote_buttons.is_empty()
            || self.just_arrived()
            || !self.pushed_long_enough(edge, delay)
        {
            return None;
        }
        let on = within(screen, target);
        let (position, past) = match edge {
            Edge::Left | Edge::Right => (
                (on.1 - screen.y) / (screen.height - 1.0).max(1.0),
                past / screen.width.max(1.0),
            ),
            Edge::Top | Edge::Bottom => (
                (on.0 - screen.x) / (screen.width - 1.0).max(1.0),
                past / screen.height.max(1.0),
            ),
        };
        let what = if self.view_window.is_some() {
            "window"
        } else {
            "screen"
        };
        let log = format!(
            "the pointer left the watched {what} through its {edge:?} edge, back to the Watch \
             window"
        );
        Some(self.back_to_viewer(from, edge, position, past, log))
    }

    /// Gives control back to a controller watching this computer, the pointer
    /// having left what it watches through `edge` at `position` along it, `past`
    /// beyond it (both fractions).
    fn back_to_viewer(
        &mut self,
        from: DeviceId,
        edge: Edge,
        position: f64,
        past: f64,
        log: String,
    ) -> Vec<Action> {
        let mut actions = vec![Action::Log(log)];
        actions.extend(
            self.course_in
                .map(|course| Action::Send(from, Session::HandedBack { course })),
        );
        actions.extend([
            Action::Send(
                from,
                Session::Overshoot {
                    past: past.clamp(0.0, 1.0) as f32,
                },
            ),
            Action::Send(
                from,
                Session::LeftView {
                    edge,
                    position: position.clamp(0.0, 1.0),
                },
            ),
        ]);
        actions.extend(self.release_remote());
        actions.extend(self.park_pointer());
        actions
    }

    /// Where a window of this computer is now, as a screen of its own.
    fn where_window_is(&self, window: u64) -> Option<Screen> {
        let (x, y, width, height) = self.window_frame?(window)?;
        let sane = [x, y, width, height].iter().all(|v| v.is_finite());
        (sane && width >= 1.0 && height >= 1.0).then_some(Screen {
            x,
            y,
            width,
            height,
            scale: 1.0,
            primary: false,
        })
    }

    /// Receiving side, while a controller watches one of this computer's
    /// windows: looks the window up again now and then, as it can move or
    /// change size. Should it be gone or hidden, the pointer goes back to the
    /// controller by the side of it nearest the pointer.
    fn follow_view_window(&mut self, from: DeviceId) -> Option<Vec<Action>> {
        let (window, asked) = self.view_window?;
        if asked.elapsed() < WINDOW_FRAME_EVERY {
            return None;
        }
        self.view_window = Some((window, Instant::now()));
        if let Some(now) = self.where_window_is(window) {
            // Where the window went without the pointer, the pointer goes into
            // it at the nearest spot rather than leaving straight away.
            if self.remote_buttons.is_empty() {
                self.pointer = within(&now, self.pointer);
            }
            self.view_screen = Some(now);
            return None;
        }
        let area = self.view_screen.clone()?;
        let (x, y) = within(&area, self.pointer);
        let along_x = (x - area.x) / (area.width - 1.0).max(1.0);
        let along_y = (y - area.y) / (area.height - 1.0).max(1.0);
        let (edge, position) = [
            (Edge::Left, along_x, along_y),
            (Edge::Right, 1.0 - along_x, along_y),
            (Edge::Top, along_y, along_x),
            (Edge::Bottom, 1.0 - along_y, along_x),
        ]
        .into_iter()
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(edge, _, position)| (edge, position))?;
        let log = format!(
            "the watched window {window} closed or was hidden, so the pointer went back to the \
             Watch window by its {edge:?} edge"
        );
        Some(self.back_to_viewer(from, edge, position, 0.0, log))
    }

    /// The pointer is held at the edge it came in through while it is pushed back
    /// against it a little, so the small reversal of a hand coming to rest doesn't
    /// send it back. Moving away again first undoes that push, and only what is
    /// left moves the pointer. That way it ends up exactly where the hand went.
    fn less_what_was_owed(&mut self, mut dx: f64, mut dy: f64) -> (f64, f64) {
        let Some((edge, left)) = self.entry_slack else {
            return (dx, dy);
        };
        let owed = COMEBACK_SLACK - left;
        let inward = match edge {
            Edge::Left => dx,
            Edge::Right => -dx,
            Edge::Top => dy,
            Edge::Bottom => -dy,
        };
        if owed <= 0.0 || inward <= 0.0 {
            return (dx, dy);
        }
        let paid = owed.min(inward);
        match edge {
            Edge::Left => dx -= paid,
            Edge::Right => dx += paid,
            Edge::Top => dy -= paid,
            Edge::Bottom => dy += paid,
        }
        self.entry_slack = Some((edge, left + paid));
        (dx, dy)
    }

    /// What to do if the pointer has gone past an edge that leads somewhere:
    /// back to the controller, or on to another computer. The controller moves
    /// it on and then sends `Leave`, or does nothing if it can't reach that
    /// computer, so the pointer stays here until then.
    fn leaving(
        &mut self,
        from: DeviceId,
        (dx, dy): (f64, f64),
        target: (f64, f64),
    ) -> Option<Vec<Action>> {
        let edge = [Edge::Left, Edge::Right, Edge::Top, Edge::Bottom]
            .into_iter()
            .find(|edge| {
                self.beyond(*edge, target)
                    && (self.layout.contains_key(edge) || self.entry_edge == Some(*edge))
            });
        let Some(edge) = edge else {
            self.asked_onward = false;
            self.edge_push = None;
            return None;
        };
        // How far past the edge this movement went.
        let on = self.clamp_to_screens(target);
        let mut past = match edge {
            Edge::Left | Edge::Right => (target.0 - on.0).abs(),
            Edge::Top | Edge::Bottom => (target.1 - on.1).abs(),
        };
        if let Some((slack_edge, left)) = self.entry_slack
            && slack_edge == edge
        {
            if past < left {
                self.entry_slack = Some((edge, left - past));
                return None;
            }
            // The pushing already done against this edge counts too: the
            // pointer was held at the edge for it, and goes that much further
            // on the other side.
            past += COMEBACK_SLACK - left;
            self.entry_slack = None;
        }
        // A window being dragged must be able to snap at the edge, and a brief
        // touch stays here.
        let delay = self.remote_edge_delay;
        if !self.remote_buttons.is_empty()
            || self.just_arrived()
            || self.in_corner(edge, target)
            || !self.pushed_long_enough(edge, delay)
        {
            return None;
        }
        let position = self.position_along(edge, target);
        // Whoever shows the pointer next carries on by what went past the edge,
        // so no movement is lost on the way out.
        let past = past / self.units_at(self.pointer);
        let overshoot = Session::Overshoot {
            past: past.clamp(0.0, MOST_CARRIED) as f32,
        };
        let handed_back = self.course_in.map(|course| Session::HandedBack { course });
        if let Some(next) = self.layout.get(&edge).filter(|next| **next != from) {
            let mut actions = Vec::new();
            if !self.asked_onward {
                self.asked_onward = true;
                actions.push(Action::Log(
                    "the pointer went on through the edge to the next computer".into(),
                ));
                actions.extend(handed_back.map(|msg| Action::Send(from, msg)));
                actions.push(Action::Send(from, overshoot));
                actions.push(Action::Send(
                    from,
                    Session::Onward {
                        to: next.to_hex(),
                        edge: edge.opposite(),
                        position: self.across(edge, *next, position),
                    },
                ));
            }
            self.pointer = self.clamp_to_screens(target);
            actions.push(Action::Inject(Inject::MoveTo(
                self.pointer.0,
                self.pointer.1,
            )));
            return Some(actions);
        }
        let mut actions = vec![Action::Log(format!(
            "the pointer left through the edge, moving {dx:+.0},{dy:+.0}, {past:.0} past it"
        ))];
        actions.extend(handed_back.map(|msg| Action::Send(from, msg)));
        actions.extend([
            Action::Send(from, overshoot),
            Action::Send(
                from,
                Session::Exited {
                    edge,
                    position: self.across(edge, from, position),
                },
            ),
        ]);
        actions.extend(self.release_remote());
        actions.extend(self.park_pointer());
        Some(actions)
    }

    /// Moves control from the computer in use to the next one along.
    /// Where the pointer lands here when it comes back from `from` at
    /// `position` along the edge it went out through.
    fn landing_back_from(&mut self, from: DeviceId, position: f64) -> (f64, f64) {
        // The movement that took the pointer out of that computer carries on
        // here, in this computer's own units.
        let on_edge = self.point_on_edge(self.sending_edge, position);
        let speed = self.peers.get(&from).map_or(1.0, |peer| peer.speed);
        let units = self.units_at(on_edge) / speed.max(0.05);
        let carried = self.carried.take().unwrap_or(0.0) * units;
        let at = self.inside(on_edge, self.sending_edge, self.landing_margin() + carried);
        // Movement sent while the pointer was already on its way back.
        let (later_x, later_y) = self.unconsumed();
        self.clamp_to_screens((at.0 + later_x * units, at.1 + later_y * units))
    }

    /// The next computer can't be reached from here: not connected to this
    /// one, or it just refused. When it blocks `from`'s way back, the edge the
    /// pointer went in by, the pointer comes home rather than stay held there
    /// with no way back; any other way, it stays where it is on `from`.
    fn cannot_carry_on(&mut self, from: DeviceId, edge: Edge, position: f64) -> Vec<Action> {
        // `edge` is the side the next computer would be entered by, so the
        // pointer is leaving `from` by the opposite one.
        if self.target_entry != Some(edge.opposite()) {
            return Vec::new();
        }
        let at = self.landing_back_from(from, position);
        let mut actions = vec![
            Action::Log(format!(
                "the next computer isn't reachable from here, so the pointer came back through the {:?} edge, landing at {:.0},{:.0}",
                self.sending_edge, at.0, at.1
            )),
            Action::Info(
                "The next computer isn't connected to this one or didn't accept, so the pointer came back here."
                    .into(),
            ),
            Action::Send(from, Session::Leave),
        ];
        actions.extend(self.return_home(Some(at)));
        actions
    }

    fn carry_on(&mut self, from: DeviceId, to: &str, edge: Edge, position: f64) -> Vec<Action> {
        let next = DeviceId::try_from(to.to_string()).ok();
        let Some((next, info)) = next.and_then(|n| Some((n, self.peers.get(&n).copied()?))) else {
            return self.cannot_carry_on(from, edge, position);
        };
        if self.is_refused(&next) {
            return self.cannot_carry_on(from, edge, position);
        }
        let held = self.held_modifiers(&info);
        let carried = self.carried.take().unwrap_or(0.0);
        let (later_x, later_y) = self.unconsumed();
        self.mode = Mode::Sending(next);
        self.awaiting_answer = true;
        self.target_entry = Some(edge);
        self.begin_visit();
        // If this computer is next to that one, the pointer can come straight
        // home from there.
        if let Some((facing, _)) = self.layout.iter().find(|(_, peer)| **peer == next) {
            self.sending_edge = *facing;
        }
        let mut actions = vec![
            Action::Log("the pointer carried on to the next computer".into()),
            Action::Send(from, Session::Leave),
            Action::Send(
                next,
                Session::Enter {
                    edge,
                    position,
                    held,
                },
            ),
            Action::ModeChanged(self.mode),
        ];
        // The movement that took the pointer out of the last computer carries
        // on into this one, away from the edge it comes in through.
        // So does whatever was sent after it left, which nothing followed.
        let (dx, dy) = match edge {
            Edge::Left => (carried, 0.0),
            Edge::Right => (-carried, 0.0),
            Edge::Top => (0.0, carried),
            Edge::Bottom => (0.0, -carried),
        };
        let (dx, dy) = (dx + later_x, dy + later_y);
        if dx != 0.0 || dy != 0.0 {
            actions.push(Action::Motion(next, self.next_motion(dx, dy)));
        }
        actions
    }

    /// The pointer went on to another computer, and this one's own pointer would
    /// otherwise stay at the edge looking like a second one.
    fn park_pointer(&mut self) -> Option<Action> {
        self.pointer_parked = true;
        Some(Action::HidePointer(true))
    }

    /// Brings control back to this computer, as the shortcut does.
    pub fn take_back(&mut self) -> Vec<Action> {
        let Mode::Sending(peer) = self.mode else {
            return Vec::new();
        };
        let mut actions = vec![Action::Send(peer, Session::Leave)];
        actions.extend(self.return_home(Some(self.primary_center())));
        actions
    }

    /// Ends any control in either direction, for when this computer's input has
    /// to stay here.
    pub fn give_up_control(&mut self) -> Vec<Action> {
        match self.mode {
            Mode::Sending(_) => self.take_back(),
            Mode::Receiving(peer) => {
                let mut actions = vec![Action::Send(peer, Session::Takeover)];
                actions.extend(self.release_remote());
                actions
            }
            Mode::Local => Vec::new(),
        }
    }

    /// Input couldn't be held back from this computer's apps, so forwarding it
    /// would make it act in two places. The pointer stays here.
    pub fn block_failed(&mut self) -> Vec<Action> {
        let Mode::Sending(peer) = self.mode else {
            return Vec::new();
        };
        self.refused.insert(peer, Instant::now());
        let mut actions = vec![
            Action::Info(
                "An open menu or another app is holding the keyboard or mouse, so the pointer \
                 stayed here."
                    .to_string(),
            ),
            Action::Send(peer, Session::Leave),
        ];
        actions.extend(self.return_home(None));
        actions
    }

    /// True while forwarding to a peer that hasn't accepted yet.
    pub fn awaiting_answer(&self) -> bool {
        self.awaiting_answer
    }

    /// The peer never answered, so nothing on its side is acting on this
    /// computer's input. Gives the pointer back rather than leave it hidden.
    pub fn answer_timed_out(&mut self) -> Vec<Action> {
        let Mode::Sending(peer) = self.mode else {
            return Vec::new();
        };
        if !self.awaiting_answer {
            return Vec::new();
        }
        self.refused.insert(peer, Instant::now());
        let mut actions = vec![
            Action::Info("That computer didn't answer, so the pointer stayed here.".to_string()),
            Action::Send(peer, Session::Leave),
        ];
        actions.extend(self.return_home(None));
        actions
    }

    /// Starts being controlled by `from`, with the pointer where `landing` says.
    fn take_control(&mut self, from: DeviceId, landing: Landing, held: Vec<u16>) -> Vec<Action> {
        if self.paused {
            return vec![Action::Send(
                from,
                Session::Refused {
                    reason: Refusal::Paused,
                },
            )];
        }
        if !self.peers.get(&from).is_some_and(|p| p.may_control) {
            return vec![Action::Send(
                from,
                Session::Refused {
                    reason: Refusal::NotAllowed,
                },
            )];
        }
        let mut actions = vec![Action::Send(from, Session::Entered)];
        let was_parked = std::mem::take(&mut self.pointer_parked);
        let was_sending = matches!(self.mode, Mode::Sending(_));
        match self.mode {
            Mode::Sending(peer) => {
                actions.push(Action::Send(peer, Session::Leave));
            }
            Mode::Receiving(earlier) => {
                // Left unsaid, the earlier controller stays blocked and hidden.
                if earlier != from {
                    actions.push(Action::Send(earlier, Session::Takeover));
                }
            }
            Mode::Local => {}
        }
        self.mode = Mode::Receiving(from);
        // This computer may have been controlling another through a picture.
        self.viewing = None;
        self.entry_edge = match landing {
            Landing::Edge(edge, _) => Some(edge),
            Landing::Remembered(facing) => facing,
            Landing::View { .. } => None,
        };
        self.view_screen = None;
        self.view_window = None;
        self.seq_in = None;
        self.course_in = None;
        self.visit_floor = self.visits_seen.get(&from).map(|seen| seen.wrapping_add(1));
        self.own_motion = None;
        self.asked_onward = false;
        self.remote_buttons.clear();
        self.edge_push = None;
        self.arrived_at = Some(Instant::now());
        self.locked_by_controller = false;
        self.remote_held.clear();
        self.entry_slack = None;
        self.pointer = match landing {
            Landing::Edge(edge, position) => {
                self.entry_slack = self.comeback_slack(edge);
                // Right next to the edge, wherever only edge arrivals are
                // reported too: capture is off while being controlled, so
                // nothing is set off by being close to it.
                self.inside(self.point_on_edge(edge, position), edge, LANDING_MARGIN)
            }
            Landing::View {
                area: screen,
                window,
                x,
                y,
            } => {
                let part = |f: f64| {
                    if f.is_finite() {
                        f.clamp(0.0, 1.0)
                    } else {
                        0.5
                    }
                };
                let at = (
                    screen.x + part(x) * (screen.width - 1.0).max(0.0),
                    screen.y + part(y) * (screen.height - 1.0).max(0.0),
                );
                self.view_screen = Some(screen);
                self.view_window = window.map(|id| (id, Instant::now()));
                self.clamp_to_screens(at)
            }
            Landing::Remembered(_) if self.pointer_known => self.clamp_to_screens(self.pointer),
            Landing::Remembered(_) => self.primary_center(),
        };
        self.pointer_known = true;
        // First, so input capture is out of the way before anything is injected.
        actions.push(Action::ModeChanged(self.mode));
        // Anything left held from before, by an earlier controller or by a
        // release that couldn't be sent at the time, is let go before this
        // controller's own keys go down.
        actions.push(Action::Inject(Inject::ReleaseAll));
        // Only modifiers come across held. An older version may list other keys.
        for usage in held.into_iter().filter(|usage| keys::is_modifier(*usage)) {
            if let Some(native) = self.os.from_hid(usage) {
                self.remote_held.insert(usage);
                actions.push(Action::Inject(Inject::Key(native, true)));
            }
        }
        // The pointer is put where it lands while it is still hidden, and only
        // shown then. The other way round it shows up where it was last, for a
        // moment, and jumps.
        actions.push(Action::LandAt(self.pointer.0, self.pointer.1));
        if was_sending {
            actions.push(Action::Block(false));
        }
        if was_parked {
            actions.push(Action::HidePointer(false));
        }
        actions.push(Action::Inject(Inject::MoveTo(
            self.pointer.0,
            self.pointer.1,
        )));
        actions
    }

    /// Ctrl+Alt+Shift+<digit>: digit 1 is this computer, 2 and up are peers.
    fn jump(&mut self, index: usize) -> Vec<Action> {
        if self.paused {
            return Vec::new();
        }
        // The letting go would go to the other computer, and this one would
        // go on dragging after control came back.
        if self.mode == Mode::Local && !self.local_seen_buttons.is_empty() {
            return vec![Action::Info(
                "Let go of the mouse button first, then press the shortcut again.".to_string(),
            )];
        }
        let target = match index {
            0 => None,
            n => match self.jump_order.get(n - 1) {
                Some(id) if self.peers.contains_key(id) => Some(*id),
                _ => return Vec::new(),
            },
        };
        // Where only edges are reported, input can only be taken over through one.
        if target_needs_an_edge(self.arrivals_only, &self.layout, index) {
            return vec![Action::Info(
                "Place a computer next to this one under Layout first. On this desktop, \
                 control can only move through a screen edge."
                    .to_string(),
            )];
        }
        let mut actions = Vec::new();
        let was_sending = match self.mode {
            Mode::Sending(current) if Some(current) == target => return actions,
            Mode::Sending(current) => {
                actions.push(Action::Send(current, Session::Leave));
                true
            }
            _ => false,
        };
        actions.push(Action::Log("jump shortcut pressed".into()));
        let Some(peer) = target else {
            if was_sending {
                actions.extend(self.return_home(None));
            }
            return actions;
        };
        let facing = self
            .layout
            .iter()
            .find(|(_, p)| **p == peer)
            .map(|(e, _)| *e);
        if !was_sending {
            // Where the pointer is can't be known when only edges are reported.
            self.return_to = if self.arrivals_only {
                self.primary_center()
            } else {
                self.last_local
            };
            actions.push(Action::Block(true));
            self.let_go_of_local_keys(&mut actions);
        }
        self.mode = Mode::Sending(peer);
        self.awaiting_answer = true;
        self.sending_edge = facing.unwrap_or(Edge::Right);
        // It comes back by its edge facing this computer, if there is one.
        self.target_entry = facing.map(Edge::opposite);
        self.begin_visit();
        actions.push(Action::Send(
            peer,
            // The keys held are the shortcut itself, which the target's apps
            // must not see.
            Session::Jump {
                facing: facing.map(Edge::opposite),
                held: Vec::new(),
            },
        ));
        actions.push(Action::ModeChanged(self.mode));
        actions
    }

    fn primary_center(&self) -> (f64, f64) {
        self.screens
            .iter()
            .find(|s| s.primary)
            .or(self.screens.first())
            .map_or((960.0, 540.0), |s| {
                (s.x + s.width / 2.0, s.y + s.height / 2.0)
            })
    }

    /// This computer's screen at `index` in the list it announced, which is
    /// the one a watcher sees. If that's gone, the whole desktop.
    fn watched_screen(&self, index: u32) -> Screen {
        if let Some(screen) = usize::try_from(index)
            .ok()
            .and_then(|i| self.screens.get(i))
        {
            return screen.clone();
        }
        let (min_x, min_y, max_x, max_y) = self.bounds();
        Screen {
            x: min_x,
            y: min_y,
            width: max_x - min_x,
            height: max_y - min_y,
            scale: 1.0,
            primary: true,
        }
    }

    // ----------------------------------------------------------- helpers

    /// Keys held while control moves away now belong to the other computer, so
    /// this one must not keep them pressed. X11 doesn't need this: apps are told
    /// when input is grabbed, and the server still sees the real release. There,
    /// an injected release would look like the real one, and a shortcut in
    /// progress would seem to have been let go.
    fn let_go_of_local_keys(&mut self, actions: &mut Vec<Action>) {
        // From here on this system's idea of what is held and the keyboard's
        // differ, so it can't be asked.
        self.local_seen_keys.clear();
        self.local_seen_buttons.clear();
        if self.os == Os::Linux {
            self.local_native.clear();
            return;
        }
        for (_, native) in self.local_native.drain() {
            actions.push(Action::Inject(Inject::Key(native, false)));
        }
    }

    /// Stops forwarding and puts the pointer back on this computer, at `at`
    /// or where it left.
    fn return_home(&mut self, at: Option<(f64, f64)>) -> Vec<Action> {
        self.mode = Mode::Local;
        self.awaiting_answer = false;
        self.edge_push = None;
        self.arrived_at = Some(Instant::now());
        if self.arrivals_only {
            self.local_held.clear();
            self.local_buttons.clear();
            self.last_key_down = None;
        }
        let at = at.unwrap_or(self.return_to);
        self.last_local = at;
        self.local_known = true;
        self.carried = None;
        self.consumed = None;
        // Landing far from the edge, as after the shortcut, the first movement
        // clears this. Coming back beside a picture came through no edge.
        let from_view = self.viewing.take().is_some();
        self.home_slack = if from_view {
            None
        } else {
            self.comeback_slack(self.sending_edge)
        };
        // A picture the pointer lands on, as when nothing is beyond that side
        // of it, waits for the pointer to move off it before taking it again.
        self.view_blocked = self
            .views
            .iter()
            .filter(|v| v.area.contains(at))
            .map(|v| v.id)
            .collect();
        let mut actions = vec![
            // The pointer was kept somewhere out of the way while hidden. It goes
            // to where it lands first, and is only shown then.
            Action::LandAt(at.0, at.1),
            Action::Block(false),
            Action::Inject(Inject::MoveTo(at.0, at.1)),
            Action::ModeChanged(self.mode),
        ];
        // A lock made over there held the pointer there. Kept on here, it
        // would quietly stop every edge and picture.
        if std::mem::take(&mut self.locked) {
            actions.push(Action::Info(
                "The pointer came back here, so it's unlocked.".to_string(),
            ));
        }
        actions
    }

    /// Stops being controlled and releases everything the controller held.
    fn release_remote(&mut self) -> Vec<Action> {
        self.mode = Mode::Local;
        // The controller left the pointer wherever it was using it.
        self.local_known = false;
        self.remote_held.clear();
        self.remote_buttons.clear();
        self.edge_push = None;
        self.view_screen = None;
        self.view_window = None;
        vec![
            Action::Inject(Inject::ReleaseAll),
            Action::ModeChanged(self.mode),
        ]
    }

    /// The movement a course adds to what has been followed so far. A course from
    /// an earlier visit gives `None`, and its datagram counts only for its own
    /// small movement.
    fn follow(&mut self, from: DeviceId, course: Course) -> Option<(f64, f64)> {
        if self.visit_floor.is_some_and(|floor| course.visit < floor) {
            return None;
        }
        let (base_x, base_y) = match self.course_in {
            Some(seen) if seen.visit == course.visit => (seen.x, seen.y),
            Some(seen) if seen.visit > course.visit => return None,
            // A new visit starts from where the pointer came in.
            _ => (0.0, 0.0),
        };
        self.course_in = Some(course);
        let newest = self.visits_seen.entry(from).or_insert(course.visit);
        *newest = (*newest).max(course.visit);
        Some((course.x - base_x, course.y - base_y))
    }

    fn next_motion(&mut self, dx: f64, dy: f64) -> Motion {
        self.seq_out = self.seq_out.wrapping_add(1);
        if dx != 0.0 || dy != 0.0 {
            self.motions_sent += 1;
            self.course_out.0 += dx;
            self.course_out.1 += dy;
        }
        Motion {
            seq: self.seq_out,
            dx: dx as f32,
            dy: dy as f32,
        }
    }

    /// The modifier keys held here, to hold on the computer the pointer is going
    /// to, so Shift or Ctrl held across an edge still counts there. Other keys
    /// stay behind: carried across, a letter would type itself, and with a
    /// modifier it would set off a shortcut nobody pressed there.
    fn held_modifiers(&self, peer: &PeerInfo) -> Vec<u16> {
        let mut held: Vec<u16> = self
            .local_held
            .iter()
            .filter(|&&hid| keys::is_modifier(hid))
            .map(|&hid| self.outgoing_key(peer, hid))
            .collect();
        held.sort_unstable();
        held
    }

    fn outgoing_key(&self, peer: &PeerInfo, hid: u16) -> u16 {
        let differs = (self.os == Os::Mac) != (peer.os == Os::Mac);
        if peer.swap_ctrl_meta && differs {
            keys::swap_ctrl_meta(hid)
        } else {
            hid
        }
    }

    /// Which shortcut modifiers are held, for the log.
    fn shortcut_modifiers(&self) -> String {
        let held = |l, r| {
            if self.local_held.contains(&l) || self.local_held.contains(&r) {
                "held"
            } else {
                "not held"
            }
        };
        format!(
            "Ctrl {}, Alt {}, Shift {}",
            held(usage::LEFT_CTRL, usage::RIGHT_CTRL),
            held(usage::LEFT_ALT, usage::RIGHT_ALT),
            held(usage::LEFT_SHIFT, usage::RIGHT_SHIFT)
        )
    }

    /// Ctrl + Alt/Option + Shift held: with Esc, takes control back.
    fn release_shortcut_held(&self) -> bool {
        let held = |l, r| self.local_held.contains(&l) || self.local_held.contains(&r);
        held(usage::LEFT_CTRL, usage::RIGHT_CTRL)
            && held(usage::LEFT_ALT, usage::RIGHT_ALT)
            && held(usage::LEFT_SHIFT, usage::RIGHT_SHIFT)
    }

    fn bounds(&self) -> (f64, f64, f64, f64) {
        if self.screens.is_empty() {
            return (0.0, 0.0, 1920.0, 1080.0);
        }
        self.screens.iter().fold(
            (f64::MAX, f64::MAX, f64::MIN, f64::MIN),
            |(a, b, c, d), s| {
                (
                    a.min(s.x),
                    b.min(s.y),
                    c.max(s.x + s.width),
                    d.max(s.y + s.height),
                )
            },
        )
    }

    fn edge_crossed(&self, x: f64, y: f64, dx: f64, dy: f64) -> Option<(Edge, DeviceId)> {
        if self.paused || self.locked {
            return None;
        }
        // Windows reports where the pointer tried to go, past the edge, and the
        // movement from there can be zero while the hand keeps pushing. Each
        // monitor counts on its own, as a smaller one has an edge inside the
        // rectangle around them all.
        let (on_x, on_y) = self.clamp_to_screens((x, y));
        let hits = [
            (
                Edge::Left,
                !self.on_screen((on_x - 0.6, on_y)) && (dx < 0.0 || x < on_x),
            ),
            (
                Edge::Right,
                !self.on_screen((on_x + 1.5, on_y)) && (dx > 0.0 || x > on_x),
            ),
            (
                Edge::Top,
                !self.on_screen((on_x, on_y - 0.6)) && (dy < 0.0 || y < on_y),
            ),
            (
                Edge::Bottom,
                !self.on_screen((on_x, on_y + 1.5)) && (dy > 0.0 || y > on_y),
            ),
        ];
        hits.into_iter()
            .filter(|(edge, hit)| *hit && !self.in_corner(*edge, (x, y)))
            .find_map(|(edge, _)| {
                self.layout
                    .get(&edge)
                    .filter(|p| self.peers.contains_key(p))
                    .map(|p| (edge, *p))
            })
    }

    /// Whether a point on `edge` is too close to the end of it to cross. Only when
    /// crossings are held back at all, because that's what asks for corners too.
    fn in_corner(&self, edge: Edge, (x, y): (f64, f64)) -> bool {
        if self.local_edge_delay.is_zero() && self.remote_edge_delay.is_zero() {
            return false;
        }
        let (min_x, min_y, max_x, max_y) = self.bounds();
        match edge {
            Edge::Left | Edge::Right => y < min_y + CORNER || y >= max_y - CORNER,
            Edge::Top | Edge::Bottom => x < min_x + CORNER || x >= max_x - CORNER,
        }
    }

    /// Whether the pointer arrived too recently to leave. Only when a pause at
    /// edges was chosen: without one the screens are one surface, and holding the
    /// pointer back would throw away whatever the hand did meanwhile.
    fn just_arrived(&self) -> bool {
        (!self.local_edge_delay.is_zero() || !self.remote_edge_delay.is_zero())
            && self
                .arrived_at
                .is_some_and(|at| at.elapsed() < self.arrival_guard)
    }

    fn is_refused(&self, peer: &DeviceId) -> bool {
        self.refused
            .get(peer)
            .is_some_and(|at| at.elapsed() < REFUSAL_LASTS)
    }

    /// Counts this as part of a push against `edge`, and says whether the push
    /// has now lasted `delay`.
    fn pushed_long_enough(&mut self, edge: Edge, delay: Duration) -> bool {
        if delay.is_zero() {
            return true;
        }
        let now = Instant::now();
        let since = match self.edge_push {
            Some((pushed, since, last))
                if pushed == edge && now.duration_since(last) < EDGE_PUSH_GAP =>
            {
                since
            }
            _ => now,
        };
        self.edge_push = Some((edge, since, now));
        now.duration_since(since) >= delay
    }

    /// 0.0..=1.0 along an edge: top to bottom for left/right, left to right
    /// for top/bottom.
    fn position_along(&self, edge: Edge, (x, y): (f64, f64)) -> f64 {
        let (min_x, min_y, max_x, max_y) = self.bounds();
        let p = match edge {
            Edge::Left | Edge::Right => (y - min_y) / (max_y - min_y).max(1.0),
            Edge::Top | Edge::Bottom => (x - min_x) / (max_x - min_x).max(1.0),
        };
        p.clamp(0.0, 1.0)
    }

    fn point_on_edge(&self, edge: Edge, position: f64) -> (f64, f64) {
        let (min_x, min_y, max_x, max_y) = self.bounds();
        let along_y = min_y + position.clamp(0.0, 1.0) * (max_y - min_y - 1.0);
        let along_x = min_x + position.clamp(0.0, 1.0) * (max_x - min_x - 1.0);
        let p = match edge {
            Edge::Left => (min_x, along_y),
            Edge::Right => (max_x - 1.0, along_y),
            Edge::Top => (along_x, min_y),
            Edge::Bottom => (along_x, max_y - 1.0),
        };
        self.clamp_to_screens(p)
    }

    /// `margin` units in from `edge`, so the pointer does not bounce straight
    /// back.
    fn inside(&self, (x, y): (f64, f64), edge: Edge, margin: f64) -> (f64, f64) {
        let p = match edge {
            Edge::Left => (x + margin, y),
            Edge::Right => (x - margin, y),
            Edge::Top => (x, y + margin),
            Edge::Bottom => (x, y - margin),
        };
        self.clamp_to_screens(p)
    }

    /// Whether moving from the pointer's place to here goes off the screens in
    /// the direction of `edge`. Each direction is looked at alone, so going up
    /// into a gap beside a shorter monitor doesn't count as going sideways too.
    fn beyond(&self, edge: Edge, (x, y): (f64, f64)) -> bool {
        let (from_x, from_y) = self.pointer;
        match edge {
            Edge::Left => x < from_x && !self.on_screen((x, from_y)),
            Edge::Right => x > from_x && !self.on_screen((x, from_y)),
            Edge::Top => y < from_y && !self.on_screen((from_x, y)),
            Edge::Bottom => y > from_y && !self.on_screen((from_x, y)),
        }
    }

    fn on_screen(&self, (x, y): (f64, f64)) -> bool {
        if self.screens.is_empty() {
            let (min_x, min_y, max_x, max_y) = self.bounds();
            return x >= min_x && x < max_x && y >= min_y && y < max_y;
        }
        self.screen_at((x, y)).is_some()
    }

    fn screen_at(&self, (x, y): (f64, f64)) -> Option<&Screen> {
        self.screens
            .iter()
            .find(|s| x >= s.x && x < s.x + s.width && y >= s.y && y < s.y + s.height)
    }

    /// Desktop units per logical unit at a point: by the screen's real size if
    /// that is known, or else by the system's scaling there.
    fn units_at(&self, (x, y): (f64, f64)) -> f64 {
        let on = |s: &Screen| x >= s.x && x < s.x + s.width && y >= s.y && y < s.y + s.height;
        let index = self.screens.iter().position(on);
        index
            .and_then(|index| self.by_size.get(index).copied().flatten())
            .unwrap_or_else(|| {
                let scale = index.map_or(1.0, |index| self.screens[index].scale);
                self.os.units_per_logical(scale)
            })
    }

    fn clamp_to_screens(&self, p: (f64, f64)) -> (f64, f64) {
        if self.screens.is_empty() || self.screen_at(p).is_some() {
            return p;
        }
        self.screens
            .iter()
            .map(|s| {
                (
                    p.0.clamp(s.x, s.x + s.width - 1.0),
                    p.1.clamp(s.y, s.y + s.height - 1.0),
                )
            })
            .min_by(|a, b| distance(*a, p).total_cmp(&distance(*b, p)))
            .unwrap_or(p)
    }
}

fn distance(a: (f64, f64), b: (f64, f64)) -> f64 {
    (a.0 - b.0).hypot(a.1 - b.1)
}

/// A point kept on one screen.
fn within(screen: &Screen, (x, y): (f64, f64)) -> (f64, f64) {
    (
        x.clamp(screen.x, screen.x + (screen.width - 1.0).max(0.0)),
        y.clamp(screen.y, screen.y + (screen.height - 1.0).max(0.0)),
    )
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod view_tests;

/// Index of a digit key 1–9 (HID usages 0x1E–0x26) for jump shortcuts.
fn target_needs_an_edge(
    arrivals_only: bool,
    layout: &HashMap<Edge, DeviceId>,
    index: usize,
) -> bool {
    arrivals_only && index > 0 && layout.is_empty()
}

fn jump_index(usage: u16) -> Option<usize> {
    (0x1E..=0x26)
        .contains(&usage)
        .then(|| usize::from(usage - 0x1E))
}

/// Positions from another computer that aren't numbers become the middle of
/// the edge, so the pointer never ends up nowhere.
fn finite_positions(msg: Session) -> Session {
    let fix = |p: f64| if p.is_finite() { p } else { 0.5 };
    match msg {
        Session::Enter {
            edge,
            position,
            held,
        } => Session::Enter {
            edge,
            position: fix(position),
            held,
        },
        Session::Exited { edge, position } => Session::Exited {
            edge,
            position: fix(position),
        },
        Session::Onward { to, edge, position } => Session::Onward {
            to,
            edge,
            position: fix(position),
        },
        other => other,
    }
}
