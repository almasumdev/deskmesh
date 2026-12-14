//! Wayland sessions, through the desktop's portals. Two sessions do the work:
//!
//! - Input capture: the desktop hands over the keyboard and mouse when the
//!   pointer reaches an agreed barrier at a screen edge, and takes them back
//!   when told to. Until then, this program sees no input at all.
//! - Remote desktop: sends input, after the desktop has asked the user once.
//!
//! The input itself travels over a libei connection that each portal provides.
//!
//! Because of this, a Linux computer on Wayland can't take control back when
//! its own mouse moves, and the jump shortcuts can only start from another
//! computer that is already being controlled.
//!
//! The two sessions can get in each other's way: a barrier stops sent input as
//! it would a real mouse, and hands it to capture. So capture is off while
//! another computer is in control, and input is only sent once capture has
//! finished what it was told to do.

use std::collections::HashMap;
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc as std_mpsc;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::{Duration, Instant};

use ashpd::desktop::PersistMode;
use ashpd::desktop::global_shortcuts::{GlobalShortcuts, NewShortcut};
use ashpd::desktop::input_capture::{
    Barrier, BarrierID, Capabilities, InputCapture, ReleaseOptions, Zones,
};
use ashpd::desktop::remote_desktop::{DeviceType, RemoteDesktop, SelectDevicesOptions};
use deskmesh_proto::Edge;
use futures_util::StreamExt;
use reis::ei;
use reis::event::{DeviceCapability, EiEvent};
use tokio::sync::mpsc;

use crate::{MouseButton, Origin, PlatformError, RawEvent, Result, ScreenInfo};

/// Input codes on the wire to libei are Linux input event codes; everywhere else
/// DeskMesh uses X11 keycodes, which are these plus 8.
const X11_KEYCODE_OFFSET: u32 = 8;

/// How long a pointer may wait at a barrier for DeskMesh to decide. No computer
/// on that side means it should carry on as if nothing happened.
const DECIDE_WITHIN: Duration = Duration::from_millis(300);

/// How long sending input waits for capture to get out of the way.
const CAPTURE_SETTLES_WITHIN: Duration = Duration::from_millis(300);

/// How long a key has to be held before it repeats, and how often it does then.
/// While forwarding, nothing else on this desktop repeats it.
const REPEAT_AFTER: Duration = Duration::from_millis(500);
const REPEAT_EVERY: Duration = Duration::from_millis(33);

/// The X11 key codes used to report a jump shortcut to the rest of DeskMesh.
const CTRL_KEY: u32 = 37;
const ALT_KEY: u32 = 64;
const SHIFT_KEY: u32 = 50;
const DIGIT_ONE_KEY: u32 = 10;
/// Jump shortcuts run from 1 (this computer) to 9.
const JUMP_SHORTCUTS: u32 = 9;

/// How long to wait before starting a lost session again, doubling each time.
/// The desktop ends both sessions when the screen locks and refuses new ones
/// until it's unlocked, so the longest wait is also how long this computer
/// stays out of reach after unlocking.
const RESTART_AFTER: Duration = Duration::from_secs(1);
const RESTART_AT_MOST: Duration = Duration::from_secs(4);

/// How long a desktop that didn't offer what's needed is taken at its word.
const ASK_AGAIN_AFTER: Duration = Duration::from_secs(10);

/// A "no" that comes back faster than this wasn't a person answering a dialog.
/// It was the desktop itself, as when the screen is locked, and asking again
/// later is right.
const NO_PERSON_ANSWERS_WITHIN: Duration = Duration::from_millis(700);

/// Without exact placing, the pointer is found by pushing it into a corner.
/// That waits until the desktop has had this long to offer exact placing,
/// because its devices arrive one by one.
const PLACING_SETTLES_WITHIN: Duration = Duration::from_millis(500);

/// One scroll notch in libei's units.
const DISCRETE_PER_NOTCH: f64 = 120.0;
/// How many pixels of smooth scrolling count as one notch.
const PIXELS_PER_NOTCH: f64 = 15.0;

const BTN_LEFT: u32 = 0x110;
const BTN_RIGHT: u32 = 0x111;
const BTN_MIDDLE: u32 = 0x112;
const BTN_SIDE: u32 = 0x113;
const BTN_EXTRA: u32 = 0x114;

fn os(message: impl std::fmt::Display) -> PlatformError {
    PlatformError::Os(message.to_string())
}

/// The portals' async runtime. Started once and kept, because the sessions end
/// when it does.
fn runtime() -> Result<&'static tokio::runtime::Runtime> {
    static RUNTIME: OnceLock<Option<tokio::runtime::Runtime>> = OnceLock::new();
    RUNTIME
        .get_or_init(|| {
            tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .thread_name("deskmesh-wayland")
                .build()
                .ok()
        })
        .as_ref()
        .ok_or_else(|| os("could not start the Wayland thread"))
}

/// The desktop refused, and asking again without being told to would mean a new
/// dialog every few seconds.
static REFUSED: AtomicBool = AtomicBool::new(false);

pub fn refused() -> bool {
    REFUSED.load(Ordering::SeqCst)
}

/// Remembers if an answer from a portal was the user saying no. `asked` is when
/// the question was put.
fn os_or_refusal(error: ashpd::Error, asked: Instant) -> PlatformError {
    if matches!(
        error,
        ashpd::Error::Response(ashpd::desktop::ResponseError::Cancelled)
    ) && asked.elapsed() >= NO_PERSON_ANSWERS_WITHIN
    {
        REFUSED.store(true, Ordering::SeqCst);
    }
    os(error)
}

/// Tells the desktop which app this is, so its dialogs and its memory of what was
/// allowed go with DeskMesh, and not with the terminal that started it. The name
/// matches the installed desktop file. This has to come before other portal use.
fn say_who_this_is() {
    static DONE: OnceLock<()> = OnceLock::new();
    DONE.get_or_init(|| {
        let _ = wait_for(Duration::from_secs(2), async {
            let id = ashpd::AppID::try_from("app.deskmesh.DeskMesh").map_err(os)?;
            ashpd::register_host_app(id).await.map_err(os)
        });
    });
}

/// Runs portal work and waits for the answer, from any thread.
fn wait_for<T: Send + 'static>(
    timeout: Duration,
    work: impl Future<Output = Result<T>> + Send + 'static,
) -> Result<T> {
    let (reply, answer) = std_mpsc::channel();
    runtime()?.spawn(async move {
        let _ = reply.send(work.await);
    });
    answer
        .recv_timeout(timeout)
        .map_err(|_| os("the desktop's portal didn't answer"))?
}

