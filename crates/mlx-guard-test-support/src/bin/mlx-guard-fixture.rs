#![allow(unsafe_code)]

use std::env;
use std::fmt::Write as _;
use std::fs::{File, OpenOptions};
use std::hint::black_box;
use std::io::{self, BufRead, Read, Write};
use std::os::fd::FromRawFd;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::ExitCode;
use std::process::{Command, Stdio};
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use mlx_guard_core::{
    CHECKPOINT_FD_ENV, CheckpointAcknowledgement, CheckpointArtifactKind,
    CheckpointArtifactMetadata, CheckpointHello, CheckpointNonce, CheckpointRequest,
    CheckpointWorkerStatus, JournalEntry, JournalRecord, JournalRecovery,
    MAX_CHECKPOINT_FRAME_BYTES,
};
use mlx_guard_test_support::FixtureLimits;

const USAGE_EXIT: u8 = 64;
const PROTOCOL_EXIT: u8 = 65;
const FIXTURE_EXIT: u8 = 70;
const ARTIFACT_EXIT: u8 = 74;
const TIMEOUT_EXIT: i32 = 124;

/// How long the wall-time watchdog lets its stderr notice take before it exits anyway.
const WATCHDOG_NOTICE_GRACE: Duration = Duration::from_millis(100);

/// How long past its wall a `cpu-stall` fixture whose loop has stopped counting may take to
/// write DONE and exit before the watchdog ends it anyway.
///
/// A loaded machine can leave the main thread off the CPU for several scheduler quanta at the
/// wall; one second covers that by a wide margin. The grace is counted from the watchdog's
/// wake-up, not from the wall itself, so a `cpu-stall` fixture can outlive its wall by this second
/// plus a late wake-up and the wait for the stderr notice (`WATCHDOG_NOTICE_GRACE`).
const CPU_STALL_FINISH_GRACE: Duration = Duration::from_secs(1);

/// How often the watchdog rereads the `cpu-stall` iteration count once the wall has passed.
const CPU_STALL_PROGRESS_PROBE: Duration = Duration::from_millis(1);

/// Iterations the `cpu-stall` busy loop has completed, published for the wall-time watchdog.
static CPU_STALL_ITERATIONS: AtomicU64 = AtomicU64::new(0);

/// Wall time each `escape-flood` member gets after it announces its own escape.
///
/// Long enough that every member overlaps hundreds of the escape tests' sampling intervals, and
/// far inside the fixture crate's own hard ceiling.
const FLOOD_MEMBER_WALL_MS: u64 = 2_000;

/// Wall time each `setsid-churn` escapee lives before it exits and is replaced.
///
/// Five times the 10 ms sampling the soak uses, so each escapee overlaps several sampling
/// windows and is observed before it exits (a child that leaves the owned group and its parent
/// link faster than one sample interval is legitimately never counted — see
/// `docs/IDENTITY_AND_CONTAINMENT.md`), while staying short enough that distinct pids keep
/// accumulating across the run.
const CHURN_MEMBER_HOLD_MS: u64 = 50;

/// Size the `checkpoint-artifact` worker claims for the state it says it saved.
///
/// A distinctive value no other fixture number could be confused with, and nothing is written to
/// disk: the acknowledgement frame carries the worker's own claim, not an independently verified
/// fact.
const ARTIFACT_SIZE_BYTES: u64 = 1_048_576;

/// Environment variable naming the supervisor journal a `zombie-holder` or a daemonizing
/// intermediate watches.
///
/// The holder keeps the owned group open, with no live member in it, until that journal records
/// the signal it waits for; the intermediate stays alive until that journal holds a sample taken
/// after its grandchild left the owned group. Each hold therefore ends on the supervisor's own
/// evidence, not on a timer that a slow runner could outlast. A hold that is never released ends
/// another way. The intermediate is still in the owned group, and its callers set the supervisor's
/// wall before the fixture's own, so the supervisor's wall-time TERM ends it first and the
/// fixture's wall-time watchdog only after that. The holder has left the owned group, so no group
/// signal reaches it and only the watchdog ends it.
const RELEASE_JOURNAL_ENV: &str = "MLX_GUARD_FIXTURE_RELEASE_JOURNAL";

/// Environment variable naming the file that records a hold's normal end, so a test can tell an
/// event-bounded release from a signal or the watchdog ending the hold.
///
/// A `zombie-holder` creates it once it has seen its signal recorded. `daemonize` creates it once
/// its intermediate has seen two new samples and exited normally; the daemon's PID, published
/// before that hold starts, proves neither.
const HOLD_RECORD_ENV: &str = "MLX_GUARD_FIXTURE_HOLD_RECORD";

/// Environment variable naming a file that must exist for a `zombie-holder` to interrupt the
/// supervisor. A test creates it only while its in-process supervisor is running.
const INTERRUPT_MARKER_ENV: &str = "MLX_GUARD_FIXTURE_INTERRUPT_MARKER";

/// Internal: the pid a `zombie-holder` interrupts once its launcher has exited.
const INTERRUPT_PID_ENV: &str = "MLX_GUARD_FIXTURE_INTERRUPT_PID";

/// Internal: the hex-encoded acknowledgement a `zombie-holder` writes once its launcher has exited.
const ACKNOWLEDGEMENT_ENV: &str = "MLX_GUARD_FIXTURE_ACKNOWLEDGEMENT";

/// Test-only: milliseconds a `cpu-stall` main thread sleeps after its busy loop and before its
/// DONE write, so a test can force the descheduling a loaded machine produces there at random.
/// No other mode reads it; children a mode starts inherit it.
const PAUSE_BEFORE_DONE_ENV: &str = "MLX_GUARD_FIXTURE_PAUSE_BEFORE_DONE_MS";

/// Test-only: milliseconds a `cpu-stall` main thread sleeps after its READY write and before its
/// busy loop starts, so a test can force the descheduling a loaded machine produces there at
/// random. No other mode reads it; children a mode starts inherit it.
const PAUSE_BEFORE_LOOP_ENV: &str = "MLX_GUARD_FIXTURE_PAUSE_BEFORE_LOOP_MS";

/// Test-only: milliseconds past the wall at which a `cpu-stall` busy loop stops, instead of 5 ms
/// before it, so a test can produce a loop that is still counting when the watchdog wakes. No
/// other mode reads it; children a mode starts inherit it.
const LOOP_PAST_WALL_ENV: &str = "MLX_GUARD_FIXTURE_LOOP_PAST_WALL_MS";

static CHECKPOINT_REQUESTED: AtomicBool = AtomicBool::new(false);

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{}", error.message);
            ExitCode::from(error.code)
        }
    }
}

fn run() -> Result<(), RunError> {
    let mut args = env::args().skip(1);
    let mode = args.next().ok_or_else(|| RunError::usage("missing mode"))?;
    let allocation_bytes = parse_u64(args.next(), "bytes")?;
    let wall_ms = parse_u64(args.next(), "wall milliseconds")?;
    if args.next().is_some() {
        return Err(RunError::usage("too many arguments"));
    }

    let limits = FixtureLimits::new(allocation_bytes, Duration::from_millis(wall_ms))
        .map_err(|error| RunError::usage(error.to_string()))?;
    // One start for both the wall-time watchdog and the cpu-stall loop's deadline, so nothing
    // that holds the main thread between the two can move the deadline past the wall.
    let started = Instant::now();
    start_watchdog(started, limits.wall_time(), mode == "cpu-stall");

    match mode.as_str() {
        "allocate" => run_allocate(limits),
        "shared" => run_shared(limits),
        "shared-live" => run_shared_live(limits),
        "ramp" => run_ramp(limits),
        "cpu-stall" => run_cpu_stall(limits, started),
        "fanout-stall" => run_fanout_stall(limits),
        "fanout-ignore-term" => run_fanout_ignore_term(limits),
        "fanout-ignore-term-member" => run_fanout_ignore_term_member(),
        "idle-stall" => run_idle_stall(),
        "leave-group" => run_leave_group(),
        "spawn-churn" => run_spawn_churn(),
        "double-fork" => run_double_fork(limits),
        "double-fork-intermediate" => run_double_fork_intermediate(limits),
        "daemonize" => run_daemonize(limits),
        "daemonize-intermediate" => run_daemonize_intermediate(limits),
        "escape-flood" => run_escape_flood(limits),
        "setsid-parent" => run_setsid_parent(limits),
        "setsid-stall" => run_setsid_stall(),
        "setsid-churn" => run_setsid_churn(limits),
        "fast-root-exit" => run_fast_root_exit(limits),
        // The "bytes" argument is reused here as the delay in milliseconds from TERM to exit.
        "term-then-exit" => run_term_then_exit(limits),
        "checkpoint-parent" => run_checkpoint_parent(limits),
        "checkpoint-success" => run_checkpoint_worker("success", limits),
        "checkpoint-artifact" => run_checkpoint_worker("artifact", limits),
        "checkpoint-blocked" => run_checkpoint_worker("blocked", limits),
        "checkpoint-exit" => run_checkpoint_worker("exit", limits),
        "checkpoint-cancel" => run_checkpoint_worker("cancel", limits),
        "checkpoint-allocate" => run_checkpoint_worker("allocate", limits),
        "checkpoint-spoof" => run_checkpoint_worker("spoof", limits),
        "checkpoint-exit-before-ready" => run_checkpoint_worker("exit-before-ready", limits),
        "checkpoint-hang-before-ready" => run_checkpoint_worker("hang-before-ready", limits),
        "checkpoint-fail-linger" => run_checkpoint_worker("fail-linger", limits),
        "term-held-zombie" => run_term_held_zombie(limits),
        "zombie-holder" => run_zombie_holder(limits),
        "short-exit" => Ok(()),
        "setsid" => run_setsid(),
        "ignore-term" => run_ignore_term(),
        "raw-fd" => run_raw_fd(),
        "artifact-failure" => run_artifact_failure(),
        _ => Err(RunError::usage(format!("unknown fixture mode {mode:?}"))),
    }
}

