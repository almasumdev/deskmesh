//! `deskmesh spike selftest`: checks input capture, blocking and injection on
//! this computer without anyone touching the keyboard or mouse.
//!
//! DeskMesh injects input and captures it at the same time, then compares
//! what was sent with what arrived. Keys and clicks are only sent while local
//! input is blocked, and only after blocking is proven to work, so nothing
//! leaks into other apps.

use std::error::Error;
use std::sync::mpsc::{self, Receiver};
use std::thread::sleep;
use std::time::{Duration, Instant};

use deskmesh_platform::{self as platform, Capture, Injector, MouseButton, RawEvent};

use crate::report::Report;

type Result<T> = std::result::Result<T, Box<dyn Error>>;

/// Native codes for Shift, Ctrl, Left arrow and A.
#[cfg(target_os = "macos")]
const KEYS: [u32; 4] = [56, 59, 123, 0];
#[cfg(windows)]
const KEYS: [u32; 4] = [0x2A, 0x1D, 0xE04B, 0x1E];
#[cfg(target_os = "linux")]
const KEYS: [u32; 4] = [50, 37, 113, 38];
#[cfg(not(any(target_os = "macos", windows, target_os = "linux")))]
const KEYS: [u32; 4] = [0; 4];

const STEP: (f64, f64) = (5.0, 3.0);
const STEPS: u32 = 10;
/// Allowed error in pixels for summed motion and pointer position.
const TOLERANCE: f64 = 3.0;
const SETTLE: Duration = Duration::from_millis(200);

type Events = Receiver<(Instant, RawEvent)>;

struct Motion {
    count: u32,
    dx: f64,
    dy: f64,
    latencies: Vec<Duration>,
}

pub fn run() -> Result<()> {
    println!(
        "DeskMesh input self-test on {}. Don't touch the keyboard or mouse for about 5 seconds.",
        platform::os_name()
    );
    sleep(Duration::from_secs(1));
    let mut report = Report::default();

    let screens = platform::screens()?;
    report.check(
        "screens",
        !screens.is_empty(),
        format!("{} found", screens.len()),
    );
    let permissions = platform::permissions();
    if !report.check(
        "permissions",
        permissions.all_granted(),
        format!("{permissions:?}"),
    ) {
        return report.finish();
    }

    let (tx, events) = mpsc::channel();
    let capture = Capture::start_including_injected(move |event, _origin| {
        let _ = tx.send((Instant::now(), event));
    })?;
    report.check("capture starts", true, "listening");
    let mut injector = Injector::for_tests()?;

    let home = platform::pointer_position()?;
    let primary = screens.iter().find(|s| s.primary).unwrap_or(&screens[0]);
    injector.move_to(
        primary.x + primary.width / 2.0,
        primary.y + primary.height / 2.0,
    )?;
    sleep(SETTLE);
    drain(&events);

    // 1. Motion is captured and really moves the pointer.
    let before = platform::pointer_position()?;
    let motion = inject_motion(&mut injector, &events)?;
    let after = platform::pointer_position()?;
    check_motion(&mut report, "motion captured", &motion);
    report.check(
        "pointer moves",
        near(after.0 - before.0, total().0) && near(after.1 - before.1, total().1),
        format!(
            "moved {:+.0},{:+.0}, expected {:+.0},{:+.0}",
            after.0 - before.0,
            after.1 - before.1,
            total().0,
            total().1
        ),
    );
    report.info("capture latency", latency_summary(&motion.latencies));

    // 2. While blocked, motion is still captured but the pointer stays put.
    capture.set_swallow(true);
    sleep(Duration::from_millis(50));
    drain(&events);
    let before = platform::pointer_position()?;
    let motion = inject_motion(&mut injector, &events)?;
    let after = platform::pointer_position()?;
    check_motion(&mut report, "motion captured while blocked", &motion);
    let held = report.check(
        "pointer held while blocked",
        near(after.0 - before.0, 0.0) && near(after.1 - before.1, 0.0),
        format!(
            "drifted {:+.0},{:+.0}",
            after.0 - before.0,
            after.1 - before.1
        ),
    );

    if held {
        // 3. Keys while blocked arrive in order with the right codes.
        let [shift, ctrl, left, letter] = KEYS;
        let sent: Vec<(u32, bool)> = [shift, ctrl, left, letter]
            .into_iter()
            .flat_map(|code| [(code, true), (code, false)])
            .collect();
        for &(code, pressed) in &sent {
            injector.key(code, pressed)?;
            sleep(Duration::from_millis(5));
        }
        sleep(SETTLE);
        let got: Vec<(u32, bool)> = drain(&events)
            .into_iter()
            .filter_map(|e| match e {
                RawEvent::Key { code, pressed } => Some((code, pressed)),
                _ => None,
            })
            .collect();
        report.check(
            "keys captured (Shift, Ctrl, Left, A)",
            contains_in_order(&got, &sent),
            format!("sent {sent:?}, got {got:?}"),
        );
        if got.len() > sent.len() {
            report.info(
                "other keys during test",
                format!(
                    "{} real key events seen and blocked",
                    got.len() - sent.len()
                ),
            );
        }

        // 4. Buttons and scroll while blocked.
        let buttons = [MouseButton::Left, MouseButton::Right, MouseButton::Middle];
        for button in buttons {
            injector.button(button, true)?;
            injector.button(button, false)?;
        }
        injector.scroll(0.0, -1.0)?;
        injector.scroll(0.0, 1.0)?;
        injector.scroll(1.0, 0.0)?;
        sleep(SETTLE);
        let got = drain(&events);
        let got_buttons: Vec<(MouseButton, bool)> = got
            .iter()
            .filter_map(|e| match *e {
                RawEvent::Button {
                    button, pressed, ..
                } => Some((button, pressed)),
                _ => None,
            })
            .collect();
        let sent_buttons: Vec<(MouseButton, bool)> = buttons
            .into_iter()
            .flat_map(|b| [(b, true), (b, false)])
            .collect();
        report.check(
            "buttons captured",
            contains_in_order(&got_buttons, &sent_buttons),
            format!("got {got_buttons:?}"),
        );
        let scrolls: Vec<(f64, f64)> = got
            .iter()
            .filter_map(|e| match *e {
                RawEvent::Scroll { dx, dy } => Some((dx, dy)),
                _ => None,
            })
            .collect();
        let directions_ok =
            scrolls.len() == 3 && scrolls[0].1 < 0.0 && scrolls[1].1 > 0.0 && scrolls[2].0 > 0.0;
        report.check(
            "scroll captured (down, up, right)",
            directions_ok,
            format!("got {scrolls:?}"),
        );

        // macOS apps read the click count from each event.
        #[cfg(target_os = "macos")]
        {
            let press_left = |injector: &mut Injector, times: usize| -> Result<()> {
                for _ in 0..times {
                    injector.button(MouseButton::Left, true)?;
                    injector.button(MouseButton::Left, false)?;
                }
                Ok(())
            };
            // Far enough apart that these don't continue the clicks above.
            sleep(platform::double_click_interval() + SETTLE);
            press_left(&mut injector, 3)?;
            sleep(SETTLE);
            let quick = left_click_counts(&drain(&events));
            report.check(
                "three quick clicks count 1, 2, 3, on press and release",
                quick == [1, 1, 2, 2, 3, 3],
                format!("got {quick:?}"),
            );
            sleep(platform::double_click_interval() + SETTLE);
            press_left(&mut injector, 1)?;
            sleep(platform::double_click_interval() + SETTLE);
            press_left(&mut injector, 1)?;
            sleep(SETTLE);
            let slow = left_click_counts(&drain(&events));
            report.check(
                "two slow clicks stay single",
                slow == [1, 1, 1, 1],
                format!("got {slow:?}"),
            );
        }
    } else {
        report.info(
            "keys/buttons/scroll",
            "skipped, because blocking failed and they could reach other apps",
        );
    }

    // 5. After unblocking, the pointer moves again.
    capture.set_swallow(false);
    sleep(Duration::from_millis(50));
    drain(&events);
    let before = platform::pointer_position()?;
    inject_motion(&mut injector, &events)?;
    let after = platform::pointer_position()?;
    report.check(
        "pointer moves after unblocking",
        near(after.0 - before.0, total().0) && near(after.1 - before.1, total().1),
        format!(
            "moved {:+.0},{:+.0}",
            after.0 - before.0,
            after.1 - before.1
        ),
    );

    injector.release_all();
    injector.move_to(home.0, home.1)?;
    drop(capture);
    report.finish()
}

