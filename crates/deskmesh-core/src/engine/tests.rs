use super::*;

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

/// A Windows PC (2560x1440 at 125%) with a Mac to its right.
fn windows_with_mac_right() -> (Engine, DeviceId) {
    let mac = id("mac");
    let mut engine = Engine::new(Os::Windows, vec![screen(2560.0, 1440.0, 1.25)]);
    engine.set_layout(HashMap::from([(Edge::Right, mac)]));
    engine.peer_connected(mac, peer(Os::Mac));
    (engine, mac)
}

/// A Mac (1512x982 points) being controlled by a Windows PC.
fn mac_controlled_by_windows() -> (Engine, DeviceId) {
    let pc = id("pc");
    let mut engine = Engine::new(Os::Mac, vec![screen(1512.0, 982.0, 2.0)]);
    engine.peer_connected(pc, peer(Os::Windows));
    engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![],
        },
    );
    (engine, pc)
}

fn cross_right(engine: &mut Engine) -> Vec<Action> {
    engine.on_local(LocalInput::Motion {
        x: 2559.0,
        y: 720.0,
        dx: 5.0,
        dy: 0.0,
    })
}

/// Pushes on into the right edge the way a hand does, a few small movements, as
/// the edge just come back through takes a little pushing.
/// A real pointer gets to the edge by moving there, and a report that doesn't
/// follow from the one before it doesn't cross.
fn move_near_the_right_edge(engine: &mut Engine, from: f64) {
    engine.on_local(LocalInput::Motion {
        x: 2554.0,
        y: 720.0,
        dx: 2554.0 - from,
        dy: 0.0,
    });
}

fn push_on_right(engine: &mut Engine) -> Vec<Action> {
    let mut all = Vec::new();
    for _ in 0..4 {
        all.extend(cross_right(engine));
        if engine.mode() != Mode::Local {
            break;
        }
    }
    all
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

#[test]
fn crossing_an_edge_with_a_neighbor_starts_sending() {
    let (mut engine, mac) = windows_with_mac_right();
    let actions = cross_right(&mut engine);
    assert_eq!(engine.mode(), Mode::Sending(mac));
    assert!(actions.contains(&Action::Block(true)));
    match sent(&actions)[..] {
        [
            Session::Enter {
                edge,
                position,
                held,
            },
        ] => {
            assert_eq!(*edge, Edge::Left);
            assert!((position - 0.5).abs() < 0.01, "position {position}");
            assert!(held.is_empty());
        }
        ref other => panic!("expected one Enter, got {other:?}"),
    }
}

#[test]
fn a_crossing_lands_at_the_same_real_height() {
    let (mut engine, mac) = windows_with_mac_right();
    // The Mac's screen covers the lower part of the PC's right edge.
    let reach = Reach {
        scale: 2.0,
        offset: -1.0,
    };
    engine.set_reach(HashMap::from([(Edge::Right, (mac, reach))]));
    // 1080 of 1440 is three quarters down here, which is the middle there.
    let actions = engine.on_local(LocalInput::Motion {
        x: 2559.0,
        y: 1080.0,
        dx: 5.0,
        dy: 0.0,
    });
    match sent(&actions)[..] {
        [Session::Enter { position, .. }] => {
            assert!((position - 0.5).abs() < 0.01, "position {position}");
        }
        ref other => panic!("expected one Enter, got {other:?}"),
    }
    // A reach for another computer on that edge is not used.
    let (mut engine, _) = windows_with_mac_right();
    engine.set_reach(HashMap::from([(Edge::Right, (id("other"), reach))]));
    match sent(&cross_right(&mut engine))[..] {
        [Session::Enter { position, .. }] => assert!((position - 0.5).abs() < 0.01),
        ref other => panic!("expected one Enter, got {other:?}"),
    }
}

#[test]
fn a_controlled_computer_says_where_the_pointer_lands_at_real_size() {
    let (mut engine, pc) = mac_controlled_by_windows();
    engine.set_layout(HashMap::from([(Edge::Left, pc)]));
    engine.set_reach(HashMap::from([(
        Edge::Left,
        (
            pc,
            Reach {
                scale: 0.5,
                offset: 0.25,
            },
        ),
    )]));
    let mut actions = Vec::new();
    for seq in 1..40 {
        actions.extend(engine.on_motion(pc, motion(seq, -100.0)));
        if actions
            .iter()
            .any(|a| matches!(a, Action::Send(_, Session::Exited { .. })))
        {
            break;
        }
    }
    let exited = sent(&actions)
        .into_iter()
        .find_map(|msg| match msg {
            Session::Exited { position, .. } => Some(*position),
            _ => None,
        })
        .expect("the pointer left");
    assert!((exited - 0.5).abs() < 0.01, "middle there: {exited}");
}

#[test]
fn no_crossing_without_a_connected_neighbor() {
    let (mut engine, mac) = windows_with_mac_right();
    // Left edge has no neighbor.
    assert!(
        engine
            .on_local(LocalInput::Motion {
                x: 0.0,
                y: 500.0,
                dx: -5.0,
                dy: 0.0
            })
            .is_empty()
    );
    // Moving right but not at the edge.
    assert!(
        engine
            .on_local(LocalInput::Motion {
                x: 2000.0,
                y: 500.0,
                dx: 5.0,
                dy: 0.0
            })
            .is_empty()
    );
    engine.peer_disconnected(mac);
    assert!(cross_right(&mut engine).is_empty());
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn motion_is_sent_in_logical_units() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    let actions = engine.on_local(LocalInput::Motion {
        x: 0.0,
        y: 0.0,
        dx: 10.0,
        dy: 5.0,
    });
    match &actions[..] {
        [Action::Motion(to, m)] => {
            assert_eq!(*to, mac);
            assert_eq!((m.dx, m.dy), (8.0, 4.0), "125% scaling divides by 1.25");
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn keys_are_translated_and_ctrl_becomes_cmd_on_a_mac() {
    let (mut engine, _) = windows_with_mac_right();
    cross_right(&mut engine);
    let a = engine.on_local(LocalInput::Key {
        code: 0x1E,
        pressed: true,
    });
    assert_eq!(
        sent(&a),
        [&Session::Key {
            usage: 0x04,
            pressed: true
        }]
    );
    let ctrl = engine.on_local(LocalInput::Key {
        code: 0x1D,
        pressed: true,
    });
    assert_eq!(
        sent(&ctrl),
        [&Session::Key {
            usage: usage::LEFT_META,
            pressed: true
        }]
    );
}

#[test]
fn release_shortcut_takes_control_back() {
    let (mut engine, _) = windows_with_mac_right();
    cross_right(&mut engine);
    for code in [0x1D, 0x38, 0x2A] {
        engine.on_local(LocalInput::Key {
            code,
            pressed: true,
        });
    }
    let actions = engine.on_local(LocalInput::Key {
        code: 0x01,
        pressed: true,
    });
    assert_eq!(engine.mode(), Mode::Local);
    assert_eq!(
        sent(&actions),
        [&Session::Leave],
        "Esc itself is not forwarded"
    );
    assert!(actions.contains(&Action::Block(false)));
    assert!(
        actions
            .iter()
            .any(|a| matches!(a, Action::Inject(Inject::MoveTo(x, _)) if *x == 1280.0)),
        "mid-screen, so a small movement cannot carry it back across"
    );
}

#[test]
fn keys_held_while_crossing_move_to_the_other_computer() {
    let (mut engine, _) = windows_with_mac_right();
    engine.on_local(LocalInput::Key {
        code: 0x2A,
        pressed: true,
    });
    let actions = cross_right(&mut engine);
    assert!(
        actions.contains(&Action::Inject(Inject::Key(0x2A, false))),
        "released here"
    );
    match sent(&actions)[..] {
        [Session::Enter { held, .. }] => assert_eq!(held, &vec![usage::LEFT_SHIFT]),
        ref other => panic!("{other:?}"),
    }
}

#[test]
fn enter_places_the_pointer_just_inside_the_edge() {
    let (engine, pc) = mac_controlled_by_windows();
    assert_eq!(engine.mode(), Mode::Receiving(pc));
    let (x, y) = engine.status().pointer;
    assert_eq!(x, 1.0);
    assert!((y - 490.5).abs() < 1.0, "y {y}");
}

#[test]
fn motion_moves_the_pointer_and_leaving_through_the_entry_edge_hands_back() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let moved = engine.on_motion(
        pc,
        Motion {
            seq: 1,
            dx: 100.0,
            dy: 10.0,
        },
    );
    assert_eq!(
        moved,
        [Action::Inject(Inject::MoveTo(
            101.0,
            engine.status().pointer.1
        ))]
    );
    let back = engine.on_motion(
        pc,
        Motion {
            seq: 2,
            dx: -200.0,
            dy: 0.0,
        },
    );
    assert!(matches!(
        sent(&back)[..],
        [
            Session::Overshoot { .. },
            Session::Exited {
                edge: Edge::Left,
                ..
            }
        ]
    ));
    assert!(back.contains(&Action::Inject(Inject::ReleaseAll)));
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn motion_stops_at_other_edges() {
    let (mut engine, pc) = mac_controlled_by_windows();
    engine.on_motion(
        pc,
        Motion {
            seq: 1,
            dx: 5000.0,
            dy: 5000.0,
        },
    );
    assert_eq!(engine.status().pointer, (1511.0, 981.0));
    assert_eq!(engine.mode(), Mode::Receiving(pc));
}

#[test]
fn late_motion_is_dropped() {
    let (mut engine, pc) = mac_controlled_by_windows();
    engine.on_motion(
        pc,
        Motion {
            seq: 5,
            dx: 10.0,
            dy: 0.0,
        },
    );
    assert!(
        engine
            .on_motion(
                pc,
                Motion {
                    seq: 3,
                    dx: 10.0,
                    dy: 0.0
                }
            )
            .is_empty()
    );
    assert!(
        engine
            .on_motion(
                pc,
                Motion {
                    seq: 5,
                    dx: 10.0,
                    dy: 0.0
                }
            )
            .is_empty()
    );
    assert!(
        !engine
            .on_motion(
                pc,
                Motion {
                    seq: 6,
                    dx: 10.0,
                    dy: 0.0
                }
            )
            .is_empty()
    );
}

#[test]
fn held_remote_keys_are_released_on_disconnect() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let press = engine.on_session(
        pc,
        Session::Key {
            usage: usage::LEFT_SHIFT,
            pressed: true,
        },
    );
    assert_eq!(press, [Action::Inject(Inject::Key(56, true))]);
    assert_eq!(engine.status().held, vec![usage::LEFT_SHIFT]);
    let gone = engine.peer_disconnected(pc);
    assert!(gone.contains(&Action::Inject(Inject::ReleaseAll)));
    assert!(engine.status().held.is_empty());
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn using_the_controlled_computer_takes_it_back() {
    let (mut engine, _pc) = mac_controlled_by_windows();
    let nudge = engine.on_local(LocalInput::Motion {
        x: 0.0,
        y: 0.0,
        dx: 1.0,
        dy: 1.0,
    });
    assert!(nudge.is_empty(), "a tiny bump is ignored");
    let used = engine.on_local(LocalInput::Motion {
        x: 0.0,
        y: 0.0,
        dx: 10.0,
        dy: 0.0,
    });
    assert_eq!(sent(&used), [&Session::Takeover]);
    assert!(used.contains(&Action::Inject(Inject::ReleaseAll)));
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn the_controller_gives_up_on_takeover_and_returns_the_pointer() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    let actions = engine.on_session(mac, Session::Takeover);
    assert_eq!(engine.mode(), Mode::Local);
    assert!(actions.contains(&Action::Block(false)));
}

#[test]
fn exiting_back_places_the_pointer_where_it_crossed() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    let actions = engine.on_session(
        mac,
        Session::Exited {
            edge: Edge::Left,
            position: 0.25,
        },
    );
    assert_eq!(engine.mode(), Mode::Local);
    let moved = actions.iter().find_map(|a| match a {
        Action::Inject(Inject::MoveTo(x, y)) => Some((*x, *y)),
        _ => None,
    });
    let (x, y) = moved.expect("pointer placed");
    assert!((2555.0..2560.0).contains(&x), "right edge, x {x}");
    assert!((y - 359.75).abs() < 1.0, "a quarter of the way down, y {y}");
}

#[test]
fn a_peer_without_permission_cannot_take_control() {
    let pc = id("pc");
    let mut engine = Engine::new(Os::Mac, vec![screen(1512.0, 982.0, 2.0)]);
    engine.peer_connected(
        pc,
        PeerInfo {
            may_control: false,
            ..peer(Os::Windows)
        },
    );
    let actions = engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![],
        },
    );
    assert_eq!(
        sent(&actions),
        [&Session::Refused {
            reason: Refusal::NotAllowed
        }]
    );
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn heartbeats_only_while_sending() {
    let (mut engine, mac) = windows_with_mac_right();
    assert!(engine.heartbeat().is_empty());
    cross_right(&mut engine);
    assert!(
        matches!(&engine.heartbeat()[..], [Action::Motion(to, m)] if *to == mac && m.dx == 0.0)
    );
}

#[test]
fn status_requests_are_answered() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let reply = engine.on_session(pc, Session::StatusRequest);
    assert!(matches!(sent(&reply)[..], [Session::Status(s)] if s.mode == "receiving"));
}

#[test]
fn input_from_other_programs_does_not_take_control_back() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let synthetic = LocalInput::Motion {
        x: 0.0,
        y: 0.0,
        dx: 50.0,
        dy: 0.0,
    };
    assert!(engine.on_local_from(synthetic, false).is_empty());
    assert_eq!(engine.mode(), Mode::Receiving(pc));
}