fn parse_u64(value: Option<String>, name: &str) -> Result<u64, RunError> {
    value
        .ok_or_else(|| RunError::usage(format!("missing {name}")))?
        .parse()
        .map_err(|_| RunError::usage(format!("invalid {name}")))
}

fn start_watchdog(started: Instant, wall_time: Duration, cpu_stall: bool) {
    thread::spawn(move || {
        thread::sleep((started + wall_time).saturating_duration_since(Instant::now()));
        if cpu_stall {
            wait_while_cpu_stall_loop_is_still();
        }
        // The bug this replaces: `eprintln!("fixture wall-time ceiling reached");` ahead of the
        // exit. It blocked on a full stderr pipe and panicked on a closed one, ending only this
        // thread, so a parked fixture outlived its ceiling. The notice is now best effort, written
        // from its own thread, and the exit does not wait for it longer than the grace below.
        let (written, notice_done) = mpsc::channel();
        let notice = thread::Builder::new().spawn(move || {
            io::stderr()
                .write_all(b"fixture wall-time ceiling reached\n")
                .ok();
            written.send(()).ok();
        });
        if notice.is_ok() {
            notice_done.recv_timeout(WATCHDOG_NOTICE_GRACE).ok();
        }
        std::process::exit(TIMEOUT_EXIT);
    });
}

/// Hold the watchdog past the wall while a `cpu-stall` main thread is not running its loop.
///
/// The loop stops counting 5 ms before the wall, then writes DONE. A main thread the scheduler
/// sets aside across the wall, inside that tail or anywhere after it, does not count either, and
/// it gets `CPU_STALL_FINISH_GRACE` to write DONE and exit 0 instead of losing to this watchdog.
/// The loop's deadline and this watchdog's wall come from the same start instant, read in `run()`
/// before the watchdog starts, and the deadline falls 5 ms before the wall; so a loop still
/// counting past the wall is the unbounded-loop bug (or `LOOP_PAST_WALL_ENV` standing in for it),
/// whatever the scheduler did to main before the loop. At most one iteration can complete after
/// the wall: the one whose deadline check ran before it, or, for a main thread that reaches the
/// loop only after the wall, the loop's unconditional first iteration. A second one returns within
/// a few scheduler quanta and the fixture exits 124. A main thread held off the CPU for the whole
/// work time runs that one iteration and writes `DONE iterations=1`.
fn wait_while_cpu_stall_loop_is_still() {
    let give_up = Instant::now() + CPU_STALL_FINISH_GRACE;
    let at_wall = CPU_STALL_ITERATIONS.load(Ordering::Relaxed);
    while Instant::now() < give_up {
        thread::sleep(CPU_STALL_PROGRESS_PROBE);
        if CPU_STALL_ITERATIONS
            .load(Ordering::Relaxed)
            .wrapping_sub(at_wall)
            >= 2
        {
            return;
        }
    }
}

fn run_allocate(limits: FixtureLimits) -> Result<(), RunError> {
    write_phase(&format!(
        "READY mode=allocate bytes={}",
        limits.allocation_bytes()
    ))?;
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();

    expect_command(&mut lines, "allocate")?;
    let length = usize::try_from(limits.allocation_bytes())
        .map_err(|_| RunError::fixture("allocation does not fit usize"))?;
    let allocation = AnonymousMapping::new(length)?;
    black_box(&allocation);
    write_phase("ALLOCATED")?;

    expect_command(&mut lines, "release")?;
    drop(allocation);
    write_phase("RELEASED")?;

    expect_command(&mut lines, "exit")?;
    write_phase("EXIT")
}

fn run_shared(limits: FixtureLimits) -> Result<(), RunError> {
    write_phase(&format!(
        "READY mode=shared bytes={}",
        limits.allocation_bytes()
    ))?;
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();

    expect_command(&mut lines, "allocate")?;
    let length = usize::try_from(limits.allocation_bytes())
        .map_err(|_| RunError::fixture("allocation does not fit usize"))?;
    let mapping = SharedMapping::new(length)?;
    mapping.verify_shared_after_fork()?;
    write_phase("ALLOCATED")?;

    expect_command(&mut lines, "release")?;
    drop(mapping);
    write_phase("RELEASED")?;

    expect_command(&mut lines, "exit")?;
    write_phase("EXIT")
}

fn run_shared_live(limits: FixtureLimits) -> Result<(), RunError> {
    let length = usize::try_from(limits.allocation_bytes())
        .map_err(|_| RunError::fixture("allocation does not fit usize"))?;
    let mapping = SharedMapping::new_uninitialized(length)?;
    let mut child = mapping.spawn_live_child()?;
    write_phase(&format!(
        "READY mode=shared-live bytes={}",
        limits.allocation_bytes()
    ))?;
    let stdin = io::stdin();
    let mut lines = stdin.lock().lines();

    expect_command(&mut lines, "allocate")?;
    mapping.fill(0xA5);
    write_phase("ALLOCATED")?;

    expect_command(&mut lines, "release")?;
    child.finish()?;
    drop(mapping);
    write_phase("RELEASED")?;

    expect_command(&mut lines, "exit")?;
    write_phase("EXIT")
}

fn run_ramp(limits: FixtureLimits) -> Result<(), RunError> {
    const RATE_BYTES_PER_SECOND: u64 = 128 * 1024 * 1024;
    const BASELINE_DELAY: Duration = Duration::from_millis(100);

    let length = usize::try_from(limits.allocation_bytes())
        .map_err(|_| RunError::fixture("allocation does not fit usize"))?;
    let allocation = AnonymousMapping::new_uninitialized(length)?;
    write_phase(&format!(
        "READY mode=ramp rate_bytes_per_second={RATE_BYTES_PER_SECOND} ceiling_bytes={length}"
    ))?;
    thread::sleep(BASELINE_DELAY);
    let started = Instant::now();
    let mut touched = 0_usize;
    while touched < length {
        let target = usize::try_from(
            (started.elapsed().as_nanos() * u128::from(RATE_BYTES_PER_SECOND) / 1_000_000_000)
                .min(length as u128),
        )
        .unwrap();
        if target > touched {
            allocation.fill_range(touched, target, 0xA5);
            touched = target;
            black_box(&allocation);
        }
        thread::sleep(Duration::from_millis(1));
    }
    loop {
        thread::park();
    }
}

fn run_cpu_stall(limits: FixtureLimits, started: Instant) -> Result<(), RunError> {
    write_phase(&format!(
        "READY mode=cpu-stall bytes={}",
        limits.allocation_bytes()
    ))?;
    // Test-only: stand in for a main thread the scheduler sets aside before its loop starts.
    pause_if_requested(PAUSE_BEFORE_LOOP_ENV, "before-loop")?;
    // Test-only: stand in for a loop that does not stop before the wall.
    let work_time = if let Some(past_ms) = requested_millis(LOOP_PAST_WALL_ENV)? {
        write_phase(&format!("LATE-DEADLINE ms={past_ms} at=past-wall"))?;
        limits.wall_time() + Duration::from_millis(past_ms)
    } else {
        limits.wall_time().saturating_sub(Duration::from_millis(5))
    };
    let deadline = started + work_time;
    let mut iterations = 0_u64;
    // Bounded by its deadline; an unbounded loop here never prints DONE, keeps counting past the
    // wall, and the watchdog's 124 fails `cpu_stall_worker_remains_bounded`. The body runs once
    // before the first deadline check, so a main thread that reaches the loop after its deadline
    // still does one unit of work instead of writing `DONE iterations=0`.
    loop {
        iterations = black_box(iterations.wrapping_add(1));
        CPU_STALL_ITERATIONS.store(iterations, Ordering::Relaxed);
        if Instant::now() >= deadline {
            break;
        }
    }
    // Test-only: stand in for a main thread the scheduler sets aside between its loop and DONE.
    pause_if_requested(PAUSE_BEFORE_DONE_ENV, "before-done")?;
    write_phase(&format!("DONE iterations={iterations}"))
}

