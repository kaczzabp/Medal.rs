use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct AppConfig {
    pub clip_duration_secs: u32,
    pub target_fps: u32,
    pub bitrate_bps: u32,
    pub output_dir: PathBuf,
    pub hotkey_vk: u32,
    pub webhook_url: Option<String>,
    pub medal_auth_token: Option<String>,
    pub target_window_title: Option<String>,
    pub mic_enabled: bool,
    pub mic_gain: f32,
    /// Recorded height in pixels; 0 keeps the screen's. Never scales up.
    pub resolution_height: u32,
    /// "h264", "hevc" or "av1".
    pub codec: String,
    pub gpu_encoder: bool,
    pub pc_audio_enabled: bool,
    pub pc_audio_gain: f32,
    /// Output device ids to record; empty follows the Windows default.
    pub output_devices: Vec<String>,
    /// Microphone device id; `None` follows the Windows default.
    pub mic_device: Option<String>,
    pub noise_suppression: bool,
    /// Loudness of the "clip saved" sound; 0 turns it off.
    pub clip_sound_volume: f32,
    /// Set on a new install until the welcome screen has been answered.
    pub first_run: bool,
}

impl Default for AppConfig {
    fn default() -> Self {
        Self {
            clip_duration_secs: 15,
            target_fps: 60,
            bitrate_bps: 12_000_000,
            output_dir: PathBuf::from("clips"),
            hotkey_vk: 0x77, // VK_F8
            webhook_url: None,
            medal_auth_token: None,
            target_window_title: None,
            mic_enabled: true,
            mic_gain: 1.0,
            resolution_height: 1080,
            codec: "h264".to_string(),
            gpu_encoder: true,
            pc_audio_enabled: true,
            pc_audio_gain: 1.0,
            output_devices: Vec::new(),
            mic_device: None,
            noise_suppression: false,
            clip_sound_volume: 1.0,
            first_run: false,
        }
    }
}

impl AppConfig {
    pub fn load_or_create(path: &Path) -> Result<Self> {
        if path.exists() {
            let raw = std::fs::read_to_string(path)?;
            Ok(serde_json::from_str(&raw)?)
        } else {
            let cfg = Self {
                first_run: true,
                ..Self::default()
            };
            let json = serde_json::to_string_pretty(&cfg)?;
            std::fs::write(path, json)?;
            Ok(cfg)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::AppConfig;

    #[test]
    fn configs_from_before_the_new_settings_still_load() {
        let old = r#"{"clip_duration_secs":30,"target_fps":60,"bitrate_bps":1,"output_dir":"c",
            "hotkey_vk":119,"webhook_url":null,"medal_auth_token":null,
            "target_window_title":null,"mic_enabled":false,"mic_gain":1.5}"#;
        let cfg: AppConfig = serde_json::from_str(old).unwrap();
        assert_eq!((cfg.clip_duration_secs, cfg.mic_gain), (30, 1.5));
        assert_eq!((cfg.codec.as_str(), cfg.pc_audio_enabled), ("h264", true));
        assert!(!cfg.first_run, "existing users are not asked again");
    }

    #[test]
    fn a_new_config_asks_the_first_run_questions() {
        let path = std::env::temp_dir().join(format!("rm_first_{}.json", std::process::id()));
        let _ = std::fs::remove_file(&path);
        assert!(AppConfig::load_or_create(&path).unwrap().first_run);
        std::fs::remove_file(&path).unwrap();
    }
}