/// The input connection can't move between threads, so each one gets a thread.
fn on_own_thread<F>(name: &str, work: impl FnOnce() -> F + Send + 'static) -> Result<()>
where
    F: Future<Output = ()>,
{
    std::thread::Builder::new()
        .name(name.to_string())
        .spawn(move || {
            let Ok(runtime) = tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
            else {
                return;
            };
            runtime.block_on(work());
        })
        .map(|_| ())
        .map_err(|e| os(format!("could not start a Wayland thread: {e}")))
}

/// Whether the desktop offers what's needed. A yes stands. A no is only kept
/// for a while: started at login, DeskMesh can be asking before the desktop's
/// portals are up.
pub fn available() -> bool {
    static KNOWN: Mutex<Option<(bool, Instant)>> = Mutex::new(None);
    let mut known = lock(&KNOWN);
    if let Some((available, at)) = *known
        && (available || at.elapsed() < ASK_AGAIN_AFTER)
    {
        return available;
    }
    say_who_this_is();
    let available = wait_for(Duration::from_secs(5), async {
        InputCapture::new().await.map_err(os)?;
        RemoteDesktop::new().await.map_err(os)?;
        Ok(())
    })
    .is_ok();
    *known = Some((available, Instant::now()));
    available
}

fn region_screens(zones: &Zones) -> Vec<ScreenInfo> {
    zones
        .regions()
        .iter()
        .enumerate()
        .map(|(index, region)| ScreenInfo {
            id: index as u32,
            x: f64::from(region.x_offset()),
            y: f64::from(region.y_offset()),
            width: f64::from(region.width()),
            height: f64::from(region.height()),
            scale: 1.0,
            primary: index == 0,
            // The desktop doesn't say.
            width_mm: None,
        })
        .collect()
}

/// The screens as the desktop last described them. The capture session keeps
/// this up to date as monitors come and go, and asking the desktop afresh would
/// mean a new session each time.
fn known_screens() -> &'static Mutex<Option<Vec<ScreenInfo>>> {
    static KNOWN: Mutex<Option<Vec<ScreenInfo>>> = Mutex::new(None);
    &KNOWN
}

/// Notes the screens in the desktop's latest description.
fn remember_screens(zones: &Zones) {
    let screens = region_screens(zones);
    if !screens.is_empty() {
        *lock(known_screens()) = Some(screens);
    }
}

/// Asks the running capture session's desktop for the screens and notes them.
async fn note_screens(portal: &InputCapture, session: &ashpd::desktop::Session<InputCapture>) {
    if let Ok(request) = portal.zones(session, Default::default()).await
        && let Ok(zones) = request.response()
    {
        remember_screens(&zones);
    }
}

pub fn screens() -> Result<Vec<ScreenInfo>> {
    if let Some(screens) = lock(known_screens()).clone() {
        return Ok(screens);
    }
    say_who_this_is();
    let screens = wait_for(Duration::from_secs(5), async {
        let portal = InputCapture::new().await.map_err(os)?;
        let (session, _) = portal
            .create_session(None, capture_session_options())
            .await
            .map_err(os)?;
        let zones = portal
            .zones(&session, Default::default())
            .await
            .map_err(os)?
            .response()
            .map_err(os)?;
        let _ = session.close().await;
        Ok(region_screens(&zones))
    })?;
    if !screens.is_empty() {
        *lock(known_screens()) = Some(screens.clone());
    }
    Ok(screens)
}

fn capture_session_options() -> ashpd::desktop::input_capture::CreateSessionOptions {
    ashpd::desktop::input_capture::CreateSessionOptions::default()
        .set_capabilities(Capabilities::Keyboard | Capabilities::Pointer)
}

/// Where the pointer is, as far as DeskMesh knows. Wayland doesn't say.
pub fn pointer_position() -> Result<(f64, f64)> {
    let known = *lock(last_position());
    known.ok_or_else(|| os("Wayland doesn't tell programs where the pointer is"))
}

fn last_position() -> &'static Mutex<Option<(f64, f64)>> {
    static POSITION: Mutex<Option<(f64, f64)>> = Mutex::new(None);
    &POSITION
}

/// Things capture has been told to do and hasn't finished.
static CAPTURE_BUSY: AtomicUsize = AtomicUsize::new(0);
/// Whether barriers are up.
static BARRIERS_UP: AtomicBool = AtomicBool::new(false);
/// Whether a capture session is up and doing what it's told.
static CAPTURE_RUNNING: AtomicBool = AtomicBool::new(false);
/// Whether the desktop has handed this computer's input over right now.
static INPUT_HELD: AtomicBool = AtomicBool::new(false);
/// Whether the desktop is taking input from DeskMesh right now.
static CAN_SEND: AtomicBool = AtomicBool::new(false);

/// Whether input sent now would reach the desktop. Not while the screen is
/// locked, and not for a moment after starting or unlocking.
pub fn can_send_input() -> bool {
    CAN_SEND.load(Ordering::SeqCst)
}

fn sending_since() -> &'static Mutex<Option<Instant>> {
    static SINCE: Mutex<Option<Instant>> = Mutex::new(None);
    &SINCE
}

