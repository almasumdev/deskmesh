//! The pointer going into a Watch window's picture and out again.

use super::*;
use crate::view::Rect;

fn id(name: &str) -> DeviceId {
    DeviceId::of_certificate(name.as_bytes())
}

fn screen(width: f64, height: f64, scale: f64) -> Screen {
    Screen {
        x: 0.0,
        y: 0.0,
        width,
        height,
        scale,
        primary: true,
    }
}

fn peer(os: Os) -> PeerInfo {
    PeerInfo {
        os,
        swap_ctrl_meta: true,
        speed: 1.0,
        may_control: true,
    }
}

/// The Mac's 1512x982 screen shown at half size in a window on the PC, with
/// nothing cut off.
fn picture() -> Rect {
    Rect {
        x: 1000.0,
        y: 400.0,
        width: 756.0,
        height: 491.0,
    }
}

fn view_of(mac: DeviceId) -> ViewArea {
    ViewArea {
        id: 7,
        peer: mac,
        shows: Shown::Screen(0),
        area: picture(),
        picture: picture(),
        window: None,
    }
}

/// A Windows PC (2560x1440) with a Watch window showing a Mac, which isn't
/// placed next to it in the layout.
fn pc_watching_mac() -> (Engine, DeviceId) {
    let mac = id("mac");
    let mut engine = Engine::new(Os::Windows, vec![screen(2560.0, 1440.0, 1.25)]);
    engine.peer_connected(mac, peer(Os::Mac));
    engine.set_views(vec![view_of(mac)]);
    (engine, mac)
}

/// The Mac, ready to be controlled by the PC.
fn mac_watched_by_pc() -> (Engine, DeviceId) {
    let pc = id("pc");
    let mut engine = Engine::new(Os::Mac, vec![screen(1512.0, 982.0, 2.0)]);
    engine.peer_connected(pc, peer(Os::Windows));
    (engine, pc)
}

fn move_to(engine: &mut Engine, from: (f64, f64), to: (f64, f64)) -> Vec<Action> {
    engine.on_local(LocalInput::Motion {
        x: to.0,
        y: to.1,
        dx: to.0 - from.0,
        dy: to.1 - from.1,
    })
}

fn sent(actions: &[Action]) -> Vec<&Session> {
    actions
        .iter()
        .filter_map(|a| match a {
            Action::Send(_, msg) => Some(msg),
            _ => None,
        })
        .collect()
}

fn landed_at(actions: &[Action]) -> Option<(f64, f64)> {
    actions.iter().find_map(|a| match a {
        Action::LandAt(x, y) => Some((*x, *y)),
        _ => None,
    })
}

fn moved_to(actions: &[Action]) -> Option<(f64, f64)> {
    actions.iter().rev().find_map(|a| match a {
        Action::Inject(Inject::MoveTo(x, y)) => Some((*x, *y)),
        _ => None,
    })
}

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 0.01
}

/// Moves the PC's pointer onto the picture from just left of it, a quarter of
/// the way down.
fn enter(engine: &mut Engine) -> Vec<Action> {
    move_to(engine, (990.0, 522.75), (980.0, 522.75));
    move_to(engine, (980.0, 522.75), (1010.0, 522.75))
}

#[test]
fn moving_onto_a_picture_hands_control_to_the_same_spot_there() {
    let (mut engine, mac) = pc_watching_mac();
    let actions = enter(&mut engine);
    assert_eq!(engine.mode(), Mode::Sending(mac));
    assert!(actions.contains(&Action::Block(true)));
    match sent(&actions)[..] {
        [Session::EnterView { screen, x, y, held }] => {
            assert_eq!(*screen, 0);
            assert!(close(*x, 10.0 / 756.0), "x {x}");
            assert!(close(*y, 0.25), "y {y}");
            assert!(held.is_empty());
        }
        ref other => panic!("expected one EnterView, got {other:?}"),
    }
}