fn press(engine: &mut Engine, codes: &[u32]) -> Vec<Action> {
    codes
        .iter()
        .flat_map(|&code| {
            engine.on_local(LocalInput::Key {
                code,
                pressed: true,
            })
        })
        .collect()
}

#[test]
fn jump_shortcut_moves_control_to_a_peer_and_back() {
    let (mut engine, mac) = windows_with_mac_right();
    engine.set_jump_order(vec![mac]);
    engine.on_local(LocalInput::Motion {
        x: 500.0,
        y: 400.0,
        dx: 1.0,
        dy: 0.0,
    });
    // Ctrl, Alt, Shift, then 2.
    let actions = press(&mut engine, &[0x1D, 0x38, 0x2A, 0x03]);
    assert_eq!(engine.mode(), Mode::Sending(mac));
    assert!(actions.contains(&Action::Block(true)));
    assert!(sent(&actions).iter().any(|m| matches!(
        m,
        Session::Jump {
            facing: Some(Edge::Left),
            ..
        }
    )));
    // Ctrl+Alt+Shift+1 comes home, to where the pointer was.
    let home = press(&mut engine, &[0x02]);
    assert_eq!(engine.mode(), Mode::Local);
    assert_eq!(sent(&home), [&Session::Leave]);
    assert!(home.contains(&Action::Inject(Inject::MoveTo(500.0, 400.0))));
}

#[test]
fn jump_to_an_unknown_slot_does_nothing() {
    let (mut engine, mac) = windows_with_mac_right();
    engine.set_jump_order(vec![mac]);
    assert!(
        press(&mut engine, &[0x1D, 0x38, 0x2A, 0x05])
            .iter()
            .all(|a| !matches!(a, Action::Send(..)))
    );
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn a_jump_puts_the_pointer_back_where_it_was() {
    let (mut engine, pc) = mac_controlled_by_windows();
    engine.on_motion(
        pc,
        Motion {
            seq: 1,
            dx: 300.0,
            dy: 100.0,
        },
    );
    let before = engine.status().pointer;
    engine.on_session(pc, Session::Leave);
    engine.on_session(
        pc,
        Session::Jump {
            facing: None,
            held: vec![],
        },
    );
    assert_eq!(engine.status().pointer, before);
    // With no facing edge, moving far left stops at the screen edge.
    engine.on_motion(
        pc,
        Motion {
            seq: 1,
            dx: -5000.0,
            dy: 0.0,
        },
    );
    assert_eq!(engine.mode(), Mode::Receiving(pc));
}

#[test]
fn pausing_hands_control_back_and_stops_crossing() {
    let (mut engine, _) = windows_with_mac_right();
    cross_right(&mut engine);
    let actions = engine.set_paused(true);
    assert_eq!(sent(&actions), [&Session::Leave]);
    assert_eq!(engine.mode(), Mode::Local);
    assert!(cross_right(&mut engine).is_empty());
    engine.set_paused(false);
    assert!(!push_on_right(&mut engine).is_empty());
}

#[test]
fn a_paused_computer_refuses_control() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let actions = engine.set_paused(true);
    assert_eq!(sent(&actions), [&Session::Takeover]);
    let again = engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![],
        },
    );
    assert_eq!(
        sent(&again),
        [&Session::Refused {
            reason: Refusal::Paused
        }]
    );
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn removing_permission_ends_control_at_once() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let actions = engine.set_may_control(pc, false);
    assert_eq!(sent(&actions), [&Session::Takeover]);
    assert!(actions.contains(&Action::Inject(Inject::ReleaseAll)));
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn keys_stay_themselves_unless_the_swap_is_on() {
    let (mut engine, mac) = windows_with_mac_right();
    engine.set_swap_ctrl_meta(false);
    cross_right(&mut engine);
    let press = |engine: &mut Engine, code| {
        engine.on_local(LocalInput::Key {
            code,
            pressed: true,
        })
    };
    let ctrl = press(&mut engine, 0x1D);
    assert!(ctrl.contains(&Action::Send(
        mac,
        Session::Key {
            usage: usage::LEFT_CTRL,
            pressed: true
        }
    )));
    let windows_key = press(&mut engine, 0xE05B);
    assert!(windows_key.contains(&Action::Send(
        mac,
        Session::Key {
            usage: usage::LEFT_META,
            pressed: true
        }
    )));
    engine.set_swap_ctrl_meta(true);
    let right_ctrl = press(&mut engine, 0xE01D);
    assert!(right_ctrl.contains(&Action::Send(
        mac,
        Session::Key {
            usage: usage::RIGHT_META,
            pressed: true
        }
    )));
}

#[test]
fn pointer_speed_scales_movement_sent_to_a_peer() {
    let (mut engine, _) = windows_with_mac_right();
    cross_right(&mut engine);
    let distance = |engine: &mut Engine| {
        let actions = engine.on_local(LocalInput::Motion {
            x: 100.0,
            y: 100.0,
            dx: 125.0,
            dy: 0.0,
        });
        match actions[..] {
            [Action::Motion(_, motion)] => motion.dx,
            _ => panic!("expected one motion, got {actions:?}"),
        }
    };
    assert_eq!(distance(&mut engine), 100.0, "125 pixels at 125% scaling");
    engine.set_pointer_speed(1.5);
    assert_eq!(distance(&mut engine), 150.0);
}

