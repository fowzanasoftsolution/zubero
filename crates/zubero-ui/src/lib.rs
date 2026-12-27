//! HUD state, sensor simulation, keymap bindings, and frame-time tracking for `zubero-ui`.

pub mod client;
#[cfg(all(feature = "gui", target_os = "windows"))]
pub mod win32_window;

use std::collections::{BTreeMap, VecDeque};

/// Ring buffer tracking recent frame times for the `egui` HUD graph.
#[derive(Debug, Clone)]
pub struct FrameStats {
    samples_ms: VecDeque<f32>,
    capacity: usize,
}

impl FrameStats {
    pub fn new(capacity: usize) -> Self {
        Self {
            samples_ms: VecDeque::with_capacity(capacity),
            capacity: capacity.max(1),
        }
    }

    pub fn record(&mut self, frame_ms: f32) {
        if self.samples_ms.len() == self.capacity {
            self.samples_ms.pop_front();
        }
        self.samples_ms.push_back(frame_ms.max(0.0));
    }

    pub fn average_fps(&self) -> f32 {
        if self.samples_ms.is_empty() {
            return 0.0;
        }
        let avg_ms: f32 = self.samples_ms.iter().sum::<f32>() / self.samples_ms.len() as f32;
        if avg_ms <= f32::EPSILON {
            0.0
        } else {
            1000.0 / avg_ms
        }
    }
}

/// Simulated Android sensor state exposed in the Zubero HUD.
#[derive(Debug, Clone, PartialEq)]
pub struct SensorState {
    pub battery_percent: u8,
    pub charging: bool,
    pub gps_lat: f64,
    pub gps_lon: f64,
    pub hinge_angle_deg: f32,
}

impl Default for SensorState {
    fn default() -> Self {
        Self {
            battery_percent: 85,
            charging: true,
            gps_lat: 37.4220,
            gps_lon: -122.0841,
            hinge_angle_deg: 180.0,
        }
    }
}

/// Key-to-screen touch binding for gaming keymaps.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TouchPoint {
    pub x: f32,
    pub y: f32,
}

/// Keymap configuration loaded from `key = x,y` lines.
#[derive(Debug, Default, Clone)]
pub struct KeymapConfig {
    pub bindings: BTreeMap<String, TouchPoint>,
}

impl KeymapConfig {
    pub fn parse_simple(input: &str) -> Self {
        let mut bindings = BTreeMap::new();
        for line in input.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() || trimmed.starts_with('#') {
                continue;
            }
            if let Some((key, coords)) = trimmed.split_once('=') {
                if let Some((xs, ys)) = coords.split_once(',') {
                    if let (Ok(x), Ok(y)) = (xs.trim().parse::<f32>(), ys.trim().parse::<f32>()) {
                        bindings.insert(key.trim().to_string(), TouchPoint { x, y });
                    }
                }
            }
        }
        Self { bindings }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_stats_computes_fps() {
        let mut stats = FrameStats::new(4);
        stats.record(16.6667);
        stats.record(16.6667);
        assert!((stats.average_fps() - 60.0).abs() < 0.5);
    }

    #[test]
    fn keymap_parses_touch_bindings() {
        let km = KeymapConfig::parse_simple("# game\nW = 0.2, 0.7\nSPACE = 0.8, 0.85\n");
        assert_eq!(km.bindings.get("W"), Some(&TouchPoint { x: 0.2, y: 0.7 }));
        assert_eq!(
            km.bindings.get("SPACE"),
            Some(&TouchPoint { x: 0.8, y: 0.85 })
        );
    }
}
