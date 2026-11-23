#![cfg(target_os = "macos")]
#![allow(unsafe_code)]

use std::fs;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mlx_guard_cli::{Notices, RuntimeResult, execute, parse_cli};
use mlx_guard_core::{
    Observed, PolicyState, ReportV1, SignalReason, SignalResult, SignalTarget, SupervisorOutcome,
    TerminalKind,
};

const FIXTURE: &str = env!("CARGO_BIN_EXE_mlx-guard-fixture");
/// Members the flood scenario spawns: past the 64-identity evidence cap, so the count cannot be
/// coming from the retained evidence list.
const FLOOD_MEMBERS: u64 = 70;
/// Name of the supervisor's own journal, which sits beside its `report.json`.
const SUPERVISOR_JOURNAL: &str = ".report.json.journal";
/// What a missing hold record means, for the tests whose daemonizing intermediate must let go.
const HOLD_NOT_RELEASED: &str = "the intermediate's hold never ended normally: it did not see two \
    new journaled samples after the escape and then exit 0";
static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);
static RUNTIME_LOCK: Mutex<()> = Mutex::new(());

struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new() -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mlx-guard-escape-{}-{timestamp}-{sequence}",
            std::process::id()
        ));
        fs::create_dir(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o700)).unwrap();
        Self(path)
    }
}

impl Drop for TestDirectory {
    fn drop(&mut self) {
        fs::remove_dir_all(&self.0).unwrap();
    }
}

/// Report whether the pid still names a process at all.
///
/// A zombie answers `kill(pid, 0)` with success, so this stays true from the moment an escapee
/// dies until its new parent reaps it. Only `ESRCH` settles the question.
fn process_exists(pid: i32) -> bool {
    // SAFETY: signal zero only probes the fixture pid's liveness and delivers nothing.
    unsafe {
        libc::kill(pid, 0) == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
    }
}

/// Wait until the pid names nothing, bounded by a shared deadline rather than a fixed sleep.
///
/// An escapee this test kills is an orphan, so `launchd` reaps its zombie; the wait therefore
/// polls for the reaped state instead of stopping at the kill. The deadline is an argument so a
/// sweep over seventy escapees is bounded once in total rather than once per pid.
fn wait_until_gone(pid: i32, deadline: Instant) -> bool {
    while process_exists(pid) && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    !process_exists(pid)
}

/// Kill and reap the escapees a scenario created, including when an assertion panics first.
///
/// The owned process group cannot reach a process that left it, so this test is the only owner
/// these processes have left.
struct EscapeeCleanup(Vec<i32>);