#[test]
fn a_held_key_repeats_on_the_other_computer_but_modifiers_do_not() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    let press = |engine: &mut Engine, code| {
        engine.on_local(LocalInput::Key {
            code,
            pressed: true,
        })
    };
    let key = |usage| {
        Action::Send(
            mac,
            Session::Key {
                usage,
                pressed: true,
            },
        )
    };
    // Backspace, as Windows reports it while held.
    for _ in 0..3 {
        assert!(press(&mut engine, 0x0E).contains(&key(0x2A)));
    }
    // Shift and Caps Lock go across once.
    assert!(press(&mut engine, 0x2A).contains(&key(usage::LEFT_SHIFT)));
    assert!(press(&mut engine, 0x2A).is_empty());
    assert!(press(&mut engine, 0x3A).contains(&key(usage::CAPS_LOCK)));
    assert!(press(&mut engine, 0x3A).is_empty());
}

#[test]
fn a_repeated_key_is_injected_again_while_being_controlled() {
    let (mut engine, pc) = mac_controlled_by_windows();
    for _ in 0..2 {
        let actions = engine.on_session(
            pc,
            Session::Key {
                usage: 0x2A,
                pressed: true,
            },
        );
        assert_eq!(actions, [Action::Inject(Inject::Key(0x33, true))]);
    }
}

#[test]
fn a_refusal_gives_the_pointer_back_and_stops_retrying_until_it_moves_away() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    assert!(engine.awaiting_answer());
    let actions = engine.on_session(
        mac,
        Session::Refused {
            reason: Refusal::NoPermission {
                accessibility_missing: false,
                input_monitoring_missing: true,
            },
        },
    );
    assert_eq!(engine.mode(), Mode::Local);
    assert!(actions.contains(&Action::Block(false)), "input unblocked");
    assert!(actions.iter().any(
        |a| matches!(a, Action::Info(text) if text.contains("Input Monitoring") && !text.contains("Accessibility"))
    ));
    assert!(
        cross_right(&mut engine).is_empty(),
        "pushing on the edge doesn't try again"
    );
    engine.on_local(LocalInput::Motion {
        x: 1000.0,
        y: 720.0,
        dx: 1000.0 - 2559.0,
        dy: 0.0,
    });
    move_near_the_right_edge(&mut engine, 1000.0);
    assert!(
        !cross_right(&mut engine).is_empty(),
        "coming back to the edge does"
    );
}

#[test]
fn no_answer_gives_the_pointer_back() {
    let (mut engine, _) = windows_with_mac_right();
    cross_right(&mut engine);
    let actions = engine.answer_timed_out();
    assert_eq!(engine.mode(), Mode::Local);
    assert!(actions.contains(&Action::Block(false)), "input unblocked");
    assert_eq!(sent(&actions), [&Session::Leave]);
}

#[test]
fn an_accepted_crossing_is_not_undone_by_the_timeout() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    assert!(!engine.awaiting_answer());
    assert!(engine.answer_timed_out().is_empty());
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn being_controlled_answers_the_controller() {
    let pc = id("pc");
    let mut engine = Engine::new(Os::Mac, vec![screen(1512.0, 982.0, 2.0)]);
    engine.peer_connected(pc, peer(Os::Windows));
    let actions = engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![],
        },
    );
    assert_eq!(sent(&actions), [&Session::Entered]);
    engine.set_paused(true);
    let refused = engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![],
        },
    );
    assert_eq!(
        sent(&refused),
        [&Session::Refused {
            reason: Refusal::Paused
        }]
    );
}

#[test]
fn x11_keeps_held_keys_when_control_moves_away() {
    let mac = id("mac");
    let mut engine = Engine::new(Os::Linux, vec![screen(1920.0, 1080.0, 1.0)]);
    engine.set_layout(HashMap::from([(Edge::Right, mac)]));
    engine.peer_connected(mac, peer(Os::Mac));
    // X11 keycode 37 is Left Ctrl.
    engine.on_local(LocalInput::Key {
        code: 37,
        pressed: true,
    });
    let actions = engine.on_local(LocalInput::Motion {
        x: 1919.0,
        y: 500.0,
        dx: 5.0,
        dy: 0.0,
    });
    assert_eq!(engine.mode(), Mode::Sending(mac));
    assert!(
        !actions
            .iter()
            .any(|a| matches!(a, Action::Inject(Inject::Key(..)))),
        "nothing injected, got {actions:?}"
    );
}

/// Sending input can run into input capture on Wayland, so capture hears first.
#[test]
fn being_controlled_is_announced_before_anything_is_injected() {
    let (mut engine, mac) = windows_with_mac_right();
    let actions = engine.on_session(
        mac,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![usage::LEFT_SHIFT],
        },
    );
    let announced = actions
        .iter()
        .position(|a| matches!(a, Action::ModeChanged(_)))
        .unwrap();
    let injected = actions
        .iter()
        .position(|a| matches!(a, Action::Inject(_)))
        .unwrap();
    assert!(announced < injected, "{actions:?}");
}

#[test]
fn a_fast_mouse_takes_over_with_many_small_moves() {
    let (mut engine, _) = mac_controlled_by_windows();
    let step = LocalInput::Motion {
        x: 0.0,
        y: 0.0,
        dx: 1.0,
        dy: 1.0,
    };
    for _ in 0..3 {
        assert!(engine.on_local(step).is_empty(), "not far enough yet");
    }
    let used = engine.on_local(step);
    assert_eq!(sent(&used), [&Session::Takeover]);
    assert_eq!(engine.mode(), Mode::Local);
}

/// A Mac in the middle, being controlled by the PC on its left, with the
/// laptop on its right.
fn mac_between_pc_and_laptop() -> (Engine, DeviceId, DeviceId) {
    let (mut engine, pc) = mac_controlled_by_windows();
    let laptop = id("laptop");
    engine.peer_connected(laptop, peer(Os::Linux));
    engine.set_layout(HashMap::from([(Edge::Left, pc), (Edge::Right, laptop)]));
    (engine, pc, laptop)
}

fn motion(seq: u32, dx: f32) -> Motion {
    Motion { seq, dx, dy: 0.0 }
}

#[test]
fn past_the_far_edge_it_asks_the_controller_to_carry_on() {
    let (mut engine, pc, laptop) = mac_between_pc_and_laptop();
    let actions = engine.on_motion(pc, motion(1, 3000.0));
    assert!(matches!(
        sent(&actions)[..],
        [Session::Overshoot { .. }, Session::Onward { to, edge: Edge::Left, .. }] if *to == laptop.to_hex()
    ));
    assert_eq!(engine.mode(), Mode::Receiving(pc), "until told to leave");

    let again = engine.on_motion(pc, motion(2, 50.0));
    assert!(sent(&again).is_empty(), "asks once");

    assert_eq!(engine.on_session(pc, Session::Leave).len(), 3);
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn past_the_edge_towards_the_controller_it_goes_home() {
    let (mut engine, pc, _) = mac_between_pc_and_laptop();
    let actions = engine.on_motion(pc, motion(1, -3000.0));
    assert!(matches!(
        sent(&actions)[..],
        [Session::Overshoot { .. }, Session::Exited { .. }]
    ));
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn entered_from_one_side_it_can_go_back_to_a_computer_that_is_not_the_controller() {
    let (mut engine, _, laptop) = mac_between_pc_and_laptop();
    let far_away = id("far away");
    engine.peer_connected(far_away, peer(Os::Windows));
    engine.on_session(
        far_away,
        Session::Enter {
            edge: Edge::Right,
            position: 0.5,
            held: vec![],
        },
    );
    let actions = engine.on_motion(far_away, motion(1, 3000.0));
    assert!(matches!(
        sent(&actions)[..],
        [Session::Overshoot { .. }, Session::Onward { to, .. }] if *to == laptop.to_hex()
    ));
}

#[test]
fn the_controller_moves_control_to_the_next_computer() {
    let (mut engine, mac) = windows_with_mac_right();
    let laptop = id("laptop");
    engine.peer_connected(laptop, peer(Os::Linux));
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);

    let actions = engine.on_session(
        mac,
        Session::Onward {
            to: laptop.to_hex(),
            edge: Edge::Left,
            position: 0.25,
        },
    );
    assert_eq!(engine.mode(), Mode::Sending(laptop));
    assert!(engine.awaiting_answer());
    assert!(actions.contains(&Action::Send(mac, Session::Leave)));
    assert!(actions.contains(&Action::Send(
        laptop,
        Session::Enter {
            edge: Edge::Left,
            position: 0.25,
            held: vec![],
        },
    )));
}

#[test]
fn a_computer_the_controller_cant_reach_leaves_things_as_they_are() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    let actions = engine.on_session(
        mac,
        Session::Onward {
            to: id("not connected").to_hex(),
            edge: Edge::Left,
            position: 0.5,
        },
    );
    assert!(actions.is_empty());
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

/// The pointer went past the controlled computer's far side, back towards
/// this one, but the computer beyond is one this one can't reach. It comes
/// home, never held at that edge with no way back.
#[test]
fn heading_back_past_a_computer_this_one_cant_reach_comes_home() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    let actions = engine.on_session(
        mac,
        Session::Onward {
            to: id("not connected").to_hex(),
            edge: Edge::Right,
            position: 0.5,
        },
    );
    assert_eq!(engine.mode(), Mode::Local);
    assert!(actions.contains(&Action::Send(mac, Session::Leave)));
    assert!(actions.iter().any(|a| matches!(a, Action::Info(_))));
    let leaves = actions
        .iter()
        .filter(|a| matches!(a, Action::Send(_, Session::Leave)))
        .count();
    assert_eq!(leaves, 1, "only the computer in control is told");
}

