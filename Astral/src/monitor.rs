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
// monitor.rs - native Binder game monitor (replaces systemmonitor APK).
//
// Ported session/focus reliability mechanisms from AZenith sysdaemon while
// staying std-only (libbinder_ndk) with automatic game detection:
//   - Single-PID game session latch: bound to the foreground pid that started
//     the session; auxiliary/wrapper processes never extend it.
//   - `main_pids` + `demote_other_main_pids` + `MAIN_DEATH_GRACE` +
//     `stale_foreground`: handles multi-process games (e.g. wrapper +
//     `:UnityKillsMe`) without latching forever after the game exits.
//   - `confirms_focused` via `activity_task`: filters transient game
//     foreground callbacks that are not the focused root task.
//   - `focus_seq`: rejects stale focused-task poll replies captured before a
//     newer IProcessObserver event.
//   - Optional background session timeout (`bg_timeout_sec` in tune.conf).
//   - Screen-awake guard via `IPowerManager.isInteractive`, `PROC_TTL`
//     pruning, and bounded AMS reconnect retries on system_server death.
//
// The active game is kept in memory for main.rs and mirrored atomically to
// `/data/adb/.config/AstralOpt/gameinfo` on change for inspection/debugging.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, Sender};
use std::sync::{LazyLock, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

use crate::binder::{self, P};
use crate::codes::{codes, load_codes, set_codes};
use crate::game_detect::is_game_app;
use crate::gameinfo::{GameInfo, GAMEINFO_PATH};
use crate::{logerr, logln, logwarn};

const FOCUS_POLL_MS: u64 = 1500;
const PROC_SCAN_MIN_SEC: u64 = 5;
const MAX_UID_CACHE: usize = 512;
const MAIN_DEATH_GRACE: Duration = Duration::from_secs(2);
const PROC_TTL: Duration = Duration::from_secs(15 * 60);
const STALE_PRUNE_INTERVAL: Duration = Duration::from_secs(60);
const AMS_RECONNECT_MAX_TRIES: u32 = 60;

/// True for normal user-installed app UIDs (10000..20000 per Android user).
/// Excludes system UIDs (< 10000) and isolated/sandbox processes (>= 90000).
fn is_app_uid(uid: i32) -> bool {
    uid >= 0 && (10_000..20_000).contains(&(uid % 100_000))
}

fn pid_exists(pid: i32) -> bool {
    pid > 0 && Path::new(&format!("/proc/{pid}")).exists()
}

// ---------------- Shared Monitor State ----------------

struct TrackedState {
    focused: Option<(String, i32, i32)>,
    focus_seq: u64,
    active: Option<GameInfo>,
    session_away_since: Option<Instant>,
    bg_timeout: Option<Duration>,
    last_written: String,
    procs: HashMap<i32, (String, i32)>, // pid -> (pkg, uid)
    proc_seen: HashMap<i32, Instant>,
    main_pids: HashSet<i32>,
    pending_close: HashMap<String, Instant>,
}

impl TrackedState {
    fn new() -> Self {
        Self {
            focused: None,
            focus_seq: 0,
            active: None,
            session_away_since: None,
            bg_timeout: None,
            last_written: String::new(),
            procs: HashMap::new(),
            proc_seen: HashMap::new(),
            main_pids: HashSet::new(),
            pending_close: HashMap::new(),
        }
    }

    fn note_proc(&mut self, pid: i32, pkg: &str, uid: i32, now: Instant) {
        self.procs.insert(pid, (pkg.to_string(), uid));
        self.proc_seen.insert(pid, now);
    }

    fn demote_other_main_pids(&mut self, pkg: &str, keep_pid: i32) {
        let to_demote: Vec<i32> = self
            .main_pids
            .iter()
            .copied()
            .filter(|&pid| {
                pid != keep_pid && self.procs.get(&pid).is_some_and(|(p, _)| p == pkg)
            })
            .collect();
        for pid in to_demote {
            self.main_pids.remove(&pid);
        }
    }

    /// True when a foreground callback belongs to a lingering wrapper process
    /// that was already alive before the package's active UI process died.
    fn stale_foreground(&self, pkg: &str, pid: i32, now: Instant) -> bool {
        let Some(&closed_at) = self.pending_close.get(pkg) else {
            return false;
        };
        if now.duration_since(closed_at) >= MAIN_DEATH_GRACE {
            return false;
        }
        if self.main_pids.contains(&pid) || !self.procs.contains_key(&pid) {
            return false;
        }
        self.proc_seen
            .get(&pid)
            .is_some_and(|seen| *seen <= closed_at)
    }

    /// Updates focus + game session. Returns `Some(content)` when `gameinfo`
    /// should be synced.
    fn apply_focused(
        &mut self,
        pkg: &str,
        pid: i32,
        uid: i32,
        is_game: bool,
        expected_seq: Option<u64>,
        now: Instant,
    ) -> Option<String> {
        if expected_seq.is_some_and(|seq| seq != self.focus_seq) {
            return None;
        }
        if self.stale_foreground(pkg, pid, now) {
            return None;
        }

        let same_focus = self
            .focused
            .as_ref()
            .is_some_and(|(p, fpid, fuid)| p == pkg && *fpid == pid && *fuid == uid);
        if !same_focus {
            self.focused = Some((pkg.to_string(), pid, uid));
            self.focus_seq = self.focus_seq.wrapping_add(1);
        }

        self.note_proc(pid, pkg, uid, now);
        self.demote_other_main_pids(pkg, pid);
        self.main_pids.insert(pid);
        self.pending_close.remove(pkg);

        if is_game {
            self.session_away_since = None;
            let switched = self
                .active
                .as_ref()
                .is_none_or(|cur| cur.pkg != pkg || cur.pid != pid || cur.uid != uid);
            if switched {
                self.active = Some(GameInfo {
                    pkg: pkg.to_string(),
                    pid,
                    uid,
                });
                return Some(format!("{pkg} {pid} {uid}\n"));
            }
        } else if let Some(ref cur) = self.active {
            if cur.pkg != pkg && self.session_away_since.is_none() {
                self.session_away_since = Some(now);
            }
        }
        None
    }

    fn on_proc_started(&mut self, pid: i32, uid: i32, pkg: &str, is_main: bool, now: Instant) {
        self.note_proc(pid, pkg, uid, now);
        if is_main {
            self.main_pids.insert(pid);
            self.pending_close.remove(pkg);
        }
    }

    /// Handles process death. Returns `Some("")` if the active game session
    /// ended and `gameinfo` should be cleared.
    fn on_proc_died(&mut self, pid: i32, now: Instant) -> Option<String> {
        let removed = self.procs.remove(&pid);
        self.proc_seen.remove(&pid);
        let was_main = self.main_pids.remove(&pid);

        if let Some((ref pkg, _)) = removed {
            if was_main {
                let any_other_main = self
                    .main_pids
                    .iter()
                    .any(|mp| self.procs.get(mp).is_some_and(|(p, _)| p == pkg));
                if !any_other_main {
                    self.pending_close.insert(pkg.clone(), now);
                }
            }
        }

        if self.focused.as_ref().is_some_and(|(_, fpid, _)| *fpid == pid) {
            self.focused = None;
            self.focus_seq = self.focus_seq.wrapping_add(1);
        }

        if self.active.as_ref().is_some_and(|a| a.pid == pid) {
            self.active = None;
            self.session_away_since = None;
            return Some(String::new());
        }
        None
    }

    fn check_session_timeout(&mut self, now: Instant) -> bool {
        let Some(limit) = self.bg_timeout else {
            return false;
        };
        let expired = self.active.is_some()
            && self
                .session_away_since
                .is_some_and(|t| now.duration_since(t) >= limit);
        if expired {
            self.active = None;
            self.session_away_since = None;
        }
        expired
    }

    fn cleanup_stale(&mut self, now: Instant, pid_alive: impl Fn(i32) -> bool) {
        self.pending_close
            .retain(|_, closed_at| now.duration_since(*closed_at) < MAIN_DEATH_GRACE);

        let focused_pid = self.focused.as_ref().map(|(_, pid, _)| *pid).unwrap_or(0);
        let session_pid = self.active.as_ref().map(|a| a.pid).unwrap_or(0);
        let candidates: Vec<i32> = self
            .proc_seen
            .iter()
            .filter(|&(&pid, &seen)| {
                pid != focused_pid
                    && pid != session_pid
                    && now.duration_since(seen) > PROC_TTL
            })
            .map(|(&pid, _)| pid)
            .collect();

        for pid in candidates {
            if pid_alive(pid) {
                self.proc_seen.insert(pid, now);
            } else {
                self.procs.remove(&pid);
                self.main_pids.remove(&pid);
                self.proc_seen.remove(&pid);
            }
        }
    }

    fn known_packages(&self) -> Vec<String> {
        let mut v: Vec<String> = self.procs.values().map(|(p, _)| p.clone()).collect();
        v.sort();
        v.dedup();
        v
    }

    /// Prefers the package's `main_pids` entry when multiple processes exist.
    fn proc_of_pkg(&self, pkg: &str) -> Option<(i32, i32)> {
        self.procs
            .iter()
            .find(|(pid, (p, _))| p == pkg && self.main_pids.contains(pid))
            .or_else(|| self.procs.iter().find(|(_, (p, _))| p == pkg))
            .map(|(&pid, (_, uid))| (pid, *uid))
    }
}

static STATE: LazyLock<Mutex<TrackedState>> = LazyLock::new(|| Mutex::new(TrackedState::new()));
static PM_BINDER: AtomicUsize = AtomicUsize::new(0);
static TASK_BINDER: AtomicUsize = AtomicUsize::new(0);
static POWER_BINDER: AtomicUsize = AtomicUsize::new(0);
static UID_CACHE: LazyLock<Mutex<HashMap<i32, String>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));
static AM_DIED: AtomicBool = AtomicBool::new(false);
static RECONNECTING: AtomicBool = AtomicBool::new(false);

