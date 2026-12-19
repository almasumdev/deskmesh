//! The desktop app. The window and tray icon live on the main thread;
//! networking and sharing run on a background runtime and report through
//! `Shared`, from which the window is refreshed.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::rc::Rc;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use auto_launch::{AutoLaunch, AutoLaunchBuilder};
use deskmesh_core::{Kvm, KvmEvent, Layout, Mode, clipboard_sync};
use deskmesh_net::{DeviceId, Found, NetError, Node, NodeEvent, PairingPrompt, PeerPermissions};
use deskmesh_proto::{DeviceInfo, Edge, WindowInfo};
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use crate::netcmd::{self, Options, Result};
use crate::settings::Settings;
use crate::single_instance;
use crate::tray::{Tray, TrayAction};
use crate::updates;
use crate::watch::Target;

slint::include_modules!();

const MB: usize = 1024 * 1024;
/// How long someone has to cancel a request to connect from another computer.
const ACCEPT_AFTER: Duration = Duration::from_secs(10);
/// The window's size when it opens, as set in the design.
const WINDOW_SIZE: (f32, f32) = (760.0, 540.0);
/// Size of the layout canvas the machine tiles are placed in.
const CANVAS: (f32, f32) = (540.0, 300.0);
/// Layout tiles are drawn at this many canvas units per logical pixel.
const TILE_SCALE: f32 = 0.07;
/// Layout tiles are drawn at this many canvas units per mm of real screen.
const TILE_PER_MM: f32 = 0.3;
/// The size of a computer whose screen size isn't known right now.
const UNKNOWN_TILE: (f32, f32) = (134.0, 75.0);
/// Space between neighbors on the layout canvas.
const LAYOUT_GAP: f32 = 8.0;
/// Height kept along the bottom of the canvas for peers without a place.
const UNPLACED_ROW: f32 = 85.0;
/// How often to look up this computer's address again.
const ADDRESS_LASTS: Duration = Duration::from_secs(30);
/// How long a passing message stays on screen.
const INFO_SHOWN_FOR: Duration = Duration::from_secs(8);
/// Round-trip samples kept per device for the diagnostics graph.
const RTT_SAMPLES: usize = 40;

#[derive(Default)]
struct UiState {
    mode: Option<Mode>,
    notice: Option<String>,
    nearby: HashMap<DeviceId, Found>,
    prompt: Option<PairingPrompt>,
    /// When a request from another computer goes through by itself.
    prompt_deadline: Option<Instant>,
    /// This computer started the pairing in progress.
    pairing_from_here: bool,
    pair: PairView,
    layout: Layout,
    layout_note: String,
    /// How big each computer's desktop really is, this one included.
    desks: HashMap<DeviceId, Desk>,
    sharing: bool,
    rtt: HashMap<DeviceId, VecDeque<f32>>,
    /// Index into `setup_steps()` while the first-run setup is showing.
    setup: Option<usize>,
    /// Name shown for this computer; a changed name is announced after a restart.
    this_name: String,
    start_at_login: bool,
    clipboard_enabled: bool,
    clipboard_max_mb: u32,
    swap_ctrl_cmd: bool,
    pointer_speed_percent: u32,
    edge_delay_ms: u32,
    reverse_scroll: bool,
    /// A passing message and when it appeared.
    info: Option<(String, Instant)>,
    /// A newer version that's available.
    update: Option<updates::Update>,
    update_stage: UpdateStage,
    /// Said later: the bar stays away until the next daily check.
    update_later: bool,
    /// How the last check for updates went.
    update_status: String,
    /// Stops the download or install in progress.
    update_cancel: Option<Arc<updates::Cancel>>,
    check_updates: bool,
    /// Why each computer last went away.
    lost_because: HashMap<DeviceId, String>,
    /// This computer's address, and when it was looked up.
    address: Option<(String, Instant)>,
    /// A request went through by itself, with nobody confirming it.
    accepted_unattended: bool,
    /// Computers connected that way, with clipboard sending held back until
    /// someone here has seen the notice.
    held_back: Vec<DeviceId>,
    /// Start DeskMesh again after quitting (a new name or new permissions
    /// only take effect on a fresh start).
    relaunch: bool,
}

/// How far along installing an update is.
#[derive(Default, Clone, PartialEq)]
enum UpdateStage {
    #[default]
    Idle,
    Downloading {
        got: u64,
    },
    /// Waiting for someone to allow it on this computer.
    Permission,
    Installing,
    /// Finished, with the version that's now running.
    Done(String),
    /// Went wrong, with the version that's still running.
    Failed,
}

#[derive(Default, Clone, PartialEq)]
struct PairView {
    stage: String,
    name: String,
    os: String,
    seconds: i32,
    message: String,
}

struct Shared {
    node: Node,
    kvm: Option<Kvm>,
    state: Mutex<UiState>,
    autostart: Option<AutoLaunch>,
    port: u16,
    /// This computer as announced at startup. Worked out once: the view is
    /// rebuilt every second and must stay cheap.
    info: DeviceInfo,
    log: Mutex<AppLog>,
}

impl Shared {
    fn log(&self) -> MutexGuard<'_, AppLog> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Why control moved and what happened to each copy, in a file, so a problem
/// can be looked into afterwards. Never holds typed or copied content.
struct AppLog {
    file: Option<std::fs::File>,
    started: Instant,
}

impl AppLog {
    /// A log that has grown past this is kept once as `deskmesh.old.log`.
    const MAX_BYTES: u64 = 1024 * 1024;

    fn open() -> Self {
        let folder = deskmesh_net::config_dir();
        let path = folder.join("deskmesh.log");
        if std::fs::metadata(&path).is_ok_and(|m| m.len() > Self::MAX_BYTES) {
            let _ = std::fs::rename(&path, folder.join("deskmesh.old.log"));
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)
            .ok();
        let mut log = Self {
            file,
            started: Instant::now(),
        };
        let since_1970 = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |d| d.as_secs());
        log.write(&format!(
            "started, version {}, {since_1970} seconds since 1970",
            env!("CARGO_PKG_VERSION")
        ));
        log
    }

    fn write(&mut self, line: &str) {
        if let Some(file) = &mut self.file {
            let _ = writeln!(
                file,
                "[{:9.2}s] {line}",
                self.started.elapsed().as_secs_f64()
            );
        }
    }

    fn record(&mut self, event: &KvmEvent) {
        match event {
            KvmEvent::Log(text) | KvmEvent::Info(text) | KvmEvent::Notice(Some(text)) => {
                self.write(text);
            }
            KvmEvent::Mode(mode) => self.write(&format!("mode: {mode:?}")),
            KvmEvent::Node(NodeEvent::Listening { addr, fast_lane }) => {
                let lane = if *fast_lane { "on" } else { "off" };
                self.write(&format!("listening on {addr}, fast Wi-Fi lane {lane}"));
            }
            KvmEvent::Node(NodeEvent::Connected { device, .. }) => {
                self.write(&format!("connected: {}", device.name));
            }
            KvmEvent::Node(NodeEvent::PairingRequest(prompt)) => {
                let direction = if prompt.incoming { "from" } else { "to" };
                self.write(&format!(
                    "request to connect {direction} {}",
                    prompt.device.name
                ));
            }
            KvmEvent::Node(NodeEvent::Paired { peer }) => {
                self.write(&format!("paired with {}", peer.name));
            }
            KvmEvent::Node(NodeEvent::Forgotten { id }) => {
                self.write(&format!("forgotten by {id}"));
            }
            KvmEvent::Node(NodeEvent::Warning(text)) => self.write(text),
            KvmEvent::Node(NodeEvent::Disconnected { name, reason, .. }) => {
                self.write(&format!("disconnected: {name}: {reason}"));
            }
            _ => {}
        }
    }
}

impl Shared {
    fn state(&self) -> MutexGuard<'_, UiState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Everything the window shows, so changes can be compared and only what
/// differs gets replaced (replacing a list would interrupt a drag).
#[derive(Default, Clone, PartialEq)]
struct View {
    this_name: String,
    this_detail: String,
    summary: String,
    mode_text: String,
    mode_tone: String,
    heading: String,
    heading_detail: String,
    this_address: String,
    update_stage: String,
    update_title: String,
    update_detail: String,
    update_progress: f32,
    update_has_notes: bool,
    update_ready: bool,
    update_status: String,
    /// The line in the tray menu, if any.
    update_tray: String,
    /// The computers as the tray panel lists them.
    panel_rows: Vec<PanelRow>,
    check_updates: bool,
    notice: String,
    peers: Vec<PeerRow>,
    nearby: Vec<NearbyRow>,
    machines: Vec<MachineBox>,
    crossings: Vec<CrossingMark>,
    /// The computer whose screen size can be picked, if any.
    size_pick: SizePick,
    layout_note: String,
    layout_saved: bool,
    /// The computers on the Watch page.
    watch_computers: Vec<WatchCard>,
    shortcuts: Vec<ShortcutRow>,
    checks_title: String,
    checks: Vec<CheckRow>,
    needs_permissions: bool,
    needs_accessibility: bool,
    needs_input_monitoring: bool,
    sharing: bool,
    start_at_login: bool,
    clipboard_enabled: bool,
    clipboard_max_mb: i32,
    swap_ctrl_cmd: bool,
    pointer_speed_percent: i32,
    edge_delay_ms: i32,
    reverse_scroll: bool,
    has_mac_permissions: bool,
    port: String,
    pair: PairView,
    setup_step: String,
    setup_index: i32,
    setup_titles: Vec<SharedString>,
    setup_next_label: String,
}

/// A computer on the Watch page. Kept apart from [`WatchComputer`], whose
/// lists can't be compared, so the page is only replaced when it changes.
#[derive(Default, Clone, PartialEq)]
struct WatchCard {
    id: String,
    name: String,
    os: String,
    asks: bool,
    screens: Vec<WatchItem>,
    windows: Vec<WatchItem>,
    windows_note: String,
}

/// The pane number of the Watch page.
const WATCH_PANE: i32 = 5;
/// How often the Watch page asks for the other computers' windows again.
const WINDOW_LIST_EVERY: u32 = 3;

/// The first-run steps. macOS also needs permissions granted.
fn setup_steps() -> Vec<(&'static str, &'static str)> {
    let mut steps = vec![("name", "Name")];
    if cfg!(target_os = "macos") {
        steps.push(("permissions", "Permissions"));
    }
    steps.extend([("pair", "Connect"), ("arrange", "Arrange")]);
    steps
}

fn model<T: Clone + 'static>(rows: &[T]) -> ModelRc<T> {
    ModelRc::new(VecModel::from(rows.to_vec()))
}

fn apply(window: &AppWindow, new: &View, old: &View) {
    let b = window.global::<Backend>();
    macro_rules! text {
        ($field:ident, $setter:ident) => {
            if new.$field != old.$field {
                b.$setter(SharedString::from(new.$field.as_str()));
            }
        };
    }
    macro_rules! rows {
        ($field:ident, $setter:ident) => {
            if new.$field != old.$field {
                b.$setter(model(&new.$field));
            }
        };
    }
    text!(this_name, set_this_name);
    text!(this_detail, set_this_detail);
    text!(summary, set_summary);
    text!(mode_tone, set_mode_tone);
    text!(heading, set_heading);
    text!(heading_detail, set_heading_detail);
    text!(this_address, set_this_address);
    text!(update_stage, set_update_stage);
    text!(update_title, set_update_title);
    text!(update_detail, set_update_detail);
    text!(update_status, set_update_status);
    text!(checks_title, set_checks_title);
    text!(notice, set_notice);
    text!(layout_note, set_layout_note);
    text!(port, set_port);
    rows!(peers, set_peers);
    rows!(nearby, set_nearby);
    rows!(machines, set_machines);
    rows!(crossings, set_crossings);
    if new.size_pick != old.size_pick {
        b.set_size_pick_id(new.size_pick.id.as_str().into());
        b.set_size_pick_name(new.size_pick.name.as_str().into());
        b.set_size_pick_detail(new.size_pick.detail.as_str().into());
        b.set_size_pick_current(new.size_pick.current);
    }
    if new.watch_computers != old.watch_computers {
        let cards: Vec<WatchComputer> = new
            .watch_computers
            .iter()
            .map(|c| WatchComputer {
                id: c.id.as_str().into(),
                name: c.name.as_str().into(),
                os: c.os.as_str().into(),
                asks: c.asks,
                screens: model(&c.screens),
                windows: model(&c.windows),
                windows_note: c.windows_note.as_str().into(),
            })
            .collect();
        b.set_watch_computers(model(&cards));
    }
    rows!(shortcuts, set_shortcuts);
    rows!(checks, set_checks);
    b.set_update_progress(new.update_progress);
    b.set_update_has_notes(new.update_has_notes);
    b.set_update_ready(new.update_ready);
    b.set_layout_saved(new.layout_saved);
    b.set_needs_permissions(new.needs_permissions);
    b.set_needs_accessibility(new.needs_accessibility);
    b.set_needs_input_monitoring(new.needs_input_monitoring);
    b.set_sharing(new.sharing);
    b.set_start_at_login(new.start_at_login);
    b.set_clipboard_enabled(new.clipboard_enabled);
    b.set_clipboard_max_mb(new.clipboard_max_mb);
    b.set_swap_ctrl_cmd(new.swap_ctrl_cmd);
    b.set_pointer_speed_percent(new.pointer_speed_percent);
    b.set_edge_delay_ms(new.edge_delay_ms);
    b.set_reverse_scroll(new.reverse_scroll);
    b.set_check_updates(new.check_updates);
    b.set_has_mac_permissions(new.has_mac_permissions);
    b.set_setup_step(new.setup_step.as_str().into());
    b.set_setup_index(new.setup_index);
    b.set_setup_next_label(new.setup_next_label.as_str().into());
    b.set_setup_can_continue(true);
    if new.setup_titles != old.setup_titles {
        b.set_setup_titles(model(&new.setup_titles));
    }
    if new.pair != old.pair {
        b.set_pair_stage(new.pair.stage.as_str().into());
        b.set_pair_name(new.pair.name.as_str().into());
        b.set_pair_os(new.pair.os.as_str().into());
        b.set_pair_seconds(new.pair.seconds);
        b.set_pair_message(new.pair.message.as_str().into());
    }
}

/// Screen sizes as text, like "2560×1440 + 1920×1080".
fn describe_screens(device: &DeviceInfo) -> String {
    let screens: Vec<String> = device
        .screens
        .iter()
        .map(|s| {
            // macOS reports points, so show real pixels; Windows reports pixels.
            let factor = if device.os == "macOS" { s.scale } else { 1.0 };
            format!("{:.0}×{:.0}", s.width * factor, s.height * factor)
        })
        .collect();
    screens.join(" + ")
}

/// The Watch page's computers: each connected one that can be watched, with
/// its screens and the windows it last listed.
fn watch_cards(
    devices: &[(DeviceId, DeviceInfo)],
    windows_of: impl Fn(&DeviceId) -> Option<Vec<WindowInfo>>,
    watching: impl Fn(&DeviceId, Target) -> bool,
) -> Vec<WatchCard> {
    devices
        .iter()
        .map(|(id, device)| {
            let screens = device
                .screens
                .iter()
                .enumerate()
                .map(|(i, s)| {
                    let factor = if device.os == "macOS" { s.scale } else { 1.0 };
                    WatchItem {
                        key: format!("screen:{i}").into(),
                        title: crate::viewers::screen_label(&device.screens, i).into(),
                        detail: format!("{:.0}×{:.0}", s.width * factor, s.height * factor).into(),
                        letter: SharedString::new(),
                        tint: 0,
                        watching: watching(id, Target::Screen(i as u32)),
                    }
                })
                .collect();
            let listed = windows_of(id);
            let windows = listed
                .iter()
                .flatten()
                .map(|w| {
                    let watched = watching(id, Target::Window(w.id));
                    WatchItem {
                        key: format!("window:{}", w.id).into(),
                        title: window_title(w).into(),
                        detail: if watched {
                            format!("{} · watching in a window", w.app)
                        } else {
                            w.app.clone()
                        }
                        .into(),
                        letter: w
                            .app
                            .chars()
                            .find(|c| c.is_alphanumeric())
                            .map(|c| c.to_uppercase().collect::<String>())
                            .unwrap_or_default()
                            .into(),
                        tint: app_tint(&w.app),
                        watching: watched,
                    }
                })
                .collect();
            WatchCard {
                id: id.to_hex(),
                name: device.name.clone(),
                os: device.os.clone(),
                // Every computer shows its screens with a Watch button. A
                // Linux desktop that asks first does so there, once, when one
                // is watched; a separate "Ask" step only confused.
                asks: false,
                screens,
                windows,
                windows_note: match &listed {
                    None => "Looking for windows…".to_string(),
                    Some(list) if list.is_empty() && device.os == "Linux" => {
                        "Its desktop doesn't list windows. Watch its screen.".to_string()
                    }
                    Some(list) if list.is_empty() => "No windows open there.".to_string(),
                    Some(_) => String::new(),
                },
            }
        })
        .collect()
}

/// How a window is named on the Watch page and in its own window.
fn window_title(window: &WindowInfo) -> String {
    if window.title.trim().is_empty() {
        window.app.clone()
    } else {
        window.title.clone()
    }
}

/// Which of the Watch page's eight tile colors an app gets. Always the same
/// one for the same app, so it can be spotted again.
fn app_tint(app: &str) -> i32 {
    let sum = app.bytes().fold(0u32, |sum, b| {
        sum.wrapping_mul(31).wrapping_add(u32::from(b))
    });
    (sum % 8) as i32
}

/// What a Watch page button is about, from its item's key.
fn watch_target(key: &str) -> Option<Target> {
    match key.split_once(':')? {
        ("screen", n) => n.parse().ok().map(Target::Screen),
        ("window", n) => n.parse().ok().map(Target::Window),
        _ => None,
    }
}

/// Asks every watchable computer whose windows can be listed for them.
fn ask_for_windows(shared: &Shared) {
    let Some(hub) = crate::viewers::hub() else {
        return;
    };
    for c in shared.node.connections() {
        if c.device.os != "Linux" && shared.node.can_watch(&c.id) {
            hub.ask_for_windows(&c.id);
        }
    }
}

