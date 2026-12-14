//! Runs the engine against this computer's real keyboard, mouse and
//! network connections.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use deskmesh_net::{DeviceId, Node, NodeEvent};
use deskmesh_platform::{
    self as platform, Capture, Clipboard, ClipboardChange, ClipboardContent, Injector, MouseButton,
    Obstacle, Origin, PlatformError, RawEvent,
};
use deskmesh_proto::{
    Button, DeviceInfo, Edge, LayoutPlace, Motion, PeerStatus, PlaceDetail, Refusal, Screen,
    Session,
};
use tokio::sync::{mpsc, oneshot};
use tokio::time::MissedTickBehavior;

use crate::clipboard_sync;
use crate::engine::{
    Action, Engine, Inject, LocalInput, Mode, Os, PeerInfo, WindowFrame, units_per_logical_by_size,
};
use crate::layout::Reach;
use crate::view::ViewArea;
use crate::view_input::{ViewInputContext, ViewInputs, WatchedBy};

/// While forwarding, a heartbeat goes out whenever the pointer has been
/// still this long, so Wi-Fi radios stay awake and motion stays smooth.
const HEARTBEAT: Duration = Duration::from_millis(20);

/// Pointer movement goes out at most this often (125 times a second). A
/// gaming mouse reports up to 1000 times a second, far more than a screen can
/// show, and each packet takes up airtime on Wi-Fi.
const MOTION_PACE: Duration = Duration::from_millis(8);

/// How long a peer has to accept control before the pointer comes back. Longer
/// than the stalls seen on weak Wi-Fi, and short enough not to feel stuck.
const ANSWER_WAIT: Duration = Duration::from_secs(2);

/// A gap in pointer data this long gets logged as a network stall.
const NETWORK_STALL: Duration = Duration::from_millis(100);

/// When the other computer in a session has sent nothing for this long, control
/// ends rather than leave the pointer stuck there and this computer's own input
/// held back. Longer than the 2-second Wi-Fi dropouts measured on a Mac, which
/// come back by themselves.
const SILENCE: Duration = Duration::from_secs(3);

/// How often the computer beyond a nearby edge is woken while the pointer stays
/// near it.
const WAKE_EVERY: Duration = Duration::from_millis(100);

/// How often a smoothed scroll sends its next small step.
const SCROLL_STEP: Duration = Duration::from_millis(8);
const SMOOTH_SCROLL: bool = cfg!(target_os = "macos");
/// How often to check for an admin window or password field blocking input.
const OBSTACLE_CHECK: Duration = Duration::from_millis(500);

/// A key or button has to have been down this long before the system is asked
/// whether it still is, so a press the system hasn't taken in yet isn't mistaken
/// for one that was let go.
const HELD_CHECK_AFTER: Duration = Duration::from_secs(1);

/// Another computer has to go on sending input for this long after control
/// ended before it is told again. Movement can arrive a moment before the
/// message that starts control, and that isn't a mistake.
const STRAY_INPUT_FOR: Duration = Duration::from_secs(1);
/// Movement this far apart isn't one run of stray input.
const STRAY_INPUT_GAP: Duration = Duration::from_millis(500);

/// A heartbeat tick this long after the one before means this computer itself
/// was held up: too busy, or waiting for memory.
const HELD_UP: Duration = Duration::from_millis(60);
/// How often to check whether the screens have changed.
const SCREENS_CHECK: Duration = Duration::from_secs(2);

pub struct KvmOptions {
    pub layout: HashMap<Edge, DeviceId>,
    /// Also act on input DeskMesh injected itself (for tests that drive the
    /// local keyboard and mouse).
    pub include_injected: bool,
    /// Sync the clipboard with connected peers.
    pub clipboard: bool,
    /// Answer test requests about the clipboard.
    pub test_mode: bool,
    /// Ctrl acts as Cmd/Windows on the other system, and the other way round.
    pub swap_ctrl_cmd: bool,
    /// How far the pointer moves on other computers, 1.0 being the same
    /// distance as here.
    pub pointer_speed: f64,
    /// How long the pointer must push against an edge before it crosses.
    pub edge_delay: Duration,
    /// Scroll the other way on other computers.
    pub reverse_scroll: bool,
    /// How long after arriving the pointer has to stay. Tests drive crossings
    /// faster than a hand can, so they turn this off.
    pub arrival_guard: Duration,
}

#[derive(Debug)]
pub enum KvmEvent {
    /// A network event the engine does not consume.
    Node(NodeEvent),
    Mode(Mode),
    PeerStatus(DeviceId, PeerStatus),
    /// Something worth telling the user once.
    Info(String),
    /// A line for the log only.
    Log(String),
    /// A peer's map of where every computer sits.
    PeerArrangement {
        id: DeviceId,
        version: u64,
        places: Vec<LayoutPlace>,
    },
    /// The slides and picked screen sizes that go with a peer's map.
    PeerPlacement {
        id: DeviceId,
        version: u64,
        places: Vec<PlaceDetail>,
    },
    /// How big a peer's desktop really is, in mm.
    PeerSize {
        id: DeviceId,
        width_mm: f64,
        height_mm: f64,
        measured: bool,
    },
    /// How big this computer's desktop really is, in mm, now and whenever it
    /// changes. Not `measured` when it is a guess from the system's scaling.
    Desk {
        width_mm: f64,
        height_mm: f64,
        measured: bool,
    },
    /// A peer's answer to [`Kvm::request_clipboard_status`].
    ClipboardStatus(DeviceId, String),
    /// Something blocks sharing right now (`Some`, with what to tell the
    /// user), or the block cleared (`None`).
    Notice(Option<String>),
}

enum Command {
    RequestStatus(DeviceId),
    Status(oneshot::Sender<KvmStatus>),
    SetLayout(HashMap<Edge, DeviceId>),
    SetReach(HashMap<Edge, (DeviceId, Reach)>),
    SetInches(Option<f64>),
    SetPaused(bool),
    SetMayControl(DeviceId, bool),
    SetClipboard { enabled: bool, max_bytes: usize },
    SetSwapCtrlCmd(bool),
    SetPointerSpeed(f64),
    SetEdgeDelay(Duration),
    SetReverseScroll(bool),
    TakeBack,
    RequestClipboardStatus(DeviceId),
    SetViews(Vec<ViewArea>),
    SetWindowFrame(WindowFrame),
    SetWatched(Vec<WatchedBy>),
    Stop,
}

/// This computer's view of the session.
#[derive(Debug, Clone)]
pub struct KvmStatus {
    pub mode: Mode,
    pub local: PeerStatus,
    /// Pointer movements forwarded so far.
    pub motions_sent: u64,
    /// Events seen from a real keyboard or mouse so far. Tests use this to
    /// tell when someone was using the computer during a run.
    pub device_events: u64,
}

/// Handle to the running keyboard and mouse sharing.
pub struct Kvm {
    commands: mpsc::UnboundedSender<Command>,
    clipboard: Option<Arc<Clipboard>>,
}

