#![allow(unsafe_code)]

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs::{self, File};
use std::io::Read;
use std::io::{BufRead, BufReader, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver};
use std::thread;
use std::time::{Duration, Instant};

use mlx_guard_core::{
    CheckpointChannel, CheckpointChannelError, CheckpointNonce, LaunchOptions, OwnedProcess,
    RootOutcome, StdioMode,
};

const FIXTURE: &str = env!("CARGO_BIN_EXE_mlx-guard-fixture");

fn checkpoint_launch_options(mode: &str, value: u64, wall_ms: u64) -> LaunchOptions {
    LaunchOptions {
        command: vec![
            OsString::from(FIXTURE),
            OsString::from(mode),
            OsString::from(value.to_string()),
            OsString::from(wall_ms.to_string()),
        ],
        cwd: None,
        clear_env: false,
        env: BTreeMap::new(),
        stdin: StdioMode::Null,
        stdout: StdioMode::Null,
        stderr: StdioMode::Null,
    }
}

struct Session {
    child: Child,
    stdin: ChildStdin,
    lines: Receiver<String>,
}

impl Session {
    fn spawn(mode: &str, bytes: u64, wall_ms: u64) -> Self {
        let mut child = Command::new(FIXTURE)
            .args([mode, &bytes.to_string(), &wall_ms.to_string()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("fixture must launch");
        let stdin = child.stdin.take().expect("fixture stdin must be piped");
        let stdout = child.stdout.take().expect("fixture stdout must be piped");
        let (sender, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                sender
                    .send(line.expect("fixture output must be UTF-8"))
                    .ok();
            }
        });
        Self {
            child,
            stdin,
            lines,
        }
    }

    fn expect_line(&self, expected: &str) {
        let line = self
            .lines
            .recv_timeout(Duration::from_secs(2))
            .expect("fixture phase must be bounded");
        assert_eq!(line, expected);
    }

    fn send(&mut self, command: &str) {
        writeln!(self.stdin, "{command}").expect("fixture command must be writable");
        self.stdin.flush().expect("fixture command must be flushed");
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            self.child.kill().ok();
        }
        self.child.wait().ok();
    }
}

#[test]
fn rejects_requests_outside_the_hard_caps() {
    // Catches bypassing FixtureLimits in the executable boundary.
    let output = Command::new(FIXTURE)
        .args(["allocate", "134217729", "1"])
        .output()
        .expect("fixture must run");
    assert_eq!(output.status.code(), Some(64));
    assert!(String::from_utf8_lossy(&output.stderr).contains("outside"));

    let output = Command::new(FIXTURE)
        .args(["allocate", "1", "0"])
        .output()
        .expect("fixture must run");
    assert_eq!(output.status.code(), Some(64));
}

#[test]
fn allocate_worker_acknowledges_release_and_exit() {
    // Catches missing or reordered allocate, release, and exit phases.
    let mut session = Session::spawn("allocate", 8 * 1024 * 1024, 1_000);
    session.expect_line("READY mode=allocate bytes=8388608");
    session.send("allocate");
    session.expect_line("ALLOCATED");
    session.send("release");
    session.expect_line("RELEASED");
    session.send("exit");
    session.expect_line("EXIT");
    assert!(session.child.wait().expect("fixture must exit").success());
}

#[test]
fn watchdog_terminates_a_stalled_interactive_fixture() {
    // Catches a blocking stdin read that can outlive the advertised wall ceiling.
    let mut session = Session::spawn("allocate", 1, 50);
    session.expect_line("READY mode=allocate bytes=1");
    let status = session
        .child
        .wait()
        .expect("watchdog must terminate the fixture");
    assert_eq!(status.code(), Some(124));
}

#[test]
fn cpu_stall_worker_remains_bounded() {
    // Catches an unbounded busy loop, a mode that never performs work, and a loop that stops
    // before its deadline: the 25 ms wall leaves the loop 20 ms of work, which starts after
    // `launched`, so the fixture cannot finish sooner.
    let launched = Instant::now();
    let output = Command::new(FIXTURE)
        .args(["cpu-stall", "1", "25"])
        .output()
        .expect("fixture must run");
    let elapsed = launched.elapsed();
    assert!(output.status.success());
    assert!(
        elapsed >= Duration::from_millis(20),
        "the loop must run until its 20 ms work time is up; the fixture finished in {elapsed:?}"
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.starts_with("READY mode=cpu-stall bytes=1\n"));
    let iterations: u64 = stdout
        .lines()
        .find_map(|line| line.strip_prefix("DONE iterations="))
        .expect("CPU fixture must report completed work")
        .parse()
        .expect("iteration count must be numeric");
    assert!(iterations > 0);
}