/// A Watch page button: watch, or bring forward, a screen or window.
fn watch_from_page(shared: &Shared, id: &str, key: &str) {
    let Some(peer) = device_id(id) else { return };
    let Some(device) = shared
        .node
        .connections()
        .into_iter()
        .find(|c| c.id == peer)
        .map(|c| c.device)
    else {
        return;
    };
    let main = || device.screens.iter().position(|s| s.primary).unwrap_or(0);
    // Linux's desktop asks there what to show, whichever screen is asked for.
    let target = if key == "ask" {
        Target::Screen(main() as u32)
    } else {
        let Some(target) = watch_target(key) else {
            return;
        };
        target
    };
    let place = match target {
        Target::Screen(i) => crate::viewers::screen_label(&device.screens, i as usize),
        Target::Window(window) => crate::viewers::hub()
            .and_then(|hub| hub.windows_of(&peer))
            .and_then(|list| list.into_iter().find(|w| w.id == window))
            .map_or_else(|| "Window".to_string(), |w| window_title(&w)),
    };
    crate::viewers::watch_or_show(peer, &device.name, target, &place);
}

/// Screen union size in logical units.
fn logical_size(device: &DeviceInfo) -> (f32, f32) {
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (f64::MAX, f64::MAX, f64::MIN, f64::MIN);
    for s in &device.screens {
        let scale = if device.os == "Windows" {
            s.scale.max(0.5)
        } else {
            1.0
        };
        min_x = min_x.min(s.x / scale);
        min_y = min_y.min(s.y / scale);
        max_x = max_x.max((s.x + s.width) / scale);
        max_y = max_y.max((s.y + s.height) / scale);
    }
    if device.screens.is_empty() {
        (1920.0, 1080.0)
    } else {
        ((max_x - min_x) as f32, (max_y - min_y) as f32)
    }
}

fn tile_size((w, h): (f32, f32)) -> (f32, f32) {
    (
        (w * TILE_SCALE).clamp(96.0, 180.0),
        (h * TILE_SCALE).clamp(60.0, 110.0),
    )
}

/// This computer's address on the network. Connecting a socket this way sends
/// nothing: it only makes the system choose which address it would use.
fn own_address() -> String {
    std::net::UdpSocket::bind(("0.0.0.0", 0))
        .and_then(|socket| {
            socket.connect(("192.0.2.1", 9))?;
            socket.local_addr()
        })
        .map_or_else(|_| String::new(), |address| address.ip().to_string())
}

/// Opens a folder or web page in whatever this system uses for it.
fn open_in_system(target: &str) -> std::io::Result<std::process::Child> {
    let opener = if cfg!(windows) {
        "explorer"
    } else if cfg!(target_os = "macos") {
        "open"
    } else {
        "xdg-open"
    };
    std::process::Command::new(opener)
        .arg(target)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
}

/// Looks for a newer version now and then, for as long as the app runs.
fn watch_for_updates(shared: Arc<Shared>, refresh: Arc<dyn Fn() + Send + Sync>) {
    std::thread::spawn(move || {
        std::thread::sleep(updates::FIRST_CHECK_AFTER);
        loop {
            if shared.state().check_updates {
                check_for_update(&shared, false);
                schedule_refresh(&refresh);
            }
            std::thread::sleep(updates::CHECK_EVERY);
        }
    });
}

/// Asks whether there's a newer version and notes the answer. Takes a moment, so
/// it doesn't belong on the window's thread.
fn check_for_update(shared: &Shared, asked: bool) {
    let found = updates::check();
    let mut state = shared.state();
    match found {
        Ok(update) => {
            state.update_status = match &update {
                Some(update) => format!("Version {} is ready", update.version),
                None => "Up to date".to_string(),
            };
            // A newer version replaces the note about the last update, or
            // "Update now" would stay hidden until that note was closed.
            if update.is_some()
                && matches!(
                    state.update_stage,
                    UpdateStage::Done(_) | UpdateStage::Failed
                )
            {
                state.update_stage = UpdateStage::Idle;
            }
            state.update = update;
            state.update_later = false;
        }
        Err(e) => {
            // Being offline is no news, unless someone is waiting for an answer.
            state.update_status = if asked {
                "Couldn't check just now".to_string()
            } else {
                String::new()
            };
            drop(state);
            shared.log().write(&format!("update check failed: {e}"));
        }
    }
}

/// Downloads and installs the update on offer, then restarts into it.
fn start_update(shared: &Arc<Shared>, refresh: &Arc<dyn Fn() + Send + Sync>) {
    let cancel = Arc::new(updates::Cancel::default());
    let update = {
        let mut state = shared.state();
        let busy = matches!(
            state.update_stage,
            UpdateStage::Downloading { .. } | UpdateStage::Permission | UpdateStage::Installing
        );
        if busy {
            return;
        }
        let Some(update) = state.update.clone() else {
            return;
        };
        state.update_stage = UpdateStage::Downloading { got: 0 };
        state.update_cancel = Some(Arc::clone(&cancel));
        update
    };
    refresh();
    let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
    std::thread::spawn(move || {
        let result = download_and_install(&shared, &refresh, &update, &cancel);
        let mut state = shared.state();
        state.update_cancel = None;
        match result {
            Ok(updates::AfterInstall::Relaunch) => {
                drop(state);
                restart(&shared);
                return;
            }
            Ok(updates::AfterInstall::Quit) => {
                let _ = slint::invoke_from_event_loop(|| {
                    let _ = slint::quit_event_loop();
                });
            }
            Err(e) => {
                state.update_stage = if cancel.is_cancelled() {
                    UpdateStage::Idle
                } else {
                    UpdateStage::Failed
                };
                drop(state);
                let mut settings = Settings::load();
                settings.updating_to = None;
                let _ = settings.save();
                shared.log().write(&format!("update stopped: {e}"));
            }
        }
        schedule_refresh(&refresh);
    });
}

fn download_and_install(
    shared: &Shared,
    refresh: &Arc<dyn Fn() + Send + Sync>,
    update: &updates::Update,
    cancel: &updates::Cancel,
) -> std::result::Result<updates::AfterInstall, String> {
    let file = updates::download(&update.download, cancel, |got| {
        shared.state().update_stage = UpdateStage::Downloading { got };
        schedule_refresh(refresh);
    })?;
    shared
        .log()
        .write(&format!("update {} downloaded and checked", update.version));
    // Cancel pressed while the download was being checked.
    if cancel.is_cancelled() {
        return Err("cancelled".into());
    }
    let mut settings = Settings::load();
    settings.updating_to = Some(update.version.clone());
    settings.save()?;
    shared.state().update_stage = if updates::ASKS_PERMISSION {
        UpdateStage::Permission
    } else {
        UpdateStage::Installing
    };
    schedule_refresh(refresh);
    updates::install(&file, cancel)
}

/// What the update bar says: its stage, title, detail and how full its progress
/// line is. All empty when there's nothing to say.
fn update_bar(state: &UiState) -> (&'static str, String, String, f32) {
    let version = state
        .update
        .as_ref()
        .map_or_else(String::new, |update| update.version.clone());
    match &state.update_stage {
        UpdateStage::Idle => {
            if state.update.is_some() && !state.update_later {
                (
                    "available",
                    format!("Version {version} is ready"),
                    "Sharing pauses for a few seconds.".to_string(),
                    0.0,
                )
            } else {
                ("", String::new(), String::new(), 0.0)
            }
        }
        UpdateStage::Downloading { got } => {
            let total = state
                .update
                .as_ref()
                .map_or(0, |update| update.download.size);
            let in_mb = |bytes: u64| bytes / MB as u64;
            (
                "downloading",
                format!("Downloading version {version}"),
                format!("{} of {} MB", in_mb(*got), in_mb(total).max(1)),
                if total == 0 {
                    0.0
                } else {
                    (*got as f32 / total as f32).min(1.0)
                },
            )
        }
        UpdateStage::Permission => {
            let (title, detail) = if cfg!(windows) {
                (
                    "Windows needs your OK to install",
                    "Click Yes on the Windows prompt, using this computer's own mouse.",
                )
            } else {
                (
                    "Your password is needed to install",
                    "Type it in the window your desktop opened, using this computer's own keyboard.",
                )
            };
            ("permission", title.to_string(), detail.to_string(), 0.0)
        }
        UpdateStage::Installing => (
            "installing",
            format!("Installing version {version}"),
            "DeskMesh restarts by itself.".to_string(),
            1.0,
        ),
        UpdateStage::Done(running) => (
            "done",
            format!("Updated to version {running}"),
            "Sharing is back on.".to_string(),
            0.0,
        ),
        UpdateStage::Failed => (
            "failed",
            "The update didn't finish".to_string(),
            format!(
                "Nothing changed. DeskMesh is still on version {}.",
                env!("CARGO_PKG_VERSION")
            ),
            0.0,
        ),
    }
}

/// Why a computer isn't connected, as well as can be told.
fn offline_reason(on_network: bool, lost_because: Option<&String>, port: u16) -> String {
    if on_network {
        format!(
            "It's on this network but not answering. Its firewall may be blocking UDP port {port}."
        )
    } else if let Some(reason) = lost_because {
        format!("Last lost: {reason}.")
    } else {
        "Not seen on this network. Is it on, with DeskMesh open?".to_string()
    }
}

fn rtt_path(samples: &VecDeque<f32>) -> String {
    let max = samples.iter().copied().fold(4.0_f32, f32::max);
    let step = 120.0 / (RTT_SAMPLES - 1) as f32;
    let start = RTT_SAMPLES - samples.len();
    let mut path = String::new();
    for (i, v) in samples.iter().enumerate() {
        let x = (start + i) as f32 * step;
        let y = 28.0 - (v / max) * 26.0;
        path.push_str(&format!(
            "{}{x:.1} {y:.1} ",
            if i == 0 { "M " } else { "L " }
        ));
    }
    path
}

fn shortcut_text(key: &str) -> String {
    if cfg!(target_os = "macos") {
        format!("⌃ ⌥ ⇧ {key}")
    } else {
        format!("Ctrl+Alt+Shift+{key}")
    }
}

fn permission_checks() -> (Vec<CheckRow>, bool) {
    let p = deskmesh_platform::permissions();
    if cfg!(target_os = "macos") {
        let rows = vec![
            CheckRow {
                title: "Accessibility".into(),
                detail: "Lets DeskMesh move the pointer and type on this Mac.".into(),
                ok: p.accessibility,
            },
            CheckRow {
                title: "Input Monitoring".into(),
                detail: "Lets DeskMesh read your keyboard and mouse to share them.".into(),
                ok: p.input_monitoring,
            },
        ];
        (rows, !p.all_granted())
    } else if cfg!(target_os = "linux") {
        let rows = vec![CheckRow {
            title: "Keyboard and mouse access".into(),
            detail: "On Wayland, your desktop asks once before DeskMesh can send input.".into(),
            ok: p.all_granted(),
        }];
        (rows, false)
    } else {
        let rows = vec![CheckRow {
            title: "Keyboard and mouse access".into(),
            detail: "Windows needs no extra permission. Administrator windows can't be controlled unless DeskMesh also runs as administrator.".into(),
            ok: true,
        }];
        (rows, false)
    }
}

fn capitalized(text: &str) -> String {
    let mut letters = text.chars();
    letters.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(letters).collect()
    })
}

fn build_view(shared: &Shared) -> View {
    let node = &shared.node;
    let connections = node.connections();
    let peers = node.peers();
    let mut state = shared.state();

    for c in &connections {
        let samples = state.rtt.entry(c.id).or_default();
        samples.push_back(c.rtt.as_secs_f32() * 1000.0);
        while samples.len() > RTT_SAMPLES {
            samples.pop_front();
        }
    }

    let name_of = |id: &DeviceId| {
        peers
            .iter()
            .find(|p| p.id == *id)
            .map_or_else(|| id.to_string(), |p| p.name.clone())
    };
    // Whose keyboard and mouse are in use, and which computer they control.
    let (in_use, controlled) = match state.mode {
        Some(Mode::Sending(id)) => (Some(node.id()), Some(id)),
        Some(Mode::Receiving(id)) => (Some(id), Some(node.id())),
        _ => (Some(node.id()), None),
    };
    let panel_state = |id: DeviceId, online: bool| {
        if in_use == Some(id) {
            "In use"
        } else if controlled == Some(id) {
            "Controlled"
        } else if online {
            "Connected"
        } else {
            "Offline"
        }
    };
    let mut panel_rows = vec![PanelRow {
        name: format!("{} (this one)", shared.info.name).into(),
        state: panel_state(node.id(), true).into(),
        can_watch: false,
        watching: false,
    }];
    panel_rows.extend(peers.iter().map(|p| PanelRow {
        name: p.name.as_str().into(),
        state: panel_state(p.id, connections.iter().any(|c| c.id == p.id)).into(),
        can_watch: node.can_watch(&p.id),
        watching: crate::viewers::watching(&p.id),
    }));
    let peer_rows: Vec<PeerRow> = peers
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let live = connections.iter().find(|c| c.id == p.id);
            PeerRow {
                id: p.id.to_hex().into(),
                name: p.name.as_str().into(),
                os: p.os.as_str().into(),
                state: if live.is_some() {
                    "connected"
                } else {
                    "offline"
                }
                .into(),
                latency: live
                    .map_or_else(
                        || "Offline".to_string(),
                        |c| format!("{:.1} ms", c.rtt.as_secs_f64() * 1000.0),
                    )
                    .into(),
                reason: if live.is_some() {
                    String::new()
                } else {
                    offline_reason(
                        state.nearby.contains_key(&p.id),
                        state.lost_because.get(&p.id),
                        shared.port,
                    )
                }
                .into(),
                network: live
                    .map(|c| c.addr.to_string())
                    .or_else(|| p.addresses.first().map(ToString::to_string))
                    .unwrap_or_default()
                    .into(),
                screens: live
                    .map(|c| describe_screens(&c.device))
                    .unwrap_or_default()
                    .into(),
                fingerprint: p.id.short().into(),
                may_control: p.permissions.control,
                clipboard_send: p.permissions.clipboard_send,
                clipboard_receive: p.permissions.clipboard_receive,
                shortcut: if i + 2 <= 9 {
                    shortcut_text(&(i + 2).to_string())
                } else {
                    String::new()
                }
                .into(),
                rtt_path: state
                    .rtt
                    .get(&p.id)
                    .map(rtt_path)
                    .unwrap_or_default()
                    .into(),
            }
        })
        .collect();

    let mut nearby_rows = nearby_rows(&state.nearby, node);
    nearby_rows.sort_by(|a, b| a.name.cmp(&b.name));

    let info = &shared.info;
    let connected = connections.len();
    let summary = if peers.is_empty() {
        "No computers yet".to_string()
    } else {
        format!("{connected} of {} connected", peers.len())
    };
    let this_computer = match info.os.as_str() {
        "macOS" => "this Mac",
        "Windows" => "this PC",
        _ => "this computer",
    };
    let (_, needs_permissions_now) = permission_checks();
    let (mode_text, mode_tone, heading, heading_detail) = match state.mode {
        Some(Mode::Sending(id)) => (
            format!("Controlling {}", name_of(&id)),
            "active",
            format!("Controlling {}", name_of(&id)),
            format!("Bring it back with {}.", shortcut_text("Esc")),
        ),
        Some(Mode::Receiving(id)) => (
            format!("Controlled by {}", name_of(&id)),
            "active",
            format!("{} is using {this_computer}", name_of(&id)),
            "Its keyboard and mouse are working here right now.".to_string(),
        ),
        _ if shared.kvm.is_none() => (
            "Can't share yet".to_string(),
            "problem",
            format!("{} can't share yet", capitalized(this_computer)),
            if needs_permissions_now && cfg!(target_os = "macos") {
                "macOS needs your OK for two things. DeskMesh restarts by itself when both are on."
                    .to_string()
            } else {
                "See Diagnostics for what's missing.".to_string()
            },
        ),
        _ if !state.sharing => (
            "Sharing is off".to_string(),
            "problem",
            "Sharing is off".to_string(),
            format!(
                "{} only uses its own keyboard and mouse.",
                capitalized(this_computer)
            ),
        ),
        _ => (
            "Ready".to_string(),
            "ready",
            "Ready".to_string(),
            summary.clone(),
        ),
    };

    let mut shortcuts = vec![
        ShortcutRow {
            name: "Take control back".into(),
            keys: shortcut_text("Esc").into(),
        },
        ShortcutRow {
            name: "Lock the pointer to one computer".into(),
            keys: shortcut_text("L").into(),
        },
        ShortcutRow {
            name: format!("Jump to {}", info.name).into(),
            keys: shortcut_text("1").into(),
        },
    ];
    for (i, p) in peers.iter().enumerate().take(8) {
        shortcuts.push(ShortcutRow {
            name: format!("Jump to {}", p.name).into(),
            keys: shortcut_text(&(i + 2).to_string()).into(),
        });
    }

    let facts = MapFacts {
        me: shared.node.id(),
        info,
        layout: &state.layout,
        peers: &peers,
        connections: &connections,
        desks: &state.desks,
    };
    let machines = layout_tiles(&facts);
    let crossings = crossing_marks(&facts, &machines);
    let size_pick = size_pick(&facts);
    let (checks, needs_permissions) = permission_checks();
    let granted = deskmesh_platform::permissions();
    let this_address = {
        let stale = state
            .address
            .as_ref()
            .is_none_or(|(_, at)| at.elapsed() >= ADDRESS_LASTS);
        if stale {
            state.address = Some((own_address(), Instant::now()));
        }
        state
            .address
            .as_ref()
            .map_or_else(String::new, |(address, _)| address.clone())
    };
    let (update_stage, update_title, update_detail, update_progress) = update_bar(&state);
    let steps = setup_steps();
    let setup = state
        .setup
        .and_then(|i| steps.get(i).map(|step| (i, step.0)));
    let setup_next_label = match setup {
        Some((i, _)) if i + 1 == steps.len() => "Finish",
        Some((_, "pair")) if peers.is_empty() => "Skip for now",
        Some((_, "permissions")) if needs_permissions => "Skip for now",
        _ => "Continue",
    };
    View {
        this_name: state.this_name.clone(),
        this_detail: format!("{} · {}", info.os, describe_screens(info)),
        summary,
        mode_text,
        mode_tone: mode_tone.to_string(),
        heading,
        heading_detail,
        this_address,
        update_stage: update_stage.to_string(),
        update_title,
        update_detail,
        update_progress,
        update_has_notes: matches!(update_stage, "available" | "done"),
        update_ready: state.update.is_some() && state.update_stage == UpdateStage::Idle,
        update_status: state.update_status.clone(),
        panel_rows,
        update_tray: if state.update_stage == UpdateStage::Idle {
            state.update.as_ref().map_or_else(String::new, |update| {
                format!("Update to version {}", update.version)
            })
        } else {
            String::new()
        },
        check_updates: state.check_updates,
        notice: state
            .notice
            .clone()
            .or_else(|| {
                state
                    .info
                    .as_ref()
                    .filter(|(_, at)| at.elapsed() < INFO_SHOWN_FOR)
                    .map(|(text, _)| text.clone())
            })
            .unwrap_or_default(),
        peers: peer_rows,
        nearby: nearby_rows,
        machines,
        crossings,
        size_pick,
        layout_note: state.layout_note.clone(),
        layout_saved: !state.layout_note.starts_with("Could not"),
        watch_computers: {
            let devices: Vec<(DeviceId, DeviceInfo)> = peers
                .iter()
                .filter_map(|p| connections.iter().find(|c| c.id == p.id))
                .filter(|c| node.can_watch(&c.id))
                .map(|c| (c.id, c.device.clone()))
                .collect();
            match crate::viewers::hub() {
                Some(hub) => watch_cards(
                    &devices,
                    |id| hub.windows_of(id),
                    |id, target| hub.watching_target(id, target),
                ),
                None => Vec::new(),
            }
        },
        shortcuts,
        checks_title: if cfg!(target_os = "macos") {
            "Permissions on this Mac".to_string()
        } else {
            "Permissions".to_string()
        },
        checks,
        needs_permissions,
        needs_accessibility: !granted.accessibility,
        needs_input_monitoring: !granted.input_monitoring,
        sharing: state.sharing,
        start_at_login: state.start_at_login,
        clipboard_enabled: state.clipboard_enabled,
        clipboard_max_mb: state.clipboard_max_mb as i32,
        swap_ctrl_cmd: state.swap_ctrl_cmd,
        pointer_speed_percent: state.pointer_speed_percent as i32,
        edge_delay_ms: state.edge_delay_ms as i32,
        reverse_scroll: state.reverse_scroll,
        has_mac_permissions: cfg!(target_os = "macos"),
        port: shared.port.to_string(),
        pair: state.pair.clone(),
        setup_step: setup.map_or(String::new(), |(_, step)| step.to_string()),
        setup_index: setup.map_or(0, |(i, _)| i as i32),
        setup_titles: if setup.is_some() {
            steps.iter().map(|step| step.1.into()).collect()
        } else {
            Vec::new()
        },
        setup_next_label: setup_next_label.to_string(),
    }
}