impl Kvm {
    /// Takes over the node's events and starts capturing input. Must be
    /// called from inside a Tokio runtime.
    pub fn start(
        node: Node,
        events: mpsc::UnboundedReceiver<NodeEvent>,
        options: KvmOptions,
    ) -> Result<(Self, mpsc::UnboundedReceiver<KvmEvent>), PlatformError> {
        let screens = current_screens()?;
        let raw_screens = screens.clone();
        let about_screens = describe_screens(&screens);
        let mut engine = Engine::new(Os::from_name(platform::os_name()), screens.0.clone());
        engine.set_screens_by_size(screens.0.clone(), screens.1.clone());
        let edges: Vec<Edge> = options.layout.keys().copied().collect();
        engine.set_layout(options.layout);
        engine.set_edge_delay(options.edge_delay, platform::reports_only_edge_arrivals());
        engine.set_reverse_scroll(options.reverse_scroll);
        // Only used when a pause at edges is chosen: see the engine.
        engine.set_arrival_guard(options.arrival_guard);
        engine.set_jump_order(node.peers().iter().map(|p| p.id).collect());
        engine.set_window_probe(platform::window_at);

        let (input_tx, input) = mpsc::unbounded_channel();
        let device_events = Arc::new(AtomicU64::new(0));
        let counter = Arc::clone(&device_events);
        let handler = move |raw: RawEvent, origin: Origin| {
            if origin == Origin::Device {
                counter.fetch_add(1, Ordering::Relaxed);
            }
            let _ = input_tx.send((local_input(raw), origin != Origin::OtherApp));
        };
        let capture = if options.include_injected {
            Capture::start_including_injected(handler)?
        } else {
            Capture::start(handler)?
        };

        capture.set_edges(&edges);

        let (inject, inject_rx) = std::sync::mpsc::channel();
        let can_inject = Arc::new(AtomicBool::new(false));
        let injecting = Arc::clone(&can_inject);
        std::thread::Builder::new()
            .name("deskmesh-inject".into())
            .spawn(move || inject_loop(inject_rx, &injecting))
            .map_err(|e| PlatformError::Os(format!("could not start the input thread: {e}")))?;

        let (out, out_rx) = mpsc::unbounded_channel();
        let _ = out.send(KvmEvent::Log(about_screens));
        let _ = out.send(desk_event(&screens));
        let (commands, commands_rx) = mpsc::unbounded_channel();
        let (changes_tx, clip_changes) = mpsc::unbounded_channel();
        let clipboard = if options.clipboard {
            Clipboard::start(move |change| {
                let _ = changes_tx.send(change);
            })
            .ok()
            .map(Arc::new)
        } else {
            None
        };
        let (received_tx, clip_received) = mpsc::unbounded_channel();
        let parts = Parts {
            clipboard: clipboard.clone(),
            clip_changes,
            clip_received,
            received_tx,
            clip_enabled: true,
            clip_max_bytes: clipboard_sync::DEFAULT_MAX_BYTES,
            clip_seq: Arc::new(AtomicU64::new(
                SystemTime::now()
                    .duration_since(UNIX_EPOCH)
                    .map_or(0, |since| since.as_millis() as u64),
            )),
            clip_seen: Arc::default(),
            clip_latest: Arc::default(),
            test_mode: options.test_mode,
            swap_ctrl_cmd: options.swap_ctrl_cmd,
            pointer_speed: options.pointer_speed,
            last_motion_in: None,
            heard_controller: None,
            target_packets: None,
            last_wake: None,
            stray: None,
            can_inject,
            was_blocked: false,
            input_lost_checks: 0,
            key_counts: KeyCounts::default(),
            last_beat: Instant::now(),
            held_up: None,
            view_inputs: ViewInputs::default(),
            edges,
            raw_screens,
            inches: None,
            engine,
            node,
            events,
            input,
            capture,
            inject,
            out,
            commands: commands_rx,
            device_events,
        };
        tokio::spawn(parts.run());
        Ok((
            Self {
                commands,
                clipboard,
            },
            out_rx,
        ))
    }

    /// Asks a peer for its status; the answer arrives as [`KvmEvent::PeerStatus`].
    pub fn request_peer_status(&self, id: DeviceId) {
        let _ = self.commands.send(Command::RequestStatus(id));
    }

    pub async fn status(&self) -> Option<KvmStatus> {
        let (tx, rx) = oneshot::channel();
        self.commands.send(Command::Status(tx)).ok()?;
        rx.await.ok()
    }

    /// Turns clipboard sync on or off and sets the largest item to send.
    pub fn set_clipboard(&self, enabled: bool, max_bytes: usize) {
        let _ = self
            .commands
            .send(Command::SetClipboard { enabled, max_bytes });
    }

    /// Tests: this computer's clipboard, if sync is running.
    pub fn clipboard(&self) -> Option<Arc<Clipboard>> {
        self.clipboard.clone()
    }

    /// Tests: asks a peer started in test mode what is on its clipboard.
    pub fn request_clipboard_status(&self, id: DeviceId) {
        let _ = self.commands.send(Command::RequestClipboardStatus(id));
    }

    /// Stops sharing: input is unblocked and anything held is released.
    pub fn stop(&self) {
        let _ = self.commands.send(Command::Stop);
    }

    /// Something that stops sharing from any thread, for when the system is
    /// shutting down.
    pub fn stopper(&self) -> impl Fn() + Send + Sync + 'static {
        let commands = self.commands.clone();
        move || {
            let _ = commands.send(Command::Stop);
        }
    }

    /// Something that tells sharing where the pictures in Watch windows are,
    /// from any thread. The pointer goes on to the computer shown when it moves
    /// onto one.
    pub fn views_setter(&self) -> impl Fn(Vec<ViewArea>) + Send + Sync + 'static {
        let commands = self.commands.clone();
        move |views| {
            let _ = commands.send(Command::SetViews(views));
        }
    }

    /// How to find where one of this computer's windows is, so a computer
    /// watching that window can move the pointer into it.
    pub fn set_window_frame(&self, frame: WindowFrame) {
        let _ = self.commands.send(Command::SetWindowFrame(frame));
    }

    /// Something that tells sharing which computers are watching this one
    /// and what they see, from any thread. Input sent from their Watch windows
    /// themselves is only taken for these, and whatever an ended one held is
    /// let go.
    pub fn watched_setter(&self) -> impl Fn(Vec<WatchedBy>) + Send + Sync + 'static {
        let commands = self.commands.clone();
        move |watched| {
            let _ = commands.send(Command::SetWatched(watched));
        }
    }

    /// Turns sharing off or on.
    pub fn set_paused(&self, paused: bool) {
        let _ = self.commands.send(Command::SetPaused(paused));
    }

    /// Applies a changed "may control this computer" permission right away.
    pub fn set_may_control(&self, id: DeviceId, may_control: bool) {
        let _ = self.commands.send(Command::SetMayControl(id, may_control));
    }

    /// Applies a changed pointer speed right away.
    pub fn set_pointer_speed(&self, speed: f64) {
        let _ = self.commands.send(Command::SetPointerSpeed(speed));
    }

    /// Applies a changed delay before crossing right away.
    pub fn set_edge_delay(&self, delay: Duration) {
        let _ = self.commands.send(Command::SetEdgeDelay(delay));
    }

    /// Applies a changed scroll direction right away.
    pub fn set_reverse_scroll(&self, on: bool) {
        let _ = self.commands.send(Command::SetReverseScroll(on));
    }

    /// Brings control back to this computer.
    pub fn take_back(&self) {
        let _ = self.commands.send(Command::TakeBack);
    }

    /// Applies a changed Ctrl and Cmd swap right away.
    pub fn set_swap_ctrl_cmd(&self, on: bool) {
        let _ = self.commands.send(Command::SetSwapCtrlCmd(on));
    }

    pub fn set_layout(&self, layout: HashMap<Edge, DeviceId>) {
        let _ = self.commands.send(Command::SetLayout(layout));
    }

    /// Where the pointer lands beyond each edge, at real size.
    pub fn set_reach(&self, reach: HashMap<Edge, (DeviceId, Reach)>) {
        let _ = self.commands.send(Command::SetReach(reach));
    }

    /// The size of this computer's screen as someone picked it, for when the
    /// system doesn't say.
    pub fn set_screen_inches(&self, inches: Option<f64>) {
        let _ = self.commands.send(Command::SetInches(inches));
    }
}

