use super::*;
use geometry::{LinkDirection, Segment};

const SCREEN: Size = Size::new(1920., 1080.);

fn crossing(side: Edge, along: f64) -> (Transition, Position) {
    let (x, y, len) = match side {
        Edge::Right => (1919., along, 1080.),
        Edge::Left => (0., along, 1080.),
        Edge::Top => (along, 0., 1920.),
        Edge::Bottom => (along, 1079., 1920.),
    };
    let end = |n, edge| {
        geometry::Endpoint::new(NodeId::new([n; 32]), "panel", edge, Segment::new(0., len))
    };
    (
        Transition {
            link: 0,
            direction: LinkDirection::Forward,
            source: end(1, side),
            target: end(2, side.opposite()),
            t: along / len,
            target_position: Position::new("panel", 500., 500.),
        },
        Position::new("panel", x, y),
    )
}

fn gate(mode: Mode) -> Edges {
    Edges {
        fallback: Policy {
            mode,
            delay_ms: if mode == Mode::Dwell { 180 } else { 0 },
            pressure: if mode == Mode::Resistance { 10 } else { 0 },
            ..Default::default()
        },
        ..Default::default()
    }
}

#[test]
fn application_edits_never_spill_into_a_remote_chain_or_a_different_foreground_window() {
    let source = NodeId::new([1; 32]);
    let mut edges = gate(Mode::Free);
    edges.apps.insert("editor.exe".into(), Mode::Dwell);
    edges.apps.insert("game.exe".into(), Mode::Blocked);
    edges.apps.insert("paint".into(), Mode::Resistance);
    edges.apps.insert("studio".into(), Mode::Smart);
    let app = |name: &str| ipc::GameGuardSignals {
        available: true,
        app: name.into(),
        ..Default::default()
    };
    let push = |edges: &mut Edges, now| {
        let (hit, p) = crossing(Edge::Right, 450.);
        edges.consider(hit, &p, SCREEN, Point::new(1., 4.), now)
    };
    edges.foreground_changed(source, &app("EDITOR.EXE"));
    assert!(push(&mut edges, 1).is_none());
    assert!(edges.take_ready(250).is_none());
    assert!(edges.take_ready(251).is_some());
    assert!(push(&mut edges, 400).is_none());
    edges.foreground_changed(source, &app("GAME.EXE"));
    assert!(edges.take_ready(650).is_none());
    assert!(push(&mut edges, 650).is_none());
    let (mut chain, p) = crossing(Edge::Right, 450.);
    chain.source.node = NodeId::new([3; 32]);
    assert!(edges
        .consider(chain, &p, SCREEN, Point::new(3., 0.), 651)
        .is_some());
    edges.foreground_changed(source, &app("Studio"));
    assert!(push(&mut edges, 800).is_none());
    edges.foreground_changed(source, &app("Paint"));
    assert!(push(&mut edges, 900).is_none());
    edges.push(Point::new(12., 0.), 901);
    assert!(edges.take_ready(901).is_some());
    edges.foreground_changed(source, &ipc::GameGuardSignals::default());
    assert!(push(&mut edges, 1000).is_some());
    edges.fallback.mode = Mode::Blocked;
    edges.foreground_changed(source, &app("Editor.exe"));
    assert!(push(&mut edges, 1200).is_none());
    assert!(edges.deadline().is_none());
}

#[test]
fn pauses_expire_at_each_requested_deadline_and_never_resurrect_a_dwell() {
    let mut edges = gate(Mode::Dwell);
    for minutes in [5, 15, 30] {
        let (hit, p) = crossing(Edge::Right, 500.);
        edges.consider(hit, &p, SCREEN, Point::new(1., 0.), 100);
        assert!(edges.pause(minutes, 110));
        let end = 110 + u64::from(minutes) * 60_000;
        assert_eq!(edges.remaining_minutes(110), minutes);
        assert!(!edges.pause(1, 111));
        assert_eq!(edges.remaining_minutes(end - 1), 1);
        assert_eq!(edges.remaining_minutes(end), 0);
        assert!(edges.take_ready(280).is_none());
        assert!(edges.pause(minutes, end));
        assert!(edges.pause(0, end + 1));
        assert_eq!(edges.remaining_minutes(end + 1), 0);
    }
}

#[test]
fn an_explicit_return_ignores_outside_samples_until_a_real_retreat() {
    let mut edges = gate(Mode::Free);
    for side in Edge::ALL {
        let (_, mut p) = crossing(side, 540.);
        let normal = side.outward_normal();
        edges.returned_by_command();
        for outward in [400., 1., 0., -4.] {
            let sample = Position::new("panel", p.x + normal.x * outward, p.y + normal.y * outward);
            edges.observe_return(&sample, SCREEN, 8.);
            assert!(edges.needs_seed());
        }
        p.x -= normal.x * 8.;
        p.y -= normal.y * 8.;
        edges.observe_return(&p, SCREEN, 8.);
        assert!(!edges.needs_seed());
    }
}