/// How big a desktop really is, in mm, as the computer itself says.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Desk {
    width_mm: f64,
    height_mm: f64,
    /// False when it's a guess from the system's scaling.
    measured: bool,
}

/// Screen sizes someone can pick for a computer that doesn't say, in inches.
const SIZE_CHOICES: [(f64, &str); 7] = [
    (13.3, "13 in"),
    (14.0, "14 in"),
    (15.6, "15.6 in"),
    (16.0, "16 in"),
    (17.3, "17 in"),
    (24.0, "24 in"),
    (27.0, "27 in"),
];

/// How close, in mm, a slide has to come to lining up with a neighbor to snap
/// to it.
const SNAP_MM: f64 = 12.0;

/// Everything the layout page draws from.
struct MapFacts<'a> {
    me: DeviceId,
    info: &'a DeviceInfo,
    layout: &'a Layout,
    peers: &'a [deskmesh_net::Peer],
    connections: &'a [deskmesh_net::Connection],
    desks: &'a HashMap<DeviceId, Desk>,
}

impl MapFacts<'_> {
    fn device_info(&self, device: &DeviceId) -> Option<&DeviceInfo> {
        if *device == self.me {
            return Some(self.info);
        }
        self.connections
            .iter()
            .find(|c| c.id == *device)
            .map(|c| &c.device)
    }

    /// A computer's desktop in mm: as it says, or else a guess from its
    /// pixels at the usual 96 to the inch.
    fn size_mm(&self, device: &DeviceId) -> Option<(f64, f64)> {
        if let Some(desk) = self.desks.get(device) {
            return Some((desk.width_mm, desk.height_mm));
        }
        self.device_info(device).map(|info| {
            let (w, h) = logical_size(info);
            (f64::from(w) / 96.0 * 25.4, f64::from(h) / 96.0 * 25.4)
        })
    }

    fn sizes(&self) -> Vec<(f32, f32)> {
        self.layout
            .places
            .iter()
            .map(|place| {
                self.size_mm(&place.device).map_or(UNKNOWN_TILE, |(w, h)| {
                    (
                        (w as f32 * TILE_PER_MM).max(40.0),
                        (h as f32 * TILE_PER_MM).max(26.0),
                    )
                })
            })
            .collect()
    }

    fn slides(&self) -> Vec<(f32, f32)> {
        self.layout
            .places
            .iter()
            .map(|place| {
                (
                    place.x_mm as f32 * TILE_PER_MM,
                    place.y_mm as f32 * TILE_PER_MM,
                )
            })
            .collect()
    }

    fn grid(&self) -> LayoutGrid {
        let has_unplaced = self
            .peers
            .iter()
            .any(|p| self.layout.place_of(&p.id).is_none());
        LayoutGrid::new(self.layout, &self.sizes(), &self.slides(), has_unplaced)
    }

    /// The screen's size in words, like "27 in" or "14 in · set by you".
    fn size_words(&self, device: &DeviceId) -> Option<String> {
        if let Some(inches) = self.layout.place_of(device).and_then(|p| p.inches) {
            return Some(format!("{} · set by you", inches_words(inches)));
        }
        let desk = self.desks.get(device).filter(|d| d.measured)?;
        // A desktop over several screens has no one size.
        if self
            .device_info(device)
            .is_some_and(|i| i.screens.len() > 1)
        {
            return None;
        }
        let inches = desk.width_mm.hypot(desk.height_mm) / 25.4;
        Some(inches_words((inches * 2.0).round() / 2.0))
    }
}

fn inches_words(inches: f64) -> String {
    if (inches - inches.round()).abs() < 0.05 {
        format!("{inches:.0} in")
    } else {
        format!("{inches:.1} in")
    }
}

/// How the shared map fits on the canvas. Each column is as wide as its widest
/// computer and each row as tall as its tallest, with room for how far they
/// are slid, so neighbors touch. All of it shrinks if it is too big, and it is
/// centered.
struct LayoutGrid {
    origin: (f32, f32),
    /// Width of each column and height of each row, already shrunk.
    columns: Vec<f32>,
    rows: Vec<f32>,
    first: (i32, i32),
    scale: f32,
}

impl LayoutGrid {
    fn new(
        layout: &Layout,
        sizes: &[(f32, f32)],
        slides: &[(f32, f32)],
        has_unplaced: bool,
    ) -> Self {
        let span = |values: Vec<i32>| {
            let first = values.iter().copied().min().unwrap_or(0);
            let last = values.iter().copied().max().unwrap_or(0);
            (first, (last - first + 1) as usize)
        };
        let (first_col, cols) = span(layout.places.iter().map(|p| p.col).collect());
        let (first_row, rows) = span(layout.places.iter().map(|p| p.row).collect());
        let mut columns = vec![0.0_f32; cols];
        let mut heights = vec![0.0_f32; rows];
        for ((place, (w, h)), (dx, dy)) in layout.places.iter().zip(sizes).zip(slides) {
            let (col, row) = (
                (place.col - first_col) as usize,
                (place.row - first_row) as usize,
            );
            columns[col] = columns[col].max(w + 2.0 * dx.abs() + LAYOUT_GAP);
            heights[row] = heights[row].max(h + 2.0 * dy.abs() + LAYOUT_GAP);
        }
        // A gap in the map still gets room, so something can be dropped there.
        for width in &mut columns {
            *width = if *width == 0.0 {
                UNKNOWN_TILE.0
            } else {
                *width
            };
        }
        for height in &mut heights {
            *height = if *height == 0.0 {
                UNKNOWN_TILE.1
            } else {
                *height
            };
        }
        let height = CANVAS.1 - if has_unplaced { UNPLACED_ROW } else { 0.0 };
        let scale = ((CANVAS.0 - 24.0) / columns.iter().sum::<f32>())
            .min((height - 24.0) / heights.iter().sum::<f32>())
            .min(1.6);
        for size in columns.iter_mut().chain(&mut heights) {
            *size *= scale;
        }
        Self {
            origin: (
                (CANVAS.0 - columns.iter().sum::<f32>()) / 2.0,
                (height - heights.iter().sum::<f32>()) / 2.0,
            ),
            columns,
            rows: heights,
            first: (first_col, first_row),
            scale,
        }
    }

    /// Where a computer of this size is drawn: in the middle of its cell, moved
    /// by its slide. Left, top, width and height.
    fn tile(
        &self,
        col: i32,
        row: i32,
        (w, h): (f32, f32),
        (dx, dy): (f32, f32),
    ) -> (f32, f32, f32, f32) {
        let (mid_x, mid_y) = self.cell_middle(col, row);
        let (w, h) = (w * self.scale, h * self.scale);
        (
            mid_x - w / 2.0 + dx * self.scale,
            mid_y - h / 2.0 + dy * self.scale,
            w,
            h,
        )
    }

    fn cell_middle(&self, col: i32, row: i32) -> (f32, f32) {
        let (left, top, width, height) = self.cell(col, row);
        (left + width / 2.0, top + height / 2.0)
    }

    /// Canvas units per mm.
    fn per_mm(&self) -> f32 {
        TILE_PER_MM * self.scale
    }

    /// Where a cell is, including a new one beside the map: left, top, width and
    /// height.
    fn cell(&self, col: i32, row: i32) -> (f32, f32, f32, f32) {
        let along = |sizes: &[f32], origin: f32, index: i32, new_size: f32| -> (f32, f32) {
            if index < 0 {
                (origin + index as f32 * new_size, new_size)
            } else if let Some(size) = sizes.get(index as usize) {
                (origin + sizes[..index as usize].iter().sum::<f32>(), *size)
            } else {
                (origin + sizes.iter().sum::<f32>(), new_size)
            }
        };
        let (left, width) = along(
            &self.columns,
            self.origin.0,
            col - self.first.0,
            UNKNOWN_TILE.0 * self.scale,
        );
        let (top, height) = along(
            &self.rows,
            self.origin.1,
            row - self.first.1,
            UNKNOWN_TILE.1 * self.scale,
        );
        (left, top, width, height)
    }

    /// The cell under a point. A point past the map is a new cell beside it.
    fn cell_at(&self, x: f32, y: f32) -> (i32, i32) {
        let index = |sizes: &[f32], from: f32| {
            let mut edge = 0.0;
            if from < 0.0 {
                return -1;
            }
            for (i, size) in sizes.iter().enumerate() {
                edge += size;
                if from < edge {
                    return i as i32;
                }
            }
            sizes.len() as i32
        };
        (
            self.first.0 + index(&self.columns, x - self.origin.0),
            self.first.1 + index(&self.rows, y - self.origin.1),
        )
    }
}

/// Where a screen dropped this far from the middle of its row and column ends
/// up, in mm: lined up with a neighbor when it is close to that, and never
/// slid so far that it stops touching its row.
fn settle_slide(facts: &MapFacts, device: &DeviceId, x_mm: f64, y_mm: f64) -> (f64, f64) {
    let Some(mine) = facts.layout.place_of(device) else {
        return (0.0, 0.0);
    };
    let Some((my_w, my_h)) = facts.size_mm(device) else {
        return (0.0, 0.0);
    };
    let settle = |wanted: f64, mine_len: f64, others: Vec<(f64, f64)>| {
        if others.is_empty() {
            return 0.0;
        }
        let longest = others.iter().map(|o| o.1).fold(mine_len, f64::max);
        let wanted = wanted.clamp(-longest / 2.0, longest / 2.0);
        let mut lines = vec![0.0];
        for (slide, len) in others {
            lines.extend([
                slide,
                slide - len / 2.0 + mine_len / 2.0,
                slide + len / 2.0 - mine_len / 2.0,
            ]);
        }
        lines
            .into_iter()
            .filter(|line| (line - wanted).abs() <= SNAP_MM)
            .min_by(|a, b| (a - wanted).abs().total_cmp(&(b - wanted).abs()))
            .unwrap_or(wanted)
    };
    let others: Vec<_> = facts
        .layout
        .places
        .iter()
        .filter(|p| p.device != *device)
        .filter_map(|p| facts.size_mm(&p.device).map(|size| (p, size)))
        .collect();
    let in_row = others
        .iter()
        .filter(|(p, _)| p.row == mine.row)
        .map(|(p, (_, h))| (p.y_mm, *h))
        .collect();
    let in_column = others
        .iter()
        .filter(|(p, _)| p.col == mine.col)
        .map(|(p, (w, _))| (p.x_mm, *w))
        .collect();
    (settle(x_mm, my_w, in_column), settle(y_mm, my_h, in_row))
}

/// Every computer where it sits on the shared map, the same on all of them, and
/// peers without a place along the bottom.
fn layout_tiles(facts: &MapFacts) -> Vec<MachineBox> {
    let grid = facts.grid();
    let sizes = facts.sizes();
    let slides = facts.slides();
    let edges = facts.layout.edges(&facts.me);
    let mut tiles = Vec::new();
    for ((place, drawn), slide) in facts.layout.places.iter().zip(sizes).zip(slides) {
        let is_self = place.device == facts.me;
        let paired = facts.peers.iter().find(|p| p.id == place.device);
        let online = is_self || facts.connections.iter().any(|c| c.id == place.device);
        let edge = edges
            .iter()
            .find(|(_, id)| **id == place.device)
            .map(|(e, _)| *e);
        let where_it_is = match edge {
            Some(Edge::Right) => "To the right",
            Some(Edge::Left) => "To the left",
            Some(Edge::Top) => "Above",
            Some(Edge::Bottom) => "Below",
            None => "Not next to this one",
        };
        let size = facts.size_words(&place.device);
        let detail = if is_self {
            match &size {
                Some(size) => format!("This computer · {size}"),
                None => "This computer".to_string(),
            }
        } else if paired.is_none() {
            "Not connected to this one".to_string()
        } else if online {
            where_it_is.to_string()
        } else {
            format!("{where_it_is} · offline")
        };
        let name = paired.map_or(place.name.as_str(), |p| p.name.as_str());
        let (x, y, width, height) = grid.tile(place.col, place.row, drawn, slide);
        let screens = facts
            .device_info(&place.device)
            .filter(|_| !is_self)
            .map(|info| match &size {
                Some(size) => format!("{size} · {}", describe_screens(info)),
                None => describe_screens(info),
            })
            .unwrap_or_default();
        tiles.push(MachineBox {
            id: place.device.to_hex().into(),
            name: if is_self {
                facts.info.name.as_str()
            } else {
                name
            }
            .into(),
            detail: detail.into(),
            screens: screens.into(),
            x,
            y,
            width,
            height,
            is_self,
            online,
            placed: true,
        });
    }
    let mut unplaced_x = 12.0;
    for peer in facts.peers {
        if facts.layout.place_of(&peer.id).is_some() {
            continue;
        }
        let live = facts.connections.iter().find(|c| c.id == peer.id);
        let (w, h) = live.map_or(UNKNOWN_TILE, |c| tile_size(logical_size(&c.device)));
        let h = h.min(UNPLACED_ROW - 10.0);
        tiles.push(MachineBox {
            id: peer.id.to_hex().into(),
            name: peer.name.as_str().into(),
            detail: if live.is_some() {
                "Not placed"
            } else {
                "Not placed · offline"
            }
            .into(),
            screens: live
                .map_or_else(String::new, |c| describe_screens(&c.device))
                .into(),
            x: unplaced_x,
            y: CANVAS.1 - h - 6.0,
            width: w,
            height: h,
            is_self: false,
            online: live.is_some(),
            placed: false,
        });
        unplaced_x += w + 8.0;
    }
    tiles
}

/// A computer whose desktop doesn't say how big its screen is, so someone can
/// pick it.
#[derive(Default, Clone, PartialEq)]
struct SizePick {
    /// Empty when there is none.
    id: String,
    name: String,
    detail: String,
    /// Index into `SIZE_CHOICES`, or -1.
    current: i32,
}

fn size_pick(facts: &MapFacts) -> SizePick {
    let pickable = facts.layout.places.iter().find(|place| {
        let unknown = facts.desks.get(&place.device).is_some_and(|d| !d.measured);
        (unknown || place.inches.is_some()) && facts.device_info(&place.device).is_some()
    });
    let Some(place) = pickable else {
        return SizePick::default();
    };
    let Some(info) = facts.device_info(&place.device) else {
        return SizePick::default();
    };
    let current = place
        .inches
        .and_then(|inches| {
            SIZE_CHOICES
                .iter()
                .position(|(choice, _)| (choice - inches).abs() < 0.05)
        })
        .map_or(-1, |i| i as i32);
    let whose = if place.device == facts.me {
        "This computer's desktop"
    } else {
        "Its desktop"
    };
    SizePick {
        id: place.device.to_hex(),
        name: if place.device == facts.me {
            facts.info.name.clone()
        } else {
            place.name.clone()
        },
        detail: format!(
            "{} · {}. {whose} doesn't report the screen's size, so pick it, and the pointer \
             moves the same distance here as everywhere else.",
            info.os,
            describe_screens(info)
        ),
        current,
    }
}

