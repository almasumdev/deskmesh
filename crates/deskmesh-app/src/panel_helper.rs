//! The tray panel on a Linux desktop running Wayland. Wayland lets no app put
//! its own window beside the tray icon or keep it on top, but X11 does, and
//! these desktops still run X11 apps. So the panel is drawn by a second copy of
//! DeskMesh that uses X11, started with `deskmesh tray-panel`, and the app
//! talks to it over its standard input and output, one line at a time.
//!
//! The app sends `state` lines with what the panel shows, `toggle` with where
//! the icon is, and `hide`. The panel answers `ready` once it is up, then
//! `sharing`, `open`, `update` or `quit` when one is clicked. If it can't start,
//! one click on the icon opens the menu instead.

#![cfg_attr(not(target_os = "linux"), allow(dead_code))]

use std::cell::{Cell, RefCell};
use std::error::Error;
use std::io::{BufRead, Write};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::rc::Rc;

use slint::Model;

use crate::gui::PanelRow;
use crate::panel::Panel;
use crate::tray::{IconSpot, TrayAction};

/// Separates the fields of a line. Text in a field never holds one.
const FIELD: char = '\t';

/// Whether the panel needs a helper here: on Wayland with X11 apps possible.
/// On X11 alone the app's own panel can be placed, and with no X11 at all the
/// menu opens on a click instead. `DESKMESH_TRAY_MENU` asks for the menu.
pub fn needed() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("WAYLAND_DISPLAY").is_some()
        && std::env::var_os("DISPLAY").is_some()
        && std::env::var_os("DESKMESH_TRAY_MENU").is_none()
}

/// Whether one click should open the menu, as no panel can be placed.
pub fn menu_on_click() -> bool {
    cfg!(target_os = "linux")
        && std::env::var_os("WAYLAND_DISPLAY").is_some()
        && (std::env::var_os("DISPLAY").is_none()
            || std::env::var_os("DESKMESH_TRAY_MENU").is_some())
}

/// What the panel shows.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PanelState {
    pub scheme: i32,
    pub sharing: bool,
    pub heading: String,
    pub detail: String,
    pub update_title: String,
    pub rows: Vec<(String, String)>,
}

impl PanelState {
    fn to_line(&self) -> String {
        let clean = |text: &str| text.replace([FIELD, '\n', '\r'], " ");
        let mut fields = vec![
            "state".to_string(),
            self.scheme.to_string(),
            u8::from(self.sharing).to_string(),
            clean(&self.heading),
            clean(&self.detail),
            clean(&self.update_title),
        ];
        for (name, state) in &self.rows {
            fields.push(clean(name));
            fields.push(clean(state));
        }
        fields.join(&FIELD.to_string())
    }

    fn from_line(line: &str) -> Option<Self> {
        let mut fields = line.split(FIELD);
        if fields.next()? != "state" {
            return None;
        }
        let scheme = fields.next()?.parse().ok()?;
        let sharing = fields.next()? == "1";
        let heading = fields.next()?.to_string();
        let detail = fields.next()?.to_string();
        let update_title = fields.next()?.to_string();
        let rest: Vec<&str> = fields.collect();
        let rows = rest
            .as_chunks::<2>()
            .0
            .iter()
            .map(|[name, state]| ((*name).to_string(), (*state).to_string()))
            .collect();
        Some(Self {
            scheme,
            sharing,
            heading,
            detail,
            update_title,
            rows,
        })
    }
}

fn toggle_line(spot: IconSpot) -> String {
    match spot {
        Some((x, y, w, h)) => format!("toggle{FIELD}{x}{FIELD}{y}{FIELD}{w}{FIELD}{h}"),
        None => "toggle".to_string(),
    }
}

fn spot_from_line(line: &str) -> Option<IconSpot> {
    let mut fields = line.split(FIELD);
    if fields.next()? != "toggle" {
        return None;
    }
    let numbers: Vec<f64> = fields.filter_map(|f| f.parse().ok()).collect();
    Some(match numbers[..] {
        [x, y, w, h] => Some((x, y, w, h)),
        _ => None,
    })
}

type OnEvent = Box<dyn Fn(HelperEvent)>;

/// What the helper said, for the app to act on.
pub enum HelperEvent {
    Action(TrayAction),
    /// The panel is up and working.
    Ready,
    /// The helper ended.
    Gone,
}

fn event_from_line(line: &str) -> Option<HelperEvent> {
    Some(HelperEvent::Action(match line {
        "ready" => return Some(HelperEvent::Ready),
        "sharing" => TrayAction::ToggleSharing,
        "open" => TrayAction::Open,
        "update" => TrayAction::Update,
        "quit" => TrayAction::Quit,
        _ => return None,
    }))
}