/// What to tell the user about an obstacle, when it matters in this mode.
fn obstacle_notice(obstacle: Option<Obstacle>, mode: Mode) -> Option<&'static str> {
    match (obstacle, mode) {
        (Some(Obstacle::AdminWindow), Mode::Receiving(_)) => Some(
            "Can't control an administrator window. Click another window on this computer, \
             or run DeskMesh as administrator.",
        ),
        (Some(Obstacle::SecureScreen), _) => Some(
            "Windows is showing a sign-in screen or administrator prompt. Answer it with this \
             computer's own keyboard and mouse.",
        ),
        (Some(Obstacle::DesktopRefused), _) => Some(
            "This desktop didn't allow DeskMesh to use the keyboard and mouse. Quit and open \
             DeskMesh again to be asked again.",
        ),
        (Some(Obstacle::SecureInput), Mode::Local | Mode::Sending(_)) => Some(
            "Typing is paused while a password field is active on this Mac. Click outside the field to continue.",
        ),
        _ => None,
    }
}

/// How long to wait before trying again to start sending input on this computer.
const INJECTOR_RETRY: Duration = Duration::from_secs(2);

/// Whether this stops another computer from controlling this one at all.
fn blocks_control(obstacle: Option<Obstacle>) -> bool {
    matches!(
        obstacle,
        Some(Obstacle::SecureScreen | Obstacle::DesktopRefused | Obstacle::NotReady)
    )
}

/// Reports the screens whenever they change. Asking the system can take a
/// while when it is busy, and everything the pointer does waits on the loop
/// that would otherwise ask, so a thread of its own asks.
/// On Wayland it reads what the capture session last heard from the desktop,
/// which costs nothing.
fn watch_screens() -> mpsc::UnboundedReceiver<Screens> {
    let (changed, changes) = mpsc::unbounded_channel();
    let _ = std::thread::Builder::new()
        .name("deskmesh-screens".into())
        .spawn(move || {
            platform::deprioritize_this_thread();
            let mut known = current_screens().ok();
            while !changed.is_closed() {
                std::thread::sleep(SCREENS_CHECK);
                if let Ok(now) = current_screens()
                    && known.as_ref() != Some(&now)
                {
                    known = Some(now.clone());
                    let _ = changed.send(now);
                }
            }
        });
    changes
}

/// The screens, and how many desktop units make a logical unit on each one
/// whose real size is known.
type Screens = (Vec<Screen>, Vec<Option<f64>>);

fn current_screens() -> Result<Screens, PlatformError> {
    Ok(platform::screens()?
        .into_iter()
        .map(|s| {
            let by_size = s
                .width_mm
                .and_then(|mm| units_per_logical_by_size(s.width, mm));
            let screen = Screen {
                x: s.x,
                y: s.y,
                width: s.width,
                height: s.height,
                scale: s.scale,
                primary: s.primary,
            };
            (screen, by_size)
        })
        .unzip())
}

/// Fills in the real size of the screen someone picked a size for: the only
/// screen, or the main one. A display that states its own size keeps it.
fn with_picked_size((screens, by_size): &Screens, inches: Option<f64>) -> Screens {
    let mut by_size = by_size.clone();
    by_size.resize(screens.len(), None);
    if let Some(inches) = inches {
        let picked = if screens.len() == 1 {
            Some(0)
        } else {
            screens.iter().position(|s| s.primary)
        };
        if let Some(index) = picked
            && by_size[index].is_none()
        {
            let s = &screens[index];
            let width_mm = inches * 25.4 * s.width / s.width.hypot(s.height);
            by_size[index] = units_per_logical_by_size(s.width, width_mm);
        }
    }
    (screens.clone(), by_size)
}

/// How big the whole desktop really is, in mm, judged by its main screen.
fn desk_event((screens, by_size): &Screens) -> KvmEvent {
    let main = screens
        .iter()
        .position(|s| s.primary)
        .unwrap_or(0)
        .min(screens.len().saturating_sub(1));
    let measured = by_size.get(main).copied().flatten();
    let units = measured.unwrap_or_else(|| {
        let scale = screens.get(main).map_or(1.0, |s| s.scale);
        Os::from_name(platform::os_name()).units_per_logical(scale)
    });
    let extent = |start: fn(&Screen) -> f64, size: fn(&Screen) -> f64| {
        let low = screens.iter().map(start).fold(f64::INFINITY, f64::min);
        let high = screens
            .iter()
            .map(|s| start(s) + size(s))
            .fold(f64::NEG_INFINITY, f64::max);
        if high > low { high - low } else { 0.0 }
    };
    let mm = |extent: f64| extent / units / 96.0 * 25.4;
    KvmEvent::Desk {
        width_mm: mm(extent(|s| s.x, |s| s.width)),
        height_mm: mm(extent(|s| s.y, |s| s.height)),
        measured: measured.is_some(),
    }
}

/// A line for the log about how movement is matched on each screen.
fn describe_screens((screens, by_size): &Screens) -> String {
    let each: Vec<String> = screens
        .iter()
        .zip(by_size)
        .map(|(screen, by_size)| match by_size {
            Some(units) => format!(
                "{:.0}x{:.0} matched by its real size ({:.0} mm wide)",
                screen.width,
                screen.height,
                screen.width / units / 96.0 * 25.4
            ),
            None => format!(
                "{:.0}x{:.0} matched by its scaling ({:.0}%), real size not known",
                screen.width,
                screen.height,
                screen.scale * 100.0
            ),
        })
        .collect();
    format!("screens: {}", each.join("; "))
}

fn local_input(raw: RawEvent) -> LocalInput {
    match raw {
        RawEvent::Motion { x, y, dx, dy } => LocalInput::Motion { x, y, dx, dy },
        RawEvent::Button {
            button, pressed, ..
        } => LocalInput::Button {
            button: to_proto(button),
            pressed,
        },
        RawEvent::Scroll { dx, dy } => LocalInput::Scroll { dx, dy },
        RawEvent::Key { code, pressed } => LocalInput::Key { code, pressed },
    }
}

fn to_proto(button: MouseButton) -> Button {
    match button {
        MouseButton::Left => Button::Left,
        MouseButton::Right => Button::Right,
        MouseButton::Middle => Button::Middle,
        MouseButton::Back => Button::Back,
        MouseButton::Forward => Button::Forward,
    }
}

fn to_platform(button: Button) -> MouseButton {
    match button {
        Button::Left => MouseButton::Left,
        Button::Right => MouseButton::Right,
        Button::Middle => MouseButton::Middle,
        Button::Back => MouseButton::Back,
        Button::Forward => MouseButton::Forward,
    }
}

fn inject_all(to: &std::sync::mpsc::Sender<Inject>, injects: Vec<Inject>) {
    for inject in injects {
        let _ = to.send(inject);
    }
}