/// Where the pointer crosses between neighbors on the map: the stretch of the
/// edge they share.
fn crossing_marks(facts: &MapFacts, tiles: &[MachineBox]) -> Vec<CrossingMark> {
    let tile = |device: &DeviceId| {
        let hex = device.to_hex();
        tiles.iter().find(|t| t.placed && t.id.as_str() == hex)
    };
    let mut marks = Vec::new();
    for place in &facts.layout.places {
        let Some(here) = tile(&place.device) else {
            continue;
        };
        let edges = facts.layout.edges(&place.device);
        if let Some(there) = edges.get(&Edge::Right).and_then(tile) {
            let (top, bottom) = (
                here.y.max(there.y),
                (here.y + here.height).min(there.y + there.height),
            );
            if bottom - top > 4.0 {
                marks.push(CrossingMark {
                    x: (here.x + here.width + there.x) / 2.0 - 1.5,
                    y: top + 2.0,
                    width: 3.0,
                    height: bottom - top - 4.0,
                });
            }
        }
        if let Some(there) = edges.get(&Edge::Bottom).and_then(tile) {
            let (left, right) = (
                here.x.max(there.x),
                (here.x + here.width).min(there.x + there.width),
            );
            if right - left > 4.0 {
                marks.push(CrossingMark {
                    x: left + 2.0,
                    y: (here.y + here.height + there.y) / 2.0 - 1.5,
                    width: right - left - 4.0,
                    height: 3.0,
                });
            }
        }
    }
    marks
}

fn device_id(hex: &str) -> Option<DeviceId> {
    DeviceId::try_from(hex.to_string()).ok()
}

fn describe_pair_error(error: &NetError) -> String {
    match error {
        NetError::PairingDeclined { by_peer: true } => {
            "The other computer cancelled, so they aren't connected.".to_string()
        }
        NetError::PairingDeclined { by_peer: false } => {
            "Cancelled, so they aren't connected.".to_string()
        }
        NetError::Connection(_) => format!(
            "Couldn't reach it. Check that DeskMesh is open there and that its firewall allows UDP port {}.",
            deskmesh_net::DEFAULT_PORT
        ),
        other => other.to_string(),
    }
}

/// Without its permissions the app can't share anything, and sharing can only
/// start with a fresh process. So this restarts it as soon as they are granted,
/// rather than leave someone wondering why the switches had no effect. Each
/// check is a new process, because a running one may not see a new permission.
fn restart_when_permitted(shared: Arc<Shared>) {
    std::thread::spawn(move || {
        let Ok(exe) = std::env::current_exe() else {
            return;
        };
        // A Mac's permissions can be granted at any time. A Linux desktop that
        // doesn't offer what's needed a minute after starting never will.
        let mut checks_left = if cfg!(target_os = "macos") {
            u32::MAX
        } else {
            30
        };
        while checks_left > 0 {
            checks_left -= 1;
            std::thread::sleep(Duration::from_secs(2));
            // The first-run steps restart the app themselves when they finish.
            if shared.state().setup.is_some() {
                continue;
            }
            let granted = std::process::Command::new(&exe)
                .arg("permissions-check")
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            if granted {
                restart(&shared);
                return;
            }
        }
    });
}

/// Sends what the input backends note about the desktop to the log file. They
/// would otherwise go to standard error, which nobody sees when the app is
/// started from the menu or at login.
fn log_platform_notes() {
    let folder = deskmesh_net::config_dir();
    let _ = std::fs::create_dir_all(&folder);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(folder.join("deskmesh.log"));
    let Ok(file) = file else {
        return;
    };
    let file = Mutex::new(file);
    let started = Instant::now();
    deskmesh_platform::on_note(move |line| {
        eprintln!("{line}");
        let mut file = file.lock().unwrap_or_else(PoisonError::into_inner);
        let _ = writeln!(file, "[{:9.2}s] {line}", started.elapsed().as_secs_f64());
    });
    deskmesh_platform::note_network_warnings();
}

/// Started at login, DeskMesh can be up before the desktop is ready to say what
/// screens it has, and sharing can't start without that. This gives it a while.
fn wait_for_the_desktop() {
    if !cfg!(target_os = "linux") {
        return;
    }
    for _ in 0..30 {
        if deskmesh_platform::permissions().all_granted() && deskmesh_platform::screens().is_ok() {
            return;
        }
        std::thread::sleep(Duration::from_secs(1));
    }
}

/// What to start to open this app: on Windows, the starter next to it if it
/// was installed, so no console window flashes.
/// Set once the other computers have been told this one is going.
static SAID_GOODBYE: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Set once the copy that replaces this one has been started.
static NEW_COPY_STARTED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Set when the copy that replaces this one should start without a window.
static RESTART_HIDDEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// How long the window's loop gets to end before this copy ends without it.
const RESTART_WITHIN: Duration = Duration::from_secs(5);

/// Ends this copy and starts it again, as after an update. Asking the window's
/// loop to end isn't always enough: on a Mac that started at login with no
/// window, the loop went on for 17 minutes. So after a few seconds the
/// goodbye is said and the new copy started from here.
fn restart(shared: &Arc<Shared>) {
    shared.state().relaunch = true;
    let _ = slint::invoke_from_event_loop(|| {
        let _ = slint::quit_event_loop();
    });
    let shared = Arc::clone(shared);
    std::thread::spawn(move || {
        std::thread::sleep(RESTART_WITHIN);
        // Usually the process has ended by now. Still here, either the loop
        // never ended or something after it hangs; this copy ends either way.
        crate::agent::stop_all();
        if !SAID_GOODBYE.swap(true, std::sync::atomic::Ordering::SeqCst) {
            shared
                .log()
                .write("the window didn't close to restart, so this copy ends by itself");
            if let Some(kvm) = &shared.kvm {
                kvm.stop();
            }
            std::thread::sleep(Duration::from_millis(100));
            shared.node.shutdown();
            std::thread::sleep(Duration::from_millis(300));
        }
        if let Err(e) = start_new_copy() {
            shared
                .log()
                .write(&format!("couldn't start the new copy: {e}"));
        }
        std::process::exit(0);
    });
}

/// How often to check that the other computers can still be reached.
#[cfg(target_os = "macos")]
const LAN_CHECK_EVERY: Duration = Duration::from_secs(15);
/// How long no computer may be connected before the probe is tried.
#[cfg(target_os = "macos")]
const LAN_UNREACHABLE_FOR: Duration = Duration::from_secs(60);
/// The least time between two restarts for a blocked local network.
#[cfg(target_os = "macos")]
const LAN_RESTART_EVERY: Duration = Duration::from_secs(30 * 60);

/// What to do after a check of the local network.
#[cfg(target_os = "macos")]
#[derive(Debug, PartialEq, Eq)]
enum LanStep {
    Wait,
    Restart,
    Tell,
}

/// A blocked probe has to repeat once, to rule out a passing failure. Then a
/// restart is tried, but not more than once in half an hour, so a block that a
/// restart doesn't fix ends in a message and not in a loop.
#[cfg(target_os = "macos")]
fn after_check(
    blocked_in_a_row: u32,
    last_restart: Option<std::time::SystemTime>,
    now: std::time::SystemTime,
) -> LanStep {
    if blocked_in_a_row < 2 {
        return LanStep::Wait;
    }
    match last_restart {
        None => LanStep::Restart,
        Some(at) => match now.duration_since(at) {
            Ok(ago) if ago >= LAN_RESTART_EVERY => LanStep::Restart,
            _ => LanStep::Tell,
        },
    }
}

/// macOS can give the Local Network permission to another copy of DeskMesh
/// while this one runs. Every send then fails with "no route to host" until
/// the process is new. So when paired computers stay unreachable and the probe
/// says macOS is the cause, this restarts, once in a while.
#[cfg(target_os = "macos")]
fn restart_when_local_network_blocked(
    shared: Arc<Shared>,
    refresh: Arc<dyn Fn() + Send + Sync>,
    hidden: bool,
) {
    std::thread::spawn(move || {
        let marker = deskmesh_net::config_dir().join("local-network-restart");
        let mut unreachable_since: Option<Instant> = None;
        let mut blocked_in_a_row = 0;
        loop {
            std::thread::sleep(LAN_CHECK_EVERY);
            if shared.state().setup.is_some() || shared.node.peers().is_empty() {
                continue;
            }
            if !shared.node.connections().is_empty() {
                unreachable_since = None;
                blocked_in_a_row = 0;
                continue;
            }
            let since = *unreachable_since.get_or_insert_with(Instant::now);
            if since.elapsed() < LAN_UNREACHABLE_FOR {
                continue;
            }
            let blocked = if std::env::var_os("DESKMESH_PRETEND_LAN_BLOCKED").is_some() {
                Some(true)
            } else {
                deskmesh_net::local_network_blocked()
            };
            if blocked == Some(true) {
                blocked_in_a_row += 1;
            } else {
                blocked_in_a_row = 0;
            }
            let now = std::time::SystemTime::now();
            let last_restart = std::fs::read_to_string(&marker)
                .ok()
                .and_then(|text| text.trim().parse::<u64>().ok())
                .map(|secs| std::time::UNIX_EPOCH + Duration::from_secs(secs));
            match after_check(blocked_in_a_row, last_restart, now) {
                LanStep::Wait => {}
                LanStep::Restart => {
                    let secs = now
                        .duration_since(std::time::UNIX_EPOCH)
                        .map_or(0, |d| d.as_secs());
                    let _ = deskmesh_net::write_atomic(&marker, secs.to_string().as_bytes());
                    shared.log().write(
                        "macOS stopped DeskMesh from reaching the local network, so it restarts",
                    );
                    RESTART_HIDDEN.store(hidden, std::sync::atomic::Ordering::SeqCst);
                    restart(&shared);
                    return;
                }
                LanStep::Tell => {
                    shared.log().write(
                        "macOS still stops DeskMesh from reaching the local network after a restart",
                    );
                    shared.state().notice = Some(
                        "macOS isn't letting DeskMesh reach the other computers. Turn on DeskMesh in System Settings > Privacy & Security > Local Network, then quit and reopen DeskMesh.".to_string(),
                    );
                    schedule_refresh(&refresh);
                    return;
                }
            }
        }
    });
}

/// Writes to the log where another DeskMesh.app is on this Mac, if one is. macOS
/// can give the Local Network permission to that copy instead of this one.
#[cfg(target_os = "macos")]
fn log_other_copies(shared: Arc<Shared>) {
    // A test copy runs next to the real one on purpose.
    if std::env::var_os("DESKMESH_CONFIG_DIR").is_some() {
        return;
    }
    std::thread::spawn(move || {
        let Ok(output) = std::process::Command::new("/usr/bin/mdfind")
            .arg("kMDItemCFBundleIdentifier == 'app.deskmesh.DeskMesh'")
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
        else {
            return;
        };
        let own = this_app_bundle();
        for path in String::from_utf8_lossy(&output.stdout).lines() {
            let path = path.trim();
            if path.is_empty()
                || own
                    .as_deref()
                    .is_some_and(|own| own == std::path::Path::new(path))
                || path.contains("/.Trash/")
                || path.contains(".DeskMesh-old.app")
                || path.contains(".DeskMesh-update")
            {
                continue;
            }
            shared.log().write(&format!(
                "another copy of DeskMesh is at {path}. macOS can give the Local Network permission to that copy instead of this one, so delete it if DeskMesh loses the other computers after a restart."
            ));
        }
    });
}

/// Starts the copy that replaces this one, once.
fn start_new_copy() -> std::io::Result<()> {
    if NEW_COPY_STARTED.swap(true, std::sync::atomic::Ordering::SeqCst) {
        return Ok(());
    }
    single_instance::stop_answering();
    // macOS refuses to run a just-installed app that isn't signed by a known
    // developer when this copy starts it directly, but lets it start the way
    // Finder does.
    #[cfg(target_os = "macos")]
    if let Some(app) = this_app_bundle() {
        let mut open = std::process::Command::new("/usr/bin/open");
        open.arg("-n");
        // A copy started this way doesn't get this one's surroundings, and
        // a test copy has to keep its own settings folder.
        for (name, value) in std::env::vars_os() {
            if name.to_string_lossy().starts_with("DESKMESH_") {
                let mut pair = name;
                pair.push("=");
                pair.push(value);
                open.arg("--env").arg(pair);
            }
        }
        open.arg(app);
        if RESTART_HIDDEN.load(std::sync::atomic::Ordering::SeqCst) {
            // Everything after --args goes to the app, so this stays last.
            open.arg("--args").arg("--hidden");
        }
        open.stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()?;
        return Ok(());
    }
    let mut starter = std::process::Command::new(app_starter()?);
    if RESTART_HIDDEN.load(std::sync::atomic::Ordering::SeqCst) {
        starter.arg("--hidden");
    }
    starter
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()?;
    Ok(())
}

/// The DeskMesh.app this program runs from, if it runs from one.
#[cfg(target_os = "macos")]
fn this_app_bundle() -> Option<std::path::PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let app = exe.parent()?.parent()?.parent()?;
    (app.extension()? == "app").then(|| app.to_path_buf())
}

fn app_starter() -> std::io::Result<std::path::PathBuf> {
    let mut exe = std::env::current_exe()?;
    // Installing a new version replaces the file this copy is running from.
    if let Some(path) = exe
        .to_str()
        .and_then(|path| path.strip_suffix(" (deleted)"))
    {
        exe = path.into();
    }
    let starter = exe.with_file_name("deskmesh-start.exe");
    Ok(if starter.exists() { starter } else { exe })
}

/// Whether this is the copy the user installed, not one being tested or
/// built: tests give their own settings folder, and builds run from the
/// project's target or dist folders.
fn installed_copy() -> bool {
    if std::env::var_os("DESKMESH_CONFIG_DIR").is_some() {
        return false;
    }
    std::env::current_exe().is_ok_and(|exe| {
        let path = exe.to_string_lossy().replace('\\', "/");
        !path.contains("/target/") && !path.contains("/dist/")
    })
}

fn autostart() -> Option<AutoLaunch> {
    let starter = app_starter().ok()?;
    let starter = starter.to_str()?;
    // The Windows login entry is one command line, and Program Files has a
    // space in it.
    let path = if cfg!(windows) {
        format!("\"{starter}\"")
    } else {
        starter.to_string()
    };
    AutoLaunchBuilder::new()
        .set_args(&["--hidden"])
        .set_app_name("DeskMesh")
        .set_app_path(&path)
        .set_macos_launch_mode(auto_launch::MacOSLaunchMode::LaunchAgent)
        .build()
        .ok()
}

/// Asks the window, from any thread, to show the latest state.
fn schedule_refresh(refresh: &Arc<dyn Fn() + Send + Sync>) {
    let refresh = Arc::clone(refresh);
    let _ = slint::invoke_from_event_loop(move || refresh());
}

fn on_event(shared: &Shared, event: KvmEvent) {
    shared.log().record(&event);
    let mut state = shared.state();
    match event {
        KvmEvent::Mode(mode) => state.mode = Some(mode),
        KvmEvent::Notice(notice) => state.notice = notice,
        KvmEvent::PeerStatus(..) | KvmEvent::ClipboardStatus(..) | KvmEvent::Log(_) => {}
        KvmEvent::Info(text) => state.info = Some((text, Instant::now())),
        KvmEvent::Node(NodeEvent::Discovered { found, .. }) => {
            state.nearby.insert(found.id, found);
        }
        KvmEvent::Node(NodeEvent::Lost { id }) => {
            state.nearby.remove(&id);
        }
        KvmEvent::Node(NodeEvent::PairingRequest(prompt)) => {
            state.pairing_from_here = !prompt.incoming;
            let view = PairView {
                name: prompt.device.name.clone(),
                os: prompt.device.os.clone(),
                ..PairView::default()
            };
            if !prompt.incoming {
                // Clicking Connect was the answer on this side.
                state.pair = PairView {
                    stage: "waiting".into(),
                    ..view
                };
                prompt.answer(true);
            } else if state.prompt.is_some() {
                // One at a time, so a burst of requests can't hide one.
                prompt.answer(false);
            } else {
                let seconds = ACCEPT_AFTER.as_secs() as i32;
                state.pair = PairView {
                    stage: "incoming".into(),
                    seconds,
                    ..view
                };
                state.prompt_deadline = Some(Instant::now() + ACCEPT_AFTER);
                state.prompt = Some(prompt);
            }
        }
        KvmEvent::Node(NodeEvent::Paired { peer }) => {
            if state.pairing_from_here {
                state.pair = PairView {
                    stage: "done".into(),
                    name: peer.name.clone(),
                    os: peer.os.clone(),
                    message: "It connects by itself from now on, whenever both computers are on this network.".into(),
                    ..PairView::default()
                };
            } else {
                // Nobody may be at this computer, so nothing waits to be closed.
                state.pair = PairView::default();
                if std::mem::take(&mut state.accepted_unattended) {
                    // Nobody confirmed this one, so it can't read what's copied
                    // here until someone has seen it happened.
                    shared.node.set_permissions(
                        &peer.id,
                        PeerPermissions {
                            clipboard_send: false,
                            ..peer.permissions
                        },
                    );
                    state.held_back.push(peer.id);
                    state.notice = Some(format!(
                        "{} connected by itself after the countdown. Copies aren't sent to it \
                         until you close this message. If you don't recognize it, remove it \
                         under Devices.",
                        peer.name
                    ));
                } else {
                    state.info = Some((format!("Connected to {}.", peer.name), Instant::now()));
                }
            }
        }
        KvmEvent::Node(NodeEvent::Forgotten { id }) => {
            state.layout.remove(&id);
            layout_changed(shared, &mut state);
            netcmd::share_layout(&shared.node, &state.layout);
        }
        KvmEvent::Node(NodeEvent::Connected { id, device, .. }) => {
            // A version warning is over once they connect.
            if state
                .notice
                .as_deref()
                .is_some_and(|n| n.contains("older version"))
            {
                state.notice = None;
            }
            if let Some(desk) = state.desks.get(&shared.node.id()) {
                netcmd::send_size(
                    &shared.node,
                    &id,
                    (desk.width_mm, desk.height_mm, desk.measured),
                );
            }
            if state.layout.include(id, &device.name) {
                layout_changed(shared, &mut state);
                netcmd::share_layout(&shared.node, &state.layout);
            } else {
                update_neighbors(shared, &state);
                netcmd::send_layout(&shared.node, &id, &state.layout);
            }
        }
        KvmEvent::Node(NodeEvent::Disconnected { id, reason, .. }) => {
            state.lost_because.insert(id, reason);
            update_neighbors(shared, &state);
        }
        KvmEvent::Desk {
            width_mm,
            height_mm,
            measured,
        } => {
            let desk = Desk {
                width_mm,
                height_mm,
                measured,
            };
            let me = shared.node.id();
            if state.desks.insert(me, desk) != Some(desk) {
                for connection in shared.node.connections() {
                    netcmd::send_size(
                        &shared.node,
                        &connection.id,
                        (width_mm, height_mm, measured),
                    );
                }
                update_neighbors(shared, &state);
            }
        }
        KvmEvent::PeerSize {
            id,
            width_mm,
            height_mm,
            measured,
        } => {
            let desk = Desk {
                width_mm,
                height_mm,
                measured,
            };
            if state.desks.insert(id, desk) != Some(desk) {
                update_neighbors(shared, &state);
            }
        }
        KvmEvent::PeerPlacement {
            version, places, ..
        } => {
            if state.layout.adopt_details(version, &places) {
                layout_changed(shared, &mut state);
                netcmd::share_layout(&shared.node, &state.layout);
            }
        }
        KvmEvent::PeerArrangement {
            version, places, ..
        } => {
            if state.layout.adopt(version, &places) {
                netcmd::settle_layout(&shared.node, &mut state.layout, &shared.info.name);
                layout_changed(shared, &mut state);
                netcmd::share_layout(&shared.node, &state.layout);
            }
        }
        KvmEvent::Node(NodeEvent::Warning(message)) => state.notice = Some(message),
        KvmEvent::Node(_) => {}
    }
}

