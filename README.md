<p align="center">
  <img src="modules/banner.astral.jpg" alt="AstralOpt Banner" width="100%">
</p>

# AstralOpt

Game threads and CPU optimization module for Android.

[![Download](https://img.shields.io/github/v/release/Liliya2727/AstralOptimization?style=for-the-badge&label=Download)](https://github.com/Liliya2727/AstralOptimization/releases/download/4.0.1/AstralOpt-4.0.1-22d06cc-release.zip)
![Android 10+](https://img.shields.io/badge/Android-10%2B-3DDC84?style=for-the-badge&logo=android&logoColor=white)

## Features

- **Native Game Detection** — zero-JVM Binder monitor (`IProcessObserver` + focused root-task confirmation + APK/PackageManager classification), no hardcoded game lists
- **Per-Thread CPU & Scheduler Tuning** — cpuset tiers (`little`/`big`/`prime`/`all`) with affinity fallback, `SCHED_RR` for hot threads, `uclamp` / `schedtune`, CFS `nice`, `ioprio`, Qualcomm WALT, and MediaTek FPSGO
- **Dynamic Heavy-Thread Profiler** — automatically promotes unclassified heavy threads for custom engines and emulators
- **eBPF Frame-Aware Adaptive Tuning** — in-kernel `binder_transaction` FPS & jank tracking driving a PI `uclamp_min` controller and temporary `Prime -> PrimeBig` RT escalation
- **Per-Game Learned Profiles** — remembers each game's target FPS, sweet-spot `uclamp` scale, and heavy thread names across sessions
- **Background Isolation & Thermal Guard** — pins Android background cpusets to little cores in-game and halves `uclamp` / pauses RT when battery temperature exceeds the configured limit; restores everything cleanly on game exit

## Configuration

User settings live at `/data/adb/.config/AstralOpt/tune.conf` (auto-reloaded on each new game session, or immediately via `AstralOpt --restart` / the module Action button).

| Key | Default | Description |
|---|---|---|
| `rt` / `rt_scope` / `rt_priority` | `1` / `prime` / `1` | Per-thread `SCHED_RR` (`none \| prime \| prime_big`, prio `1..99`) |
| `walt` | `1` | Qualcomm WALT sysctls (auto-detected, no-op elsewhere) |
| `boost` | `1` | Enable `uclamp` (`sched_setattr`) or legacy `/dev/stune` fallback |
| `uclamp_prime_min` / `uclamp_big_min` / `uclamp_all_min` | `512` / `256` / `0` | Minimum utilization clamp (`0..1024`) |
| `uclamp_little_max` | `384` | Maximum utilization cap for little-tier game threads (`0` = uncapped) |
| `stune_prime_boost` / `stune_big_boost` | `50` / `20` | Legacy schedtune boost (`0..100`, only when `/dev/stune` exists) |
| `nice` / `ioprio` | `1` / `1` | `Big=-10` / `Little=+10` nice and `BE/1` asset-loader / `IDLE` log I/O |
| `dynamic_threads` | `1` | Promote heaviest unclassified threads dynamically |
| `adaptive_uclamp` | `1` | eBPF FPS/jank PI scaling (`35%..125%`) + frame-aware RT escalation |
| `bg_isolate` | `1` | Isolate `background` / `system-background` cpusets to little cores in-game |
| `thermal_limit_c` | `43` | Battery temperature (°C) to trigger thermal backoff (`2°C` hysteresis, `0` = off) |
| `bg_timeout_sec` | `0` | Drop session after N seconds in background (`0` = hold until process exits) |

## CLI & Module Action

```sh
AstralOpt --status   # Show daemon status, active game, and active policy
AstralOpt --restart  # Gracefully restart daemon and reload tune.conf
```

You can also tap the **Action** button in Magisk / KernelSU / APatch Manager (`action.sh`) to restart the daemon and print its status.

## Runtime Files

- `/data/adb/.config/AstralOpt/tune.conf` — user configuration
- `/data/adb/.config/AstralOpt/learned.conf` — auto-generated per-game learned profiles
- `/data/adb/.config/AstralOpt/gameinfo` — currently tracked game (`<pkg> <pid> <uid>`)
- `/data/adb/.config/AstralOpt/daemon.log` — rotating daemon log

## Requirements

- Android 10 or higher (`arm64-v8a`)
- Magisk, KernelSU, or APatch

## License

[GNU General Public License v3.0](LICENSE)