/// Sleep for the milliseconds a test-only pause knob names, after writing `PAUSED ms=<n> at=<at>`
/// so the test can tell the pause happened.
fn pause_if_requested(knob: &str, at: &str) -> Result<(), RunError> {
    let Some(pause_ms) = requested_millis(knob)? else {
        return Ok(());
    };
    write_phase(&format!("PAUSED ms={pause_ms} at={at}"))?;
    thread::sleep(Duration::from_millis(pause_ms));
    Ok(())
}

/// Read the milliseconds a test-only knob names, or `None` when it is unset.
fn requested_millis(knob: &str) -> Result<Option<u64>, RunError> {
    env::var_os(knob)
        .map(|value| {
            value
                .to_str()
                .and_then(|text| text.parse::<u64>().ok())
                .ok_or_else(|| RunError::usage(format!("{knob} must be numeric")))
        })
        .transpose()
}

fn run_fanout_stall(limits: FixtureLimits) -> Result<(), RunError> {
    let member_count = usize::try_from(limits.allocation_bytes())
        .map_err(|_| RunError::fixture("member count does not fit usize"))?;
    if !(2..=16).contains(&member_count) {
        return Err(RunError::usage("fanout member count must be within 2..=16"));
    }
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    let wall_ms = limits.wall_time().as_millis().to_string();
    let mut children = Vec::with_capacity(member_count - 1);
    for _ in 1..member_count {
        let child = Command::new(&executable)
            .args(["idle-stall", "1", &wall_ms])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| RunError::fixture(format!("fanout child failed: {error}")))?;
        children.push(child);
    }
    black_box(&children);
    write_phase(&format!("READY mode=fanout-stall members={member_count}"))?;
    loop {
        thread::park();
    }
}

fn run_fanout_ignore_term(limits: FixtureLimits) -> Result<(), RunError> {
    let member_count = usize::try_from(limits.allocation_bytes())
        .map_err(|_| RunError::fixture("member count does not fit usize"))?;
    if !(2..=16).contains(&member_count) {
        return Err(RunError::usage(
            "fanout-ignore-term member count must be within 2..=16",
        ));
    }
    // The root installs the TERM-ignore first, identically to every member spawned below, so the
    // exact-count read that gates READY proves the whole group — root included — is TERM-deaf.
    install_ignore_term()?;
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    let wall_ms = limits.wall_time().as_millis().to_string();
    // One shared announcement pipe: every member installs its TERM-ignore before writing its byte,
    // so counting bytes off this pipe (rather than sleeping) is what proves the group is deaf.
    let (mut announcements, writer) = io::pipe()
        .map_err(|error| RunError::fixture(format!("announcement pipe failed: {error}")))?;
    let mut children = Vec::with_capacity(member_count - 1);
    for _ in 1..member_count {
        let announcement = writer
            .try_clone()
            .map_err(|error| RunError::fixture(format!("announcement handle failed: {error}")))?;
        let child = Command::new(&executable)
            .args(["fanout-ignore-term-member", "1", &wall_ms])
            .stdin(Stdio::null())
            .stdout(Stdio::from(announcement))
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| {
                RunError::fixture(format!("fanout-ignore-term child failed: {error}"))
            })?;
        children.push(child);
    }
    // This root holds no writer of its own, so a member that dies before announcing closes the
    // pipe and ends the read below instead of stalling it until the wall-time ceiling.
    drop(writer);
    let mut received = 0_usize;
    let mut byte = [0_u8; 1];
    while received < member_count - 1 {
        let read = announcements
            .read(&mut byte)
            .map_err(|error| RunError::fixture(format!("announcement read failed: {error}")))?;
        if read == 0 {
            return Err(RunError::fixture(
                "fanout-ignore-term announcements ended early",
            ));
        }
        received += 1;
    }
    black_box(&children);
    write_phase(&format!(
        "READY mode=fanout-ignore-term members={member_count}"
    ))?;
    loop {
        thread::park();
    }
}

fn run_fanout_ignore_term_member() -> Result<(), RunError> {
    install_ignore_term()?;
    // Test-only escape hatch: withhold the announce byte so a test can prove the root's read loop
    // actually gates READY on it, instead of only reading the loop's source. No other mode reads
    // this variable.
    if env::var_os("MLX_GUARD_FIXTURE_WITHHOLD_ANNOUNCE").is_none() {
        let stdout = io::stdout();
        let mut lock = stdout.lock();
        lock.write_all(b"1")
            .and_then(|()| lock.flush())
            .map_err(|error| {
                RunError::fixture(format!("fanout-ignore-term announce failed: {error}"))
            })?;
        drop(lock);
    }
    loop {
        thread::park();
    }
}

fn run_idle_stall() -> Result<(), RunError> {
    loop {
        thread::park();
    }
}

