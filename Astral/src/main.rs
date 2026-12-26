// Copyright (C) 2026 Zexshia
//
// This program is free software: you can redistribute it and/or modify
// it under the terms of the GNU General Public License as published by
// the Free Software Foundation, version 3.
//
// This program is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE.  See the
// GNU General Public License for more details.
//
// You should have received a copy of the GNU General Public License
// along with this program.  If not, see <https://www.gnu.org/licenses/>.
//
// main.rs - AstralOpt: game thread/CPU tuner with built-in native Binder monitor.
//
// Tracks the active game natively via libbinder_ndk (IProcessObserver +
// getFocusedRootTaskInfo) and APK/PackageManager game detection, mirroring
// the active game to /data/adb/.config/AstralOpt/gameinfo for inspection.
// Zero JVM / app_process, zero external crates, fully standalone.
//
// Mechanisms:
//   1. cpuset clustering: /dev/cpuset/AstralOpt/{little,big,prime,all}
//   2. sched_setaffinity() per-tid fallback
//   3. MediaTek FPSGO "hard migrate" boost (best-effort)
//
// Layout:
//   android_ffi.rs   raw C bindings (bionic libc + liblog)
//   binder.rs        libbinder_ndk wrapper via dlopen
//   dex.rs           native VDEX/DEX transaction-code resolver
//   codes.rs         binder transaction-code cache
//   game_detect.rs   native game detection (APK AXML + PackageManager dump)
//   monitor.rs       native Binder active-game monitor
//   log.rs           logger: file + logcat, via android_ffi
//   gameinfo.rs      active-game struct + /proc pid lookup
//   topology.rs      CPU cluster detection (little/big/prime) + affinity masks
//   cpuset.rs        cpuset tier setup
//   classify.rs      thread-name -> cluster rules (supports Unity, Unreal Engine)
//   cache.rs         per-game TID classification cache
//   tune.rs          the per-thread tuning pass
//   fpsgo.rs         MediaTek FPSGO boost
//   lock.rs          single-instance flock
//   module_prop.rs   Magisk module.prop status line
//   util.rs          small fs helpers
//
// Build (arm64, Android NDK target), Rust >= 1.85:
//   cargo ndk -t arm64-v8a build --release
//
// Must run as root. std only, no external crates (liblog is linked from the
// NDK sysroot, not from crates.io).

mod android_ffi;
mod binder;
mod cache;
mod classify;
mod codes;
mod cpuset;
mod dex;
mod fps_bpf;
mod fpsgo;
mod game_detect;
mod gameinfo;
mod learned;
mod lock;
mod log;
mod module_prop;
mod monitor;
mod policy;
mod schedctl;
mod thermal;
mod topology;
mod tune;
mod util;
mod walt;

use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use crate::android_ffi as ffi;
use crate::cache::TidCache;
use crate::cpuset::BgIsolator;
use crate::fps_bpf::FpsController;
use crate::gameinfo::{find_pids, read_gameinfo};
use crate::learned::LearnedStore;
use crate::lock::acquire_lock;
use crate::log::LOG_PATH;
use crate::module_prop::{desc_alive, update_module_description, DESC_STOPPED};
use crate::policy::Policy;
use crate::schedctl::SchedCtl;
use crate::thermal::ThermalGuard;
use crate::topology::{build_masks, detect_topology};
use crate::tune::{tune_game_threads, DynamicProfiler};
use crate::walt::Walt;

// logln! / logerr! are #[macro_export]ed from log.rs, so they already live in
// this (crate root) module's macro namespace -- no import needed.

const CONFIG_DIR: &str = "/data/adb/.config/AstralOpt";

const ACTIVE_POLL_SEC: u64 = 1; // while a game is running
const IDLE_POLL_SEC: u64 = 3; // no game -> poll slower, save battery
const REFRESH_SEC: u64 = 15; // force re-apply (affinity may be reset by ROM/app)

static RUNNING: AtomicBool = AtomicBool::new(true);

extern "C" fn handle_signal(_sig: i32) {
    RUNNING.store(false, Ordering::SeqCst);
}

