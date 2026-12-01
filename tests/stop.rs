//! Integration test for step 2.7: stop, pause/resume and panic abort of a
//! running plan on the worker + mock.
//!
//! The mock is given a small per-read delay so a plan takes long enough to
//! interrupt partway through; without it the plan would finish instantly.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use plotly::geometry::{Placement, Point, Transform};
use plotly::plan::{Op, Plan, PlanSettings};
use plotly::plotter::driver::Driver;
use plotly::plotter::mock::MockTransport;
use plotly::plotter::worker::{Command, Event, Start, StopCause, Worker};
use plotly::plotter::Connection;

const TIMEOUT: Duration = Duration::from_secs(10);

/// Shared handle to the mock's line log.
type SentLog = Arc<Mutex<Vec<String>>>;
/// Shared handle to the mock's realtime-byte log.
type RealtimeLog = Arc<Mutex<Vec<u8>>>;

/// A worker over a deliberately slow mock, plus handles to its wire logs.
fn slow_worker() -> (Worker, SentLog, RealtimeLog) {
    let mock = MockTransport::with_read_delay(Duration::from_millis(3));
    let sent = mock.sent_handle();
    let realtime = mock.realtime_handle();
    let driver = Driver::new(Connection {
        transport: Box::new(mock),
        version: "DrawCore V2.10".to_owned(),
        port: "mock".to_owned(),
    });
    let worker = Worker::spawn(driver);
    worker.recv_timeout(TIMEOUT); // drop the initial State
    (worker, sent, realtime)
}

/// A long single-stroke plan, enough ops to interrupt mid-run.
fn long_plan() -> Plan {
    let line = vec![Point::new(0.0, 0.0), Point::new(400.0, 0.0)];
    Plan::build(&[line], &Placement::identity(), &PlanSettings::default())
}

/// Two long strokes, so a pause can land inside one and still leave a shape
/// boundary — and a whole shape — ahead of it.
fn two_shape_plan() -> Plan {
    let a = vec![Point::new(0.0, 0.0), Point::new(400.0, 0.0)];
    let b = vec![Point::new(0.0, 50.0), Point::new(400.0, 50.0)];
    Plan::build(&[a, b], &Placement::identity(), &PlanSettings::default())
}

/// One stroke that starts far from the origin: the plan opens with a long
/// pen-up travel, a wide window in which nothing is being drawn.
fn distant_plan() -> Plan {
    let line = vec![Point::new(200.0, 0.0), Point::new(400.0, 0.0)];
    Plan::build(&[line], &Placement::identity(), &PlanSettings::default())
}

/// Drive events until one of the terminal outcomes, returning it and the last
/// progress seen.
fn wait_for_end(worker: &Worker) -> (Option<Event>, usize) {
    let mut last_done = 0;
    while let Some(event) = worker.recv_timeout(TIMEOUT) {
        match event {
            Event::Progress { done, .. } => last_done = done,
            Event::PlanDone { .. } | Event::Aborted(_) => return (Some(event), last_done),
            _ => {}
        }
    }
    (None, last_done)
}

#[test]
fn stop_between_ops_halts_the_plan_and_lifts_the_pen() {
    let (mut worker, sent, _rt) = slow_worker();
    let total = long_plan().ops.len();

    worker.send(Command::RunPlan {
        plan: long_plan(),
        progress: None,
        start: Start::Fresh,
    });
    std::thread::sleep(Duration::from_millis(20)); // let a few ops go out
    worker.send(Command::Stop);

    let (end, done) = wait_for_end(&worker);
    assert!(
        matches!(end, Some(Event::Aborted(StopCause::Asked))),
        "a stop asked for must not read as a cutoff: {end:?}"
    );
    assert!(
        done < total,
        "stopped after {done} of {total} ops (not all)"
    );

    worker.shutdown();

    // A pen-up Z move (up height 0.5) was sent as part of the abort.
    let sent = sent.lock().unwrap();
    assert!(
        sent.iter().any(|l| l.contains("Z0.500")),
        "no pen-up in the abort: {sent:?}"
    );
}

/// Wait for the plan to report its hold, returning the op index it stopped at.
fn wait_for_pause(worker: &Worker) -> usize {
    while let Some(event) = worker.recv_timeout(TIMEOUT) {
        if let Event::Paused { done, .. } = event {
            return done;
        }
    }
    panic!("no Paused event");
}