/// After the pointer went on from the Mac to the laptop, the laptop's way back
/// is the edge it went in by, not the edge this computer first crossed.
#[test]
fn after_going_on_the_way_back_is_the_edge_it_went_in_by() {
    let (mut engine, mac) = windows_with_mac_right();
    let laptop = id("laptop");
    engine.peer_connected(laptop, peer(Os::Linux));
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    // Below the Mac: the laptop is entered by its top edge.
    engine.on_session(
        mac,
        Session::Onward {
            to: laptop.to_hex(),
            edge: Edge::Top,
            position: 0.5,
        },
    );
    engine.on_session(laptop, Session::Entered);
    let unreachable = id("not connected").to_hex();
    // Its left side leads somewhere this computer can't reach: not its way
    // back, so it stays there.
    let sideways = engine.on_session(
        laptop,
        Session::Onward {
            to: unreachable.clone(),
            edge: Edge::Right,
            position: 0.5,
        },
    );
    assert!(sideways.is_empty());
    assert_eq!(engine.mode(), Mode::Sending(laptop));
    // Up, its way back, the Mac isn't there any more: it comes home.
    engine.peer_disconnected(mac);
    engine.on_session(
        laptop,
        Session::Onward {
            to: mac.to_hex(),
            edge: Edge::Bottom,
            position: 0.5,
        },
    );
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn heading_back_past_a_computer_that_refused_comes_home() {
    let (mut engine, mac) = windows_with_mac_right();
    let laptop = id("laptop");
    engine.peer_connected(laptop, peer(Os::Linux));
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    // The laptop refused a moment ago, so it isn't tried again yet.
    engine.on_session(
        mac,
        Session::Onward {
            to: laptop.to_hex(),
            edge: Edge::Right,
            position: 0.5,
        },
    );
    engine.on_session(
        laptop,
        Session::Refused {
            reason: Refusal::Paused,
        },
    );
    assert_eq!(engine.mode(), Mode::Local);
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    engine.on_session(
        mac,
        Session::Onward {
            to: laptop.to_hex(),
            edge: Edge::Right,
            position: 0.5,
        },
    );
    assert_eq!(engine.mode(), Mode::Local);
}

fn press_left(engine: &mut Engine, pressed: bool) {
    engine.on_local(LocalInput::Button {
        button: Button::Left,
        pressed,
    });
}

#[test]
fn dragging_something_to_the_edge_does_not_cross() {
    let (mut engine, mac) = windows_with_mac_right();
    press_left(&mut engine, true);
    assert!(cross_right(&mut engine).is_empty());
    assert_eq!(engine.mode(), Mode::Local);
    press_left(&mut engine, false);
    cross_right(&mut engine);
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn dragging_past_an_edge_while_controlled_stays_here() {
    let (mut engine, pc, _) = mac_between_pc_and_laptop();
    engine.on_session(
        pc,
        Session::Button {
            button: Button::Left,
            pressed: true,
        },
    );
    for (seq, dx) in [(1, 3000.0), (2, -3000.0)] {
        let actions = engine.on_motion(pc, motion(seq, dx));
        assert!(sent(&actions).is_empty(), "stays here: {actions:?}");
        assert_eq!(engine.mode(), Mode::Receiving(pc));
    }
    engine.on_session(
        pc,
        Session::Button {
            button: Button::Left,
            pressed: false,
        },
    );
    let actions = engine.on_motion(pc, motion(3, -3000.0));
    assert!(matches!(
        sent(&actions)[..],
        [Session::Overshoot { .. }, Session::Exited { .. }]
    ));
}

#[test]
fn a_brief_touch_stays_and_a_steady_push_crosses() {
    let (mut engine, mac) = windows_with_mac_right();
    let delay = Duration::from_millis(30);
    engine.set_edge_delay(delay, false);
    assert!(cross_right(&mut engine).is_empty(), "first touch");
    assert_eq!(engine.mode(), Mode::Local);
    // Still pushing, in steps closer together than the gap that restarts it.
    let now = Instant::now();
    engine.edge_push = Some((Edge::Right, now - delay, now));
    cross_right(&mut engine);
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn stopping_at_the_edge_starts_the_push_again() {
    let (mut engine, _) = windows_with_mac_right();
    engine.set_edge_delay(Duration::from_millis(30), false);
    cross_right(&mut engine);
    std::thread::sleep(EDGE_PUSH_GAP + Duration::from_millis(10));
    assert!(cross_right(&mut engine).is_empty(), "a new push");
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn a_windows_push_past_the_edge_counts_with_no_movement() {
    let (mut engine, mac) = windows_with_mac_right();
    engine.on_local(LocalInput::Motion {
        x: 2561.0,
        y: 720.0,
        dx: 0.0,
        dy: 0.0,
    });
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn moving_along_the_edge_does_not_cross() {
    let (mut engine, _) = windows_with_mac_right();
    engine.on_local(LocalInput::Motion {
        x: 2559.0,
        y: 720.0,
        dx: 0.0,
        dy: 5.0,
    });
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn where_only_edges_are_reported_there_is_no_delay_and_nothing_stays_held() {
    let (mut engine, mac) = windows_with_mac_right();
    engine.set_edge_delay(Duration::from_secs(60), true);
    cross_right(&mut engine);
    assert_eq!(engine.mode(), Mode::Sending(mac), "no delay");
    engine.on_session(mac, Session::Entered);
    // Held while forwarding. The release happens after coming home, unseen.
    press_left(&mut engine, true);
    engine.on_local(LocalInput::Key {
        code: 0x10,
        pressed: true,
    });
    engine.on_session(mac, Session::Takeover);
    cross_right(&mut engine);
    assert_eq!(
        engine.mode(),
        Mode::Sending(mac),
        "the button was forgotten"
    );
    let crossing = {
        engine.on_session(mac, Session::Takeover);
        cross_right(&mut engine)
    };
    assert!(
        crossing.iter().any(|action| matches!(
            action,
            Action::Send(_, Session::Enter { held, .. }) if held.is_empty()
        )),
        "no keys carried: {crossing:?}"
    );
}

#[test]
fn a_new_controller_tells_the_earlier_one() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let laptop = id("laptop");
    engine.peer_connected(laptop, peer(Os::Linux));
    let actions = engine.on_session(
        laptop,
        Session::Enter {
            edge: Edge::Right,
            position: 0.5,
            held: vec![],
        },
    );
    assert!(actions.contains(&Action::Send(pc, Session::Takeover)));
    assert_eq!(engine.mode(), Mode::Receiving(laptop));
}

#[test]
fn the_same_controller_coming_back_is_not_told_to_stop() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let actions = engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![],
        },
    );
    assert!(!actions.contains(&Action::Send(pc, Session::Takeover)));
}

#[test]
fn a_refusal_runs_out_even_without_moving_away() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_session(
        mac,
        Session::Refused {
            reason: Refusal::Paused,
        },
    );
    assert!(cross_right(&mut engine).is_empty(), "refused for now");
    engine.refused.insert(mac, Instant::now() - REFUSAL_LASTS);
    push_on_right(&mut engine);
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn a_jump_does_not_send_its_own_shortcut_as_held_keys() {
    let (mut engine, mac) = windows_with_mac_right();
    engine.set_jump_order(vec![mac]);
    // Ctrl, Alt, Shift, then 2 on Windows.
    let mut actions = Vec::new();
    for code in [0x1D, 0x38, 0x2A, 0x03] {
        actions = engine.on_local(LocalInput::Key {
            code,
            pressed: true,
        });
    }
    assert_eq!(engine.mode(), Mode::Sending(mac));
    assert!(
        actions.iter().any(|action| matches!(
            action,
            Action::Send(_, Session::Jump { held, .. }) if held.is_empty()
        )),
        "{actions:?}"
    );
}

#[test]
fn motion_and_scrolling_that_are_not_numbers_are_ignored() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let before = engine.status().pointer;
    assert!(engine.on_motion(pc, motion(1, f32::NAN)).is_empty());
    assert_eq!(engine.status().pointer, before);
    let scroll = engine.on_session(
        pc,
        Session::Scroll {
            dx: f32::INFINITY,
            dy: 0.0,
        },
    );
    assert!(scroll.is_empty());
}

#[test]
fn huge_scrolling_is_limited() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let actions = engine.on_session(pc, Session::Scroll { dx: 0.0, dy: 1e9 });
    assert_eq!(
        actions,
        [Action::Inject(Inject::Scroll(
            0.0,
            f64::from(LONGEST_SCROLL)
        ))]
    );
}