/// Waits until capture has done what it was told. Gives up after a moment, so
/// trouble with capture can't hold up input for long. With no capture session
/// there is nothing to wait for: it has no barriers up to get in the way.
fn wait_for_capture() {
    let started = Instant::now();
    while CAPTURE_RUNNING.load(Ordering::SeqCst)
        && CAPTURE_BUSY.load(Ordering::SeqCst) > 0
        && started.elapsed() < CAPTURE_SETTLES_WITHIN
    {
        std::thread::sleep(Duration::from_millis(1));
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

// ---------------------------------------------------------------- capture

enum CaptureCommand {
    SetEdges(Vec<Edge>),
    Release,
    /// Forwarding is starting with no barrier reached, after a jump shortcut.
    TakeInput,
    Stop,
}

pub struct Capture {
    commands: mpsc::UnboundedSender<CaptureCommand>,
    swallow: Arc<AtomicBool>,
}

impl Capture {
    pub fn start(mut handler: impl FnMut(RawEvent, Origin) + Send + 'static) -> Result<Self> {
        say_who_this_is();
        let (commands, mut receiver) = mpsc::unbounded_channel();
        let swallow = Arc::new(AtomicBool::new(false));
        let handler_swallow = Arc::clone(&swallow);
        let (jump_tx, mut jumps) = mpsc::unbounded_channel();
        on_own_thread("deskmesh-shortcuts", move || async move {
            if let Err(e) = run_jump_shortcuts(jump_tx).await {
                crate::note(format!(
                    "Jump shortcuts aren't available on this desktop: {e}"
                ));
            }
        })?;
        on_own_thread("deskmesh-capture", move || async move {
            let mut edges = Vec::new();
            let mut wait = RESTART_AFTER;
            loop {
                let started = Instant::now();
                let result = run_capture(
                    &mut receiver,
                    &mut jumps,
                    &mut handler,
                    &handler_swallow,
                    &mut edges,
                )
                .await;
                CAPTURE_RUNNING.store(false, Ordering::SeqCst);
                BARRIERS_UP.store(false, Ordering::SeqCst);
                INPUT_HELD.store(false, Ordering::SeqCst);
                CAPTURE_BUSY.store(0, Ordering::SeqCst);
                let Err(e) = result else { break };
                crate::note(format!("Wayland input capture stopped: {e}"));
                if refused() {
                    break;
                }
                if started.elapsed() > RESTART_AT_MOST {
                    wait = RESTART_AFTER;
                }
                // What it's told meanwhile still counts, above all which edges
                // to watch: the next session starts from those.
                if !idle_until_retry(&mut receiver, &mut edges, wait).await {
                    break;
                }
                wait = (wait * 2).min(RESTART_AT_MOST);
            }
            CAPTURE_BUSY.store(0, Ordering::SeqCst);
        })?;
        Ok(Self { commands, swallow })
    }

    /// The desktop is already holding input back from the moment the pointer
    /// reached a barrier. Turning this off gives it back. Returns false if
    /// there is no session with the desktop to take input through.
    pub fn set_swallow(&self, on: bool) -> bool {
        if on && !CAPTURE_RUNNING.load(Ordering::SeqCst) {
            return false;
        }
        let was = self.swallow.swap(on, Ordering::SeqCst);
        if was && !on {
            self.tell(CaptureCommand::Release);
        } else if !was && on {
            self.tell(CaptureCommand::TakeInput);
        }
        true
    }

    /// Whether input is meant to be coming here for another computer and the
    /// desktop isn't handing it over: it took the keyboard and mouse back, or
    /// its session ended.
    pub fn input_lost(&self) -> bool {
        self.swallow.load(Ordering::SeqCst) && !INPUT_HELD.load(Ordering::SeqCst)
    }

    pub fn set_edges(&self, edges: &[Edge]) {
        // These come from a map, in no set order, and the same edges mustn't look
        // like a change.
        let mut edges = edges.to_vec();
        edges.sort_by_key(|edge| *edge as u8);
        self.tell(CaptureCommand::SetEdges(edges));
    }

    fn tell(&self, command: CaptureCommand) {
        CAPTURE_BUSY.fetch_add(1, Ordering::SeqCst);
        if self.commands.send(command).is_err() {
            CAPTURE_BUSY.fetch_sub(1, Ordering::SeqCst);
        }
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.commands.send(CaptureCommand::Stop);
    }
}

/// Waits out the time before a lost capture session is started again, still
/// taking in what capture is told. Returns false if it was told to stop.
async fn idle_until_retry(
    commands: &mut mpsc::UnboundedReceiver<CaptureCommand>,
    edges: &mut Vec<Edge>,
    wait: Duration,
) -> bool {
    let until = tokio::time::Instant::now() + wait;
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(until) => return true,
            command = commands.recv() => {
                match command {
                    None | Some(CaptureCommand::Stop) => return false,
                    Some(CaptureCommand::SetEdges(new)) => *edges = new,
                    // With no session there is no input to give back or take.
                    Some(CaptureCommand::Release | CaptureCommand::TakeInput) => {}
                }
                capture_finished_one();
            }
        }
    }
}

/// Waits out the time before a lost sending session is started again. What was
/// asked for meanwhile is out of date by then and is dropped. Returns false if
/// it was told to stop.
async fn drop_until_retry(commands: &mut mpsc::UnboundedReceiver<Send_>, wait: Duration) -> bool {
    let until = tokio::time::Instant::now() + wait;
    loop {
        tokio::select! {
            () = tokio::time::sleep_until(until) => return true,
            command = commands.recv() => {
                if matches!(command, None | Some(Send_::Stop)) {
                    return false;
                }
            }
        }
    }
}

/// One thing capture was told is finished. Saturating, since a restart may have
/// reset the count while something was queued.
fn capture_finished_one() {
    let mut busy = CAPTURE_BUSY.load(Ordering::SeqCst);
    while busy > 0 {
        match CAPTURE_BUSY.compare_exchange(busy, busy - 1, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) => return,
            Err(now) => busy = now,
        }
    }
}