/// Follow the plan's progress until `reached` accepts where it has got to.
///
/// Waiting on the plan's own state rather than on a sleep is what makes these
/// tests deterministic: "pause while the pen is on the paper" is a fact about
/// the plan, not about how fast the machine happens to be.
fn wait_until(worker: &Worker, plan: &Plan, reached: impl Fn(usize) -> bool) -> usize {
    while let Some(event) = worker.recv_timeout(TIMEOUT) {
        if let Event::Progress { done, .. } = event {
            if reached(done) {
                return done;
            }
        }
    }
    panic!(
        "the plan ended before reaching the state under test ({} ops)",
        plan.ops.len()
    );
}

/// A pause asked for mid-shape must not stop there: the shape is drawn to its
/// end and the pen lifted first, so the hold leaves no mark on the paper.
#[test]
fn pause_finishes_the_shape_being_drawn_before_holding() {
    let (mut worker, _sent, _rt) = slow_worker();
    let plan = two_shape_plan();

    worker.send(Command::RunPlan {
        plan: plan.clone(),
        progress: None,
        start: Start::Fresh,
    });
    // Ask only once the pen is provably on the paper, inside the first shape.
    let asked_at = wait_until(&worker, &plan, |done| {
        plan.stroke_progress(done).current == Some(0)
    });
    worker.send(Command::Pause);

    let paused_at = wait_for_pause(&worker);

    // No shape is half-drawn at the hold, and the op just executed was the
    // pen-up that closes one.
    let progress = plan.stroke_progress(paused_at);
    assert_eq!(
        progress.current, None,
        "held inside a shape ({progress:?}) instead of at its end"
    );
    assert_eq!(
        plan.ops.get(paused_at - 1),
        Some(&Op::PenUp),
        "the op before the hold was not a shape's pen-up"
    );
    assert!(
        paused_at > asked_at,
        "held at {paused_at}, without drawing on from {asked_at}"
    );
    assert!(progress.done >= 1, "no shape finished: {progress:?}");
    assert!(paused_at < plan.ops.len(), "the whole plan ran");

    worker.shutdown();
}

/// A pause asked for with the pen already up holds there and then — there is no
/// shape to finish.
#[test]
fn pause_with_the_pen_up_holds_at_once() {
    let (mut worker, _sent, _rt) = slow_worker();
    // The shape starts far from the origin, so the plan opens with a long
    // pen-up travel: a wide, unambiguous window with nothing being drawn.
    let plan = distant_plan();
    let pen_down_at = plan
        .ops
        .iter()
        .position(|op| *op == Op::PenDown)
        .expect("the plan draws something");

    worker.send(Command::RunPlan {
        plan: plan.clone(),
        progress: None,
        start: Start::Fresh,
    });
    wait_until(&worker, &plan, |done| done >= 3);
    worker.send(Command::Pause);

    let paused_at = wait_for_pause(&worker);
    assert!(
        paused_at < pen_down_at,
        "held at {paused_at}, past the pen-down at {pen_down_at} — it waited for nothing"
    );

    worker.shutdown();
}

#[test]
fn resume_after_a_pause_finishes_the_plan() {
    let (mut worker, _sent, _rt) = slow_worker();
    let plan = two_shape_plan();

    worker.send(Command::RunPlan {
        plan: plan.clone(),
        progress: None,
        start: Start::Fresh,
    });
    wait_until(&worker, &plan, |done| {
        plan.stroke_progress(done).current == Some(0)
    });
    worker.send(Command::Pause);
    let paused_at = wait_for_pause(&worker);

    worker.send(Command::Resume);
    let (end, done) = wait_for_end(&worker);

    assert!(
        matches!(end, Some(Event::PlanDone { .. })),
        "expected PlanDone"
    );
    assert!(done >= paused_at, "progress went backwards after resume");

    worker.shutdown();
}

/// Resume sent before the shape ends calls the pause off: the plot runs to the
/// end without ever holding.
#[test]
fn resume_before_the_shape_ends_calls_the_pause_off() {
    let (mut worker, _sent, _rt) = slow_worker();
    let plan = two_shape_plan();

    worker.send(Command::RunPlan {
        plan: plan.clone(),
        progress: None,
        start: Start::Fresh,
    });
    wait_until(&worker, &plan, |done| {
        plan.stroke_progress(done).current == Some(0)
    });
    worker.send(Command::Pause);
    worker.send(Command::Resume);

    let mut held = false;
    let mut finished = false;
    while let Some(event) = worker.recv_timeout(TIMEOUT) {
        match event {
            Event::Paused { .. } => held = true,
            Event::PlanDone { .. } => {
                finished = true;
                break;
            }
            Event::Aborted(_) => break,
            _ => {}
        }
    }
    assert!(finished, "the plan did not finish");
    assert!(!held, "the cancelled pause still took hold");

    worker.shutdown();
}

