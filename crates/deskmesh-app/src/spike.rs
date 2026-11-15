//! `deskmesh spike …`: small commands that prove keyboard and mouse capture
//! and injection work on this computer (Phase 1, milestone M1).

use std::error::Error;
use std::sync::mpsc;
use std::thread::sleep;
use std::time::{Duration, Instant};

use deskmesh_platform::{self as platform, Capture, Injector, Origin, RawEvent};

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Physical keys for the word "deskmesh" in this OS's native key codes.
#[cfg(target_os = "macos")]
const WORD_KEYS: &[u32] = &[2, 14, 1, 40, 46, 14, 1, 4];
#[cfg(windows)]
const WORD_KEYS: &[u32] = &[0x20, 0x12, 0x1F, 0x25, 0x32, 0x12, 0x1F, 0x23];
#[cfg(target_os = "linux")]
const WORD_KEYS: &[u32] = &[40, 26, 39, 45, 58, 26, 39, 43];
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
const WORD_KEYS: &[u32] = &[];

pub const USAGE: &str = "\
Spike commands (Phase 1 platform tests):
  spike screens            List displays
  spike permissions        Show input permissions; on macOS, ask for missing ones
  spike capture [SECONDS]  Print keyboard and mouse events (default 10, max 60)
  spike block [SECONDS]    Like capture, but blocks local input (default 5, max 10)
  spike inject             Move the pointer, type \"deskmesh\" and scroll
  spike selftest           Automatic check of capture, blocking and injection (hands off)";

pub fn run(args: &[&str]) -> Result<()> {
    match args {
        ["screens"] => screens(),
        ["permissions"] => permissions(),
        ["capture"] => capture(10, false),
        ["capture", s] => capture(seconds(s, 60)?, false),
        ["block"] => capture(5, true),
        ["block", s] => capture(seconds(s, 10)?, true),
        ["inject"] => inject(),
        ["selftest"] => crate::selftest::run(),
        _ => Err(format!("unknown spike command\n\n{USAGE}").into()),
    }
}

fn seconds(arg: &str, max: u64) -> Result<u64> {
    match arg.parse::<u64>() {
        Ok(n) if (1..=max).contains(&n) => Ok(n),
        _ => Err(format!("seconds must be a number from 1 to {max}, got \"{arg}\"").into()),
    }
}

fn screens() -> Result<()> {
    for s in platform::screens()? {
        println!(
            "#{:<2} at {:>6.0},{:<6.0} size {:>5.0} x {:<5.0} scale {:.2}{}",
            s.id,
            s.x,
            s.y,
            s.width,
            s.height,
            s.scale,
            if s.primary { "  (primary)" } else { "" }
        );
    }
    Ok(())
}

fn permissions() -> Result<()> {
    let p = platform::permissions();
    let show = |granted| if granted { "granted" } else { "MISSING" };
    println!("Accessibility:    {}", show(p.accessibility));
    println!("Input Monitoring: {}", show(p.input_monitoring));
    if !p.all_granted() {
        platform::request_permissions();
        println!(
            "\nmacOS should now ask for access. Allow your terminal app in \
             System Settings → Privacy & Security (Accessibility and Input Monitoring), \
             then quit and reopen the terminal."
        );
    }
    Ok(())
}

fn capture(seconds: u64, block: bool) -> Result<()> {
    let (tx, rx) = mpsc::channel();
    let capture = Capture::start(move |event, origin| {
        let _ = tx.send((event, origin));
    })?;
    if block {
        println!(
            "Blocking this computer's keyboard and mouse for {seconds} s. \
             Events still print below, and input comes back by itself."
        );
        capture.set_swallow(true);
    } else {
        println!("Printing input for {seconds} s. Move the mouse, click, scroll and type.");
    }

    let end = Instant::now() + Duration::from_secs(seconds);
    let mut motion = MotionSummary::default();
    while let Some(left) = end.checked_duration_since(Instant::now()) {
        match rx.recv_timeout(left.min(Duration::from_millis(100))) {
            Ok((RawEvent::Motion { x, y, dx, dy }, _)) => motion.add(x, y, dx, dy),
            Ok((event, origin)) => {
                motion.flush();
                let from = if origin == Origin::Device {
                    ""
                } else {
                    "  (from another program)"
                };
                println!("{}{from}", describe(event));
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        motion.flush_if_due();
    }
    motion.flush();
    drop(capture);
    println!("Done. Input is back to normal.");
    Ok(())
}

fn describe(event: RawEvent) -> String {
    let state = |pressed| if pressed { "down" } else { "up" };
    match event {
        RawEvent::Button {
            button, pressed, ..
        } => format!("button {button:?} {}", state(pressed)),
        RawEvent::Scroll { dx, dy } => format!("scroll dx {dx:+.2} dy {dy:+.2}"),
        RawEvent::Key { code, pressed } => format!("key {code} (0x{code:04X}) {}", state(pressed)),
        RawEvent::Motion { .. } => String::new(),
    }
}

/// Pointer motion arrives hundreds of times a second, so it is summed and
/// printed a few times a second instead.
#[derive(Default)]
struct MotionSummary {
    count: u32,
    dx: f64,
    dy: f64,
    at: (f64, f64),
    since: Option<Instant>,
}

impl MotionSummary {
    fn add(&mut self, x: f64, y: f64, dx: f64, dy: f64) {
        self.count += 1;
        self.dx += dx;
        self.dy += dy;
        self.at = (x, y);
        self.since.get_or_insert_with(Instant::now);
    }

    fn flush_if_due(&mut self) {
        if self
            .since
            .is_some_and(|t| t.elapsed() >= Duration::from_millis(250))
        {
            self.flush();
        }
    }

    fn flush(&mut self) {
        if self.count > 0 {
            println!(
                "pointer: {:>3} moves, total {:+5.0},{:+5.0}, OS position {:.0},{:.0}",
                self.count, self.dx, self.dy, self.at.0, self.at.1
            );
        }
        *self = Self::default();
    }
}

fn inject() -> Result<()> {
    let mut injector = Injector::new()?;
    println!(
        "In 3 seconds DeskMesh will move the pointer in a square, type \"deskmesh\" \
         and scroll down and back up.\nClick into an empty text editor now."
    );
    for n in (1..=3).rev() {
        println!("{n}...");
        sleep(Duration::from_secs(1));
    }

    for (dx, dy) in [(5.0, 0.0), (0.0, 5.0), (-5.0, 0.0), (0.0, -5.0)] {
        for _ in 0..40 {
            injector.move_by(dx, dy)?;
            sleep(Duration::from_millis(8));
        }
    }
    for &code in WORD_KEYS {
        injector.key(code, true)?;
        sleep(Duration::from_millis(15));
        injector.key(code, false)?;
        sleep(Duration::from_millis(25));
    }
    for dy in [-1.0, -1.0, -1.0, 1.0, 1.0, 1.0] {
        injector.scroll(0.0, dy)?;
        sleep(Duration::from_millis(150));
    }
    injector.release_all();
    println!(
        "Done. Expected: the pointer drew a square and ended where it started, \
         \"deskmesh\" was typed, and the page scrolled down 3 and back up 3."
    );
    Ok(())
}