/// Runs one capture session. Returns `Ok` only when told to stop: anything else
/// that ends it is an error, and the session can be started again.
async fn run_capture(
    commands: &mut mpsc::UnboundedReceiver<CaptureCommand>,
    jumps: &mut mpsc::UnboundedReceiver<u32>,
    handler: &mut (impl FnMut(RawEvent, Origin) + Send + 'static),
    swallow: &AtomicBool,
    edges: &mut Vec<Edge>,
) -> Result<()> {
    let portal = InputCapture::new().await.map_err(os)?;
    let asked = Instant::now();
    let (session, _) = portal
        .create_session(None, capture_session_options())
        .await
        .map_err(|e| os_or_refusal(e, asked))?;
    let fd = portal
        .connect_to_eis(&session, Default::default())
        .await
        .map_err(os)?;
    let context = ei::Context::new(UnixStream::from(fd)).map_err(os)?;
    let (_connection, mut events) = context
        .handshake_tokio("DeskMesh", ei::handshake::ContextType::Receiver)
        .await
        .map_err(os)?;
    let mut activated = Box::pin(portal.receive_activated().await.map_err(os)?);
    let mut deactivated = Box::pin(portal.receive_deactivated().await.map_err(os)?);
    let mut zones_changed = Box::pin(portal.receive_zones_changed().await.map_err(os)?);
    let mut session_closed = Box::pin(session.receive_closed().await.map_err(os)?);
    note_screens(&portal, &session).await;

    let mut barrier_edges: HashMap<u32, Edge> = HashMap::new();
    let mut enabled = false;
    let mut active: Option<u32> = None;
    let mut holding = false;
    let mut decide_by: Option<tokio::time::Instant> = None;
    let mut bounds = (0.0, 0.0, 0.0, 0.0);
    // Barriers can't move while input is being forwarded, as turning capture off
    // gives input back. So a change waits until then.
    let mut change_waiting = false;
    let mut repeating: Option<(u32, tokio::time::Instant)> = None;

    // Setting up took a moment. What was said meanwhile decides which edges get
    // a barrier: with another computer in control by now there must be none, as
    // a barrier would take the input that computer sends.
    while let Ok(command) = commands.try_recv() {
        match command {
            CaptureCommand::Stop => {
                let _ = session.close().await;
                return Ok(());
            }
            CaptureCommand::SetEdges(new) => *edges = new,
            CaptureCommand::Release | CaptureCommand::TakeInput => {}
        }
        capture_finished_one();
    }
    // Forwarding that was under way when the last session ended can't go on.
    // The rest of DeskMesh notices that input stopped coming and ends it, and
    // the barriers go up then.
    if swallow.load(Ordering::SeqCst) {
        change_waiting = !edges.is_empty();
    } else if !edges.is_empty() {
        place_barriers(
            &portal,
            &session,
            edges,
            &mut enabled,
            &mut barrier_edges,
            &mut bounds,
        )
        .await;
    }
    CAPTURE_RUNNING.store(true, Ordering::SeqCst);

    loop {
        let wait_until = decide_by;
        let next_repeat = repeating.map(|(_, at)| at);
        tokio::select! {
            command = commands.recv() => match command {
                None | Some(CaptureCommand::Stop) => break,
                Some(CaptureCommand::TakeInput) => {
                    if !holding {
                        push_into_barrier(edges, bounds);
                    }
                    capture_finished_one();
                }
                Some(CaptureCommand::Release) => {
                    decide_by = None;
                    repeating = None;
                    if !release(&portal, &session, &mut active, &mut holding).await {
                        // Input that can't be given back stays caught; a new
                        // session hands it back.
                        let _ = session.close().await;
                        return Err(os("the desktop wouldn't take input back"));
                    }
                    if std::mem::take(&mut change_waiting) {
                        place_barriers(
                            &portal, &session, edges, &mut enabled, &mut barrier_edges, &mut bounds,
                        ).await;
                    }
                    capture_finished_one();
                }
                Some(CaptureCommand::SetEdges(new)) => {
                    if new != *edges || enabled == new.is_empty() {
                        *edges = new;
                        if swallow.load(Ordering::SeqCst) {
                            change_waiting = true;
                        } else {
                            active = None;
                            holding = false;
                            INPUT_HELD.store(false, Ordering::SeqCst);
                            place_barriers(
                                &portal, &session, edges, &mut enabled, &mut barrier_edges, &mut bounds,
                            ).await;
                        }
                    }
                    capture_finished_one();
                }
            },
            Some(_) = zones_changed.next() => {
                // A monitor came or went. The rest of DeskMesh picks up the new
                // screens from here.
                note_screens(&portal, &session).await;
                if swallow.load(Ordering::SeqCst) {
                    change_waiting = true;
                } else {
                    active = None;
                    holding = false;
                    INPUT_HELD.store(false, Ordering::SeqCst);
                    place_barriers(
                        &portal, &session, edges, &mut enabled, &mut barrier_edges, &mut bounds,
                    ).await;
                }
            },
            _ = session_closed.next() => {
                return Err(os("the desktop closed the capture session"));
            },
            Some(digit) = jumps.recv() => {
                // The rest of DeskMesh sees this as the keys being pressed.
                for pressed in [true, false] {
                    for code in [CTRL_KEY, ALT_KEY, SHIFT_KEY, digit + DIGIT_ONE_KEY - 1] {
                        handler(RawEvent::Key { code, pressed }, Origin::Device);
                    }
                }
            },
            Some(event) = activated.next() => {
                active = event.activation_id();
                holding = true;
                INPUT_HELD.store(true, Ordering::SeqCst);
                let position = event.cursor_position().unwrap_or((0.0, 0.0));
                let named = event.barrier_id().and_then(|barrier| match barrier {
                    ashpd::desktop::input_capture::ActivatedBarrier::Barrier(id) => {
                        barrier_edges.get(&id.get()).copied()
                    }
                    _ => None,
                });
                // Not every desktop says which barrier it was.
                let edge = named.or_else(|| nearest_edge(position, bounds, edges));
                if let Some(edge) = edge {
                    handler(arrival(edge, position, bounds), Origin::Device);
                }
                decide_by = Some(tokio::time::Instant::now() + DECIDE_WITHIN);
            },
            Some(event) = deactivated.next() => {
                // The desktop took input back by itself, as it does for its own
                // shortcuts and when the screen locks. Not every desktop numbers
                // its activations, and then any deactivation counts.
                let id = event.activation_id();
                if holding && (active.is_none() || id.is_none() || active == id) {
                    repeating = None;
                    active = None;
                    holding = false;
                    INPUT_HELD.store(false, Ordering::SeqCst);
                }
            },
            () = sleep_until_if_any(wait_until) => {
                decide_by = None;
                if !swallow.load(Ordering::SeqCst)
                    && !release(&portal, &session, &mut active, &mut holding).await
                {
                    let _ = session.close().await;
                    return Err(os("the desktop wouldn't take input back"));
                }
            },
            () = sleep_until_if_any(next_repeat) => {
                let held = swallow.load(Ordering::SeqCst) && INPUT_HELD.load(Ordering::SeqCst);
                repeating = repeating.filter(|_| held).map(|(code, _)| {
                    handler(RawEvent::Key { code, pressed: true }, Origin::Device);
                    (code, tokio::time::Instant::now() + REPEAT_EVERY)
                });
            },
            event = events.next() => match event {
                None => return Err(os("the input connection closed")),
                Some(Err(e)) => return Err(os(format!("the input connection failed: {e}"))),
                // Input only arrives here while this computer holds it. Until
                // the decision to forward it is made, it goes nowhere.
                Some(Ok(event)) => {
                    if let Some(raw) = translate(&event, &context)
                        && swallow.load(Ordering::SeqCst)
                    {
                        if let RawEvent::Key { code, pressed } = raw {
                            if pressed {
                                repeating = Some((code, tokio::time::Instant::now() + REPEAT_AFTER));
                            } else if repeating.is_some_and(|(held, _)| held == code) {
                                repeating = None;
                            }
                        }
                        handler(raw, Origin::Device);
                    }
                }
            },
        }
    }
    let _ = session.close().await;
    Ok(())
}

async fn sleep_until_if_any(until: Option<tokio::time::Instant>) {
    match until {
        Some(until) => tokio::time::sleep_until(until).await,
        None => std::future::pending().await,
    }
}

/// Moves the pointer across a barrier, because that's the only way a desktop hands
/// over input. With no barrier there's nothing to do, which DeskMesh checks first.
fn push_into_barrier(edges: &[Edge], (min_x, min_y, max_x, max_y): (f64, f64, f64, f64)) {
    let Some(edge) = edges.first() else {
        return;
    };
    let (mid_x, mid_y) = ((min_x + max_x) / 2.0, (min_y + max_y) / 2.0);
    let (x, y, dx, dy) = match edge {
        Edge::Left => (min_x + 2.0, mid_y, -8.0, 0.0),
        Edge::Right => (max_x - 3.0, mid_y, 8.0, 0.0),
        Edge::Top => (mid_x, min_y + 2.0, 0.0, -8.0),
        Edge::Bottom => (mid_x, max_y - 3.0, 0.0, 8.0),
    };
    if let Some(sender) = &*lock(injector_channel()) {
        let _ = sender.send(Send_::MoveTo(x as f32, y as f32));
        let _ = sender.send(Send_::Motion(dx, dy));
    }
}

fn injector_channel() -> &'static Mutex<Option<mpsc::UnboundedSender<Send_>>> {
    static CHANNEL: Mutex<Option<mpsc::UnboundedSender<Send_>>> = Mutex::new(None);
    &CHANNEL
}

