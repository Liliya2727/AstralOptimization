# Changelog

## [4.0.1] — 5 Dec 2026

### Changed
- **Daemon log format** (`log.rs`, `android_ffi.rs`) — `daemon.log` now prefixes lines with local timestamps (`YYYY-MM-DD HH:MM:SS.mmm`) and explicit log levels (`INFO`, `WARN`, `ERROR`) instead of raw Unix epoch seconds.

### Removed
- **Boot-time global RT sysctl tweaks** (`schedctl.rs`, `policy.rs`, `tune.conf`) — removed global writes to `sched_rt_runtime_us`, `sched_rt_period_us`, and `sched_rr_timeslice_ms` on daemon startup so AstralOpt only tunes active game threads.

## [4.0.0] — 4 Dec 2026

### Added
- **Native Binder game monitor** (`binder.rs`, `codes.rs`, `dex.rs`, `game_detect.rs`, `monitor.rs`) — tracks active games natively via `libbinder_ndk` (`IProcessObserver` + `getFocusedRootTaskInfo`) and APK/PackageManager game detection with zero JVM/`app_process` and zero external crates.
- **RT scheduling** (`SCHED_RR | SCHED_RESET_ON_FORK`) for prime threads (configurable to prime+big) with `sched_rr_timeslice_ms`, `sched_rt_period_us`, and `sched_rt_runtime_us`. Original values are snapshotted and restored on shutdown, and `-1` is never written to `rt_runtime`.
- **WALT sysctls** (`task_reduce_affinity`, `sched_per_task_boost`, `sched_pipeline_special`) — auto-detected and no-op on non-WALT kernels.
- **Per-thread uclamp boost** via `sched_setattr()` for `schedutil` / `sugov_ext` / `schedhorizon`, with automatic `/dev/stune` cgroup fallback; policy and uclamp are applied in a single syscall so the RT policy is not reset.
- **`tune.conf`** (`/data/adb/.config/AstralOpt/tune.conf`) — configurable RT/WALT/uclamp defaults installed by `customize.sh` without overwriting user edits.
- **Initial open source release** — licensed under GNU GPL v3.0, with `README.md`, `module.yaml`, and updated banner/logo assets.

### Removed
- Legacy Java/Kotlin `systemmonitor` APK and Gradle build files.