/// Computers on the network that aren't connected to this one. Every computer
/// found stays in the list underneath, so one that is forgotten comes straight
/// back: it never left the network, so discovery won't report it again.
fn nearby_rows(nearby: &HashMap<DeviceId, Found>, node: &Node) -> Vec<NearbyRow> {
    nearby
        .values()
        .filter(|f| !node.is_paired(&f.id))
        .map(|f| NearbyRow {
            id: f.id.to_hex().into(),
            name: f.name.as_str().into(),
            os: f.os.as_str().into(),
            address: f
                .addresses
                .first()
                .map(ToString::to_string)
                .unwrap_or_default()
                .into(),
        })
        .collect()
}

/// Saves the layout and starts using it.
fn layout_changed(shared: &Shared, state: &mut UiState) {
    let saved = state
        .layout
        .save(&Layout::path_in(&deskmesh_net::config_dir()));
    state.layout_note = match saved {
        Ok(()) => reach_sentence(&state.layout, &shared.node.id()),
        Err(e) => format!("Could not save the layout: {e}"),
    };
    update_neighbors(shared, state);
}

/// In plain words, where the pointer goes from this computer.
fn reach_sentence(layout: &Layout, me: &DeviceId) -> String {
    let edges = layout.edges(me);
    let name_at = |edge| {
        edges
            .get(&edge)
            .and_then(|device| layout.place_of(device))
            .map(|place| place.name.as_str())
    };
    let parts: Vec<String> = [
        (Edge::Left, "left"),
        (Edge::Right, "right"),
        (Edge::Top, "up"),
        (Edge::Bottom, "down"),
    ]
    .into_iter()
    .filter_map(|(edge, words)| name_at(edge).map(|name| format!("{words} to reach {name}")))
    .collect();
    if parts.is_empty() {
        "Saved on your computers. The pointer doesn't cross anywhere from this one yet.".to_string()
    } else {
        format!(
            "Saved on your computers. Move the pointer {}.",
            parts.join(", ")
        )
    }
}

/// Tells sharing which computers the pointer can reach from here right now,
/// and how their screens line up with this one at real size.
fn update_neighbors(shared: &Shared, state: &UiState) {
    if let Some(kvm) = &shared.kvm {
        let me = shared.node.id();
        let connected: Vec<DeviceId> = shared.node.connections().iter().map(|c| c.id).collect();
        let edges = state.layout.edges_among(&me, &connected);
        let sizes: HashMap<DeviceId, (f64, f64)> = state
            .desks
            .iter()
            .map(|(id, desk)| (*id, (desk.width_mm, desk.height_mm)))
            .collect();
        let reach = state
            .layout
            .reaches(&me, &edges, &sizes)
            .into_iter()
            .filter_map(|(edge, reach)| edges.get(&edge).map(|to| (edge, (*to, reach))))
            .collect();
        kvm.set_layout(edges);
        kvm.set_reach(reach);
        kvm.set_screen_inches(state.layout.place_of(&me).and_then(|p| p.inches));
    }
}

/// Lets a request from another computer through once its countdown ends.
fn tick_pairing(shared: &Shared) {
    let mut state = shared.state();
    let Some(deadline) = state.prompt_deadline else {
        return;
    };
    let left = deadline.saturating_duration_since(Instant::now());
    if left.is_zero() {
        state.prompt_deadline = None;
        // With prompts on, a computer that connects can run Claude Code here,
        // so someone has to be here to say yes.
        if crate::agent::AgentSettings::load().enabled {
            if let Some(prompt) = state.prompt.take() {
                prompt.answer(false);
            }
            shared.log().write(
                "a request to connect ran out: prompts for Claude Code are on, so it needs a click",
            );
            state.pair.stage = "failed".into();
            state.pair.message =
                "Prompts for Claude Code are on here, so a computer only connects \
                                  when someone clicks Connect now. Try again from there."
                    .into();
            return;
        }
        if let Some(prompt) = state.prompt.take() {
            prompt.answer(true);
            state.accepted_unattended = true;
            shared
                .log()
                .write("connected by itself when the countdown ended");
        }
        state.pair.stage = "waiting".into();
    } else {
        state.pair.seconds = left.as_secs() as i32 + 1;
    }
}

fn set_sharing(shared: &Shared, on: bool) {
    shared.state().sharing = on;
    if let Some(kvm) = &shared.kvm {
        kvm.set_paused(!on);
    }
}

/// Shows the window and draws it. A request to draw made while the window is
/// opening gets lost, and a page with nothing changing on it makes no other.
fn show_window(window: &AppWindow) {
    let _ = window.show();
    deskmesh_platform::bring_to_front();
    for delay in [50, 300] {
        let weak = window.as_weak();
        slint::Timer::single_shot(Duration::from_millis(delay), move || {
            if let Some(window) = weak.upgrade() {
                window.window().request_redraw();
            }
        });
    }
}

/// Runs the app until the user quits. `hidden` is for starting at login, when
/// the window only opens if something needs doing.
pub fn run(hidden: bool) -> Result<()> {
    deskmesh_platform::hide_own_console();
    if single_instance::show_running_copy() {
        return Ok(());
    }
    log_platform_notes();
    if hidden {
        wait_for_the_desktop();
    }
    // The network and the engine run on these threads, and the pointer and keys
    // pass through them. Slow jobs put themselves back behind other work.
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .on_thread_start(deskmesh_platform::prioritize_this_thread)
        .build()?;
    let _guard = runtime.enter();
    deskmesh_platform::stay_responsive();
    // On a computer short of memory, the system would otherwise put DeskMesh
    // into swap while it rests, and the pointer would wait to get it back.
    deskmesh_platform::keep_in_memory();

    let dir = deskmesh_net::config_dir();
    let options = Options::defaults();
    let port = options.port;
    let (node, events) = match Node::start(netcmd::node_config(&options)) {
        Ok(started) => started,
        Err(error) => {
            // Opened twice at once, the other copy has the port but may not be
            // listening for this request yet. Started by a copy that is just
            // closing, to restart, that one still has the port for a moment.
            let mut started = Err(error);
            for _ in 0..20 {
                std::thread::sleep(Duration::from_millis(250));
                if single_instance::show_running_copy() {
                    return Ok(());
                }
                started = Node::start(netcmd::node_config(&options));
                if started.is_ok() {
                    break;
                }
            }
            started?
        }
    };
    let info = netcmd::device_info();
    let layout = Layout::load(&Layout::path_in(&dir), node.id(), &info.name)?;
    // DESKMESH_NO_SHARING opens the app without its keyboard and mouse
    // hooks, for looking at its windows beside a copy that is in use.
    let sharing = std::env::var_os("DESKMESH_NO_SHARING").is_none();
    let (kvm, mut out) =
        netcmd::start_sharing(&node, events, layout.edges(&node.id()), sharing, false)?;

    let mut saved = Settings::load();
    // A version being installed at the last stop: this is how it went.
    let update_stage = match saved.updating_to.take() {
        Some(version) => {
            let _ = saved.save();
            if version == env!("CARGO_PKG_VERSION") {
                updates::clean_up();
                UpdateStage::Done(version)
            } else {
                UpdateStage::Failed
            }
        }
        None => {
            updates::clean_up();
            UpdateStage::Idle
        }
    };
    let clipboard_enabled = !saved.clipboard_off;
    let clipboard_max_mb = saved
        .clipboard_max_mb
        .unwrap_or((clipboard_sync::DEFAULT_MAX_BYTES / MB) as u32);
    if let Some(kvm) = &kvm {
        kvm.set_clipboard(clipboard_enabled, clipboard_max_mb as usize * MB);
    }
    let login_item = autostart();
    let start_at_login = login_item
        .as_ref()
        .is_some_and(|a| a.is_enabled().unwrap_or(false));
    // An entry from an older version opens the window at every login. Only
    // an installed copy rewrites it: the entry names the program that writes
    // it, and a test or development copy would take over the login.
    if start_at_login
        && installed_copy()
        && let Some(item) = &login_item
    {
        let _ = item.enable();
    }
    let layout_note = reach_sentence(&layout, &node.id());
    let shared = Arc::new(Shared {
        node: node.clone(),
        kvm,
        state: Mutex::new(UiState {
            layout,
            layout_note,
            update_stage,
            sharing: true,
            this_name: info.name.clone(),
            start_at_login,
            clipboard_enabled,
            clipboard_max_mb,
            swap_ctrl_cmd: saved.swap_ctrl_cmd,
            edge_delay_ms: saved
                .edge_delay_ms
                .unwrap_or(crate::settings::DEFAULT_EDGE_DELAY_MS),
            reverse_scroll: saved.reverse_scroll,
            check_updates: !saved.no_update_check,
            pointer_speed_percent: saved.pointer_speed_percent.unwrap_or(100),
            ..UiState::default()
        }),
        autostart: login_item,
        port,
        info,
        log: Mutex::new(AppLog::open()),
    });

    // A copy started without sharing on purpose stays that way: restarting it
    // to start sharing would only start it without sharing again, every two
    // seconds.
    if shared.kvm.is_none() && sharing {
        // On Linux too: started at login, the desktop may only be ready later.
        restart_when_permitted(Arc::clone(&shared));
        if !cfg!(target_os = "macos") {
            shared.state().notice = Some(
                "This Linux desktop doesn't offer what DeskMesh needs to share the keyboard and mouse. It needs an X11 session, or GNOME 45 or KDE Plasma 6.1 or newer.".to_string(),
            );
        }
    }

    let window = AppWindow::new()?;
    set_versions(&window);
    let mut settings = Settings::load();
    if !settings.setup_done {
        if node.peers().is_empty() {
            shared.state().setup = Some(0);
            window
                .global::<Backend>()
                .set_setup_name(shared.info.name.as_str().into());
        } else {
            settings.setup_done = true;
            let _ = settings.save();
        }
    }
    let last_view = Rc::new(std::cell::RefCell::new(View::default()));
    let tray: Rc<std::cell::RefCell<Option<Tray>>> = Rc::default();
    let panel = Rc::new(crate::panel::Panel::new()?);

    // Closing the window leaves DeskMesh running, tray or not. Opening the app
    // again shows this copy, and Settings has a way to quit.
    window
        .window()
        .on_close_requested(|| slint::CloseRequestResponse::HideWindow);

    // Refreshing from another thread goes through the event loop.
    let refresh: Arc<dyn Fn() + Send + Sync> = {
        let weak = window.as_weak();
        let shared = Arc::clone(&shared);
        Arc::new(move || {
            let weak = weak.clone();
            let shared = Arc::clone(&shared);
            let _ = slint::invoke_from_event_loop(move || {
                REFRESH.with(|f| {
                    if let (Some(f), Some(_)) = (f.borrow().as_ref(), weak.upgrade()) {
                        f(&shared);
                    }
                });
            });
        })
    };
    {
        let weak = window.as_weak();
        let last_view = Rc::clone(&last_view);
        let tray = Rc::clone(&tray);
        let panel = Rc::clone(&panel);
        REFRESH.with(|f| {
            *f.borrow_mut() = Some(Box::new(move |shared: &Shared| {
                let view = build_view(shared);
                let Some(window) = weak.upgrade() else { return };
                let mut last = last_view.borrow_mut();
                if view != *last {
                    apply(&window, &view, &last);
                    apply_panel(panel.window(), &view, &last);
                    *last = view.clone();
                }
                if let Some(tray) = tray.borrow().as_ref() {
                    tray.update(
                        format!("{} · {}", view.summary, view.mode_text),
                        view.sharing,
                        view.update_tray.clone(),
                        view.panel_rows
                            .iter()
                            .map(|row| format!("{} · {}", row.name, row.state))
                            .collect(),
                    );
                }
                HELPER.with(|slot| {
                    if let Some(helper) = slot.borrow().as_ref() {
                        helper.set_state(panel_state(&view));
                    }
                });
            }));
        });
    }

    connect_callbacks(&window, &shared, &refresh);
    connect_panel(&panel, &window, &shared, &refresh);
    PANEL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&panel)));
    // Tests only: opens the tray panel near the top right, as a click on the
    // icon would, to check the real window.
    if std::env::var_os("DESKMESH_TEST_PANEL").is_some() {
        let panel = Rc::clone(&panel);
        slint::Timer::single_shot(Duration::from_millis(800), move || {
            panel.toggle(Some((1700.0, 0.0, 44.0, 44.0)));
        });
    }

    {
        let weak = window.as_weak();
        // Only a convenience: without it, a second copy just can't reach this one.
        let _ = single_instance::listen(move || {
            let _ = weak.upgrade_in_event_loop(|window| show_window(&window));
        });
    }

    {
        let shared = Arc::clone(&shared);
        let refresh = Arc::clone(&refresh);
        let weak = window.as_weak();
        let hub = crate::viewers::start(node.clone(), shared.info.screens.clone());
        let agents = crate::agent::start(node.clone());
        // Watch windows here are view only: sharing is never told where their
        // pictures are, and they send no input of their own. The pointer gets
        // to a watched computer the usual way, over the edge of a screen.
        if let Some(kvm) = &shared.kvm {
            // Older versions watching this computer can still move the
            // pointer into one of its windows, as before.
            kvm.set_window_frame(deskmesh_watch::window_frame);
            hub.tell_watched_to(Box::new(kvm.watched_setter()));
        }
        runtime.spawn(async move {
            while let Some(event) = out.recv().await {
                // Watching and being watched take their own events. Some,
                // like a window list, change the Watch page.
                let event = match event {
                    KvmEvent::Node(event) => match hub.on_event(event) {
                        Some(event) => match agents.on_event(event) {
                            Some(event) => KvmEvent::Node(event),
                            None => continue,
                        },
                        None => {
                            refresh();
                            continue;
                        }
                    },
                    other => other,
                };
                // Someone needs to see this, even with the window in the tray.
                if matches!(&event, KvmEvent::Node(NodeEvent::PairingRequest(p)) if p.incoming) {
                    let _ = weak.upgrade_in_event_loop(|window| show_window(&window));
                }
                on_event(&shared, event);
                refresh();
            }
        });
    }

    // Ctrl+C in a terminal quits cleanly, like Quit in the tray menu.
    runtime.spawn(async {
        if tokio::signal::ctrl_c().await.is_ok() {
            let _ = slint::quit_event_loop();
        }
    });
    // So does the system asking it to quit, as Linux does before shutting down
    // or logging out. The goodbye is said right here, because by then the
    // desktop may be gone and the window's own loop with it.
    #[cfg(unix)]
    {
        let stop = shared.kvm.as_ref().map(|kvm| kvm.stopper());
        let node = node.clone();
        runtime.spawn(async move {
            use tokio::signal::unix::{SignalKind, signal};
            let (Ok(mut quit), Ok(mut hung_up)) = (
                signal(SignalKind::terminate()),
                signal(SignalKind::hangup()),
            ) else {
                return;
            };
            tokio::select! {
                _ = quit.recv() => {}
                _ = hung_up.recv() => {}
            }
            if !SAID_GOODBYE.swap(true, std::sync::atomic::Ordering::SeqCst) {
                if let Some(stop) = &stop {
                    stop();
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
                node.finish().await;
            }
            let _ = slint::quit_event_loop();
            // If the window's loop is past answering, end anyway.
            tokio::time::sleep(Duration::from_secs(2)).await;
            std::process::exit(0);
        });
    }
    // Windows ends the process right after saying it's shutting down, so the
    // goodbye has to be said then. Otherwise a computer this one controls stays
    // held until the process is gone.
    {
        let stop = shared.kvm.as_ref().map(|kvm| kvm.stopper());
        let node = node.clone();
        let handle = runtime.handle().clone();
        deskmesh_platform::on_session_end(move || {
            if SAID_GOODBYE.swap(true, std::sync::atomic::Ordering::SeqCst) {
                return;
            }
            if let Some(stop) = &stop {
                stop();
            }
            handle.block_on(node.finish());
        });
    }

    let ticker = slint::Timer::default();
    {
        let refresh = Arc::clone(&refresh);
        let shared = Arc::clone(&shared);
        let weak = window.as_weak();
        let ticks = std::cell::Cell::new(0u32);
        ticker.start(
            slint::TimerMode::Repeated,
            Duration::from_secs(1),
            move || {
                tick_pairing(&shared);
                refresh();
                // The Watch page keeps its window lists fresh while it shows.
                ticks.set(ticks.get().wrapping_add(1));
                if ticks.get().is_multiple_of(WINDOW_LIST_EVERY)
                    && weak
                        .upgrade()
                        .is_some_and(|w| w.window().is_visible() && w.get_pane() == WATCH_PANE)
                {
                    ask_for_windows(&shared);
                }
            },
        );
    }

    // The tray icon has to be created once the event loop is running.
    {
        let tray_slot = Rc::clone(&tray);
        let weak = window.as_weak();
        let shared = Arc::clone(&shared);
        let shared_for_helper = Arc::clone(&shared);
        let refresh = Arc::clone(&refresh);
        slint::Timer::single_shot(Duration::from_millis(50), move || {
            let on_tray: OnTray = {
                let tray = Rc::clone(&tray_slot);
                let refresh = Arc::clone(&refresh);
                Rc::new(move |action| match action {
                    TrayAction::Panel(spot) => {
                        let helper = HELPER.with(|slot| slot.borrow().clone());
                        if let Some(helper) = helper {
                            if !helper.toggle(spot) {
                                panel_unavailable(&shared, &tray);
                            }
                            return;
                        }
                        PANEL.with(|slot| {
                            if let Some(panel) = slot.borrow().as_ref() {
                                panel.toggle(spot);
                            }
                        });
                    }
                    TrayAction::Open => {
                        HELPER.with(|slot| slot.borrow().as_ref().map(|h| h.hide()));
                        if let Some(window) = weak.upgrade() {
                            show_window(&window);
                        }
                    }
                    TrayAction::ToggleSharing => {
                        let on = !shared.state().sharing;
                        set_sharing(&shared, on);
                        schedule_refresh(&refresh);
                    }
                    TrayAction::Update => {
                        HELPER.with(|slot| slot.borrow().as_ref().map(|h| h.hide()));
                        if let Some(window) = weak.upgrade() {
                            window.set_pane(0);
                            show_window(&window);
                        }
                        start_update(&shared, &refresh);
                    }
                    TrayAction::Quit => {
                        let _ = slint::quit_event_loop();
                    }
                })
            };
            TRAY_ACTION.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&on_tray)));
            if crate::panel_helper::needed() {
                let (shared, tray) = (Arc::clone(&shared_for_helper), Rc::clone(&tray_slot));
                let helper = Rc::new(crate::panel_helper::Helper::new(move |event| {
                    use crate::panel_helper::HelperEvent;
                    match event {
                        HelperEvent::Action(action) => on_tray(action),
                        HelperEvent::Ready => {
                            HELPER.with(|slot| slot.borrow().as_ref().map(|h| h.worked()));
                        }
                        HelperEvent::Gone => {
                            let helper = HELPER.with(|slot| slot.borrow().clone());
                            if let Some(helper) = helper {
                                helper.ended();
                                if !helper.usable() {
                                    panel_unavailable(&shared, &tray);
                                }
                            }
                        }
                    }
                }));
                HELPER.with(|slot| *slot.borrow_mut() = Some(helper));
            }
            *tray_slot.borrow_mut() = Tray::start(
                |action| {
                    let _ = slint::invoke_from_event_loop(move || {
                        let on_tray = TRAY_ACTION.with(|slot| slot.borrow().clone());
                        if let Some(on_tray) = on_tray {
                            on_tray(action);
                        }
                    });
                },
                crate::panel_helper::menu_on_click(),
            );
            refresh();
        });
    }

    refresh();
    watch_for_updates(Arc::clone(&shared), Arc::clone(&refresh));
    #[cfg(target_os = "macos")]
    if sharing {
        restart_when_local_network_blocked(Arc::clone(&shared), Arc::clone(&refresh), hidden);
        log_other_copies(Arc::clone(&shared));
    }
    let something_needs_doing = {
        let state = shared.state();
        state.setup.is_some() || !deskmesh_platform::permissions().all_granted()
    };
    if !hidden || something_needs_doing {
        window.show()?;
    } else {
        // A window first opened after startup doesn't get its preferred size.
        window
            .window()
            .set_size(slint::LogicalSize::new(WINDOW_SIZE.0, WINDOW_SIZE.1));
    }
    // The window toolkit asks Windows for raw keyboard input while the loop
    // starts, which makes Windows skip our key hook whenever a DeskMesh window
    // is in front. Take that back once the loop is running.
    slint::Timer::single_shot(Duration::ZERO, deskmesh_platform::stop_raw_keyboard_input);
    // Whatever ends the loop, the other computers still get their goodbye.
    let ran = slint::run_event_loop_until_quit();
    // Prompts running for other computers stop, rather than keep the app
    // alive unseen.
    crate::agent::stop_all();

    if !SAID_GOODBYE.swap(true, std::sync::atomic::Ordering::SeqCst) {
        if let Some(kvm) = &shared.kvm {
            kvm.stop();
        }
        std::thread::sleep(Duration::from_millis(100));
        runtime.block_on(node.finish());
    }
    ran?;
    if shared.state().relaunch {
        start_new_copy()?;
    }
    Ok(())
}