/// Registers the jump shortcuts with the desktop, and passes on which digit was
/// pressed. The desktop asks the user once.
async fn run_jump_shortcuts(jumps: mpsc::UnboundedSender<u32>) -> Result<()> {
    let portal = GlobalShortcuts::new().await.map_err(os)?;
    let session = portal
        .create_session(Default::default())
        .await
        .map_err(os)?;
    let known = portal
        .list_shortcuts(&session, Default::default())
        .await
        .map_err(os)?
        .response()
        .map_err(os)?;
    if known.shortcuts().is_empty() {
        let shortcuts: Vec<NewShortcut> = (1..=JUMP_SHORTCUTS)
            .map(|digit| {
                NewShortcut::new(format!("jump-{digit}"), format!("Jump to computer {digit}"))
                    .preferred_trigger(format!("CTRL+ALT+SHIFT+{digit}").as_str())
            })
            .collect();
        portal
            .bind_shortcuts(&session, &shortcuts, None, Default::default())
            .await
            .map_err(os)?
            .response()
            .map_err(os)?;
    }
    let mut activated = Box::pin(portal.receive_activated().await.map_err(os)?);
    while let Some(event) = activated.next().await {
        if let Some(digit) = event
            .shortcut_id()
            .strip_prefix("jump-")
            .and_then(|digit| digit.parse().ok())
        {
            let _ = jumps.send(digit);
        }
    }
    Ok(())
}

/// Gives input back. Not every desktop provides an activation number.
/// False when the desktop refused, and input may still be caught.
async fn release(
    portal: &InputCapture,
    session: &ashpd::desktop::Session<InputCapture>,
    active: &mut Option<u32>,
    holding: &mut bool,
) -> bool {
    INPUT_HELD.store(false, Ordering::SeqCst);
    if !std::mem::take(holding) {
        return true;
    }
    let mut options = ReleaseOptions::default();
    if let Some(id) = active.take() {
        options = options.set_activation_id(id);
    }
    if let Err(e) = portal.release(session, options).await {
        crate::note(format!("Couldn't give input back to the desktop: {e}"));
        return false;
    }
    true
}

/// Which chosen edge a point is closest to.
fn nearest_edge(
    (x, y): (f32, f32),
    (min_x, min_y, max_x, max_y): (f64, f64, f64, f64),
    edges: &[Edge],
) -> Option<Edge> {
    let (x, y) = (f64::from(x), f64::from(y));
    edges
        .iter()
        .copied()
        .map(|edge| {
            let away = match edge {
                Edge::Left => x - min_x,
                Edge::Right => max_x - x,
                Edge::Top => y - min_y,
                Edge::Bottom => max_y - y,
            };
            (edge, away.abs())
        })
        .min_by(|a, b| a.1.total_cmp(&b.1))
        .map(|(edge, _)| edge)
}

/// Puts a barrier on each chosen edge of the outer screens, and turns capture on
/// if there are any. Trouble here is reported and doesn't end capture, as the
/// next change tries again.
async fn place_barriers(
    portal: &InputCapture,
    session: &ashpd::desktop::Session<InputCapture>,
    edges: &[Edge],
    enabled: &mut bool,
    barrier_edges: &mut HashMap<u32, Edge>,
    bounds: &mut (f64, f64, f64, f64),
) {
    let was_enabled = std::mem::take(enabled);
    barrier_edges.clear();
    BARRIERS_UP.store(false, Ordering::SeqCst);
    // The portal needs capture off to move barriers, and to have no barriers.
    if was_enabled {
        let _ = portal.disable(session, Default::default()).await;
    }
    if edges.is_empty() {
        return;
    }
    match barriers_up(portal, session, edges).await {
        Ok((placed, around)) => {
            *barrier_edges = placed;
            *bounds = around;
            *enabled = true;
            BARRIERS_UP.store(true, Ordering::SeqCst);
        }
        Err(e) => crate::note(format!("Couldn't set up the screen edges: {e}")),
    }
}

async fn barriers_up(
    portal: &InputCapture,
    session: &ashpd::desktop::Session<InputCapture>,
    edges: &[Edge],
) -> Result<(HashMap<u32, Edge>, (f64, f64, f64, f64))> {
    let zones = portal
        .zones(session, Default::default())
        .await
        .map_err(os)?
        .response()
        .map_err(os)?;
    remember_screens(&zones);
    let screens = region_screens(&zones);
    let bounds = screens.iter().fold(
        (f64::MAX, f64::MAX, f64::MIN, f64::MIN),
        |(a, b, c, d), s| {
            (
                a.min(s.x),
                b.min(s.y),
                c.max(s.x + s.width),
                d.max(s.y + s.height),
            )
        },
    );
    let mut barriers = Vec::new();
    let mut barrier_edges = HashMap::new();
    let mut next_id = 1_u32;
    for screen in &screens {
        let (x, y) = (screen.x as i32, screen.y as i32);
        let (w, h) = (screen.width as i32, screen.height as i32);
        for edge in edges {
            let (outer, position) = match edge {
                Edge::Left => (screen.x <= bounds.0, (x, y, x, y + h - 1)),
                Edge::Right => (
                    screen.x + screen.width >= bounds.2,
                    (x + w, y, x + w, y + h - 1),
                ),
                Edge::Top => (screen.y <= bounds.1, (x, y, x + w - 1, y)),
                Edge::Bottom => (
                    screen.y + screen.height >= bounds.3,
                    (x, y + h, x + w - 1, y + h),
                ),
            };
            if !outer {
                continue;
            }
            let Some(id) = BarrierID::new(next_id) else {
                continue;
            };
            barriers.push(Barrier::new(id, position));
            barrier_edges.insert(next_id, *edge);
            next_id += 1;
        }
    }
    let result = portal
        .set_pointer_barriers(session, &barriers, zones.zone_set(), Default::default())
        .await
        .map_err(os)?
        .response()
        .map_err(os)?;
    for failed in result.failed_barriers() {
        barrier_edges.remove(&failed.get());
    }
    portal
        .enable(session, Default::default())
        .await
        .map_err(os)?;
    Ok((barrier_edges, bounds))
}

/// The rest of DeskMesh works out crossings from pointer movement, so reaching a
/// barrier is reported as a push against that edge.
fn arrival(edge: Edge, (x, y): (f32, f32), bounds: (f64, f64, f64, f64)) -> RawEvent {
    let (min_x, min_y, max_x, max_y) = bounds;
    let (x, y) = (f64::from(x), f64::from(y));
    let (x, y, dx, dy) = match edge {
        Edge::Left => (min_x, y, -1.0, 0.0),
        Edge::Right => (max_x, y, 1.0, 0.0),
        Edge::Top => (x, min_y, 0.0, -1.0),
        Edge::Bottom => (x, max_y, 0.0, 1.0),
    };
    RawEvent::Motion { x, y, dx, dy }
}

