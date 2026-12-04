//! The plotter worker: a dedicated thread that owns the [`Driver`] and talks to
//! the board, driven by a channel of [`Command`]s and reporting [`Event`]s.
//! DESIGN.org §4 / step 2.4.
//!
//! `serialport` is blocking, so all board I/O lives off the UI thread. The app
//! never touches the transport directly — it sends commands and reacts to
//! events, which keeps the TUI responsive while `$H` or a long plan runs.

use std::ops::ControlFlow;
use std::sync::mpsc::{self, Receiver, Sender, TryRecvError};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use crate::geometry::Point;
use crate::job::ProgressWriter;
use crate::plan::{Op, Plan};
use crate::ui::fmt_duration;

use super::driver::{Driver, DriverError, Pen};

/// A request from the app to the worker.
#[derive(Debug)]
pub enum Command {
    PenUp,
    PenDown,
    PenToggle,
    /// Change how deep the pen goes, in machine Z (§2.5). Larger is *lower*.
    SetPenDownZ(f32),
    Home,
    DisableMotors,
    /// Jog by a logical delta in mm (right = +X, up the page = +Y).
    Jog {
        dx_mm: f64,
        dy_mm: f64,
    },
    /// Send a raw line typed in the console.
    Raw(String),
    /// Draw a plan, checkpointing progress through `progress` if given. Unless
    /// it starts [`Start::Fresh`], the machine is put back at the starting op
    /// first — travel to the point, restore the pen, and home beforehand only
    /// when the position cannot be vouched for. See [`Start`].
    RunPlan {
        plan: Plan,
        progress: Option<ProgressWriter>,
        start: Start,
    },
    /// Trace an outline with the pen up, at `feed` mm/min — the `f` frame,
    /// which shows the operator where the drawing will land before any ink is
    /// committed to the paper (step 5.3).
    Frame {
        outline: Vec<Point>,
        feed: u32,
    },
    /// Panic abort: pen up, then soft reset (also aborts a running plan).
    EmergencyStop,
    /// Stop drawing the current plan (pen up), keep the connection.
    Stop,
    /// Pause the running plan. It takes effect at the end of the shape being
    /// drawn: the plan's own closing pen-up runs first, so the hold leaves the
    /// pen off the paper and no mark behind (§9).
    Pause,
    /// Resume a paused plan — or call off a pause that has not engaged yet.
    Resume,
    /// Stop the running plan `after` has elapsed, lifting the pen if `pen_up`.
    /// A safety cutoff; acts on the next op boundary once the time is up (§9).
    StopAfter {
        after: Duration,
        pen_up: bool,
    },
    /// Stop the running plan once `mm` of travel is done, lifting the pen if
    /// `pen_up`. A distance safety cutoff, sibling of [`Command::StopAfter`].
    StopAfterDistance {
        mm: f64,
        pen_up: bool,
    },
    /// Finish and let the thread exit.
    Shutdown,
}

/// Where a [`Command::RunPlan`] begins — and, just as much, what the machine
/// has to do before the first op can be sent.
///
/// The three cases differ only in what is known about the carriage. Absolute
/// coordinates make the ops themselves safe to re-send from anywhere (§6); what
/// they cannot tell us is whether the head is where the plan left it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Start {
    /// From the top of the plan.
    Fresh,
    /// Carry on from `index` in the same session that stopped there — a cutoff,
    /// or a plan the operator stopped and then asked to continue. The position
    /// is still known, so **nothing is homed**: the head travels back to the
    /// op's point (a no-op if it never left), the pen goes back to where the
    /// plan had it, and the rest is sent. Homing here would drive the head to
    /// the far corner for ~25 s and come back for nothing.
    Carry { index: usize },
    /// Resume `index` from a position nobody can vouch for — a restart, a
    /// crash, a power cut. `$H` first for a firm origin from the endstops, then
    /// travel to the point and restore the pen (§3.4).
    Resume { index: usize },
}

/// A snapshot of what the worker knows, shipped whenever it changes.
#[derive(Debug, Clone)]
pub struct MachineState {
    pub version: String,
    pub port: String,
    pub pen: Pen,
    pub position: Point,
    /// Whether `position` still describes the carriage: false once the steppers
    /// have been released, true again after homing (§2.4).
    pub position_trusted: bool,
}

/// Why a plan ended before its last op. The operator reads the reason on
/// screen, and a cutoff that fired is one the app then disarms: an armed
/// cutoff re-arms itself on every start, so without this a forgotten `t`/`m`
/// stops every restart at the same distance and looks like a machine fault.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopCause {
    /// Asked for: `Stop`, the panic stop, a shutdown, or an op that failed.
    Asked,
    /// The armed safety timer ran out (§9).
    Timer,
    /// The armed distance cutoff spent its travel budget (§9).
    Distance,
}