/// Run `cpu-stall` with one pause knob set and check the fixture both paused and finished.
///
/// The `PAUSED` line proves the knob was read and the pause happened; without it a renamed or
/// lost knob read would leave these tests as copies of `cpu_stall_worker_remains_bounded`.
/// `spawn-churn` children run the same watchdog path, so
/// `churn_and_fast_root_exit_are_real_process_behaviors` needs no paused twin. Returns the
/// fixture's stdout.
fn assert_paused_cpu_stall_finishes(wall_ms: &str, knob: &str, pause_ms: &str, at: &str) -> String {
    let output = Command::new(FIXTURE)
        .args(["cpu-stall", "1", wall_ms])
        .env(knob, pause_ms)
        .output()
        .expect("fixture must run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let paused = format!("PAUSED ms={pause_ms} at={at}");
    assert!(
        stdout.lines().any(|line| line == paused),
        "the fixture never wrote {paused:?}: {:?} stdout={stdout:?} stderr={stderr:?}",
        output.status
    );
    assert!(
        output.status.success(),
        "{:?} stdout={stdout:?} stderr={stderr:?}",
        output.status
    );
    assert!(stdout.starts_with("READY mode=cpu-stall bytes=1\n"));
    let iterations: u64 = stdout
        .lines()
        .find_map(|line| line.strip_prefix("DONE iterations="))
        .expect("CPU fixture must report completed work")
        .parse()
        .expect("iteration count must be numeric");
    assert!(iterations > 0);
    stdout.into_owned()
}

#[test]
fn cpu_stall_worker_finishes_when_descheduled_before_done() {
    // Catches a watchdog that exits 124 at the wall while a finished loop's main thread is not
    // running: the main thread is held off the CPU after its loop for 30 ms, longer than the
    // 5 ms the loop leaves before the 1000 ms wall, so the pause always spans the wall and no
    // scheduling luck lets the DONE write beat the watchdog by itself. The wall leaves the loop
    // 995 ms to count at least once, which a loaded runner's late start cannot use up; a 25 ms
    // wall left 20 ms, and losing that gave `DONE iterations=0`.
    //
    // Also catches a loop that stops before its deadline: 995 ms of loop plus the 30 ms pause is
    // 1025 ms, all of it after `launched`, so a run under 1000 ms never crossed the wall.
    let launched = Instant::now();
    assert_paused_cpu_stall_finishes(
        "1000",
        "MLX_GUARD_FIXTURE_PAUSE_BEFORE_DONE_MS",
        "30",
        "before-done",
    );
    let elapsed = launched.elapsed();
    assert!(
        elapsed >= Duration::from_millis(1000),
        "the loop must run for its 995 ms before the 30 ms pause; the fixture finished in \
         {elapsed:?}"
    );
}

/// Run `cpu-stall` on a 100 ms wall with one knob set and check the watchdog ended it.
///
/// `announcement` is the line the fixture writes when it acts on the knob; without it a renamed or
/// lost knob read would go unnoticed.
fn assert_watchdog_ends_cpu_stall(knob: &str, value: &str, announcement: &str) {
    let output = Command::new(FIXTURE)
        .args(["cpu-stall", "1", "100"])
        .env(knob, value)
        .output()
        .expect("fixture must run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let seen = format!("{:?} stdout={stdout:?} stderr={stderr:?}", output.status);
    assert!(
        stdout.lines().any(|line| line == announcement),
        "the fixture never wrote {announcement:?}: {seen}"
    );
    assert_eq!(output.status.code(), Some(124), "{seen}");
    assert!(!stdout.contains("DONE"), "{seen}");
}

#[test]
fn cpu_stall_worker_that_never_reaches_done_is_ended_after_its_grace() {
    // Catches a finish grace that does not end: the loop has stopped counting and the main thread
    // stays off the CPU for 10 s, far past the 100 ms wall and the one-second grace. A watchdog
    // that keeps waiting lets the fixture write DONE and exit 0.
    assert_watchdog_ends_cpu_stall(
        "MLX_GUARD_FIXTURE_PAUSE_BEFORE_DONE_MS",
        "10000",
        "PAUSED ms=10000 at=before-done",
    );
}

#[test]
fn cpu_stall_worker_still_counting_past_its_wall_is_ended_without_the_grace() {
    // Catches a watchdog that cannot tell a loop still counting past the wall from a finished one:
    // the loop's deadline is moved 900 ms past the 100 ms wall, so a watchdog that misses the
    // counting waits long enough for DONE and exit 0. The 900 must stay below the one-second
    // grace: past it, that watchdog would exit 124 when the grace ends and this test would pass.
    // It is close to the grace because a stall as long as this value at the wall lets a correct
    // fixture write DONE and fails it falsely. On a loaded machine the 100 ms left may not be
    // enough for DONE and the bug can be missed; that is the side to err on.
    assert_watchdog_ends_cpu_stall(
        "MLX_GUARD_FIXTURE_LOOP_PAST_WALL_MS",
        "900",
        "LATE-DEADLINE ms=900 at=past-wall",
    );
}

#[test]
fn cpu_stall_worker_finishes_when_descheduled_before_its_loop() {
    // Catches a loop deadline taken later than the watchdog's start: the main thread is held off
    // the CPU for 50 ms after READY and before the loop, far more than the 5 ms the loop leaves
    // before the 1000 ms wall. A deadline read after the pause keeps the loop counting past the
    // wall and the watchdog exits 124 with no DONE; one shared start leaves the loop 945 ms of
    // work and DONE before the wall. The wall is that long so a loaded runner that overshoots
    // the pause or the READY write still leaves the loop work to do: a 100 ms wall left 45 ms,
    // and losing that gave `DONE iterations=0`.
    assert_paused_cpu_stall_finishes(
        "1000",
        "MLX_GUARD_FIXTURE_PAUSE_BEFORE_LOOP_MS",
        "50",
        "before-loop",
    );
}

#[test]
fn cpu_stall_worker_counts_once_when_its_loop_starts_after_its_work_time() {
    // Catches a loop that checks its deadline before its first iteration: on the 25 ms wall of
    // `cpu_stall_worker_remains_bounded` the loop's deadline is 20 ms after the fixture's start,
    // and a main thread held off the CPU after READY for the whole 25 ms (as a slow READY write
    // on a loaded runner does) reaches the loop after that deadline. A check-first loop then
    // never counts and writes `DONE iterations=0`; a loop that counts before it checks writes 1.
    // It also catches that one iteration being counted twice, which writes 2.
    let stdout = assert_paused_cpu_stall_finishes(
        "25",
        "MLX_GUARD_FIXTURE_PAUSE_BEFORE_LOOP_MS",
        "25",
        "before-loop",
    );
    assert!(
        stdout.lines().any(|line| line == "DONE iterations=1"),
        "a loop reached only after its deadline must count exactly once: {stdout:?}"
    );
}

#[test]
fn fanout_worker_exposes_a_bounded_real_process_group() {
    // Catches replacing the 16-member performance fixture with synthetic identity records.
    let output = Command::new(FIXTURE)
        .args(["fanout-stall", "16", "100"])
        .output()
        .expect("fanout fixture must run");
    assert_eq!(output.status.code(), Some(124));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "READY mode=fanout-stall members=16\n"
    );
}

#[test]
fn shared_mapping_worker_acknowledges_unmap() {
    // Catches substituting MAP_PRIVATE or a synthetic acknowledgement for the shared mapping.
    let mut session = Session::spawn("shared", 8 * 1024 * 1024, 1_000);
    session.expect_line("READY mode=shared bytes=8388608");
    session.send("allocate");
    session.expect_line("ALLOCATED");
    session.send("release");
    session.expect_line("RELEASED");
    session.send("exit");
    session.expect_line("EXIT");
    assert!(session.child.wait().expect("fixture must exit").success());
}

#[test]
fn churn_and_fast_root_exit_are_real_process_behaviors() {
    // Catches a churn mode that only prints synthetic PIDs or a root that waits for its child.
    let churn = Command::new(FIXTURE)
        .args(["spawn-churn", "1", "1000"])
        .output()
        .expect("churn fixture must run");
    assert!(churn.status.success());
    assert!(String::from_utf8_lossy(&churn.stdout).contains("CHURNED children=6"));

    let fast = Command::new(FIXTURE)
        .args(["fast-root-exit", "1", "1000"])
        .output()
        .expect("fast-exit fixture must run");
    assert_eq!(fast.status.code(), Some(23));
    let stdout = String::from_utf8_lossy(&fast.stdout);
    let child_pid: i32 = stdout
        .lines()
        .find_map(|line| line.strip_prefix("CHILD pid="))
        .expect("fixture must report its real child")
        .parse()
        .expect("reported child PID must be numeric");
    assert_eq!(unsafe { libc::kill(child_pid, 0) }, 0);
}

#[test]
fn setsid_and_ignore_term_modes_expose_real_unix_state() {
    // Catches a fake escape report or a TERM handler that still terminates normally.
    let escaped = Command::new(FIXTURE)
        .args(["setsid", "1", "100"])
        .output()
        .expect("setsid fixture must run");
    assert!(escaped.status.success());
    let stdout = String::from_utf8_lossy(&escaped.stdout);
    let fields: Vec<_> = stdout
        .lines()
        .find(|line| line.starts_with("ESCAPED "))
        .expect("setsid fixture must report identity")
        .split_whitespace()
        .collect();
    let pid = parse_field(&fields, "pid");
    assert_eq!(parse_field(&fields, "pgid"), pid);
    assert_eq!(parse_field(&fields, "sid"), pid);

    // A 2 s wall budget (matching the other ignore-term fixtures) keeps the liveness check below
    // from racing the watchdog on a slow shared CI runner; the final wait still proves exit 124.
    let mut ignored = Session::spawn("ignore-term", 1, 2_000);
    ignored.expect_line(&format!(
        "READY mode=ignore-term pid={}",
        ignored.child.id()
    ));
    let result = unsafe { libc::kill(ignored.child.id().cast_signed(), libc::SIGTERM) };
    assert_eq!(result, 0);
    thread::sleep(Duration::from_millis(20));
    assert!(ignored.child.try_wait().expect("wait must work").is_none());
    assert_eq!(
        ignored.child.wait().expect("watchdog must finish").code(),
        Some(124)
    );
}

#[test]
fn fanout_ignore_term_group_survives_term_until_the_watchdog() {
    // Mirrors fixture_worker.rs:227-241's margins (wall 2_000, post-TERM settle 20 ms — the
    // committed widths judged against the 3 vCPU CI runner). Liveness via try_wait(), never
    // kill(pid, 0), which is falsely green on a zombie (#20).
    let mut session = Session::spawn("fanout-ignore-term", 4, 2_000);
    session.expect_line("READY mode=fanout-ignore-term members=4");
    let result = unsafe { libc::kill(session.child.id().cast_signed(), libc::SIGTERM) };
    assert_eq!(result, 0);
    thread::sleep(Duration::from_millis(20));
    assert!(session.child.try_wait().expect("wait must work").is_none());
    assert_eq!(
        session.child.wait().expect("watchdog must finish").code(),
        Some(124)
    );
}

#[test]
fn fanout_ignore_term_ready_waits_for_every_announcement() {
    // Same wall/shape as the paired test above. One member is told to withhold its announce byte,
    // so the root's exact-count read never completes; a correct root therefore never reaches
    // READY and is instead caught by its own watchdog. This is the failing-test proof that the
    // read loop actually gates READY, not just that TERM-immunity happens to be installed early.
    let output = Command::new(FIXTURE)
        .args(["fanout-ignore-term", "4", "2000"])
        .env("MLX_GUARD_FIXTURE_WITHHOLD_ANNOUNCE", "1")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .expect("fixture must run");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        !stdout.lines().any(|line| line.starts_with("READY")),
        "root must not print READY while an announcement is withheld: stdout={stdout:?} stderr={stderr:?}"
    );
    // The root's exact-count announce read never completes, so it never reaches READY (asserted
    // above — this test's actual proof that the read gates READY). The designed outcome is the
    // root's own watchdog firing (124). On a starved CI runner the spawned members can be killed
    // before they park; because the root holds no writer of its own, every write-end of the
    // announce pipe then closes and the read hits EOF early, so the fixture exits 70 with the
    // "announcements ended early" message. Accept that exact 70 as the same "read never completed,
    // READY gated" result — but require the message, so every other 70 (a pipe, clone, or member
    // spawn failure, each with its own message) still fails, as do a clean exit, a printed READY,
    // and a signal death (`code()` is `None`). A real setup regression is therefore not masked.
    let code = output.status.code();
    let early_end =
        code == Some(70) && stderr.contains("fanout-ignore-term announcements ended early");
    assert!(
        code == Some(124) || early_end,
        "expected the watchdog (124) or an early-ended announce read (70 with \
         \"announcements ended early\"), got code={code:?} stderr={stderr:?}"
    );
}