fn translate(event: &EiEvent, context: &ei::Context) -> Option<RawEvent> {
    match event {
        EiEvent::SeatAdded(added) => {
            added.seat.bind_capabilities(
                DeviceCapability::Pointer
                    | DeviceCapability::Keyboard
                    | DeviceCapability::Button
                    | DeviceCapability::Scroll,
            );
            let _ = context.flush();
            None
        }
        EiEvent::PointerMotion(motion) => Some(RawEvent::Motion {
            x: 0.0,
            y: 0.0,
            dx: f64::from(motion.dx),
            dy: f64::from(motion.dy),
        }),
        EiEvent::Button(button) => {
            let which = match button.button {
                BTN_LEFT => MouseButton::Left,
                BTN_RIGHT => MouseButton::Right,
                BTN_MIDDLE => MouseButton::Middle,
                BTN_SIDE => MouseButton::Back,
                BTN_EXTRA => MouseButton::Forward,
                _ => return None,
            };
            Some(RawEvent::Button {
                button: which,
                pressed: button.state == ei::button::ButtonState::Press,
                clicks: 1,
            })
        }
        EiEvent::KeyboardKey(key) => Some(RawEvent::Key {
            code: key.key + X11_KEYCODE_OFFSET,
            pressed: key.state == ei::keyboard::KeyState::Press,
        }),
        // libei counts downwards and rightwards; DeskMesh counts up and right.
        EiEvent::ScrollDiscrete(scroll) => Some(RawEvent::Scroll {
            dx: f64::from(scroll.discrete_dx) / DISCRETE_PER_NOTCH,
            dy: -f64::from(scroll.discrete_dy) / DISCRETE_PER_NOTCH,
        }),
        EiEvent::ScrollDelta(scroll) => Some(RawEvent::Scroll {
            dx: f64::from(scroll.dx) / PIXELS_PER_NOTCH,
            dy: -f64::from(scroll.dy) / PIXELS_PER_NOTCH,
        }),
        _ => None,
    }
}

// -------------------------------------------------------------- injection

enum Send_ {
    Motion(f32, f32),
    MoveTo(f32, f32),
    Button(u32, bool),
    Scroll(i32, i32),
    Key(u32, bool),
    Stop,
}

pub struct Injector {
    commands: mpsc::UnboundedSender<Send_>,
    /// The desktop can place the pointer exactly, which most do. Otherwise there
    /// is only moving it from where it is: see `move_without_placing`.
    can_place: Arc<AtomicBool>,
    /// Where the pointer is, without exact placing. Wayland never says, so after
    /// a time without control it is unknown.
    position: Option<(f64, f64)>,
    buttons: Vec<u32>,
    keys: Vec<u32>,
    scroll_left_over: (f64, f64),
}

impl Injector {
    pub fn new() -> Result<Self> {
        say_who_this_is();
        let (commands, mut receiver) = mpsc::unbounded_channel();
        *lock(injector_channel()) = Some(commands.clone());
        let can_place = Arc::new(AtomicBool::new(false));
        let found_placing = Arc::clone(&can_place);
        on_own_thread("deskmesh-inject-wayland", move || async move {
            let mut wait = RESTART_AFTER;
            loop {
                let started = Instant::now();
                let result = run_injector(&mut receiver, &found_placing).await;
                found_placing.store(false, Ordering::SeqCst);
                CAN_SEND.store(false, Ordering::SeqCst);
                let Err(e) = result else { break };
                crate::note(format!("Wayland input sending stopped: {e}"));
                if refused() {
                    break;
                }
                if started.elapsed() > RESTART_AT_MOST {
                    wait = RESTART_AFTER;
                }
                if !drop_until_retry(&mut receiver, wait).await {
                    break;
                }
                wait = (wait * 2).min(RESTART_AT_MOST);
            }
        })?;
        Ok(Self {
            commands,
            can_place,
            position: None,
            buttons: Vec::new(),
            keys: Vec::new(),
            scroll_left_over: (0.0, 0.0),
        })
    }

    fn send(&self, command: Send_) -> Result<()> {
        self.commands
            .send(command)
            .map_err(|_| os("the Wayland input connection has stopped"))
    }

    pub fn move_to(&mut self, x: f64, y: f64) -> Result<()> {
        wait_for_capture();
        *lock(last_position()) = Some((x, y));
        if !can_send_input() {
            // Nothing sent now would arrive, so where the pointer is isn't
            // known afterwards either.
            self.position = None;
            return Ok(());
        }
        if self.can_place.load(Ordering::SeqCst) {
            return self.send(Send_::MoveTo(x as f32, y as f32));
        }
        // Exact placing may only not have been offered yet. The corner push
        // would throw the pointer across the screen for nothing.
        let settled =
            lock(sending_since()).is_some_and(|since| since.elapsed() >= PLACING_SETTLES_WITHIN);
        if !settled {
            return Ok(());
        }
        self.move_without_placing(x, y)
    }

    /// Finds where the pointer is by pushing it into a corner, then moves from
    /// there. With barriers up, that push would set them off. That only happens
    /// when the pointer comes home, and there it can stay where it is.
    fn move_without_placing(&mut self, x: f64, y: f64) -> Result<()> {
        if BARRIERS_UP.load(Ordering::SeqCst) {
            self.position = None;
            return Ok(());
        }
        let from = match self.position {
            Some(from) => from,
            None => {
                self.send(Send_::Motion(30_000.0, 30_000.0))?;
                corner()
            }
        };
        self.send(Send_::Motion((x - from.0) as f32, (y - from.1) as f32))?;
        self.position = Some((x, y));
        Ok(())
    }

    pub fn move_by(&mut self, dx: f64, dy: f64) -> Result<()> {
        self.send(Send_::Motion(dx as f32, dy as f32))?;
        if let Some(position) = &mut self.position {
            *position = (position.0 + dx, position.1 + dy);
        }
        *lock(last_position()) = self.position;
        Ok(())
    }

    pub fn button(&mut self, button: MouseButton, pressed: bool) -> Result<()> {
        let code = match button {
            MouseButton::Left => BTN_LEFT,
            MouseButton::Right => BTN_RIGHT,
            MouseButton::Middle => BTN_MIDDLE,
            MouseButton::Back => BTN_SIDE,
            MouseButton::Forward => BTN_EXTRA,
        };
        if pressed {
            self.buttons.push(code);
        } else {
            self.buttons.retain(|held| *held != code);
        }
        self.send(Send_::Button(code, pressed))
    }

    pub fn scroll(&mut self, dx: f64, dy: f64) -> Result<()> {
        // Keeps what rounding leaves over, as a trackpad sends tiny amounts.
        let (mut across, mut down) = self.scroll_left_over;
        across += dx * DISCRETE_PER_NOTCH;
        down -= dy * DISCRETE_PER_NOTCH;
        let (whole_x, whole_y) = (across.trunc(), down.trunc());
        self.scroll_left_over = (across - whole_x, down - whole_y);
        if whole_x != 0.0 || whole_y != 0.0 {
            self.send(Send_::Scroll(whole_x as i32, whole_y as i32))?;
        }
        Ok(())
    }