/// Something the worker wants the app to know.
#[derive(Debug, Clone)]
pub enum Event {
    /// A long operation started; the string labels it for the status bar.
    Busy(String),
    /// An operation finished; carries the fresh machine snapshot (implies idle).
    State(MachineState),
    /// Progress through the current plan: ops done, distance travelled and time
    /// elapsed so far. One per executed op.
    Progress {
        done: usize,
        total: usize,
        distance_mm: f64,
        elapsed_secs: f64,
    },
    /// A pause was asked for mid-shape; the plan keeps drawing until the shape
    /// ends. Sent so the UI can say why the plot has not stopped yet.
    Pausing,
    /// The distance cutoff spent its budget mid-shape; the plan keeps drawing
    /// until the shape ends. Sibling of [`Event::Pausing`], and separate from
    /// it because "stopping" and "pausing" are not the same promise.
    Stopping,
    /// The plan is paused at `done`/`total`, pen up at a shape boundary.
    Paused { done: usize, total: usize },
    /// The plan finished on its own, after `elapsed_secs` of drawing.
    ///
    /// The clock starts when the plan does — after any resume preamble — so on
    /// a resumed job this is the time of *this* run, not of the whole drawing.
    /// Wall time across a pause is not the plot's time; it is however long the
    /// operator was away.
    ///
    /// `motors_released` says whether the steppers were let go at the end. They
    /// normally are, and then the machine position is only trustworthy until
    /// somebody moves the carriage — which the operator has to be told, since
    /// the next plot takes its origin from where the head is (§2.4 C).
    ///
    /// `homed` says whether the head made it back to the home corner (`$H`)
    /// after the drawing, which a finished plan always tries.
    PlanDone {
        elapsed_secs: f64,
        homed: bool,
        motors_released: bool,
    },
    /// The plan was stopped or aborted before the end; `StopCause` says by
    /// what, so the status bar can name it rather than just say "stopped".
    Aborted(StopCause),
    /// A command failed. Also logged; surfaced so the UI can flag it.
    Error(String),
}

/// Handle to a running worker: send commands, receive events, join on exit.
pub struct Worker {
    commands: Sender<Command>,
    events: Receiver<Event>,
    join: Option<JoinHandle<()>>,
}

impl Worker {
    /// Move `driver` onto a new thread and start serving commands.
    pub fn spawn(driver: Driver) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<Command>();
        let (evt_tx, evt_rx) = mpsc::channel::<Event>();
        let join = thread::Builder::new()
            .name("plotter".to_owned())
            .spawn(move || run(driver, &cmd_rx, &evt_tx))
            .expect("spawning the plotter thread");
        Self {
            commands: cmd_tx,
            events: evt_rx,
            join: Some(join),
        }
    }

    /// Queue a command; fails only if the worker thread is gone.
    pub fn send(&self, command: Command) {
        if self.commands.send(command).is_err() {
            tracing::error!("plotter thread is gone; command dropped");
        }
    }

    /// Non-blocking event drain for the UI loop.
    pub fn try_event(&self) -> Option<Event> {
        self.events.try_recv().ok()
    }

    /// Block up to `timeout` for the next event. Used by tests; the UI loop
    /// polls with [`Worker::try_event`] instead.
    pub fn recv_timeout(&self, timeout: std::time::Duration) -> Option<Event> {
        self.events.recv_timeout(timeout).ok()
    }

    /// Ask the thread to finish and wait for it (called on quit).
    pub fn shutdown(&mut self) {
        let _ = self.commands.send(Command::Shutdown);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

/// The worker loop: greet with a state snapshot, then serve commands until
/// shutdown or the command channel closes.
fn run(mut driver: Driver, commands: &Receiver<Command>, events: &Sender<Event>) {
    emit(events, Event::State(snapshot(&driver)));

    // A plan that was replaced while paused hands its successor back here, so
    // the loop runs that instead of blocking on a `recv` it has already had.
    let mut pending: Option<Command> = None;
    loop {
        let command = match pending.take() {
            Some(command) => command,
            None => match commands.recv() {
                Ok(command) => command,
                Err(_) => break,
            },
        };
        match command {
            Command::Shutdown => break,
            // A plan can absorb a Shutdown between ops; when it does, honour it
            // here too instead of looping back to a `recv` that would block.
            Command::RunPlan {
                plan,
                progress,
                start,
            } => {
                let flow = run_plan(
                    &mut driver,
                    &plan,
                    start,
                    progress.as_ref(),
                    commands,
                    events,
                );
                match flow {
                    ControlFlow::Break(()) => break,
                    ControlFlow::Continue(next) => pending = next,
                }
            }
            // Like a plan, the frame is a long motion that must stay
            // interruptible, so it gets the same between-moves treatment.
            Command::Frame { outline, feed } => {
                let flow = run_frame(&mut driver, &outline, feed, commands, events);
                if flow.is_break() {
                    break;
                }
            }
            other => {
                run_one(&mut driver, other, events);
                emit(events, Event::State(snapshot(&driver)));
            }
        }
    }

    // Leave the machine safe on exit: release the steppers (user request). The
    // carriage can then be moved by hand; the next session re-homes anyway.
    if let Err(err) = driver.disable_motors() {
        tracing::warn!(%err, "could not disable motors on exit");
    }
    tracing::info!("plotter thread exiting");
}

/// Execute a single non-plan command, reporting a failure as an event.
fn run_one(driver: &mut Driver, command: Command, events: &Sender<Event>) {
    let (label, result): (&str, Result<(), DriverError>) = match command {
        Command::SetPenDownZ(z) => ("pen depth", driver.set_pen_down_z(z)),
        // The operator's own reflex when the nib is on the paper. A no-op
        // because the app believes it is already up is the one answer that
        // must not happen here.
        Command::PenUp => ("pen up", driver.force_pen_up()),
        Command::PenDown => ("pen down", driver.pen_down()),
        Command::PenToggle => ("pen", driver.toggle_pen()),
        Command::Home => {
            emit(events, Event::Busy("homing".to_owned()));
            ("homing", driver.home())
        }
        Command::DisableMotors => ("disabling motors", driver.disable_motors()),
        Command::Jog { dx_mm, dy_mm } => ("jog", driver.jog(dx_mm, dy_mm)),
        Command::EmergencyStop => {
            emit(events, Event::Busy("emergency stop".to_owned()));
            ("emergency stop", driver.emergency_stop())
        }
        // Stop while idle just makes sure the pen is up.
        Command::Stop => ("stop", driver.pen_up()),
        Command::Raw(line) => {
            emit(events, Event::Busy("sending".to_owned()));
            match driver.send_raw(&line) {
                Ok(replies) => {
                    tracing::info!(%line, reply = %replies.join(" | "), "console");
                    ("console", Ok(()))
                }
                Err(err) => ("console", Err(err)),
            }
        }
        // Pause/Resume/StopAfter only mean something during a plan; ignore here.
        // RunPlan/Frame/Shutdown are handled by the loop, never reach here.
        Command::Pause
        | Command::Resume
        | Command::StopAfter { .. }
        | Command::StopAfterDistance { .. }
        | Command::RunPlan { .. }
        | Command::Frame { .. }
        | Command::Shutdown => ("", Ok(())),
    };
    if let Err(err) = result {
        tracing::error!(%err, "{label} failed");
        emit(events, Event::Error(err.to_string()));
    }
}

/// How long the host may take between one `ok` and the next line before the
/// board's planner runs dry and the machine stops.
///
/// Waiting for `ok` is *not* part of this: that is the board setting the tempo,
/// since Grbl withholds it while the planner is full. What starves the buffer is
/// the gap after it — and a machine that stops with the pen on the paper leaves
/// a dot, 298 ms of it being visible already (§2.7). The planner holds ~16
/// blocks, which on 1 mm segments at `draw_feed` 2000 is roughly half a second
/// of drawing, so 200 ms is worth knowing about and rare enough not to fill the
/// log.
const HOST_LAG_WARN: Duration = Duration::from_millis(200);

/// What to blame for a host lag. The progress write is the one thing in that gap
/// that touches the outside world; anything else means the thread simply was not
/// running while the machine was waiting.
fn blame_for(lag: Duration, disk: Duration) -> &'static str {
    match disk.as_secs_f64() >= lag.as_secs_f64() / 2.0 {
        true => "progress write",
        false => "thread not scheduled",
    }
}