/// Injection runs on its own thread: the OS handles are not shareable, and
/// a slow injection must never hold up the network.
fn inject_loop(commands: std::sync::mpsc::Receiver<Inject>, can_inject: &AtomicBool) {
    // The pointer must keep moving however busy the computer is.
    platform::prioritize_this_thread();
    // Until it can act on input, this computer refuses to be controlled. Asked
    // again now and then, as a permission or the desktop can come later.
    let mut injector = loop {
        match Injector::new() {
            Ok(injector) => break injector,
            Err(_) => {
                let until = Instant::now() + INJECTOR_RETRY;
                while let Some(left) = until.checked_duration_since(Instant::now()) {
                    match commands.recv_timeout(left) {
                        Ok(_) | Err(RecvTimeoutError::Timeout) => {}
                        Err(RecvTimeoutError::Disconnected) => return,
                    }
                }
            }
        }
    };
    can_inject.store(true, Ordering::SeqCst);
    let mut scroll = ScrollSmoother::default();
    let mut next_step = Instant::now();
    // A command read while looking for newer pointer positions.
    let mut held_back = None;
    loop {
        let command = if held_back.is_some() {
            held_back.take()
        } else if scroll.active() {
            match commands.recv_timeout(next_step.saturating_duration_since(Instant::now())) {
                Ok(command) => Some(command),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => break,
            }
        } else {
            match commands.recv() {
                Ok(command) => Some(command),
                Err(_) => break,
            }
        };
        let _ = match command {
            Some(Inject::MoveTo(mut x, mut y)) => {
                // If moves have queued up, only the newest position matters.
                // Posting them all would leave the pointer running behind.
                while let Ok(newer) = commands.try_recv() {
                    if let Inject::MoveTo(newer_x, newer_y) = newer {
                        (x, y) = (newer_x, newer_y);
                    } else {
                        held_back = Some(newer);
                        break;
                    }
                }
                injector.move_to(x, y)
            }
            Some(Inject::MoveBy(dx, dy)) => injector.move_by(dx, dy),
            Some(Inject::Button(button, pressed)) => injector.button(to_platform(button), pressed),
            Some(Inject::Scroll(dx, dy)) if SMOOTH_SCROLL => {
                if !scroll.active() {
                    next_step = Instant::now();
                }
                scroll.add(dx, dy);
                Ok(())
            }
            Some(Inject::Scroll(dx, dy)) => injector.scroll(dx, dy),
            Some(Inject::Key(code, pressed)) => injector.key(code, pressed),
            Some(Inject::PressTime(millis)) => {
                injector.press_time(millis);
                Ok(())
            }
            Some(Inject::Warm) => {
                injector.warm();
                Ok(())
            }
            Some(Inject::ReleaseAll) => {
                scroll = ScrollSmoother::default();
                injector.release_all();
                Ok(())
            }
            None => Ok(()),
        };
        if scroll.active() && Instant::now() >= next_step {
            let (dx, dy) = scroll.step();
            let _ = injector.scroll(dx, dy);
            next_step = Instant::now() + SCROLL_STEP;
        }
    }
    // Dropping the injector releases anything still held.
}

/// Spreads a wheel notch over several small scrolls. Windows apps animate
/// wheel notches themselves; on a Mac a notch would otherwise be one jump.
#[derive(Default)]
struct ScrollSmoother {
    dx: f64,
    dy: f64,
}

impl ScrollSmoother {
    /// Below this, in notches, what is left goes out in one last step.
    const LAST_STEP: f64 = 0.02;
    /// The share of what is left to scroll that each step takes.
    const SHARE: f64 = 0.35;

    fn active(&self) -> bool {
        self.dx != 0.0 || self.dy != 0.0
    }

    fn add(&mut self, dx: f64, dy: f64) {
        // Turning the wheel the other way drops what was left of the old way.
        if self.dx * dx < 0.0 {
            self.dx = 0.0;
        }
        if self.dy * dy < 0.0 {
            self.dy = 0.0;
        }
        self.dx += dx;
        self.dy += dy;
    }

    fn step(&mut self) -> (f64, f64) {
        let take = |left: &mut f64| {
            let amount = if left.abs() <= Self::LAST_STEP {
                *left
            } else {
                *left * Self::SHARE
            };
            *left -= amount;
            amount
        };
        (take(&mut self.dx), take(&mut self.dy))
    }
}

/// A copy made here, framed and ready to send.
struct LatestCopy {
    framed: Vec<u8>,
    at: Instant,
    sent_to: HashSet<DeviceId>,
}

/// A computer connecting this soon after a copy gets it. Short, because this
/// replaces whatever that computer has on its clipboard.
const LATEST_COPY_LASTS: Duration = Duration::from_secs(60);

struct Parts {
    clipboard: Option<Arc<Clipboard>>,
    /// Copies made on this computer.
    clip_changes: mpsc::UnboundedReceiver<ClipboardChange>,
    /// Decoded copies from peers, ready to put on the clipboard.
    clip_received: mpsc::UnboundedReceiver<ClipboardContent>,
    received_tx: mpsc::UnboundedSender<ClipboardContent>,
    clip_enabled: bool,
    clip_max_bytes: usize,
    /// Numbers copies from here, so another computer can drop an older one that
    /// arrives after a newer one. Starts from the time, so it keeps going up
    /// across restarts.
    clip_seq: Arc<AtomicU64>,
    /// The newest copy seen from each computer.
    clip_seen: Arc<Mutex<HashMap<DeviceId, u64>>>,
    /// The newest copy from here, to give a computer that connects soon after.
    clip_latest: Arc<Mutex<Option<LatestCopy>>>,
    test_mode: bool,
    swap_ctrl_cmd: bool,
    pointer_speed: f64,
    last_motion_in: Option<Instant>,
    /// When anything last came from the computer in control of this one.
    heard_controller: Option<Instant>,
    /// Packets counted from the computer being controlled, and since when the
    /// count has stood still.
    target_packets: Option<(DeviceId, u64, Instant)>,
    /// When the computer beyond a nearby edge was last woken.
    last_wake: Option<Instant>,
    /// A computer sending input though it isn't in control here: since when,
    /// when last, and when it was last told.
    stray: Option<(DeviceId, Instant, Instant, Option<Instant>)>,
    /// Whether input can be sent on this computer. Until then it can't be
    /// controlled.
    can_inject: Arc<AtomicBool>,
    /// Something stopped this computer from being controlled at the last check.
    was_blocked: bool,
    /// How many checks in a row found forwarded input no longer arriving.
    input_lost_checks: u8,
    /// Key presses during this spell of control, for the log when it ends:
    /// how many were sent, how many came in, and how many of those were typed
    /// here. Only counts, never which keys.
    key_counts: KeyCounts,
    /// When the last heartbeat tick came.
    last_beat: Instant,
    /// The last tick that came late: when, and how long after the one before.
    held_up: Option<(Instant, Duration)>,
    /// Input from the Watch windows of computers watching this one.
    view_inputs: ViewInputs,
    /// The edges that lead to another computer.
    edges: Vec<Edge>,
    /// The screens as the system last described them, before any picked size.
    raw_screens: Screens,
    /// The screen size someone picked for this computer, if any.
    inches: Option<f64>,
    engine: Engine,
    node: Node,
    events: mpsc::UnboundedReceiver<NodeEvent>,
    /// Captured input, and whether it came from a real device.
    input: mpsc::UnboundedReceiver<(LocalInput, bool)>,
    capture: Capture,
    inject: std::sync::mpsc::Sender<Inject>,
    out: mpsc::UnboundedSender<KvmEvent>,
    commands: mpsc::UnboundedReceiver<Command>,
    device_events: Arc<AtomicU64>,
}

