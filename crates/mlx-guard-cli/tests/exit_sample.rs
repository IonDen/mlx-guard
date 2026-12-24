//! The sample taken after the command exited but before it was reaped, through the real binary.
//!
//! A command that has exited stays in the process table until the supervisor waits for it, and a
//! sample taken in that window measures no process at all. The supervisor asks once per loop pass
//! whether the command has ended, and takes a sample when the answer is no, so a run reaches the
//! window only when the exit falls between the two. These tests remove the luck.
//!
//! The supervisor runs with a small interposer library on `DYLD_INSERT_LIBRARIES`. It replaces
//! `waitpid`, the call behind the supervisor's question, and answers from one look of its own,
//! `waitid(WEXITED | WNOHANG | WNOWAIT)`, which reaps nothing. While the command runs the answer
//! is 0, as the real call would give. Once the command has exited, the first three calls are
//! still answered 0, "still running", and every later one goes to the real `waitpid`. The real
//! call is not made before the three answers are withheld, so an exit cannot be reaped between
//! the look and the answer, whenever it falls. Each withheld answer sends the supervisor on to
//! one sample, so every run takes three samples of a command that is gone. No load, no sleep and
//! no source change is involved.
//!
//! Every test proves that its run reached the window, twice: by the marker file in which the
//! library counts the answers it withheld, and by the report, which must end with at least three
//! samples of 0 B. A run that misses either one fails.
//!
//! The library is compiled from the C source below with the system `cc`, the same tool the Rust
//! toolchain links with on macOS, into the test's own scratch directory. A missing or failing
//! `cc` fails the test; it never skips. The library belongs in the supervisor only, so every run
//! passes `--clear-env` and the command starts without `DYLD_INSERT_LIBRARIES`.
//!
//! One run per mode is enough: the two `run` tests read the same one.
#![cfg(target_os = "macos")]

use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Write as _;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use mlx_guard_core::{Observed, PolicyState, ReportV1};

const GUARD: &str = env!("CARGO_BIN_EXE_mlx-guard");
const CLEARED: &str = "mlx-guard: warning cleared: ";
/// `--max-footprint 140MiB`: warning 126 MiB, recovery 112 MiB, emergency 154 MiB. The allocate
/// fixture holds 128 MiB (its own ceiling) plus a base of about 1.2 MiB, which sits in the band
/// and short of the limit.
const LIMIT: &str = "140MiB";
const ALLOCATION: &str = "134217728";
const ALLOCATION_BYTES: u64 = 134_217_728;
const WARNING_BYTES: u64 = 132_120_576;
const LIMIT_BYTES: u64 = 146_800_640;
/// The fixture's wall-time watchdog ends each run with exit code 124 while the allocation is
/// still mapped, so the memory goes only with the process. Closing stdin or sending `exit`
/// would unmap it first, a real recovery these tests must not see. The allocation reaches the
/// band about 25 ms into a run on an M1 Max; one second leaves a host that needs 140 ms for a
/// sample several samples in the band.
const WALL_MS: &str = "1000";
const FIXTURE_EXIT: i32 = 124;
/// One run ends just after the fixture's one-second watchdog; a supervisor still running at 10 s
/// is stuck.
const RUN_DEADLINE: Duration = Duration::from_secs(10);
/// The interposer's variable, which the supervised command must not inherit.
const INSERT_ENV: &str = "DYLD_INSERT_LIBRARIES";
/// Set by the test for the interposer: the file in which it counts the answers it withheld.
const MARKER_ENV: &str = "EXIT_SAMPLE_HOLD_MARKER";
/// What the marker reads after a full hold: the library counted three answers it withheld from a
/// command that had exited. Answers given while the command runs are not counted. The number is
/// `HELD_SAMPLES`, and the library's own count in `HOLD_SOURCE`.
const FULL_HOLD: &str = "withheld 3\n";
/// The samples of a gone command that three withheld answers produce. The exit can also land
/// between a poll and its sample without help, which adds one more. It must not be less than the
/// run's `max_missing_samples`, the number of missing samples in a row at which the supervisor
/// gives up; every run checks that against its own report.
const HELD_SAMPLES: usize = 3;

