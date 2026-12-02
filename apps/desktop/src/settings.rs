//! Load and save Desktop settings (theme, output folder, last tool).

use std::path::PathBuf;

pub(crate) fn get_settings_path() -> PathBuf {
    let mut base = if cfg!(target_os = "windows") {
        std::env::var("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|_| PathBuf::from("."))
    } else if cfg!(target_os = "macos") {
        dirs::home_dir()
            .map(|h| h.join("Library/Application Support"))
            .unwrap_or_else(|| PathBuf::from("."))
    } else {
        dirs::config_dir().unwrap_or_else(|| PathBuf::from("."))
    };
    base.push("Refract");
    std::fs::create_dir_all(&base).ok();
    base.push("settings.json");
    base
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
#[serde(default)]
pub(crate) struct Settings {
    pub(crate) is_dark_mode: bool,
    pub(crate) output_folder: String,
    pub(crate) output_next_to_source: bool,
    pub(crate) last_tool_id: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            is_dark_mode: true,
            output_folder: String::new(),
            output_next_to_source: true,
            last_tool_id: String::new(),
        }
    }
}

pub(crate) fn load_settings() -> Settings {
    let path = get_settings_path();
    if path.exists() {
        std::fs::read_to_string(&path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_default()
    } else {
        Settings::default()
    }
}

pub(crate) fn save_settings(settings: &Settings) {
    let path = get_settings_path();
    if let Ok(json) = serde_json::to_string_pretty(settings) {
        std::fs::write(&path, json).ok();
    }
}