// Move this process, the leader of the group it was launched into, to its parent's group in the
// same session, then stay alive until the wall-time watchdog ends it. A signal sent to the
// launched group then no longer reaches this process.
fn run_leave_group() -> Result<(), RunError> {
    // SAFETY: getppid and getpgid take no pointers; failure is checked before use.
    let parent_group = unsafe { libc::getpgid(libc::getppid()) };
    if parent_group == -1 {
        return Err(RunError::fixture(format!(
            "getpgid of parent failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: as above; joins an existing group of this session.
    if unsafe { libc::setpgid(0, parent_group) } == -1 {
        return Err(RunError::fixture(format!(
            "setpgid refused: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: getpgrp has no preconditions.
    let group = unsafe { libc::getpgrp() };
    write_phase(&format!("LEFT-GROUP pgid={group}"))?;
    loop {
        thread::park();
    }
}

fn run_spawn_churn() -> Result<(), RunError> {
    write_phase("READY mode=spawn-churn")?;
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    for _ in 0..6 {
        let status = Command::new(&executable)
            .args(["cpu-stall", "1", "50"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map_err(|error| RunError::fixture(format!("churn child failed: {error}")))?;
        if !status.success() {
            return Err(RunError::fixture(format!(
                "churn child exited with {status}"
            )));
        }
    }
    write_phase("CHURNED children=6")
}

fn run_double_fork(limits: FixtureLimits) -> Result<(), RunError> {
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    let wall_ms = limits.wall_time().as_millis().to_string();
    let intermediate = Command::new(executable)
        .args(["double-fork-intermediate", "1", &wall_ms])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| RunError::fixture(format!("intermediate failed: {error}")))?;
    let intermediate_pid = intermediate.id();
    let output = intermediate
        .wait_with_output()
        .map_err(|error| RunError::fixture(format!("intermediate wait failed: {error}")))?;
    if !output.status.success() {
        return Err(RunError::fixture("intermediate did not exit normally"));
    }
    let output = String::from_utf8(output.stdout)
        .map_err(|_| RunError::fixture("intermediate output was not UTF-8"))?;
    let child_pid = output
        .trim()
        .strip_prefix("GRANDCHILD pid=")
        .ok_or_else(|| RunError::fixture("intermediate omitted grandchild PID"))?
        .parse::<u32>()
        .map_err(|_| RunError::fixture("grandchild PID was not numeric"))?;
    write_phase(&format!(
        "REPARENTED pid={child_pid} intermediate_pid={intermediate_pid}"
    ))?;
    loop {
        thread::park();
    }
}

fn run_double_fork_intermediate(limits: FixtureLimits) -> Result<(), RunError> {
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    let wall_ms = limits.wall_time().as_millis().to_string();
    let child = Command::new(executable)
        .args(["cpu-stall", "1", &wall_ms])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| RunError::fixture(format!("grandchild failed: {error}")))?;
    write_phase(&format!("GRANDCHILD pid={}", child.id()))
}

fn run_daemonize(limits: FixtureLimits) -> Result<(), RunError> {
    // The `double-fork` scaffolding, except the grandchild also opens its own session: it leaves
    // the owned process group instead of only losing its parent.
    required_path(RELEASE_JOURNAL_ENV)?;
    let hold_record = required_path(HOLD_RECORD_ENV)?;
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    let wall_ms = limits.wall_time().as_millis().to_string();
    let intermediate = Command::new(executable)
        .args(["daemonize-intermediate", "1", &wall_ms])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| RunError::fixture(format!("intermediate failed: {error}")))?;
    let intermediate_pid = intermediate.id();
    let output = intermediate
        .wait_with_output()
        .map_err(|error| RunError::fixture(format!("intermediate wait failed: {error}")))?;
    if !output.status.success() {
        return Err(RunError::fixture("intermediate did not exit normally"));
    }
    let output = String::from_utf8(output.stdout)
        .map_err(|_| RunError::fixture("intermediate output was not UTF-8"))?;
    let child_pid = output
        .trim()
        .strip_prefix("GRANDCHILD pid=")
        .ok_or_else(|| RunError::fixture("intermediate omitted grandchild PID"))?
        .parse::<u32>()
        .map_err(|_| RunError::fixture("grandchild PID was not numeric"))?;
    // The intermediate exits normally only after its hold saw the two new samples, so this is
    // written only when both happened.
    File::create_new(&hold_record)
        .and_then(|mut file| writeln!(file, "released after two new samples were journaled"))
        .map_err(|error| RunError::fixture(format!("hold record failed: {error}")))?;
    write_phase(&format!(
        "DAEMONIZED pid={child_pid} intermediate_pid={intermediate_pid}"
    ))?;
    loop {
        thread::park();
    }
}

/// Start a daemon in a new session, then stay its parent until the supervisor has sampled it.
///
/// The grandchild is reachable as a descendant only through this parent link, so this process
/// exits only once the supervisor's journal holds a sample taken after the escape: a sample
/// already in flight when the baseline is read may predate it, so the hold ends at the second
/// sample recorded after that read, whose snapshot began after it. The hold counts journaled
/// samples, whether or not each one's snapshot succeeded. If that second sample is never
/// recorded, the supervisor's wall-time TERM ends the hold first in the callers that release
/// normally, and the fixture's own watchdog only after that; neither is a normal exit.
///
/// The daemon's PID is published before the hold starts, because a hold that ends either of those
/// ways still leaves a daemon the test has to clean up.
fn run_daemonize_intermediate(limits: FixtureLimits) -> Result<(), RunError> {
    let journal = required_path(RELEASE_JOURNAL_ENV)?;
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    let wall_ms = limits.wall_time().as_millis().to_string();
    let mut child = Command::new(executable)
        .args(["setsid-stall", "1", &wall_ms])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| RunError::fixture(format!("daemon failed: {error}")))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| RunError::fixture("daemon stdout was not piped"))?;
    // Wait for the daemon's own announcement instead of sleeping: only after it returns is the
    // new session real, so the escape this fixture exists to produce has actually happened.
    let announcement = io::BufReader::new(stdout)
        .lines()
        .next()
        .ok_or_else(|| RunError::fixture("daemon omitted its escape announcement"))?
        .map_err(|error| RunError::fixture(format!("daemon output failed: {error}")))?;
    if !announcement.starts_with("ESCAPED ") {
        return Err(RunError::fixture(format!(
            "daemon announcement was unexpected: {announcement:?}"
        )));
    }
    publish_pids(&[child.id()])?;
    let baseline = journaled_samples(&wait_for_journal(&journal, |_| true));
    wait_for_journal(&journal, |records| {
        journaled_samples(records) >= baseline.saturating_add(2)
    });
    write_phase(&format!("GRANDCHILD pid={}", child.id()))
}

fn run_escape_flood(limits: FixtureLimits) -> Result<(), RunError> {
    let member_count = usize::try_from(limits.allocation_bytes())
        .map_err(|_| RunError::fixture("member count does not fit usize"))?;
    if !(1..=100).contains(&member_count) {
        return Err(RunError::usage("escape flood count must be within 1..=100"));
    }
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    let member_wall_ms = FLOOD_MEMBER_WALL_MS.to_string();
    // One shared announcement pipe for every member, so this root learns that all of them have
    // left the owned group by reading their announcements rather than by sleeping.
    let (announcements, writer) = io::pipe()
        .map_err(|error| RunError::fixture(format!("announcement pipe failed: {error}")))?;
    for _ in 0..member_count {
        let announcement = writer
            .try_clone()
            .map_err(|error| RunError::fixture(format!("announcement handle failed: {error}")))?;
        // The handle is dropped straight away: it neither kills nor waits for the member, and
        // this root learns every identity it needs from the shared announcement pipe instead.
        Command::new(&executable)
            .args(["setsid-stall", "1", &member_wall_ms])
            .stdin(Stdio::null())
            .stdout(Stdio::from(announcement))
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| RunError::fixture(format!("flood member failed: {error}")))?;
    }
    // This root holds no writer of its own, so a member that dies before announcing closes the
    // pipe and ends the read below instead of stalling it until the wall-time ceiling.
    drop(writer);
    let mut pids = Vec::with_capacity(member_count);
    let mut lines = io::BufReader::new(announcements).lines();
    while pids.len() < member_count {
        let announcement = lines
            .next()
            .ok_or_else(|| RunError::fixture("flood announcements ended early"))?
            .map_err(|error| RunError::fixture(format!("flood announcement failed: {error}")))?;
        pids.push(parse_escaped_pid(&announcement)?);
    }
    publish_pids(&pids)?;
    let listed = pids
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    write_phase(&format!("FLOODED n={member_count} pids={listed}"))?;
    loop {
        thread::park();
    }
}

fn parse_escaped_pid(announcement: &str) -> Result<u32, RunError> {
    announcement
        .trim()
        .strip_prefix("ESCAPED pid=")
        .and_then(|rest| rest.split_whitespace().next())
        .ok_or_else(|| {
            RunError::fixture(format!(
                "flood announcement was unexpected: {announcement:?}"
            ))
        })?
        .parse()
        .map_err(|_| RunError::fixture("flood announcement PID was not numeric"))
}

fn run_setsid_parent(limits: FixtureLimits) -> Result<(), RunError> {
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    let wall_ms = limits.wall_time().as_millis().to_string();
    let mut child = Command::new(executable)
        .args(["setsid-stall", "1", &wall_ms])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| RunError::fixture(format!("setsid child failed: {error}")))?;
    let output = child
        .stdout
        .take()
        .ok_or_else(|| RunError::fixture("setsid stdout was not piped"))?;
    let ready = io::BufReader::new(output)
        .lines()
        .next()
        .ok_or_else(|| RunError::fixture("setsid child omitted identity"))?
        .map_err(|error| RunError::fixture(format!("setsid output failed: {error}")))?;
    publish_pids(&[child.id()])?;
    write_phase(&ready)?;
    loop {
        thread::park();
    }
}

fn run_setsid_stall() -> Result<(), RunError> {
    // SAFETY: setsid has no pointer arguments; failure is checked before identity getters.
    if unsafe { libc::setsid() } == -1 {
        return Err(RunError::fixture(format!(
            "setsid failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: these identity getters have no preconditions.
    let (process_id, group_id, parent_id) =
        unsafe { (libc::getpid(), libc::getpgrp(), libc::getppid()) };
    write_phase(&format!(
        "ESCAPED pid={process_id} pgid={group_id} parent_pid={parent_id}"
    ))?;
    loop {
        thread::park();
    }
}

fn run_setsid_churn(limits: FixtureLimits) -> Result<(), RunError> {
    let spawners = usize::try_from(limits.allocation_bytes())
        .map_err(|_| RunError::fixture("spawner count does not fit usize"))?;
    if !(1..=8).contains(&spawners) {
        return Err(RunError::usage(
            "setsid-churn spawner count must be within 1..=8",
        ));
    }
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    write_phase(&format!("READY mode=setsid-churn spawners={spawners}"))?;
    let child_wall = CHURN_MEMBER_HOLD_MS.to_string();
    let mut handles = Vec::with_capacity(spawners);
    for _ in 0..spawners {
        let executable = executable.clone();
        let child_wall = child_wall.clone();
        handles.push(thread::spawn(move || {
            // Each escapee opens its own session (setsid-stall), so it leaves the owned group,
            // stays observable for its own short wall time, then exits and is replaced. Distinct
            // pids accumulate at the aggregate spawn rate with no `date` fork anywhere.
            loop {
                match Command::new(&executable)
                    .args(["setsid-stall", "1", &child_wall])
                    .stdin(Stdio::null())
                    .stdout(Stdio::null())
                    .stderr(Stdio::null())
                    .spawn()
                {
                    Ok(mut child) => {
                        let _ = child.wait();
                    }
                    Err(_) => return,
                }
            }
        }));
    }
    // The wall-time watchdog `run()` starts before every mode exits this process at the fixture
    // ceiling, taking the spawner threads and their live escapees with it.
    for handle in handles {
        let _ = handle.join();
    }
    Ok(())
}

fn run_fast_root_exit(limits: FixtureLimits) -> Result<(), RunError> {
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    let child_wall_ms = limits.wall_time().as_millis().to_string();
    let child_mode = if limits.allocation_bytes() == 2 {
        "ignore-term"
    } else {
        "cpu-stall"
    };
    let mut command = Command::new(executable);
    command
        .args([child_mode, "1", &child_wall_ms])
        .stdin(Stdio::null())
        .stderr(Stdio::null());
    if child_mode == "ignore-term" {
        // The child installs SIG_IGN after exec; the root must observe its readiness before
        // exiting so a SIGTERM sent immediately afterward cannot race the handler installation.
        command.stdout(Stdio::piped());
    } else {
        command.stdout(Stdio::null());
    }
    let mut child = command
        .spawn()
        .map_err(|error| RunError::fixture(format!("fast-exit child failed: {error}")))?;
    if child_mode == "ignore-term" {
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| RunError::fixture("ignore-term child stdout was not piped"))?;
        let ready = io::BufReader::new(stdout)
            .lines()
            .next()
            .ok_or_else(|| RunError::fixture("ignore-term child omitted readiness"))?
            .map_err(|error| {
                RunError::fixture(format!("ignore-term child output failed: {error}"))
            })?;
        if !ready.starts_with("READY ") {
            return Err(RunError::fixture(format!(
                "ignore-term child readiness was unexpected: {ready:?}"
            )));
        }
    }
    write_phase(&format!("CHILD pid={}", child.id()))?;
    publish_pids(&[child.id()])?;
    std::process::exit(23);
}

static TERM_RECEIVED: AtomicBool = AtomicBool::new(false);

extern "C" fn term_then_exit_signal_handler(_signal: libc::c_int) {
    TERM_RECEIVED.store(true, Ordering::SeqCst);
}

fn run_term_then_exit(limits: FixtureLimits) -> Result<(), RunError> {
    // SAFETY: the handler only stores to a process-local atomic flag and SIGTERM is a valid signal
    // number with a well-defined default disposition that this call replaces exactly once.
    if unsafe {
        libc::signal(
            libc::SIGTERM,
            term_then_exit_signal_handler as *const () as libc::sighandler_t,
        )
    } == libc::SIG_ERR
    {
        return Err(RunError::fixture(format!(
            "term-then-exit signal setup failed: {}",
            io::Error::last_os_error()
        )));
    }
    write_phase("READY mode=term-then-exit")?;
    while !TERM_RECEIVED.load(Ordering::SeqCst) {
        thread::park_timeout(Duration::from_millis(1));
    }
    thread::sleep(Duration::from_millis(limits.allocation_bytes()));
    std::process::exit(3);
}

fn run_checkpoint_parent(limits: FixtureLimits) -> Result<(), RunError> {
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    let child = Command::new(executable)
        .args([
            "cpu-stall",
            "1",
            &limits.wall_time().as_millis().to_string(),
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| RunError::fixture(format!("checkpoint child failed: {error}")))?;
    write_phase(&format!("CHILD pid={}", child.id()))?;
    loop {
        thread::park();
    }
}

extern "C" fn checkpoint_signal_handler(_signal: libc::c_int) {
    CHECKPOINT_REQUESTED.store(true, Ordering::SeqCst);
}

fn run_checkpoint_worker(mode: &str, limits: FixtureLimits) -> Result<(), RunError> {
    if mode == "fail-linger" {
        required_path(RELEASE_JOURNAL_ENV)?;
        required_path(HOLD_RECORD_ENV)?;
    }
    let fd: i32 = env::var(CHECKPOINT_FD_ENV)
        .map_err(|_| RunError::usage("checkpoint descriptor is required"))?
        .parse()
        .map_err(|_| RunError::usage("checkpoint descriptor must be numeric"))?;
    // SAFETY: the supervisor passes this process ownership of one inherited socket descriptor.
    let mut channel = unsafe { File::from_raw_fd(fd) };
    let hello_frame = read_checkpoint_frame(&mut channel)?
        .ok_or_else(|| RunError::protocol("checkpoint hello ended before a frame"))?;
    let hello = CheckpointHello::decode(&hello_frame)
        .map_err(|error| RunError::protocol(error.to_string()))?;
    if mode == "exit-before-ready" {
        return Ok(());
    }
    if mode == "hang-before-ready" {
        loop {
            thread::park();
        }
    }
    CHECKPOINT_REQUESTED.store(false, Ordering::SeqCst);
    // SAFETY: the handler only stores to a process-local atomic flag and SIGUSR1 is validated by the
    // checkpoint protocol configuration.
    if unsafe {
        libc::signal(
            libc::SIGUSR1,
            checkpoint_signal_handler as *const () as libc::sighandler_t,
        )
    } == libc::SIG_ERR
    {
        return Err(RunError::fixture(format!(
            "checkpoint signal setup failed: {}",
            io::Error::last_os_error()
        )));
    }
    channel
        .write_all(&hello.ready_frame())
        .and_then(|()| channel.flush())
        .map_err(|error| RunError::protocol(format!("checkpoint ready failed: {error}")))?;
    write_phase(&format!("READY mode=checkpoint-{mode}"))?;
    while !CHECKPOINT_REQUESTED.load(Ordering::SeqCst) {
        thread::park_timeout(Duration::from_millis(1));
    }
    if mode == "exit" {
        return Ok(());
    }
    let Some(request) = read_checkpoint_request(&mut channel)? else {
        if mode == "cancel" {
            return write_phase("CANCELLED");
        }
        return Err(RunError::protocol(
            "checkpoint request ended before a frame",
        ));
    };
    if mode == "blocked" {
        thread::sleep(Duration::from_millis(limits.allocation_bytes()));
    }
    if mode == "fail-linger" {
        return acknowledge_failure_and_exit(&request, limits);
    }
    let allocation = if mode == "allocate" {
        let length = usize::try_from(limits.allocation_bytes())
            .map_err(|_| RunError::fixture("checkpoint allocation does not fit usize"))?;
        Some(AnonymousMapping::new(length)?)
    } else {
        None
    };
    if mode == "spoof" {
        let spoof = CheckpointAcknowledgement::new(
            CheckpointNonce::from_bytes([8; 32]),
            request.request_id(),
            CheckpointWorkerStatus::Completed,
            None,
        )
        .encode();
        channel
            .write_all(&spoof)
            .and_then(|()| channel.flush())
            .map_err(|error| RunError::protocol(format!("checkpoint spoof failed: {error}")))?;
        thread::sleep(Duration::from_millis(20));
    }
    // Only the artifact mode reports saved state; every other mode acknowledges without any, so a
    // test that expects artifact facts cannot pass on a worker that never sent them.
    let artifact = (mode == "artifact").then_some(CheckpointArtifactMetadata {
        kind: CheckpointArtifactKind::File,
        size_bytes: Some(ARTIFACT_SIZE_BYTES),
    });
    let acknowledgement = CheckpointAcknowledgement::for_request(
        &request,
        CheckpointWorkerStatus::Completed,
        artifact,
    )
    .encode();
    channel
        .write_all(&acknowledgement)
        .and_then(|()| channel.flush())
        .map_err(|error| RunError::protocol(format!("checkpoint ack failed: {error}")))?;
    announce_acknowledged(mode)?;
    black_box(&allocation);
    loop {
        thread::park();
    }
}

/// Write ACKED for the allocating worker once its acknowledgement is flushed, so a test can wait
/// for the acknowledgement to be readable on the channel instead of guessing with a timer.
fn announce_acknowledged(mode: &str) -> Result<(), RunError> {
    if mode == "allocate" {
        write_phase("ACKED")
    } else {
        Ok(())
    }
}

/// Hand a failed acknowledgement to the holder and exit 1, as a worker whose checkpoint write
/// failed does.
///
/// The acknowledgement does not leave this root. The holder writes it, and only after this root
/// has exited, so the supervisor can read it only once the root is out of reach of any signal and
/// the owned group holds nothing but exited members: the window a slowly exiting worker opens.
/// Written by the root itself, the acknowledgement could be read in the instant before the root
/// exits, and the TERM that answers it would then be delivered to a live root.
fn acknowledge_failure_and_exit(
    request: &CheckpointRequest,
    limits: FixtureLimits,
) -> Result<(), RunError> {
    let failed =
        CheckpointAcknowledgement::for_request(request, CheckpointWorkerStatus::Failed, None)
            .encode();
    let held = hold_owned_group_open(
        libc::SIGTERM,
        limits,
        HolderDuties {
            interrupt_pid: None,
            acknowledgement: Some(&failed),
        },
    )?;
    black_box(&held);
    std::process::exit(1);
}

/// What a `zombie-holder` does once its launching root has exited, besides holding the group.
#[derive(Clone, Copy)]
struct HolderDuties<'a> {
    /// Interrupt this pid, while the test's marker exists.
    interrupt_pid: Option<i32>,
    /// Write these bytes to the inherited checkpoint descriptor.
    acknowledgement: Option<&'a [u8]>,
}

/// A running `zombie-holder` and the pipe end that tells it this root is still alive.
struct HeldGroup {
    _holder: std::process::Child,
    /// Never written. The kernel closes it when this root exits, and the holder reads its end
    /// to EOF to learn that the root can no longer be signalled.
    _launcher_alive: io::PipeWriter,
}

/// Read a path the zombie-holding modes need from the environment.
fn required_path(name: &str) -> Result<PathBuf, RunError> {
    env::var_os(name)
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| RunError::usage(format!("{name} is required")))
}

/// Start a `zombie-holder` and return once the owned group holds an exited, unreaped member.
///
/// From then until the supervisor's journal records `release_signal`, the owned group outlives
/// every live member this root started: Darwin answers a group signal with EPERM while it holds
/// only exited processes, which is the state a worker that is still tearing down leaves behind.
fn hold_owned_group_open(
    release_signal: libc::c_int,
    limits: FixtureLimits,
    duties: HolderDuties<'_>,
) -> Result<HeldGroup, RunError> {
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    // Both ends are close-on-exec; only the read end is handed on, as the holder's stdin.
    let (launcher_alive_reader, launcher_alive) =
        io::pipe().map_err(|error| RunError::fixture(format!("launcher pipe failed: {error}")))?;
    let mut command = Command::new(executable);
    command
        .args([
            "zombie-holder",
            &release_signal.to_string(),
            &limits.wall_time().as_millis().to_string(),
        ])
        .stdin(Stdio::from(launcher_alive_reader))
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    if let Some(pid) = duties.interrupt_pid {
        command.env(INTERRUPT_PID_ENV, pid.to_string());
    }
    if let Some(acknowledgement) = duties.acknowledgement {
        command.env(ACKNOWLEDGEMENT_ENV, to_hex(acknowledgement));
    }
    let mut holder = command
        .spawn()
        .map_err(|error| RunError::fixture(format!("zombie holder failed: {error}")))?;
    let stdout = holder
        .stdout
        .take()
        .ok_or_else(|| RunError::fixture("zombie holder stdout unavailable"))?;
    let mut line = String::new();
    io::BufReader::new(stdout)
        .read_line(&mut line)
        .map_err(|error| RunError::fixture(format!("zombie holder read failed: {error}")))?;
    if line.trim() != "HELD" {
        return Err(RunError::fixture(format!(
            "zombie holder never held the group: {line:?}"
        )));
    }
    Ok(HeldGroup {
        _holder: holder,
        _launcher_alive: launcher_alive,
    })
}

fn to_hex(bytes: &[u8]) -> String {
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut text, byte| {
            let _ = write!(text, "{byte:02x}");
            text
        })
}

fn from_hex(text: &str) -> Option<Vec<u8>> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    (0..text.len())
        .step_by(2)
        .map(|start| u8::from_str_radix(text.get(start..start + 2)?, 16).ok())
        .collect()
}

/// Leave the owned group, park one exited member inside it unreaped, and hold it until the
/// supervisor's journal records the signal number carried in the bytes slot.
///
/// The holder joins its own process group in the same session, so the supervisor's group signals
/// never reach it, and only it can reap the member it parks. It never does: once it exits, the
/// member is reparented and reaped, and the owned group disappears. It exits only after the
/// awaited signal record is in the journal, so that signal was sent while the group still held
/// the parked member; it then creates the hold record a test checks for. If the signal is never
/// recorded, the wall-time watchdog ends the hold and no hold record exists.
fn run_zombie_holder(limits: FixtureLimits) -> Result<(), RunError> {
    let release_signal = u8::try_from(limits.allocation_bytes())
        .ok()
        .filter(|signal| (1..=127).contains(signal))
        .ok_or_else(|| RunError::usage("release signal must be within 1..=127"))?;
    let journal = required_path(RELEASE_JOURNAL_ENV)?;
    let hold_record = required_path(HOLD_RECORD_ENV)?;
    let interrupt = env::var_os(INTERRUPT_PID_ENV)
        .map(|value| {
            let pid = value
                .to_str()
                .and_then(|text| text.parse::<i32>().ok())
                .filter(|pid| *pid > 1)
                .ok_or_else(|| RunError::usage("interrupt pid must be a pid above 1"))?;
            Ok((pid, required_path(INTERRUPT_MARKER_ENV)?))
        })
        .transpose()?;
    let acknowledgement = env::var_os(ACKNOWLEDGEMENT_ENV)
        .map(|value| {
            value
                .to_str()
                .and_then(from_hex)
                .ok_or_else(|| RunError::usage("acknowledgement must be hex"))
        })
        .transpose()?;
    // SAFETY: these process-group calls take no pointers; failure is checked before use.
    let owned_group = unsafe { libc::getpgrp() };
    // SAFETY: as above; moving this process into a new group of its own in the same session.
    if unsafe { libc::setpgid(0, 0) } == -1 {
        return Err(RunError::fixture(format!(
            "setpgid failed: {}",
            io::Error::last_os_error()
        )));
    }
    let executable = env::current_exe()
        .map_err(|error| RunError::fixture(format!("current executable unavailable: {error}")))?;
    let member = Command::new(executable)
        .args([
            "short-exit",
            "1",
            &limits.wall_time().as_millis().to_string(),
        ])
        .process_group(owned_group)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|error| RunError::fixture(format!("parked member failed: {error}")))?;
    let mut info = std::mem::MaybeUninit::<libc::siginfo_t>::zeroed();
    // SAFETY: `info` is writable for one siginfo_t, and WNOWAIT leaves the member unreaped.
    if unsafe {
        libc::waitid(
            libc::P_PID,
            member.id(),
            info.as_mut_ptr(),
            libc::WEXITED | libc::WNOWAIT,
        )
    } == -1
    {
        return Err(RunError::fixture(format!(
            "parked member wait failed: {}",
            io::Error::last_os_error()
        )));
    }
    write_phase("HELD")?;
    wait_for_launcher_exit()?;
    if let Some(acknowledgement) = acknowledgement {
        write_inherited_checkpoint_frame(&acknowledgement)?;
    }
    if let Some((pid, marker)) = interrupt {
        // The marker exists only while the test's supervisor runs, so a run that went wrong
        // never interrupts a test process that has moved on.
        if marker.exists() {
            // SAFETY: the pid was validated as above 1; SIGINT is a valid terminal signal.
            if unsafe { libc::kill(pid, libc::SIGINT) } == -1 {
                return Err(RunError::fixture(format!(
                    "interrupt failed: {}",
                    io::Error::last_os_error()
                )));
            }
        }
    }
    wait_for_recorded_signal(&journal, release_signal);
    File::create_new(&hold_record)
        .and_then(|mut file| writeln!(file, "released after signal {release_signal} was recorded"))
        .map_err(|error| RunError::fixture(format!("hold record failed: {error}")))?;
    // Dropping a `Child` neither kills nor reaps it, so the member stays parked until this exits.
    black_box(&member);
    Ok(())
}

/// Block until the launching root has exited.
///
/// Stdin is the read end of a pipe whose only write end the root holds. The kernel closes that
/// end while the root exits, after the root has stopped running and before it can be reaped, so
/// EOF here means no signal can reach the root any more.
fn wait_for_launcher_exit() -> Result<(), RunError> {
    let mut unexpected = Vec::new();
    io::stdin()
        .read_to_end(&mut unexpected)
        .map_err(|error| RunError::fixture(format!("launcher pipe read failed: {error}")))?;
    Ok(())
}

/// Write one frame to the checkpoint descriptor this process inherited from its launching root.
fn write_inherited_checkpoint_frame(frame: &[u8]) -> Result<(), RunError> {
    let fd: i32 = env::var(CHECKPOINT_FD_ENV)
        .map_err(|_| RunError::usage("checkpoint descriptor is required"))?
        .parse()
        .map_err(|_| RunError::usage("checkpoint descriptor must be numeric"))?;
    // SAFETY: the descriptor was inherited from the launching root, which has exited, so this
    // process is its only remaining user and closes it once, here.
    let mut channel = unsafe { File::from_raw_fd(fd) };
    channel
        .write_all(frame)
        .and_then(|()| channel.flush())
        .map_err(|error| RunError::protocol(format!("checkpoint ack failed: {error}")))
}

/// Poll the supervisor's journal until it holds a signal record for `signal`.
///
/// The record is written only after the signal attempt returned, so once it is present the
/// signal met the group while the parked member still held it open. The watchdog bounds the wait.
fn wait_for_recorded_signal(journal: &std::path::Path, signal: u8) {
    wait_for_journal(journal, |records| {
        records.iter().any(
            |record| matches!(&record.entry, JournalEntry::Signal(sent) if sent.signal == signal),
        )
    });
}

/// Poll the supervisor's journal until `condition` holds for its complete records, and return
/// them.
///
/// A journal that cannot be read yet is polled again, never taken as empty. The watchdog bounds
/// the wait.
fn wait_for_journal(
    journal: &std::path::Path,
    condition: impl Fn(&[JournalRecord]) -> bool,
) -> Vec<JournalRecord> {
    loop {
        if let Ok(recovery) = JournalRecovery::read(journal)
            && condition(&recovery.records)
        {
            return recovery.records;
        }
        thread::sleep(Duration::from_millis(1));
    }
}

/// Count the samples the supervisor journaled while it was running.
///
/// Its terminal records restate recent samples after a history reset; those are not new samples.
fn journaled_samples(records: &[JournalRecord]) -> usize {
    records
        .iter()
        .take_while(|record| !matches!(record.entry, JournalEntry::SampleHistoryReset))
        .filter(|record| matches!(record.entry, JournalEntry::Sample(_)))
        .count()
}

/// Park an exited member in the owned group, then idle with the default TERM disposition.
///
/// The holder interrupts this root's parent once TERM has ended the root, so a second terminal
/// event reaches the supervisor while the owned group is going away with no live member. The
/// group stays held until the KILL that event asks for is recorded.
fn run_term_held_zombie(limits: FixtureLimits) -> Result<(), RunError> {
    required_path(RELEASE_JOURNAL_ENV)?;
    required_path(HOLD_RECORD_ENV)?;
    required_path(INTERRUPT_MARKER_ENV)?;
    // SAFETY: getppid has no preconditions.
    let supervisor = unsafe { libc::getppid() };
    let held = hold_owned_group_open(
        libc::SIGKILL,
        limits,
        HolderDuties {
            interrupt_pid: Some(supervisor),
            acknowledgement: None,
        },
    )?;
    write_phase("READY mode=term-held-zombie")?;
    black_box(&held);
    loop {
        thread::park();
    }
}

fn read_checkpoint_request(channel: &mut File) -> Result<Option<CheckpointRequest>, RunError> {
    let Some(frame) = read_checkpoint_frame(channel)? else {
        return Ok(None);
    };
    CheckpointRequest::decode(&frame)
        .map(Some)
        .map_err(|error| RunError::protocol(error.to_string()))
}

fn read_checkpoint_frame(channel: &mut File) -> Result<Option<Vec<u8>>, RunError> {
    let mut header = [0_u8; 4];
    match channel.read_exact(&mut header) {
        Ok(()) => {}
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => {
            return Err(RunError::protocol(format!(
                "checkpoint request header failed: {error}"
            )));
        }
    }
    let body_len = u32::from_be_bytes(header) as usize;
    if body_len > MAX_CHECKPOINT_FRAME_BYTES {
        return Err(RunError::protocol("checkpoint request was oversized"));
    }
    let mut frame = Vec::with_capacity(4 + body_len);
    frame.extend_from_slice(&header);
    frame.resize(4 + body_len, 0);
    channel
        .read_exact(&mut frame[4..])
        .map_err(|error| RunError::protocol(format!("checkpoint request body failed: {error}")))?;
    Ok(Some(frame))
}

fn run_setsid() -> Result<(), RunError> {
    // SAFETY: setsid has no pointer arguments; failure is checked before reading identity values.
    if unsafe { libc::setsid() } == -1 {
        return Err(RunError::fixture(format!(
            "setsid failed: {}",
            io::Error::last_os_error()
        )));
    }
    // SAFETY: these identity getters have no preconditions and cannot invalidate memory.
    let (process_id, group_id, session_id) =
        unsafe { (libc::getpid(), libc::getpgrp(), libc::getsid(0)) };
    write_phase(&format!(
        "ESCAPED pid={process_id} pgid={group_id} sid={session_id}"
    ))
}

// Install the TERM-ignoring disposition every `ignore-term`-family mode relies on. Root and
// members of `fanout-ignore-term` call this identically, so a SIGTERM sent to any of them is
// provably ignored rather than merely unhandled by luck of timing.
fn install_ignore_term() -> Result<(), RunError> {
    // SAFETY: SIG_IGN is a valid signal disposition and SIGTERM is a valid signal number.
    if unsafe { libc::signal(libc::SIGTERM, libc::SIG_IGN) } == libc::SIG_ERR {
        return Err(RunError::fixture(format!(
            "signal failed: {}",
            io::Error::last_os_error()
        )));
    }
    Ok(())
}

fn run_ignore_term() -> Result<(), RunError> {
    install_ignore_term()?;
    // SAFETY: getpid has no preconditions.
    write_phase(&format!("READY mode=ignore-term pid={}", unsafe {
        libc::getpid()
    }))?;
    loop {
        thread::park();
    }
}

fn run_raw_fd() -> Result<(), RunError> {
    let fd: i32 = env::var("MLX_GUARD_FIXTURE_FD")
        .map_err(|_| RunError::usage("MLX_GUARD_FIXTURE_FD is required"))?
        .parse()
        .map_err(|_| RunError::usage("MLX_GUARD_FIXTURE_FD must be numeric"))?;
    // SAFETY: the harness passes an owned inherited descriptor and does not use it in the child.
    let mut output = unsafe { File::from_raw_fd(fd) };
    output
        .write_all(b"\0\0\0\x0ffixture-frame\0\xff")
        .and_then(|()| output.flush())
        .map_err(|error| RunError::fixture(format!("raw frame failed: {error}")))?;
    write_phase("DONE mode=raw-fd")
}

fn run_artifact_failure() -> Result<(), RunError> {
    let path = PathBuf::from(
        env::var_os("MLX_GUARD_FIXTURE_PATH")
            .ok_or_else(|| RunError::usage("MLX_GUARD_FIXTURE_PATH is required"))?,
    );
    match OpenOptions::new().write(true).create_new(true).open(&path) {
        Ok(file) => {
            drop(file);
            std::fs::remove_file(&path).map_err(|error| {
                RunError::artifact(format!(
                    "artifact cleanup failed for {}: {error}",
                    path.display()
                ))
            })?;
            Err(RunError::artifact(format!(
                "artifact create unexpectedly succeeded: {}",
                path.display()
            )))
        }
        Err(error) => Err(RunError::artifact(format!(
            "artifact create failed for {}: {error}",
            path.display()
        ))),
    }
}

fn expect_command<I>(lines: &mut I, expected: &str) -> Result<(), RunError>
where
    I: Iterator<Item = io::Result<String>>,
{
    match lines.next() {
        Some(Ok(command)) if command == expected => Ok(()),
        Some(Ok(command)) => Err(RunError::protocol(format!(
            "expected {expected:?}, got {command:?}"
        ))),
        Some(Err(error)) => Err(RunError::protocol(format!("stdin failed: {error}"))),
        None => Err(RunError::protocol(format!(
            "expected {expected:?}, got EOF"
        ))),
    }
}

/// Hand the harness the PIDs it has to clean up itself, when it asked to be told.
///
/// A supervised fixture writes its phases to an inherited stdout the harness cannot read back, so
/// a process the owned group can no longer reach is published through a harness-named file
/// instead. Without that variable the fixture publishes nothing.
fn publish_pids(pids: &[u32]) -> Result<(), RunError> {
    let Some(path) = env::var_os("MLX_GUARD_FIXTURE_PID_FILE") else {
        return Ok(());
    };
    let mut file = File::create(&path)
        .map_err(|error| RunError::fixture(format!("pid file create failed: {error}")))?;
    for pid in pids {
        writeln!(file, "{pid}")
            .map_err(|error| RunError::fixture(format!("pid file write failed: {error}")))?;
    }
    file.flush()
        .map_err(|error| RunError::fixture(format!("pid file flush failed: {error}")))
}

fn write_phase(value: &str) -> Result<(), RunError> {
    let stdout = io::stdout();
    let mut lock = stdout.lock();
    writeln!(lock, "{value}").map_err(|error| RunError::fixture(error.to_string()))?;
    lock.flush()
        .map_err(|error| RunError::fixture(error.to_string()))
}

struct RunError {
    code: u8,
    message: String,
}

impl RunError {
    fn usage(message: impl Into<String>) -> Self {
        Self {
            code: USAGE_EXIT,
            message: message.into(),
        }
    }

    fn protocol(message: impl Into<String>) -> Self {
        Self {
            code: PROTOCOL_EXIT,
            message: message.into(),
        }
    }

    fn fixture(message: impl Into<String>) -> Self {
        Self {
            code: FIXTURE_EXIT,
            message: message.into(),
        }
    }

    fn artifact(message: impl Into<String>) -> Self {
        Self {
            code: ARTIFACT_EXIT,
            message: message.into(),
        }
    }
}

struct SharedMapping {
    address: *mut libc::c_void,
    length: usize,
}

struct LiveSharedChild {
    pid: libc::pid_t,
    release_fd: libc::c_int,
    finished: bool,
}

struct AnonymousMapping {
    address: *mut libc::c_void,
    length: usize,
}

impl AnonymousMapping {
    fn new(length: usize) -> Result<Self, RunError> {
        let mapping = Self::new_uninitialized(length)?;
        mapping.fill_range(0, length, 0xA5);
        Ok(mapping)
    }

    fn new_uninitialized(length: usize) -> Result<Self, RunError> {
        // SAFETY: arguments describe a new private anonymous mapping; failure is checked.
        let address = unsafe {
            libc::mmap(
                ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_PRIVATE | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(RunError::fixture(format!(
                "mmap failed: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(Self { address, length })
    }

    fn fill_range(&self, start: usize, end: usize, value: u8) {
        assert!(start <= end && end <= self.length);
        // SAFETY: the asserted range lies within the writable mapping.
        unsafe {
            ptr::write_bytes(
                self.address.cast::<u8>().add(start),
                value,
                end.saturating_sub(start),
            );
        }
    }
}

impl Drop for AnonymousMapping {
    fn drop(&mut self) {
        // SAFETY: the address and length come from the successful mmap and are unmapped once here.
        let result = unsafe { libc::munmap(self.address, self.length) };
        if result != 0 {
            eprintln!("munmap failed: {}", io::Error::last_os_error());
        }
    }
}

impl SharedMapping {
    fn new(length: usize) -> Result<Self, RunError> {
        let mapping = Self::new_uninitialized(length)?;
        mapping.fill(0xA5);
        Ok(mapping)
    }

    fn new_uninitialized(length: usize) -> Result<Self, RunError> {
        // SAFETY: arguments describe a new anonymous mapping; MAP_FAILED is checked before writes.
        let address = unsafe {
            libc::mmap(
                ptr::null_mut(),
                length,
                libc::PROT_READ | libc::PROT_WRITE,
                libc::MAP_SHARED | libc::MAP_ANON,
                -1,
                0,
            )
        };
        if address == libc::MAP_FAILED {
            return Err(RunError::fixture(format!(
                "mmap failed: {}",
                io::Error::last_os_error()
            )));
        }
        Ok(Self { address, length })
    }

    fn fill(&self, value: u8) {
        // SAFETY: mmap returned a writable region of exactly `length` bytes.
        unsafe { ptr::write_bytes(self.address.cast::<u8>(), value, self.length) };
    }

    fn verify_shared_after_fork(&self) -> Result<(), RunError> {
        // SAFETY: after fork the child performs only one mapped-byte write and `_exit`, both valid
        // in the post-fork child of this multithreaded fixture. The parent checks waitpid.
        let child = unsafe { libc::fork() };
        if child == -1 {
            return Err(RunError::fixture(format!(
                "fork failed: {}",
                io::Error::last_os_error()
            )));
        }
        if child == 0 {
            // SAFETY: mmap returned at least one writable byte and the child exits immediately.
            unsafe {
                self.address.cast::<u8>().write(0x5A);
                libc::_exit(0);
            }
        }
        let mut status = 0;
        // SAFETY: `child` is the live PID returned by fork and `status` is writable.
        if unsafe { libc::waitpid(child, &raw mut status, 0) } != child || !libc::WIFEXITED(status)
        {
            return Err(RunError::fixture("shared-mapping child failed"));
        }
        // SAFETY: the mapping remains live and writable for its stored length.
        if unsafe { self.address.cast::<u8>().read() } != 0x5A {
            return Err(RunError::fixture(
                "mapping mutation was not shared across fork",
            ));
        }
        Ok(())
    }

    fn spawn_live_child(&self) -> Result<LiveSharedChild, RunError> {
        let mut ready_pipe = [-1; 2];
        let mut release_pipe = [-1; 2];
        // SAFETY: both arrays provide storage for the two descriptors written by pipe.
        if unsafe { libc::pipe(ready_pipe.as_mut_ptr()) } != 0 {
            return Err(RunError::fixture(format!(
                "ready pipe failed: {}",
                io::Error::last_os_error()
            )));
        }
        // SAFETY: both arrays provide storage for the two descriptors written by pipe.
        if unsafe { libc::pipe(release_pipe.as_mut_ptr()) } != 0 {
            close_fd(ready_pipe[0]);
            close_fd(ready_pipe[1]);
            return Err(RunError::fixture(format!(
                "release pipe failed: {}",
                io::Error::last_os_error()
            )));
        }

        // SAFETY: the child uses only async-signal-safe libc calls before `_exit`.
        let child = unsafe { libc::fork() };
        if child == -1 {
            for fd in ready_pipe.into_iter().chain(release_pipe) {
                close_fd(fd);
            }
            return Err(RunError::fixture(format!(
                "fork failed: {}",
                io::Error::last_os_error()
            )));
        }
        if child == 0 {
            // SAFETY: these descriptors belong to this process, the mapping has at least one byte,
            // and all operations below are async-signal-safe after fork.
            unsafe {
                libc::close(ready_pipe[0]);
                libc::close(release_pipe[1]);
                self.address.cast::<u8>().write(0x5A);
                let ready = [1_u8];
                if libc::write(ready_pipe[1], ready.as_ptr().cast(), 1) != 1 {
                    libc::_exit(70);
                }
                libc::close(ready_pipe[1]);
                let mut release = [0_u8];
                let read = libc::read(release_pipe[0], release.as_mut_ptr().cast(), 1);
                libc::close(release_pipe[0]);
                libc::_exit(if read >= 0 { 0 } else { 70 });
            }
        }

        close_fd(ready_pipe[1]);
        close_fd(release_pipe[0]);
        let mut ready = [0_u8];
        // SAFETY: ready_pipe[0] is an open read descriptor and `ready` is writable.
        let ready_bytes = unsafe { libc::read(ready_pipe[0], ready.as_mut_ptr().cast(), 1) };
        close_fd(ready_pipe[0]);
        // SAFETY: the mapping remains live and writable for its stored length.
        let shared_byte = unsafe { self.address.cast::<u8>().read() };
        if ready_bytes != 1 || ready[0] != 1 || shared_byte != 0x5A {
            close_fd(release_pipe[1]);
            wait_for_child(child);
            return Err(RunError::fixture("live shared-mapping child failed"));
        }
        Ok(LiveSharedChild {
            pid: child,
            release_fd: release_pipe[1],
            finished: false,
        })
    }
}

impl LiveSharedChild {
    fn finish(&mut self) -> Result<(), RunError> {
        if self.finished {
            return Ok(());
        }
        let release = [1_u8];
        // SAFETY: release_fd is the open write side retained by the parent.
        let written = unsafe { libc::write(self.release_fd, release.as_ptr().cast(), 1) };
        close_fd(self.release_fd);
        self.release_fd = -1;
        let exited_cleanly = wait_for_child(self.pid);
        self.finished = true;
        if written != 1 || !exited_cleanly {
            return Err(RunError::fixture("live shared-mapping child failed"));
        }
        Ok(())
    }
}

impl Drop for LiveSharedChild {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        close_fd(self.release_fd);
        self.release_fd = -1;
        wait_for_child(self.pid);
        self.finished = true;
    }
}

fn close_fd(fd: libc::c_int) {
    if fd >= 0 {
        // SAFETY: callers pass a descriptor they own and close at most once.
        unsafe {
            libc::close(fd);
        }
    }
}

fn wait_for_child(pid: libc::pid_t) -> bool {
    let mut status = 0;
    // SAFETY: pid came from a successful fork and status is writable.
    unsafe { libc::waitpid(pid, &raw mut status, 0) == pid && libc::WIFEXITED(status) }
}

impl Drop for SharedMapping {
    fn drop(&mut self) {
        // SAFETY: the address and length come from the successful mmap and are unmapped once here.
        let result = unsafe { libc::munmap(self.address, self.length) };
        if result != 0 {
            eprintln!("munmap failed: {}", io::Error::last_os_error());
        }
    }
}