/// The `waitpid` interposer. Until it has withheld three answers, it decides every call that
/// would not block (`WNOHANG`) and names one child from `waitid` alone. `si_pid` left at 0 means
/// the child is running: the answer is 0, as the real call would give, and nothing is counted.
/// `si_pid` equal to the child means it has exited: the answer is counted, marked and withheld.
/// The real call is made only when `waitid` fails, for every other kind of call, and for all
/// calls after the third withheld answer. The caller's `errno` survives an answer of 0.
const HOLD_SOURCE: &str = r#"#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <unistd.h>

static int withheld = 0;

static void write_marker(void) {
    const char *marker = getenv("EXIT_SAMPLE_HOLD_MARKER");
    if (marker == NULL) {
        return;
    }
    int fd = open(marker, O_WRONLY | O_CREAT | O_TRUNC, 0600);
    if (fd >= 0) {
        dprintf(fd, "withheld %d\n", withheld);
        close(fd);
    }
}

static pid_t hold_waitpid(pid_t pid, int *status, int options) {
    if (withheld < 3 && pid > 0 && (options & WNOHANG) != 0) {
        int saved = errno;
        siginfo_t info;
        memset(&info, 0, sizeof(info));
        int looked = waitid(P_PID, (id_t)pid, &info, WEXITED | WNOHANG | WNOWAIT) == 0;
        if (looked && info.si_pid == pid) {
            withheld++;
            write_marker();
        }
        errno = saved;
        if (looked) {
            return 0;
        }
    }
    return waitpid(pid, status, options);
}

__attribute__((used)) static struct {
    const void *replacement;
    const void *replacee;
} interposers[] __attribute__((section("__DATA,__interpose"))) = {
    {(const void *)hold_waitpid, (const void *)waitpid},
};
"#;

/// Held while a mode makes its run, so no more than one 128 MiB fixture is alive at once even
/// when the test harness runs the two modes' tests on parallel threads.
static ONE_FIXTURE_AT_A_TIME: Mutex<()> = Mutex::new(());

/// The number of the next scratch directory this process makes; it keeps two directories made at
/// the same clock reading apart.
static NEXT_DIRECTORY: AtomicU64 = AtomicU64::new(0);

/// An owner-only scratch directory (the supervisor refuses any other), removed on drop.
struct TestDirectory(PathBuf);

