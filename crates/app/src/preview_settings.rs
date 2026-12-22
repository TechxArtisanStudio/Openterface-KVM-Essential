//! Persistent preview preferences shared by the macOS/Windows GUI.
//!
//! The CH9329 serial baudrate selection, the UI language preference and the
//! target keyboard layout id are stored. The file is intentionally small JSON
//! so it can be edited or removed safely; invalid or unsupported values are
//! ignored on load.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use openterface_kvm_essential_input::LayoutCatalog;
use openterface_kvm_essential_kvm::serial::{CH9329_BAUDRATE_HIGH, CH9329_BAUDRATE_LOW};

use crate::i18n::Language;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct PreviewSettings {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ch9329_baudrate: Option<u32>,
    /// Explicit UI language code (`en`, `zh`, ...). `None` follows the system
    /// language; `"auto"` is also accepted on load and normalized to `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ui_language: Option<String>,
    /// Explicit target keyboard layout id (`qwerty_us`, `qwertz_de`, ... or a
    /// user layout from `<config>/keyboards/*.json`). `None` uses the default
    /// layout (`qwerty_us`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keyboard_layout: Option<String>,
    /// Optional explicit screenshot directory. `None` uses the platform
    /// default (`<Pictures>/Openterface`). A leading `~/` is expanded to
    /// `$HOME` when saving.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_dir: Option<String>,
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
        let catalog = layout_catalog_for_settings(path);
        settings.sanitize(&catalog);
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

    /// Saved target keyboard layout id, if one was explicitly chosen.
    pub fn keyboard_layout_setting(&self) -> Option<&str> {
        self.keyboard_layout.as_deref()
    }

    fn sanitize(&mut self, catalog: &LayoutCatalog) {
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
        if let Some(raw) = self.keyboard_layout.take() {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                self.keyboard_layout = None;
            } else if catalog.contains(trimmed) {
                self.keyboard_layout = Some(trimmed.to_string());
            } else {
                eprintln!("warning: ignoring unknown keyboard_layout '{raw}' in preview settings");
                self.keyboard_layout = None;
            }
        }
        if let Some(raw) = self.screenshot_dir.take() {
            let trimmed = raw.trim();
            self.screenshot_dir = if trimmed.is_empty() {
                None
            } else {
                Some(trimmed.to_string())
            };
        }
    }

    /// Saved explicit screenshot directory, if one was configured.
    pub fn screenshot_dir_setting(&self) -> Option<&str> {
        self.screenshot_dir.as_deref()
    }

    /// Directory scanned for user keyboard layouts (`<config>/keyboards`).
    pub fn keyboards_dir() -> Option<PathBuf> {
        Self::config_dir().map(|dir| dir.join("keyboards"))
    }

    fn config_path() -> Option<PathBuf> {
        Self::config_dir().map(|dir| dir.join("settings.json"))
    }

    pub(crate) fn config_dir() -> Option<PathBuf> {
        #[cfg(target_os = "windows")]
        {
            let base = std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .or_else(|| std::env::var_os("USERPROFILE").map(PathBuf::from))?;
            Some(base.join("Openterface KVM Essential"))
        }
        #[cfg(target_os = "macos")]
        {
            let home = std::env::var_os("HOME").map(PathBuf::from)?;
            Some(
                home.join("Library")
                    .join("Application Support")
                    .join("Openterface KVM Essential"),
            )
        }
        #[cfg(target_os = "linux")]
        {
            let xdg = std::env::var_os("XDG_CONFIG_HOME");
            let home = std::env::var_os("HOME");
            linux_config_dir(xdg.as_deref(), home.as_deref())
        }
        #[cfg(not(any(target_os = "macos", target_os = "linux", target_os = "windows")))]
        {
            None
        }
    }
}

/// Linux follows the XDG base directory spec: `$XDG_CONFIG_HOME/openterface-kvm-essential`
/// when set (non-empty), otherwise `~/.config/openterface-kvm-essential`.
#[cfg(target_os = "linux")]
fn linux_config_dir(
    xdg_config_home: Option<&std::ffi::OsStr>,
    home: Option<&std::ffi::OsStr>,
) -> Option<PathBuf> {
    if let Some(xdg) = xdg_config_home.filter(|value| !value.is_empty()) {
        return Some(PathBuf::from(xdg).join("openterface-kvm-essential"));
    }
    let home = home.filter(|value| !value.is_empty())?;
    Some(
        PathBuf::from(home)
            .join(".config")
            .join("openterface-kvm-essential"),
    )
}