#[test]
fn corners_do_not_cross_once_crossings_are_held_back() {
    let (mut engine, _) = windows_with_mac_right();
    engine.set_edge_delay(Duration::from_millis(1), false);
    let now = Instant::now();
    engine.edge_push = Some((Edge::Right, now - Duration::from_secs(1), now));
    engine.on_local(LocalInput::Motion {
        x: 2559.0,
        y: 2.0,
        dx: 5.0,
        dy: 0.0,
    });
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn the_pointer_cannot_leave_right_after_arriving() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_session(mac, Session::Takeover);
    engine.set_arrival_guard(ARRIVAL_GUARD);
    engine.set_edge_delay(Duration::from_millis(1), false);
    for _ in 0..3 {
        cross_right(&mut engine);
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(engine.mode(), Mode::Local, "still within the guard");
    let now = Instant::now();
    engine.arrived_at = Some(now - ARRIVAL_GUARD);
    engine.edge_push = Some((Edge::Right, now - Duration::from_secs(1), now));
    cross_right(&mut engine);
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn scroll_lock_keeps_the_pointer_here() {
    let (mut engine, mac) = windows_with_mac_right();
    let lock = LocalInput::Key {
        code: 0x46,
        pressed: true,
    };
    engine.on_local(lock);
    assert!(cross_right(&mut engine).is_empty());
    assert_eq!(engine.mode(), Mode::Local);
    engine.on_local(lock);
    cross_right(&mut engine);
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn scroll_lock_while_forwarding_tells_the_other_computer() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    let actions = engine.on_local(LocalInput::Key {
        code: 0x46,
        pressed: true,
    });
    assert!(actions.contains(&Action::Send(mac, Session::Lock { on: true })));
}

#[test]
fn a_locked_pointer_only_passes_on_movement_and_never_leaves() {
    let (mut engine, pc, _) = mac_between_pc_and_laptop();
    engine.on_session(pc, Session::Lock { on: true });
    let actions = engine.on_motion(pc, motion(1, 3000.0));
    assert!(sent(&actions).is_empty());
    assert!(matches!(actions[..], [Action::Inject(Inject::MoveBy(..))]));
    assert_eq!(engine.mode(), Mode::Receiving(pc));
}

/// A 2000 wide monitor with a shorter 1000 wide one on its right.
fn windows_with_uneven_monitors() -> (Engine, DeviceId) {
    let mac = id("mac");
    let tall = Screen {
        x: 0.0,
        y: 0.0,
        width: 2000.0,
        height: 1200.0,
        scale: 1.0,
        primary: true,
    };
    let short = Screen {
        x: 2000.0,
        y: 0.0,
        width: 1000.0,
        height: 600.0,
        scale: 1.0,
        primary: false,
    };
    let mut engine = Engine::new(Os::Windows, vec![tall, short]);
    engine.set_layout(HashMap::from([(Edge::Right, mac)]));
    engine.peer_connected(mac, peer(Os::Mac));
    (engine, mac)
}

fn push_right(engine: &mut Engine, x: f64, y: f64) {
    engine.on_local(LocalInput::Motion {
        x,
        y,
        dx: 5.0,
        dy: 0.0,
    });
}

#[test]
fn the_edge_between_two_monitors_does_not_cross() {
    let (mut engine, _) = windows_with_uneven_monitors();
    push_right(&mut engine, 1999.0, 300.0);
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn the_outer_edge_of_a_shorter_side_of_the_desktop_crosses() {
    // Below the short monitor, the tall one's right edge is an outer edge.
    let (mut engine, mac) = windows_with_uneven_monitors();
    push_right(&mut engine, 1999.0, 900.0);
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn the_far_monitors_edge_crosses() {
    let (mut engine, mac) = windows_with_uneven_monitors();
    push_right(&mut engine, 2999.0, 300.0);
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn the_lock_shortcut_works_without_a_scroll_lock_key() {
    let (mut engine, _) = windows_with_mac_right();
    press(&mut engine, &[0x1D, 0x38, 0x2A, 0x26]);
    assert!(cross_right(&mut engine).is_empty());
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn scrolling_can_be_reversed_for_other_computers() {
    let (mut engine, mac) = windows_with_mac_right();
    engine.set_reverse_scroll(true);
    cross_right(&mut engine);
    let actions = engine.on_local(LocalInput::Scroll { dx: 0.0, dy: 2.0 });
    assert!(actions.contains(&Action::Send(mac, Session::Scroll { dx: 0.0, dy: -2.0 })));
}

#[test]
fn control_can_be_taken_back_from_the_menu() {
    let (mut engine, mac) = windows_with_mac_right();
    assert!(engine.take_back().is_empty(), "nothing to take back");
    cross_right(&mut engine);
    let actions = engine.take_back();
    assert!(actions.contains(&Action::Send(mac, Session::Leave)));
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn when_input_cant_be_held_back_the_pointer_stays_and_doesnt_retry_at_once() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    let actions = engine.block_failed();
    assert!(actions.contains(&Action::Send(mac, Session::Leave)));
    assert!(actions.contains(&Action::Block(false)));
    assert_eq!(engine.mode(), Mode::Local);
    assert!(cross_right(&mut engine).is_empty());
}

#[test]
fn the_pointer_is_hidden_when_it_leaves_and_shown_when_this_computer_is_used() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let left = engine.on_motion(pc, motion(1, -3000.0));
    assert!(left.contains(&Action::HidePointer(true)), "{left:?}");

    // Moving around again is what brings it back.
    let used = engine.on_local(LocalInput::Motion {
        x: 100.0,
        y: 100.0,
        dx: 1.0,
        dy: 0.0,
    });
    assert_eq!(used, [Action::HidePointer(false)]);
    let again = engine.on_local(LocalInput::Motion {
        x: 101.0,
        y: 100.0,
        dx: 1.0,
        dy: 0.0,
    });
    assert!(again.is_empty(), "only once: {again:?}");
}

#[test]
fn the_pointer_is_hidden_when_control_is_passed_on() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let left = engine.on_session(pc, Session::Leave);
    assert!(left.contains(&Action::HidePointer(true)), "{left:?}");
}

#[test]
fn the_pointer_comes_back_when_it_returns_here() {
    let (mut engine, pc) = mac_controlled_by_windows();
    engine.on_session(pc, Session::Leave);
    let back = engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![],
        },
    );
    assert!(back.contains(&Action::HidePointer(false)), "{back:?}");
}

#[test]
fn taking_over_with_this_computers_own_mouse_does_not_hide_the_pointer() {
    let (mut engine, _) = mac_controlled_by_windows();
    let actions = engine.on_local(LocalInput::Motion {
        x: 0.0,
        y: 0.0,
        dx: 50.0,
        dy: 0.0,
    });
    assert!(!actions.contains(&Action::HidePointer(true)), "{actions:?}");
}

#[test]
fn a_secure_screen_ends_control_in_both_directions() {
    let (mut engine, mac) = windows_with_mac_right();
    assert!(engine.give_up_control().is_empty());
    cross_right(&mut engine);
    assert!(
        engine
            .give_up_control()
            .contains(&Action::Send(mac, Session::Leave))
    );
    assert_eq!(engine.mode(), Mode::Local);

    let (mut engine, pc) = mac_controlled_by_windows();
    assert!(
        engine
            .give_up_control()
            .contains(&Action::Send(pc, Session::Takeover))
    );
    assert_eq!(engine.mode(), Mode::Local);
}

#[test]
fn a_jump_from_idle_needs_an_edge_where_only_edges_are_reported() {
    let (mut engine, mac) = windows_with_mac_right();
    engine.set_jump_order(vec![mac]);
    engine.set_edge_delay(Duration::ZERO, true);
    engine.set_layout(HashMap::new());
    let actions = press(&mut engine, &[0x1D, 0x38, 0x2A, 0x03]);
    assert!(matches!(actions[..], [Action::Info(_)]), "{actions:?}");
    assert_eq!(engine.mode(), Mode::Local);

    engine.set_layout(HashMap::from([(Edge::Right, mac)]));
    press(&mut engine, &[0x03]);
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

/// Seen on a real PC: back from the computer on one side, and on the computer on
/// the other side a moment later, off a report made before the pointer landed.
#[test]
fn a_report_from_before_the_pointer_landed_cannot_cross_the_other_edge() {
    let (mut engine, mac) = windows_with_mac_right();
    let laptop = id("laptop");
    engine.peer_connected(laptop, peer(Os::Linux));
    engine.set_layout(HashMap::from([(Edge::Right, mac), (Edge::Left, laptop)]));
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    engine.on_session(
        mac,
        Session::Exited {
            edge: Edge::Left,
            position: 0.5,
        },
    );
    assert_eq!(engine.mode(), Mode::Local);
    // The pointer landed at the right edge. It can't be at the left one.
    engine.on_local(LocalInput::Motion {
        x: 0.0,
        y: 720.0,
        dx: -5.0,
        dy: 0.0,
    });
    assert_eq!(engine.mode(), Mode::Local, "out of date");
    // Once it really is there, it crosses.
    engine.on_local(LocalInput::Motion {
        x: -4.0,
        y: 720.0,
        dx: -4.0,
        dy: 0.0,
    });
    assert_eq!(engine.mode(), Mode::Sending(laptop));
}

/// With no pause at edges chosen, the screens are one surface: nothing holds the
/// pointer on the screen it just reached.
#[test]
fn the_pointer_can_go_straight_back_with_no_wait() {
    let (mut engine, pc) = mac_controlled_by_windows();
    engine.set_arrival_guard(ARRIVAL_GUARD);
    // In at 1 from the left edge, and straight back by 40.
    let back = engine.on_motion(pc, motion(1, -40.0));
    let [Session::Overshoot { past }, Session::Exited { .. }] = sent(&back)[..] else {
        panic!("{back:?}");
    };
    assert_eq!(*past, 39.0, "and all of it is carried over");
}

// ------------------------------------------------ smooth, exact crossings

fn course(visit: u32, x: f64, y: f64) -> Course {
    Course { visit, x, y }
}

fn moved_to(actions: &[Action]) -> Option<(f64, f64)> {
    actions.iter().find_map(|a| match a {
        Action::Inject(Inject::MoveTo(x, y)) => Some((*x, *y)),
        _ => None,
    })
}

#[test]
fn the_movement_past_the_edge_carries_on_to_the_next_computer() {
    let (mut engine, mac) = windows_with_mac_right();
    // From 2550 the hand moved 30 to the right: 21 of it went past the last pixel.
    engine.on_local(LocalInput::Motion {
        x: 2550.0,
        y: 720.0,
        dx: 1.0,
        dy: 0.0,
    });
    let actions = engine.on_local(LocalInput::Motion {
        x: 2559.0,
        y: 720.0,
        dx: 30.0,
        dy: 0.0,
    });
    assert_eq!(engine.mode(), Mode::Sending(mac));
    let carried = actions.iter().find_map(|a| match a {
        Action::Motion(to, m) if *to == mac => Some(*m),
        _ => None,
    });
    let carried = carried.expect("the rest of the movement goes on");
    // Less the one the pointer lands inside the edge, at 125% scaling.
    assert!((carried.dx - 20.0 / 1.25).abs() < 0.01, "dx {}", carried.dx);
    assert_eq!(engine.course(mac).map(|c| c.x), Some(f64::from(carried.dx)));
}

#[test]
fn lost_movement_is_made_up_by_the_next_datagram() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let start = engine.status().pointer;
    let first = engine.on_motion_along(pc, motion(1, 10.0), Some(course(1, 10.0, 0.0)));
    assert_eq!(moved_to(&first), Some((start.0 + 10.0, start.1)));
    // Datagrams 2 and 3 were lost. Number 4 says where the course has got to.
    let fourth = engine.on_motion_along(pc, motion(4, 10.0), Some(course(1, 40.0, 0.0)));
    assert_eq!(moved_to(&fourth), Some((start.0 + 40.0, start.1)));
    // A still heartbeat after the last movement was lost still makes up for it.
    let heartbeat = engine.on_motion_along(pc, motion(5, 0.0), Some(course(1, 45.0, 0.0)));
    assert_eq!(moved_to(&heartbeat), Some((start.0 + 45.0, start.1)));
}

#[test]
fn movement_sent_before_control_arrived_is_not_lost() {
    let pc = id("pc");
    let mut engine = Engine::new(Os::Mac, vec![screen(1512.0, 982.0, 2.0)]);
    engine.peer_connected(pc, peer(Os::Windows));
    // This datagram overtook the message handing over control, so it can't count.
    assert!(
        engine
            .on_motion_along(pc, motion(1, 15.0), Some(course(1, 15.0, 0.0)))
            .is_empty()
    );
    engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![],
        },
    );
    let start = engine.status().pointer;
    let next = engine.on_motion_along(pc, motion(2, 5.0), Some(course(1, 20.0, 0.0)));
    assert_eq!(
        moved_to(&next),
        Some((start.0 + 20.0, start.1)),
        "all of it"
    );
}