/// Draw a whole plan op by op, checking for a stop between ops.
///
/// Returns [`ControlFlow::Break`] when it consumed a `Shutdown` (or the channel
/// closed), so the caller ends the thread instead of blocking on the next recv.
fn run_plan(
    driver: &mut Driver,
    plan: &Plan,
    start: Start,
    progress: Option<&ProgressWriter>,
    commands: &Receiver<Command>,
    events: &Sender<Event>,
) -> ControlFlow<(), Option<Command>> {
    let total = plan.ops.len();
    let start_index = match start {
        Start::Fresh => 0,
        Start::Carry { index } | Start::Resume { index } => index,
    };

    // Not from the top: travel to the stop point and restore the pen before
    // continuing from `start_index` (§6). Absolute coordinates make this safe —
    // the ops we re-send land in exactly the same place. Only a resume from a
    // position nobody can vouch for homes first; carrying on inside the session
    // that stopped there already knows where the head is.
    if start_index > 0 {
        let home = matches!(start, Start::Resume { .. });
        if let Err(err) = resume_to(driver, plan, start_index, events, home) {
            tracing::error!(%err, "resume preamble failed");
            emit(events, Event::Error(err.to_string()));
            emit(events, Event::State(snapshot(driver)));
            return ControlFlow::Continue(None);
        }
    }
    emit(events, Event::Busy("drawing".to_owned()));

    // Safety cutoffs, armed mid-plan and checked each boundary: a deadline
    // (`StopAfter`) and a travel budget in mm (`StopAfterDistance`).
    let mut cutoff: Option<(Instant, bool)> = None;
    let mut distance_cutoff: Option<(f64, bool)> = None;
    // A pause asked for but not yet engaged — see the shape-boundary check below.
    let mut pause_pending = false;
    // The distance budget is spent and the cutoff is waiting for the shape
    // being drawn to end. Only tracked so the "stopping" event is sent once.
    let mut distance_pending = false;
    // Where the drawing stops needing a stop: past the last pen-down there is
    // no shape left to cut short, only the plan's tail (a feed reset, a last
    // travel). Found once here rather than scanned at every boundary.
    let last_pen_down = plan.ops.iter().rposition(|op| *op == Op::PenDown);
    // Live metrics reported with each Progress event.
    let started = Instant::now();
    // How long the plan has spent held at a pause. Subtracted from the clock
    // and added back to the safety timer, because neither measures the time the
    // operator spends standing at a stopped machine — see the hold below.
    let mut paused_for = Duration::ZERO;
    let mut distance_mm = 0.0_f64;
    // When the last op was acknowledged, and how long the progress write after
    // it took — read at the next op to size the gap the board was left in.
    let mut host_gap: Option<(Instant, Duration)> = None;

    for (index, op) in plan.ops.iter().enumerate().skip(start_index) {
        // A stop/pause only has to land on an op boundary (short ops keep it
        // snappy). `index` is the count already drawn — the resume checkpoint.
        match commands.try_recv() {
            Ok(Command::StopAfter { after, pen_up }) => {
                tracing::info!(?after, pen_up, "timed stop armed");
                cutoff = Some((Instant::now() + after, pen_up));
            }
            Ok(Command::StopAfterDistance { mm, pen_up }) => {
                tracing::info!(mm, pen_up, "distance stop armed");
                distance_cutoff = Some((distance_mm + mm, pen_up));
            }
            Ok(Command::Pause) => {
                if !pause_pending {
                    pause_pending = true;
                    if driver.pen() == Pen::Down {
                        tracing::info!(done = index, "pause requested; finishing the shape first");
                        emit(events, Event::Pausing);
                    }
                }
            }
            // Resume before the hold engages calls the pause off; the plot
            // never stops and nothing on the paper knows about it.
            Ok(Command::Resume) => {
                if pause_pending {
                    tracing::info!(done = index, "pause cancelled before the shape ended");
                    pause_pending = false;
                    emit(events, Event::Busy("drawing".to_owned()));
                }
            }
            Ok(command) => match handle_interrupt(driver, command, index, total, events) {
                Interrupt::Continue => {}
                Interrupt::Stopped => {
                    checkpoint(progress, index, total, driver);
                    return ControlFlow::Continue(None);
                }
                Interrupt::Shutdown => {
                    checkpoint(progress, index, total, driver);
                    return ControlFlow::Break(());
                }
                // `handle_interrupt` never hands over; only a hold does.
                Interrupt::Handover(command) => {
                    checkpoint(progress, index, total, driver);
                    return ControlFlow::Continue(Some(*command));
                }
            },
            Err(TryRecvError::Disconnected) => {
                abort(driver, events);
                checkpoint(progress, index, total, driver);
                return ControlFlow::Break(());
            }
            Err(TryRecvError::Empty) => {}
        }

        // The pause engages only with the pen up. Asked for mid-shape it waits
        // here, boundary after boundary, until the plan's own closing `PenUp`
        // has run — so the shape is finished and the pen is off the paper
        // before anything stops (user request; §9).
        if pause_pending && driver.pen() == Pen::Up {
            pause_pending = false;
            let held = Instant::now();
            // `hold` writes its own, exact checkpoint; checkpointing again on
            // the way out would only push the committed index back.
            match hold(driver, index, total, progress, commands, events) {
                Interrupt::Continue => {}
                Interrupt::Stopped => return ControlFlow::Continue(None),
                Interrupt::Shutdown => return ControlFlow::Break(()),
                Interrupt::Handover(command) => return ControlFlow::Continue(Some(*command)),
            }
            // Time at a paused machine is not drawing time, and the safety
            // cutoff exists to bound how long the machine draws *unattended*
            // (§9) — a pause is the opposite of unattended. Without giving the
            // budget back, any pause longer than the timer spends it whole, and
            // the resume then stops on its very first boundary: the log says
            // the plan resumed and the pen never moves again.
            let held = held.elapsed();
            paused_for += held;
            if let Some((deadline, _)) = cutoff.as_mut() {
                *deadline += held;
            }
            // A hold is not the host being slow: the pen is up and nothing is
            // waiting on us. Without this the first op after a pause would
            // report the whole pause as a stall.
            host_gap = None;
        }

        // Either cutoff only has to fire by the next boundary once it is due.
        if let Some(pen_up) = cutoff_fired(cutoff, Instant::now()) {
            tracing::info!(done = index, pen_up, "timed stop");
            stop_plan(driver, events, pen_up, StopCause::Timer);
            checkpoint(progress, index, total, driver);
            return ControlFlow::Continue(None);
        }
        // The distance cutoff finishes the shape it is drawing before it stops
        // (user request; §9). Cutting a shape in half leaves a line that ends
        // in the middle of nowhere and a blob where the pen came up — and the
        // half-drawn shape cannot be resumed into anything but that. So the
        // budget being spent only *arms* the stop; the plan's own `PenUp` at
        // the end of the shape is what lets it take.
        //
        // Inside the *last* shape that leaves nothing to stop, and stopping
        // anyway would end a finished drawing as an abort: no "done in …", no
        // motors released, and a job one tail op short of complete, which the
        // next start would offer to resume. So the cutoff stands down there and
        // lets the plan end properly.
        let shapes_left = last_pen_down.is_some_and(|last| index <= last);
        if let Some((budget, pen_up)) = distance_cutoff {
            if distance_mm >= budget && shapes_left {
                if driver.pen() == Pen::Down {
                    if !distance_pending {
                        distance_pending = true;
                        tracing::info!(
                            done = index,
                            distance_mm,
                            "distance budget spent; finishing the shape first"
                        );
                        emit(events, Event::Stopping);
                    }
                } else {
                    tracing::info!(done = index, distance_mm, pen_up, "distance stop");
                    stop_plan(driver, events, pen_up, StopCause::Distance);
                    checkpoint(progress, index, total, driver);
                    return ControlFlow::Continue(None);
                }
            }
        }

        // How long the board was left without work since the last `ok`, and
        // what the host did with that time. A plot is hours of ops and one
        // stall is enough to put a blob on the paper, so the machine has to say
        // when it happened and where — hunting it afterwards on the sheet is
        // how §2.9 lost three days.
        if let Some((since_ok, disk)) = host_gap {
            let lag = since_ok.elapsed();
            if lag >= HOST_LAG_WARN {
                tracing::warn!(
                    done = index,
                    pen_down = driver.pen() == Pen::Down,
                    lag_ms = lag.as_millis(),
                    disk_ms = disk.as_millis(),
                    blame = blame_for(lag, disk),
                    "the planner was left without work long enough for the machine to stop"
                );
            }
        }

        let before = driver.position();
        if let Err(err) = apply(driver, op) {
            tracing::error!(%err, done = index, "plan op failed");
            emit(events, Event::Error(err.to_string()));
            abort(driver, events);
            checkpoint(progress, index, total, driver);
            return ControlFlow::Continue(None);
        }
        // The board has the op and answered; from here the clock is ours.
        let acknowledged = Instant::now();
        let after = driver.position();
        distance_mm += (after.x - before.x).hypot(after.y - before.y);

        let sent = index + 1;
        emit(
            events,
            Event::Progress {
                done: sent,
                total,
                distance_mm,
                elapsed_secs: started.elapsed().saturating_sub(paused_for).as_secs_f64(),
            },
        );
        let disk = Instant::now();
        checkpoint(progress, sent, total, driver);
        host_gap = Some((acknowledged, disk.elapsed()));
    }

    // The last ops are only *queued* when the loop ends — `ok` means queued,
    // not drawn (§15.1) — so the machine is still finishing the drawing here.
    // Wait for it, so "done" means the pen has actually stopped and the time
    // the note reports is the time the drawing took.
    emit(events, Event::Busy("finishing".to_owned()));
    if let Err(err) = driver.drain() {
        tracing::warn!(%err, "could not drain at the end of the plan");
    }

    let elapsed_secs = started.elapsed().saturating_sub(paused_for).as_secs_f64();
    // `secs` stays for the arithmetic (it is what the estimate gets calibrated
    // against), but nobody reads `secs=8912.829156799` as a duration — an A0
    // plot runs for hours, and an unattended one can run past a day — so the
    // spelled-out time goes beside it, same wording as the note on screen.
    tracing::info!(
        ops = total,
        secs = elapsed_secs,
        took = %fmt_duration(elapsed_secs),
        "plan done"
    );
    if let Some(writer) = progress {
        let pos = driver.position();
        if let Err(err) = writer.finish(total, [pos.x, pos.y]) {
            tracing::warn!(%err, "final progress write failed");
        }
    }

    // Park the head at the home corner (user request): the finished sheet
    // comes off a bed with the carriage out of the way, and the machine starts
    // the next session from where `$H` would put it anyway. `home` lifts the
    // pen and drains first, so the last shape is down before anything moves.
    // A homing that fails is not a failed plot — the drawing is on the paper —
    // so it only costs the note its "back home".
    emit(events, Event::Busy("homing".to_owned()));
    let homed = match driver.home() {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(%err, "could not home after the plan");
            false
        }
    };

    // Release the steppers now the drawing is down (user request). A finished
    // plot can sit on the bed for hours before anyone comes back — the log had
    // one finish at 05:58 and the coils still energised at 09:28 — and there is
    // nothing left for them to hold in place. The `drain` above is what makes
    // this safe: cutting the power with a full planner buffer would abandon the
    // last shape.
    //
    // The cost is the machine position: a released carriage can be pushed by
    // hand, so what we know about `MPos` is only good until someone does
    // (§2.4). `PlanDone` carries that out to the status bar rather than letting
    // the next `enter` quietly place a drawing from a stale origin.
    //
    // Only on a plan that ran to its end. A stop, a cutoff or a panic is a plot
    // somebody means to resume or reposition, and those need the position.
    let motors_released = match driver.disable_motors() {
        Ok(()) => true,
        Err(err) => {
            tracing::warn!(%err, "could not release the motors after the plan");
            false
        }
    };

    emit(
        events,
        Event::PlanDone {
            elapsed_secs,
            homed,
            motors_released,
        },
    );
    emit(events, Event::State(snapshot(driver)));
    ControlFlow::Continue(None)
}