enum Event {
    Foreground { pid: i32, uid: i32 },
    Started { pid: i32, uid: i32, pkg: String, main: bool },
    Died { pid: i32 },
}

static TX: OnceLock<Sender<Event>> = OnceLock::new();

fn send_event(ev: Event) {
    if let Some(tx) = TX.get() {
        let _ = tx.send(ev);
    }
}

/// Returns the currently tracked game (if still alive and not timed out).
/// Clears state and `gameinfo` if the session pid has exited or expired.
pub fn active_game() -> Option<GameInfo> {
    let now = Instant::now();
    let tracked = {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if g.check_session_timeout(now) {
            logln!("astralopt: game session timed out in background, clearing gameinfo");
            sync_gameinfo_locked(&mut g, "");
            return None;
        }
        g.active.clone()
    }?;

    if !pid_exists(tracked.pid) {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(clear) = g.on_proc_died(tracked.pid, now) {
            sync_gameinfo_locked(&mut g, &clear);
        }
        return None;
    }
    Some(tracked)
}

fn on_foreground_app(
    pkg: &str,
    pid: i32,
    uid: i32,
    expected_seq: Option<u64>,
    confirm_transient: bool,
) {
    let is_game = is_game_app(pkg);
    if is_game && confirm_transient {
        if let Some(false) = confirms_focused(pkg) {
            logln!(
                "astralopt: ignoring transient game foreground [{pkg}] pid={pid} (not focused root task)"
            );
            return;
        }
    }

    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(content) = g.apply_focused(pkg, pid, uid, is_game, expected_seq, Instant::now()) {
        sync_gameinfo_locked(&mut g, &content);
    }
}