#[test]
fn a_late_datagram_from_an_earlier_visit_is_not_followed() {
    let (mut engine, pc) = mac_controlled_by_windows();
    engine.on_motion_along(pc, motion(1, 30.0), Some(course(1, 30.0, 0.0)));
    // Control leaves and comes back: a new visit.
    engine.on_session(pc, Session::Leave);
    engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![],
        },
    );
    let start = engine.status().pointer;
    // A datagram from the first visit, held up on the network, turns up now.
    // Its movement happened on another screen, so none of it counts here.
    let late = engine.on_motion_along(pc, motion(2, 3.0), Some(course(1, 900.0, 0.0)));
    assert_eq!(moved_to(&late), None);
    assert_eq!(engine.status().pointer, start);
    let current = engine.on_motion_along(pc, motion(3, 5.0), Some(course(2, 5.0, 0.0)));
    assert_eq!(moved_to(&current), Some((start.0 + 5.0, start.1)));
}

#[test]
fn every_visit_has_its_own_course() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_local(LocalInput::Motion {
        x: 0.0,
        y: 0.0,
        dx: 50.0,
        dy: 0.0,
    });
    let first = engine.course(mac).expect("sending");
    engine.take_back();
    assert_eq!(engine.course(mac), None, "not sending");
    push_on_right(&mut engine);
    let second = engine.course(mac).expect("sending again");
    assert!(second.visit > first.visit);
    assert!(second.x < first.x, "starts again, {second:?}");
}

#[test]
fn far_from_the_entry_edge_it_is_an_ordinary_edge_again() {
    let (mut engine, pc) = mac_controlled_by_windows();
    engine.on_motion(pc, motion(1, 40.0));
    let back = engine.on_motion(pc, motion(2, -45.0));
    assert!(
        matches!(
            sent(&back)[..],
            [Session::Overshoot { .. }, Session::Exited { .. }]
        ),
        "no extra push needed: {back:?}"
    );
}

#[test]
fn a_computer_that_goes_quiet_lets_go() {
    let (mut engine, pc) = mac_controlled_by_windows();
    engine.on_session(
        pc,
        Session::Button {
            button: Button::Left,
            pressed: true,
        },
    );
    let actions = engine.controller_silent();
    assert_eq!(engine.mode(), Mode::Local);
    assert!(actions.contains(&Action::Inject(Inject::ReleaseAll)));
    assert_eq!(
        sent(&actions),
        [&Session::Takeover],
        "if only the network paused, the controller hears when it's back"
    );
}

#[test]
fn the_pointer_comes_home_from_a_computer_that_goes_quiet() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    let actions = engine.target_silent();
    assert_eq!(engine.mode(), Mode::Local);
    assert!(actions.contains(&Action::Block(false)));
    assert_eq!(sent(&actions), [&Session::Leave]);
    assert!(engine.controller_silent().is_empty(), "nothing else to end");
}

#[test]
fn the_computer_beyond_a_nearby_edge_is_woken() {
    let (mut engine, mac) = windows_with_mac_right();
    engine.on_local(LocalInput::Motion {
        x: 1200.0,
        y: 720.0,
        dx: 5.0,
        dy: 0.0,
    });
    assert_eq!(engine.approaching(), None, "middle of the screen");
    engine.on_local(LocalInput::Motion {
        x: 2450.0,
        y: 720.0,
        dx: 5.0,
        dy: 0.0,
    });
    assert_eq!(engine.approaching(), Some(mac));
    move_near_the_right_edge(&mut engine, 2450.0);
    cross_right(&mut engine);
    assert_eq!(engine.approaching(), None, "already there");
}

/// A Windows PC with a Linux laptop to its left, the keys of Win+L and Shift.
const WIN_KEY: u32 = 0xE05B;
const L_KEY: u32 = 0x26;
const SHIFT_KEY: u32 = 0x2A;

fn windows_with_laptop_left() -> (Engine, DeviceId) {
    let laptop = id("laptop");
    let mut engine = Engine::new(Os::Windows, vec![screen(2560.0, 1440.0, 1.0)]);
    engine.set_layout(HashMap::from([(Edge::Left, laptop)]));
    engine.peer_connected(laptop, peer(Os::Linux));
    (engine, laptop)
}

fn cross_left(engine: &mut Engine) -> Vec<Action> {
    engine.on_local(LocalInput::Motion {
        x: 0.0,
        y: 720.0,
        dx: -5.0,
        dy: 0.0,
    })
}

fn held_on_entering(actions: &[Action]) -> Vec<u16> {
    sent(actions)
        .into_iter()
        .find_map(|msg| match msg {
            Session::Enter { held, .. } => Some(held.clone()),
            _ => None,
        })
        .expect("the pointer crossed")
}

/// Win+L locks Windows, and the lock screen hides both keys being let go. Left
/// counted as held, they were pressed on the next computer the pointer went to,
/// where Super+L locks the screen too.
#[test]
fn keys_let_go_behind_the_lock_screen_are_not_pressed_on_the_next_computer() {
    let (mut engine, _) = windows_with_laptop_left();
    press(&mut engine, &[WIN_KEY]);
    press(&mut engine, &[L_KEY]);
    engine.forget_local_input();
    assert_eq!(
        held_on_entering(&cross_left(&mut engine)),
        Vec::<u16>::new()
    );
}

#[test]
fn only_modifiers_are_held_across_an_edge() {
    let (mut engine, _) = windows_with_laptop_left();
    press(&mut engine, &[SHIFT_KEY]);
    press(&mut engine, &[L_KEY]);
    assert_eq!(
        held_on_entering(&cross_left(&mut engine)),
        [usage::LEFT_SHIFT],
        "a letter carried across would type itself there"
    );
}

#[test]
fn an_older_controller_cannot_press_a_letter_by_entering() {
    let pc = id("pc");
    let mut engine = Engine::new(Os::Linux, vec![screen(1920.0, 1080.0, 1.0)]);
    engine.peer_connected(pc, peer(Os::Windows));
    let actions = engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Right,
            position: 0.5,
            held: vec![usage::LEFT_META, usage::L],
        },
    );
    let keys: Vec<u32> = actions
        .iter()
        .filter_map(|a| match a {
            Action::Inject(Inject::Key(code, true)) => Some(*code),
            _ => None,
        })
        .collect();
    assert_eq!(keys, [133], "the Super key and nothing else");
}

#[test]
fn whatever_was_left_held_is_let_go_before_a_controller_presses_anything() {
    let (mut engine, mac) = windows_with_mac_right();
    let actions = engine.on_session(
        mac,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![usage::LEFT_SHIFT],
        },
    );
    let released = actions
        .iter()
        .position(|a| *a == Action::Inject(Inject::ReleaseAll))
        .expect("released first");
    let pressed = actions
        .iter()
        .position(|a| matches!(a, Action::Inject(Inject::Key(_, true))))
        .unwrap();
    assert!(released < pressed, "{actions:?}");
}

#[test]
fn a_key_the_system_says_is_up_stops_counting_as_held() {
    let (mut engine, _) = windows_with_laptop_left();
    press(&mut engine, &[WIN_KEY]);
    assert_eq!(
        engine.local_keys_seen(Duration::ZERO),
        [(usage::LEFT_META, WIN_KEY)]
    );
    assert!(
        engine.local_keys_seen(Duration::from_secs(1)).is_empty(),
        "too soon to ask the system about it"
    );
    engine.forget_local_key(usage::LEFT_META);
    assert!(engine.local_keys_seen(Duration::ZERO).is_empty());
    assert_eq!(
        held_on_entering(&cross_left(&mut engine)),
        Vec::<u16>::new()
    );
}