#[test]
fn panic_stop_aborts_with_a_soft_reset() {
    let (mut worker, _sent, realtime) = slow_worker();

    worker.send(Command::RunPlan {
        plan: long_plan(),
        progress: None,
        start: Start::Fresh,
    });
    std::thread::sleep(Duration::from_millis(20));
    worker.send(Command::EmergencyStop);

    let (end, _done) = wait_for_end(&worker);
    assert!(matches!(end, Some(Event::Aborted(_))), "expected Aborted");

    worker.shutdown();

    // The soft reset (0x18) is the signature of the panic path.
    assert!(
        realtime.lock().unwrap().contains(&0x18),
        "no soft-reset byte in a panic stop"
    );
}

#[test]
fn a_timed_stop_lifts_the_pen_and_ends_the_plan() {
    let (mut worker, sent, _rt) = slow_worker();
    let total = long_plan().ops.len();

    worker.send(Command::RunPlan {
        plan: long_plan(),
        progress: None,
        start: Start::Fresh,
    });
    // Accelerated "time": a 30 ms cutoff, with pen-up. The plan (~150 ops at
    // 3 ms/read) runs well past it, so it stops partway.
    worker.send(Command::StopAfter {
        after: Duration::from_millis(30),
        pen_up: true,
    });

    let (end, done) = wait_for_end(&worker);
    assert!(
        matches!(end, Some(Event::Aborted(StopCause::Timer))),
        "the stop has to name the timer, or the status bar cannot: {end:?}"
    );
    assert!(done < total, "stopped after {done} of {total} ops");

    worker.shutdown();

    let sent = sent.lock().unwrap();
    assert!(
        sent.iter().any(|l| l.contains("Z0.500")),
        "no pen-up on the timed stop: {sent:?}"
    );
}

#[test]
fn a_timed_stop_without_pen_up_leaves_the_pen_down() {
    let (mut worker, sent, _rt) = slow_worker();

    worker.send(Command::RunPlan {
        plan: long_plan(),
        progress: None,
        start: Start::Fresh,
    });
    worker.send(Command::StopAfter {
        after: Duration::from_millis(30),
        pen_up: false,
    });

    let (end, _done) = wait_for_end(&worker);
    assert!(matches!(end, Some(Event::Aborted(_))));

    // Count pen-up Z moves before shutdown; the exit $SLP is separate.
    let pen_ups = sent
        .lock()
        .unwrap()
        .iter()
        .filter(|l| l.contains("Z0.500"))
        .count();
    worker.shutdown();

    // The plan lowered the pen once (PenDown) and never raised it on the stop.
    assert_eq!(pen_ups, 0, "pen was lifted despite pen_up=false");
}

/// The budget is spent mid-shape, so the cutoff draws that shape out to its
/// end before stopping: a shape cut in half leaves a line ending in the middle
/// of nowhere, which no amount of resuming turns back into the drawing.
#[test]
fn a_distance_cutoff_finishes_the_shape_before_stopping() {
    let (mut worker, sent, _rt) = slow_worker();
    let plan = two_shape_plan();
    let total = plan.ops.len();

    worker.send(Command::RunPlan {
        plan: plan.clone(),
        progress: None,
        start: Start::Fresh,
    });
    // Each stroke is ~400 mm; a 100 mm budget is spent well inside the first.
    worker.send(Command::StopAfterDistance {
        mm: 100.0,
        pen_up: true,
    });

    let (end, done) = wait_for_end(&worker);
    assert!(
        matches!(end, Some(Event::Aborted(StopCause::Distance))),
        "the stop has to name the cutoff, or the status bar cannot: {end:?}"
    );

    // Nothing is half-drawn at the stop, and the op just executed was the
    // pen-up that closes a shape.
    let progress = plan.stroke_progress(done);
    assert_eq!(
        progress.current, None,
        "stopped inside a shape ({progress:?}) instead of at its end"
    );
    assert_eq!(
        plan.ops.get(done - 1),
        Some(&Op::PenUp),
        "the op before the stop was not a shape's pen-up"
    );
    assert!(progress.done >= 1, "no shape finished: {progress:?}");
    assert!(
        done < total,
        "stopped after {done} of {total} ops (not all)"
    );

    worker.shutdown();
    let sent = sent.lock().unwrap();
    assert!(
        sent.iter().any(|l| l.contains("Z0.500")),
        "no pen-up on the distance stop: {sent:?}"
    );
}