// ------------------------------------------------------------- in the app

/// The app's end: starts the helper on the first click and keeps it running,
/// hidden, for the next.
pub struct Helper {
    child: RefCell<Option<(Child, ChildStdin)>>,
    state: RefCell<PanelState>,
    /// Called on the main thread with what the helper says.
    on_event: Rc<dyn Fn(HelperEvent)>,
    /// Whether it has ever said it was ready.
    worked: Cell<bool>,
    /// How many times it ended by itself.
    ended: Cell<u32>,
}

/// After this many ends, the helper isn't started again.
const MOST_ENDS: u32 = 3;

impl Helper {
    pub fn new(on_event: impl Fn(HelperEvent) + 'static) -> Self {
        Self {
            child: RefCell::new(None),
            state: RefCell::default(),
            on_event: Rc::new(on_event),
            worked: Cell::new(false),
            ended: Cell::new(0),
        }
    }

    /// Whether the panel can still be tried. False once it failed to start,
    /// or ended too often.
    pub fn usable(&self) -> bool {
        self.ended.get() < MOST_ENDS && (self.worked.get() || self.ended.get() == 0)
    }

    /// Opens or closes the panel beside the icon. False if the helper can't
    /// be started.
    pub fn toggle(&self, spot: IconSpot) -> bool {
        if !self.usable() || !self.start() {
            return false;
        }
        self.send(&toggle_line(spot))
    }

    pub fn hide(&self) {
        if self.child.borrow().is_some() {
            self.send("hide");
        }
    }

    pub fn set_state(&self, state: PanelState) {
        if *self.state.borrow() == state {
            return;
        }
        let line = state.to_line();
        self.state.replace(state);
        if self.child.borrow().is_some() {
            self.send(&line);
        }
    }

    /// Notes that the helper ended. Called on the main thread.
    pub fn ended(&self) {
        if let Some((mut child, _)) = self.child.take() {
            let _ = child.wait();
            self.ended.set(self.ended.get() + 1);
        }
    }

    pub fn worked(&self) {
        self.worked.set(true);
    }

    fn start(&self) -> bool {
        if let Some((child, _)) = self.child.borrow_mut().as_mut()
            && matches!(child.try_wait(), Ok(None))
        {
            return true;
        }
        self.ended();
        let Ok(exe) = std::env::current_exe() else {
            return false;
        };
        let Ok(mut child) = Command::new(exe)
            .arg("tray-panel")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
        else {
            self.ended.set(MOST_ENDS);
            return false;
        };
        let (Some(stdin), Some(stdout)) = (child.stdin.take(), child.stdout.take()) else {
            let _ = child.kill();
            return false;
        };
        std::thread::Builder::new()
            .name("deskmesh-panel-reader".into())
            .spawn(move || {
                for line in std::io::BufReader::new(stdout).lines() {
                    let Ok(line) = line else { break };
                    let _ = slint::invoke_from_event_loop(move || {
                        if let Some(event) = event_from_line(&line) {
                            HELPER_EVENTS.with(|f| {
                                if let Some(f) = f.borrow().as_ref() {
                                    f(event);
                                }
                            });
                        }
                    });
                }
                let _ = slint::invoke_from_event_loop(|| {
                    HELPER_EVENTS.with(|f| {
                        if let Some(f) = f.borrow().as_ref() {
                            f(HelperEvent::Gone);
                        }
                    });
                });
            })
            .ok();
        let on_event = Rc::clone(&self.on_event);
        HELPER_EVENTS.with(|f| *f.borrow_mut() = Some(Box::new(move |e| on_event(e))));
        self.child.replace(Some((child, stdin)));
        let state = self.state.borrow().to_line();
        self.send(&state)
    }

    fn send(&self, line: &str) -> bool {
        let mut child = self.child.borrow_mut();
        let Some((_, stdin)) = child.as_mut() else {
            return false;
        };
        writeln!(stdin, "{line}")
            .and_then(|()| stdin.flush())
            .is_ok()
    }
}

impl Drop for Helper {
    fn drop(&mut self) {
        if let Some((mut child, stdin)) = self.child.take() {
            // Its input closing ends it.
            drop(stdin);
            let _ = child.wait();
        }
    }
}

thread_local! {
    /// Where the helper's words go, on the main thread.
    static HELPER_EVENTS: RefCell<Option<OnEvent>> =
        const { RefCell::new(None) };
    /// The panel, in the helper.
    static PANEL: RefCell<Option<Rc<Panel>>> = const { RefCell::new(None) };
}

