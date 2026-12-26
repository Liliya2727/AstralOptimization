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
// lock.rs - single-instance lock (flock, auto-released on process death).

use crate::android_ffi as ffi;
use crate::logerr;
use std::fs;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::unix::io::AsRawFd;

pub const LOCK_PATH: &str = "/data/adb/.config/AstralOpt/astralopt.lock";

/// Holds the lock for as long as the returned File is alive.
pub fn acquire_lock() -> Option<fs::File> {
    let mut file = match OpenOptions::new().create(true).write(true).open(LOCK_PATH) {
        Ok(f) => f,
        Err(e) => {
            logerr!("astralopt: cannot open lock file {}: {}", LOCK_PATH, e);
            return None;
        }
    };

    if unsafe { ffi::flock(file.as_raw_fd(), ffi::LOCK_EX | ffi::LOCK_NB) } != 0 {
        return None;
    }

    let _ = file.set_len(0);
    let _ = writeln!(file, "{}", std::process::id());
    Some(file)
}

/// Reads the PID recorded in `LOCK_PATH`, if present and valid.
pub fn read_lock_pid() -> Option<i32> {
    fs::read_to_string(LOCK_PATH)
        .ok()?
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|&pid| pid > 0)
}

/// Returns true if another process currently holds the exclusive flock.
pub fn is_locked() -> bool {
    let Ok(file) = OpenOptions::new().read(true).open(LOCK_PATH) else {
        return false;
    };
    unsafe { ffi::flock(file.as_raw_fd(), ffi::LOCK_EX | ffi::LOCK_NB) != 0 }
}
