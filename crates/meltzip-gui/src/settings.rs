//! Persistent user preferences stored at `%APPDATA%\DmsLabs\MeltZip\settings.json`.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserSettings {
    pub fast: bool,
    pub verify: bool,
    pub skip_damaged: bool,
    pub preserve_mtime: bool,
    /// `0` = error, `1` = overwrite, `2` = skip
    pub overwrite_index: i32,
    /// `0` = auto (up to 4), `1` = single-threaded
    pub threads_index: i32,
    /// Auto-close the compact right-click popup shortly after successful extraction.
    pub auto_close_popup: bool,
}

impl Default for UserSettings {
    fn default() -> Self {
        Self {
            fast: false,
            verify: true,
            skip_damaged: false,
            preserve_mtime: true,
            overwrite_index: 0,
            threads_index: 0,
            auto_close_popup: false,
        }
    }
}

impl UserSettings {
    pub fn sanitized(mut self) -> Self {
        if !(0..=2).contains(&self.overwrite_index) {
            self.overwrite_index = 0;
        }
        if !(0..=1).contains(&self.threads_index) {
            self.threads_index = 0;
        }
        self
    }

    pub fn load() -> Self {
        let Some(path) = settings_path() else {
            return Self::default();
        };
        let Ok(raw) = std::fs::read_to_string(&path) else {
            return Self::default();
        };
        serde_json::from_str::<Self>(&raw)
            .map(Self::sanitized)
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let Some(path) = settings_path() else {
            return;
        };
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(&self.clone().sanitized()) {
            let _ = std::fs::write(&path, json);
        }
    }
}

fn settings_path() -> Option<PathBuf> {
    let base = std::env::var_os("APPDATA")
        .or_else(|| std::env::var_os("LOCALAPPDATA"))
        .or_else(|| std::env::var_os("XDG_CONFIG_HOME"))?;
    Some(
        PathBuf::from(base)
            .join("DmsLabs")
            .join("MeltZip")
            .join("settings.json"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_clamps_invalid_indices() {
        let s = UserSettings {
            fast: true,
            verify: false,
            skip_damaged: true,
            preserve_mtime: false,
            overwrite_index: 99,
            threads_index: -3,
            auto_close_popup: true,
        }
        .sanitized();
        assert_eq!(s.overwrite_index, 0);
        assert_eq!(s.threads_index, 0);

        let json = serde_json::to_string(&s).unwrap();
        let parsed: UserSettings = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, s);
    }

    #[test]
    fn partial_json_uses_safe_defaults() {
        let parsed: UserSettings = serde_json::from_str(r#"{"fast": true}"#).unwrap();
        assert!(parsed.fast);
        assert!(parsed.verify);
        assert!(parsed.preserve_mtime);
        assert_eq!(parsed.overwrite_index, 0);
    }
}