    pub fn key(&mut self, code: u32, pressed: bool) -> Result<()> {
        let event_code = code
            .checked_sub(X11_KEYCODE_OFFSET)
            .ok_or_else(|| os(format!("invalid key code {code}")))?;
        if pressed {
            // Apps repeat a held key themselves on Wayland.
            if self.keys.contains(&code) {
                return Ok(());
            }
            self.keys.push(code);
        } else {
            self.keys.retain(|held| *held != code);
        }
        self.send(Send_::Key(event_code, pressed))
    }

    /// Releases everything held. Control has ended, so the pointer may be moved
    /// by someone else from here on.
    pub fn release_all(&mut self) {
        for code in std::mem::take(&mut self.keys) {
            let _ = self.send(Send_::Key(code - X11_KEYCODE_OFFSET, false));
        }
        for code in std::mem::take(&mut self.buttons) {
            let _ = self.send(Send_::Button(code, false));
        }
        self.position = None;
        *lock(last_position()) = None;
    }
}

impl Drop for Injector {
    fn drop(&mut self) {
        self.release_all();
        let _ = self.send(Send_::Stop);
    }
}

/// Where the desktop's "remember this" answer is kept, so it asks only once.
fn token_file() -> PathBuf {
    let folder = std::env::var_os("DESKMESH_CONFIG_DIR")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME").map(|d| PathBuf::from(d).join("deskmesh")))
        .or_else(|| std::env::var_os("HOME").map(|d| PathBuf::from(d).join(".config/deskmesh")))
        .unwrap_or_else(|| PathBuf::from("."));
    folder.join(per_identity("wayland-remote-desktop-token"))
}

/// The app the desktop's portal sees this copy as, when that isn't DeskMesh
/// itself, from the systemd unit it runs in: "" for DeskMesh (or when it
/// can't be told), else a short name for that unit. GNOME takes a remembered
/// answer only from the app it was given to, so a copy started from another
/// app's terminal keeps its answer in a file of its own instead of
/// overwriting the app's, and neither asks again every time.
fn portal_identity(cgroup: &str) -> String {
    let unit = cgroup
        .lines()
        .find_map(|line| line.strip_prefix("0::"))
        .and_then(|path| path.rsplit('/').next())
        .unwrap_or("");
    if unit.is_empty() || unit.to_ascii_lowercase().contains("deskmesh") {
        return String::new();
    }
    let unit = unit.trim_end_matches(".scope").trim_end_matches(".service");
    let unit = unit.split('@').next().unwrap_or(unit);
    // Leave out the number or id that changes with every start.
    let name: Vec<&str> = unit
        .split('-')
        .take_while(|part| !part.bytes().any(|b| b.is_ascii_digit()))
        .collect();
    name.join("-")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-'))
        .take(48)
        .collect()
}

/// `name`, or `name-<identity>` for a copy the portal sees as another app.
fn per_identity(name: &str) -> String {
    static IDENTITY: OnceLock<String> = OnceLock::new();
    let identity = IDENTITY.get_or_init(|| {
        portal_identity(&std::fs::read_to_string("/proc/self/cgroup").unwrap_or_default())
    });
    if identity.is_empty() {
        name.to_owned()
    } else {
        format!("{name}-{identity}")
    }
}

/// Runs one session for sending input. Returns `Ok` only when told to stop:
/// anything else that ends it is an error, and it can be started again.
async fn run_injector(
    commands: &mut mpsc::UnboundedReceiver<Send_>,
    can_place: &AtomicBool,
) -> Result<()> {
    let portal = RemoteDesktop::new().await.map_err(os)?;
    let session = portal
        .create_session(Default::default())
        .await
        .map_err(os)?;
    let token = std::fs::read_to_string(token_file()).ok();
    let asked = Instant::now();
    let options = SelectDevicesOptions::default()
        .set_devices(DeviceType::Keyboard | DeviceType::Pointer)
        .set_persist_mode(PersistMode::ExplicitlyRevoked)
        .set_restore_token(token.as_deref());
    portal
        .select_devices(&session, options)
        .await
        .map_err(os)?
        .response()
        .map_err(|e| os_or_refusal(e, asked))?;
    // This is where the desktop asks the user, the first time.
    let started = portal
        .start(&session, None, Default::default())
        .await
        .map_err(os)?
        .response()
        .map_err(|e| os_or_refusal(e, asked))?;
    if let Some(token) = started.restore_token() {
        let file = token_file();
        if let Some(folder) = file.parent() {
            let _ = std::fs::create_dir_all(folder);
        }
        let _ = std::fs::write(file, token);
    }
    let fd = portal
        .connect_to_eis(&session, Default::default())
        .await
        .map_err(os)?;
    let context = ei::Context::new(UnixStream::from(fd)).map_err(os)?;
    let (connection, mut events) = context
        .handshake_tokio("DeskMesh", ei::handshake::ContextType::Sender)
        .await
        .map_err(os)?;
    let mut session_closed = Box::pin(session.receive_closed().await.map_err(os)?);

    let started_at = Instant::now();
    let mut sequence = 0_u32;
    // Every device the desktop offers, and whether it takes input right now.
    let mut devices: Vec<(reis::event::Device, bool)> = Vec::new();
    // Setting up took a moment, and what was asked for meanwhile is out of date.
    while let Ok(command) = commands.try_recv() {
        if matches!(command, Send_::Stop) {
            let _ = session.close().await;
            return Ok(());
        }
    }
    loop {
        tokio::select! {
            _ = session_closed.next() => {
                return Err(os("the desktop closed the session"));
            },
            command = commands.recv() => {
                let Some(command) = command else { break };
                if matches!(command, Send_::Stop) {
                    break;
                }
                let taking = taking_input(&devices);
                if let Some(device) = send_input(&command, &taking) {
                    let time = started_at.elapsed().as_micros() as u64;
                    device.device().frame(connection.serial(), time);
                    let _ = context.flush();
                }
            },
            event = events.next() => match event {
                None => return Err(os("the input connection closed")),
                Some(Err(e)) => return Err(os(format!("the input connection failed: {e}"))),
                Some(Ok(EiEvent::SeatAdded(added))) => {
                    added.seat.bind_capabilities(
                        DeviceCapability::Pointer
                            | DeviceCapability::PointerAbsolute
                            | DeviceCapability::Keyboard
                            | DeviceCapability::Button
                            | DeviceCapability::Scroll,
                    );
                    let _ = context.flush();
                }
                Some(Ok(EiEvent::DeviceAdded(added))) => {
                    devices.push((added.device, false));
                }
                Some(Ok(EiEvent::DeviceRemoved(removed))) => {
                    devices.retain(|(device, _)| *device != removed.device);
                    note_what_can_be_sent(&devices, can_place);
                }
                // The desktop takes input from a device only between these two.
                // It pauses them all when the screen locks.
                Some(Ok(EiEvent::DeviceResumed(resumed))) => {
                    sequence += 1;
                    resumed.device.device().start_emulating(connection.serial(), sequence);
                    let _ = context.flush();
                    for (device, taking) in &mut devices {
                        *taking |= *device == resumed.device;
                    }
                    note_what_can_be_sent(&devices, can_place);
                }
                Some(Ok(EiEvent::DevicePaused(paused))) => {
                    for (device, taking) in &mut devices {
                        *taking &= *device != paused.device;
                    }
                    note_what_can_be_sent(&devices, can_place);
                }
                Some(Ok(_)) => {}
            },
        }
    }
    let _ = session.close().await;
    Ok(())
}

