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
// policy.rs - runtime tunables for the AsoulOpt-compatible extensions.
//
// Config: /data/adb/.config/AstralOpt/tune.conf
// Every key is optional; missing/invalid keys fall back to the defaults below.
//
//   # RT scheduling (per-thread game scheduling only, no global sysctl writes)
//   rt=1
//   rt_scope=prime              # none | prime | prime_big
//   rt_priority=1               # 1..99
//
//   # WALT sysctls (auto-detected; silently skipped on non-WALT kernels)
//   walt=1
//
//   # schedtune-equivalent boost for schedutil/sugov/schedhorizon
//   boost=1
//   uclamp_prime_min=512        # 0..1024, 0 = no boost
//   uclamp_big_min=256
//   uclamp_all_min=0
//   stune_prime_boost=50        # only used when /dev/stune exists
//   stune_big_boost=20

use std::fs;
use std::time::SystemTime;

pub const CONFIG_PATH: &str = "/data/adb/.config/AstralOpt/tune.conf";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RtScope {
    None,
    Prime,
    PrimeBig,
}

#[derive(Debug, Clone)]
pub struct Policy {
    pub rt_enable: bool,
    pub rt_scope: RtScope,
    pub rt_priority: i32,
    pub walt_enable: bool,
    pub boost_enable: bool,
    pub uclamp_prime_min: u32,
    pub uclamp_big_min: u32,
    pub uclamp_all_min: u32,
    pub uclamp_little_max: u32,
    pub stune_prime_boost: u32,
    pub stune_big_boost: u32,
    pub nice_enable: bool,
    pub ioprio_enable: bool,
    pub dynamic_threads: bool,
    pub adaptive_uclamp: bool,
    pub bg_isolate: bool,
    pub thermal_limit_c: u32,
    pub bg_timeout_sec: u64,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            rt_enable: true,
            rt_scope: RtScope::Prime,
            rt_priority: 1,
            walt_enable: true,
            boost_enable: true,
            uclamp_prime_min: 512,
            uclamp_big_min: 256,
            uclamp_all_min: 0,
            uclamp_little_max: 384,
            stune_prime_boost: 50,
            stune_big_boost: 20,
            nice_enable: true,
            ioprio_enable: true,
            dynamic_threads: true,
            adaptive_uclamp: true,
            bg_isolate: true,
            thermal_limit_c: 43,
            bg_timeout_sec: 0,
        }
    }
}

impl Policy {
    pub fn load() -> Self {
        let Ok(text) = fs::read_to_string(CONFIG_PATH) else {
            return Self::default();
        };
        Self::parse_str(&text)
    }

    pub fn config_mtime() -> Option<SystemTime> {
        fs::metadata(CONFIG_PATH).ok()?.modified().ok()
    }

    fn parse_str(text: &str) -> Self {
        let mut p = Self::default();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let Some((k, v)) = line.split_once('=') else {
                continue;
            };
            let k = k.trim();
            let v = strip_inline_comment(v).trim().trim_matches('"');
            match k {
                "rt" => p.rt_enable = parse_bool(v, p.rt_enable),
                "rt_scope" => {
                    p.rt_scope = match v {
                        "none" | "off" => RtScope::None,
                        "prime_big" | "primebig" => RtScope::PrimeBig,
                        _ => RtScope::Prime,
                    }
                }
                "rt_priority" => {
                    if let Ok(n) = v.parse::<i32>() {
                        p.rt_priority = n.clamp(1, 99);
                    }
                }
                "walt" => p.walt_enable = parse_bool(v, p.walt_enable),
                "boost" => p.boost_enable = parse_bool(v, p.boost_enable),
                "uclamp_prime_min" => {
                    p.uclamp_prime_min = parse_uclamp(v, p.uclamp_prime_min)
                }
                "uclamp_big_min" => p.uclamp_big_min = parse_uclamp(v, p.uclamp_big_min),
                "uclamp_all_min" => p.uclamp_all_min = parse_uclamp(v, p.uclamp_all_min),
                "uclamp_little_max" => {
                    p.uclamp_little_max = parse_uclamp(v, p.uclamp_little_max)
                }
                "stune_prime_boost" => {
                    p.stune_prime_boost = parse_pct(v, p.stune_prime_boost)
                }
                "stune_big_boost" => p.stune_big_boost = parse_pct(v, p.stune_big_boost),
                "nice" => p.nice_enable = parse_bool(v, p.nice_enable),
                "ioprio" => p.ioprio_enable = parse_bool(v, p.ioprio_enable),
                "dynamic_threads" => p.dynamic_threads = parse_bool(v, p.dynamic_threads),
                "adaptive_uclamp" => p.adaptive_uclamp = parse_bool(v, p.adaptive_uclamp),
                "bg_isolate" => p.bg_isolate = parse_bool(v, p.bg_isolate),
                "thermal_limit_c" => {
                    if let Ok(n) = v.parse::<u32>() {
                        p.thermal_limit_c = if n == 0 { 0 } else { n.clamp(30, 70) };
                    }
                }
                "bg_timeout_sec" => {
                    if let Ok(n) = v.parse::<u64>() {
                        p.bg_timeout_sec = n;
                    }
                }
                _ => {}
            }
        }
        p
    }
}

