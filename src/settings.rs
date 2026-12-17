use serde::{Deserialize, Serialize};
use std::path::PathBuf;

pub const FPS: [u32; 9] = [15, 30, 50, 60, 90, 120, 144, 175, 240];
pub const ENCODERS: [&str; 5] = [
    "Auto (Recommended)",
    "NVIDIA NVENC",
    "Intel Quick Sync",
    "AMD AMF",
    "CPU x264",
];
pub const PRESETS: [(u32, u32); 5] = [
    (1240, 720),
    (1080, 1920),
    (1920, 1080),
    (1280, 720),
    (1080, 1080),
];

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Shortcut {
    pub modifiers: u32,
    pub key: u32,
}

impl Shortcut {
    pub fn label(self) -> String {
        let mut parts = Vec::new();
        for (mask, name) in [(2, "Ctrl"), (1, "Alt"), (4, "Shift"), (8, "Win")] {
            if self.modifiers & mask != 0 {
                parts.push(name.to_owned());
            }
        }
        parts.push(match self.key {
            0x70..=0x87 => format!("F{}", self.key - 0x6f),
            0x20 => "Space".into(),
            0x09 => "Tab".into(),
            0x0d => "Enter".into(),
            0x2c => "Print Screen".into(),
            0x13 => "Pause".into(),
            0x2d => "Insert".into(),
            0x2e => "Delete".into(),
            0x24 => "Home".into(),
            0x23 => "End".into(),
            0x21 => "Page Up".into(),
            0x22 => "Page Down".into(),
            0x25 => "Left".into(),
            0x26 => "Up".into(),
            0x27 => "Right".into(),
            0x28 => "Down".into(),
            0x30..=0x5a => char::from_u32(self.key).unwrap().to_string(),
            _ => format!("Key {}", self.key),
        });
        parts.join(" + ")
    }
}

#[derive(Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct Clip {
    pub path: PathBuf,
    pub fps: u32,
    pub frames: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub fps: usize,
    pub format: usize,
    pub encoder: usize,
    pub gpu_capture: bool,
    pub recording_log: bool,
    pub quick_overlay: bool,
    pub quick_overlay_mode: usize,
    pub live_logs: bool,
    pub fg_format: usize,
    pub fg_quality: usize,
    pub interpolate: bool,
    pub smoothing_method: usize,
    pub frame_generation_optimization: bool,
    pub frame_generation_quality: usize,
    pub last_original: Option<Clip>,
    pub resolution: usize,
    pub bitrate: u32,
    pub auto_bitrate: bool,
    pub compression: usize,
    pub cursor: bool,
    pub timer: usize,
    pub source: usize,
    pub display: usize,
    pub region_preset: usize,
    pub region_size: (u32, u32),
    pub mic: String,
    pub sound: String,
    pub mic_muted: bool,
    pub sound_muted: bool,
    pub mic_gain: u32,
    pub sound_gain: u32,
    pub audio_bitrate: usize,
    pub sample_rate: usize,
    pub priority: usize,
    pub output: PathBuf,
    pub shortcuts: [Option<Shortcut>; 4],
}

impl Default for Config {
    fn default() -> Self {
        Self {
            fps: 3,
            format: 0,
            encoder: 0,
            gpu_capture: false,
            recording_log: true,
            quick_overlay: false,
            quick_overlay_mode: 0,
            live_logs: false,
            fg_format: 0,
            fg_quality: 0,
            interpolate: false,
            smoothing_method: 0,
            frame_generation_optimization: false,
            frame_generation_quality: 0,
            last_original: None,
            resolution: 0,
            bitrate: 16,
            auto_bitrate: true,
            compression: 1,
            cursor: true,
            timer: 1,
            source: 0,
            display: 0,
            region_preset: 0,
            region_size: PRESETS[0],
            mic: String::new(),
            sound: String::new(),
            mic_muted: false,
            sound_muted: false,
            mic_gain: 100,
            sound_gain: 100,
            audio_bitrate: 2,
            sample_rate: 1,
            priority: 1,
            output: std::env::var_os("USERPROFILE")
                .map(PathBuf::from)
                .unwrap_or_default()
                .join("Videos")
                .join("AirScreen"),
            shortcuts: [
                Some(Shortcut {
                    modifiers: 3,
                    key: 0x78,
                }),
                Some(Shortcut {
                    modifiers: 3,
                    key: 0x78,
                }),
                Some(Shortcut {
                    modifiers: 3,
                    key: 0x79,
                }),
                Some(Shortcut {
                    modifiers: 3,
                    key: 0x79,
                }),
            ],
        }
    }
}