/// Trace `outline` with the pen up: the frame that shows where a drawing will
/// land (step 5.3). Nothing is drawn and nothing is checkpointed — this is a
/// look, not a job.
///
/// On an A0 the frame is metres of travel, so it stays interruptible between
/// moves exactly as a plan does.
fn run_frame(
    driver: &mut Driver,
    outline: &[Point],
    feed: u32,
    commands: &Receiver<Command>,
    events: &Sender<Event>,
) -> ControlFlow<()> {
    emit(events, Event::Busy("framing".to_owned()));
    tracing::info!(corners = outline.len(), feed, "tracing the frame");

    let prepare = driver.pen_up().and_then(|()| driver.set_feed(feed));
    if let Err(err) = prepare {
        tracing::error!(%err, "could not lift the pen for the frame");
        emit(events, Event::Error(err.to_string()));
        emit(events, Event::State(snapshot(driver)));
        return ControlFlow::Continue(());
    }

    for (index, corner) in outline.iter().enumerate() {
        match commands.try_recv() {
            Ok(command) => match handle_interrupt(driver, command, index, outline.len(), events) {
                Interrupt::Continue => {}
                Interrupt::Stopped => return ControlFlow::Continue(()),
                Interrupt::Shutdown => return ControlFlow::Break(()),
                // A frame never pauses, so nothing can hand over out of one.
                Interrupt::Handover(_) => return ControlFlow::Continue(()),
            },
            Err(TryRecvError::Disconnected) => return ControlFlow::Break(()),
            Err(TryRecvError::Empty) => {}
        }
        if let Err(err) = driver.move_to(*corner) {
            tracing::error!(%err, corner = index, "frame move failed");
            emit(events, Event::Error(err.to_string()));
            break;
        }
    }

    tracing::info!("frame done");
    emit(events, Event::State(snapshot(driver)));
    ControlFlow::Continue(())
}