#[test]
fn free_and_blocked_bracket_a_directional_crossing_on_each_edge() {
    for side in Edge::ALL {
        let (hit, p) = crossing(side, 540.);
        let out = side.outward_normal();
        let skim = Point::new(out.x + 3. * out.y, out.y + 3. * out.x);
        assert_eq!(
            gate(Mode::Free).consider(hit.clone(), &p, SCREEN, skim, 0),
            Some(hit.clone())
        );
        assert!(gate(Mode::Smart)
            .consider(hit.clone(), &p, SCREEN, skim, 0)
            .is_none());
        assert!(gate(Mode::Smart)
            .consider(hit.clone(), &p, SCREEN, Point::new(-out.x, -out.y), 0)
            .is_none());
        assert!(gate(Mode::Smart)
            .consider(hit.clone(), &p, SCREEN, out, 0)
            .is_some());
        assert!(gate(Mode::Blocked)
            .consider(hit.clone(), &p, SCREEN, out, 0)
            .is_none());
        assert!(gate(Mode::Free).portal_allows(&hit, SCREEN));
        for mode in [
            Mode::Resistance,
            Mode::Dwell,
            Mode::Smart,
            Mode::Shortcut,
            Mode::Blocked,
        ] {
            assert!(!gate(mode).portal_allows(&hit, SCREEN));
        }
    }
}

#[test]
fn protected_regions_use_the_actual_hit_even_on_a_partial_segment() {
    let protected_at = |side, along, policy| protected(policy, &crossing(side, along).0, SCREEN);
    let corners = Policy {
        corners: true,
        ..Default::default()
    };
    let controls = Policy {
        window_controls: true,
        ..Default::default()
    };
    let bottom = Policy {
        taskbar: Some(config::Edge::Bottom),
        ..Default::default()
    };
    assert!(protected_at(Edge::Top, 31., corners));
    assert!(!protected_at(Edge::Top, 32., corners));
    assert!(protected_at(Edge::Top, 1830., controls));
    assert!(protected_at(Edge::Right, 35., controls));
    assert!(!protected_at(Edge::Bottom, 1850., controls));
    assert!(protected_at(Edge::Bottom, 500., bottom));
    assert!(protected_at(Edge::Right, 1040., bottom));
    assert!(!protected_at(Edge::Right, 1031., bottom));
    let (mut partial, _) = crossing(Edge::Right, 0.);
    partial.source.segment = Segment::new(120., 480.);
    assert!(!protected(corners, &partial, SCREEN));
}

#[test]
fn delay_needs_actual_contact_and_cannot_fire_after_retreat_change_of_target_or_sleep() {
    let mut edges = gate(Mode::Dwell);
    let (hit, p) = crossing(Edge::Right, 520.);
    let out = Point::new(200., 0.);
    edges.consider(
        hit.clone(),
        &Position::new("panel", 1800., 520.),
        SCREEN,
        out,
        0,
    );
    assert!(edges.take_ready(180).is_none());
    edges.consider(hit.clone(), &p, SCREEN, out, 200);
    assert!(edges.take_ready(379).is_none());
    assert_eq!(edges.take_ready(380), Some(hit.clone()));
    assert!(edges.take_ready(381).is_none());
    edges.consider(hit.clone(), &p, SCREEN, out, 400);
    edges.discrete(false);
    assert!(edges.take_ready(580).is_none());
    edges.consider(hit.clone(), &p, SCREEN, out, 600);
    edges.consider(
        hit.clone(),
        &Position::new("panel", 1880., 520.),
        SCREEN,
        Point::new(-39., 0.),
        701,
    );
    assert!(edges.take_ready(780).is_none());
    edges.consider(hit.clone(), &p, SCREEN, out, 800);
    let mut other = hit.clone();
    other.link = 1;
    edges.consider(other.clone(), &p, SCREEN, out, 900);
    assert!(edges.take_ready(980).is_none());
    assert_eq!(edges.take_ready(1080), Some(other));
    edges.consider(hit, &p, SCREEN, out, 1200);
    assert!(edges.take_ready(50_000).is_none());
}

#[test]
fn a_push_requires_new_outward_effort_and_the_chord_requires_the_same_live_contact() {
    let (hit, p) = crossing(Edge::Right, 520.);
    let out = Point::new(60., 0.);
    let mut push = gate(Mode::Resistance);
    assert!(push.consider(hit.clone(), &p, SCREEN, out, 0).is_none());
    push.push(Point::new(4., 0.), 5);
    push.push(Point::new(20., 40.), 10);
    push.push(Point::new(0., 0.), 20);
    assert!(push.take_ready(21).is_none());
    push.push(Point::new(6., 0.), 30);
    assert_eq!(push.take_ready(30), Some(hit.clone()));
    push.consider(hit.clone(), &p, SCREEN, out, 80);
    push.push(Point::new(-1., 0.), 81);
    push.push(out, 90);
    assert!(push.take_ready(90).is_none());
    let mut keys = gate(Mode::Shortcut);
    keys.released_chord(0);
    keys.consider(hit.clone(), &p, SCREEN, out, 1);
    assert!(keys.take_ready(1).is_none());
    keys.discrete(true);
    keys.released_chord(210);
    assert_eq!(keys.take_ready(210), Some(hit.clone()));
    keys.consider(hit.clone(), &p, SCREEN, out, 500);
    keys.released_chord(2501);
    assert!(keys.take_ready(2501).is_none());
    keys.consider(hit, &p, SCREEN, out, 2600);
    keys.rebuild(None);
    keys.released_chord(2601);
    assert!(keys.take_ready(2601).is_none());
}