impl Config {
    pub fn path() -> PathBuf {
        if let Some(path) = std::env::var_os("AIRSCREEN_CONFIG") {
            return PathBuf::from(path);
        }
        std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
            .join("AirScreen")
            .join("settings.json")
    }

    pub fn load() -> Self {
        let mut value: Self = std::fs::read(Self::path())
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default();
        value.fps = value.fps.min(8);
        value.format = value.format.min(3);
        value.fg_format = value.fg_format.min(3);
        value.fg_quality = value.fg_quality.min(2);
        value.quick_overlay_mode = value.quick_overlay_mode.min(2);
        value.encoder = value.encoder.min(ENCODERS.len() - 1);
        value.smoothing_method = value.smoothing_method.min(1);
        value.frame_generation_quality = value.frame_generation_quality.min(1);
        value.resolution = value.resolution.min(6);
        value.timer = value.timer.min(3);
        value.source = value.source.min(2);
        value.region_preset = value.region_preset.min(5);
        value.region_size.0 = even(value.region_size.0.clamp(32, 7680));
        value.region_size.1 = even(value.region_size.1.clamp(32, 7680));
        value.bitrate = value.bitrate.clamp(1, 200);
        value.compression = value.compression.min(2);
        value.mic_gain = value.mic_gain.min(200);
        value.sound_gain = value.sound_gain.min(200);
        value.audio_bitrate = value.audio_bitrate.min(4);
        value.sample_rate = value.sample_rate.min(1);
        if value.format == 1 {
            value.sample_rate = 1;
        }
        value.priority = value.priority.min(3);
        value
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::path();
        std::fs::create_dir_all(path.parent().unwrap()).map_err(|e| e.to_string())?;
        let temp = path.with_extension("tmp");
        std::fs::write(
            &temp,
            serde_json::to_vec_pretty(self).map_err(|e| e.to_string())?,
        )
        .map_err(|e| e.to_string())?;
        std::fs::rename(temp, path).map_err(|e| e.to_string())
    }

    pub fn output_size(&self, source: (u32, u32)) -> (u32, u32) {
        match self.resolution {
            1 => (1920, 1080),
            2 => (1280, 720),
            3 => (2560, 1440),
            4 => (3840, 2160),
            5 => (1080, 1920),
            6 => (1080, 1080),
            _ if self.source == 2 && self.region_preset < 5 => self.region_size,
            _ => (even(source.0), even(source.1)),
        }
    }

    pub fn recommended_bitrate(&self, size: (u32, u32)) -> u32 {
        let factor = if self.format == 1 { 0.09 } else { 0.13 };
        let compression = [1.6, 1.0, 0.6][self.compression.min(2)];
        ((size.0 as f64 * size.1 as f64 * FPS[self.fps] as f64 * factor * compression / 1_000_000.0)
            .ceil() as u32)
            .clamp(2, 200)
    }

    pub fn video_bitrate(&self, source: (u32, u32)) -> u32 {
        if self.auto_bitrate {
            self.recommended_bitrate(self.output_size(source))
        } else {
            self.bitrate
        }
    }

    pub fn frame_generation_optimized(&self) -> bool {
        self.interpolate && self.smoothing_method == 1 && self.frame_generation_optimization
    }

    pub fn recording_quality(&self) -> Option<u32> {
        if self.frame_generation_lossless() {
            None
        } else if self.frame_generation_optimized() {
            Some(14)
        } else if self.source == 2 && self.auto_bitrate {
            Some([10, 12, 14][self.compression.min(2)])
        } else {
            None
        }
    }

    pub fn frame_generation_lossless(&self) -> bool {
        self.frame_generation_optimized() && self.frame_generation_quality == 0
    }