/// Re-establish the machine at `start_index` before continuing: home when the
/// position cannot be vouched for, travel to the last drawn point with the pen
/// up, then restore the pen and feed. The op at `start_index` runs normally
/// afterwards, and since coordinates are absolute, re-sending it lands in the
/// same place (§6, idempotent).
///
/// `home` is what separates the two callers ([`Start`]): a job picked up after
/// a restart has nothing but a number in a file, while a plot carried on in the
/// session that stopped it knows exactly where its head is — and homing it
/// would be a minute of travel to the far corner and back for nothing.
fn resume_to(
    driver: &mut Driver,
    plan: &Plan,
    start_index: usize,
    events: &Sender<Event>,
    home: bool,
) -> Result<(), DriverError> {
    let state = ResumeState::at(plan, start_index);
    tracing::info!(
        from = start_index,
        x = state.pos.x,
        y = state.pos.y,
        pen_down = state.pen_down,
        home,
        "resuming"
    );

    // Both stages are named, because both are long and neither looks like
    // drawing: homing takes ~25 s on this machine and drives the head to the
    // far corner, and the travel back can cross the whole sheet. Under one
    // "resuming" label that is a minute of a screen that says nothing.
    if home {
        emit(events, Event::Busy("resuming: homing".to_owned()));
        driver.home()?; // firm origin from the endstops (§2.4)
    }
    emit(
        events,
        Event::Busy(match home {
            true => format!("resuming: travelling to op {start_index}"),
            false => format!("carrying on from op {start_index}"),
        }),
    );
    // Forced, not assumed: this is the one place where a wrong belief about the
    // pen writes a line across the whole drawing (the travel below, and the
    // homing above it).
    driver.force_pen_up()?;
    driver.set_feed(RESUME_TRAVEL_FEED)?;
    driver.move_to(state.pos)?; // travel to the stop point, pen up
    if state.pen_down {
        driver.pen_down()?;
        if let Some(feed) = state.feed {
            driver.set_feed(feed)?;
        }
    }
    Ok(())
}