fn is_astralopt_pid(pid: i32) -> bool {
    let Ok(raw) = fs::read(format!("/proc/{pid}/cmdline")) else {
        return false;
    };
    let Some(first) = raw.split(|&b| b == 0).next() else {
        return false;
    };
    let cmd = String::from_utf8_lossy(first);
    cmd.rsplit('/').next() == Some("AstralOpt")
}

fn pid_alive(pid: i32) -> bool {
    pid > 0 && std::path::Path::new(&format!("/proc/{pid}")).exists()
}

fn wait_stopped(old_pid: i32, max_wait_ms: u64) -> bool {
    let steps = (max_wait_ms / 50).max(1);
    for _ in 0..steps {
        if !lock::is_locked() && !pid_alive(old_pid) {
            return true;
        }
        thread::sleep(Duration::from_millis(50));
    }
    !lock::is_locked() && !pid_alive(old_pid)
}

/// Detaches into a standalone helper, stops the running AstralOpt daemon
/// (SIGTERM -> graceful wait -> SIGKILL fallback), and launches a fresh instance.
fn restart_daemon() -> ! {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(e) => {
            logerr!("astralopt: --restart: cannot resolve current_exe: {e}");
            std::process::exit(1);
        }
    };

    if unsafe { ffi::daemon(0, 0) } != 0 {
        logwarn!("astralopt: --restart: daemon() failed, continuing in foreground");
    }

    let self_pid = std::process::id() as i32;
    if let Some(old_pid) = lock::read_lock_pid() {
        if old_pid != self_pid && is_astralopt_pid(old_pid) {
            logln!("astralopt: --restart: stopping existing daemon (pid={old_pid})");
            unsafe {
                ffi::kill(old_pid, ffi::SIGTERM);
            }
            if !wait_stopped(old_pid, 5_000) {
                logwarn!("astralopt: --restart: pid={old_pid} did not exit after SIGTERM, sending SIGKILL");
                unsafe {
                    ffi::kill(old_pid, ffi::SIGKILL);
                }
                let _ = wait_stopped(old_pid, 1_000);
            }
        }
    }

    match std::process::Command::new(&exe)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .spawn()
    {
        Ok(child) => {
            logln!("astralopt: --restart: launched new instance (helper pid={})", child.id());
            std::process::exit(0);
        }
        Err(e) => {
            logerr!("astralopt: --restart: failed to spawn {}: {e}", exe.display());
            std::process::exit(1);
        }
    }
}

/// Prints a human-readable snapshot of the running daemon, active game, and
/// current `tune.conf` policy. Exits 0 if the daemon is running, 1 otherwise.
fn print_status() -> ! {
    let locked = lock::is_locked();
    let pid = lock::read_lock_pid();
    let running = locked && pid.is_some_and(|p| pid_alive(p) && is_astralopt_pid(p));

    if running {
        println!("status: running (pid={})", pid.unwrap_or(0));
    } else if locked {
        println!("status: running (pid={})", pid.unwrap_or(0));
    } else {
        println!("status: stopped");
    }

    match read_gameinfo() {
        Some(gi) => println!("game: {} (pid={} uid={})", gi.pkg, gi.pid, gi.uid),
        None => println!("game: none"),
    }

    let p = Policy::load();
    println!(
        "policy: rt={}({:?},p{}) walt={} boost={} uclamp(p/b/a/lmax)={}/{}/{}/{} nice={} ioprio={} dyn={} adp={} bg_iso={} thermal={}C bg_timeout={}s",
        p.rt_enable as u8,
        p.rt_scope,
        p.rt_priority,
        p.walt_enable as u8,
        p.boost_enable as u8,
        p.uclamp_prime_min,
        p.uclamp_big_min,
        p.uclamp_all_min,
        p.uclamp_little_max,
        p.nice_enable as u8,
        p.ioprio_enable as u8,
        p.dynamic_threads as u8,
        p.adaptive_uclamp as u8,
        p.bg_isolate as u8,
        p.thermal_limit_c,
        p.bg_timeout_sec
    );

    std::process::exit(if running || locked { 0 } else { 1 });
}