type RefreshFn = Box<dyn Fn(&Shared)>;

thread_local! {
    /// The window-side refresh, which only the main thread may run.
    static REFRESH: std::cell::RefCell<Option<RefreshFn>> = const { std::cell::RefCell::new(None) };
    /// The tray panel, which only the main thread may touch.
    static PANEL: std::cell::RefCell<Option<Rc<crate::panel::Panel>>> =
        const { std::cell::RefCell::new(None) };
    /// On Linux with Wayland, the process that draws the panel instead.
    static HELPER: std::cell::RefCell<Option<Rc<crate::panel_helper::Helper>>> =
        const { std::cell::RefCell::new(None) };
    /// What a tray choice does, on the main thread.
    static TRAY_ACTION: std::cell::RefCell<Option<OnTray>> =
        const { std::cell::RefCell::new(None) };
}

/// What a tray choice does.
type OnTray = Rc<dyn Fn(TrayAction)>;

/// Fills the tray panel from the view.
fn apply_panel(panel: &TrayPanel, view: &View, old: &View) {
    panel.set_sharing(view.sharing);
    if view.heading != old.heading {
        panel.set_heading(view.heading.as_str().into());
    }
    if view.heading_detail != old.heading_detail {
        panel.set_heading_detail(view.heading_detail.as_str().into());
    }
    if view.panel_rows != old.panel_rows {
        panel.set_rows(model(&view.panel_rows));
    }
    if view.update_tray != old.update_tray {
        panel.set_update_title(update_title(view).into());
    }
}

/// The panel's line about an update, empty when there is none.
fn update_title(view: &View) -> String {
    view.update_tray
        .strip_prefix("Update to version ")
        .map_or_else(String::new, |version| format!("Version {version} is ready"))
}

/// What the panel drawn by the Linux helper shows.
fn panel_state(view: &View) -> crate::panel_helper::PanelState {
    crate::panel_helper::PanelState {
        scheme: 0,
        sharing: view.sharing,
        heading: view.heading.to_string(),
        detail: view.heading_detail.to_string(),
        update_title: update_title(view),
        rows: view
            .panel_rows
            .iter()
            .map(|row| (row.name.to_string(), row.state.to_string()))
            .collect(),
    }
}

/// The panel can't be shown beside the icon here, so a click opens the menu,
/// which has the same choices.
fn panel_unavailable(shared: &Shared, tray: &std::cell::RefCell<Option<Tray>>) {
    #[cfg(target_os = "linux")]
    if let Some(tray) = tray.borrow().as_ref() {
        tray.use_menu_on_click();
    }
    #[cfg(not(target_os = "linux"))]
    let _ = tray;
    shared
        .log()
        .write("the tray panel couldn't be shown, so a click on the icon now opens the menu");
}

/// Connects the tray panel's buttons.
fn connect_panel(
    panel: &Rc<crate::panel::Panel>,
    window: &AppWindow,
    shared: &Arc<Shared>,
    refresh: &Arc<dyn Fn() + Send + Sync>,
) {
    let p = panel.window();
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        p.on_toggle_sharing(move |on| {
            set_sharing(&shared, on);
            refresh();
        });
    }
    {
        let (panel, weak) = (Rc::downgrade(panel), window.as_weak());
        p.on_open_app(move || {
            if let Some(panel) = panel.upgrade() {
                panel.hide();
            }
            if let Some(window) = weak.upgrade() {
                show_window(&window);
            }
        });
    }
    {
        let (panel, weak) = (Rc::downgrade(panel), window.as_weak());
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        p.on_get_update(move || {
            if let Some(panel) = panel.upgrade() {
                panel.hide();
            }
            if let Some(window) = weak.upgrade() {
                window.set_pane(0);
                show_window(&window);
            }
            start_update(&shared, &refresh);
        });
    }
    {
        let (panel, shared) = (Rc::downgrade(panel), Arc::clone(shared));
        p.on_watch_row(move |row| {
            // Row 0 is this computer; the others follow in the order paired.
            let Some(peer) = usize::try_from(row - 1)
                .ok()
                .and_then(|i| shared.node.peers().get(i).cloned())
            else {
                return;
            };
            if let Some(panel) = panel.upgrade() {
                panel.hide();
            }
            let screens = shared
                .node
                .connections()
                .into_iter()
                .find(|c| c.id == peer.id)
                .map(|c| c.device.screens)
                .unwrap_or_default();
            crate::viewers::watch_main_screen(peer.id, &peer.name, &screens);
        });
    }
    p.on_quit_app(|| {
        let _ = slint::quit_event_loop();
    });
}