impl Parts {
    /// Starts using the screens as last reported, with any picked size.
    fn use_screens(&mut self) {
        let screens = with_picked_size(&self.raw_screens, self.inches);
        let _ = self.out.send(KvmEvent::Log(describe_screens(&screens)));
        let _ = self.out.send(desk_event(&screens));
        self.engine.set_screens_by_size(screens.0, screens.1);
    }

    async fn run(mut self) {
        let mut heartbeat = tokio::time::interval(HEARTBEAT);
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut last_motion = Instant::now();
        // Movement waiting for its turn on the network.
        let mut waiting: Option<(DeviceId, Motion)> = None;
        let mut last_sent = Instant::now();
        let mut answer_due: Option<Instant> = None;
        let mut pace = tokio::time::interval(MOTION_PACE);
        pace.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut obstacle_check = tokio::time::interval(OBSTACLE_CHECK);
        obstacle_check.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut notice: Option<&'static str> = None;
        let mut screens = watch_screens();
        loop {
            let actions = tokio::select! {
                Some((input, physical)) = self.input.recv() => {
                    let actions = self.engine.on_local_from(input, physical);
                    self.wake_what_is_ahead();
                    actions
                }
                event = self.events.recv() => match event {
                    Some(event) => self.on_node_event(event),
                    None => break,
                },
                Some(change) = self.clip_changes.recv() => {
                    self.on_clipboard_change(change);
                    Vec::new()
                }
                Some(content) = self.clip_received.recv() => {
                    if let Some(clipboard) = &self.clipboard {
                        clipboard.write(content);
                    }
                    Vec::new()
                }
                Some(command) = self.commands.recv() => {
                    if matches!(command, Command::Stop) {
                        break;
                    }
                    self.on_command(command)
                }
                _ = obstacle_check.tick() => {
                    let obstacle = platform::input_obstacle();
                    let now = obstacle_notice(obstacle, self.engine.mode());
                    if now != notice {
                        notice = now;
                        let _ = self.out.send(KvmEvent::Notice(now.map(str::to_string)));
                    }
                    self.on_obstacle_check(obstacle)
                }
                Some(now) = screens.recv() => {
                    self.raw_screens = now;
                    self.use_screens();
                    Vec::new()
                }
                _ = heartbeat.tick() => {
                    self.note_beat();
                    if answer_due.is_some_and(|due| Instant::now() >= due) {
                        answer_due = None;
                        self.engine.answer_timed_out()
                    } else if self.controller_went_quiet() {
                        self.engine.controller_silent()
                    } else if self.target_went_quiet() {
                        self.engine.target_silent()
                    } else if last_motion.elapsed() >= HEARTBEAT {
                        self.engine.heartbeat()
                    } else {
                        Vec::new()
                    }
                }
                _ = pace.tick(), if waiting.is_some() => {
                    if let Some((id, motion)) = waiting.take() {
                        self.send_motion(id, motion);
                        last_sent = Instant::now();
                    }
                    Vec::new()
                }
            };
            let mut actions = VecDeque::from(actions);
            while let Some(action) = actions.pop_front() {
                // The rest of what was planned assumed this would work.
                if action == Action::Block(true) && !self.capture.set_swallow(true) {
                    actions = self.engine.block_failed().into();
                    answer_due = None;
                    continue;
                }
                if action == Action::Block(true) {
                    continue;
                }
                if let Action::Motion(id, motion) = action {
                    last_motion = Instant::now();
                    if let Some(earlier) = waiting.take() {
                        if earlier.0 == id {
                            waiting = Some((id, motion.after(earlier.1)));
                        } else {
                            self.send_motion(earlier.0, earlier.1);
                            waiting = Some((id, motion));
                        }
                    } else {
                        waiting = Some((id, motion));
                    }
                    if last_sent.elapsed() >= MOTION_PACE
                        && let Some((id, motion)) = waiting.take()
                    {
                        self.send_motion(id, motion);
                        last_sent = Instant::now();
                    }
                    continue;
                }
                if matches!(action, Action::ModeChanged(_)) {
                    answer_due = self
                        .engine
                        .awaiting_answer()
                        .then(|| Instant::now() + ANSWER_WAIT);
                }
                // A click or key must land after the movement before it.
                if let Some((id, motion)) = waiting.take() {
                    self.send_motion(id, motion);
                    last_sent = Instant::now();
                }
                self.apply(action);
            }
        }
        self.capture.set_swallow(false);
        self.capture.set_pointer_hidden(false);
        let _ = self.inject.send(Inject::ReleaseAll);
    }

    fn on_node_event(&mut self, event: NodeEvent) -> Vec<Action> {
        match event {
            NodeEvent::Session {
                id,
                msg: Session::ClipboardStatusRequest,
            } => {
                if self.test_mode {
                    let node = self.node.clone();
                    let clipboard = self.clipboard.clone();
                    tokio::task::spawn_blocking(move || {
                        let summary =
                            clipboard.map_or_else(|| "unavailable".to_string(), |c| c.summary());
                        node.send(&id, Session::ClipboardStatus { summary });
                    });
                }
                Vec::new()
            }
            NodeEvent::Session {
                id,
                msg: Session::ClipboardStatus { summary },
            } => {
                let _ = self.out.send(KvmEvent::ClipboardStatus(id, summary));
                Vec::new()
            }
            NodeEvent::Clipboard { id, data } => {
                self.on_clipboard_received(id, data);
                Vec::new()
            }
            NodeEvent::Session {
                id,
                msg: Session::Placement { version, places },
            } => {
                let _ = self.out.send(KvmEvent::PeerPlacement {
                    id,
                    version,
                    places,
                });
                Vec::new()
            }
            NodeEvent::Session {
                id,
                msg:
                    Session::Size {
                        width_mm,
                        height_mm,
                        measured,
                    },
            } => {
                let believable = |mm: f32| mm.is_finite() && (20.0..=20_000.0).contains(&mm);
                if believable(width_mm) && believable(height_mm) {
                    let _ = self.out.send(KvmEvent::PeerSize {
                        id,
                        width_mm: f64::from(width_mm),
                        height_mm: f64::from(height_mm),
                        measured,
                    });
                }
                Vec::new()
            }
            NodeEvent::Session {
                id,
                msg: Session::Arrangement { version, places },
            } => {
                let _ = self.out.send(KvmEvent::PeerArrangement {
                    id,
                    version,
                    places,
                });
                Vec::new()
            }
            NodeEvent::Session {
                id,
                msg:
                    Session::Enter { .. }
                    | Session::Jump { .. }
                    | Session::EnterView { .. }
                    | Session::EnterWindowView { .. },
            } if !self.can_inject.load(Ordering::SeqCst)
                || blocks_control(platform::input_obstacle()) =>
            {
                // Accepting would make that computer's pointer vanish into one
                // that can't show or act on anything.
                let _ = self.out.send(KvmEvent::Log(
                    "control refused: this computer can't take input right now".into(),
                ));
                self.node.send(
                    &id,
                    Session::Refused {
                        reason: Refusal::NotReady,
                    },
                );
                Vec::new()
            }
            NodeEvent::Session { id, msg } if msg.is_view_input() => {
                self.on_view_input(id, &msg);
                Vec::new()
            }
            NodeEvent::Session { id, msg } if msg.is_for_app() => {
                // Watching and prompts for Claude are the app's business, not
                // the keyboard and mouse's.
                let _ = self
                    .out
                    .send(KvmEvent::Node(NodeEvent::Session { id, msg }));
                Vec::new()
            }
            NodeEvent::Session { id, msg } => {
                if matches!(msg, Session::Key { pressed: true, .. }) {
                    self.key_counts.arrived += 1;
                }
                self.engine.on_session(id, msg)
            }
            NodeEvent::Motion { id, motion, course } => {
                if self.engine.mode() == Mode::Receiving(id) {
                    // A still wake-up, sent while that computer's pointer only
                    // nears an edge, says nothing about it being in control.
                    if course.is_some() || motion.seq != 0 {
                        self.heard_controller = Some(Instant::now());
                        self.stray = None;
                    }
                } else if course.is_some() && self.stray_input_from(id) {
                    return self.engine.not_controlled_by(id);
                } else if course.is_none() && self.engine.mode() == Mode::Local {
                    // A pointer is nearing this computer from that one. After a
                    // long rest the system has put the input thread's memory
                    // away, and the first movement would wait for it.
                    let _ = self.inject.send(Inject::Warm);
                }
                self.note_motion_gap();
                self.engine.on_motion_along(id, motion, course)
            }
            NodeEvent::Connected { id, device, addr } => {
                self.engine.peer_connected(id, self.peer_info(&id, &device));
                self.send_latest_copy(id);
                self.engine
                    .set_jump_order(self.node.peers().iter().map(|p| p.id).collect());
                let _ = self
                    .out
                    .send(KvmEvent::Node(NodeEvent::Connected { id, device, addr }));
                Vec::new()
            }
            NodeEvent::Disconnected { id, name, reason } => {
                let os = self.engine.os();
                inject_all(&self.inject, self.view_inputs.release_peer(os, id));
                let actions = self.engine.peer_disconnected(id);
                let _ = self
                    .out
                    .send(KvmEvent::Node(NodeEvent::Disconnected { id, name, reason }));
                actions
            }
            other => {
                let _ = self.out.send(KvmEvent::Node(other));
                Vec::new()
            }
        }
    }