impl Drop for EscapeeCleanup {
    fn drop(&mut self) {
        for pid in &self.0 {
            // SAFETY: the pid names an escapee this test's own fixture published.
            unsafe { libc::kill(*pid, libc::SIGKILL) };
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        for pid in &self.0 {
            // A failed wait must not panic here: unwinding out of a drop during another panic
            // aborts the whole test binary and hides the real assertion.
            let gone = wait_until_gone(*pid, deadline);
            assert!(
                gone || thread::panicking(),
                "escapee {pid} outlived cleanup"
            );
        }
    }
}

/// Read the escapee PIDs the fixture published for a test that must clean them up itself.
///
/// A scenario that never publishes the file left nothing outside the owned group, so an absent
/// file reads as no escapees rather than as a failure; each test asserts the count it expects.
fn published_pids(path: &Path) -> Vec<i32> {
    let contents = match fs::read_to_string(path) {
        Ok(contents) => contents,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Vec::new(),
        Err(error) => panic!(
            "escapee pids at {} were unreadable: {error}",
            path.display()
        ),
    };
    contents
        .lines()
        .map(|line| {
            line.trim()
                .parse()
                .unwrap_or_else(|error| panic!("published pid line {line:?} was unusable: {error}"))
        })
        .collect()
}

/// Supervise one escaping fixture command under a footprint limit no fixture can reach.
///
/// Returns the runtime lock, the process result, the final report, and every escapee PID the
/// fixture published. The caller holds the lock until its own escapee cleanup is done, so a
/// second run never samples while another scenario's escapees are still being reaped.
fn run_escape_scenario(
    wall_time: &str,
    command: &[&str],
) -> (MutexGuard<'static, ()>, RuntimeResult, ReportV1, Vec<i32>) {
    let run = run_sampled_escape_scenario(wall_time, "10ms", SUPERVISOR_JOURNAL, command);
    (run.runtime_lock, run.result, run.report, run.escapees)
}

/// What one supervised escape scenario left behind.
struct EscapeRun {
    runtime_lock: MutexGuard<'static, ()>,
    result: RuntimeResult,
    report: ReportV1,
    /// Every escapee PID the fixture published.
    escapees: Vec<i32>,
    /// Whether the fixture recorded that a daemonizing intermediate's hold ended normally.
    hold_recorded: bool,
}

/// Supervise one escaping fixture command at the given sampling interval.
///
/// The fixture is also told which journal releases its hold, so a fixture that must outlast a
/// sample can wait for the supervisor's own record of one instead of guessing with a timer.
/// `release_journal` is a file name in the scenario's directory: `SUPERVISOR_JOURNAL`, or a name
/// nothing ever creates for a hold that must never be released.
fn run_sampled_escape_scenario(
    wall_time: &str,
    sample_interval: &str,
    release_journal: &str,
    command: &[&str],
) -> EscapeRun {
    let runtime_lock = RUNTIME_LOCK.lock().unwrap_or_else(PoisonError::into_inner);
    let directory = TestDirectory::new();
    let report_path = directory.0.join("report.json");
    let pid_path = directory.0.join("escapees.pid");
    let pid_file_assignment = format!("MLX_GUARD_FIXTURE_PID_FILE={}", pid_path.display());
    let journal_assignment = format!(
        "MLX_GUARD_FIXTURE_RELEASE_JOURNAL={}",
        directory.0.join(release_journal).display()
    );
    let hold_record = directory.0.join("hold.released");
    let hold_record_assignment = format!("MLX_GUARD_FIXTURE_HOLD_RECORD={}", hold_record.display());
    let mut arguments = vec![
        "mlx-guard",
        "run",
        "--max-footprint",
        "1TiB",
        "--wall-time",
        wall_time,
        "--sample-interval",
        sample_interval,
        "--report",
        report_path.to_str().unwrap(),
        "--env",
        pid_file_assignment.as_str(),
        "--env",
        journal_assignment.as_str(),
        "--env",
        hold_record_assignment.as_str(),
        "--",
    ];
    arguments.extend_from_slice(command);
    let parsed = parse_cli(arguments).unwrap();

    let result = execute(parsed, &mut Notices::default());

    let report = ReportV1::from_json(&fs::read_to_string(&report_path).unwrap()).unwrap();
    EscapeRun {
        runtime_lock,
        result,
        report,
        escapees: published_pids(&pid_path),
        hold_recorded: hold_record.try_exists().unwrap(),
    }
}

#[test]
fn a_setsid_escape_is_counted_once_and_an_empty_group_is_not_containment() {
    // Catches counting one escapee once per sample, and catches presenting an emptied owned group
    // as containment while a process this run started keeps running outside it.
    let (_runtime_lock, result, report, escapees) =
        run_escape_scenario("300ms", &[FIXTURE, "setsid-parent", "1", "4000"]);
    let _cleanup = EscapeeCleanup(escapees.clone());

    assert_eq!(escapees.len(), 1, "the fixture published {escapees:?}");
    assert_eq!(result.outcome, SupervisorOutcome::PolicyIntervention);
    assert_eq!(report.outcome.kind, TerminalKind::PolicyIntervention);
    assert_eq!(
        report.escape.detected,
        Observed::Available { value: true },
        "{report:#?}"
    );
    assert_eq!(report.escape.escaped_count, Some(1), "{report:#?}");
    // The wall's TERM really was delivered to the owned group, and every signal this run sent
    // aimed there: none ever aimed at the escapee, which is exactly why the group going quiet is
    // not containment. The `any` is what keeps the `all` from passing over an empty list.
    assert!(
        report.signals.iter().any(|signal| {
            signal.signal == 15
                && signal.target == SignalTarget::OwnedProcessGroup
                && signal.reason == Some(SignalReason::WallTime)
                && signal.result == SignalResult::Delivered
        }),
        "{report:#?}"
    );
    assert!(
        report
            .signals
            .iter()
            .all(|signal| signal.target == SignalTarget::OwnedProcessGroup),
        "{report:#?}"
    );
    assert!(
        process_exists(escapees[0]),
        "the escapee must still be running after the owned group is gone"
    );
}

#[test]
fn a_daemonized_grandchild_is_a_counted_escape() {
    // Catches losing a daemonized descendant once its intermediate exits, and catches counting
    // that exited intermediate as a second escape.
    //
    // The fixture's intermediate stays alive until the supervisor's journal holds a sample taken
    // after the grandchild left the owned group, so the escape is seen however slowly the loop
    // samples; the test below proves that at a one-second interval.
    //
    // The wall is what ends this run, not what it measures: daemonizing costs three sequential
    // process launches plus two sampling intervals, about 50 ms on an idle machine. Both cushions
    // stay above a second for a starved runner: the run outlasts the daemonizing by over 1.9 s,
    // and the fixture's own watchdog outlasts the run by 2 s.
    let EscapeRun {
        runtime_lock: _runtime_lock,
        result,
        report,
        escapees,
        hold_recorded,
    } = run_sampled_escape_scenario(
        "2s",
        "10ms",
        SUPERVISOR_JOURNAL,
        &[FIXTURE, "daemonize", "1", "4000"],
    );
    let _cleanup = EscapeeCleanup(escapees.clone());

    assert_eq!(escapees.len(), 1, "the fixture published {escapees:?}");
    assert!(hold_recorded, "{HOLD_NOT_RELEASED}");
    assert_eq!(result.outcome, SupervisorOutcome::PolicyIntervention);
    assert_eq!(
        report.escape.detected,
        Observed::Available { value: true },
        "{report:#?}"
    );
    assert_eq!(report.escape.escaped_count, Some(1), "{report:#?}");
    assert!(
        process_exists(escapees[0]),
        "the daemon must still be running after the owned group is gone"
    );
}

#[test]
fn a_daemonized_grandchild_is_counted_however_slowly_the_supervisor_samples() {
    // Catches a daemonizing fixture whose intermediate exits on a timer before any sample has
    // seen the grandchild through it: at a one-second interval no sample can land inside a short
    // fixed hold, so the escape would go uncounted for reasons that have nothing to do with the
    // tracker. The same tracker bug as above also turns this red.
    //
    // The intermediate is released by the supervisor's second journaled sample after the
    // announcement, about two intervals; the wall gives that about two more seconds, so a launch
    // that slips the release by one sample still ends before the wall, and the fixture's own
    // watchdog outlasts the run by 2 s.
    //
    // "Two more samples" holds because the supervisor's run loop samples and journals on one
    // thread: `sample_once` in the CLI's runtime takes a sample, then records it, before the next
    // sample starts. The first record after the baseline read may come from a snapshot already in
    // flight at that read, but the second one's snapshot began only after the first was recorded,
    // so after the read. A supervisor that overlapped snapshots, or started the next one before
    // recording the last, would break that count.
    let EscapeRun {
        runtime_lock: _runtime_lock,
        result,
        report,
        escapees,
        hold_recorded,
    } = run_sampled_escape_scenario(
        "4s",
        "1s",
        SUPERVISOR_JOURNAL,
        &[FIXTURE, "daemonize", "1", "6000"],
    );
    let _cleanup = EscapeeCleanup(escapees.clone());

    // This checks the interval the run was configured with, not the cadence it achieved.
    assert_eq!(report.configuration.sample_interval_ms, 1000, "{report:#?}");
    assert_eq!(escapees.len(), 1, "the fixture published {escapees:?}");
    assert!(hold_recorded, "{HOLD_NOT_RELEASED}");
    assert_eq!(result.outcome, SupervisorOutcome::PolicyIntervention);
    assert_eq!(
        report.escape.detected,
        Observed::Available { value: true },
        "{report:#?}"
    );
    assert_eq!(report.escape.escaped_count, Some(1), "{report:#?}");
    assert!(
        process_exists(escapees[0]),
        "the daemon must still be running after the owned group is gone"
    );
}

#[test]
fn a_daemon_whose_hold_is_never_released_is_still_published_for_cleanup() {
    // Catches publishing the daemon's PID only after the hold: this hold waits on a journal that
    // never exists, so it sees no sample and lasts until the wall's TERM, and a PID written after
    // it would never reach the test that has to end the daemon. Also catches a hold record
    // written before the hold has ended.
    //
    // The fixture's own watchdog outlasts the run by 7 s, longer than the 5 s the cleanup waits,
    // so only the cleanup's own signal can end the daemon in time.
    let EscapeRun {
        runtime_lock: _runtime_lock,
        result,
        report,
        escapees,
        hold_recorded,
    } = run_sampled_escape_scenario(
        "2s",
        "10ms",
        "never-created.journal",
        &[FIXTURE, "daemonize", "1", "9000"],
    );
    let cleanup = EscapeeCleanup(escapees.clone());

    assert_eq!(escapees.len(), 1, "the fixture published {escapees:?}");
    assert!(
        !hold_recorded,
        "a hold that saw no sample was recorded as released"
    );
    assert_eq!(result.outcome, SupervisorOutcome::PolicyIntervention);
    assert!(
        report.signals.iter().any(|signal| {
            signal.signal == 15
                && signal.target == SignalTarget::OwnedProcessGroup
                && signal.reason == Some(SignalReason::WallTime)
                && signal.result == SignalResult::Delivered
        }),
        "{report:#?}"
    );
    assert!(
        process_exists(escapees[0]),
        "the daemon must still be running after the owned group is gone"
    );
    drop(cleanup);
    assert!(
        !process_exists(escapees[0]),
        "the cleanup must have ended the daemon"
    );
}

#[test]
fn a_plain_double_fork_reparents_without_escaping() {
    // Catches reading a reparented descendant as an escape: it left its parent, not the owned
    // process group, so the group's own termination still reaches it.
    let (_runtime_lock, result, report, _escapees) =
        run_escape_scenario("300ms", &[FIXTURE, "double-fork", "1", "800"]);

    assert_eq!(result.outcome, SupervisorOutcome::PolicyIntervention);
    assert_eq!(
        report.escape.detected,
        Observed::Available { value: false },
        "{report:#?}"
    );
    assert_eq!(report.escape.escaped_count, None, "{report:#?}");
    // The reparented grandchild kept the owned PGID, so the group signal reached it and this test
    // has nothing of its own to clean up. `Delivered` is load-bearing here: a signal the
    // supervisor recorded as `ProcessMissing` would prove the opposite of containment.
    assert!(
        report.signals.iter().any(|signal| {
            signal.signal == 15
                && signal.target == SignalTarget::OwnedProcessGroup
                && signal.reason == Some(SignalReason::WallTime)
                && signal.result == SignalResult::Delivered
        }),
        "{report:#?}"
    );
}

#[test]
fn a_flood_past_the_evidence_cap_counts_every_escape_exactly() {
    // Catches a count bounded by the 64-identity evidence cap, and catches a count that grows per
    // sample instead of per distinct escaped identity.
    // Measured spawn ramp for all seventy members on an idle M1 Max: 45-50 ms to the published
    // announcement. The run outlasts that by ~3 s and the fixture's own watchdog outlasts the run
    // by 2 s, so neither ceiling closes on a starved runner's slower burst. Members still live
    // 2 s each, which is hundreds of overlapping samples per member either way.
    let members = FLOOD_MEMBERS.to_string();
    let (_runtime_lock, result, report, escapees) =
        run_escape_scenario("3s", &[FIXTURE, "escape-flood", members.as_str(), "5000"]);
    let _cleanup = EscapeeCleanup(escapees.clone());

    assert_eq!(
        u64::try_from(escapees.len()).unwrap(),
        FLOOD_MEMBERS,
        "the fixture published {escapees:?}"
    );
    assert_eq!(
        report.escape.detected,
        Observed::Available { value: true },
        "{report:#?}"
    );
    // Exact equality on purpose. Members 65-70 sit above the 64-identity evidence cap, where the
    // counted mark lives only on the per-sample tracked set, so the counting contract in
    // `identity.rs` allows a single observation gap to surface 71. A 71 in CI is a ruling to
    // escalate against that contract, never a licence to widen this bound: an inexact bound would
    // also stop catching a count that grows per sample instead of per distinct escaped identity.
    assert_eq!(
        report.escape.escaped_count,
        Some(FLOOD_MEMBERS),
        "{report:#?}"
    );
    // A flood must not be read as measurement loss: the escapees are observed, not missing.
    assert!(
        report
            .transitions
            .iter()
            .all(|transition| transition.to != PolicyState::SupervisorError),
        "{report:#?}"
    );
    assert_eq!(result.outcome, SupervisorOutcome::PolicyIntervention);
    assert_eq!(report.outcome.kind, TerminalKind::PolicyIntervention);
    assert!(
        report.signals.iter().any(|signal| {
            signal.signal == 15
                && signal.target == SignalTarget::OwnedProcessGroup
                && signal.reason == Some(SignalReason::WallTime)
                && signal.result == SignalResult::Delivered
        }),
        "{report:#?}"
    );
}