/// The machine state a plan reaches just before its op `index`: where the head
/// is, whether the pen is down, and the active feed. Reconstructed by replaying
/// the ops before `index` (they are absolute, so this is exact).
struct ResumeState {
    pos: Point,
    pen_down: bool,
    feed: Option<u32>,
}

impl ResumeState {
    fn at(plan: &Plan, index: usize) -> Self {
        let mut state = ResumeState {
            pos: Point::new(0.0, 0.0),
            pen_down: false,
            feed: None,
        };
        for op in plan.ops.iter().take(index) {
            match op {
                Op::MoveTo(p) => state.pos = *p,
                Op::PenDown => state.pen_down = true,
                Op::PenUp => state.pen_down = false,
                Op::SetFeed(f) => state.feed = Some(*f),
                Op::Dwell(_) => {}
            }
        }
        state
    }
}

/// Feed for the pen-up approach travel when resuming, mm/min.
const RESUME_TRAVEL_FEED: u32 = 5000;

/// Atomically checkpoint progress, if a writer is attached. `sent` is the count
/// of ops acknowledged; the writer lags it by the planner depth (§6).
fn checkpoint(progress: Option<&ProgressWriter>, sent: usize, total: usize, driver: &Driver) {
    let Some(writer) = progress else { return };
    let pos = driver.position();
    let pen_down = driver.pen() == Pen::Down;
    if let Err(err) = writer.checkpoint(sent, total, [pos.x, pos.y], pen_down) {
        tracing::warn!(%err, "progress checkpoint failed");
    }
}

/// Checkpoint the exact op index reached, for a plan whose buffer is drained.
fn commit_drained(progress: Option<&ProgressWriter>, index: usize, total: usize, driver: &Driver) {
    let Some(writer) = progress else { return };
    let pos = driver.position();
    let pen_down = driver.pen() == Pen::Down;
    if let Err(err) = writer.commit_drained(index, total, [pos.x, pos.y], pen_down) {
        tracing::warn!(%err, "pause checkpoint failed");
    }
}

/// Outcome of a command received mid-plan.
enum Interrupt {
    /// Keep drawing.
    Continue,
    /// Stop this plan; keep serving other commands.
    Stopped,
    /// End the worker thread.
    Shutdown,
    /// Abandon this plan and let the worker loop run this command instead.
    /// Boxed because `Command` carries a whole `Plan`.
    Handover(Box<Command>),
}

/// Act on a command that arrived between ops. Pause is not handled here — it
/// waits for a shape boundary, which only the plan loop can see.
fn handle_interrupt(
    driver: &mut Driver,
    command: Command,
    done: usize,
    total: usize,
    events: &Sender<Event>,
) -> Interrupt {
    match command {
        Command::Stop => {
            tracing::info!(done, total, "plan stopped");
            abort(driver, events);
            Interrupt::Stopped
        }
        Command::EmergencyStop => {
            tracing::warn!(done, total, "plan aborted (panic)");
            emergency_stop(driver, events);
            Interrupt::Stopped
        }
        Command::Shutdown => {
            abort(driver, events);
            Interrupt::Shutdown
        }
        // The one manual control that belongs *in* a plot: the pen depth can
        // only be judged by watching a line being drawn (§2.5), and the next
        // pen-down can be a whole shape away. Dropping it here left the status
        // bar showing a Z the machine never got.
        Command::SetPenDownZ(z) => match driver.set_pen_down_z(z) {
            Ok(()) => Interrupt::Continue,
            // Same as a failed plan op: the Z line may have gone through and
            // the feed restore not, and drawing on at the Z feed is worse than
            // stopping.
            Err(err) => {
                tracing::error!(%err, done, "pen depth change failed mid-plan");
                emit(events, Event::Error(err.to_string()));
                abort(driver, events);
                Interrupt::Stopped
            }
        },
        // Anything else is a no-op mid-plan.
        _ => Interrupt::Continue,
    }
}