    fn on_command(&mut self, command: Command) -> Vec<Action> {
        match command {
            Command::RequestStatus(id) => {
                self.node.send(&id, Session::StatusRequest);
            }
            Command::Status(reply) => {
                let _ = reply.send(KvmStatus {
                    mode: self.engine.mode(),
                    local: self.engine.status(),
                    motions_sent: self.engine.motions_sent(),
                    device_events: self.device_events.load(Ordering::Relaxed),
                });
            }
            Command::SetReach(reach) => self.engine.set_reach(reach),
            Command::SetInches(inches) => {
                if self.inches != inches {
                    self.inches = inches;
                    self.use_screens();
                }
            }
            Command::SetLayout(layout) => {
                self.edges = layout.keys().copied().collect();
                if !matches!(self.engine.mode(), Mode::Receiving(_)) {
                    self.capture.set_edges(&self.edges);
                }
                self.engine.set_layout(layout);
            }
            Command::SetPaused(paused) => {
                if paused {
                    let os = self.engine.os();
                    inject_all(&self.inject, self.view_inputs.release_all(os));
                }
                return self.engine.set_paused(paused);
            }
            Command::SetMayControl(id, on) => {
                if !on {
                    let os = self.engine.os();
                    inject_all(&self.inject, self.view_inputs.release_peer(os, id));
                }
                return self.engine.set_may_control(id, on);
            }
            Command::SetClipboard { enabled, max_bytes } => {
                self.clip_enabled = enabled;
                self.clip_max_bytes = max_bytes;
            }
            Command::SetSwapCtrlCmd(on) => {
                self.swap_ctrl_cmd = on;
                self.engine.set_swap_ctrl_meta(on);
            }
            Command::SetPointerSpeed(speed) => {
                self.pointer_speed = speed;
                self.engine.set_pointer_speed(speed);
            }
            Command::SetEdgeDelay(delay) => {
                self.engine
                    .set_edge_delay(delay, platform::reports_only_edge_arrivals());
            }
            Command::SetReverseScroll(on) => self.engine.set_reverse_scroll(on),
            Command::TakeBack => return self.engine.take_back(),
            Command::SetViews(views) => return self.engine.set_views(views),
            Command::SetWindowFrame(frame) => self.engine.set_window_frame(frame),
            Command::SetWatched(watched) => {
                let os = self.engine.os();
                inject_all(&self.inject, self.view_inputs.set_watched(os, &watched));
            }
            Command::RequestClipboardStatus(id) => {
                self.node.send(&id, Session::ClipboardStatusRequest);
            }
            Command::Stop => {}
        }
        Vec::new()
    }

    /// A copy made here goes straight to every connected peer allowed to get
    /// it. Compressing and sending happen off to the side, never in the way
    /// of keyboard and mouse handling.
    fn on_clipboard_change(&self, change: ClipboardChange) {
        let content = match change {
            ClipboardChange::Content(content) => content,
            ClipboardChange::Secret => {
                let _ = self
                    .out
                    .send(KvmEvent::Log("copy marked secret, not sent".into()));
                return;
            }
            ClipboardChange::Unreadable => {
                let _ = self.out.send(KvmEvent::Log(
                    "copy is not text or an image, not sent".into(),
                ));
                return;
            }
            ClipboardChange::WriteFailed(error) => {
                let _ = self.out.send(KvmEvent::Info(format!(
                    "A copy from another computer could not be put on the clipboard: {error}"
                )));
                return;
            }
        };
        if !self.clip_enabled {
            return;
        }
        let kind = content.kind();
        let node = self.node.clone();
        let out = self.out.clone();
        let max_bytes = self.clip_max_bytes;
        let seq = self.clip_seq.fetch_add(1, Ordering::Relaxed);
        let latest = Arc::clone(&self.clip_latest);
        tokio::task::spawn_blocking(move || {
            // Packing a big image is slow work that must not compete with the
            // pointer.
            platform::deprioritize_this_thread();
            let Some(data) = clipboard_sync::encode(&content) else {
                let _ = out.send(KvmEvent::Log(format!("copy could not be encoded: {kind}")));
                return;
            };
            if data.len() > max_bytes {
                let _ = out.send(KvmEvent::Info(format!(
                    "Copied item not synced: it is {} MB and the limit is {} MB.",
                    data.len().div_ceil(1024 * 1024),
                    max_bytes / (1024 * 1024)
                )));
                return;
            }
            let framed = clipboard_sync::frame(seq, &data);
            let connected = node.connections();
            let mut sent_to = HashSet::new();
            for peer in node.peers() {
                if peer.permissions.clipboard_send && connected.iter().any(|c| c.id == peer.id) {
                    node.send_clipboard(&peer.id, framed.clone());
                    sent_to.insert(peer.id);
                }
            }
            let _ = out.send(KvmEvent::Log(format!(
                "copy sent to {} computer(s): {kind}, {} KB",
                sent_to.len(),
                data.len() / 1024
            )));
            *latest.lock().unwrap_or_else(PoisonError::into_inner) = Some(LatestCopy {
                framed,
                at: Instant::now(),
                sent_to,
            });
        });
    }

    /// A computer that wasn't connected for the newest copy gets it now, if that
    /// was recent. One that already had it may have copied something newer since.
    fn send_latest_copy(&self, id: DeviceId) {
        if !self.clip_enabled {
            return;
        }
        let allowed = self
            .node
            .peers()
            .iter()
            .find(|p| p.id == id)
            .is_some_and(|p| p.permissions.clipboard_send);
        let mut latest = self
            .clip_latest
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        if let Some(copy) = latest.as_mut()
            && allowed
            && copy.at.elapsed() < LATEST_COPY_LASTS
            && copy.sent_to.insert(id)
        {
            self.node.send_clipboard(&id, copy.framed.clone());
        }
    }

