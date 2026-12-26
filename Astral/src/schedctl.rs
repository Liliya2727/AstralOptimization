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
// schedctl.rs - RT scheduling + the schedtune-equivalent boost.
//
// Two features from AsoulOpt are ported here, plus their modern replacement:
//
//  1. SCHED_RR | SCHED_RESET_ON_FORK for hot game threads (per-thread only;
//     global kernel RT sysctls are left untouched so boot/idle behavior is
//     unaffected).
//
//  2. A schedtune-like per-thread boost. schedtune was removed from mainline;
//     the supported mechanism is uclamp via sched_setattr(), which is what
//     schedutil / sugov_ext / schedhorizon-style EAS governors actually honour.
//     If uclamp is unavailable but /dev/stune exists, fall back to schedtune
//     cgroups. Otherwise this is a silent no-op.
//
// Policy and uclamp are applied in ONE sched_setattr() call: sched_setattr
// always rewrites sched_policy, so doing them separately would reset the RT
// policy we just set. sched_setscheduler() is the fallback for old kernels.

use crate::android_ffi as ffi;
use crate::classify::{Cluster, IoHint};
use crate::logln;
use crate::policy::{Policy, RtScope};
use std::collections::HashSet;
use std::ffi::c_void;
use std::fs;
use std::sync::Mutex;

const UCLAMP_PROBE: &str = "/proc/sys/kernel/sched_util_clamp_min";
const STUNE_ROOT: &str = "/dev/stune";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BoostBackend {
    Uclamp,
    Schedtune,
    None,
}

pub struct SchedCtl {
    rt_enable: bool,
    rt_scope: RtScope,
    rt_priority: i32,
    boost: BoostBackend,
    uclamp_supported: bool,
    stune_supported: bool,
    /// Indexed by cluster_idx(): little, big, prime, all.
    uclamp: [u32; 4],
    uclamp_max: [u32; 4],
    stune_boost: [u32; 4],
    nice_enable: bool,
    ioprio_enable: bool,
    thermal_backoff: bool,
    rt_boost: bool,
    uclamp_scale_pct: u32,
    /// TIDs whose policy/uclamp/nice we changed, so game exit/shutdown can undo it.
    touched: Mutex<HashSet<i32>>,
    /// TIDs whose I/O priority we changed.
    touched_io: Mutex<HashSet<i32>>,
    /// Original global schedtune.boost values saved before modifying.
    saved_stune: Mutex<Vec<(String, String)>>,
}

fn cluster_idx(c: Cluster) -> usize {
    match c {
        Cluster::Little => 0,
        Cluster::Big => 1,
        Cluster::Prime => 2,
        Cluster::All => 3,
        Cluster::Skip => 0,
    }
}

fn write_value(path: &str, value: &str) -> bool {
    fs::write(path, format!("{value}\n")).is_ok()
}

impl SchedCtl {
    fn little_uclamp_max(policy: &Policy) -> u32 {
        if policy.uclamp_little_max == 0 {
            ffi::UCLAMP_MAX
        } else {
            policy.uclamp_little_max.min(ffi::UCLAMP_MAX)
        }
    }

    pub fn init(policy: &Policy) -> Self {
        let uclamp_supported = Self::uclamp_works();
        let stune_supported = std::path::Path::new(STUNE_ROOT).is_dir();
        let mut me = Self {
            rt_enable: policy.rt_enable,
            rt_scope: policy.rt_scope,
            rt_priority: policy.rt_priority,
            boost: BoostBackend::None,
            uclamp_supported,
            stune_supported,
            uclamp: [
                policy.uclamp_all_min, // little
                policy.uclamp_big_min,
                policy.uclamp_prime_min,
                policy.uclamp_all_min,
            ],
            uclamp_max: [
                Self::little_uclamp_max(policy),
                ffi::UCLAMP_MAX,
                ffi::UCLAMP_MAX,
                ffi::UCLAMP_MAX,
            ],
            stune_boost: [0, policy.stune_big_boost, policy.stune_prime_boost, 0],
            nice_enable: policy.nice_enable,
            ioprio_enable: policy.ioprio_enable,
            thermal_backoff: false,
            rt_boost: false,
            uclamp_scale_pct: 100,
            touched: Mutex::new(HashSet::new()),
            touched_io: Mutex::new(HashSet::new()),
            saved_stune: Mutex::new(Vec::new()),
        };

        me.select_boost(policy.boost_enable);

        logln!(
            "astralopt: schedctl rt={} scope={:?} prio={} boost={:?} uclamp(p/b/lmax)={}/{}/{} nice={} ioprio={}",
            me.rt_enable,
            me.rt_scope,
            me.rt_priority,
            me.boost,
            me.uclamp[2],
            me.uclamp[1],
            me.uclamp_max[0],
            me.nice_enable,
            me.ioprio_enable
        );
        me
    }

