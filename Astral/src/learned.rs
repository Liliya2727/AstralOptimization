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
// learned.rs - lightweight per-game learned profile store.
//
// Persists per-package learned target FPS, EWMA sweet-spot uclamp scale, and
// dynamically promoted thread `comm` names to:
//   /data/adb/.config/AstralOpt/learned.conf
// Format (one game per line, tab-separated):
//   <pkg>\t<target_fps>\t<uclamp_scale>\t<comm1|comm2|...>

use crate::logln;
use std::collections::BTreeMap;
use std::fs;

pub const LEARNED_PATH: &str = "/data/adb/.config/AstralOpt/learned.conf";
const MAX_GAMES: usize = 64;
const MAX_COMMS_PER_GAME: usize = 6;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GameProfile {
    pub target_fps: u32,
    pub uclamp_scale: u32,
    pub big_comms: Vec<String>,
}

pub struct LearnedStore {
    games: BTreeMap<String, GameProfile>,
}

impl LearnedStore {
    pub fn load() -> Self {
        let Ok(text) = fs::read_to_string(LEARNED_PATH) else {
            return Self {
                games: BTreeMap::new(),
            };
        };
        Self::parse_str(&text)
    }

    fn parse_str(text: &str) -> Self {
        let mut games = BTreeMap::new();
        for raw in text.lines() {
            let line = raw.trim();
            if line.is_empty() || line.starts_with('#') {
                continue;
            }
            let mut parts = line.split('\t');
            let Some(pkg) = parts.next().filter(|s| !s.is_empty()) else {
                continue;
            };
            let Ok(target_fps) = parts.next().unwrap_or("").parse::<u32>() else {
                continue;
            };
            let Ok(uclamp_scale) = parts.next().unwrap_or("").parse::<u32>() else {
                continue;
            };
            let comms_str = parts.next().unwrap_or("");
            let big_comms: Vec<String> = comms_str
                .split('|')
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .take(MAX_COMMS_PER_GAME)
                .map(ToString::to_string)
                .collect();

            if games.len() < MAX_GAMES {
                games.insert(
                    pkg.to_string(),
                    GameProfile {
                        target_fps: target_fps.clamp(30, 144),
                        uclamp_scale: uclamp_scale.clamp(35, 125),
                        big_comms,
                    },
                );
            }
        }
        Self { games }
    }

    fn serialize(&self) -> String {
        let mut out = String::from("# AstralOpt per-game learned profiles (auto-generated)\n");
        for (pkg, p) in &self.games {
            out.push_str(pkg);
            out.push('\t');
            out.push_str(&p.target_fps.to_string());
            out.push('\t');
            out.push_str(&p.uclamp_scale.to_string());
            out.push('\t');
            out.push_str(&p.big_comms.join("|"));
            out.push('\n');
        }
        out
    }

    pub fn get(&self, pkg: &str) -> Option<&GameProfile> {
        self.games.get(pkg)
    }

    pub fn update_and_save(
        &mut self,
        pkg: &str,
        fps_summary: Option<(u32, u32)>,
        new_comms: &[String],
    ) {
        if pkg.is_empty() || (fps_summary.is_none() && new_comms.is_empty()) {
            return;
        }
        let mut prof = self.games.get(pkg).cloned().unwrap_or(GameProfile {
            target_fps: 60,
            uclamp_scale: 100,
            big_comms: Vec::new(),
        });

        if let Some((target_fps, scale)) = fps_summary {
            prof.target_fps = target_fps.clamp(30, 144);
            // Blend previous and new session sweet-spot gently.
            prof.uclamp_scale = if self.games.contains_key(pkg) {
                ((prof.uclamp_scale * 2 + scale) / 3).clamp(35, 125)
            } else {
                scale.clamp(35, 125)
            };
        }

        for comm in new_comms {
            let clean: String = comm
                .chars()
                .filter(|&c| c != '\t' && c != '|' && c != '\n' && c != '\r')
                .collect();
            let clean = clean.trim();
            if clean.is_empty() || prof.big_comms.iter().any(|c| c == clean) {
                continue;
            }
            if prof.big_comms.len() >= MAX_COMMS_PER_GAME {
                break;
            }
            prof.big_comms.push(clean.to_string());
        }

        if self.games.get(pkg) == Some(&prof) {
            return;
        }
        if !self.games.contains_key(pkg) && self.games.len() >= MAX_GAMES {
            if let Some(first) = self.games.keys().next().cloned() {
                self.games.remove(&first);
            }
        }
        logln!(
            "astralopt: saved learned profile {} (target={}fps scale={}% comms={})",
            pkg,
            prof.target_fps,
            prof.uclamp_scale,
            prof.big_comms.len()
        );
        self.games.insert(pkg.to_string(), prof);

        let content = self.serialize();
        let tmp = format!("{LEARNED_PATH}.tmp");
        if fs::write(&tmp, &content).is_ok() && fs::rename(&tmp, LEARNED_PATH).is_ok() {
            return;
        }
        let _ = fs::write(LEARNED_PATH, content);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrips_profiles_with_spaces_in_comms() {
        let mut store = LearnedStore {
            games: BTreeMap::new(),
        };
        store.games.insert(
            "com.example.game".to_string(),
            GameProfile {
                target_fps: 90,
                uclamp_scale: 85,
                big_comms: vec!["Custom Worker 1".to_string(), "DecodeTh".to_string()],
            },
        );
        let text = store.serialize();
        let parsed = LearnedStore::parse_str(&text);
        assert_eq!(parsed.get("com.example.game"), store.get("com.example.game"));
    }
}