fn connect_callbacks(
    window: &AppWindow,
    shared: &Arc<Shared>,
    refresh: &Arc<dyn Fn() + Send + Sync>,
) {
    let b = window.global::<Backend>();

    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_watch_item(move |id, key| {
            watch_from_page(&shared, &id, &key);
            schedule_refresh(&refresh);
        });
    }
    {
        let refresh = Arc::clone(refresh);
        b.on_stop_watching(move |id, key| {
            if let (Some(peer), Some(target)) = (device_id(&id), watch_target(&key)) {
                crate::viewers::stop(peer, target);
            }
            refresh();
        });
    }
    {
        let shared = Arc::clone(shared);
        b.on_watch_page_shown(move || ask_for_windows(&shared));
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_dismiss_notice(move || {
            let mut state = shared.state();
            state.notice = None;
            state.info = None;
            for id in std::mem::take(&mut state.held_back) {
                if let Some(peer) = shared.node.peers().into_iter().find(|p| p.id == id) {
                    shared.node.set_permissions(
                        &id,
                        PeerPermissions {
                            clipboard_send: true,
                            ..peer.permissions
                        },
                    );
                }
            }
            drop(state);
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_copy_address(move || {
            let address = own_address();
            let copied = shared
                .kvm
                .as_ref()
                .and_then(Kvm::clipboard)
                .is_some_and(|board| {
                    board
                        .copy_as_other_app(
                            deskmesh_platform::ClipboardContent::Text(address),
                            false,
                        )
                        .is_ok()
                });
            shared.state().info = Some((
                if copied {
                    "Address copied.".to_string()
                } else {
                    "Couldn't copy it. The address is shown on this page.".to_string()
                },
                Instant::now(),
            ));
            refresh();
        });
    }
    {
        let shared = Arc::clone(shared);
        b.on_open_log(move || {
            let folder = deskmesh_net::config_dir();
            if let Err(e) = open_in_system(&folder.to_string_lossy()) {
                shared.state().info = Some((
                    format!("Couldn't open it. The log is in {}.", folder.display()),
                    Instant::now(),
                ));
                shared
                    .log()
                    .write(&format!("couldn't open the folder: {e}"));
            }
        });
    }
    b.on_quit(|| {
        let _ = slint::quit_event_loop();
    });
    {
        let shared = Arc::clone(shared);
        b.on_restart(move || restart(&shared));
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_update_now(move || {
            let mut state = shared.state();
            if state.update_stage == UpdateStage::Failed {
                state.update_stage = UpdateStage::Idle;
            }
            let has_update = state.update.is_some();
            drop(state);
            if has_update {
                start_update(&shared, &refresh);
            } else {
                // Failed at the last start, so what's on offer isn't known yet.
                let (shared, refresh) = (Arc::clone(&shared), Arc::clone(&refresh));
                std::thread::spawn(move || {
                    check_for_update(&shared, true);
                    start_update(&shared, &refresh);
                    schedule_refresh(&refresh);
                });
            }
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_update_later(move || {
            let mut state = shared.state();
            state.update_later = true;
            if state.update_stage == UpdateStage::Failed {
                state.update_stage = UpdateStage::Idle;
            }
            drop(state);
            refresh();
        });
    }
    {
        let shared = Arc::clone(shared);
        b.on_update_cancel(move || {
            let cancel = shared.state().update_cancel.clone();
            if let Some(cancel) = cancel {
                cancel.cancel();
            }
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_update_close(move || {
            shared.state().update_stage = UpdateStage::Idle;
            refresh();
        });
    }
    {
        let shared = Arc::clone(shared);
        b.on_update_notes(move || {
            let state = shared.state();
            let version = match &state.update_stage {
                UpdateStage::Done(version) => version.clone(),
                _ => state
                    .update
                    .as_ref()
                    .map_or_else(String::new, |update| update.version.clone()),
            };
            drop(state);
            if !version.is_empty() {
                let _ = open_in_system(&updates::notes_page(&version));
            }
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_update_check(move || {
            shared.state().update_status = "Checking…".to_string();
            refresh();
            let (shared, refresh) = (Arc::clone(&shared), Arc::clone(&refresh));
            std::thread::spawn(move || {
                check_for_update(&shared, true);
                schedule_refresh(&refresh);
            });
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_set_check_updates(move |on| {
            let mut settings = Settings::load();
            settings.no_update_check = !on;
            let _ = settings.save();
            shared.state().check_updates = on;
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_set_edge_delay(move |ms| {
            let ms = ms.max(0) as u32;
            let mut settings = Settings::load();
            settings.edge_delay_ms = Some(ms);
            let _ = settings.save();
            shared.state().edge_delay_ms = ms;
            if let Some(kvm) = &shared.kvm {
                kvm.set_edge_delay(settings.edge_delay());
            }
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_set_reverse_scroll(move |on| {
            let mut settings = Settings::load();
            settings.reverse_scroll = on;
            let _ = settings.save();
            shared.state().reverse_scroll = on;
            if let Some(kvm) = &shared.kvm {
                kvm.set_reverse_scroll(on);
            }
            refresh();
        });
    }
    {
        let weak = window.as_weak();
        let shared = Arc::clone(shared);
        b.on_machine_dragged(move |x, y| {
            let Some(window) = weak.upgrade() else {
                return;
            };
            let state = shared.state();
            let (peers, connections) = (shared.node.peers(), shared.node.connections());
            let grid = MapFacts {
                me: shared.node.id(),
                info: &shared.info,
                layout: &state.layout,
                peers: &peers,
                connections: &connections,
                desks: &state.desks,
            }
            .grid();
            let (col, row) = grid.cell_at(x, y);
            let (left, top, width, height) = grid.cell(col, row);
            let backend = window.global::<Backend>();
            backend.set_drop_x(left);
            backend.set_drop_y(top);
            backend.set_drop_width(width - LAYOUT_GAP);
            backend.set_drop_height(height - LAYOUT_GAP);
        });
    }

    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_pair_with(move |address| {
            let address = address.trim().to_string();
            if address.is_empty() {
                return;
            }
            shared.state().pair = PairView {
                stage: "connecting".into(),
                name: address.clone(),
                ..PairView::default()
            };
            refresh();
            let (shared, refresh) = (Arc::clone(&shared), Arc::clone(&refresh));
            tokio::spawn(async move {
                let resolved = netcmd::resolve(&address).await.map_err(|e| e.to_string());
                let result = match resolved {
                    Ok(addr) => shared
                        .node
                        .pair(addr)
                        .await
                        .map_err(|e| describe_pair_error(&e)),
                    Err(e) => Err(format!("Couldn't find {address}: {e}")),
                };
                if let Err(message) = result {
                    let mut state = shared.state();
                    state.prompt = None;
                    state.pair = PairView {
                        stage: "failed".into(),
                        name: address,
                        message,
                        ..PairView::default()
                    };
                }
                refresh();
            });
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_pair_answer(move |yes| {
            let mut state = shared.state();
            state.prompt_deadline = None;
            if let Some(prompt) = state.prompt.take() {
                prompt.answer(yes);
                shared.log().write(if yes {
                    "request accepted by clicking"
                } else {
                    "request cancelled by clicking"
                });
            }
            state.pair.stage = if yes { "waiting" } else { "failed" }.into();
            if !yes {
                state.pair.message =
                    describe_pair_error(&NetError::PairingDeclined { by_peer: false });
            }
            drop(state);
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_pair_close(move || {
            let mut state = shared.state();
            state.prompt_deadline = None;
            if let Some(prompt) = state.prompt.take() {
                prompt.answer(false);
            }
            state.pair = PairView::default();
            drop(state);
            refresh();
        });
    }
    {
        let (shared, refresh, weak) = (Arc::clone(shared), Arc::clone(refresh), window.as_weak());
        b.on_pair_arrange(move || {
            shared.state().pair = PairView::default();
            if let Some(window) = weak.upgrade() {
                window.set_pane(1);
            }
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_forget(move |hex| {
            let Some(id) = device_id(&hex) else { return };
            shared.node.forget(&id);
            shared.log().write(&format!("forgot {id}"));
            let mut state = shared.state();
            state.layout.remove(&id);
            layout_changed(&shared, &mut state);
            netcmd::share_layout(&shared.node, &state.layout);
            drop(state);
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_set_may_control(move |hex, on| {
            let Some(id) = device_id(&hex) else { return };
            let current = shared.node.peers().into_iter().find(|p| p.id == id);
            let permissions = current.map_or_else(PeerPermissions::default, |p| p.permissions);
            shared.node.set_permissions(
                &id,
                PeerPermissions {
                    control: on,
                    ..permissions
                },
            );
            if let Some(kvm) = &shared.kvm {
                kvm.set_may_control(id, on);
            }
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_machine_dropped(move |hex, x, y| {
            let Some(id) = device_id(&hex) else { return };
            let me = shared.node.id();
            let peers = shared.node.peers();
            let connections = shared.node.connections();
            let mut state = shared.state();
            let facts = MapFacts {
                me,
                info: &shared.info,
                layout: &state.layout,
                peers: &peers,
                connections: &connections,
                desks: &state.desks,
            };
            let grid = facts.grid();
            let (col, row) = grid.cell_at(x, y);
            // Dropped in its own place: slid up, down or sideways to line up
            // with the desk.
            if let Some(place) = state.layout.place_of(&id)
                && (place.col, place.row) == (col, row)
            {
                let (mid_x, mid_y) = grid.cell_middle(col, row);
                let (x_mm, y_mm) = (
                    f64::from((x - mid_x) / grid.per_mm()),
                    f64::from((y - mid_y) / grid.per_mm()),
                );
                let (x_mm, y_mm) = settle_slide(&facts, &id, x_mm, y_mm);
                state.layout.slide(&id, x_mm, y_mm);
                layout_changed(&shared, &mut state);
                netcmd::share_layout(&shared.node, &state.layout);
                drop(state);
                refresh();
                return;
            }
            let name = if id == me {
                shared.info.name.clone()
            } else {
                peers
                    .iter()
                    .find(|p| p.id == id)
                    .map(|p| p.name.clone())
                    .or_else(|| state.layout.place_of(&id).map(|p| p.name.clone()))
                    .unwrap_or_default()
            };
            state.layout.move_to(id, &name, col, row);
            layout_changed(&shared, &mut state);
            netcmd::share_layout(&shared.node, &state.layout);
            drop(state);
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_pick_screen_size(move |hex, index| {
            let Some(id) = device_id(&hex) else { return };
            let inches = usize::try_from(index)
                .ok()
                .and_then(|i| SIZE_CHOICES.get(i))
                .map(|(inches, _)| *inches);
            let mut state = shared.state();
            state.layout.set_inches(&id, inches);
            layout_changed(&shared, &mut state);
            netcmd::share_layout(&shared.node, &state.layout);
            drop(state);
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_set_sharing(move |on| {
            set_sharing(&shared, on);
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_set_start_at_login(move |on| {
            if let Some(autostart) = &shared.autostart {
                let result = if on {
                    autostart.enable()
                } else {
                    autostart.disable()
                };
                let mut state = shared.state();
                if let Err(e) = result {
                    state.notice = Some(format!("Could not change the login setting: {e}"));
                }
                state.start_at_login = autostart.is_enabled().unwrap_or(false);
            }
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_set_name(move |name| {
            let name = name.trim();
            let mut settings = Settings::load();
            settings.name = (!name.is_empty()).then(|| name.to_string());
            let mut state = shared.state();
            if let Err(e) = settings.save() {
                state.notice = Some(format!("Could not save the name: {e}"));
            }
            if !name.is_empty() {
                state.this_name = name.to_string();
            }
            drop(state);
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_set_pointer_speed(move |percent| {
            let percent = percent.max(1) as u32;
            let mut settings = Settings::load();
            settings.pointer_speed_percent = Some(percent);
            let _ = settings.save();
            shared.state().pointer_speed_percent = percent;
            if let Some(kvm) = &shared.kvm {
                kvm.set_pointer_speed(settings.pointer_speed());
            }
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_set_swap_ctrl_cmd(move |on| {
            let mut settings = Settings::load();
            settings.swap_ctrl_cmd = on;
            let _ = settings.save();
            shared.state().swap_ctrl_cmd = on;
            if let Some(kvm) = &shared.kvm {
                kvm.set_swap_ctrl_cmd(on);
            }
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_set_clipboard(move |enabled, max_mb| {
            let max_mb = max_mb.max(1) as u32;
            let mut settings = Settings::load();
            settings.clipboard_off = !enabled;
            settings.clipboard_max_mb = Some(max_mb);
            let _ = settings.save();
            let mut state = shared.state();
            state.clipboard_enabled = enabled;
            state.clipboard_max_mb = max_mb;
            drop(state);
            if let Some(kvm) = &shared.kvm {
                kvm.set_clipboard(enabled, max_mb as usize * MB);
            }
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_set_clipboard_permission(move |hex, send, receive| {
            let Some(id) = device_id(&hex) else {
                return;
            };
            let current = shared.node.peers().into_iter().find(|p| p.id == id);
            let permissions = current.map_or_else(PeerPermissions::default, |p| p.permissions);
            shared.node.set_permissions(
                &id,
                PeerPermissions {
                    clipboard_send: send,
                    clipboard_receive: receive,
                    ..permissions
                },
            );
            refresh();
        });
    }
    b.on_request_permissions(deskmesh_platform::request_permissions);
    b.on_request_accessibility(deskmesh_platform::request_accessibility);
    b.on_request_input_monitoring(deskmesh_platform::request_input_monitoring);
    {
        let (shared, refresh, weak) = (Arc::clone(shared), Arc::clone(refresh), window.as_weak());
        b.on_setup_next(move || {
            let steps = setup_steps();
            let Some(index) = shared.state().setup else {
                return;
            };
            if steps.get(index).map(|step| step.0) == Some("name")
                && let Some(window) = weak.upgrade()
            {
                let name = window
                    .global::<Backend>()
                    .get_setup_name()
                    .trim()
                    .to_string();
                if !name.is_empty() && name != shared.info.name {
                    let mut settings = Settings::load();
                    settings.name = Some(name);
                    let _ = settings.save();
                    // The name is announced to other computers at startup.
                    shared.state().relaunch = true;
                }
            }
            if index + 1 < steps.len() {
                shared.state().setup = Some(index + 1);
                refresh();
                return;
            }
            let mut settings = Settings::load();
            settings.setup_done = true;
            let _ = settings.save();
            let mut state = shared.state();
            state.setup = None;
            // Sharing could not start without permissions; now it can.
            if shared.kvm.is_none() && deskmesh_platform::permissions().all_granted() {
                state.relaunch = true;
            }
            let restarting = state.relaunch;
            drop(state);
            if restarting {
                restart(&shared);
            }
            refresh();
        });
    }
    {
        let (shared, refresh) = (Arc::clone(shared), Arc::clone(refresh));
        b.on_setup_back(move || {
            let mut state = shared.state();
            if let Some(index) = state.setup {
                state.setup = Some(index.saturating_sub(1));
            }
            drop(state);
            refresh();
        });
    }
}

fn set_versions(window: &AppWindow) {
    let b = window.global::<Backend>();
    b.set_version(env!("CARGO_PKG_VERSION").into());
    b.set_protocol(deskmesh_proto::PROTOCOL_VERSION.to_string().into());
}

// ------------------------------------------------------------ sample images

/// Headless platform for rendering the window to images.
struct Headless(Rc<slint::platform::software_renderer::MinimalSoftwareWindow>);

impl slint::platform::Platform for Headless {
    fn create_window_adapter(
        &self,
    ) -> std::result::Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
        Ok(self.0.clone())
    }
}

fn sample_view() -> View {
    let row = |name: &str,
               os: &str,
               state: &str,
               latency: &str,
               network: &str,
               screens: &str,
               path: &str| PeerRow {
        id: name.into(),
        name: name.into(),
        reason: SharedString::new(),
        os: os.into(),
        state: state.into(),
        latency: latency.into(),
        network: network.into(),
        screens: screens.into(),
        fingerprint: "7F3A 91C2 0B6E D4A8".into(),
        may_control: true,
        clipboard_send: true,
        clipboard_receive: true,
        shortcut: shortcut_text("2").into(),
        rtt_path: path.into(),
    };
    let path: VecDeque<f32> = (0..RTT_SAMPLES)
        .map(|i| 2.0 + (i as f32 * 0.7).sin())
        .collect();
    let info = DeviceInfo {
        name: "Studio Mac".into(),
        os: "macOS".into(),
        app_version: String::new(),
        screens: vec![deskmesh_proto::Screen {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
            scale: 1.0,
            primary: true,
        }],
    };
    let me = |name: &str, x, y, w, h, is_self, online, detail: &str| MachineBox {
        id: name.into(),
        name: name.into(),
        detail: detail.into(),
        screens: "1920×1080".into(),
        x,
        y,
        width: w,
        height: h,
        is_self,
        online,
        placed: true,
    };
    // At real size: a 14 in laptop, a 27 in screen and a 21.5 in Mac, the
    // laptop slid down so the bottoms line up.
    let sizes = [(310.0, 174.0), (597.0, 336.0), (476.0, 268.0)]
        .map(|(w, h): (f32, f32)| (w * TILE_PER_MM * 1.25, h * TILE_PER_MM * 1.25));
    let (w, h) = sizes[1];
    let start = (CANVAS.0 - sizes.iter().map(|s| s.0 + LAYOUT_GAP).sum::<f32>()) / 2.0;
    let col = |n: usize| start + sizes[..n].iter().map(|s| s.0 + LAYOUT_GAP).sum::<f32>();
    let middle = CANVAS.1 / 2.0;
    let top = |n: usize| middle - sizes[n].1 / 2.0;
    let laptop_top = middle + h / 2.0 - sizes[0].1;
    View {
        this_name: info.name.clone(),
        this_detail: format!("{} · {}", info.os, describe_screens(&info)),
        summary: "1 of 2 connected".into(),
        mode_text: "Controlled by Office PC".into(),
        heading: "Office PC is using this Mac".into(),
        heading_detail: "Its keyboard and mouse are working here right now.".into(),
        notice: String::new(),
        peers: vec![
            row(
                "Office PC",
                "Windows",
                "connected",
                "1.8 ms",
                "192.168.1.20:47031",
                "2560×1440 + 1920×1080",
                &rtt_path(&path),
            ),
            row(
                "Dev Box",
                "Linux",
                "offline",
                "Offline",
                "192.168.1.31:47031",
                "",
                "",
            ),
        ],
        nearby: Vec::new(),
        machines: vec![
            me(
                "Dev Box",
                col(0),
                laptop_top,
                sizes[0].0,
                sizes[0].1,
                false,
                true,
                "Not next to this one",
            ),
            me(
                "Office PC",
                col(1),
                top(1),
                w,
                h,
                false,
                true,
                "To the left",
            ),
            me(
                "Studio Mac",
                col(2),
                top(2),
                sizes[2].0,
                sizes[2].1,
                true,
                true,
                "This computer · 21.5 in",
            ),
        ],
        crossings: vec![
            CrossingMark {
                x: col(1) - LAYOUT_GAP / 2.0 - 1.5,
                y: laptop_top + 2.0,
                width: 3.0,
                height: sizes[0].1 - 4.0,
            },
            CrossingMark {
                x: col(2) - LAYOUT_GAP / 2.0 - 1.5,
                y: top(2) + 2.0,
                width: 3.0,
                height: sizes[2].1 - 4.0,
            },
        ],
        size_pick: SizePick {
            id: "dev-box".into(),
            name: "Dev Box".into(),
            detail: "Linux · 1920×1080. Its desktop doesn't report the screen's size, so pick \
                     it, and the pointer moves the same distance here as everywhere else."
                .into(),
            current: 1,
        },
        layout_note: "Saved on your computers. Move the pointer left to reach Office PC.".into(),
        layout_saved: true,
        watch_computers: Vec::new(),
        shortcuts: vec![
            ShortcutRow {
                name: "Take control back".into(),
                keys: shortcut_text("Esc").into(),
            },
            ShortcutRow {
                name: "Jump to Studio Mac".into(),
                keys: shortcut_text("1").into(),
            },
            ShortcutRow {
                name: "Jump to Office PC".into(),
                keys: shortcut_text("2").into(),
            },
        ],
        checks_title: "Permissions on this Mac".into(),
        checks: vec![
            CheckRow {
                title: "Accessibility".into(),
                detail: "Lets DeskMesh move the pointer and type on this Mac.".into(),
                ok: true,
            },
            CheckRow {
                title: "Input Monitoring".into(),
                detail: "Lets DeskMesh read your keyboard and mouse to share them.".into(),
                ok: true,
            },
        ],
        needs_permissions: false,
        needs_accessibility: false,
        needs_input_monitoring: false,
        sharing: true,
        start_at_login: true,
        clipboard_enabled: true,
        clipboard_max_mb: 10,
        swap_ctrl_cmd: false,
        pointer_speed_percent: 100,
        edge_delay_ms: crate::settings::DEFAULT_EDGE_DELAY_MS as i32,
        reverse_scroll: false,
        has_mac_permissions: true,
        mode_tone: "active".into(),
        update_stage: String::new(),
        update_title: String::new(),
        update_detail: String::new(),
        update_progress: 0.0,
        update_has_notes: false,
        update_ready: false,
        update_status: "Up to date".into(),
        update_tray: String::new(),
        panel_rows: Vec::new(),
        check_updates: true,
        this_address: "192.168.1.12".into(),
        port: "47031".into(),
        pair: PairView::default(),
        setup_step: String::new(),
        setup_index: 0,
        setup_titles: Vec::new(),
        setup_next_label: String::new(),
    }
}

/// The Watch page as the design shows it: a Windows PC with two screens and
/// a window being watched, and a Linux computer whose desktop asks.
fn sample_watch_cards() -> Vec<WatchCard> {
    let screen = |x: f64, width: f64, height: f64, primary: bool| deskmesh_proto::Screen {
        x,
        y: 0.0,
        width,
        height,
        scale: 1.0,
        primary,
    };
    let device = |name: &str, os: &str, screens| DeviceInfo {
        name: name.into(),
        os: os.into(),
        app_version: String::new(),
        screens,
    };
    let office = DeviceId::of_certificate(b"Office PC");
    let devices = [
        (
            office,
            device(
                "Office PC",
                "Windows",
                vec![
                    screen(0.0, 2560.0, 1440.0, true),
                    screen(2560.0, 1920.0, 1080.0, false),
                ],
            ),
        ),
        (
            DeviceId::of_certificate(b"Dev Box"),
            device("Dev Box", "Linux", vec![screen(0.0, 1920.0, 1080.0, true)]),
        ),
    ];
    let window = |id: u64, app: &str, title: &str| WindowInfo {
        id,
        app: app.into(),
        title: title.into(),
        width: 1600,
        height: 1000,
    };
    let windows = vec![
        window(1, "Visual Studio Code", "main.rs — deskmesh"),
        window(2, "Outlook", "Inbox — Mail"),
        window(3, "Excel", "Q4 numbers.xlsx"),
    ];
    watch_cards(
        &devices,
        |id| (*id == office).then(|| windows.clone()),
        |id, target| *id == office && target == Target::Window(1),
    )
}

/// Renders every screen to PNG files in `dir`, without opening a window.
pub fn snapshot(dir: &str) -> Result<()> {
    use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
    let surface = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(Headless(surface.clone())))
        .map_err(|e| format!("could not set up headless rendering: {e:?}"))?;
    std::fs::create_dir_all(dir)?;

    // DESKMESH_SNAPSHOT_SCALE=2 renders sharp images, as for the README.
    let scale = std::env::var("DESKMESH_SNAPSHOT_SCALE")
        .ok()
        .and_then(|s| s.parse::<f32>().ok())
        .filter(|s| (1.0..=4.0).contains(s))
        .unwrap_or(1.0);
    let (width, height) = ((760.0 * scale) as u32, (540.0 * scale) as u32);
    let window = AppWindow::new()?;
    window
        .window()
        .dispatch_event(slint::platform::WindowEvent::ScaleFactorChanged {
            scale_factor: scale,
        });
    surface.set_size(slint::PhysicalSize::new(width, height));
    window.show()?;
    set_versions(&window);

    let base = sample_view();
    apply(&window, &base, &View::default());
    let pair_code = PairView {
        stage: "incoming".into(),
        name: "Meeting Room PC".into(),
        os: "Windows".into(),
        seconds: 8,
        message: String::new(),
    };
    let new_computer = NearbyRow {
        id: "n".into(),
        name: "Meeting Room PC".into(),
        os: "Windows".into(),
        address: "192.168.1.42:47031".into(),
    };
    let bar = |stage: &str, title: &str, detail: &str, progress: f32| View {
        update_stage: stage.into(),
        update_title: title.into(),
        update_detail: detail.into(),
        update_progress: progress,
        update_has_notes: stage == "available" || stage == "done",
        ..base.clone()
    };
    let ready = View {
        heading: "Ready".into(),
        heading_detail: "1 of 2 connected".into(),
        mode_tone: "ready".into(),
        ..base.clone()
    };
    let screens: Vec<(&str, i32, View, &str, bool, bool)> = vec![
        ("devices", 0, base.clone(), "", false, false),
        (
            "devices-open",
            0,
            View {
                nearby: vec![new_computer.clone()],
                ..ready.clone()
            },
            "",
            true,
            false,
        ),
        (
            "devices-problem",
            0,
            View {
                heading: "This Mac can't share yet".into(),
                heading_detail:
                    "macOS needs your OK for two things. DeskMesh restarts by itself when both are on."
                        .into(),
                mode_tone: "problem".into(),
                needs_permissions: true,
                checks: base
                    .checks
                    .iter()
                    .map(|check| CheckRow {
                        ok: false,
                        ..check.clone()
                    })
                    .collect(),
                ..base.clone()
            },
            "",
            false,
            false,
        ),
        ("devices-address", 0, base.clone(), "", false, true),
        (
            "update-available",
            0,
            bar(
                "available",
                "Version 0.1.12 is ready",
                "Sharing pauses for a few seconds.",
                0.0,
            ),
            "",
            false,
            false,
        ),
        (
            "update-downloading",
            0,
            bar(
                "downloading",
                "Downloading version 0.1.12",
                "14 of 38 MB",
                0.37,
            ),
            "",
            false,
            false,
        ),
        (
            "update-permission",
            0,
            bar(
                "permission",
                "Windows needs your OK to install",
                "Click Yes on the Windows prompt, using this computer's own mouse.",
                0.0,
            ),
            "",
            false,
            false,
        ),
        (
            "update-done",
            0,
            bar(
                "done",
                "Updated to version 0.1.12",
                "Sharing is back on.",
                0.0,
            ),
            "",
            false,
            false,
        ),
        (
            "update-failed",
            0,
            bar(
                "failed",
                "The update didn't finish",
                "Nothing changed. DeskMesh is still on version 0.1.11.",
                0.0,
            ),
            "",
            false,
            false,
        ),
        ("layout", 1, base.clone(), "", false, false),
        (
            "watch-page",
            WATCH_PANE,
            View {
                watch_computers: sample_watch_cards(),
                ..base.clone()
            },
            "",
            false,
            false,
        ),
        ("settings", 2, base.clone(), "", false, false),
        ("diagnostics", 3, base.clone(), "", false, false),
        ("about", 4, base.clone(), "", false, false),
        (
            "pairing",
            0,
            View {
                pair: pair_code,
                ..base.clone()
            },
            "",
            false,
            false,
        ),
        ("setup-name", 0, base.clone(), "name", false, false),
        ("setup-permissions", 0, base.clone(), "permissions", false, false),
        (
            "setup-pair",
            0,
            View {
                nearby: vec![new_computer],
                ..base.clone()
            },
            "pair",
            false,
            false,
        ),
        ("setup-arrange", 0, base.clone(), "arrange", false, false),
    ];
    window
        .global::<Backend>()
        .set_setup_name("Studio Mac".into());
    for (scheme, scheme_name) in [(1, "light"), (2, "dark")] {
        window.set_scheme(scheme);
        for (name, pane, sample, step, open, adding) in &screens {
            window.set_pane(*pane);
            let b = window.global::<Backend>();
            b.set_expanded_peer(if *open { "Office PC" } else { "" }.into());
            b.set_adding_address(*adding);
            let mut view = sample.clone();
            if !step.is_empty() {
                let steps = setup_steps();
                let index = steps.iter().position(|s| s.0 == *step).unwrap_or(1);
                view.setup_step = (*step).to_string();
                view.setup_index = index as i32;
                view.setup_titles = ["Name", "Permissions", "Connect", "Arrange"]
                    .iter()
                    .map(|title| (*title).into())
                    .collect();
                view.setup_next_label = "Continue".into();
            }
            apply(
                &window,
                &view,
                &View {
                    pair: PairView {
                        stage: "x".into(),
                        ..PairView::default()
                    },
                    heading: "x".into(),
                    update_stage: "x".into(),
                    nearby: vec![NearbyRow {
                        id: "x".into(),
                        name: "x".into(),
                        os: "x".into(),
                        address: "x".into(),
                    }],
                    checks: Vec::new(),
                    ..View::default()
                },
            );
            let mut pixels = vec![slint::Rgb8Pixel::default(); (width * height) as usize];
            // Layout and animations settle over a few passes.
            for _ in 0..3 {
                slint::platform::update_timers_and_animations();
                surface.request_redraw();
                surface.draw_if_needed(|renderer| {
                    renderer.render(&mut pixels, width as usize);
                });
                std::thread::sleep(Duration::from_millis(150));
            }
            write_png(
                &format!("{dir}/{name}-{scheme_name}.png"),
                &pixels,
                width,
                height,
            )?;
        }
    }
    // The tray panel, on the same surface once the window is gone.
    let _ = window.hide();
    let panel = TrayPanel::new()?;
    let (width, height) = ((300.0 * scale) as u32, (600.0 * scale) as u32);
    surface.set_size(slint::PhysicalSize::new(width, height));
    panel.show()?;
    let sample = View {
        update_tray: "Update to version 0.1.17".into(),
        panel_rows: vec![
            PanelRow {
                name: "Office PC".into(),
                state: "In use".into(),
                can_watch: true,
                watching: true,
            },
            PanelRow {
                name: "Studio Mac (this one)".into(),
                state: "Controlled".into(),
                can_watch: false,
                watching: false,
            },
            PanelRow {
                name: "Dev Box".into(),
                state: "Connected".into(),
                can_watch: true,
                watching: false,
            },
        ],
        ..base.clone()
    };
    apply_panel(&panel, &sample, &View::default());
    for (scheme, scheme_name) in [(1, "light"), (2, "dark")] {
        panel.set_scheme(scheme);
        let mut pixels = vec![slint::Rgb8Pixel::default(); (width * height) as usize];
        for _ in 0..3 {
            slint::platform::update_timers_and_animations();
            surface.request_redraw();
            surface.draw_if_needed(|renderer| {
                renderer.render(&mut pixels, width as usize);
            });
            std::thread::sleep(Duration::from_millis(150));
        }
        write_png(
            &format!("{dir}/tray-panel-{scheme_name}.png"),
            &pixels,
            width,
            height,
        )?;
    }

    // The Watch window, with a made-up screen in it.
    let _ = panel.hide();
    let watch = WatchWindow::new()?;
    let (width, height) = ((1000.0 * scale) as u32, (640.0 * scale) as u32);
    surface.set_size(slint::PhysicalSize::new(width, height));
    watch.show()?;
    let (pw, ph) = (1920u32, 1080u32);
    let mut card = slint::SharedPixelBuffer::<slint::Rgb8Pixel>::new(pw, ph);
    for (i, px) in card.make_mut_slice().iter_mut().enumerate() {
        let (x, y) = (i as u32 % pw, i as u32 / pw);
        // The other computer's pointer, as it draws it into the picture.
        let (ax, ay) = (x as f32 - 998.0, y as f32 - 290.0);
        let arrow = (0.0..34.0).contains(&ay) && ax >= 0.0 && ax <= ay * 0.62;
        let edge = arrow && (ax < 2.5 || ax > ay * 0.62 - 2.5 || ay > 31.0);
        *px = if edge {
            slint::Rgb8Pixel { r: 0, g: 0, b: 0 }
        } else if arrow {
            slint::Rgb8Pixel {
                r: 255,
                g: 255,
                b: 255,
            }
        } else if x < 90 {
            slint::Rgb8Pixel {
                r: 44,
                g: 44,
                b: 44,
            }
        } else if x < 420 {
            slint::Rgb8Pixel {
                r: 37,
                g: 37,
                b: 38,
            }
        } else if y % 40 < 14 && x < 420 + (y * 7 % 900) {
            slint::Rgb8Pixel {
                r: 86,
                g: 156,
                b: 214,
            }
        } else {
            slint::Rgb8Pixel {
                r: 30,
                g: 30,
                b: 30,
            }
        };
    }
    watch.set_computer("Office PC".into());
    watch.set_place("Main screen".into());
    watch.set_picture(slint::Image::from_rgb8(card));
    watch.set_has_picture(true);
    watch.set_stat_delay("4 ms".into());
    watch.set_stat_fps("30 fps".into());
    watch.set_stat_rate("6.2 Mb/s".into());
    for (scheme, scheme_name) in [(1, "light"), (2, "dark")] {
        watch.set_scheme(scheme);
        let mut pixels = vec![slint::Rgb8Pixel::default(); (width * height) as usize];
        for _ in 0..3 {
            slint::platform::update_timers_and_animations();
            surface.request_redraw();
            surface.draw_if_needed(|renderer| {
                renderer.render(&mut pixels, width as usize);
            });
            std::thread::sleep(Duration::from_millis(150));
        }
        write_png(
            &format!("{dir}/watch-window-{scheme_name}.png"),
            &pixels,
            width,
            height,
        )?;
    }

    // The same, as the design shows it: fitted with the first-open hint,
    // zoomed to 200% with the zoom menu open, and narrow while resized.
    watch.set_scheme(2);
    watch.set_place("Screen 1".into());
    watch.set_stat_delay("18 ms".into());
    watch.set_stat_rate("3.1 Mb/s".into());
    watch.set_shape_note("Keeps Office PC's 16:9 shape".into());
    let states = [
        ("watch-fit", 1000.0, 602.0),
        ("watch-zoom", 1000.0, 602.0),
        ("watch-narrow", 520.0, 333.0),
    ];
    for (name, w, h) in states {
        let (width, height) = ((w * scale) as u32, (h * scale) as u32);
        surface.set_size(slint::PhysicalSize::new(width, height));
        watch.set_hint(name == "watch-fit");
        watch.set_resizing(name == "watch-narrow");
        let zoomed = name == "watch-zoom";
        watch.set_zoom(if zoomed { 4 } else { 0 });
        watch.set_view_cx(0.46);
        watch.set_view_cy(0.38);
        watch.set_pointer_known(zoomed);
        watch.set_pointer_x(0.52);
        watch.set_pointer_y(0.27);
        if zoomed {
            watch.invoke_open_zoom_menu();
        }
        let mut pixels = vec![slint::Rgb8Pixel::default(); (width * height) as usize];
        for _ in 0..4 {
            slint::platform::update_timers_and_animations();
            surface.request_redraw();
            surface.draw_if_needed(|renderer| {
                renderer.render(&mut pixels, width as usize);
            });
            std::thread::sleep(Duration::from_millis(150));
        }
        watch.invoke_close_menus();
        write_png(&format!("{dir}/{name}.png"), &pixels, width, height)?;
    }
    println!(
        "Wrote {} images to {dir}",
        screens.len() * 2 + 4 + states.len()
    );
    Ok(())
}

fn write_png(path: &str, pixels: &[slint::Rgb8Pixel], width: u32, height: u32) -> Result<()> {
    let file = std::io::BufWriter::new(std::fs::File::create(path)?);
    let mut encoder = png::Encoder::new(file, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let bytes: Vec<u8> = pixels.iter().flat_map(|p| [p.r, p.g, p.b]).collect();
    writer.write_image_data(&bytes)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_tile_dropped_on_a_cell_lands_in_that_cell() {
        let mut layout = Layout::default();
        let id = |name: &str| DeviceId::of_certificate(name.as_bytes());
        layout.include(id("a"), "a");
        layout.include(id("b"), "b");
        layout.include(id("c"), "c");
        layout.move_to(id("c"), "c", 1, 1);
        let sizes = [(96.0, 60.0), (180.0, 110.0), (134.0, 75.0)];
        let grid = LayoutGrid::new(&layout, &sizes, &[(0.0, 0.0); 12], false);
        for (place, size) in layout.places.iter().zip(sizes) {
            let (x, y, w, h) = grid.tile(place.col, place.row, size, (0.0, 0.0));
            let middle = (x + w / 2.0, y + h / 2.0);
            assert_eq!(grid.cell_at(middle.0, middle.1), (place.col, place.row));
        }
        let (left, top, ..) = grid.tile(0, 0, sizes[0], (0.0, 0.0));
        assert_eq!(
            grid.cell_at(left - LAYOUT_GAP * grid.scale, top + 5.0),
            (-1, 0),
            "beside the map"
        );
    }

    #[test]
    fn neighbors_of_different_sizes_touch_and_keep_their_sizes() {
        let mut layout = Layout::default();
        let id = |name: &str| DeviceId::of_certificate(name.as_bytes());
        layout.include(id("a"), "a");
        layout.include(id("b"), "b");
        let sizes = [(96.0, 60.0), (180.0, 100.0)];
        let grid = LayoutGrid::new(&layout, &sizes, &[(0.0, 0.0); 12], false);
        let (x1, _, w1, h1) = grid.tile(0, 0, sizes[0], (0.0, 0.0));
        let (x2, _, w2, h2) = grid.tile(1, 0, sizes[1], (0.0, 0.0));
        assert!(
            (x1 + w1 + LAYOUT_GAP * grid.scale - x2).abs() < 0.01,
            "only the gap between them"
        );
        let same_scale = |(w, h): (f32, f32), (dw, dh): (f32, f32)| {
            (w - dw * grid.scale).abs() < 0.01 && (h - dh * grid.scale).abs() < 0.01
        };
        assert!(same_scale((w1, h1), sizes[0]) && same_scale((w2, h2), sizes[1]));
    }

    #[test]
    fn a_big_map_still_fits_on_the_canvas() {
        let mut layout = Layout::default();
        for n in 0..12 {
            layout.include(DeviceId::of_certificate(&[n]), "x");
        }
        let sizes = [(180.0, 110.0); 12];
        let grid = LayoutGrid::new(&layout, &sizes, &[(0.0, 0.0); 12], false);
        assert!(grid.origin.0 >= 0.0);
        let (x, _, w, _) = grid.tile(11, 0, sizes[11], (0.0, 0.0));
        assert!(x + w <= CANVAS.0);
    }

    #[test]
    fn a_slid_screen_is_drawn_lower_and_its_row_makes_room() {
        let mut layout = Layout::default();
        let id = |name: &str| DeviceId::of_certificate(name.as_bytes());
        layout.include(id("a"), "a");
        layout.include(id("b"), "b");
        let sizes = [(90.0, 57.0), (180.0, 100.0)];
        let slides = [(0.0, 20.0), (0.0, 0.0)];
        let grid = LayoutGrid::new(&layout, &sizes, &slides, false);
        let (_, level, ..) = grid.tile(0, 0, sizes[0], (0.0, 0.0));
        let (_, slid, _, h) = grid.tile(0, 0, sizes[0], slides[0]);
        assert!((slid - level - 20.0 * grid.scale).abs() < 0.01);
        let (_, top, _, height) = grid.cell(0, 0);
        assert!(slid + h <= top + height, "still inside its row");
    }

    use super::*;

    #[test]
    fn watch_page_buttons_name_their_screen_or_window() {
        assert_eq!(watch_target("screen:1"), Some(Target::Screen(1)));
        assert_eq!(
            watch_target("window:4294967301"),
            Some(Target::Window(4_294_967_301))
        );
        assert_eq!(watch_target("ask"), None);
        assert_eq!(watch_target("window:x"), None);
    }

    #[test]
    fn the_watch_page_shows_what_is_watched_and_what_is_still_coming() {
        let cards = sample_watch_cards();
        assert_eq!(cards.len(), 2);
        let office = &cards[0];
        assert!(!office.asks);
        let titles: Vec<&str> = office.screens.iter().map(|s| s.title.as_str()).collect();
        assert_eq!(titles, ["Screen 1, main", "Screen 2"]);
        assert_eq!(office.screens[0].detail, "2560×1440");
        assert!(office.windows[0].watching, "the window being watched");
        assert_eq!(office.windows[0].key, "window:1");
        assert_eq!(office.windows[0].letter, "V");
        assert!(!office.windows[1].watching);
        assert_eq!(office.windows_note, "");
        let linux = &cards[1];
        assert!(!linux.asks, "a Linux computer shows its screens too");
        assert_eq!(linux.windows_note, "Looking for windows…");
        assert_eq!(app_tint("Mail"), app_tint("Mail"), "same app, same color");
    }

    #[test]
    fn a_linux_computer_that_lists_windows_shows_them() {
        let linux = DeviceId::of_certificate(b"Dev Box");
        let devices = [(
            linux,
            DeviceInfo {
                name: "Dev Box".into(),
                os: "Linux".into(),
                app_version: String::new(),
                screens: Vec::new(),
            },
        )];
        let terminal = WindowInfo {
            id: 0x0140_0007,
            app: "XTerm".into(),
            title: "build".into(),
            width: 800,
            height: 500,
        };
        let cards = watch_cards(&devices, |_| Some(vec![terminal.clone()]), |_, _| false);
        assert!(!cards[0].asks);
        assert_eq!(cards[0].windows[0].key, "window:20971527");
        let cards = watch_cards(&devices, |_| Some(Vec::new()), |_, _| false);
        assert!(!cards[0].asks, "lists nothing: still shows its screens");
        assert_eq!(
            cards[0].windows_note,
            "Its desktop doesn't list windows. Watch its screen."
        );
    }

    fn device(name: &str) -> DeviceInfo {
        DeviceInfo {
            name: name.to_string(),
            os: "Windows".to_string(),
            app_version: String::new(),
            screens: Vec::new(),
        }
    }

    #[tokio::test]
    async fn a_forgotten_computer_comes_back_to_nearby() {
        let dir = std::env::temp_dir().join(format!("deskmesh-gui-test-{}", std::process::id()));
        let (node, _events) = Node::start(deskmesh_net::NodeConfig {
            dir,
            port: 0,
            device: device("This computer"),
            discovery: false,
        })
        .unwrap();
        let shared = Shared {
            node: node.clone(),
            kvm: None,
            state: Mutex::new(UiState::default()),
            autostart: None,
            port: 0,
            info: device("This computer"),
            log: Mutex::new(AppLog {
                file: None,
                started: Instant::now(),
            }),
        };
        let other = DeviceId::of_certificate(b"the other computer");
        let address = "192.0.2.1:47031".parse().unwrap();
        on_event(
            &shared,
            KvmEvent::Node(NodeEvent::Discovered {
                found: Found {
                    id: other,
                    name: "Other".to_string(),
                    os: "Windows".to_string(),
                    addresses: vec![address],
                },
                paired: false,
            }),
        );
        let rows = |shared: &Shared| nearby_rows(&shared.state().nearby, &shared.node).len();
        assert_eq!(rows(&shared), 1, "listed when found");

        let peer = deskmesh_net::Peer {
            id: other,
            name: "Other".to_string(),
            os: "Windows".to_string(),
            addresses: vec![address],
            paired_at: 0,
            permissions: PeerPermissions::default(),
        };
        node.add_trusted(peer.clone());
        on_event(&shared, KvmEvent::Node(NodeEvent::Paired { peer }));
        assert_eq!(rows(&shared), 0, "hidden while connected");

        node.forget(&other);
        assert_eq!(rows(&shared), 1, "back after forgetting, with no restart");
        node.shutdown();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_blocked_local_network_restarts_once_in_half_an_hour() {
        use std::time::{Duration, SystemTime};
        let now = SystemTime::now();
        let ago = |mins: u64| Some(now - Duration::from_secs(mins * 60));
        assert_eq!(after_check(0, None, now), LanStep::Wait);
        assert_eq!(after_check(1, ago(120), now), LanStep::Wait);
        assert_eq!(after_check(2, None, now), LanStep::Restart);
        assert_eq!(after_check(2, ago(10), now), LanStep::Tell);
        assert_eq!(after_check(3, ago(31), now), LanStep::Restart);
        assert_eq!(
            after_check(2, Some(now + Duration::from_secs(600)), now),
            LanStep::Tell
        );
    }
}