    fn select_boost(&mut self, enable: bool) {
        self.boost = if !enable {
            BoostBackend::None
        } else if self.uclamp_supported {
            BoostBackend::Uclamp
        } else if self.stune_supported {
            BoostBackend::Schedtune
        } else {
            BoostBackend::None
        };
    }

    pub fn update_policy(&mut self, policy: &Policy) {
        self.rt_enable = policy.rt_enable;
        self.rt_scope = policy.rt_scope;
        self.rt_priority = policy.rt_priority;
        self.uclamp = [
            policy.uclamp_all_min,
            policy.uclamp_big_min,
            policy.uclamp_prime_min,
            policy.uclamp_all_min,
        ];
        self.uclamp_max = [
            Self::little_uclamp_max(policy),
            ffi::UCLAMP_MAX,
            ffi::UCLAMP_MAX,
            ffi::UCLAMP_MAX,
        ];
        self.stune_boost = [0, policy.stune_big_boost, policy.stune_prime_boost, 0];
        self.nice_enable = policy.nice_enable;
        self.ioprio_enable = policy.ioprio_enable;
        self.select_boost(policy.boost_enable);
    }

    /// Probe sched_setattr on ourselves with a no-op uclamp request.
    fn uclamp_works() -> bool {
        if !std::path::Path::new(UCLAMP_PROBE).exists() {
            return false;
        }
        let attr = ffi::SchedAttr {
            size: std::mem::size_of::<ffi::SchedAttr>() as u32,
            sched_policy: ffi::SCHED_OTHER as u32,
            sched_flags: ffi::SCHED_FLAG_UTIL_CLAMP_MIN | ffi::SCHED_FLAG_UTIL_CLAMP_MAX,
            sched_nice: 0,
            sched_priority: 0,
            sched_runtime: 0,
            sched_deadline: 0,
            sched_period: 0,
            sched_util_min: 0,
            sched_util_max: ffi::UCLAMP_MAX,
        };
        Self::setattr(std::process::id() as i32, &attr)
    }

    fn setattr(tid: i32, attr: &ffi::SchedAttr) -> bool {
        let ptr = attr as *const ffi::SchedAttr as *const c_void;
        unsafe { ffi::syscall(ffi::NR_SCHED_SETATTR, tid as i64, ptr, 0i64) == 0 }
    }

    pub fn set_thermal_backoff(&mut self, active: bool) {
        self.thermal_backoff = active;
    }

    pub fn set_rt_boost(&mut self, active: bool) {
        self.rt_boost = active;
    }

    pub fn set_uclamp_scale(&mut self, pct: u32) {
        self.uclamp_scale_pct = pct.clamp(25, 150);
    }

    fn effective_uclamp_min(&self, idx: usize) -> u32 {
        let base = self.uclamp[idx];
        let scaled = ((base as u64) * (self.uclamp_scale_pct as u64) / 100) as u32;
        let capped = scaled.min(ffi::UCLAMP_MAX);
        if self.thermal_backoff { capped / 2 } else { capped }
    }

    fn wants_rt(&self, cluster: Cluster) -> bool {
        if !self.rt_enable || self.thermal_backoff {
            return false;
        }
        match self.rt_scope {
            RtScope::None => false,
            RtScope::Prime => {
                cluster == Cluster::Prime || (self.rt_boost && cluster == Cluster::Big)
            }
            RtScope::PrimeBig => matches!(cluster, Cluster::Prime | Cluster::Big),
        }
    }

    fn desired_nice(&self, cluster: Cluster, want_rt: bool) -> i32 {
        if !self.nice_enable || want_rt {
            return 0;
        }
        match cluster {
            Cluster::Big => -10,
            Cluster::Little => 10,
            _ => 0,
        }
    }

    fn set_ioprio(tid: i32, ioprio: i32) -> bool {
        unsafe {
            ffi::syscall(
                ffi::NR_IOPRIO_SET,
                ffi::IOPRIO_WHO_PROCESS as i64,
                tid as i64,
                ioprio as i64,
            ) == 0
        }
    }