#[test]
fn the_bars_beside_a_fitted_picture_are_not_the_screen() {
    // The window is wider than the picture, which has bars beside it. Only
    // the picture itself takes the pointer.
    let (mut engine, mac) = pc_watching_mac();
    move_to(&mut engine, (900.0, 500.0), (950.0, 500.0));
    move_to(&mut engine, (950.0, 500.0), (999.0, 500.0));
    assert_eq!(engine.mode(), Mode::Local);
    move_to(&mut engine, (999.0, 500.0), (1000.0, 500.0));
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn view_only_or_a_disconnected_computer_keeps_the_pointer_here() {
    let (mut engine, mac) = pc_watching_mac();
    // View only: the window stops offering its picture.
    engine.set_views(Vec::new());
    enter(&mut engine);
    assert_eq!(engine.mode(), Mode::Local);

    let (mut engine, mac_again) = pc_watching_mac();
    assert_eq!(mac, mac_again);
    engine.peer_disconnected(mac);
    enter(&mut engine);
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn a_picture_that_appears_under_the_pointer_waits_for_it_to_move_onto_it() {
    let mac = id("mac");
    let mut engine = Engine::new(Os::Windows, vec![screen(2560.0, 1440.0, 1.25)]);
    engine.peer_connected(mac, peer(Os::Mac));
    move_to(&mut engine, (1090.0, 600.0), (1100.0, 600.0));
    // The window opens where the pointer is.
    engine.set_views(vec![view_of(mac)]);
    move_to(&mut engine, (1100.0, 600.0), (1120.0, 600.0));
    assert_eq!(engine.mode(), Mode::Local);
    // Off it and back on.
    move_to(&mut engine, (1120.0, 600.0), (1120.0, 390.0));
    move_to(&mut engine, (1120.0, 390.0), (1120.0, 410.0));
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn a_picture_behind_another_window_keeps_the_pointer_here() {
    fn other_window(_: f64, _: f64) -> Option<u64> {
        Some(99)
    }
    fn the_viewer(_: f64, _: f64) -> Option<u64> {
        Some(5)
    }
    fn cannot_tell(_: f64, _: f64) -> Option<u64> {
        None
    }
    for (probe, takes_it) in [
        (other_window as WindowProbe, false),
        (the_viewer, true),
        (cannot_tell, true),
    ] {
        let (mut engine, mac) = pc_watching_mac();
        let mut view = view_of(mac);
        view.window = Some(5);
        engine.set_views(vec![view]);
        engine.set_window_probe(probe);
        enter(&mut engine);
        assert_eq!(engine.mode() == Mode::Sending(mac), takes_it);
    }
}

#[test]
fn a_held_button_or_the_lock_keeps_the_pointer_here() {
    let (mut engine, mac) = pc_watching_mac();
    engine.on_local(LocalInput::Button {
        button: Button::Left,
        pressed: true,
    });
    enter(&mut engine);
    assert_eq!(engine.mode(), Mode::Local);

    let (mut engine, _) = pc_watching_mac();
    engine.on_local(LocalInput::Key {
        code: 0x46, // Scroll Lock
        pressed: true,
    });
    enter(&mut engine);
    assert_eq!(engine.mode(), Mode::Local, "locked");
    assert_ne!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn a_cut_off_picture_is_matched_by_the_whole_screen() {
    let (mut engine, mac) = pc_watching_mac();
    // Filled: the picture is wider than the window shows, by 100 each side.
    let mut view = view_of(mac);
    view.picture.x -= 100.0;
    view.picture.width += 200.0;
    engine.set_views(vec![view]);
    let actions = enter(&mut engine);
    match sent(&actions)[..] {
        [Session::EnterView { x, .. }] => assert!(close(*x, 110.0 / 956.0), "x {x}"),
        ref other => panic!("expected one EnterView, got {other:?}"),
    }
}

#[test]
fn over_the_picture_the_pointer_keeps_pace_with_the_hand() {
    let (mut engine, mac) = pc_watching_mac();
    enter(&mut engine);
    let actions = engine.on_local(LocalInput::Motion {
        x: 0.0,
        y: 0.0,
        dx: 75.6,
        dy: -49.1,
    });
    match actions[..] {
        [Action::Motion(to, motion)] => {
            assert_eq!(to, mac);
            assert!(close(f64::from(motion.dx), 0.1), "dx {}", motion.dx);
            assert!(close(f64::from(motion.dy), -0.1), "dy {}", motion.dy);
        }
        ref other => panic!("expected one movement, got {other:?}"),
    }
}

#[test]
fn the_watched_computer_puts_its_pointer_at_the_matching_spot() {
    let (mut engine, pc) = mac_watched_by_pc();
    let actions = engine.on_session(
        pc,
        Session::EnterView {
            screen: 0,
            x: 0.5,
            y: 0.25,
            held: vec![usage::LEFT_SHIFT],
        },
    );
    assert_eq!(engine.mode(), Mode::Receiving(pc));
    assert_eq!(sent(&actions), [&Session::Entered]);
    let (x, y) = moved_to(&actions).unwrap();
    assert!(close(x, 755.5) && close(y, 245.25), "at {x},{y}");
    assert_eq!(landed_at(&actions), Some((x, y)));
    // Shift held on the PC is held here too.
    assert!(actions.contains(&Action::Inject(Inject::Key(
        Os::Mac.from_hid(usage::LEFT_SHIFT).unwrap(),
        true
    ))));
    // Movement is in fractions of the screen.
    let actions = engine.on_motion(
        pc,
        Motion {
            seq: 1,
            dx: 0.1,
            dy: 0.0,
        },
    );
    let (x, _) = moved_to(&actions).unwrap();
    assert!(close(x, 755.5 + 151.2), "x {x}");
}

#[test]
fn leaving_the_watched_screen_on_any_side_goes_back_to_the_viewer() {
    for (edge, dx, dy) in [
        (Edge::Left, -0.6, 0.0),
        (Edge::Right, 0.6, 0.0),
        (Edge::Top, 0.0, -0.6),
        (Edge::Bottom, 0.0, 0.6),
    ] {
        let (mut engine, pc) = mac_watched_by_pc();
        engine.on_session(
            pc,
            Session::EnterView {
                screen: 0,
                x: 0.5,
                y: 0.5,
                held: vec![usage::LEFT_SHIFT],
            },
        );
        let actions = engine.on_motion(
            pc,
            Motion {
                seq: 1,
                dx: dx as f32,
                dy: dy as f32,
            },
        );
        assert_eq!(engine.mode(), Mode::Local, "{edge:?}");
        // Whatever the controller held is let go.
        assert!(actions.contains(&Action::Inject(Inject::ReleaseAll)));
        match sent(&actions)[..] {
            [
                Session::Overshoot { past },
                Session::LeftView {
                    edge: left,
                    position,
                },
            ] => {
                assert_eq!(*left, edge);
                // Half way along, and a tenth of the screen past it.
                assert!(close(*position, 0.5), "{edge:?} position {position}");
                assert!(close(f64::from(*past), 0.1), "{edge:?} past {past}");
            }
            ref other => panic!("{edge:?}: expected Overshoot and LeftView, got {other:?}"),
        }
    }
}

#[test]
fn a_drag_stays_on_the_watched_screen() {
    let (mut engine, pc) = mac_watched_by_pc();
    engine.on_session(
        pc,
        Session::EnterView {
            screen: 0,
            x: 0.5,
            y: 0.5,
            held: vec![],
        },
    );
    engine.on_session(
        pc,
        Session::Button {
            button: Button::Left,
            pressed: true,
        },
    );
    let actions = engine.on_motion(
        pc,
        Motion {
            seq: 1,
            dx: 0.6,
            dy: 0.0,
        },
    );
    assert_eq!(engine.mode(), Mode::Receiving(pc));
    assert_eq!(moved_to(&actions), Some((1511.0, 490.5)));
}

#[test]
fn coming_back_lands_just_outside_the_picture_level_with_where_it_left() {
    let picture = picture();
    for (edge, position, expected) in [
        (Edge::Left, 0.5, (1000.0 - 3.0 - 7.56, 400.0 + 245.5)),
        (Edge::Right, 0.5, (1755.0 + 3.0 + 7.56, 400.0 + 245.5)),
        (Edge::Top, 0.25, (1000.0 + 189.0, 400.0 - 3.0 - 4.91)),
        (Edge::Bottom, 0.25, (1000.0 + 189.0, 890.0 + 3.0 + 4.91)),
    ] {
        let (mut engine, mac) = pc_watching_mac();
        enter(&mut engine);
        engine.on_session(mac, Session::Entered);
        // A hundredth of the screen past the edge.
        engine.on_session(mac, Session::Overshoot { past: 0.01 });
        let actions = engine.on_session(mac, Session::LeftView { edge, position });
        assert_eq!(engine.mode(), Mode::Local, "{edge:?}");
        assert!(actions.contains(&Action::Block(false)));
        let (x, y) = landed_at(&actions).unwrap();
        assert!(
            close(x, expected.0) && close(y, expected.1),
            "{edge:?}: landed at {x},{y}, expected {expected:?}"
        );
        assert!(!picture.contains((x, y)));
        // Moving straight back onto the picture takes control there again.
        let toward = (picture.x + 300.0, picture.y + 200.0);
        let step = (
            (toward.0 - x).signum() * 20.0,
            (toward.1 - y).signum() * 20.0,
        );
        let step = match edge {
            Edge::Left | Edge::Right => (step.0, 0.0),
            Edge::Top | Edge::Bottom => (0.0, step.1),
        };
        move_to(&mut engine, (x, y), (x + step.0, y + step.1));
        assert_eq!(engine.mode(), Mode::Sending(mac), "{edge:?}: back in");
    }
}

#[test]
fn movement_on_the_way_back_carries_on_beside_the_picture() {
    let (mut engine, mac) = pc_watching_mac();
    enter(&mut engine);
    engine.on_session(mac, Session::Entered);
    // Sent: a tenth of the screen to the left. The Mac had followed only
    // half of it when the pointer left.
    engine.on_local(LocalInput::Motion {
        x: 0.0,
        y: 0.0,
        dx: -75.6,
        dy: 0.0,
    });
    let visit = engine.course(mac).unwrap().visit;
    engine.on_session(
        mac,
        Session::HandedBack {
            course: Course {
                visit,
                x: -0.05,
                y: 0.0,
            },
        },
    );
    engine.on_session(mac, Session::Overshoot { past: 0.0 });
    let actions = engine.on_session(
        mac,
        Session::LeftView {
            edge: Edge::Left,
            position: 0.5,
        },
    );
    let (x, _) = landed_at(&actions).unwrap();
    assert!(close(x, 1000.0 - 3.0 - 37.8), "x {x}");
}

#[test]
fn nothing_beyond_a_side_leaves_the_pointer_on_the_picture_until_it_moves_off() {
    let (mut engine, mac) = pc_watching_mac();
    // The picture fills the screen's left part, against its left edge.
    let mut view = view_of(mac);
    view.area.x = 0.0;
    view.picture.x = 0.0;
    engine.set_views(vec![view]);
    move_to(&mut engine, (100.0, 380.0), (100.0, 390.0));
    move_to(&mut engine, (100.0, 390.0), (100.0, 410.0));
    assert_eq!(engine.mode(), Mode::Sending(mac));
    engine.on_session(mac, Session::Entered);
    let actions = engine.on_session(
        mac,
        Session::LeftView {
            edge: Edge::Left,
            position: 0.5,
        },
    );
    assert_eq!(engine.mode(), Mode::Local);
    let (x, y) = landed_at(&actions).unwrap();
    assert_eq!(x, 0.0);
    // Moving about on the picture uses this computer.
    move_to(&mut engine, (x, y), (x + 50.0, y));
    assert_eq!(engine.mode(), Mode::Local);
    // Off it, by the top, and back on.
    move_to(&mut engine, (x + 50.0, y), (x + 50.0, 390.0));
    move_to(&mut engine, (x + 50.0, 390.0), (x + 50.0, 405.0));
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn closing_the_window_brings_the_pointer_back() {
    let (mut engine, mac) = pc_watching_mac();
    enter(&mut engine);
    engine.on_session(mac, Session::Entered);
    let actions = engine.set_views(Vec::new());
    assert_eq!(engine.mode(), Mode::Local);
    assert_eq!(sent(&actions), [&Session::Leave]);
    assert_eq!(landed_at(&actions), Some((1378.0, 645.5)));
    assert!(actions.contains(&Action::Block(false)));
}

#[test]
fn a_window_moved_while_in_use_is_where_the_pointer_comes_back() {
    let (mut engine, mac) = pc_watching_mac();
    enter(&mut engine);
    engine.on_session(mac, Session::Entered);
    let mut moved = view_of(mac);
    moved.area.x -= 500.0;
    moved.picture.x -= 500.0;
    assert!(engine.set_views(vec![moved]).is_empty());
    assert_eq!(engine.mode(), Mode::Sending(mac));
    let actions = engine.on_session(
        mac,
        Session::LeftView {
            edge: Edge::Left,
            position: 0.5,
        },
    );
    assert_eq!(landed_at(&actions), Some((497.0, 645.5)));
}

#[test]
fn losing_the_watched_computer_brings_the_pointer_back_onto_the_picture() {
    let (mut engine, mac) = pc_watching_mac();
    enter(&mut engine);
    engine.on_session(mac, Session::Entered);
    let actions = engine.peer_disconnected(mac);
    assert_eq!(engine.mode(), Mode::Local);
    let at = landed_at(&actions).unwrap();
    assert_eq!(at, (1010.0, 522.75));
    // It came back, rather than moved onto the picture: that takes leaving it
    // first, even with the computer connected again.
    engine.peer_connected(mac, peer(Os::Mac));
    move_to(&mut engine, at, (1100.0, 522.75));
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn the_watched_computer_s_own_mouse_takes_it_back() {
    let (mut engine, mac) = pc_watching_mac();
    enter(&mut engine);
    engine.on_session(mac, Session::Entered);
    engine.on_session(mac, Session::Takeover);
    assert_eq!(engine.mode(), Mode::Local);
    // The release shortcut and jump shortcuts work as ever too.
    let (mut engine, mac) = pc_watching_mac();
    enter(&mut engine);
    engine.on_session(mac, Session::Entered);
    for code in [0x1D, 0x38, 0x2A, 0x01] {
        engine.on_local(LocalInput::Key {
            code,
            pressed: true,
        });
    }
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn a_normal_crossing_still_works_beside_a_watch_window() {
    let (mut engine, mac) = pc_watching_mac();
    engine.set_layout(HashMap::from([(Edge::Right, mac)]));
    let actions = engine.on_local(LocalInput::Motion {
        x: 2559.0,
        y: 100.0,
        dx: 5.0,
        dy: 0.0,
    });
    assert_eq!(engine.mode(), Mode::Sending(mac));
    assert!(matches!(sent(&actions)[..], [Session::Enter { .. }]));
}

/// Passes what each engine sends to the other, until neither has more to say,
/// and returns what the controller did on the way.
fn pump(controller: &mut Engine, target: &mut Engine, first: Vec<Action>) -> Vec<Action> {
    let (pc, mac) = (id("pc"), id("mac"));
    let mut done = Vec::new();
    let mut to_target = first;
    for _ in 0..10 {
        let mut back = Vec::new();
        for action in to_target.drain(..) {
            match action {
                Action::Send(to, msg) if to == mac => back.extend(target.on_session(pc, msg)),
                Action::Motion(to, motion) if to == mac => {
                    back.extend(target.on_motion_along(pc, motion, controller.course(mac)))
                }
                other => done.push(other),
            }
        }
        for action in back {
            match action {
                Action::Send(to, msg) if to == pc => {
                    to_target.extend(controller.on_session(mac, msg));
                }
                _ => {}
            }
        }
        if to_target.is_empty() {
            break;
        }
    }
    done
}

#[test]
fn in_and_out_through_the_picture_loses_no_movement() {
    let (mut pc_engine, mac) = pc_watching_mac();
    let (mut mac_engine, _) = mac_watched_by_pc();
    let first = enter(&mut pc_engine);
    pump(&mut pc_engine, &mut mac_engine, first);
    assert_eq!(mac_engine.mode(), Mode::Receiving(id("pc")));
    assert_eq!(pc_engine.mode(), Mode::Sending(mac));
    // Entered 10 units into the picture; 30 more to the left takes it 20
    // past the picture's left side, which is where it lands here, plus the
    // margin.
    let actions = pc_engine.on_local(LocalInput::Motion {
        x: 0.0,
        y: 0.0,
        dx: -30.0,
        dy: 0.0,
    });
    let done = pump(&mut pc_engine, &mut mac_engine, actions);
    assert_eq!(pc_engine.mode(), Mode::Local);
    assert_eq!(mac_engine.mode(), Mode::Local);
    let (x, y) = landed_at(&done).unwrap();
    // The Mac's pointer stops at its last pixel, so the edge pixel itself
    // counts as reached and not passed, as at any crossing.
    assert!((x - (1000.0 - 3.0 - 20.0)).abs() < 1.5, "x {x}");
    assert!((y - 522.75).abs() < 1.0, "y {y}");
}

// ---------------------------------------------- a single watched window

thread_local! {
    /// Where the Mac's watched window is, as the system would say. Each test
    /// runs on a thread of its own, so each has its own window.
    static WINDOW: std::cell::Cell<Option<(f64, f64, f64, f64)>> =
        const { std::cell::Cell::new(None) };
}

const WATCHED_WINDOW: u64 = 0x4242;

fn window_here(id: u64) -> Option<(f64, f64, f64, f64)> {
    if id == WATCHED_WINDOW {
        WINDOW.with(std::cell::Cell::get)
    } else {
        None
    }
}

/// The Mac, with one of its windows, 800x600 at 200,100, watched by the PC.
fn mac_window_watched_by_pc() -> (Engine, DeviceId) {
    let (mut engine, pc) = mac_watched_by_pc();
    engine.set_window_frame(window_here);
    WINDOW.with(|w| w.set(Some((200.0, 100.0, 800.0, 600.0))));
    (engine, pc)
}

fn enter_window(engine: &mut Engine, pc: DeviceId, x: f64, y: f64) -> Vec<Action> {
    engine.on_session(
        pc,
        Session::EnterWindowView {
            window: WATCHED_WINDOW,
            x,
            y,
            held: vec![],
        },
    )
}

/// The window moves to `frame` (or goes, for `None`), and enough time passes
/// for the Mac to look again.
fn window_becomes(engine: &mut Engine, frame: Option<(f64, f64, f64, f64)>) {
    WINDOW.with(|w| w.set(frame));
    if let Some((id, _)) = engine.view_window {
        let long_ago = Instant::now()
            .checked_sub(WINDOW_FRAME_EVERY * 2)
            .unwrap_or_else(Instant::now);
        engine.view_window = Some((id, long_ago));
    }
}

fn motion(seq: u32, dx: f64, dy: f64) -> Motion {
    Motion {
        seq,
        dx: dx as f32,
        dy: dy as f32,
    }
}

#[test]
fn moving_onto_a_window_s_picture_enters_that_window() {
    let (mut engine, mac) = pc_watching_mac();
    let mut view = view_of(mac);
    view.shows = Shown::Window(WATCHED_WINDOW);
    engine.set_views(vec![view]);
    let actions = enter(&mut engine);
    assert_eq!(engine.mode(), Mode::Sending(mac));
    match sent(&actions)[..] {
        [Session::EnterWindowView { window, x, y, held }] => {
            assert_eq!(*window, WATCHED_WINDOW);
            assert!(close(*x, 10.0 / 756.0), "x {x}");
            assert!(close(*y, 0.25), "y {y}");
            assert!(held.is_empty());
        }
        ref other => panic!("expected one EnterWindowView, got {other:?}"),
    }
    // Leaving the window comes back beside the picture, as for a screen.
    engine.on_session(mac, Session::Entered);
    let actions = engine.on_session(
        mac,
        Session::LeftView {
            edge: Edge::Left,
            position: 0.5,
        },
    );
    assert_eq!(engine.mode(), Mode::Local);
    let (x, y) = landed_at(&actions).unwrap();
    assert!(close(x, 997.0) && close(y, 645.5), "at {x},{y}");
}

#[test]
fn the_watched_window_gets_the_pointer_at_the_matching_spot() {
    let (mut engine, pc) = mac_window_watched_by_pc();
    let actions = enter_window(&mut engine, pc, 0.5, 0.25);
    assert_eq!(engine.mode(), Mode::Receiving(pc));
    assert_eq!(sent(&actions), [&Session::Entered]);
    let (x, y) = moved_to(&actions).unwrap();
    assert!(
        close(x, 200.0 + 0.5 * 799.0) && close(y, 100.0 + 0.25 * 599.0),
        "at {x},{y}"
    );
    // Movement is in fractions of the window, not the screen.
    let actions = engine.on_motion(pc, motion(1, 0.1, 0.0));
    let (moved, _) = moved_to(&actions).unwrap();
    assert!(close(moved, x + 80.0), "x {moved}");
}

#[test]
fn a_window_that_can_t_be_found_keeps_the_pointer_with_the_watcher() {
    let (mut engine, pc) = mac_window_watched_by_pc();
    WINDOW.with(|w| w.set(None));
    let actions = enter_window(&mut engine, pc, 0.5, 0.5);
    assert_eq!(engine.mode(), Mode::Local);
    assert_eq!(
        sent(&actions),
        [&Session::Refused {
            reason: Refusal::NotReady
        }]
    );
    // Nor without a way to ask where windows are.
    let (mut engine, pc) = mac_watched_by_pc();
    enter_window(&mut engine, pc, 0.5, 0.5);
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn leaving_the_watched_window_on_any_side_goes_back_to_the_viewer() {
    for (edge, dx, dy) in [
        (Edge::Left, -0.6, 0.0),
        (Edge::Right, 0.6, 0.0),
        (Edge::Top, 0.0, -0.6),
        (Edge::Bottom, 0.0, 0.6),
    ] {
        let (mut engine, pc) = mac_window_watched_by_pc();
        enter_window(&mut engine, pc, 0.5, 0.5);
        // The screen goes on past the window, but the window is what counts.
        let actions = engine.on_motion(pc, motion(1, dx, dy));
        assert_eq!(engine.mode(), Mode::Local, "{edge:?}");
        assert!(actions.contains(&Action::Inject(Inject::ReleaseAll)));
        match sent(&actions)[..] {
            [
                Session::Overshoot { past },
                Session::LeftView {
                    edge: left,
                    position,
                },
            ] => {
                assert_eq!(*left, edge);
                assert!(close(*position, 0.5), "{edge:?} position {position}");
                assert!(close(f64::from(*past), 0.1), "{edge:?} past {past}");
            }
            ref other => panic!("{edge:?}: expected Overshoot and LeftView, got {other:?}"),
        }
    }
}

#[test]
fn inside_the_window_the_pointer_moves_freely_and_stays_in_it_for_a_drag() {
    let (mut engine, pc) = mac_window_watched_by_pc();
    enter_window(&mut engine, pc, 0.5, 0.5);
    let actions = engine.on_motion(pc, motion(1, 0.3, -0.2));
    assert_eq!(engine.mode(), Mode::Receiving(pc));
    let (x, y) = moved_to(&actions).unwrap();
    assert!(
        close(x, 599.5 + 240.0) && close(y, 399.5 - 120.0),
        "at {x},{y}"
    );
    engine.on_session(
        pc,
        Session::Button {
            button: Button::Left,
            pressed: true,
        },
    );
    let actions = engine.on_motion(pc, motion(2, 0.6, 0.0));
    assert_eq!(engine.mode(), Mode::Receiving(pc));
    let (x, _) = moved_to(&actions).unwrap();
    assert!(close(x, 999.0), "x {x}");
}

#[test]
fn a_moved_window_is_left_where_it_is_now() {
    let (mut engine, pc) = mac_window_watched_by_pc();
    enter_window(&mut engine, pc, 0.5, 0.5);
    // The pointer is at 599.5,399.5. The window moves 300 right and 50 down,
    // still under the pointer.
    window_becomes(&mut engine, Some((500.0, 150.0, 800.0, 600.0)));
    // 320 units left would still be inside where the window was, but is past
    // its left side now.
    let actions = engine.on_motion(pc, motion(1, -0.4, 0.0));
    assert_eq!(engine.mode(), Mode::Local);
    match sent(&actions)[..] {
        [
            Session::Overshoot { past },
            Session::LeftView { edge, position },
        ] => {
            assert_eq!(*edge, Edge::Left);
            assert!(
                close(*position, (399.5 - 150.0) / 599.0),
                "position {position}"
            );
            assert!(
                close(f64::from(*past), (500.0 - 279.5) / 800.0),
                "past {past}"
            );
        }
        ref other => panic!("expected Overshoot and LeftView, got {other:?}"),
    }
}

#[test]
fn a_window_moved_out_from_under_the_pointer_takes_it_along() {
    let (mut engine, pc) = mac_window_watched_by_pc();
    enter_window(&mut engine, pc, 0.5, 0.5);
    // The window jumps right, leaving the pointer (599.5) outside it.
    window_becomes(&mut engine, Some((700.0, 100.0, 800.0, 600.0)));
    let actions = engine.on_motion(pc, motion(1, 0.01, 0.0));
    assert_eq!(engine.mode(), Mode::Receiving(pc));
    let (x, y) = moved_to(&actions).unwrap();
    assert!(close(x, 708.0) && close(y, 399.5), "at {x},{y}");
}

#[test]
fn a_window_that_closes_gives_the_pointer_back_by_its_nearest_side() {
    let (mut engine, pc) = mac_window_watched_by_pc();
    enter_window(&mut engine, pc, 0.9, 0.4);
    window_becomes(&mut engine, None);
    let actions = engine.on_motion(pc, motion(1, 0.01, 0.0));
    assert_eq!(engine.mode(), Mode::Local);
    assert!(actions.contains(&Action::Inject(Inject::ReleaseAll)));
    match sent(&actions)[..] {
        [
            Session::Overshoot { past },
            Session::LeftView { edge, position },
        ] => {
            assert_eq!(*edge, Edge::Right);
            assert!(close(*position, 0.4), "position {position}");
            assert!(close(f64::from(*past), 0.0), "past {past}");
        }
        ref other => panic!("expected Overshoot and LeftView, got {other:?}"),
    }
}

#[test]
fn a_screen_view_after_a_window_view_forgets_the_window() {
    let (mut engine, pc) = mac_window_watched_by_pc();
    enter_window(&mut engine, pc, 0.5, 0.5);
    engine.on_session(pc, Session::Leave);
    engine.on_session(
        pc,
        Session::EnterView {
            screen: 0,
            x: 0.5,
            y: 0.5,
            held: vec![],
        },
    );
    // The window going away means nothing to a watched screen.
    window_becomes(&mut engine, None);
    assert!(engine.view_window.is_none());
    let actions = engine.on_motion(pc, motion(1, 0.3, 0.0));
    assert_eq!(engine.mode(), Mode::Receiving(pc));
    let (x, _) = moved_to(&actions).unwrap();
    assert!(close(x, 755.5 + 0.3 * 1512.0), "x {x}");
}