/// Built-in layouts plus user layouts from `<settings_dir>/keyboards/*.json`
/// (used to validate a saved `keyboard_layout` id).
fn layout_catalog_for_settings(path: &Path) -> LayoutCatalog {
    let mut catalog = LayoutCatalog::builtin();
    if let Some(dir) = path.parent() {
        catalog.load_from_dir(&dir.join("keyboards"));
    }
    catalog
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "openterface-settings-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp settings dir");
        dir
    }

    #[test]
    fn round_trips_ch9329_baudrate_and_sanitizes_invalid_values() {
        let dir = temp_dir("roundtrip");
        let path = dir.join("settings.json");

        let settings = PreviewSettings {
            ch9329_baudrate: Some(CH9329_BAUDRATE_LOW),
            ui_language: None,
            keyboard_layout: None,
            screenshot_dir: None,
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

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn missing_settings_file_defaults_to_no_override() {
        let dir = temp_dir("missing");
        let path = dir.join("settings.json");
        assert!(PreviewSettings::load_from(&path).is_err());
        assert_eq!(PreviewSettings::default().ch9329_baudrate, None);
        assert_eq!(PreviewSettings::default().ui_language, None);
        assert_eq!(PreviewSettings::default().keyboard_layout, None);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_ui_language_and_keeps_old_settings_compatible() {
        let dir = temp_dir("ui-language");
        let path = dir.join("settings.json");

        let settings = PreviewSettings {
            ch9329_baudrate: Some(CH9329_BAUDRATE_HIGH),
            ui_language: Some("zh".to_string()),
            keyboard_layout: None,
            screenshot_dir: None,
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

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitizes_ui_language_values() {
        let dir = temp_dir("ui-language-sanitize");
        let path = dir.join("settings.json");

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

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn round_trips_keyboard_layout_and_keeps_old_settings_compatible() {
        let dir = temp_dir("keyboard-layout");
        let path = dir.join("settings.json");

        let settings = PreviewSettings {
            ch9329_baudrate: Some(CH9329_BAUDRATE_HIGH),
            ui_language: Some("zh".to_string()),
            keyboard_layout: Some("qwertz_de".to_string()),
            screenshot_dir: None,
        };
        settings.save_to(&path).expect("save settings");
        let loaded = PreviewSettings::load_from(&path).expect("load settings");
        assert_eq!(loaded, settings);
        assert_eq!(loaded.keyboard_layout_setting(), Some("qwertz_de"));
        assert_eq!(loaded.language_setting(), Some(Language::Zh));

        // Settings written before keyboard_layout existed still load.
        std::fs::write(
            &path,
            r#"{ "ch9329_baudrate": 115200, "ui_language": "zh" }"#,
        )
        .expect("write old settings");
        let old = PreviewSettings::load_from(&path).expect("load old settings");
        assert_eq!(old.ch9329_baudrate, Some(CH9329_BAUDRATE_HIGH));
        assert_eq!(old.ui_language.as_deref(), Some("zh"));
        assert_eq!(old.keyboard_layout, None);
        assert_eq!(old.keyboard_layout_setting(), None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn sanitizes_keyboard_layout_values_and_accepts_user_layouts() {
        let dir = temp_dir("keyboard-layout-sanitize");
        let path = dir.join("settings.json");

        for (raw, expected) in [
            (r#"{ "keyboard_layout": "qwertz_de" }"#, Some("qwertz_de")),
            (
                r#"{ "keyboard_layout": "  qwerty_uk  " }"#,
                Some("qwerty_uk"),
            ),
            (r#"{ "keyboard_layout": "" }"#, None),
            (r#"{ "keyboard_layout": "   " }"#, None),
            (r#"{ "keyboard_layout": "unknown_layout" }"#, None),
            (r#"{ "keyboard_layout": "QWERTZ_DE" }"#, None),
        ] {
            std::fs::write(&path, raw).expect("write settings");
            let loaded = PreviewSettings::load_from(&path).unwrap_or_default();
            assert_eq!(
                loaded.keyboard_layout.as_deref(),
                expected,
                "unexpected sanitize result for {raw}"
            );
        }
        // Wrong JSON type fails to deserialize and falls back to default.
        std::fs::write(&path, r#"{ "keyboard_layout": 42 }"#).expect("write wrong type");
        assert!(PreviewSettings::load_from(&path).is_err());

        // A user layout in `<config>/keyboards/*.json` is a valid saved id,
        // and removing the file makes the stale preference fall back to None.
        let keyboards = dir.join("keyboards");
        std::fs::create_dir_all(&keyboards).expect("create keyboards dir");
        let custom = keyboards.join("custom_test.json");
        std::fs::write(
            &custom,
            r#"{
                "name": "Custom Test",
                "key_map": { "Key_A": "0x05" },
                "char_mapping": { "a": "Key_A" },
                "need_shift_keys": [],
                "need_altgr_keys": []
            }"#,
        )
        .expect("write custom layout");
        std::fs::write(&path, r#"{ "keyboard_layout": "custom_test" }"#)
            .expect("write custom settings");
        let loaded = PreviewSettings::load_from(&path).expect("load custom settings");
        assert_eq!(loaded.keyboard_layout.as_deref(), Some("custom_test"));

        std::fs::remove_file(&custom).expect("remove custom layout");
        let loaded = PreviewSettings::load_from(&path).expect("load stale settings");
        assert_eq!(loaded.keyboard_layout, None);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn linux_config_dir_prefers_xdg_config_home_then_home() {
        use std::ffi::OsStr;

        assert_eq!(
            linux_config_dir(Some(OsStr::new("/xdg")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/xdg/openterface-kvm-essential"))
        );
        assert_eq!(
            linux_config_dir(Some(OsStr::new("")), Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.config/openterface-kvm-essential"))
        );
        assert_eq!(
            linux_config_dir(None, Some(OsStr::new("/home/u"))),
            Some(PathBuf::from("/home/u/.config/openterface-kvm-essential"))
        );
        assert_eq!(linux_config_dir(None, None), None);
        assert_eq!(linux_config_dir(None, Some(OsStr::new(""))), None);
    }

    #[test]
    fn invalid_layout_files_in_keyboards_dir_do_not_break_settings() {
        let dir = temp_dir("keyboard-layout-broken");
        let path = dir.join("settings.json");
        let keyboards = dir.join("keyboards");
        std::fs::create_dir_all(&keyboards).expect("create keyboards dir");
        std::fs::write(keyboards.join("broken.json"), "not json").expect("write broken layout");
        std::fs::write(&path, r#"{ "keyboard_layout": "broken" }"#).expect("write settings");
        let loaded = PreviewSettings::load_from(&path).expect("load settings with broken layout");
        assert_eq!(loaded.keyboard_layout, None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
