//! Persistent preview preferences shared by the macOS/Windows GUI.
//!
//! The CH9329 serial baudrate selection and the UI language preference are
//! stored. The file is intentionally small JSON so it can be edited or removed
//! safely; invalid or unsupported values are ignored on load.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use openterface_kvm::serial::{CH9329_BAUDRATE_HIGH, CH9329_BAUDRATE_LOW};

use crate::i18n::Language;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ch9329_baudrate: Option<u32>,
    /// Explicit UI language code (`en`, `zh`, ...). `None` follows the system
    /// language; `"auto"` is also accepted on load and normalized to `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_language: Option<String>,
}

impl PreviewSettings {
    pub fn load() -> Self {
        let Some(path) = Self::config_path() else {
            return Self::default();
        };
        Self::load_from(&path).unwrap_or_default()
    }

    pub fn save(&self) -> Result<(), String> {
        let path = Self::config_path().ok_or_else(|| "no user config directory".to_string())?;
        self.save_to(&path)
    }

    fn load_from(path: &Path) -> Result<Self, String> {
        let text = std::fs::read_to_string(path).map_err(|error| error.to_string())?;
        let mut settings: Self = serde_json::from_str(&text).map_err(|error| error.to_string())?;
        settings.sanitize();
        Ok(settings)
    }

    fn save_to(&self, path: &Path) -> Result<(), String> {
        let parent = path
            .parent()
            .ok_or_else(|| "settings path has no parent directory".to_string())?;
        std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
        let text = serde_json::to_string_pretty(self).map_err(|error| error.to_string())?;
        std::fs::write(path, text).map_err(|error| error.to_string())
    }

    /// Parsed explicit UI language preference, if valid.
    pub fn language_setting(&self) -> Option<Language> {
        self.ui_language.as_deref().and_then(Language::parse)
    }

    fn sanitize(&mut self) {
        if let Some(baudrate) = self.ch9329_baudrate {
            if baudrate != CH9329_BAUDRATE_LOW && baudrate != CH9329_BAUDRATE_HIGH {
                self.ch9329_baudrate = None;
            }
        }
        if let Some(raw) = self.ui_language.take() {
            let trimmed = raw.trim();
            if trimmed.eq_ignore_ascii_case("auto") {
                // Automatic language selection is represented by omitting the
                // field, keeping old and new settings files consistent.
                self.ui_language = None;
            } else if let Some(language) = Language::parse(trimmed) {
                self.ui_language = Some(language.code().to_string());
            } else {
                eprintln!("warning: ignoring unsupported ui_language '{raw}' in preview settings");
                self.ui_language = None;
            }
        }
    }

    fn config_path() -> Option<PathBuf> {
        #[cfg(target_os = "windows")]
        {
            let base = std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))?;
            Some(base.join("Openterface").join("settings.json"))
        }
        #[cfg(target_os = "macos")]
        {
            let home = std::env::var_os("HOME").map(PathBuf::from)?;
            Some(
                home.join("Library")
                    .join("Application Support")
                    .join("Openterface")
                    .join("settings.json"),
            )
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "openterface-settings-{}-{name}.json",
            std::process::id()
        ))
    }

    #[test]
    fn round_trips_ch9329_baudrate_and_sanitizes_invalid_values() {
        let path = temp_path("roundtrip");
        let _ = std::fs::remove_file(&path);

        let settings = PreviewSettings {
            ch9329_baudrate: Some(CH9329_BAUDRATE_LOW),
            ui_language: None,
        };
        settings.save_to(&path).expect("save settings");
        assert_eq!(
            PreviewSettings::load_from(&path).expect("load settings"),
            settings
        );

        std::fs::write(&path, r#"{ "ch9329_baudrate": 38400 }"#).expect("write invalid");
        let loaded = PreviewSettings::load_from(&path).expect("load invalid");
        assert_eq!(loaded.ch9329_baudrate, None);

        std::fs::write(&path, "not json").expect("write malformed");
        assert!(PreviewSettings::load_from(&path).is_err());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn missing_settings_file_defaults_to_no_override() {
        let path = temp_path("missing");
        let _ = std::fs::remove_file(&path);
        assert!(PreviewSettings::load_from(&path).is_err());
        assert_eq!(PreviewSettings::default().ch9329_baudrate, None);
        assert_eq!(PreviewSettings::default().ui_language, None);
    }

    #[test]
    fn round_trips_ui_language_and_keeps_old_settings_compatible() {
        let path = temp_path("ui-language");
        let _ = std::fs::remove_file(&path);

        let settings = PreviewSettings {
            ch9329_baudrate: Some(CH9329_BAUDRATE_HIGH),
            ui_language: Some("zh".to_string()),
        };
        settings.save_to(&path).expect("save settings");
        let loaded = PreviewSettings::load_from(&path).expect("load settings");
        assert_eq!(loaded, settings);
        assert_eq!(loaded.language_setting(), Some(Language::Zh));

        // Settings written before ui_language existed still load.
        std::fs::write(&path, r#"{ "ch9329_baudrate": 115200 }"#).expect("write old settings");
        let old = PreviewSettings::load_from(&path).expect("load old settings");
        assert_eq!(old.ch9329_baudrate, Some(CH9329_BAUDRATE_HIGH));
        assert_eq!(old.ui_language, None);
        assert_eq!(old.language_setting(), None);

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn sanitizes_ui_language_values() {
        let path = temp_path("ui-language-sanitize");
        let _ = std::fs::remove_file(&path);

        for (raw, expected) in [
            (r#"{ "ui_language": "zh-CN" }"#, Some("zh")),
            (r#"{ "ui_language": "se" }"#, Some("sv")),
            (r#"{ "ui_language": "AUTO" }"#, None),
            (r#"{ "ui_language": "klingon" }"#, None),
            (r#"{ "ui_language": "" }"#, None),
            (r#"{ "ui_language": 42 }"#, None),
        ] {
            std::fs::write(&path, raw).expect("write settings");
            let loaded = PreviewSettings::load_from(&path).unwrap_or_default();
            assert_eq!(
                loaded.ui_language.as_deref(),
                expected,
                "unexpected sanitize result for {raw}"
            );
        }
        // Wrong JSON type fails to deserialize and falls back to default.
        std::fs::write(&path, r#"{ "ui_language": 42 }"#).expect("write wrong type");
        assert!(PreviewSettings::load_from(&path).is_err());

        let _ = std::fs::remove_file(&path);
    }
}