    pub fn estimated_mb_per_minute(&self, source: (u32, u32)) -> f64 {
        let audio = [96, 128, 192, 256, 320][self.audio_bitrate.min(4)];
        (self.video_bitrate(source) as f64 + audio as f64 / 1000.0) * 7.5
    }
}

pub fn even(value: u32) -> u32 {
    value.max(2) & !1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_generation_optimization_requires_nvidia_smoothing() {
        for (interpolate, smoothing_method, frame_generation_optimization, expected) in [
            (true, 1, true, true),
            (false, 1, true, false),
            (true, 0, true, false),
            (true, 1, false, false),
            (false, 0, false, false),
        ] {
            let config = Config {
                interpolate,
                smoothing_method,
                frame_generation_optimization,
                ..Config::default()
            };
            assert_eq!(config.frame_generation_optimized(), expected);
        }
    }

    #[test]
    fn recording_quality_preserves_lossless_and_manual_region_settings() {
        let mut config: Config = serde_json::from_str(
            r#"{"interpolate":true,"smoothing_method":1,"frame_generation_optimization":true}"#,
        )
        .unwrap();
        assert!(config.frame_generation_lossless());
        assert_eq!(config.recording_quality(), None);
        config.frame_generation_quality = 1;
        assert!(!config.frame_generation_lossless());
        assert_eq!(config.recording_quality(), Some(14));
        let restored: Config =
            serde_json::from_slice(&serde_json::to_vec(&config).unwrap()).unwrap();
        assert_eq!(restored.frame_generation_quality, 1);
        config.interpolate = false;
        assert_eq!(config.recording_quality(), None);
        config.source = 2;
        for (compression, quality) in [(0, 10), (1, 12), (2, 14)] {
            config.compression = compression;
            assert_eq!(config.recording_quality(), Some(quality));
        }
        config.auto_bitrate = false;
        config.bitrate = 20;
        assert_eq!(config.recording_quality(), None);
        assert_eq!(config.video_bitrate((160, 90)), 20);
    }

    #[test]
    fn compression_changes_the_recommended_bitrate_and_old_settings_keep_balanced() {
        let mut config: Config = serde_json::from_str(r#"{"fps":3,"format":0}"#).unwrap();
        assert_eq!(config.compression, 1);
        assert_eq!(config.encoder, 0);
        assert!(!config.frame_generation_optimization);
        config.frame_generation_optimization = true;
        config.encoder = 3;
        let balanced = config.video_bitrate((1920, 1080));
        config.compression = 0;
        assert!(config.video_bitrate((1920, 1080)) > balanced);
        config.compression = 2;
        assert!(config.video_bitrate((1920, 1080)) < balanced);
        let restored: Config =
            serde_json::from_slice(&serde_json::to_vec(&config).unwrap()).unwrap();
        assert_eq!(restored.compression, 2);
        assert_eq!(restored.encoder, 3);
        assert!(restored.frame_generation_optimization);
    }

    #[test]
    fn size_estimate_includes_audio_and_respects_manual_bitrate() {
        let mut config = Config {
            auto_bitrate: false,
            bitrate: 20,
            ..Config::default()
        };
        assert!((config.estimated_mb_per_minute((1920, 1080)) - 151.44).abs() < 0.00001);
        config.compression = 2;
        assert_eq!(config.video_bitrate((3840, 2160)), 20);
        config.audio_bitrate = 0;
        assert!((config.estimated_mb_per_minute((3840, 2160)) - 150.72).abs() < 0.00001);
    }

    #[test]
    fn bitrate_scales_with_frame_rate_resolution_and_codec() {
        let mut config = Config::default();
        let base = config.recommended_bitrate((1920, 1080));
        config.fps = 5;
        assert!(config.recommended_bitrate((1920, 1080)) > base);
        assert!(
            config.recommended_bitrate((3840, 2160)) > config.recommended_bitrate((1920, 1080))
        );
        config.format = 1;
        assert!(config.recommended_bitrate((1920, 1080)) < base * 2);
    }

    #[test]
    fn portrait_presets_keep_the_requested_output_size() {
        let config = Config {
            source: 2,
            region_preset: 1,
            region_size: PRESETS[1],
            ..Config::default()
        };
        assert_eq!(config.output_size((600, 1066)), (1080, 1920));
        assert_eq!(even(1241), 1240);
    }
}