fn sync_gameinfo_locked(state: &mut TrackedState, content: &str) {
    if state.last_written == content {
        return;
    }
    let tmp = format!("{GAMEINFO_PATH}.tmp");
    if fs::write(&tmp, content).is_ok() && fs::rename(&tmp, GAMEINFO_PATH).is_ok() {
        state.last_written = content.to_string();
    } else if fs::write(GAMEINFO_PATH, content).is_ok() {
        state.last_written = content.to_string();
    }
}

// ---------------- /proc helpers ----------------

fn base_pkg(name: &str) -> Option<String> {
    let name = name.trim();
    if name.is_empty() || name.contains('/') {
        return None;
    }
    let base = name.split(':').next().unwrap_or(name);
    if !base.contains('.') || base.starts_with('.') || base.ends_with("_zygote") {
        return None;
    }
    Some(base.to_string())
}

fn process_name(pid: i32) -> Option<String> {
    let raw = fs::read(format!("/proc/{pid}/cmdline")).ok()?;
    let first = raw.split(|&b| b == 0).next()?;
    if first.is_empty() {
        return None;
    }
    Some(String::from_utf8_lossy(first).into_owned())
}

fn is_main_process(pid: i32, pkg: &str) -> bool {
    process_name(pid).is_some_and(|name| name.trim() == pkg)
}