/// The devices the desktop takes input from right now.
fn taking_input(devices: &[(reis::event::Device, bool)]) -> Vec<reis::event::Device> {
    devices
        .iter()
        .filter(|(_, taking)| *taking)
        .map(|(device, _)| device.clone())
        .collect()
}

/// Works out again whether input can be sent, and whether the pointer can be
/// placed exactly, after the devices changed.
fn note_what_can_be_sent(devices: &[(reis::event::Device, bool)], can_place: &AtomicBool) {
    let taking = taking_input(devices);
    let has = |capability| taking.iter().any(|d| d.has_capability(capability));
    let placing = placing_device(&taking).is_some();
    if placing && !can_place.swap(placing, Ordering::SeqCst) {
        crate::note("This desktop lets DeskMesh place the pointer exactly.");
    }
    can_place.store(placing, Ordering::SeqCst);
    let can_send = has(DeviceCapability::Keyboard)
        && has(DeviceCapability::Button)
        && (placing || has(DeviceCapability::Pointer));
    if can_send != CAN_SEND.swap(can_send, Ordering::SeqCst) {
        *lock(sending_since()) = can_send.then(Instant::now);
        crate::note(if can_send {
            "The desktop is taking input from DeskMesh."
        } else {
            "The desktop stopped taking input from DeskMesh, as it does when the screen locks."
        });
    }
}

/// The bottom right of the desktop, where a push far enough down and right ends
/// up. The bottom right, because desktops open things from the top left corner.
fn corner() -> (f64, f64) {
    screens().ok().map_or((0.0, 0.0), |all| {
        all.iter().fold((f64::MIN, f64::MIN), |(a, b), s| {
            (a.max(s.x + s.width - 1.0), b.max(s.y + s.height - 1.0))
        })
    })
}

/// The device that can put the pointer at (x, y). A desktop can offer one
/// device per monitor, so the one covering that spot is used, or else the one
/// that comes nearest.
fn placing_device_for(
    devices: &[reis::event::Device],
    x: f32,
    y: f32,
) -> Option<&reis::event::Device> {
    devices
        .iter()
        .filter(|d| d.has_capability(DeviceCapability::PointerAbsolute) && !d.regions().is_empty())
        .min_by(|a, b| {
            let away = |device: &reis::event::Device| {
                let (nx, ny) = nearest_covered(device, x, y);
                (nx - x).powi(2) + (ny - y).powi(2)
            };
            away(a).total_cmp(&away(b))
        })
}

/// A device that can put the pointer at an exact spot, which needs to come with
/// the areas of the desktop it covers.
fn placing_device(devices: &[reis::event::Device]) -> Option<&reis::event::Device> {
    devices
        .iter()
        .find(|d| d.has_capability(DeviceCapability::PointerAbsolute) && !d.regions().is_empty())
}

/// The spot nearest to (x, y) that the device covers. It ignores anything else.
fn nearest_covered(device: &reis::event::Device, x: f32, y: f32) -> (f32, f32) {
    let spot_in = |region: &reis::event::Region| {
        let (left, top) = (region.x as f32, region.y as f32);
        (
            x.clamp(left, left + region.width.saturating_sub(1) as f32),
            y.clamp(top, top + region.height.saturating_sub(1) as f32),
        )
    };
    device
        .regions()
        .iter()
        .map(spot_in)
        .min_by(|a, b| {
            let away = |spot: &(f32, f32)| (spot.0 - x).powi(2) + (spot.1 - y).powi(2);
            away(a).total_cmp(&away(b))
        })
        .unwrap_or((x, y))
}

/// Sends one thing, and returns the device that sent it.
fn send_input<'a>(
    command: &Send_,
    devices: &'a [reis::event::Device],
) -> Option<&'a reis::event::Device> {
    let with = |capability| devices.iter().find(move |d| d.has_capability(capability));
    match *command {
        Send_::MoveTo(x, y) => {
            let device = placing_device_for(devices, x, y)?;
            let (x, y) = nearest_covered(device, x, y);
            device
                .interface::<ei::PointerAbsolute>()?
                .motion_absolute(x, y);
            Some(device)
        }
        Send_::Motion(dx, dy) => {
            let device = with(DeviceCapability::Pointer)?;
            device.interface::<ei::Pointer>()?.motion_relative(dx, dy);
            Some(device)
        }
        Send_::Button(code, pressed) => {
            let device = with(DeviceCapability::Button)?;
            let state = if pressed {
                ei::button::ButtonState::Press
            } else {
                ei::button::ButtonState::Released
            };
            device.interface::<ei::Button>()?.button(code, state);
            Some(device)
        }
        Send_::Scroll(dx, dy) => {
            let device = with(DeviceCapability::Scroll)?;
            device.interface::<ei::Scroll>()?.scroll_discrete(dx, dy);
            Some(device)
        }
        Send_::Key(code, pressed) => {
            let device = with(DeviceCapability::Keyboard)?;
            let state = if pressed {
                ei::keyboard::KeyState::Press
            } else {
                ei::keyboard::KeyState::Released
            };
            device.interface::<ei::Keyboard>()?.key(code, state);
            Some(device)
        }
        Send_::Stop => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_app_identity_keeps_its_own_remembered_answer() {
        let deskmesh = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-app.deskmesh.DeskMesh-4242.scope\n";
        assert_eq!(portal_identity(deskmesh), "");
        assert_eq!(portal_identity(""), "");
        let code = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/snap.code.code-2f6e81c4-77aa-4b1e.scope\n";
        assert_eq!(portal_identity(code), "snap.code.code");
        let terminal = "0::/user.slice/user-1000.slice/user@1000.service/app.slice/app-gnome-org.gnome.Terminal-9876.scope";
        assert_eq!(portal_identity(terminal), "app-gnome-org.gnome.Terminal");
        // The same app started again gets the same name.
        let again = terminal.replace("9876", "12");
        assert_eq!(portal_identity(&again), portal_identity(terminal));
    }
}