    /// Apply policy + boost + nice + ioprio to one thread. Returns true if anything changed.
    pub fn apply(&self, tid: i32, cluster: Cluster, io_hint: IoHint) -> bool {
        if cluster == Cluster::Skip {
            return false;
        }
        let want_rt = self.wants_rt(cluster);
        let nice = self.desired_nice(cluster, want_rt);
        let idx = cluster_idx(cluster);
        let mut ok = false;

        if self.boost == BoostBackend::Uclamp {
            let mut attr = ffi::SchedAttr {
                size: std::mem::size_of::<ffi::SchedAttr>() as u32,
                sched_policy: ffi::SCHED_OTHER as u32,
                sched_flags: ffi::SCHED_FLAG_UTIL_CLAMP_MIN | ffi::SCHED_FLAG_UTIL_CLAMP_MAX,
                sched_nice: nice,
                sched_priority: 0,
                sched_runtime: 0,
                sched_deadline: 0,
                sched_period: 0,
                sched_util_min: self.effective_uclamp_min(idx),
                sched_util_max: self.uclamp_max[idx],
            };
            if want_rt {
                attr.sched_policy = ffi::SCHED_RR as u32;
                attr.sched_priority = self.rt_priority as u32;
                attr.sched_nice = 0;
                attr.sched_flags |= ffi::SCHED_FLAG_RESET_ON_FORK;
            }
            ok = Self::setattr(tid, &attr);
        }

        // Fallback for kernels without sched_setattr(), and the policy-only
        // path when the schedtune backend is selected.
        if !ok {
            let (policy, prio) = if want_rt {
                (ffi::SCHED_RR | ffi::SCHED_RESET_ON_FORK, self.rt_priority)
            } else {
                (ffi::SCHED_OTHER, 0)
            };
            let param = ffi::SchedParam { sched_priority: prio };
            ok = unsafe { ffi::sched_setscheduler(tid, policy, &param) == 0 };
            if !want_rt && nice != 0 {
                let nice_ok = unsafe { ffi::setpriority(ffi::PRIO_PROCESS, tid as u32, nice) == 0 };
                ok = ok || nice_ok;
            }
        }

        if self.boost == BoostBackend::Schedtune {
            ok = self.stune_apply(tid, cluster) || ok;
        }

        if self.ioprio_enable && io_hint != IoHint::None {
            let val = match io_hint {
                IoHint::High => ffi::ioprio_prio_value(ffi::IOPRIO_CLASS_BE, 1),
                IoHint::Idle => ffi::ioprio_prio_value(ffi::IOPRIO_CLASS_IDLE, 0),
                IoHint::None => unreachable!(),
            };
            if Self::set_ioprio(tid, val) {
                if let Ok(mut set) = self.touched_io.lock() {
                    set.insert(tid);
                }
                ok = true;
            }
        }

        if ok {
            if let Ok(mut set) = self.touched.lock() {
                set.insert(tid);
            }
        }
        ok
    }

    fn stune_apply(&self, tid: i32, cluster: Cluster) -> bool {
        let group = match cluster {
            Cluster::Prime => "top-app",
            Cluster::Big => "foreground",
            _ => "background",
        };
        let tasks = format!("{STUNE_ROOT}/{group}/tasks");
        if fs::write(&tasks, tid.to_string()).is_err() {
            return false;
        }
        if cluster == Cluster::Prime || cluster == Cluster::Big {
            let boost = format!("{STUNE_ROOT}/{group}/schedtune.boost");
            if let Ok(mut saved) = self.saved_stune.lock() {
                if !saved.iter().any(|(p, _)| p == &boost) {
                    if let Ok(orig) = fs::read_to_string(&boost) {
                        saved.push((boost.clone(), orig));
                    }
                }
            }
            let _ = write_value(&boost, &self.stune_boost[cluster_idx(cluster)].to_string());
        }
        true
    }

    /// Put one thread back to SCHED_OTHER with nice=0, no clamp, and default ioprio.
    pub fn release(&self, tid: i32) {
        let attr = ffi::SchedAttr {
            size: std::mem::size_of::<ffi::SchedAttr>() as u32,
            sched_policy: ffi::SCHED_OTHER as u32,
            sched_flags: ffi::SCHED_FLAG_UTIL_CLAMP_MIN | ffi::SCHED_FLAG_UTIL_CLAMP_MAX,
            sched_nice: 0,
            sched_priority: 0,
            sched_runtime: 0,
            sched_deadline: 0,
            sched_period: 0,
            sched_util_min: 0,
            sched_util_max: ffi::UCLAMP_MAX,
        };
        if !Self::setattr(tid, &attr) {
            let param = ffi::SchedParam { sched_priority: 0 };
            unsafe {
                ffi::sched_setscheduler(tid, ffi::SCHED_OTHER, &param);
                ffi::setpriority(ffi::PRIO_PROCESS, tid as u32, 0);
            }
        }
        let reset_io = self
            .touched_io
            .lock()
            .map(|mut set| set.remove(&tid))
            .unwrap_or(false);
        if reset_io {
            let _ = Self::set_ioprio(tid, ffi::ioprio_prio_value(ffi::IOPRIO_CLASS_BE, 4));
        }
        if let Ok(mut set) = self.touched.lock() {
            set.remove(&tid);
        }
    }