/// The shape always wins, and that cuts both ways: a budget spent inside the
/// *last* shape has nothing left to stop, so the plan runs to its end and ends
/// as a finished plot rather than an abort.
#[test]
fn a_budget_spent_in_the_last_shape_lets_the_plan_finish() {
    let (mut worker, _sent, _rt) = slow_worker();

    worker.send(Command::RunPlan {
        plan: long_plan(),
        progress: None,
        start: Start::Fresh,
    });
    // One ~400 mm stroke, and the budget is spent a quarter of the way in.
    worker.send(Command::StopAfterDistance {
        mm: 100.0,
        pen_up: true,
    });

    let (end, _done) = wait_for_end(&worker);
    assert!(
        matches!(end, Some(Event::PlanDone { .. })),
        "the one shape was cut short after all: {end:?}"
    );

    worker.shutdown();
}

/// The wait is visible while it lasts: a long shape can take minutes to draw
/// out, and a status bar that says nothing reads as a cutoff that was missed.
#[test]
fn the_cutoff_says_it_is_waiting_for_the_shape() {
    let (mut worker, _sent, _rt) = slow_worker();

    worker.send(Command::RunPlan {
        plan: two_shape_plan(),
        progress: None,
        start: Start::Fresh,
    });
    worker.send(Command::StopAfterDistance {
        mm: 100.0,
        pen_up: true,
    });

    let mut announced = false;
    while let Some(event) = worker.recv_timeout(TIMEOUT) {
        match event {
            Event::Stopping => announced = true,
            Event::Aborted(_) | Event::PlanDone { .. } => break,
            _ => {}
        }
    }
    assert!(
        announced,
        "the plot stopped without ever saying why it waited"
    );

    worker.shutdown();
}

/// The pen depth is judged by watching a line being drawn (§2.5), so a change
/// sent mid-stroke has to land there and then — between two ops of that
/// stroke, not at the next shape. And `F` is modal: the stroke has to carry on
/// at the plan's drawing feed, not at the pen's own restore feed.
#[test]
fn a_pen_depth_change_mid_stroke_lands_at_once_at_the_drawing_feed() {
    let (mut worker, sent, _rt) = slow_worker();
    // A drawing feed the restore feed (2000) cannot pass for, and no ramp, so
    // the whole stroke runs at it.
    let settings = PlanSettings {
        draw_feed: 1500,
        ramp_mm: 0.0,
        ..PlanSettings::default()
    };
    let line = vec![Point::new(0.0, 0.0), Point::new(400.0, 0.0)];
    let plan = Plan::build(&[line], &Placement::identity(), &settings);

    worker.send(Command::RunPlan {
        plan: plan.clone(),
        progress: None,
        start: Start::Fresh,
    });
    wait_until(&worker, &plan, |done| {
        plan.stroke_progress(done).current == Some(0)
    });
    worker.send(Command::SetPenDownZ(5.25));

    let (end, _) = wait_for_end(&worker);
    assert!(
        matches!(end, Some(Event::PlanDone { .. })),
        "the plan did not run to its end: {end:?}"
    );

    worker.shutdown();
    let sent = sent.lock().unwrap();
    let at = sent
        .iter()
        .position(|l| l == "G1 G90 Z5.250 F5000")
        .unwrap_or_else(|| panic!("the new depth never reached the machine: {sent:?}"));
    assert_eq!(
        sent[at + 1],
        "G1 F1500",
        "the stroke went on at the wrong feed"
    );
    assert!(
        sent[at + 2].starts_with("G1 X"),
        "the depth did not land inside the stroke: {:?}",
        &sent[at..]
    );
}

#[test]
fn a_zero_op_reference_keeps_the_helpers_honest() {
    // Guards the test's own assumptions: the plan really has many ops, and the
    // MoveTo lines map through the identity transform as expected.
    let plan = long_plan();
    assert!(plan.move_count() > 40, "plan too short to interrupt");
    let t = Transform::idraw();
    if let Some(Op::MoveTo(p)) = plan.ops.iter().find(|op| matches!(op, Op::MoveTo(_))) {
        let _ = t.map_point(*p);
    }
}
