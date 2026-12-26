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
// tune.rs - the actual per-thread tuning pass over /proc/<pid>/task.

use crate::cache::TidCache;
use crate::classify::{classify_io, classify_thread, Cluster, IoHint, CACHE_SKIP};
use crate::cpuset::{assign_tid_to_cpuset, CPUSET_ROOT};
use crate::fpsgo;
use crate::schedctl::SchedCtl;
use crate::topology::{set_affinity, Masks};
use crate::walt::Walt;
use crate::logln;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::time::{Duration, Instant};

const DYNAMIC_SAMPLE_INTERVAL: Duration = Duration::from_secs(3);
/// Minimum utime+stime delta ticks (~5% CPU over 3s at USER_HZ=100) to promote
/// an unclassified (`Skip`) thread dynamically.
const DYNAMIC_MIN_TICKS: u64 = 15;
const DYNAMIC_MAX_BIG_PROMOTIONS: usize = 3;

/// Tracks CPU ticks of unclassified (`Skip`) threads so non-Unity/non-Unreal
/// games and emulators still get their heaviest threads promoted to Prime/Big.
pub struct DynamicProfiler {
    enabled: bool,
    last_sample: Option<Instant>,
    prev_ticks: HashMap<i32, u64>,
    /// TIDs already promoted dynamically; survives `force` refresh so they are
    /// not wiped back to `CACHE_SKIP` and re-promoted every 3 seconds.
    promoted: HashMap<i32, Cluster>,
    /// Thread `comm` names learned from previous sessions (or promoted in this
    /// session) so they are promoted to `Big` immediately on cycle 1.
    learned_comms: HashSet<String>,
    promoted_comms: Vec<String>,
}

impl DynamicProfiler {
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled,
            last_sample: None,
            prev_ticks: HashMap::new(),
            promoted: HashMap::new(),
            learned_comms: HashSet::new(),
            promoted_comms: Vec::new(),
        }
    }

    pub fn set_enabled(&mut self, enabled: bool) {
        if !enabled {
            self.reset();
        }
        self.enabled = enabled;
    }

    pub fn seed_comms(&mut self, comms: &[String]) {
        self.learned_comms.clear();
        for c in comms {
            if !c.is_empty() {
                self.learned_comms.insert(c.clone());
            }
        }
    }

    pub fn promoted_comms(&self) -> &[String] {
        &self.promoted_comms
    }

    pub fn reset(&mut self) {
        self.last_sample = None;
        self.prev_ticks.clear();
        self.promoted.clear();
        self.learned_comms.clear();
        self.promoted_comms.clear();
    }

    fn reset_cycle_state(&mut self) {
        self.last_sample = None;
        self.prev_ticks.clear();
        self.promoted.clear();
        self.promoted_comms.clear();
    }

    fn due(&self, now: Instant) -> bool {
        self.enabled
            && self
                .last_sample
                .is_none_or(|t| now.duration_since(t) >= DYNAMIC_SAMPLE_INTERVAL)
    }
}

/// Parses `utime + stime` (fields 14 and 15) from `/proc/<pid>/task/<tid>/stat`.
fn parse_stat_cpu_ticks(stat: &str) -> Option<u64> {
    let (_, after_comm) = stat.rsplit_once(')')?;
    let mut fields = after_comm.split_whitespace();
    // Fields after ')': 0=state, 1=ppid, ..., 11=utime (field 14), 12=stime (field 15).
    let utime = fields.nth(11)?.parse::<u64>().ok()?;
    let stime = fields.next()?.parse::<u64>().ok()?;
    Some(utime.saturating_add(stime))
}

fn read_thread_cpu_ticks(pid: i32, tid: i32) -> Option<u64> {
    let stat = fs::read_to_string(format!("/proc/{pid}/task/{tid}/stat")).ok()?;
    parse_stat_cpu_ticks(&stat)
}