fn total() -> (f64, f64) {
    (STEP.0 * f64::from(STEPS), STEP.1 * f64::from(STEPS))
}

/// True if every item of `sent` appears in `got`, in order. Real input that
/// happens during the test can add extra events in between.
fn contains_in_order<T: PartialEq>(got: &[T], sent: &[T]) -> bool {
    let mut got = got.iter();
    sent.iter().all(|s| got.any(|g| g == s))
}

fn near(value: f64, expected: f64) -> bool {
    (value - expected).abs() <= TOLERANCE
}

fn drain(events: &Events) -> Vec<RawEvent> {
    events.try_iter().map(|(_, e)| e).collect()
}

fn inject_motion(injector: &mut Injector, events: &Events) -> Result<Motion> {
    let mut sent_at = Vec::new();
    for _ in 0..STEPS {
        sent_at.push(Instant::now());
        injector.move_by(STEP.0, STEP.1)?;
        sleep(Duration::from_millis(10));
    }
    sleep(SETTLE);
    let mut motion = Motion {
        count: 0,
        dx: 0.0,
        dy: 0.0,
        latencies: Vec::new(),
    };
    for (at, event) in events.try_iter() {
        if let RawEvent::Motion { dx, dy, .. } = event {
            if let Some(sent) = sent_at.get(motion.count as usize) {
                motion.latencies.push(at.saturating_duration_since(*sent));
            }
            motion.count += 1;
            motion.dx += dx;
            motion.dy += dy;
        }
    }
    Ok(motion)
}

fn check_motion(report: &mut Report, name: &str, m: &Motion) {
    let (tx, ty) = total();
    report.check(
        name,
        m.count >= STEPS && near(m.dx, tx) && near(m.dy, ty),
        format!(
            "{} events, total {:+.0},{:+.0}, expected {STEPS} events, {tx:+.0},{ty:+.0}",
            m.count, m.dx, m.dy
        ),
    );
}

fn latency_summary(latencies: &[Duration]) -> String {
    if latencies.is_empty() {
        return "no samples".into();
    }
    let mut sorted = latencies.to_vec();
    sorted.sort();
    let ms = |d: Duration| d.as_secs_f64() * 1000.0;
    format!(
        "median {:.2} ms, max {:.2} ms ({} samples, inject call to capture)",
        ms(sorted[sorted.len() / 2]),
        ms(sorted[sorted.len() - 1]),
        sorted.len()
    )
}

#[cfg(target_os = "macos")]
fn left_click_counts(events: &[RawEvent]) -> Vec<i64> {
    events
        .iter()
        .filter_map(|e| match *e {
            RawEvent::Button {
                button: MouseButton::Left,
                clicks,
                ..
            } => Some(clicks),
            _ => None,
        })
        .collect()
}