/// While another computer is controlled, this one's system never sees the
/// keys, so asking it would always say they're up.
#[test]
fn keys_pressed_while_controlling_another_computer_are_not_checked() {
    let (mut engine, laptop) = windows_with_laptop_left();
    cross_left(&mut engine);
    engine.on_session(laptop, Session::Entered);
    press(&mut engine, &[SHIFT_KEY]);
    assert!(engine.local_keys_seen(Duration::ZERO).is_empty());
}

#[test]
fn a_button_the_system_says_is_up_no_longer_stops_crossing() {
    let (mut engine, _) = windows_with_laptop_left();
    engine.on_local(LocalInput::Button {
        button: Button::Left,
        pressed: true,
    });
    assert!(sent(&cross_left(&mut engine)).is_empty(), "held: a drag");
    assert!(engine.local_button_seen(Duration::ZERO));
    engine.forget_local_buttons();
    assert!(!sent(&cross_left(&mut engine)).is_empty(), "free to cross");
}

#[test]
fn a_button_goes_with_where_and_when_it_was_pressed() {
    let (mut engine, laptop) = windows_with_laptop_left();
    cross_left(&mut engine);
    engine.on_session(laptop, Session::Entered);
    engine.on_local(LocalInput::Motion {
        x: 1280.0,
        y: 720.0,
        dx: -30.0,
        dy: 4.0,
    });
    for pressed in [true, false] {
        let actions = engine.on_local(LocalInput::Button {
            button: Button::Left,
            pressed,
        });
        let [Session::ButtonAt { course, .. }, Session::Button { .. }] = sent(&actions)[..] else {
            panic!("{actions:?}");
        };
        // The 4 units that carried it past the edge, then the 30 after.
        assert_eq!((course.x, course.y), (-34.0, 4.0), "all movement so far");
    }
}

/// Movement is never resent, so the last of it before a click can be lost. The
/// click still has to land where the hand was.
#[test]
fn a_click_lands_where_the_hand_was_even_if_the_movement_was_lost() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let start = engine.status().pointer;
    let course = Course {
        visit: 1,
        x: 40.0,
        y: 10.0,
    };
    let actions = engine.on_session(
        pc,
        Session::ButtonAt {
            millis: 1500,
            seq: 7,
            course,
        },
    );
    assert_eq!(
        actions,
        [
            Action::Inject(Inject::MoveTo(start.0 + 40.0, start.1 + 10.0)),
            Action::Inject(Inject::PressTime(1500)),
        ]
    );
    // The lost movement turning up afterwards changes nothing.
    let late = Motion {
        seq: 6,
        dx: 40.0,
        dy: 10.0,
    };
    assert!(engine.on_motion_along(pc, late, Some(course)).is_empty());
}

/// A heartbeat sent after the button can arrive before the message about it.
#[test]
fn movement_that_overtook_a_button_is_not_undone() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let newer = Motion {
        seq: 9,
        dx: 0.0,
        dy: 0.0,
    };
    let further = Course {
        visit: 1,
        x: 60.0,
        y: 0.0,
    };
    engine.on_motion_along(pc, newer, Some(further));
    let at = engine.status().pointer;
    let actions = engine.on_session(
        pc,
        Session::ButtonAt {
            millis: 0,
            seq: 7,
            course: Course {
                visit: 1,
                x: 40.0,
                y: 0.0,
            },
        },
    );
    assert_eq!(actions, [Action::Inject(Inject::PressTime(0))]);
    assert_eq!(engine.status().pointer, at);
}

#[test]
fn a_computer_that_cannot_take_input_gives_the_pointer_back() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let actions = engine.cannot_be_controlled();
    assert_eq!(engine.mode(), Mode::Local);
    assert_eq!(sent(&actions), [&Session::Takeover]);
    assert!(actions.contains(&Action::Inject(Inject::ReleaseAll)));
    assert!(engine.cannot_be_controlled().is_empty(), "nothing to end");
    // And one that goes on sending input afterwards is told again.
    assert_eq!(sent(&engine.not_controlled_by(pc)), [&Session::Takeover]);
}

#[test]
fn a_controller_in_control_is_not_told_otherwise() {
    let (engine, pc) = mac_controlled_by_windows();
    assert!(engine.not_controlled_by(pc).is_empty());
}

/// Leaving a controlled computer used to drop whatever movement went past its
/// edge: the pointer always landed right at the edge of the next screen, however
/// fast the hand was going. On one Mac's log that was 46 units on a typical
/// crossing.
#[test]
fn movement_past_the_edge_is_reported_on_the_way_out() {
    let (mut engine, pc) = mac_controlled_by_windows();
    // In at 1 unit from the left edge, then 40 right, then 71 left: 30 past.
    engine.on_motion(pc, motion(1, 40.0));
    let out = engine.on_motion(pc, motion(2, -71.0));
    let [Session::Overshoot { past }, Session::Exited { .. }] = sent(&out)[..] else {
        panic!("{out:?}");
    };
    assert_eq!(*past, 30.0);
}

#[test]
fn the_pointer_carries_on_at_home_by_what_went_past_the_other_edge() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    engine.on_session(mac, Session::Overshoot { past: 40.0 });
    let home = engine.on_session(
        mac,
        Session::Exited {
            edge: Edge::Left,
            position: 0.5,
        },
    );
    // 40 logical units are 50 of this screen's pixels at 125%, on top of the
    // 1 it always lands inside the edge.
    let landed = home.iter().find_map(|a| match a {
        Action::Inject(Inject::MoveTo(x, _)) => Some(*x),
        _ => None,
    });
    assert_eq!(landed, Some(2559.0 - 1.0 - 50.0), "{home:?}");
    assert_eq!(engine.status().pointer.0, 2508.0);
}

#[test]
fn nothing_is_carried_from_an_earlier_visit() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    engine.on_session(mac, Session::Overshoot { past: 40.0 });
    // It never left: someone used that computer's own mouse.
    engine.on_session(mac, Session::Takeover);
    push_on_right(&mut engine);
    assert_eq!(engine.mode(), Mode::Sending(mac));
    engine.on_session(mac, Session::Entered);
    let home = engine.on_session(
        mac,
        Session::Exited {
            edge: Edge::Left,
            position: 0.5,
        },
    );
    assert!(
        home.contains(&Action::Inject(Inject::MoveTo(2558.0, 719.5))),
        "{home:?}"
    );
}

#[test]
fn a_wild_overshoot_is_kept_within_reason() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    engine.on_session(mac, Session::Overshoot { past: f32::NAN });
    engine.on_session(mac, Session::Overshoot { past: 1.0e9 });
    let home = engine.on_session(
        mac,
        Session::Exited {
            edge: Edge::Left,
            position: 0.5,
        },
    );
    // No further than 400 logical units: 500 pixels here.
    assert!(
        home.contains(&Action::Inject(Inject::MoveTo(2058.0, 719.5))),
        "{home:?}"
    );
}

/// The pointer is put where it lands while still hidden, and shown after. The
/// other way round it showed up in the middle of the screen first.
#[test]
fn the_pointer_is_placed_before_it_is_shown_again() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    let home = engine.on_session(
        mac,
        Session::Exited {
            edge: Edge::Left,
            position: 0.5,
        },
    );
    let placed = home
        .iter()
        .position(|a| matches!(a, Action::LandAt(..)))
        .expect("placed");
    let shown = home
        .iter()
        .position(|a| *a == Action::Block(false))
        .expect("shown");
    assert!(placed < shown, "{home:?}");
    assert!(home.contains(&Action::LandAt(2558.0, 719.5)), "{home:?}");
}

/// Windows reports where a movement tried to take the pointer, which at an edge
/// is past it. The place reported before can be past the edge too, and must not
/// be counted again.
#[test]
fn a_push_already_past_the_edge_is_not_counted_twice() {
    let (mut engine, _) = windows_with_mac_right();
    // Held back by a drag, with the report 21 past the edge.
    engine.on_local(LocalInput::Button {
        button: Button::Left,
        pressed: true,
    });
    engine.on_local(LocalInput::Motion {
        x: 2580.0,
        y: 720.0,
        dx: 30.0,
        dy: 0.0,
    });
    engine.on_local(LocalInput::Button {
        button: Button::Left,
        pressed: false,
    });
    // Then 5 more: 4 past the edge pixel, which is 3.2 logical units at 125%.
    let actions = engine.on_local(LocalInput::Motion {
        x: 2564.0,
        y: 720.0,
        dx: 5.0,
        dy: 0.0,
    });
    let carried = actions.iter().find_map(|a| match a {
        Action::Motion(_, motion) => Some(motion.dx),
        _ => None,
    });
    assert_eq!(carried, Some(3.2), "{actions:?}");
}