/// Hold a plan at a shape boundary and block until resumed, stopped or shut
/// down. The pen is up here, so the hold can last as long as it likes without
/// leaving a mark.
///
/// The checkpoint taken is the exact one, which is the whole point of pausing
/// at a boundary: [`Driver::drain`] waits for the machine to really finish, so
/// a resume — this session or after a restart — carries on with the next shape
/// instead of redrawing the tail of the last one.
fn hold(
    driver: &mut Driver,
    done: usize,
    total: usize,
    progress: Option<&ProgressWriter>,
    commands: &Receiver<Command>,
    events: &Sender<Event>,
) -> Interrupt {
    match driver.drain() {
        Ok(()) => commit_drained(progress, done, total, driver),
        Err(err) => {
            tracing::warn!(%err, "could not drain before the hold; keeping the lagging checkpoint");
        }
    }
    tracing::info!(done, total, "plan paused at a shape boundary, pen up");
    emit(events, Event::Paused { done, total });

    while let Ok(command) = commands.recv() {
        match command {
            Command::Resume => {
                tracing::info!(done, total, "plan resumed");
                emit(events, Event::Busy("drawing".to_owned()));
                return Interrupt::Continue;
            }
            Command::Stop => {
                tracing::info!(done, total, "paused plan stopped");
                abort(driver, events);
                return Interrupt::Stopped;
            }
            Command::EmergencyStop => {
                tracing::warn!(done, total, "paused plan aborted (panic)");
                emergency_stop(driver, events);
                return Interrupt::Stopped;
            }
            Command::Shutdown => {
                abort(driver, events);
                return Interrupt::Shutdown;
            }
            // A plan or a frame asked for while held ends the pause and is run
            // by the worker loop instead. Dropping it here is what made
            // `enter` at a paused machine do nothing at all: the app said
            // "starting plot" and opened a job, and the command died in this
            // match while the carriage stood still.
            command @ (Command::RunPlan { .. } | Command::Frame { .. }) => {
                tracing::info!(done, total, "paused plan replaced by a new one");
                return Interrupt::Handover(Box::new(command));
            }
            // A second Pause is already satisfied; the cutoffs belong to the
            // plan that is held and are re-armed by the app on the next start.
            Command::Pause | Command::StopAfter { .. } | Command::StopAfterDistance { .. } => {}
            // Everything else is manual machine control, and a pause is
            // exactly when the operator reaches for it — change the pen, jog
            // clear of the paper, look at a raw reply. Held commands used to
            // vanish here, which read as a dead keyboard.
            manual => {
                run_one(driver, manual, events);
                emit(events, Event::State(snapshot(driver)));
                // The status line is owned by the plan while it runs, so say
                // again that we are still holding.
                emit(events, Event::Paused { done, total });
            }
        }
    }
    // Channel closed while paused.
    abort(driver, events);
    Interrupt::Shutdown
}

/// Pen up and soft reset, reporting the abort.
fn emergency_stop(driver: &mut Driver, events: &Sender<Event>) {
    if let Err(err) = driver.emergency_stop() {
        tracing::warn!(%err, "emergency stop failed");
    }
    emit(events, Event::Aborted(StopCause::Asked));
    emit(events, Event::State(snapshot(driver)));
}

/// Whether an armed cutoff has elapsed by `now`; yields its pen-up flag.
fn cutoff_fired(cutoff: Option<(Instant, bool)>, now: Instant) -> Option<bool> {
    cutoff.and_then(|(deadline, pen_up)| (now >= deadline).then_some(pen_up))
}

/// Stop the plan, lifting the pen only if asked, and report it with the reason.
fn stop_plan(driver: &mut Driver, events: &Sender<Event>, pen_up: bool, cause: StopCause) {
    if pen_up {
        // "Get the pen off the paper" is the whole point of a stop, so it is
        // said rather than assumed — see [`Driver::force_pen_up`].
        if let Err(err) = driver.force_pen_up() {
            tracing::warn!(%err, "pen up during stop failed");
        }
    }
    emit(events, Event::Aborted(cause));
    emit(events, Event::State(snapshot(driver)));
}

/// Lift the pen and report the abort, best-effort.
fn abort(driver: &mut Driver, events: &Sender<Event>) {
    stop_plan(driver, events, true, StopCause::Asked);
}

/// Translate one plan op into a driver call.
fn apply(driver: &mut Driver, op: &Op) -> Result<(), DriverError> {
    match op {
        Op::PenUp => driver.pen_up(),
        Op::PenDown => driver.pen_down(),
        Op::MoveTo(p) => driver.move_to(*p),
        Op::SetFeed(feed) => driver.set_feed(*feed),
        Op::Dwell(seconds) => driver.dwell(*seconds),
    }
}

fn snapshot(driver: &Driver) -> MachineState {
    MachineState {
        version: driver.version().to_owned(),
        port: driver.port().to_owned(),
        pen: driver.pen(),
        position: driver.position(),
        position_trusted: driver.position_trusted(),
    }
}