    /// Restore every touched thread and global schedtune.boost. Called on game exit & shutdown.
    pub fn restore_all(&self) {
        let tids: Vec<i32> = self
            .touched
            .lock()
            .map(|s| s.iter().copied().collect())
            .unwrap_or_default();
        let count = tids.len();
        for tid in tids {
            self.release(tid);
        }
        if let Ok(mut saved) = self.saved_stune.lock() {
            for (path, val) in saved.drain(..) {
                let _ = fs::write(&path, val);
            }
        }
        if count > 0 {
            logln!("astralopt: schedctl: {} thread(s) restored", count);
        }
    }
}

impl Drop for SchedCtl {
    fn drop(&mut self) {
        self.restore_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctl(scope: RtScope, enable: bool) -> SchedCtl {
        SchedCtl {
            rt_enable: enable,
            rt_scope: scope,
            rt_priority: 1,
            boost: BoostBackend::None,
            uclamp_supported: false,
            stune_supported: false,
            uclamp: [0; 4],
            uclamp_max: [384, ffi::UCLAMP_MAX, ffi::UCLAMP_MAX, ffi::UCLAMP_MAX],
            stune_boost: [0; 4],
            nice_enable: true,
            ioprio_enable: true,
            thermal_backoff: false,
            rt_boost: false,
            uclamp_scale_pct: 100,
            touched: Mutex::new(HashSet::new()),
            touched_io: Mutex::new(HashSet::new()),
            saved_stune: Mutex::new(Vec::new()),
        }
    }

    #[test]
    fn prime_scope_only_selects_prime() {
        let c = ctl(RtScope::Prime, true);
        assert!(c.wants_rt(Cluster::Prime));
        assert!(!c.wants_rt(Cluster::Big));
        assert!(!c.wants_rt(Cluster::Little));
        assert!(!c.wants_rt(Cluster::All));
    }

    #[test]
    fn prime_big_scope_and_disable() {
        let c = ctl(RtScope::PrimeBig, true);
        assert!(c.wants_rt(Cluster::Prime));
        assert!(c.wants_rt(Cluster::Big));
        assert!(!c.wants_rt(Cluster::All));

        let off = ctl(RtScope::PrimeBig, false);
        assert!(!off.wants_rt(Cluster::Prime));
    }

    #[test]
    fn skip_is_never_tuned() {
        let c = ctl(RtScope::Prime, true);
        assert!(!c.apply(-1, Cluster::Skip, IoHint::None));
    }

    #[test]
    fn desired_nice_rules() {
        let c = ctl(RtScope::Prime, true);
        assert_eq!(c.desired_nice(Cluster::Big, false), -10);
        assert_eq!(c.desired_nice(Cluster::Big, true), 0);
        assert_eq!(c.desired_nice(Cluster::Little, false), 10);
        assert_eq!(c.desired_nice(Cluster::All, false), 0);
    }

    #[test]
    fn thermal_backoff_disables_rt_and_halves_uclamp() {
        let mut c = ctl(RtScope::PrimeBig, true);
        c.uclamp[2] = 512;
        c.uclamp[1] = 256;
        c.set_thermal_backoff(true);
        assert!(!c.wants_rt(Cluster::Prime));
        assert!(!c.wants_rt(Cluster::Big));
        assert_eq!(c.effective_uclamp_min(2), 256);
        assert_eq!(c.effective_uclamp_min(1), 128);
    }

    #[test]
    fn frame_aware_rt_boost_extends_prime_to_big_unless_none_or_throttled() {
        let mut c = ctl(RtScope::Prime, true);
        assert!(!c.wants_rt(Cluster::Big));
        c.set_rt_boost(true);
        assert!(c.wants_rt(Cluster::Big));
        c.set_thermal_backoff(true);
        assert!(!c.wants_rt(Cluster::Big));

        let mut none = ctl(RtScope::None, true);
        none.set_rt_boost(true);
        assert!(!none.wants_rt(Cluster::Big));
    }
}
