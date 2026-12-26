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
// thermal.rs - battery temperature monitor with hysteresis for thermal backoff.

use crate::logln;
use std::fs;
use std::time::{Duration, Instant};

const BATTERY_TEMP_PATH: &str = "/sys/class/power_supply/battery/temp";
const POLL_INTERVAL: Duration = Duration::from_secs(5);
const HYSTERESIS_DECI_C: i32 = 20; // 2.0 C

pub struct ThermalGuard {
    limit_deci_c: i32,
    throttled: bool,
    last_poll: Option<Instant>,
}

impl ThermalGuard {
    pub fn new(limit_c: u32) -> Self {
        Self {
            limit_deci_c: (limit_c as i32).saturating_mul(10),
            throttled: false,
            last_poll: None,
        }
    }

    pub fn update_limit(&mut self, limit_c: u32) {
        self.limit_deci_c = (limit_c as i32).saturating_mul(10);
        if self.limit_deci_c <= 0 {
            self.throttled = false;
        }
    }

    #[cfg(test)]
    pub fn is_throttled(&self) -> bool {
        self.throttled
    }

    pub fn reset(&mut self) {
        self.throttled = false;
        self.last_poll = None;
    }

    /// Polls battery temperature at most every `POLL_INTERVAL`.
    /// Returns `Some(new_state)` when the backoff state transitions.
    pub fn poll(&mut self) -> Option<bool> {
        if self.limit_deci_c <= 0 {
            if self.throttled {
                self.throttled = false;
                return Some(false);
            }
            return None;
        }
        let now = Instant::now();
        if self
            .last_poll
            .is_some_and(|t| now.duration_since(t) < POLL_INTERVAL)
        {
            return None;
        }
        self.last_poll = Some(now);
        let temp = read_battery_deci_c()?;
        let changed = self.apply_sample(temp);
        if let Some(active) = changed {
            logln!(
                "astralopt: thermal backoff {} (battery={}.{}C, limit={}C)",
                if active { "ON" } else { "OFF" },
                temp / 10,
                (temp % 10).abs(),
                self.limit_deci_c / 10
            );
        }
        changed
    }

    fn apply_sample(&mut self, temp_deci_c: i32) -> Option<bool> {
        if self.limit_deci_c <= 0 {
            return None;
        }
        if !self.throttled && temp_deci_c >= self.limit_deci_c {
            self.throttled = true;
            return Some(true);
        }
        if self.throttled && temp_deci_c <= self.limit_deci_c - HYSTERESIS_DECI_C {
            self.throttled = false;
            return Some(false);
        }
        None
    }
}

/// Reads battery temperature in tenths of a degree Celsius (e.g. 425 = 42.5 C).
fn read_battery_deci_c() -> Option<i32> {
    let raw = fs::read_to_string(BATTERY_TEMP_PATH).ok()?;
    let v = raw.trim().parse::<i32>().ok()?;
    // Sanity bounds: 0.0 C .. 100.0 C (some kernels report milli-C; normalize).
    if (0..=1_000).contains(&v) {
        Some(v)
    } else if (1_000..=100_000).contains(&v) {
        Some(v / 100)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hysteresis_prevents_oscillation() {
        let mut g = ThermalGuard::new(43);
        assert_eq!(g.apply_sample(420), None);
        assert!(!g.is_throttled());

        // Crosses 43.0 C -> enters backoff.
        assert_eq!(g.apply_sample(430), Some(true));
        assert!(g.is_throttled());

        // Drops to 42.0 C -> still inside 2 C hysteresis band.
        assert_eq!(g.apply_sample(420), None);
        assert!(g.is_throttled());

        // Drops to 41.0 C -> exits backoff.
        assert_eq!(g.apply_sample(410), Some(false));
        assert!(!g.is_throttled());
    }

    #[test]
    fn zero_limit_disables_guard() {
        let mut g = ThermalGuard::new(0);
        assert_eq!(g.apply_sample(500), None);
        assert!(!g.is_throttled());
    }
}