fn emit(events: &Sender<Event>, event: Event) {
    // A closed receiver means the app is shutting down; nothing to do.
    let _ = events.send(event);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The stall warning has to name the culprit, or it is just another line
    /// saying something was slow: the progress write is the one thing in that
    /// gap that touches the outside world.
    #[test]
    fn a_host_lag_is_blamed_on_the_disk_only_when_the_disk_took_it() {
        let lag = Duration::from_millis(300);
        assert_eq!(blame_for(lag, Duration::from_millis(280)), "progress write");
        assert_eq!(blame_for(lag, Duration::from_millis(150)), "progress write");
        assert_eq!(
            blame_for(lag, Duration::from_millis(20)),
            "thread not scheduled"
        );
        assert_eq!(
            blame_for(lag, Duration::ZERO),
            "thread not scheduled",
            "a gap with no disk time in it is the thread, not the disk"
        );
    }

    #[test]
    fn a_disarmed_cutoff_never_fires() {
        assert_eq!(cutoff_fired(None, Instant::now()), None);
    }

    #[test]
    fn a_cutoff_fires_only_once_its_deadline_passes() {
        let now = Instant::now();
        let deadline = now + Duration::from_millis(50);
        assert_eq!(cutoff_fired(Some((deadline, true)), now), None);
        assert_eq!(
            cutoff_fired(Some((deadline, true)), deadline + Duration::from_millis(1)),
            Some(true)
        );
    }

    #[test]
    fn the_cutoff_carries_its_pen_up_choice() {
        let past = Instant::now() - Duration::from_secs(1);
        assert_eq!(
            cutoff_fired(Some((past, false)), Instant::now()),
            Some(false)
        );
    }

    /// A pause must not spend the safety timer. The timer bounds how long the
    /// machine draws unattended; time the operator spends at the paused machine
    /// is not drawing time. Before the fix, a pause longer than the timer made
    /// the resume stop instantly — the log said "plan resumed" and the pen
    /// never moved again.
    #[test]
    fn a_pause_does_not_spend_the_safety_timer() {
        use crate::geometry::{Placement, Point};
        use crate::plan::{Plan, PlanSettings};
        use crate::plotter::mock::MockTransport;
        use crate::plotter::Connection;

        let strokes: Vec<Vec<Point>> = (0..40)
            .map(|i| {
                let y = f64::from(i);
                vec![Point::new(0.0, y), Point::new(10.0, y)]
            })
            .collect();
        let plan = Plan::build(&strokes, &Placement::identity(), &PlanSettings::default());

        let mock = MockTransport::with_read_delay(Duration::from_millis(2));
        let sent = mock.sent_handle();
        let driver = Driver::new(Connection {
            transport: Box::new(mock),
            version: "DrawCore V2.10".to_owned(),
            port: "mock".to_owned(),
        });
        let worker = Worker::spawn(driver);

        worker.send(Command::RunPlan {
            plan,
            progress: None,
            start: Start::Fresh,
        });
        // A generous budget of *drawing* time, then pause for longer than it.
        worker.send(Command::StopAfter {
            after: Duration::from_millis(300),
            pen_up: true,
        });
        std::thread::sleep(Duration::from_millis(50));
        worker.send(Command::Pause);

        let mut paused = false;
        for _ in 0..400 {
            if let Some(Event::Paused { .. }) = worker.recv_timeout(Duration::from_millis(50)) {
                paused = true;
                break;
            }
        }
        assert!(paused, "the plan never paused");

        // Stand at the machine for longer than the timer's whole budget.
        std::thread::sleep(Duration::from_millis(600));
        let at_pause = sent.lock().unwrap().len();

        worker.send(Command::Resume);
        std::thread::sleep(Duration::from_millis(200));
        let after_resume = sent.lock().unwrap().len();

        assert!(
            after_resume > at_pause,
            "the pause spent the timer: resume stopped the plan instantly at \
             {at_pause} lines"
        );
    }

    /// A finished plot releases the steppers (user request): the drawing is
    /// down, nothing needs holding, and a plot can sit on the bed for hours.
    /// The drain has to come first — cutting the power with a full planner
    /// buffer would abandon the last shape.
    #[test]
    fn a_finished_plan_releases_the_motors_after_the_drawing_is_down() {
        use crate::geometry::{Placement, Point};
        use crate::plan::{Plan, PlanSettings};
        use crate::plotter::mock::MockTransport;
        use crate::plotter::Connection;

        let plan = Plan::build(
            &[vec![Point::new(0.0, 0.0), Point::new(10.0, 0.0)]],
            &Placement::identity(),
            &PlanSettings::default(),
        );
        let mock = MockTransport::new();
        let sent = mock.sent_handle();
        let driver = Driver::new(Connection {
            transport: Box::new(mock),
            version: "DrawCore V2.10".to_owned(),
            port: "mock".to_owned(),
        });
        let worker = Worker::spawn(driver);

        worker.send(Command::RunPlan {
            plan,
            progress: None,
            start: Start::Fresh,
        });

        let mut released = None;
        for _ in 0..400 {
            if let Some(Event::PlanDone {
                motors_released, ..
            }) = worker.recv_timeout(Duration::from_millis(50))
            {
                released = Some(motors_released);
                break;
            }
        }
        assert_eq!(released, Some(true), "the plan did not report the release");

        let lines = sent.lock().unwrap().clone();
        let drained = lines.iter().position(|l| l.starts_with("G4"));
        let slept = lines.iter().position(|l| l == "$SLP");
        assert!(slept.is_some(), "the motors were left energised: {lines:?}");
        assert!(
            drained < slept,
            "the motors were cut before the machine finished: {lines:?}"
        );
    }

    /// A finished plot parks the head at the home corner (user request):
    /// `$H` after the last shape is down and before the motors are released —
    /// homing with the steppers off would not move anything.
    #[test]
    fn a_finished_plan_homes_before_releasing_the_motors() {
        use crate::geometry::{Placement, Point};
        use crate::plan::{Plan, PlanSettings};
        use crate::plotter::mock::MockTransport;
        use crate::plotter::Connection;

        let plan = Plan::build(
            &[vec![Point::new(0.0, 0.0), Point::new(10.0, 0.0)]],
            &Placement::identity(),
            &PlanSettings::default(),
        );
        let mock = MockTransport::new();
        let sent = mock.sent_handle();
        let driver = Driver::new(Connection {
            transport: Box::new(mock),
            version: "DrawCore V2.10".to_owned(),
            port: "mock".to_owned(),
        });
        let worker = Worker::spawn(driver);

        worker.send(Command::RunPlan {
            plan,
            progress: None,
            start: Start::Fresh,
        });

        let mut homed = None;
        for _ in 0..400 {
            if let Some(Event::PlanDone { homed: h, .. }) =
                worker.recv_timeout(Duration::from_millis(50))
            {
                homed = Some(h);
                break;
            }
        }
        assert_eq!(homed, Some(true), "the plan did not report homing");

        let lines = sent.lock().unwrap().clone();
        let last_draw = lines.iter().rposition(|l| l.starts_with("G1"));
        let home = lines.iter().position(|l| l == "$H");
        let slept = lines.iter().position(|l| l == "$SLP");
        assert!(home.is_some(), "the head was not sent home: {lines:?}");
        assert!(
            last_draw < home,
            "homed before the drawing ended: {lines:?}"
        );
        assert!(home < slept, "released the motors before homing: {lines:?}");
    }
}
