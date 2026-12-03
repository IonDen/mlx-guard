# mlx-guard

[![CI](https://github.com/IonDen/mlx-guard/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/IonDen/mlx-guard/actions/workflows/ci.yml)
[![PyPI](https://img.shields.io/pypi/v/mlx-guard)](https://pypi.org/project/mlx-guard/)
[![Python](https://img.shields.io/badge/python-3.10%20to%203.14-blue)](https://pypi.org/project/mlx-guard/)
[![Rust](https://img.shields.io/badge/rust-1.93-orange)](https://github.com/IonDen/mlx-guard/blob/main/rust-toolchain.toml)
[![Platform](https://img.shields.io/badge/platform-macOS%20arm64-lightgrey)](https://github.com/IonDen/mlx-guard/blob/main/docs/SUPPORT.md)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](https://github.com/IonDen/mlx-guard/blob/main/LICENSE)

An MLX job (MLX is Apple's machine-learning library) on Apple Silicon shares memory with the whole Mac. If it outgrows that memory, the Mac can slow to a crawl or go down, and a limit built into the job fails together with the job it is meant to stop. `mlx-guard` watches from outside and stops the job at a limit you set, which lowers the chance of that.

You need this if you launch MLX jobs and do not watch them: fine-tunes, batches, benchmarks, servers, shell scripts.

It can:

- Run any command under a limit on its footprint (the memory macOS charges to it), set by you or, with `auto`, picked from this Mac's memory.
- Stop the job at the limit from outside it: TERM (a polite stop), then KILL (a forced one).
- First ask the job to save a checkpoint (a file with its state), if it cooperates.
- Measure a job's peak in observe mode, so you can pick a limit.
- Write a JSON report; a Python client is included.

## Try it

It needs macOS on Apple Silicon and Python 3.10 through 3.14.

```bash
pip install mlx-guard
mkdir -m 700 reports
mlx-guard run --max-footprint 24GiB --wall-time 2h --report reports/first-run.json -- python train.py --epochs 10
```

Everything after `--` is the job's own command. `--wall-time 2h` also stops the job after two hours. `24GiB` is an example from a 32 GB Mac. Set a size that fits yours, ideally from a peak you measured; the [quick start](https://github.com/IonDen/mlx-guard#quick-start) shows how.

At the limit, `mlx-guard` terminates the job, and unsaved work is lost. A checkpoint is saved only if the job cooperates; the [Python API guide](https://github.com/IonDen/mlx-guard/blob/main/docs/PYTHON_API.md#cooperative-checkpoints) shows how. The report directory must exist and be owner-only, which `mkdir -m 700` does.

## How it works

A small native parent launches your command in a process group of its own. Every 50 ms by default, it adds up the footprint macOS charges to every process in that group. When the total stays at or above your limit (two samples in a row), the parent can first ask the workload to save a checkpoint. It then sends TERM, then KILL, and leaves a crash-resilient JSON report. The enforcement loop never runs inside Python or the MLX process. The workload needs no changes to be supervised; only the optional checkpoint takes a few lines in the worker.

`mlx-guard` does not fix a leak, and it cannot stop a kernel or driver failure; [Limits](https://github.com/IonDen/mlx-guard#limits) lists what it cannot do. Version 0.6.0 is an alpha release: the [stability table](https://github.com/IonDen/mlx-guard/blob/main/docs/STABILITY.md) says which surfaces may still change before 1.0.

## Example: a leaking job stopped at its limit

A document summarizer with a memory leak runs under a 6 GiB limit.

<p align="center">
  <img src="https://raw.githubusercontent.com/IonDen/mlx-guard/main/docs/images/limit-intervention.svg" alt="Memory footprint of a leaking job over 40 seconds. It rises and falls page by page, trending up into the warning band, and after two samples in a row at or above the limit the supervisor sends SIGTERM." width="720">
</p>

The transcript is abridged from the [tutorial](https://github.com/IonDen/mlx-guard/blob/main/TUTORIAL.md), which records the whole session. The report is committed with the [tutorial bundle](https://github.com/IonDen/mlx-guard/tree/main/evidence/v0.2.0/tutorial), and the figure is drawn from it. This run switched the job's checkpoints off.

```console
$ mlx-guard run --max-footprint 6GiB --wall-time 10m --report reports/run-limit.json -- python examples/tutorial/summarize_docs.py --no-checkpoint --progress reports/run-limit-progress.json
mlx-guard: enforcing a 6442450944-byte footprint limit; emergency KILL at 7086696038 bytes, about 10% above the limit
71 pages, 71 to do, keep_caches=True
page 1/71 in 1.2s; mlx active 1.79 GiB; caches held 1
...
page 39/71 in 1.0s; mlx active 4.99 GiB; caches held 39
page 40/71 in 0.8s; mlx active 5.07 GiB; caches held 40
mlx-guard: policy_intervention at 40016ms; 702 samples, 1 signal
$ echo $?
75
```

Recorded with mlx-guard 0.2.0 on an M1 Max with 32 GB, macOS 26.6.2 and MLX 0.32.2.

Forty seconds in, two consecutive samples were at or above the limit. The supervisor sent `SIGTERM` to the whole process group. The command exited `75`, the code reserved for a policy intervention. An excerpt of the report says the same thing in a form a script can read:

```json
"outcome": {
  "at_ms": 40016,
  "kind": "policy_intervention",
  "final_footprint_bytes": { "status": "available", "value": 6499453256 },
  "child_status": { "status": "signaled", "signal": 15 }
},
"signals": [
  { "at_ms": 39964, "signal": 15, "target": "owned_process_group", "result": "delivered", "reason": "footprint" }
],
"checkpoint": { "status": "not_negotiated", "reason": "footprint" }
```

The job's last line says 5.07 GiB under a 6 GiB limit, so why was it stopped? The job prints that figure once per page, about once a second. The supervisor took 702 samples in the same forty seconds. The footprint rises and falls by several hundred megabytes about once per page, and in the last half second it went from 5.26 GiB to 6.05 GiB. A counter the job reads at its own safe points misses those peaks. The rest of the gap is probably memory MLX's active figure leaves out, such as its buffer cache, the Metal runtime and Python; the run recorded only a cache count, not a breakdown. The supervisor samples the operating system's number from outside on a 50 ms timer.

## More install options

`uvx mlx-guard …` runs the CLI on demand without a Python project, and `pipx install mlx-guard` keeps it on your PATH.

Wheels are built for Apple Silicon with Python 3.10 through 3.14. They contain the precompiled supervisor, so installing needs no Rust toolchain. Their `macosx_11_0_arm64` tag is the build's deployment target, not a runtime claim. The hardware and macOS builds with measured evidence are in the [compatibility matrix](https://github.com/IonDen/mlx-guard/blob/main/docs/COMPATIBILITY.md). Building from source needs Rust 1.93 and maturin.

## Quick start

Measure first, then choose a limit, then enforce it. The measuring run is short, and it is where a wrong limit shows up cheaply.

1. Create an owner-only directory. Every run writes its report into it.

   ```bash
   mkdir -m 700 reports
   ```

2. Observe a short, representative run. Observe mode samples the footprint and never stops the job because of its footprint.

   ```bash
   mlx-guard observe --report reports/observe-1.json -- python train.py --epochs 1
   ```

   Typed into a terminal, this prints one extra line: the command reads `/dev/null` instead of the terminal, because a supervised command cannot take keyboard input. A file or pipe on standard input reaches it unchanged.

3. Choose a limit. Start from the peak in the report's `calibration` section and add headroom for your workload; do not start from the machine's total memory. The [calibration guide](https://github.com/IonDen/mlx-guard/blob/main/docs/OBSERVE_AND_CALIBRATION.md) explains the procedure.

   The limit is not a ceiling. Two consecutive samples at or above it start the checkpoint and TERM path, and a sample about 10 % above it skips straight to KILL. After the first signal the job still holds its memory while it checkpoints and exits, a second or two by default. A job that only spikes above the limit for one sample at a time, by less than 10 %, is never stopped. Leave that room below what the machine can take.

   If you have no peak yet, `--max-footprint auto` picks a limit from this Mac's memory at launch; see [the automatic limit](https://github.com/IonDen/mlx-guard#the-automatic-limit) below.

4. Enforce the limit, with a wall-clock cap. `run` needs a limit: a size or `auto`. Leaving `--max-footprint` out stops with exit code 64.

   ```bash
   mlx-guard run --max-footprint 24GiB --wall-time 2h \
     --report reports/train.json -- python train.py --epochs 10
   ```

   Use a new report name for every run. The owner-only journal beside the report is kept as recovery evidence, and you must archive or remove it before you reuse a report path.

### Run it from Python

```python
from pathlib import Path

import mlx_guard

result = mlx_guard.run(
    mlx_guard.RunConfig(
        command=("python", "train.py"),
        report=Path("reports/train.json"),
        max_footprint_bytes=24 * 1024**3,
        wall_time_ms=2 * 60 * 60 * 1000,
    )
)
print(result.returncode, result.report.outcome.kind)
```

Commands are literal argument tuples and never pass through a shell. Since 0.2, if the process that launched the supervisor dies, the supervised command is stopped with it. Pass `on_parent_exit="detach"` (or `--on-parent-exit detach`) to let it keep running. As on the command line, a `run` started from a terminal gives the command `/dev/null` as standard input and prints one line on stderr saying so ([details](https://github.com/IonDen/mlx-guard/blob/main/docs/CLI.md#signals-terminal-and-stdio)). The [Python API guide](https://github.com/IonDen/mlx-guard/blob/main/docs/PYTHON_API.md) covers incremental runs, cancellation, output capture, and the dependency-free `CheckpointWorker` helper that lets a worker save state when the supervisor asks.

## When a run stops

Start here when something went wrong. The exit code says which party ended the run, and the report says why.

| Exit code | What happened | What to do |
|---|---|---|
| The command's own code | The command ended by itself and nothing intervened | Nothing. The report holds the footprint samples (the latest 4,096 on a long run) and, for `observe`, the peak |
| `75` | A policy intervention: usually the footprint limit, the wall-time cap, or the launching parent exiting. Rarer reasons, such as an ignored Ctrl-C, appear in `signals[].reason` | Read `outcome` and `signals[].reason` in the report. For `footprint`, observe again, then fix the growth or raise the limit. If the job saves checkpoints, use `checkpoint.request_id` to find the saved state |
| `64` | Invalid command or configuration, and nothing was launched | Fix the option the message names |
| `70` | The supervisor failed, usually because it lost its measurements three samples in a row or could not deliver KILL. `run` sends TERM, then KILL; `observe` sends nothing of its own | First check whether the command is still alive: `observe` leaves it running, and a failed KILL may too. Then read `signals` and rerun. If it repeats, open an issue with the redacted report |
| `74` | The report or journal could not be written. Before launch: the directory is missing or not owner-only, or the report path was already used (`journal target already exists; choose a new --report path`). After launch: the run finished but the report is incomplete | Read the message. Pass a new `--report` name, or fix the directory (`mkdir -m 700 reports`) |
| `126`, `127` | The executable after `--` was not runnable, or was not found | Fix the command line, and give the retry a new `--report` name, because this run kept its report |
| `128 + n` | The command was ended by signal `n`, for example a forwarded Ctrl-C | Nothing, if you sent the signal. If you did not, the signal came from somewhere else: read the command's own output and the macOS logs |

The [troubleshooting page](https://github.com/IonDen/mlx-guard/blob/main/docs/TROUBLESHOOTING.md) has one section per case, with what happened, why, what to do, and which report fields to read. Since 0.4.0 the same explanation is printed on stderr when a run ends with a non-zero exit, except when the command ends with its own code that `mlx-guard` does not also use; that prints nothing. A command may return a number the supervisor also uses; the report's `outcome.kind` always tells the cases apart. The [CLI contract](https://github.com/IonDen/mlx-guard/blob/main/docs/CLI.md) has the precedence rules and the [report reference](https://github.com/IonDen/mlx-guard/blob/main/docs/REPORTS.md) defines every field.

Since 0.5.0, `run` also warns before it stops anything. When the OS-accounted footprint first reaches 10 % below your limit, it prints one line on stderr, repeats it at most every 5 minutes while the footprint stays high, and prints another when it falls back to 20 % below the limit. Warnings stop nothing. Delivery is best effort, so if nothing is reading stderr, a line can be lost. The report always has the facts. See [warnings during a run](https://github.com/IonDen/mlx-guard/blob/main/docs/TROUBLESHOOTING.md#warnings-during-a-run).

`run` also checks your limit once at launch. If it is more than the memory macOS has not locked as wired, it prints one warning line and still runs the command with your limit as given. No line does not mean the run fits.

### The automatic limit

`--max-footprint auto` sets the limit to 75 % of the memory macOS had not locked as wired just before launch, and enforces it like a size you typed. It counts memory other programs use as room, so a run can push them into compression or swap before it reaches the limit. It ignores jobs started after launch and knows nothing about what your command needs, so a job that needs more is stopped by it. Give such a job a size, with headroom above a peak you observed. `auto` reduces the risk that a runaway uses up this Mac's memory; it does not prevent slowdowns, paging, crashes or a kernel panic. How it chooses, and the launch line it prints, are in [the automatic limit](https://github.com/IonDen/mlx-guard/blob/main/docs/CLI.md#the-automatic-limit).

## Limits

- It controls one process group, created for one trusted command run by the same user. A descendant that leaves the group leaves both the total and the reach of TERM and KILL. The report counts the escapes it notices, not every one.
- It reduces risk; it does not cap memory. Sampling is periodic and a tree total is not atomic, so a fast allocation can pass the limit before the next sample.
- KILL does not make the Metal driver give memory back at once.
- If the supervisor itself is killed with SIGKILL, the command keeps running, in its own process group under launchd, and no final report is written; only the hidden `.<report-name>.journal` remains. A launcher that stops a guarded run should send TERM or INT, which the supervisor forwards.
- It cannot act during a kernel or system-wide failure. One such failure has a name: the IOGPU driver bug that panics macOS 26.4 and later under Metal workloads (unfixed as of late August 2026). It can fire with the footprint well inside any limit, and no external supervisor can reach it. The [compatibility matrix](https://github.com/IonDen/mlx-guard/blob/main/docs/COMPATIBILITY.md) carries its signature, and [MetalGuard](https://github.com/Harperbot/metal-guard) works around that failure from inside the MLX process.
- Not supported: a command that reads the keyboard (it gets `/dev/null` instead), shell job control, sandboxed execution, and Mac App Store distribution.

## MetalGuard and mlx-guard

[MetalGuard](https://github.com/Harperbot/metal-guard) goes after the GPU-driver kernel panic, mostly from inside your Python process. mlx-guard goes after one command whose memory or run time gets out of hand, from outside it. Running both is reasonable, and MetalGuard's maintainer called the projects complementary. The side-by-side table, last refreshed 2026-09-17 against MetalGuard v1.1.0, is on the [comparison page](https://github.com/IonDen/mlx-guard/blob/main/docs/METALGUARD.md).

## Documentation

Learn the tool:

| Document | Covers |
|---|---|
| [Tutorial](https://github.com/IonDen/mlx-guard/blob/main/TUTORIAL.md) | One summarizer job with a memory leak, followed through observe, a limit, a checkpoint, a resume, and the fix |
| [Examples](https://github.com/IonDen/mlx-guard/blob/main/docs/EXAMPLES.md) | The shortest working commands, with one captured run |
| [Observe and calibration](https://github.com/IonDen/mlx-guard/blob/main/docs/OBSERVE_AND_CALIBRATION.md) | Advisory system metrics, pre-launch warnings, choosing a limit |

Supervise your own workload:

| Document | Covers |
|---|---|
| [Wrap a command](https://github.com/IonDen/mlx-guard/blob/main/docs/integrations/WRAP_A_COMMAND.md) | Supervising a command-line workload with no adapter, from bare to a forced intervention |
| [Python API](https://github.com/IonDen/mlx-guard/blob/main/docs/PYTHON_API.md) | Typed configuration, incremental runs, cancellation, report loading, worker checkpoints |
| [Python adapter pattern](https://github.com/IonDen/mlx-guard/blob/main/docs/integrations/PYTHON_ADAPTER.md) | Supervising a workload your own library launches, with a cooperative checkpoint and a resume key |
| [mlx-train-perf integration](https://github.com/IonDen/mlx-guard/blob/main/docs/integrations/MLX_TRAIN_PERF.md) | The first integration target for external supervision: optional supervision for its runner, keeping the direct-launch fallback |
| [Python packaging](https://github.com/IonDen/mlx-guard/blob/main/docs/PYTHON_PACKAGING.md) | Wheel support, native-binary discovery, editable installs, sdist policy |

Look up a contract. There is one per subsystem, and a behavior change updates the matching document in the same release:

| Contract | Defines |
|---|---|
| [CLI](https://github.com/IonDen/mlx-guard/blob/main/docs/CLI.md) | Unit grammar, exit codes, signal rules, warnings, the automatic limit, what the command gets on standard input |
| [Policy](https://github.com/IonDen/mlx-guard/blob/main/docs/POLICY.md) | Thresholds, measurement quality, checkpoint evidence, escalation timelines |
| [Reports and privacy](https://github.com/IonDen/mlx-guard/blob/main/docs/REPORTS.md) | Schema v1 and default redaction |
| [Footprint sampling](https://github.com/IonDen/mlx-guard/blob/main/docs/SAMPLING.md) | Measurement windows, freshness, partial results, sleep/wake behavior |
| [Process control](https://github.com/IonDen/mlx-guard/blob/main/docs/PROCESS_CONTROL.md) | The owned group, direct exec, signal targets |
| [Identity and containment](https://github.com/IonDen/mlx-guard/blob/main/docs/IDENTITY_AND_CONTAINMENT.md) | PID reuse, descendant discovery, escape evidence, cleanup limits |
| [Checkpoint protocol](https://github.com/IonDen/mlx-guard/blob/main/docs/CHECKPOINT_PROTOCOL.md) | FD-only readiness, nonce-bound frames, deadlines, redacted acknowledgements |
| [Intervention execution](https://github.com/IonDen/mlx-guard/blob/main/docs/INTERVENTION.md) | Action targets, policy-owned deadlines, typed failures, post-action observation |

Understand the design. The two papers are published at [ineshin.space](https://ineshin.space) with the rest of my Apple Silicon work.

| Document | Covers |
|---|---|
| [Why the memory limit must live outside the process](https://ineshin.space/papers/why-the-memory-limit-must-live-outside-the-process/) | Why an in-process cap shares the fate of the process it guards, what macOS gives a supervisor in place of cgroups, and what external supervision still cannot promise |
| [Measuring a macOS process tree honestly](https://ineshin.space/papers/measuring-a-macos-process-tree-honestly/) | Which OS signal a supervisor can act on, why a PID is not an identity, and why a partial total must never trigger a limit |
| [Threat model](https://github.com/IonDen/mlx-guard/blob/main/docs/THREAT_MODEL.md) | Trust boundaries and supported failures |
| [Stability](https://github.com/IonDen/mlx-guard/blob/main/docs/STABILITY.md) | What may still change before 1.0, how, and what freezes |

Check support and evidence:

| Document | Covers |
|---|---|
| [Support matrix](https://github.com/IonDen/mlx-guard/blob/main/docs/SUPPORT.md) | Supported platforms and release boundaries |
| [Compatibility matrix](https://github.com/IonDen/mlx-guard/blob/main/docs/COMPATIBILITY.md) | Which hardware setups have measured evidence, which are untested, and how to fill a cell |
| [MetalGuard comparison](https://github.com/IonDen/mlx-guard/blob/main/docs/METALGUARD.md) | What each project goes after, where it runs, and how to use both |
| [M1 Max 32 GB evidence (0.5.0)](https://github.com/IonDen/mlx-guard/blob/main/evidence/v0.5.0/m1-max-32gb/README.md) | Raw 0.5.0 accuracy, timing, endurance, lifecycle, false-intervention, and escalation-envelope measurements |
| [Development](https://github.com/IonDen/mlx-guard/blob/main/docs/DEVELOPMENT.md) | Building from source, the test scripts, and the limits on the real-process and Metal fixtures |
| [Security policy](https://github.com/IonDen/mlx-guard/blob/main/SECURITY.md) | Vulnerability reporting |
| [Changelog](https://github.com/IonDen/mlx-guard/blob/main/CHANGELOG.md) | What changed in each release |

## Related projects

More MLX tooling for Apple Silicon by the same author:

- [mlx-train-perf](https://github.com/IonDen/mlx-train-perf): memory and speed tools for MLX fine-tuning.
- [mlx-model-doctor](https://github.com/IonDen/mlx-model-doctor): check a model repository before loading it.
- [mlx-quant-fidelity](https://github.com/IonDen/mlx-quant-fidelity): measure what quantization costs.
- [mlx-teacache](https://github.com/IonDen/mlx-teacache): step-skipping for diffusion models.
- [mlx-taef](https://github.com/IonDen/mlx-taef): tiny autoencoders for live previews.

Questions and results go to [GitHub Discussions](https://github.com/IonDen/mlx-guard/discussions); bugs go to [Issues](https://github.com/IonDen/mlx-guard/issues).

Independent community project; not affiliated with or endorsed by Apple.

## Licence

Apache License 2.0. The licence permits commercial use without royalties or mandatory payment.
Commercial opportunities, if the project earns adoption, are support, integration, hosted
observability, and enterprise services around the open-source core. Bundled dependency terms are
listed in [THIRD_PARTY_LICENSES.md](https://github.com/IonDen/mlx-guard/blob/main/THIRD_PARTY_LICENSES.md).