fn strip_inline_comment(v: &str) -> &str {
    let mut in_quotes = false;
    for (idx, ch) in v.char_indices() {
        match ch {
            '"' => in_quotes = !in_quotes,
            '#' if !in_quotes => return &v[..idx],
            _ => {}
        }
    }
    v
}

fn parse_bool(v: &str, fallback: bool) -> bool {
    match v {
        "1" | "y" | "yes" | "on" | "true" => true,
        "0" | "n" | "no" | "off" | "false" => false,
        _ => fallback,
    }
}

fn parse_uclamp(v: &str, fallback: u32) -> u32 {
    v.parse::<u32>().map(|n| n.min(1024)).unwrap_or(fallback)
}

fn parse_pct(v: &str, fallback: u32) -> u32 {
    v.parse::<u32>().map(|n| n.min(100)).unwrap_or(fallback)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_safe() {
        let p = Policy::default();
        assert!(p.rt_enable);
        assert_eq!(p.rt_scope, RtScope::Prime);
        assert!((1..=99).contains(&p.rt_priority));
    }

    #[test]
    fn parse_helpers() {
        assert!(parse_bool("yes", false));
        assert!(!parse_bool("off", true));
        assert_eq!(parse_bool("???", true), true);
        assert_eq!(parse_uclamp("9999", 1), 1024);
        assert_eq!(parse_pct("200", 1), 100);
    }

    #[test]
    fn parse_inline_comments_and_quotes() {
        let cfg = "\
# full comment
rt=0                         # default: 1
rt_scope=\"prime_big\"       # default: prime
rt_priority=5                # default: 1 (1..99)
walt=off                     # default: 1
boost=true                   # default: 1
uclamp_prime_min=768         # default: 512
uclamp_big_min=128           # default: 256
uclamp_all_min=64            # default: 0
uclamp_little_max=256        # default: 384
stune_prime_boost=80         # default: 50
stune_big_boost=10           # default: 20
nice=0                       # default: 1
ioprio=off                   # default: 1
dynamic_threads=0            # default: 1
adaptive_uclamp=off          # default: 1
bg_isolate=false             # default: 1
thermal_limit_c=45           # default: 43
bg_timeout_sec=45            # default: 0
";
        let p = Policy::parse_str(cfg);
        assert!(!p.rt_enable);
        assert_eq!(p.rt_scope, RtScope::PrimeBig);
        assert_eq!(p.rt_priority, 5);
        assert!(!p.walt_enable);
        assert!(p.boost_enable);
        assert_eq!(p.uclamp_prime_min, 768);
        assert_eq!(p.uclamp_big_min, 128);
        assert_eq!(p.uclamp_all_min, 64);
        assert_eq!(p.uclamp_little_max, 256);
        assert_eq!(p.stune_prime_boost, 80);
        assert_eq!(p.stune_big_boost, 10);
        assert!(!p.nice_enable);
        assert!(!p.ioprio_enable);
        assert!(!p.dynamic_threads);
        assert!(!p.adaptive_uclamp);
        assert!(!p.bg_isolate);
        assert_eq!(p.thermal_limit_c, 45);
        assert_eq!(p.bg_timeout_sec, 45);
    }
}