fn main() {
    if std::env::args().skip(1).any(|a| a == "--status") {
        print_status();
    }

    if unsafe { ffi::geteuid() } != 0 {
        logerr!("astralopt: must run as root");
        std::process::exit(1);
    }

    // Must exist before daemon() so log + lock files can be created.
    let _ = fs::create_dir_all(CONFIG_DIR);

    if std::env::args().skip(1).any(|a| a == "--restart") {
        restart_daemon();
    }

    // stdio -> /dev/null; we have our own persistent logger.
    if unsafe { ffi::daemon(0, 0) } != 0 {
        logwarn!("astralopt: daemon() failed, continuing in foreground");
    }

    unsafe {
        ffi::signal(ffi::SIGPIPE, ffi::SIG_IGN);
        // `signal()` takes a handler address as a raw pointer-sized value.
        ffi::signal(ffi::SIGTERM, handle_signal as *const () as usize);
        ffi::signal(ffi::SIGINT, handle_signal as *const () as usize);
    }

    // Keep the guard alive for the whole of main().
    let _lock_guard = match acquire_lock() {
        Some(f) => f,
        None => {
            logln!(
                "astralopt: another instance is already running (lock: {}), exiting",
                lock::LOCK_PATH
            );
            std::process::exit(1);
        }
    };

    // AsoulOpt-compatible extensions, all feature-gated via tune.conf and
    // self-detecting so unsupported kernels stay no-op.
    let mut policy = Policy::load();
    let mut config_mtime = Policy::config_mtime();
    let mut sched = SchedCtl::init(&policy);
    let mut walt = Walt::init(&policy);

    update_module_description(&desc_alive(std::process::id()));

    logln!(
        "astralopt: starting up (log file: {}, walt={})",
        LOG_PATH,
        walt.available()
    );

    let topo = match detect_topology() {
        Some(t) => t,
        None => {
            logerr!("astralopt: failed to detect CPU topology, aborting");
            std::process::exit(1);
        }
    };
    logln!(
        "astralopt: little={} big={} prime={} all={} cores",
        topo.little.len(),
        topo.big.len(),
        topo.prime.len(),
        topo.all.len()
    );
    if topo.prime.is_empty() {
        logln!("astralopt: no prime tier detected, prime-classified threads fall back to big");
    }

    let masks = build_masks(&topo);
    let cpuset_ready = cpuset::setup_cpuset(&topo);
    if !cpuset_ready {
        logwarn!("astralopt: cpuset setup failed, using sched_setaffinity fallback");
    }
    let mut bg_iso = BgIsolator::new(&topo, policy.bg_isolate);
    let mut thermal = ThermalGuard::new(policy.thermal_limit_c);
    let mut profiler = DynamicProfiler::new(policy.dynamic_threads);
    let mut fps_ctrl = FpsController::new(&topo.all, policy.adaptive_uclamp);
    let mut learned = LearnedStore::load();

    let fpsgo_available = fpsgo::available();
    if fpsgo_available {
        logln!("astralopt: MediaTek FPSGO hard-migrate available");
    }

    let native_monitor = monitor::start(CONFIG_DIR, policy.bg_timeout_sec);

    let mut cache = TidCache::new();
    let mut last_seen_pkg = String::new();
    let mut had_active_game = false;
    let mut last_refresh = Instant::now();

    while RUNNING.load(Ordering::SeqCst) {
        let mut active = false;

        let current_game = if native_monitor {
            monitor::active_game()
        } else {
            read_gameinfo()
        };

        if let Some(gi) = current_game {
            // Discover every process of the game (main + ":sub" children,
            // sandbox clones). This also covers the case where the pid the
            // monitor wrote is stale but the game is still alive.
            let pids = find_pids(&gi.pkg);
            if !pids.is_empty() {
                active = true;

                if !had_active_game || gi.pkg != last_seen_pkg {
                    if had_active_game && !last_seen_pkg.is_empty() && gi.pkg != last_seen_pkg {
                        learned.update_and_save(
                            &last_seen_pkg,
                            fps_ctrl.learned_summary(),
                            profiler.promoted_comms(),
                        );
                        fps_ctrl.reset();
                        profiler.reset();
                        sched.set_rt_boost(false);
                        sched.set_uclamp_scale(100);
                    }
                    let cur_mtime = Policy::config_mtime();
                    if cur_mtime != config_mtime {
                        config_mtime = cur_mtime;
                        policy = Policy::load();
                        sched.update_policy(&policy);
                        walt.update_policy(&policy);
                        bg_iso.set_enabled(policy.bg_isolate);
                        thermal.update_limit(policy.thermal_limit_c);
                        profiler.set_enabled(policy.dynamic_threads);
                        fps_ctrl.set_enabled(policy.adaptive_uclamp);
                        if !policy.adaptive_uclamp {
                            sched.set_uclamp_scale(100);
                            sched.set_rt_boost(false);
                        }
                        monitor::set_bg_timeout(policy.bg_timeout_sec);
                        logln!("astralopt: reloaded tune.conf for new game session");
                    }
                    if let Some(prof) = learned.get(&gi.pkg) {
                        if policy.adaptive_uclamp {
                            fps_ctrl.seed_from_profile(prof.target_fps, prof.uclamp_scale);
                            sched.set_uclamp_scale(prof.uclamp_scale);
                        }
                        if policy.dynamic_threads {
                            profiler.seed_comms(&prof.big_comms);
                        }
                        logln!(
                            "astralopt: loaded learned profile {} (target={}fps scale={}% comms={})",
                            gi.pkg,
                            prof.target_fps,
                            prof.uclamp_scale,
                            prof.big_comms.len()
                        );
                    }
                    walt.on_game_enter();
                    bg_iso.on_game_enter();
                    logln!(
                        "astralopt: session start {} (pid={}, {} proc(s), dyn={}, adp={}, bg_iso={}, thermal={}C)",
                        gi.pkg,
                        gi.pid,
                        pids.len(),
                        policy.dynamic_threads,
                        policy.adaptive_uclamp,
                        policy.bg_isolate,
                        policy.thermal_limit_c
                    );
                }

                let mut force = last_refresh.elapsed() >= Duration::from_secs(REFRESH_SEC);
                if let Some(backoff) = thermal.poll() {
                    sched.set_thermal_backoff(backoff);
                    force = true;
                }
                let fps_upd = fps_ctrl.tick(&pids);
                if let Some(scale_pct) = fps_upd.scale_pct {
                    sched.set_uclamp_scale(scale_pct);
                    force = true;
                }
                if let Some(rt_boost) = fps_upd.rt_boost {
                    sched.set_rt_boost(rt_boost);
                    force = true;
                }
                if force {
                    last_refresh = Instant::now();
                }

                let st = tune_game_threads(
                    &gi.pkg,
                    &pids,
                    &mut cache,
                    cpuset_ready,
                    &masks,
                    fpsgo_available,
                    force,
                    &sched,
                    &walt,
                    &mut profiler,
                );

                // Log only on game change or real new assignments; periodic
                // refresh re-writes are silent.
                if gi.pkg != last_seen_pkg || (st.written > 0 && !force) {
                    logln!(
                        "astralopt: {} (reported pid={}) -> {} proc(s), {} matched, {} assigned, {} failed",
                        gi.pkg,
                        gi.pid,
                        st.procs,
                        st.matched,
                        st.written,
                        st.failed
                    );
                }
                last_seen_pkg.clone_from(&gi.pkg);
                had_active_game = true;
            }
        }

        if !active && had_active_game {
            logln!("astralopt: session end {} (gameinfo empty/stale)", last_seen_pkg);
            learned.update_and_save(
                &last_seen_pkg,
                fps_ctrl.learned_summary(),
                profiler.promoted_comms(),
            );
            sched.restore_all();
            sched.set_thermal_backoff(false);
            sched.set_rt_boost(false);
            sched.set_uclamp_scale(100);
            walt.on_game_exit();
            bg_iso.on_game_exit();
            thermal.reset();
            profiler.reset();
            fps_ctrl.reset();
            last_seen_pkg.clear();
            had_active_game = false;
        }

        let sleep = if active { ACTIVE_POLL_SEC } else { IDLE_POLL_SEC };
        thread::sleep(Duration::from_secs(sleep));
    }

    // Persist active session learning before shutdown.
    if had_active_game && !last_seen_pkg.is_empty() {
        learned.update_and_save(
            &last_seen_pkg,
            fps_ctrl.learned_summary(),
            profiler.promoted_comms(),
        );
    }

    // Return RT policies, uclamp, nice, ioprio, WALT, and background cpusets.
    sched.restore_all();
    walt.on_game_exit();
    bg_iso.on_game_exit();

    update_module_description(DESC_STOPPED);

    logln!("astralopt: shutting down");
}