fn pkg_of_pid_proc(pid: i32) -> Option<String> {
    base_pkg(&process_name(pid)?)
}

fn adj_of(pid: i32) -> i32 {
    fs::read_to_string(format!("/proc/{pid}/oom_score_adj"))
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(999)
}

struct AppProc {
    pid: i32,
    pkg: String,
    uid: i32,
    adj: i32,
    main: bool,
}

fn scan_running_apps() -> Vec<AppProc> {
    let mut out = Vec::new();
    let Ok(rd) = fs::read_dir("/proc") else {
        return out;
    };
    for e in rd.flatten() {
        let Ok(pid) = e.file_name().to_string_lossy().parse::<i32>() else {
            continue;
        };
        let Ok(md) = e.metadata() else { continue };
        let uid = md.uid() as i32;
        if !is_app_uid(uid) {
            continue;
        }
        let Some(name) = process_name(pid) else {
            continue;
        };
        let Some(pkg) = base_pkg(&name) else {
            continue;
        };
        let main = name.trim() == pkg;
        out.push(AppProc {
            pid,
            pkg,
            uid,
            adj: adj_of(pid),
            main,
        });
    }
    out
}

fn seed_from_proc() {
    let now = Instant::now();
    let apps = scan_running_apps();
    let mut top: Option<(String, i32, i32)> = None;
    {
        let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
        for a in &apps {
            g.on_proc_started(a.pid, a.uid, &a.pkg, a.main, now);
            if a.adj == 0 && top.is_none() {
                top = Some((a.pkg.clone(), a.pid, a.uid));
            }
        }
    }
    if let Some((pkg, pid, uid)) = top {
        on_foreground_app(&pkg, pid, uid, None, false);
    }
}

// ---------------- Binder helpers (PM / ActivityTask / Power) ----------------

fn pkg_of_uid(uid: i32) -> Option<String> {
    if let Some(p) = UID_CACHE.lock().unwrap_or_else(|e| e.into_inner()).get(&uid) {
        return Some(p.clone());
    }
    let pm = PM_BINDER.load(Ordering::Acquire) as P;
    let code = codes()?.pm_name_for_uid;
    if pm.is_null() || code == 0 {
        return None;
    }
    let n = binder::ndk()?;
    let o = binder::call(pm, code, |i| unsafe {
        (n.AParcel_writeInt32)(i, uid);
    })?;
    let mut buf: Vec<u8> = Vec::new();
    let r = unsafe { (n.AParcel_readString)(o, &mut buf as *mut Vec<u8> as P, binder::str_alloc) };
    unsafe { (n.AParcel_delete)(o) };
    if r != 0 {
        return None;
    }
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    let name = String::from_utf8_lossy(&buf[..end]).into_owned();
    let pkg = base_pkg(&name)?;
    let mut g = UID_CACHE.lock().unwrap_or_else(|e| e.into_inner());
    if g.len() >= MAX_UID_CACHE {
        g.clear();
    }
    g.insert(uid, pkg.clone());
    Some(pkg)
}

fn focused_task_bytes() -> Option<Vec<u8>> {
    let c = codes()?;
    if c.focused_task == 0 {
        return None;
    }
    let task_binder = TASK_BINDER.load(Ordering::Acquire) as P;
    if task_binder.is_null() {
        return None;
    }
    let n = binder::ndk()?;
    let o = binder::call(task_binder, c.focused_task, |_| {})?;
    let bytes = binder::parcel_words(o);
    unsafe { (n.AParcel_delete)(o) };
    bytes
}