#[test]
fn inherited_fd_frame_is_binary_and_separate_from_stdout() {
    // Catches routing protocol bytes through stdout or text-encoding a raw frame.
    let mut fds = [0; 2];
    assert_eq!(unsafe { libc::pipe(fds.as_mut_ptr()) }, 0);
    let mut reader = unsafe { File::from_raw_fd(fds[0]) };
    let writer = unsafe { File::from_raw_fd(fds[1]) };
    assert_ne!(
        unsafe { libc::fcntl(writer.as_raw_fd(), libc::F_SETFD, 0) },
        -1
    );

    let child = Command::new(FIXTURE)
        .args(["raw-fd", "1", "100"])
        .env("MLX_GUARD_FIXTURE_FD", writer.as_raw_fd().to_string())
        .stdout(Stdio::piped())
        .spawn()
        .expect("raw-fd fixture must launch");
    drop(writer);
    let mut frame = Vec::new();
    reader
        .read_to_end(&mut frame)
        .expect("frame must be readable");
    let output = child
        .wait_with_output()
        .expect("raw-fd fixture must finish");
    assert!(output.status.success());
    assert_eq!(frame, b"\0\0\0\x0ffixture-frame\0\xff");
    assert!(
        !output
            .stdout
            .windows(13)
            .any(|value| value == b"fixture-frame")
    );
}