fn select_dynamic_promotions(
    mut deltas: Vec<(i32, u64)>,
    pid_has_prime: bool,
) -> Vec<(i32, Cluster)> {
    deltas.retain(|&(_, d)| d >= DYNAMIC_MIN_TICKS);
    deltas.sort_unstable_by(|a, b| b.1.cmp(&a.1));

    let mut out = Vec::new();
    let mut has_prime = pid_has_prime;
    let mut big_count = 0usize;
    for (tid, _) in deltas {
        if !has_prime {
            out.push((tid, Cluster::Prime));
            has_prime = true;
        } else if big_count < DYNAMIC_MAX_BIG_PROMOTIONS {
            out.push((tid, Cluster::Big));
            big_count += 1;
        } else {
            break;
        }
    }
    out
}

fn read_thread_comm(pid: i32, tid: i32) -> String {
    match fs::read_to_string(format!("/proc/{}/task/{}/comm", pid, tid)) {
        Ok(s) => s.trim_end_matches('\n').to_string(),
        Err(_) => String::new(),
    }
}

/// Moves a thread to `cluster` via cpuset (or sched_setaffinity fallback)
/// without changing scheduler policy, uclamp, or WALT. Used to evict
/// unclassified (`Skip`) threads that inherited the single prime core.
fn move_thread_cpu(tid: i32, cluster: Cluster, cpuset_ready: bool, masks: &Masks) -> bool {
    if cluster == Cluster::Skip {
        return false;
    }
    if cpuset_ready && assign_tid_to_cpuset(tid, cluster).is_ok() {
        true
    } else {
        let mask = match cluster {
            Cluster::Little => &masks.little,
            Cluster::Big => &masks.big,
            Cluster::Prime => &masks.prime,
            Cluster::All => &masks.all,
            Cluster::Skip => unreachable!(),
        };
        set_affinity(tid, mask)
    }
}

/// Returns true if the thread was actually moved/pinned or re-scheduled.
fn assign_thread(
    tid: i32,
    cluster: Cluster,
    io_hint: IoHint,
    cpuset_ready: bool,
    masks: &Masks,
    sched: &SchedCtl,
    walt: &Walt,
) -> bool {
    if cluster == Cluster::Skip {
        return false;
    }

    let moved = move_thread_cpu(tid, cluster, cpuset_ready, masks);

    // RT policy + uclamp/schedtune + nice + ioprio, then WALT. These are
    // independent of the cpuset result: they still apply when cpuset is unavailable.
    let sched_ok = sched.apply(tid, cluster, io_hint);
    if sched_ok {
        walt.apply(tid);
    }
    moved || sched_ok
}