/// Checks whether `pkg` is currently the focused root task reported by
/// `activity_task`. Returns `None` when unavailable so callers fall back to
/// trusting `IProcessObserver`.
fn confirms_focused(pkg: &str) -> Option<bool> {
    let bytes = focused_task_bytes()?;
    if bytes.len() < 8 {
        return None;
    }
    let candidates = binder::packages_in(&bytes);
    if candidates.is_empty() {
        return None;
    }
    let mut known = STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .known_packages();
    if !known.iter().any(|k| k == pkg) {
        known.push(pkg.to_string());
    }
    let top = candidates.iter().find(|c| known.iter().any(|k| k == *c))?;
    Some(top == pkg)
}

/// Queries `IPowerManager.isInteractive`. Defaults to `true` when unavailable.
fn is_screen_awake() -> bool {
    let Some(c) = codes() else { return true };
    if c.power_interactive == 0 {
        return true;
    }
    let pwr = POWER_BINDER.load(Ordering::Acquire) as P;
    if pwr.is_null() {
        return true;
    }
    let Some(n) = binder::ndk() else { return true };
    let Some(o) = binder::call(pwr, c.power_interactive, |_| {}) else {
        return true;
    };
    let mut awake = true;
    let r = unsafe { (n.AParcel_readBool)(o, &mut awake) };
    unsafe { (n.AParcel_delete)(o) };
    if r == 0 { awake } else { true }
}

fn refresh_system_binders() {
    let pm = binder::service(c"package", c"android.content.pm.IPackageManager");
    if !pm.is_null() {
        PM_BINDER.store(pm as usize, Ordering::Release);
    }
    let task = binder::service(c"activity_task", c"android.app.IActivityTaskManager");
    if !task.is_null() {
        TASK_BINDER.store(task as usize, Ordering::Release);
    }
    let pwr = binder::service(c"power", c"android.os.IPowerManager");
    if !pwr.is_null() {
        POWER_BINDER.store(pwr as usize, Ordering::Release);
    }
}

// ---------------- IProcessObserver callbacks ----------------