#[test]
fn artifact_failure_is_observed_without_creating_a_file() {
    // Catches swallowing an artifact creation error or falsely acknowledging persistence.
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock must follow the Unix epoch")
        .as_nanos();
    let path = std::env::temp_dir().join(format!(
        "mlx-guard-artifact-failure-{}-{unique}",
        std::process::id(),
    ));
    fs::create_dir(&path).expect("temporary blocker directory must be created");
    let output = Command::new(FIXTURE)
        .args(["artifact-failure", "1", "100"])
        .env("MLX_GUARD_FIXTURE_PATH", &path)
        .output()
        .expect("artifact fixture must run");
    fs::remove_dir(&path).expect("temporary blocker directory must be removable");
    assert_eq!(output.status.code(), Some(74));
    assert!(String::from_utf8_lossy(&output.stderr).contains("artifact create failed"));
}

fn parse_field(fields: &[&str], name: &str) -> i32 {
    fields
        .iter()
        .find_map(|field| field.strip_prefix(&format!("{name}=")))
        .expect("expected field must be present")
        .parse()
        .expect("identity field must be numeric")
}

#[test]
fn checkpoint_worker_exiting_before_ready_never_completes_negotiation() {
    // Catches treating a worker that exits before installing its handler as a false-ready state.
    let (mut channel, inherited) =
        CheckpointChannel::pair(CheckpointNonce::from_bytes([3; 32])).unwrap();
    let options = checkpoint_launch_options("checkpoint-exit-before-ready", 1, 2_000);
    let mut process = OwnedProcess::launch_with_checkpoint(&options, inherited).unwrap();
    channel.begin_negotiation().unwrap();

    // The worker's socket EOF (visible to `poll_ready` as `Err(NegotiationFailed)`) and its exit
    // status (visible to `try_wait_root`) are two independent kernel events with no ordering
    // guarantee between them, so both are read on every pass. Either outcome is consistent with
    // "negotiation never completed"; only an `Ok(true)` readiness would be the real bug.
    let deadline = Instant::now() + Duration::from_secs(2);
    let outcome = loop {
        match channel.poll_ready() {
            Ok(ready) => assert!(!ready),
            Err(CheckpointChannelError::NegotiationFailed) => {}
            Err(error) => panic!("unexpected checkpoint channel error: {error}"),
        }
        if let Some(outcome) = process.try_wait_root().unwrap() {
            break outcome;
        }
        assert!(
            Instant::now() < deadline,
            "worker must exit within the wait budget"
        );
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(outcome, RootOutcome::Exited(0));
}

#[test]
fn checkpoint_worker_hanging_before_ready_is_killable() {
    // Catches losing control of a worker that never installs a handler or becomes ready.
    let (mut channel, inherited) =
        CheckpointChannel::pair(CheckpointNonce::from_bytes([9; 32])).unwrap();
    let options = checkpoint_launch_options("checkpoint-hang-before-ready", 1, 2_000);
    let mut process = OwnedProcess::launch_with_checkpoint(&options, inherited).unwrap();
    channel.begin_negotiation().unwrap();

    let deadline = Instant::now() + Duration::from_millis(200);
    while Instant::now() < deadline {
        assert!(!channel.poll_ready().unwrap());
        assert_eq!(process.try_wait_root().unwrap(), None);
        thread::sleep(Duration::from_millis(1));
    }
    process.kill_group().unwrap();
    process.wait_root().unwrap();
}

#[test]
fn term_then_exit_worker_exits_with_grace_after_sigterm() {
    // Catches ignoring SIGTERM or reporting the wrong exit status once it is delivered.
    let mut session = Session::spawn("term-then-exit", 1, 5_000);
    session.expect_line("READY mode=term-then-exit");
    assert_eq!(
        unsafe { libc::kill(session.child.id().cast_signed(), libc::SIGTERM) },
        0
    );

    let deadline = Instant::now() + Duration::from_secs(2);
    let status = loop {
        if let Some(status) = session.child.try_wait().expect("wait must work") {
            break status;
        }
        assert!(
            Instant::now() < deadline,
            "worker must exit after SIGTERM within the wait budget"
        );
        thread::sleep(Duration::from_millis(1));
    };
    assert_eq!(status.code(), Some(3));
}

#[test]
fn fast_root_exit_reports_a_term_ignoring_survivor_by_pid_file() {
    // Catches losing track of a survivor once its parent has already exited.
    let unique = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("system clock must follow the Unix epoch")
        .as_nanos();
    let pid_path = std::env::temp_dir().join(format!(
        "mlx-guard-fast-root-exit-pid-{}-{unique}",
        std::process::id(),
    ));

    let output = Command::new(FIXTURE)
        .args(["fast-root-exit", "2", "5000"])
        .env("MLX_GUARD_FIXTURE_PID_FILE", &pid_path)
        .output()
        .expect("fast-exit fixture must run");
    assert_eq!(output.status.code(), Some(23));
    assert!(
        pid_path.exists(),
        "the root must not exit before the survivor pid file exists"
    );

    let child_pid: i32 = fs::read_to_string(&pid_path)
        .expect("pid file must be readable")
        .trim()
        .parse()
        .expect("pid file must contain a numeric pid");
    fs::remove_file(&pid_path).ok();

    assert_eq!(unsafe { libc::kill(child_pid, libc::SIGTERM) }, 0);
    thread::sleep(Duration::from_millis(20));
    assert_eq!(
        unsafe { libc::kill(child_pid, 0) },
        0,
        "a TERM-ignoring survivor must remain alive after one try_wait-sized pause"
    );

    assert_eq!(unsafe { libc::kill(child_pid, libc::SIGKILL) }, 0);
    let deadline = Instant::now() + Duration::from_secs(2);
    loop {
        if unsafe { libc::kill(child_pid, 0) } != 0 {
            break;
        }
        assert!(
            Instant::now() < deadline,
            "survivor must be gone within the wait budget after SIGKILL"
        );
        thread::sleep(Duration::from_millis(1));
    }
}