/// TIDs currently resident in the prime cpuset.
///
/// A thread only ends up there without being classified by us when it
/// inherits its parent's cpuset, so tune_pid uses this set to evict those
/// inherited threads before they occupy the single prime core forever.
fn prime_resident_tids(cpuset_ready: bool) -> HashSet<i32> {
    if !cpuset_ready {
        return HashSet::new();
    }
    fs::read_to_string(format!("{}/prime/tasks", CPUSET_ROOT))
        .map(|s| {
            s.split_whitespace()
                .filter_map(|t| t.parse::<i32>().ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Prime is a single core on most SoCs, so only ONE thread per process may
/// own it. Additional prime-classified threads (a Unity game spawning several
/// `UnityMain` threads, for example) are demoted to the big cluster.
///
/// `is_holder` is true for the TID that already owned prime before this cycle;
/// it keeps its slot instead of being demoted to itself.
fn effective_cluster(cluster: Cluster, pid_has_prime: bool, is_holder: bool) -> Cluster {
    if cluster == Cluster::Prime && pid_has_prime && !is_holder {
        Cluster::Big
    } else {
        cluster
    }
}

pub struct TuneStats {
    pub matched: i32,
    pub written: i32,
    pub failed: i32,
    /// How many of the game's processes were scanned this cycle.
    pub procs: i32,
}

/// Tunes every process of the active game.
///
/// Games routinely run several processes under one package (`pkg`,
/// `pkg:render`, `pkg:unityKillProcess`, sandboxed clones, ...). `pids` holds
/// all of them, so their threads get pinned too instead of only the pid the
/// foreground monitor happened to report.
///
/// `force` = ignore cache hits and re-apply everything (periodic refresh).
pub fn tune_game_threads(
    pkg: &str,
    pids: &[i32],
    cache: &mut TidCache,
    cpuset_ready: bool,
    masks: &Masks,
    fpsgo_available: bool,
    force: bool,
    sched: &SchedCtl,
    walt: &Walt,
    profiler: &mut DynamicProfiler,
) -> TuneStats {
    let new_game = cache.begin_cycle(pkg);
    if new_game {
        profiler.reset_cycle_state();
    }
    let now = Instant::now();
    let sample_dynamic = profiler.due(now);
    let mut seen_dynamic: HashSet<i32> = HashSet::new();
    let mut alive_tids: HashSet<i32> = HashSet::new();
    let prime_tids = prime_resident_tids(cpuset_ready);
    let mut st = TuneStats {
        matched: 0,
        written: 0,
        failed: 0,
        procs: pids.len() as i32,
    };

    for &pid in pids {
        let written_before = st.written;
        tune_pid(
            pid,
            cache,
            cpuset_ready,
            masks,
            force,
            &prime_tids,
            &mut st,
            sched,
            walt,
            profiler,
            sample_dynamic,
            &mut seen_dynamic,
            &mut alive_tids,
        );

        // FPSGO hard-migrate is per-pid; only nudge pids we actually touched.
        if new_game || st.written != written_before || force {
            fpsgo::hard_migrate(pid, fpsgo_available);
        }
    }

    profiler.promoted.retain(|tid, _| alive_tids.contains(tid));
    if sample_dynamic {
        profiler.last_sample = Some(now);
        profiler.prev_ticks.retain(|tid, _| seen_dynamic.contains(tid));
    }

    cache.end_scan();
    st
}

#[allow(clippy::too_many_arguments)]
fn tune_pid(
    pid: i32,
    cache: &mut TidCache,
    cpuset_ready: bool,
    masks: &Masks,
    force: bool,
    prime_tids: &HashSet<i32>,
    st: &mut TuneStats,
    sched: &SchedCtl,
    walt: &Walt,
    profiler: &mut DynamicProfiler,
    sample_dynamic: bool,
    seen_dynamic: &mut HashSet<i32>,
    alive_tids: &mut HashSet<i32>,
) {
    let task_dir = format!("/proc/{}/task", pid);
    let entries = match fs::read_dir(&task_dir) {
        Ok(e) => e,
        Err(_) => {
            // Process exited between enumeration and here; nothing to do.
            return;
        }
    };

    let mut tids: Vec<i32> = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name();
        let tid: i32 = match name.to_str().and_then(|s| s.parse().ok()) {
            Some(t) if t > 0 => t,
            _ => continue,
        };
        tids.push(tid);
        alive_tids.insert(tid);
    }

    // Which thread already owns this process' prime slot? The cache byte is
    // the source of truth, so the slot survives across scan cycles even when
    // the thread itself is a cache hit (and therefore not re-assigned).
    let holder = tids
        .iter()
        .copied()
        .find(|&tid| cache.get(tid) == Cluster::Prime.cache_byte());
    let mut pid_has_prime = holder.is_some();
    let mut skip_tids: Vec<i32> = Vec::new();

    for tid in tids {
        let cached = if force { 0 } else { cache.get(tid) };
        if cached == CACHE_SKIP {
            // Skipped threads are normally left alone, but one that inherited
            // the prime cpuset from a pinned parent would keep stealing the
            // single prime core. Move it out once (CPU placement only).
            if prime_tids.contains(&tid) && move_thread_cpu(tid, Cluster::All, cpuset_ready, masks)
            {
                st.written += 1;
            }
            skip_tids.push(tid);
            continue;
        }
        // Any non-zero, non-skip cache byte means "already assigned":
        // 1=little, 2=big, 3=all, 5=prime.
        if cached != 0 {
            st.matched += 1;
            continue;
        }

        let comm = read_thread_comm(pid, tid);
        if comm.is_empty() {
            continue;
        }

        let mut cluster = classify_thread(&comm);
        if cluster == Cluster::Skip {
            if let Some(&promoted) = profiler.promoted.get(&tid) {
                cluster = promoted;
            } else if profiler.enabled && profiler.learned_comms.contains(&comm) {
                cluster = Cluster::Big;
                profiler.promoted.insert(tid, cluster);
            } else {
                if prime_tids.contains(&tid)
                    && move_thread_cpu(tid, Cluster::All, cpuset_ready, masks)
                {
                    st.written += 1;
                }
                cache.put(tid, CACHE_SKIP);
                skip_tids.push(tid);
                continue;
            }
        }

        let io_hint = classify_io(&comm);
        let cluster = effective_cluster(cluster, pid_has_prime, holder == Some(tid));
        st.matched += 1;
        if assign_thread(tid, cluster, io_hint, cpuset_ready, masks, sched, walt) {
            if cluster == Cluster::Prime {
                pid_has_prime = true;
            }
            cache.put(tid, cluster.cache_byte());
            st.written += 1;
        } else {
            // not cached -> retried next cycle
            st.failed += 1;
        }
    }

    // Dynamic fallback: promote the heaviest unclassified threads so custom
    // engines & emulators still benefit from Prime/Big pinning.
    if sample_dynamic {
        let mut deltas: Vec<(i32, u64)> = Vec::new();
        let mut delta_by_tid: HashMap<i32, u64> = HashMap::new();
        for tid in skip_tids {
            if profiler.promoted.contains_key(&tid) {
                continue;
            }
            let Some(ticks) = read_thread_cpu_ticks(pid, tid) else {
                continue;
            };
            seen_dynamic.insert(tid);
            if let Some(prev) = profiler.prev_ticks.insert(tid, ticks) {
                let delta = ticks.saturating_sub(prev);
                if delta >= DYNAMIC_MIN_TICKS {
                    deltas.push((tid, delta));
                    delta_by_tid.insert(tid, delta);
                }
            }
        }
        for (tid, cluster) in select_dynamic_promotions(deltas, pid_has_prime) {
            st.matched += 1;
            if assign_thread(tid, cluster, IoHint::None, cpuset_ready, masks, sched, walt) {
                let comm = read_thread_comm(pid, tid);
                let ticks = delta_by_tid.get(&tid).copied().unwrap_or(0);
                logln!(
                    "astralopt: dynamic promote pid={} tid={} comm={} -> {:?} (+{} ticks)",
                    pid,
                    tid,
                    comm,
                    cluster,
                    ticks
                );
                profiler.promoted.insert(tid, cluster);
                if !comm.is_empty() && !profiler.promoted_comms.iter().any(|c| c == &comm) {
                    profiler.promoted_comms.push(comm);
                }
                cache.put(tid, cluster.cache_byte());
                st.written += 1;
            } else {
                st.failed += 1;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_prime_thread_per_process() {
        // first prime candidate is allowed through
        assert_eq!(effective_cluster(Cluster::Prime, false, false), Cluster::Prime);
        // a second prime-classified thread is demoted to big
        assert_eq!(effective_cluster(Cluster::Prime, true, false), Cluster::Big);
        // the existing holder keeps its slot (this is what force-refresh hits)
        assert_eq!(effective_cluster(Cluster::Prime, true, true), Cluster::Prime);
        // other clusters are never touched
        assert_eq!(effective_cluster(Cluster::Big, true, false), Cluster::Big);
        assert_eq!(effective_cluster(Cluster::All, true, false), Cluster::All);
    }

    #[test]
    fn prime_set_is_empty_when_cpuset_is_unavailable() {
        assert!(prime_resident_tids(false).is_empty());
    }

    #[test]
    fn parses_proc_stat_cpu_ticks_with_spaces_in_comm() {
        let stat = "1234 (My Game (Main)) R 1 2 3 4 5 6 7 8 9 10 150 25 0 0 20 0";
        assert_eq!(parse_stat_cpu_ticks(stat), Some(175));
    }

    #[test]
    fn dynamic_promotions_fill_prime_then_cap_big() {
        let deltas = vec![(1, 5), (2, 80), (3, 40), (4, 30), (5, 25), (6, 20)];
        assert_eq!(
            select_dynamic_promotions(deltas.clone(), false),
            vec![
                (2, Cluster::Prime),
                (3, Cluster::Big),
                (4, Cluster::Big),
                (5, Cluster::Big),
            ]
        );
        assert_eq!(
            select_dynamic_promotions(deltas, true),
            vec![
                (2, Cluster::Big),
                (3, Cluster::Big),
                (4, Cluster::Big),
            ]
        );
    }
}