    fn on_clipboard_received(&self, id: DeviceId, data: Vec<u8>) {
        let allowed = self
            .node
            .peers()
            .iter()
            .find(|p| p.id == id)
            .is_some_and(|p| p.permissions.clipboard_receive);
        if !self.clip_enabled || !allowed {
            return;
        }
        let received = self.received_tx.clone();
        let out = self.out.clone();
        let seen = Arc::clone(&self.clip_seen);
        tokio::task::spawn_blocking(move || {
            platform::deprioritize_this_thread();
            let Some((seq, body)) = clipboard_sync::unframe(&data) else {
                return;
            };
            let log = if let Some(content) = clipboard_sync::decode(body) {
                // Decided after decoding, as a big item can take a while, and a
                // newer one may have overtaken it by then.
                let mut seen = seen.lock().unwrap_or_else(PoisonError::into_inner);
                if seen.get(&id).is_some_and(|newest| *newest > seq) {
                    format!("older copy dropped: {}", content.kind())
                } else {
                    seen.insert(id, seq);
                    let log = format!("copy received: {}", content.kind());
                    let _ = received.send(content);
                    log
                }
            } else {
                format!(
                    "copy received but could not be decoded: {} KB",
                    data.len() / 1024
                )
            };
            let _ = out.send(KvmEvent::Log(log));
        });
    }

    /// Sends movement with the course so far, so the other computer can make up
    /// for any movement the network loses.
    fn send_motion(&self, id: DeviceId, motion: Motion) {
        self.node.send_motion(&id, motion, self.engine.course(id));
    }

    /// A heartbeat comes from the computer in control every few hundredths of a
    /// second, even with its mouse still. Nothing for `SILENCE` means it's gone.
    fn controller_went_quiet(&self) -> bool {
        matches!(self.engine.mode(), Mode::Receiving(_))
            && self
                .heard_controller
                .is_some_and(|at| at.elapsed() >= SILENCE)
    }

    /// The computer being controlled answers every heartbeat sent to it. If no
    /// packet at all has come back for `SILENCE`, it can't be reached. Until it
    /// accepts control, `ANSWER_WAIT` covers this instead.
    fn target_went_quiet(&mut self) -> bool {
        let Mode::Sending(peer) = self.engine.mode() else {
            self.target_packets = None;
            return false;
        };
        let Some(count) = self.node.packets_from(&peer) else {
            return false;
        };
        let now = Instant::now();
        match self.target_packets {
            Some((id, seen, since)) if id == peer && seen == count => {
                !self.engine.awaiting_answer() && now - since >= SILENCE
            }
            _ => {
                self.target_packets = Some((peer, count, now));
                false
            }
        }
    }

    /// Movement that says how far the pointer has gone only comes from a
    /// computer that believes it is in control here. If that goes on while it
    /// isn't, the two disagree, and it has to be told or its pointer stays
    /// hidden and its input goes nowhere. Returns true when it's time to tell it.
    fn stray_input_from(&mut self, id: DeviceId) -> bool {
        let now = Instant::now();
        let (since, told) = match self.stray {
            Some((from, since, last, told))
                if from == id && now.duration_since(last) < STRAY_INPUT_GAP =>
            {
                (since, told)
            }
            _ => (now, None),
        };
        let due = now.duration_since(since) >= STRAY_INPUT_FOR
            && told.is_none_or(|at| now.duration_since(at) >= STRAY_INPUT_FOR);
        self.stray = Some((id, since, now, if due { Some(now) } else { told }));
        due
    }

    /// Looks at what stands in the way of sharing right now, and puts right
    /// what it would leave wrong.
    fn on_obstacle_check(&mut self, obstacle: Option<Obstacle>) -> Vec<Action> {
        let mode = self.engine.mode();
        let blocked = blocks_control(obstacle) || !self.can_inject.load(Ordering::SeqCst);
        let was_blocked = std::mem::replace(&mut self.was_blocked, blocked);
        let mut actions = Vec::new();
        if obstacle == Some(Obstacle::SecureScreen) {
            // Keys let go on a screen like this are never reported, so they would
            // count as held from here on and be pressed on the next computer the
            // pointer goes to.
            self.engine.forget_local_input();
            self.capture.forget_held();
            // Input can't cross it either way, and someone has to be able to
            // answer it.
            actions = self.engine.give_up_control();
        } else if blocked && matches!(mode, Mode::Receiving(_)) {
            actions = self.engine.cannot_be_controlled();
        } else if was_blocked && !blocked && !matches!(mode, Mode::Receiving(_)) {
            // A release that couldn't be sent while it was blocked goes now.
            let _ = self.inject.send(Inject::ReleaseAll);
        }
        if blocked && self.view_inputs.holds_anything() {
            // Watch windows stop driving this computer while it can't take input.
            let os = self.engine.os();
            inject_all(&self.inject, self.view_inputs.release_all(os));
        }
        if mode == Mode::Local {
            self.forget_what_is_not_held();
        }
        if matches!(mode, Mode::Sending(_)) && self.capture.input_lost() {
            self.input_lost_checks += 1;
            if self.input_lost_checks >= 2 {
                self.input_lost_checks = 0;
                let _ = self.out.send(KvmEvent::Log(
                    "the desktop took the keyboard and mouse back, so the pointer came home".into(),
                ));
                actions = self.engine.take_back();
            }
        } else {
            self.input_lost_checks = 0;
        }
        actions
    }

    /// Asks the system about keys and buttons that have counted as held for a
    /// while. One it says isn't down had its release missed, behind a lock
    /// screen or a password field for instance, and is forgotten. Left alone, it
    /// would be pressed on every computer the pointer went to.
    fn forget_what_is_not_held(&mut self) {
        let mut missed = 0;
        for (hid, code) in self.engine.local_keys_seen(HELD_CHECK_AFTER) {
            if platform::key_is_down(code) == Some(false) {
                self.engine.forget_local_key(hid);
                missed += 1;
            }
        }
        if self.engine.local_button_seen(HELD_CHECK_AFTER)
            && platform::any_button_down() == Some(false)
        {
            self.engine.forget_local_buttons();
            missed += 1;
        }
        if missed > 0 {
            self.capture.forget_held();
            let _ = self.out.send(KvmEvent::Log(format!(
                "{missed} key or button release(s) never arrived here; no longer counted as held"
            )));
        }
    }

    /// Wakes the computer beyond an edge the pointer is nearing, so its Wi-Fi and
    /// system are ready by the time the pointer gets there. The packet is a still
    /// heartbeat, which a computer not under control ignores.
    fn wake_what_is_ahead(&mut self) {
        let Some(peer) = self.engine.approaching() else {
            return;
        };
        if self.last_wake.is_some_and(|at| at.elapsed() < WAKE_EVERY) {
            return;
        }
        self.last_wake = Some(Instant::now());
        let still = Motion {
            seq: 0,
            dx: 0.0,
            dy: 0.0,
        };
        self.node.send_motion(&peer, still, None);
    }

    /// While forwarding, data arrives at least every heartbeat, so a long gap
    /// here means the network stalled.
    fn note_motion_gap(&mut self) {
        let now = Instant::now();
        let earlier = self.last_motion_in.replace(now);
        if !matches!(self.engine.mode(), Mode::Receiving(_)) {
            return;
        }
        if let Some(gap) = earlier.map(|e| now - e)
            && gap >= NETWORK_STALL
        {
            let _ = self.out.send(KvmEvent::Log(format!(
                "network stall: no pointer data for {} ms{}",
                gap.as_millis(),
                self.why_it_stalled(now)
            )));
        }
    }