fn parcel_string(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

unsafe extern "C" fn on_observer(_b: P, code: u32, inp: P, _o: P) -> i32 {
    let (Some(n), Some(c)) = (binder::ndk(), codes()) else {
        return 0;
    };
    let (mut pid, mut uid) = (-1i32, -1i32);
    unsafe {
        if code == c.fg_activities {
            let mut fg = false;
            (n.AParcel_readInt32)(inp, &mut pid);
            (n.AParcel_readInt32)(inp, &mut uid);
            (n.AParcel_readBool)(inp, &mut fg);
            if fg {
                send_event(Event::Foreground { pid, uid });
            }
            return 0;
        }
        if c.proc_started != 0 && code == c.proc_started {
            let mut proc_uid = -1i32;
            let mut pkg_uid = -1i32;
            let mut pkg_buf: Vec<u8> = Vec::new();
            let mut proc_buf: Vec<u8> = Vec::new();
            (n.AParcel_readInt32)(inp, &mut pid);
            (n.AParcel_readInt32)(inp, &mut proc_uid);
            (n.AParcel_readInt32)(inp, &mut pkg_uid);
            (n.AParcel_readString)(inp, &mut pkg_buf as *mut Vec<u8> as P, binder::str_alloc);
            (n.AParcel_readString)(inp, &mut proc_buf as *mut Vec<u8> as P, binder::str_alloc);
            let proc_name = parcel_string(&proc_buf);
            let trimmed_proc = proc_name.trim();
            let pkg = base_pkg(&parcel_string(&pkg_buf))
                .or_else(|| base_pkg(trimmed_proc))
                .unwrap_or_default();
            let main = !pkg.is_empty() && trimmed_proc == pkg;
            let real_uid = if is_app_uid(pkg_uid) { pkg_uid } else { proc_uid };
            send_event(Event::Started {
                pid,
                uid: real_uid,
                pkg,
                main,
            });
            return 0;
        }
        if code == c.proc_died {
            (n.AParcel_readInt32)(inp, &mut pid);
            (n.AParcel_readInt32)(inp, &mut uid);
            send_event(Event::Died { pid });
            return 0;
        }
    }
    0
}

unsafe extern "C" fn on_am_died(_cookie: P) {
    logwarn!("astralopt: ActivityManager binder died (system_server restart), will re-register");
    AM_DIED.store(true, Ordering::SeqCst);
    spawn_ams_reconnect();
}

fn spawn_ams_reconnect() {
    if RECONNECTING
        .compare_exchange(false, true, Ordering::SeqCst, Ordering::SeqCst)
        .is_err()
    {
        return;
    }
    thread::spawn(|| {
        for attempt in 1..=AMS_RECONNECT_MAX_TRIES {
            thread::sleep(Duration::from_secs(1));
            refresh_system_binders();
            if register_process_observer() {
                AM_DIED.store(false, Ordering::SeqCst);
                logln!("astralopt: re-registered IProcessObserver after {attempt}s");
                break;
            }
        }
        RECONNECTING.store(false, Ordering::SeqCst);
    });
}

fn start_event_worker() {
    let (tx, rx) = mpsc::channel::<Event>();
    if TX.set(tx).is_err() {
        return;
    }
    thread::spawn(move || {
        while let Ok(ev) = rx.recv() {
            let now = Instant::now();
            match ev {
                Event::Foreground { pid, uid } => {
                    if !is_app_uid(uid) {
                        continue;
                    }
                    let cached = {
                        let g = STATE.lock().unwrap_or_else(|e| e.into_inner());
                        g.procs.get(&pid).map(|(p, _)| p.clone())
                    };
                    let pkg = cached
                        .clone()
                        .or_else(|| pkg_of_pid_proc(pid))
                        .or_else(|| pkg_of_uid(uid));
                    if let Some(pkg) = pkg {
                        if cached.is_none() {
                            let main = is_main_process(pid, &pkg);
                            let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
                            g.on_proc_started(pid, uid, &pkg, main, now);
                        }
                        on_foreground_app(&pkg, pid, uid, None, true);
                    }
                }
                Event::Started {
                    pid,
                    uid,
                    pkg,
                    main,
                } => {
                    if !is_app_uid(uid) {
                        continue;
                    }
                    let pkg = if pkg.is_empty() {
                        match pkg_of_pid_proc(pid).or_else(|| pkg_of_uid(uid)) {
                            Some(p) => p,
                            None => continue,
                        }
                    } else {
                        pkg
                    };
                    let main = main || is_main_process(pid, &pkg);
                    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
                    g.on_proc_started(pid, uid, &pkg, main, now);
                }
                Event::Died { pid } => {
                    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
                    if let Some(clear) = g.on_proc_died(pid, now) {
                        sync_gameinfo_locked(&mut g, &clear);
                    }
                }
            }
        }
    });
}

fn register_process_observer() -> bool {
    let (Some(n), Some(c)) = (binder::ndk(), codes()) else {
        return false;
    };
    if c.reg_observer == 0 || c.fg_activities == 0 || c.proc_died == 0 {
        return false;
    }
    let am = binder::service(c"activity", c"android.app.IActivityManager");
    if am.is_null() {
        return false;
    }
    let Some(obs_cls) = binder::define_class(c"android.app.IProcessObserver", on_observer) else {
        return false;
    };
    let obs = unsafe { (n.AIBinder_new)(obs_cls, null_mut()) };
    if obs.is_null() {
        return false;
    }
    let death = unsafe { (n.AIBinder_DeathRecipient_new)(on_am_died) };
    if !death.is_null() {
        unsafe { (n.AIBinder_linkToDeath)(am, death, null_mut()) };
    }
    let ok = binder::call(am, c.reg_observer, |i| unsafe {
        (n.AParcel_writeStrongBinder)(i, obs);
    })
    .map(|o| unsafe {
        (n.AParcel_delete)(o);
    })
    .is_some();

    if ok {
        logln!("astralopt: registered native IProcessObserver with ActivityManager");
    } else {
        logwarn!("astralopt: failed to register IProcessObserver");
    }
    ok
}

// ---------------- Focused-task poll (correction + fallback) ----------------

fn start_focused_poller() {
    let Some(c) = codes() else { return };
    if c.focused_task == 0 {
        return;
    }

    thread::spawn(move || {
        let mut last_scan: Option<Instant> = None;
        let mut last_prune = Instant::now();

        loop {
            thread::sleep(Duration::from_millis(FOCUS_POLL_MS));
            let now = Instant::now();

            if AM_DIED.load(Ordering::SeqCst) {
                spawn_ams_reconnect();
            }

            {
                let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
                if g.check_session_timeout(now) {
                    logln!("astralopt: game session timed out in background, clearing gameinfo");
                    sync_gameinfo_locked(&mut g, "");
                }
                if now.duration_since(last_prune) >= STALE_PRUNE_INTERVAL {
                    last_prune = now;
                    g.cleanup_stale(now, pid_exists);
                }
            }

            // Skip focused-task polling when screen is off: behind keyguard the
            // focused task can be the launcher, and polling wastes wakeups.
            if !is_screen_awake() {
                continue;
            }

            let seq = STATE.lock().unwrap_or_else(|e| e.into_inner()).focus_seq;
            let Some(bytes) = focused_task_bytes() else {
                continue;
            };
            if bytes.len() < 8 {
                continue;
            }

            let candidates = binder::packages_in(&bytes);
            if candidates.is_empty() {
                continue;
            }

            let mut found: Option<(String, i32, i32)> = {
                let g = STATE.lock().unwrap_or_else(|e| e.into_inner());
                let known = g.known_packages();
                let first_known = candidates.iter().find(|cand| known.iter().any(|k| k == *cand));
                let top_unknown = candidates
                    .first()
                    .is_some_and(|top| first_known != Some(top));
                if !top_unknown {
                    first_known
                        .and_then(|pkg| g.proc_of_pkg(pkg).map(|(pid, uid)| (pkg.clone(), pid, uid)))
                } else {
                    None
                }
            };

            if found.is_none() {
                if last_scan.is_none_or(|t| now.duration_since(t) >= Duration::from_secs(PROC_SCAN_MIN_SEC)) {
                    last_scan = Some(now);
                    let apps = scan_running_apps();
                    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
                    for a in &apps {
                        g.on_proc_started(a.pid, a.uid, &a.pkg, a.main, now);
                    }
                    found = candidates.iter().find_map(|cand| {
                        apps.iter()
                            .find(|a| a.pkg == *cand && a.main)
                            .or_else(|| apps.iter().find(|a| a.pkg == *cand))
                            .map(|a| (a.pkg.clone(), a.pid, a.uid))
                    });
                }
            }

            if let Some((pkg, pid, uid)) = found {
                on_foreground_app(&pkg, pid, uid, Some(seq), false);
            }
        }
    });
}

// ---------------- Public entrypoint ----------------

/// Updates the background session timeout (called on `tune.conf` hot-reload).
pub fn set_bg_timeout(bg_timeout_sec: u64) {
    let mut g = STATE.lock().unwrap_or_else(|e| e.into_inner());
    g.bg_timeout = (bg_timeout_sec > 0).then(|| Duration::from_secs(bg_timeout_sec));
}

/// Starts the native Binder game monitor inside AstralOpt.
/// Returns `true` if binder monitoring is active.
pub fn start(config_dir: &str, bg_timeout_sec: u64) -> bool {
    set_bg_timeout(bg_timeout_sec);

    let Some(n) = binder::ndk() else {
        logerr!("astralopt: native monitor disabled (libbinder_ndk unavailable)");
        return false;
    };

    let Some(c) = load_codes(config_dir) else {
        logerr!("astralopt: native monitor disabled (transaction codes unavailable)");
        return false;
    };
    set_codes(c);

    // Start libbinder_ndk thread pool in background so observer callbacks execute
    // concurrently while main() runs the thread-tuning loop.
    unsafe { (n.ABinderProcess_startThreadPool)() };

    let pm = binder::service_try(c"package", c"android.content.pm.IPackageManager", 20);
    if !pm.is_null() {
        PM_BINDER.store(pm as usize, Ordering::Release);
    }
    let task = binder::service(c"activity_task", c"android.app.IActivityTaskManager");
    if !task.is_null() {
        TASK_BINDER.store(task as usize, Ordering::Release);
    }
    let pwr = binder::service(c"power", c"android.os.IPowerManager");
    if !pwr.is_null() {
        POWER_BINDER.store(pwr as usize, Ordering::Release);
    }

    start_event_worker();
    let observer_ok = register_process_observer();
    seed_from_proc();
    start_focused_poller();

    let focus_ok = codes().is_some_and(|c| c.focused_task != 0);
    if !observer_ok && !focus_ok {
        logerr!("astralopt: neither IProcessObserver nor focused-task poll is available");
        return false;
    }

    logln!(
        "astralopt: native game monitor started (observer={}, focus_poll={}, bg_timeout={}s)",
        observer_ok,
        focus_ok,
        bg_timeout_sec
    );
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn app_uid_filters_system_and_isolated() {
        assert!(!is_app_uid(-1));
        assert!(!is_app_uid(1000)); // system
        assert!(is_app_uid(10123)); // user 0 app
        assert!(is_app_uid(110123)); // work profile user 1 app
        assert!(!is_app_uid(99001)); // isolated process
        assert!(!is_app_uid(199001)); // work profile isolated
    }

    #[test]
    fn multiprocess_game_demotes_wrapper_and_blocks_stale_revive() {
        let mut s = TrackedState::new();
        let t0 = Instant::now();
        // Wrapper launches first, then real game process (:UnityKillsMe) takes foreground.
        s.apply_focused("com.ml.game", 100, 10200, true, None, t0);
        let t1 = t0 + Duration::from_millis(200);
        s.apply_focused("com.ml.game", 101, 10200, true, None, t1);
        assert_eq!(s.active.as_ref().map(|a| a.pid), Some(101));
        assert!(!s.main_pids.contains(&100));
        assert!(s.main_pids.contains(&101));

        // Game process exits while wrapper (pid 100) still lingers.
        let t2 = t1 + Duration::from_millis(500);
        let cleared = s.on_proc_died(101, t2);
        assert_eq!(cleared.as_deref(), Some(""));
        assert!(s.active.is_none());

        // Late foreground callback for wrapper (pid 100) within MAIN_DEATH_GRACE must be ignored.
        let t3 = t2 + Duration::from_millis(300);
        assert!(s.apply_focused("com.ml.game", 100, 10200, true, None, t3).is_none());
        assert!(s.active.is_none());
    }

    #[test]
    fn focus_seq_rejects_stale_poll() {
        let mut s = TrackedState::new();
        let t0 = Instant::now();
        let seq_before = s.focus_seq;
        // Newer observer callback arrives first.
        s.apply_focused("com.game.a", 200, 10201, true, None, t0);
        assert_ne!(s.focus_seq, seq_before);
        // Delayed poll with old seq is ignored.
        let res = s.apply_focused("com.launcher", 50, 10050, false, Some(seq_before), t0);
        assert!(res.is_none());
        assert_eq!(s.focused.as_ref().map(|(p, _, _)| p.as_str()), Some("com.game.a"));
        assert!(s.session_away_since.is_none());
    }

    #[test]
    fn bg_session_timeout_drops_after_limit() {
        let mut s = TrackedState::new();
        s.bg_timeout = Some(Duration::from_secs(30));
        let t0 = Instant::now();
        s.apply_focused("com.game.a", 300, 10202, true, None, t0);
        assert!(s.active.is_some());

        // User switches to non-game app.
        let t1 = t0 + Duration::from_secs(5);
        s.apply_focused("com.chat.app", 301, 10203, false, None, t1);
        assert!(!s.check_session_timeout(t1 + Duration::from_secs(29)));
        assert!(s.active.is_some());

        assert!(s.check_session_timeout(t1 + Duration::from_secs(30)));
        assert!(s.active.is_none());
    }

    #[test]
    fn cleanup_stale_protects_session_and_live_pids() {
        let mut s = TrackedState::new();
        let t0 = Instant::now();
        s.apply_focused("com.game.a", 400, 10204, true, None, t0);
        s.on_proc_started(401, 10205, "com.dead.app", true, t0);
        s.on_proc_started(402, 10206, "com.alive.app", true, t0);

        let later = t0 + PROC_TTL + Duration::from_secs(1);
        s.cleanup_stale(later, |pid| pid == 402);

        assert!(s.procs.contains_key(&400)); // session pid protected
        assert!(!s.procs.contains_key(&401)); // dead pid pruned
        assert!(s.procs.contains_key(&402)); // live pid kept
    }
}