impl TestDirectory {
    fn new(mode: Mode) -> Self {
        let timestamp = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let sequence = NEXT_DIRECTORY.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir().join(format!(
            "mlx-guard-exit-sample-{}-{}-{timestamp}-{sequence}",
            mode.subcommand(),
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

/// The fixture lives in another crate of this workspace: `MLX_GUARD_FIXTURE` wins, otherwise it
/// sits next to the supervisor in the target directory, where a workspace build puts it.
fn fixture() -> PathBuf {
    let path = std::env::var_os("MLX_GUARD_FIXTURE").map_or_else(
        || Path::new(GUARD).with_file_name("mlx-guard-fixture"),
        PathBuf::from,
    );
    assert!(
        path.is_file(),
        "no fixture at {}; run `cargo build -p mlx-guard-test-support --bin mlx-guard-fixture`",
        path.display()
    );
    path
}

/// Compile `source_text` with the system `cc` into `directory`, as `name`, passing `flags` first.
fn compile(directory: &Path, name: &str, source_text: &str, flags: &[&str]) -> PathBuf {
    let source = directory.join(format!("{name}.c"));
    let output_path = directory.join(name);
    fs::write(&source, source_text).unwrap();
    let output = Command::new("cc")
        .args(flags)
        .arg("-o")
        .arg(&output_path)
        .arg(&source)
        .output()
        .expect("the system C compiler `cc` must be available to build the test's helpers");
    assert!(
        output.status.success(),
        "{name} must compile: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output_path
}

/// The two ways the binary supervises a command, each with its own sampling loop.
#[derive(Clone, Copy, Debug)]
enum Mode {
    /// `mlx-guard run --max-footprint 140MiB`: the allocation sits in the warning band.
    Enforce,
    /// `mlx-guard observe`: no limit, no band, no intervention.
    Observe,
}

impl Mode {
    const fn subcommand(self) -> &'static str {
        match self {
            Self::Enforce => "run",
            Self::Observe => "observe",
        }
    }
}

/// What one allocate-then-exit run left behind.
struct ExitRun {
    mode: Mode,
    code: Option<i32>,
    stderr: String,
    /// The interposer's marker, when it withheld any answer.
    marker: Option<String>,
    report: ReportV1,
}

impl ExitRun {
    /// How many samples at the end of the report measured nobody, which the report records as an
    /// available 0. A live process never reads 0 B, so each was taken after the command exited.
    fn samples_after_exit(&self) -> usize {
        self.report
            .samples
            .iter()
            .rev()
            .take_while(|window| {
                window.aggregate_footprint_bytes == Observed::Available { value: 0 }
            })
            .count()
    }

    /// Everything the run left behind, printed by every failure message. Equal samples in a row
    /// print once, with their count.
    fn observed(&self) -> String {
        let mut samples = String::new();
        for equal in self
            .report
            .samples
            .chunk_by(|a, b| a.aggregate_footprint_bytes == b.aggregate_footprint_bytes)
        {
            let footprint = &equal[0].aggregate_footprint_bytes;
            write!(samples, "\n  {} x {footprint:?}", equal.len()).unwrap();
        }
        format!(
            "{:?} run:\nexit {:?}\nstderr {:?}\nhold marker {:?}\ntransitions {:?}\nsample \
             footprints in bytes:{samples}",
            self.mode, self.code, self.stderr, self.marker, self.report.transitions
        )
    }

    /// Fails unless the run took three samples of a command that had exited, and three are enough
    /// to reach the supervisor's missing-sample limit: the interposer must have withheld three
    /// answers, and the report must end with the samples that followed them.
    fn assert_reached_the_exit_window(&self) {
        let limit = self.report.configuration.max_missing_samples;
        assert!(
            HELD_SAMPLES >= usize::try_from(limit).unwrap(),
            "the supervisor gives up after {limit} missing samples in a row, but a run holds only \
             {HELD_SAMPLES}, so samples counted as missing would go unseen; raise `HELD_SAMPLES`, \
             the text of `FULL_HOLD` and the library's count in `HOLD_SOURCE` to {limit}:\n{}",
            self.observed()
        );
        assert_eq!(
            self.marker.as_deref(),
            Some(FULL_HOLD),
            "the hold never engaged for its three answers, so this run did not test the samples \
             taken after the command exited:\n{}",
            self.observed()
        );
        let samples = self.samples_after_exit();
        assert!(
            samples >= HELD_SAMPLES,
            "the report must end with at least {HELD_SAMPLES} samples of 0 B, one for each \
             withheld answer, but ends with {samples}:\n{}",
            self.observed()
        );
    }
}

/// One supervised run: allocate 128 MiB, then hold until the fixture's watchdog exits.
fn allocate_then_exit(directory: &Path, mode: Mode) -> ExitRun {
    let library = compile(directory, "hold.dylib", HOLD_SOURCE, &["-dynamiclib"]);
    let marker_path = directory.join("hold-marker");
    let report_path = directory.join("report.json");
    let stderr_path = directory.join("stderr.txt");
    let mut command = Command::new(GUARD);
    command.arg(mode.subcommand());
    if matches!(mode, Mode::Enforce) {
        command.args(["--max-footprint", LIMIT]);
    }
    let mut child = command
        .args(["--sample-interval", "10ms", "--clear-env"])
        .arg("--report")
        .arg(&report_path)
        .arg("--")
        .arg(fixture())
        .args(["allocate", ALLOCATION, WALL_MS])
        .env(INSERT_ENV, &library)
        .env(MARKER_ENV, &marker_path)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(File::create(&stderr_path).unwrap())
        .spawn()
        .expect("the supervisor must start");
    // Held open until the supervisor is done: end of file would make the fixture return and
    // unmap before it exits.
    let mut stdin = child.stdin.take().expect("stdin is piped");
    stdin.write_all(b"allocate\n").unwrap();
    let deadline = Instant::now() + RUN_DEADLINE;
    let status = loop {
        if let Some(status) = child.try_wait().expect("the supervisor must be waited for") {
            break status;
        }
        if Instant::now() >= deadline {
            child.kill().ok();
            child.wait().ok();
            panic!("{mode:?} run: the supervisor was still running after {RUN_DEADLINE:?}");
        }
        thread::sleep(Duration::from_millis(5));
    };
    drop(stdin);
    let stderr = fs::read_to_string(&stderr_path).unwrap();
    let report = ReportV1::from_json(&fs::read_to_string(&report_path).unwrap_or_else(|error| {
        panic!("{mode:?} run: no final report ({error}); stderr: {stderr}")
    }))
    .expect("the final report must validate");
    let run = ExitRun {
        mode,
        code: status.code(),
        stderr,
        marker: fs::read_to_string(&marker_path).ok(),
        report,
    };

    // Preconditions: the run held its memory (in the band, when enforcing). A failure here is
    // the machine, not the bug these tests look for.
    match mode {
        Mode::Enforce => {
            let entered: Vec<_> = run
                .report
                .transitions
                .iter()
                .filter(|record| {
                    record.from == PolicyState::Normal && record.to == PolicyState::Warning
                })
                .collect();
            assert_eq!(
                entered.len(),
                1,
                "the run must enter the band once:\n{}",
                run.observed()
            );
            let footprint = entered[0]
                .aggregate_footprint_bytes
                .expect("the crossing record carries its sample");
            assert!(
                (WARNING_BYTES..LIMIT_BYTES).contains(&footprint),
                "the crossing must sit in the band: {footprint}\n{}",
                run.observed()
            );
        }
        Mode::Observe => assert!(
            run.report.samples.iter().any(|window| matches!(
                window.aggregate_footprint_bytes,
                Observed::Available { value } if value >= ALLOCATION_BYTES
            )),
            "the run must measure the 128 MiB allocation:\n{}",
            run.observed()
        ),
    }
    run
}

/// The run of one mode, made while no other fixture is alive.
fn make_run(mode: Mode) -> ExitRun {
    let _one_fixture = ONE_FIXTURE_AT_A_TIME
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let directory = TestDirectory::new(mode);
    allocate_then_exit(&directory.0, mode)
}

/// The enforcing run both `run` tests read, made once per test binary.
fn enforce_run() -> &'static ExitRun {
    static RUN: OnceLock<ExitRun> = OnceLock::new();
    RUN.get_or_init(|| make_run(Mode::Enforce))
}

#[test]
fn a_command_that_exits_in_the_band_never_reads_as_a_recovery() {
    // Bug: a sample taken after the command exited but before it was reaped measures nobody,
    // sums to 0 B, and that 0 B clears the warning: a "warning cleared ... 0 B" line and a
    // warning -> normal record at 0 B for a footprint that never fell (the skip removed, or the
    // policy and band fed above it in `run`).
    // Forced: three such samples, taken while the run is in the warning band.
    let run = enforce_run();
    let cleared: Vec<&str> = run
        .stderr
        .lines()
        .filter(|line| line.starts_with(CLEARED))
        .collect();
    let recovered_at_zero = run.report.transitions.iter().any(|record| {
        record.from == PolicyState::Warning
            && record.to == PolicyState::Normal
            && record.aggregate_footprint_bytes == Some(0)
    });
    assert!(
        cleared.is_empty() && !recovered_at_zero,
        "the command's exit must not read as a recovery:\n{}",
        run.observed()
    );
    run.assert_reached_the_exit_window();
}

#[test]
fn a_command_that_exits_in_the_band_ends_with_its_own_exit_code() {
    // Bug: a sample taken after the command exited but before it was reaped counts as a missing
    // one, or reads as a fault, and fails the run closed (supervisor error, TERM, exit 70)
    // although the command ended on its own.
    // Forced: three such samples in a row, exactly the number of missing samples at which the
    // supervisor gives up, so counting them as missing reaches that limit here.
    let run = enforce_run();
    let failed_closed = run
        .report
        .transitions
        .iter()
        .any(|record| record.to == PolicyState::SupervisorError);
    assert!(
        run.code == Some(FIXTURE_EXIT) && !failed_closed,
        "the run must end with the command's own exit code {FIXTURE_EXIT} and no supervisor \
         error:\n{}",
        run.observed()
    );
    run.assert_reached_the_exit_window();
}

#[test]
fn an_observed_command_that_exits_keeps_its_exit_code_and_records_no_transition() {
    // Bug: `observe` counts the samples that measured nobody as missing and fails the run closed
    // (a supervisor-error record, not the command's own exit code). Observe never moves between
    // policy states on a reading, so a report that records any transition here, a warning ->
    // normal one at 0 B included, is wrong. A skip placed above the report write is caught too:
    // the report then lacks the samples of 0 B.
    // Forced: three such samples in a row, the number of missing samples at which `observe`
    // gives up.
    let run = make_run(Mode::Observe);
    assert!(
        run.code == Some(FIXTURE_EXIT) && run.report.transitions.is_empty(),
        "the observed run must end quietly with the command's own exit code {FIXTURE_EXIT}:\n{}",
        run.observed()
    );
    run.assert_reached_the_exit_window();
}