    /// Notes a heartbeat tick. They come every 20 ms whatever the network does,
    /// so one that comes late means this computer itself was held up.
    fn note_beat(&mut self) {
        let now = Instant::now();
        let gap = now.duration_since(self.last_beat);
        self.last_beat = now;
        if gap >= HELD_UP {
            self.held_up = Some((now, gap));
        }
    }

    /// What can be told about a stall from here: whether this computer was held
    /// up itself, whether it is short of memory, and how the link is doing.
    /// A stall with none of these is the network or the other computer.
    fn why_it_stalled(&self, now: Instant) -> String {
        let mut found = Vec::new();
        // The late tick may not have had its turn yet, so both are looked at.
        let waiting = now.duration_since(self.last_beat);
        let late = self
            .held_up
            .filter(|(at, _)| now.duration_since(*at) < HELD_UP)
            .map_or(waiting, |(_, gap)| gap.max(waiting));
        if late >= HELD_UP {
            found.push(format!(
                "this computer was held up for {} ms itself",
                late.as_millis()
            ));
        }
        if let Some(level) = platform::memory_pressure() {
            found.push(format!("memory is {level}"));
        }
        if let Mode::Receiving(peer) = self.engine.mode()
            && let Some((round_trip, lost)) = self.node.link_quality(&peer)
        {
            found.push(format!(
                "round trip {} ms, {lost} packets lost so far",
                round_trip.as_millis()
            ));
        }
        if found.is_empty() {
            String::new()
        } else {
            format!(" ({})", found.join("; "))
        }
    }

    /// Input from the Watch window of a computer watching this one. It goes by
    /// the same rules as being controlled: sharing on, that computer allowed to
    /// control this one, and nothing here stopping input.
    fn on_view_input(&mut self, id: DeviceId, msg: &Session) {
        let ctx = ViewInputContext {
            os: self.engine.os(),
            screens: self.engine.screens(),
            allowed: self.engine.may_be_driven_by(id)
                && self.can_inject.load(Ordering::SeqCst)
                && !self.was_blocked,
            window_frame: self.engine.window_frame(),
        };
        let injects = self.view_inputs.on_session(id, msg, &ctx);
        inject_all(&self.inject, injects);
    }

    fn peer_info(&self, id: &DeviceId, device: &DeviceInfo) -> PeerInfo {
        let may_control = self
            .node
            .peers()
            .iter()
            .find(|p| p.id == *id)
            .is_some_and(|p| p.permissions.control);
        PeerInfo {
            os: Os::from_name(&device.os),
            swap_ctrl_meta: self.swap_ctrl_cmd,
            speed: self.pointer_speed,
            may_control,
        }
    }

    fn apply(&mut self, action: Action) {
        match action {
            Action::Send(id, msg) => {
                let key = matches!(msg, Session::Key { pressed: true, .. });
                if self.node.send(&id, msg) && key {
                    self.key_counts.sent += 1;
                } else if key {
                    self.key_counts.unsent += 1;
                }
            }
            Action::Motion(id, motion) => self.send_motion(id, motion),
            Action::Inject(command) => {
                if matches!(command, Inject::Key(_, true)) {
                    self.key_counts.typed += 1;
                }
                let _ = self.inject.send(command);
            }
            Action::Block(on) => {
                self.capture.set_swallow(on);
            }
            Action::LandAt(x, y) => self.capture.land_at(x, y),
            Action::HidePointer(on) => self.capture.set_pointer_hidden(on),
            Action::ModeChanged(mode) => {
                if let Some(line) = std::mem::take(&mut self.key_counts).line() {
                    let _ = self.out.send(KvmEvent::Log(line));
                }
                // Time spent not being controlled is not a network stall.
                self.last_motion_in = None;
                self.heard_controller = matches!(mode, Mode::Receiving(_)).then(Instant::now);
                self.target_packets = None;
                // While another computer drives this one, nothing here should
                // trigger input capture, least of all that computer's movement.
                if matches!(mode, Mode::Receiving(_)) {
                    self.capture.set_edges(&[]);
                } else {
                    self.capture.set_edges(&self.edges);
                }
                let _ = self.out.send(KvmEvent::Mode(mode));
            }
            Action::PeerStatus(id, status) => {
                let _ = self.out.send(KvmEvent::PeerStatus(id, status));
            }
            Action::Info(text) => {
                let _ = self.out.send(KvmEvent::Info(text));
            }
            Action::Log(text) => {
                let _ = self.out.send(KvmEvent::Log(text));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ScrollSmoother;

    #[test]
    fn a_notch_is_spread_over_steps_and_nothing_is_lost() {
        let mut scroll = ScrollSmoother::default();
        scroll.add(0.0, 1.0);
        let mut total = 0.0;
        let mut steps = 0;
        while scroll.active() {
            let (dx, dy) = scroll.step();
            assert_eq!(dx, 0.0);
            assert!(dy > 0.0 && dy < 0.5, "a small step, got {dy}");
            total += dy;
            steps += 1;
            assert!(steps < 30, "it finishes");
        }
        assert!(steps >= 5, "more than one jump, got {steps} steps");
        assert!((total - 1.0).abs() < 1e-9, "total {total}");
    }

    #[test]
    fn turning_the_wheel_back_drops_what_was_left() {
        let mut scroll = ScrollSmoother::default();
        scroll.add(0.0, 1.0);
        scroll.step();
        scroll.add(0.0, -1.0);
        let (_, dy) = scroll.step();
        assert!(dy < 0.0, "goes the new way at once, got {dy}");
    }

    #[test]
    fn notches_in_a_row_add_up() {
        let mut scroll = ScrollSmoother::default();
        scroll.add(0.0, 1.0);
        scroll.step();
        scroll.add(0.0, 1.0);
        let mut total = 0.35;
        while scroll.active() {
            total += scroll.step().1;
        }
        assert!((total - 2.0).abs() < 1e-9, "total {total}");
    }
}

/// Key presses during one spell of control. When typing goes missing, the log
/// then shows on which side: not sent, sent but not arriving, or arriving but
/// not typed.
#[derive(Default)]
struct KeyCounts {
    sent: u32,
    unsent: u32,
    arrived: u32,
    typed: u32,
}

impl KeyCounts {
    fn line(&self) -> Option<String> {
        let mut parts = Vec::new();
        if self.sent > 0 || self.unsent > 0 {
            parts.push(format!("{} sent", self.sent));
        }
        if self.unsent > 0 {
            parts.push(format!("{} not sent (not connected)", self.unsent));
        }
        if self.arrived > 0 || self.typed > 0 {
            parts.push(format!(
                "{} came in, {} typed here",
                self.arrived, self.typed
            ));
        }
        (!parts.is_empty()).then(|| format!("key presses: {}", parts.join(", ")))
    }
}

#[cfg(test)]
mod key_count_tests {
    use super::KeyCounts;

    #[test]
    fn says_where_key_presses_went() {
        assert_eq!(KeyCounts::default().line(), None);
        let sending = KeyCounts {
            sent: 12,
            ..KeyCounts::default()
        };
        assert_eq!(sending.line().as_deref(), Some("key presses: 12 sent"));
        let receiving = KeyCounts {
            arrived: 5,
            typed: 3,
            ..KeyCounts::default()
        };
        assert_eq!(
            receiving.line().as_deref(),
            Some("key presses: 5 came in, 3 typed here")
        );
    }
}
