# MetalGuard and mlx-guard

Last refreshed 2026-09-17, against MetalGuard v1.1.0 (last push 2026-05-25; no comment from MetalGuard's side on the
issue linked below since 2026-08-16).

Both projects exist because MLX work can take a whole Mac down. They go after different failures
from different places.

| | [MetalGuard](https://github.com/Harperbot/metal-guard) | mlx-guard |
|---|---|---|
| The failure it goes after | The Apple GPU driver bug that kernel-panics the whole Mac during MLX work. It avoids the known triggers, and after a panic it explains the report and holds new runs back for a cooldown | One command whose memory footprint or run time gets out of hand: a leak, a paging storm, a stuck job |
| Where it runs | Mostly inside your Python process, as a library around the MLX code you write. It also ships a CLI, an optional shell guard that pauses MLX launches during a cooldown, and a runner that puts MLX in a child process | Outside, as a separate native parent of any command |
| What it measures | For its memory-headroom checks, `mx.metal.get_active_memory()`, with `vm_stat` system totals as fallback | The `phys_footprint` macOS accounts to each process in the owned group, summed |
| What it needs from you | Import it and route model loads, unloads and inference through its gates, or install the shell guard | Nothing inside the workload: a command line and a byte limit (or `auto`) |
| When things go wrong | Load and unload checks, OOM catch and retry, crash-burst and kernel-panic cooldowns, panic postmortems, a registry of known-panic models | An optional cooperative checkpoint request, then TERM and KILL against the limit you typed or the one `auto` chose, plus a redacted JSON report and, after a checkpoint, a resume key |
| Across runs | Remembers load cadence and panic history, with a circuit breaker and a lockout that survive a reboot | Remembers nothing: each run stands alone and hands over one report |
| Fits | MLX apps, servers and pipelines that load and unload models and want panic avoidance and recovery built in | Trainers, servers, benches, shell scripts, anything you can launch, in any language |

Running both is reasonable. MetalGuard keeps the workload healthy from the inside and is the only
one of the two that does anything about the driver panic. mlx-guard is the outer ring for the case
where the process itself can no longer be trusted. A limit set inside a process shares that
process's fate.

An outside, OS-accounted number also cross-checks the in-process counters. The leaking-job run in
the [README example](https://github.com/IonDen/mlx-guard#example-a-leaking-job-stopped-at-its-limit) was stopped at 6.05 GiB (6 GiB limit, M1 Max 32 GB, mlx-guard 0.2.0) when the last figure the job had printed was 5.07 GiB.
MetalGuard's maintainer also notes that in-process counters may not see every allocation. He
reviewed this boundary and called the projects complementary, with no overlapping code
([metal-guard #7](https://github.com/Harperbot/metal-guard/issues/7#issuecomment-5307251324)). The
measurement and cooldown details in the table follow his description there.