/// A 27 inch screen 2560 across and a 24 inch one 1920 across, side by side.
/// The same hand movement has to cover the same distance on both, as it would
/// on one screen. By scaling alone, both at 100%, the pointer went 19% further
/// across the wider-pixelled one.
#[test]
fn movement_covers_the_same_real_distance_on_every_screen() {
    let pc_units = units_per_logical_by_size(2560.0, 597.0).unwrap();
    let mac_units = units_per_logical_by_size(1920.0, 531.0).unwrap();

    let mac = id("mac");
    let pc_screen = screen(2560.0, 1440.0, 1.0);
    let mut pc = Engine::new(Os::Windows, vec![pc_screen.clone()]);
    pc.set_screens_by_size(vec![pc_screen], vec![Some(pc_units)]);
    pc.set_layout(HashMap::from([(Edge::Right, mac)]));
    pc.peer_connected(mac, peer(Os::Mac));
    cross_right(&mut pc);
    pc.on_session(mac, Session::Entered);
    // 1000 of the PC's pixels: 233 mm of its screen.
    let sent = pc.on_local(LocalInput::Motion {
        x: 1280.0,
        y: 720.0,
        dx: 1000.0,
        dy: 0.0,
    });
    let logical = sent
        .iter()
        .find_map(|a| match a {
            Action::Motion(_, motion) => Some(f64::from(motion.dx)),
            _ => None,
        })
        .unwrap();

    let pc_id = id("pc");
    let mac_screen = screen(1920.0, 1080.0, 1.0);
    let mut controlled = Engine::new(Os::Mac, vec![mac_screen.clone()]);
    controlled.set_screens_by_size(vec![mac_screen], vec![Some(mac_units)]);
    controlled.peer_connected(pc_id, peer(Os::Windows));
    controlled.on_session(
        pc_id,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![],
        },
    );
    let start = controlled.status().pointer.0;
    controlled.on_motion(pc_id, motion(1, logical as f32));
    let moved = controlled.status().pointer.0 - start;

    let mm_on_pc = 1000.0 / 2560.0 * 597.0;
    let mm_on_mac = moved / 1920.0 * 531.0;
    assert!(
        (mm_on_pc - mm_on_mac).abs() < 0.5,
        "{mm_on_pc:.1} mm on the PC, {mm_on_mac:.1} mm on the Mac"
    );
}

#[test]
fn a_screen_of_unknown_size_is_matched_by_its_scaling() {
    let (mut engine, mac) = windows_with_mac_right();
    let screens = vec![screen(2560.0, 1440.0, 1.25)];
    engine.set_screens_by_size(screens, vec![None]);
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    let sent = engine.on_local(LocalInput::Motion {
        x: 1280.0,
        y: 720.0,
        dx: 100.0,
        dy: 0.0,
    });
    assert!(
        sent.iter()
            .any(|a| matches!(a, Action::Motion(_, motion) if motion.dx == 80.0)),
        "{sent:?}"
    );
    assert_eq!(units_per_logical_by_size(1920.0, 0.0), None, "no size");
    assert_eq!(units_per_logical_by_size(1920.0, 16.0), None, "nonsense");
}

// ------------------------------------------- one surface, nothing held back

/// With no pause at edges chosen, the screens are one surface: the pointer goes
/// back the moment the hand does, carrying every unit.
#[test]
fn going_straight_back_is_immediate_and_carries_every_unit() {
    let (mut engine, pc) = mac_controlled_by_windows();
    assert_eq!(engine.status().pointer.0, 1.0, "lands right at the edge");
    let back = engine.on_motion(pc, motion(1, -9.0));
    assert_eq!(engine.mode(), Mode::Local);
    let [Session::Overshoot { past }, Session::Exited { .. }] = sent(&back)[..] else {
        panic!("{back:?}");
    };
    assert_eq!(*past, 8.0, "1 to the edge, 8 past it");
}

#[test]
fn the_pointer_can_cross_straight_back_after_coming_home() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    engine.on_session(
        mac,
        Session::Exited {
            edge: Edge::Left,
            position: 0.5,
        },
    );
    // Landed at 2558. 6 to the right goes 4 past the edge pixel: 3.2 logical
    // units at 125%.
    let across = engine.on_local(LocalInput::Motion {
        x: 2564.0,
        y: 720.0,
        dx: 6.0,
        dy: 0.0,
    });
    assert_eq!(engine.mode(), Mode::Sending(mac));
    let carried = across.iter().find_map(|a| match a {
        Action::Motion(_, motion) => Some(motion.dx),
        _ => None,
    });
    assert_eq!(carried, Some(3.2), "{across:?}");
}

/// With a pause at edges chosen, a small push back right after crossing still
/// stays, as before.
#[test]
fn with_an_edge_pause_a_small_reversal_stays() {
    let (mut engine, pc) = mac_controlled_by_windows();
    engine.set_edge_delay(Duration::from_millis(300), false);
    engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Left,
            position: 0.5,
            held: vec![],
        },
    );
    engine.on_motion(pc, motion(1, -6.0));
    assert_eq!(engine.mode(), Mode::Receiving(pc));
}

/// The controller goes on sending movement until it hears the pointer left. The
/// computer it left says how much it had followed, and the rest carries on from
/// where the pointer lands, so a slow network loses nothing on the way back.
#[test]
fn movement_sent_while_the_pointer_was_leaving_is_not_lost() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_session(mac, Session::Entered);
    let visit = engine.course(mac).unwrap().visit;
    // 100 units to the left in all; the Mac followed 60 of them and left.
    engine.on_local(LocalInput::Motion {
        x: 1280.0,
        y: 720.0,
        dx: -125.0,
        dy: 0.0,
    });
    let followed = Course {
        visit,
        x: engine.course(mac).unwrap().x + 40.0,
        y: 0.0,
    };
    engine.on_session(mac, Session::HandedBack { course: followed });
    engine.on_session(mac, Session::Overshoot { past: 0.0 });
    let home = engine.on_session(
        mac,
        Session::Exited {
            edge: Edge::Left,
            position: 0.5,
        },
    );
    // 40 logical units still to go: 50 of this screen's pixels, leftwards.
    assert_eq!(
        moved_to(&home),
        Some((2559.0 - 1.0 - 50.0, 719.5)),
        "{home:?}"
    );
}

#[test]
fn a_controlled_computer_says_how_far_it_followed_when_the_pointer_leaves() {
    let (mut engine, pc) = mac_controlled_by_windows();
    let out = engine.on_motion_along(pc, motion(1, -9.0), Some(course(1, -9.0, 0.0)));
    assert!(
        matches!(
            sent(&out)[..],
            [
                Session::HandedBack { course: Course { visit: 1, x, .. } },
                Session::Overshoot { .. },
                Session::Exited { .. }
            ] if *x == -9.0
        ),
        "{out:?}"
    );
}

/// Shown where it was and moved after, the pointer flashes at its old place.
#[test]
fn an_entered_computer_places_its_pointer_before_showing_it() {
    let (mut engine, pc) = mac_controlled_by_windows();
    engine.on_motion(pc, motion(1, -9.0));
    assert_eq!(engine.mode(), Mode::Local, "left, and its pointer hidden");
    let again = engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Left,
            position: 0.25,
            held: vec![],
        },
    );
    let placed = again
        .iter()
        .position(|a| matches!(a, Action::LandAt(..)))
        .expect("placed");
    let shown = again
        .iter()
        .position(|a| *a == Action::HidePointer(false))
        .expect("shown");
    assert!(placed < shown, "{again:?}");
}

#[test]
fn a_jump_waits_for_the_mouse_button_to_be_let_go() {
    let (mut engine, mac) = windows_with_mac_right();
    engine.set_jump_order(vec![mac]);
    engine.on_local(LocalInput::Button {
        button: Button::Left,
        pressed: true,
    });
    let actions = press(&mut engine, &[0x1D, 0x38, 0x2A, 0x03]);
    assert_eq!(engine.mode(), Mode::Local);
    assert!(actions.iter().any(|a| matches!(a, Action::Info(_))));
    engine.on_local(LocalInput::Button {
        button: Button::Left,
        pressed: false,
    });
    press(&mut engine, &[0x03]);
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn coming_back_lands_on_the_edge_the_other_computer_names() {
    let (mut engine, mac) = windows_with_mac_right();
    engine.set_jump_order(vec![mac]);
    engine.on_local(LocalInput::Motion {
        x: 500.0,
        y: 400.0,
        dx: 1.0,
        dy: 0.0,
    });
    press(&mut engine, &[0x1D, 0x38, 0x2A, 0x03]);
    assert_eq!(engine.mode(), Mode::Sending(mac));
    // The Mac's right edge leads back here, so the pointer comes in on the left.
    let actions = engine.on_session(
        mac,
        Session::Exited {
            edge: Edge::Right,
            position: 0.5,
        },
    );
    let (x, _) = actions
        .iter()
        .find_map(|a| match a {
            Action::Inject(Inject::MoveTo(x, y)) => Some((*x, *y)),
            _ => None,
        })
        .expect("pointer placed");
    assert!(x < 10.0, "left edge, x {x}");
}

#[test]
fn a_lock_made_over_there_ends_when_the_pointer_comes_home() {
    let (mut engine, mac) = windows_with_mac_right();
    cross_right(&mut engine);
    engine.on_local(LocalInput::Key {
        code: 0x46,
        pressed: true,
    });
    let actions = engine.on_session(mac, Session::Takeover);
    assert_eq!(engine.mode(), Mode::Local);
    assert!(actions.iter().any(|a| matches!(a, Action::Info(_))));
    move_near_the_right_edge(&mut engine, 2000.0);
    push_on_right(&mut engine);
    assert_eq!(engine.mode(), Mode::Sending(mac));
}

#[test]
fn a_position_that_is_not_a_number_lands_mid_edge() {
    let pc = id("pc");
    let mut engine = Engine::new(Os::Mac, vec![screen(1512.0, 982.0, 2.0)]);
    engine.peer_connected(pc, peer(Os::Windows));
    let actions = engine.on_session(
        pc,
        Session::Enter {
            edge: Edge::Left,
            position: f64::NAN,
            held: vec![],
        },
    );
    let (x, y) = actions
        .iter()
        .find_map(|a| match a {
            Action::Inject(Inject::MoveTo(x, y)) => Some((*x, *y)),
            _ => None,
        })
        .expect("pointer placed");
    assert!(x.is_finite() && y.is_finite());
    assert!((y - 491.0).abs() < 2.0, "middle, y {y}");
}