// ------------------------------------------------------------- the helper

/// Runs the helper: the panel, drawn through X11, until its input closes.
pub fn run() -> Result<(), Box<dyn Error>> {
    #[cfg(target_os = "linux")]
    {
        use slint::winit_030::SlintEvent;
        use slint::winit_030::winit::event_loop::EventLoop;
        use slint::winit_030::winit::platform::x11::{
            EventLoopBuilderExtX11, WindowAttributesExtX11, WindowType,
        };
        let mut event_loop = EventLoop::<SlintEvent>::with_user_event();
        event_loop.with_x11();
        slint::BackendSelector::new()
            .backend_name("winit".into())
            .with_winit_event_loop_builder(event_loop)
            // A utility window stays out of the dock and the app switcher.
            .with_winit_window_attributes_hook(|attributes| {
                attributes.with_x11_window_type(vec![WindowType::Utility])
            })
            .select()?;
    }
    let panel = Rc::new(Panel::new()?);
    let say = |line: &str| {
        let mut out = std::io::stdout().lock();
        let _ = writeln!(out, "{line}");
        let _ = out.flush();
    };
    let window = panel.window();
    window.on_toggle_sharing(move |_| say("sharing"));
    {
        let panel = Rc::downgrade(&panel);
        window.on_open_app(move || {
            if let Some(panel) = panel.upgrade() {
                panel.hide();
            }
            say("open");
        });
    }
    {
        let panel = Rc::downgrade(&panel);
        window.on_get_update(move || {
            if let Some(panel) = panel.upgrade() {
                panel.hide();
            }
            say("update");
        });
    }
    window.on_quit_app(move || say("quit"));
    PANEL.with(|slot| *slot.borrow_mut() = Some(Rc::clone(&panel)));

    std::thread::Builder::new()
        .name("deskmesh-panel-input".into())
        .spawn(|| {
            for line in std::io::stdin().lock().lines() {
                let Ok(line) = line else { break };
                let _ = slint::invoke_from_event_loop(move || follow(&line));
            }
            // The app is gone.
            let _ = slint::invoke_from_event_loop(|| {
                let _ = slint::quit_event_loop();
            });
        })?;
    say("ready");
    slint::run_event_loop_until_quit()?;
    Ok(())
}

/// Does what a line from the app says. In the helper, on the main thread.
fn follow(line: &str) {
    let Some(panel) = PANEL.with(|slot| slot.borrow().clone()) else {
        return;
    };
    if let Some(spot) = spot_from_line(line) {
        panel.toggle(spot);
    } else if line == "hide" {
        panel.hide();
    } else if let Some(state) = PanelState::from_line(line) {
        show_state(panel.window(), &state);
    }
}

fn show_state(window: &crate::gui::TrayPanel, state: &PanelState) {
    window.set_scheme(state.scheme);
    window.set_sharing(state.sharing);
    window.set_heading(state.heading.as_str().into());
    window.set_heading_detail(state.detail.as_str().into());
    window.set_update_title(state.update_title.as_str().into());
    let rows: Vec<PanelRow> = state
        .rows
        .iter()
        .map(|(name, state)| PanelRow {
            name: name.as_str().into(),
            state: state.as_str().into(),
            // Not offered from the helper panel yet.
            can_watch: false,
            watching: false,
        })
        .collect();
    let same = window.get_rows().iter().eq(rows.iter().cloned());
    if !same {
        window.set_rows(std::rc::Rc::new(slint::VecModel::from(rows)).into());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn state_goes_through_a_line_unchanged() {
        let state = PanelState {
            scheme: 2,
            sharing: true,
            heading: "Ready".into(),
            detail: "In use\there".into(),
            update_title: String::new(),
            rows: vec![
                ("Masum".into(), "Controlled".into()),
                ("Mac mini (this one)".into(), "In use".into()),
            ],
        };
        let back = PanelState::from_line(&state.to_line()).unwrap();
        assert_eq!(back.detail, "In use here");
        assert_eq!(back.rows, state.rows);
        assert_eq!(back.scheme, 2);
        assert!(back.sharing);
    }

    #[test]
    fn where_the_icon_is_goes_through_a_line() {
        let spot = Some((1800.0, 0.0, 32.0, 32.0));
        assert_eq!(spot_from_line(&toggle_line(spot)), Some(spot));
        assert_eq!(spot_from_line(&toggle_line(None)), Some(None));
        assert_eq!(spot_from_line("state\t0"), None);
    }
}
