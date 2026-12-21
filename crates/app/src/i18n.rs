//! Lightweight in-app internationalization for the preview UI.
//!
//! The English catalog (`locales/en.json`) is the single source of truth for
//! keys. Other catalogs are embedded JSON objects that may be partial: a
//! missing or empty translation falls back to English, and a key missing from
//! English returns the key itself (caught by the catalog consistency tests).
//!
//! Language codes follow the Openterface_QT language list; the Qt `se` code
//! is accepted as an alias for Swedish (`sv`). Runtime switching only swaps
//! the [`Catalog`] held by the preview app because egui repaints every frame.

use std::collections::{BTreeSet, HashMap};
use std::sync::OnceLock;

/// UI languages supported by the application (aligned with Openterface_QT).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Language {
    En,
    Zh,
    Ja,
    Ko,
    De,
    Fr,
    Es,
    It,
    Pt,
    Ru,
    Da,
    Sv,
    Ro,
}

impl Language {
    /// All supported languages in menu display order.
    pub const ALL: [Language; 13] = [
        Language::En,
        Language::Zh,
        Language::Ja,
        Language::Ko,
        Language::De,
        Language::Fr,
        Language::Es,
        Language::It,
        Language::Pt,
        Language::Ru,
        Language::Da,
        Language::Sv,
        Language::Ro,
    ];

    /// Canonical language code used in settings, CLI and catalogs.
    pub fn code(self) -> &'static str {
        match self {
            Language::En => "en",
            Language::Zh => "zh",
            Language::Ja => "ja",
            Language::Ko => "ko",
            Language::De => "de",
            Language::Fr => "fr",
            Language::Es => "es",
            Language::It => "it",
            Language::Pt => "pt",
            Language::Ru => "ru",
            Language::Da => "da",
            Language::Sv => "sv",
            Language::Ro => "ro",
        }
    }

    /// Endonym shown in the language menu.
    pub fn native_name(self) -> &'static str {
        match self {
            Language::En => "English",
            Language::Zh => "中文",
            Language::Ja => "日本語",
            Language::Ko => "한국어",
            Language::De => "Deutsch",
            Language::Fr => "Français",
            Language::Es => "Español",
            Language::It => "Italiano",
            Language::Pt => "Português",
            Language::Ru => "Русский",
            Language::Da => "Dansk",
            Language::Sv => "Svenska",
            Language::Ro => "Română",
        }
    }

    /// Parse a language code or locale tag (`zh-CN`, `zh_Hans`, `sv-SE`, `se`).
    pub fn parse(input: &str) -> Option<Self> {
        normalize_locale(input)
    }

    /// Languages that have a complete embedded catalog covering every English
    /// key, in menu display order. English is always available.
    pub fn available() -> Vec<Language> {
        static AVAILABLE: OnceLock<Vec<Language>> = OnceLock::new();
        AVAILABLE
            .get_or_init(|| {
                let english = english_catalog();
                if english.is_empty() {
                    return vec![Language::En];
                }
                Language::ALL
                    .into_iter()
                    .filter(|language| {
                        *language == Language::En || {
                            let entries = load_catalog(*language);
                            english.iter().all(|(key, value)| {
                                !value.is_empty()
                                    && entries
                                        .get(key)
                                        .is_some_and(|translated| !translated.is_empty())
                            })
                        }
                    })
                    .collect()
            })
            .clone()
    }
}

/// CLI `--language` argument: either follow the system or force a language.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LanguagePreference {
    Auto,
    Fixed(Language),
}

impl LanguagePreference {
    pub fn parse(input: &str) -> Option<Self> {
        if input.eq_ignore_ascii_case("auto") {
            Some(LanguagePreference::Auto)
        } else {
            Language::parse(input).map(LanguagePreference::Fixed)
        }
    }

    /// Human-readable list used in CLI usage errors and help.
    pub fn supported_codes() -> String {
        let mut codes = vec!["auto"];
        codes.extend(Language::ALL.iter().map(|language| language.code()));
        codes.join(", ")
    }
}

/// Normalize a BCP-47 / POSIX locale tag to a supported [`Language`].
///
/// Accepts case variations, `_` separators, encoding/modifier suffixes
/// (`zh_CN.UTF-8`, `sr_RS@latin`) and region/script subtags (`zh-Hans-CN`).
/// The Qt `se` alias maps to `sv`.
pub fn normalize_locale(tag: &str) -> Option<Language> {
    let tag = tag.trim();
    if tag.is_empty() {
        return None;
    }
    let base = tag.split(['.', '@']).next().unwrap_or(tag);
    let primary = base.split(['-', '_']).next()?.trim().to_ascii_lowercase();
    match primary.as_str() {
        "en" => Some(Language::En),
        "zh" => Some(Language::Zh),
        "ja" => Some(Language::Ja),
        "ko" => Some(Language::Ko),
        "de" => Some(Language::De),
        "fr" => Some(Language::Fr),
        "es" => Some(Language::Es),
        "it" => Some(Language::It),
        "pt" => Some(Language::Pt),
        "ru" => Some(Language::Ru),
        "da" => Some(Language::Da),
        "sv" | "se" => Some(Language::Sv),
        "ro" => Some(Language::Ro),
        _ => None,
    }
}

/// Detect the user's preferred UI language.
///
/// Explicit POSIX locale environment variables win (so terminal users can
/// override the UI language); otherwise the OS preferred-language list is
/// queried through `sys-locale` (CoreFoundation on macOS, user UI languages on
/// Windows). Unsupported locales are skipped.
pub fn system_language() -> Option<Language> {
    detect_system_language(
        &|key| std::env::var(key).ok(),
        &sys_locale::get_locales().collect::<Vec<_>>(),
    )
}

/// Testable core of [`system_language`].
pub fn detect_system_language(
    env: &dyn Fn(&str) -> Option<String>,
    system_locales: &[String],
) -> Option<Language> {
    for key in ["LC_ALL", "LC_MESSAGES", "LANG"] {
        if let Some(value) = env(key) {
            if let Some(language) = parse_env_locale(&value) {
                return Some(language);
            }
        }
    }
    if let Some(value) = env("LANGUAGE") {
        for part in value.split(':') {
            if let Some(language) = parse_env_locale(part) {
                return Some(language);
            }
        }
    }
    system_locales.iter().find_map(|tag| normalize_locale(tag))
}

fn parse_env_locale(value: &str) -> Option<Language> {
    let value = value.trim();
    if value.is_empty()
        || value == "C"
        || value == "POSIX"
        || value.starts_with("C.")
        || value.starts_with("POSIX.")
    {
        return None;
    }
    normalize_locale(value)
}

/// Resolve the effective UI language from the documented precedence:
/// CLI `--language` > settings > system language > English.
pub fn resolve_language(
    cli: Option<LanguagePreference>,
    setting: Option<Language>,
    system: Option<Language>,
) -> Language {
    match cli {
        Some(LanguagePreference::Fixed(language)) => language,
        // Explicit `--language auto` ignores any saved choice and follows the
        // system language again.
        Some(LanguagePreference::Auto) => system.unwrap_or(Language::En),
        None => setting.or(system).unwrap_or(Language::En),
    }
}

fn raw_catalog(language: Language) -> &'static str {
    match language {
        Language::En => include_str!("../locales/en.json"),
        Language::Zh => include_str!("../locales/zh.json"),
        Language::Ja => include_str!("../locales/ja.json"),
        Language::Ko => include_str!("../locales/ko.json"),
        Language::De => include_str!("../locales/de.json"),
        Language::Fr => include_str!("../locales/fr.json"),
        Language::Es => include_str!("../locales/es.json"),
        Language::It => include_str!("../locales/it.json"),
        Language::Pt => include_str!("../locales/pt.json"),
        Language::Ru => include_str!("../locales/ru.json"),
        Language::Da => include_str!("../locales/da.json"),
        Language::Sv => include_str!("../locales/sv.json"),
        Language::Ro => include_str!("../locales/ro.json"),
    }
}

fn parse_catalog(raw: &str) -> HashMap<String, String> {
    serde_json::from_str(raw).unwrap_or_default()
}

fn load_catalog(language: Language) -> HashMap<String, String> {
    if language == Language::En {
        return english_catalog().clone();
    }
    parse_catalog(raw_catalog(language))
}

fn english_catalog() -> &'static HashMap<String, String> {
    static ENGLISH: OnceLock<HashMap<String, String>> = OnceLock::new();
    ENGLISH.get_or_init(|| parse_catalog(raw_catalog(Language::En)))
}

/// Loaded translations for one language with English fallback.
#[derive(Debug, Clone)]
pub struct Catalog {
    language: Language,
    entries: HashMap<String, String>,
}

impl Default for Catalog {
    fn default() -> Self {
        Self::new(Language::En)
    }
}

impl Catalog {
    /// Load the embedded catalog for `language` (English for `Language::En`).
    pub fn new(language: Language) -> Self {
        let entries = if language == Language::En {
            HashMap::new()
        } else {
            load_catalog(language)
        };
        Self { language, entries }
    }

    /// Language currently selected for this catalog.
    pub fn language(&self) -> Language {
        self.language
    }

    /// Look up `key`, falling back to English when the translation is missing
    /// or empty. A key missing from English returns the key itself.
    pub fn t<'a>(&'a self, key: &'a str) -> &'a str {
        if self.language != Language::En {
            if let Some(value) = self.entries.get(key) {
                if !value.is_empty() {
                    return value;
                }
            }
        }
        english_catalog()
            .get(key)
            .map(String::as_str)
            .filter(|value| !value.is_empty())
            .unwrap_or(key)
    }

    /// Translate `key` and substitute `{name}` placeholders from `args`.
    pub fn tf(&self, key: &str, args: &[(&str, &str)]) -> String {
        interpolate(self.t(key), args)
    }
}

/// Replace `{name}` occurrences in `template` with matching `args` values.
/// Unknown placeholders are left untouched.
pub fn interpolate(template: &str, args: &[(&str, &str)]) -> String {
    if !template.contains('{') {
        return template.to_string();
    }
    let mut output = String::with_capacity(template.len() + 16);
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        output.push_str(&rest[..open]);
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            output.push_str(&rest[open..]);
            return output;
        };
        let name = &after_open[..close];
        if name.is_empty() || name.contains('{') {
            output.push('{');
            rest = after_open;
            continue;
        }
        if let Some((_, value)) = args.iter().find(|(key, _)| *key == name) {
            output.push_str(value);
        } else {
            output.push('{');
            output.push_str(name);
            output.push('}');
        }
        rest = &after_open[close + 1..];
    }
    output.push_str(rest);
    output
}

/// Collect `{name}` placeholder names from a template.
#[allow(dead_code)]
pub fn placeholder_names(template: &str) -> BTreeSet<String> {
    let mut names = BTreeSet::new();
    let mut rest = template;
    while let Some(open) = rest.find('{') {
        let after_open = &rest[open + 1..];
        let Some(close) = after_open.find('}') else {
            break;
        };
        let name = &after_open[..close];
        if !name.is_empty() && !name.contains('{') {
            names.insert(name.to_string());
        }
        rest = &after_open[close + 1..];
    }
    names
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;

    fn with_entries(language: Language, entries: &[(&str, &str)]) -> Catalog {
        Catalog {
            language,
            entries: entries
                .iter()
                .map(|(key, value)| (key.to_string(), value.to_string()))
                .collect(),
        }
    }

    #[test]
    fn exposes_all_thirteen_languages_with_unique_codes_and_native_names() {
        assert_eq!(Language::ALL.len(), 13);
        let mut codes = BTreeSet::new();
        for language in Language::ALL {
            assert!(codes.insert(language.code()), "duplicate code");
            assert!(!language.native_name().is_empty());
        }
        assert_eq!(Language::Zh.native_name(), "中文");
        assert_eq!(Language::Sv.code(), "sv");
    }

    #[test]
    fn parses_locale_tags_and_qt_aliases() {
        assert_eq!(normalize_locale("en"), Some(Language::En));
        assert_eq!(normalize_locale("en-US"), Some(Language::En));
        assert_eq!(normalize_locale("zh-CN"), Some(Language::Zh));
        assert_eq!(normalize_locale("zh-Hans"), Some(Language::Zh));
        assert_eq!(normalize_locale("zh_CN.UTF-8"), Some(Language::Zh));
        assert_eq!(normalize_locale("sv-SE"), Some(Language::Sv));
        assert_eq!(normalize_locale("se"), Some(Language::Sv));
        assert_eq!(normalize_locale("SE"), Some(Language::Sv));
        assert_eq!(normalize_locale("pt_BR"), Some(Language::Pt));
        assert_eq!(normalize_locale("ro-RO"), Some(Language::Ro));
        assert_eq!(normalize_locale("fr_FR@euro"), Some(Language::Fr));
        assert_eq!(normalize_locale("ar-SA"), None);
        assert_eq!(normalize_locale(""), None);
        assert_eq!(normalize_locale("C"), None);
        assert_eq!(Language::parse("ja-JP"), Some(Language::Ja));
        assert_eq!(Language::parse("ko_KR"), Some(Language::Ko));
    }

    #[test]
    fn language_preference_parses_auto_and_codes() {
        assert_eq!(
            LanguagePreference::parse("auto"),
            Some(LanguagePreference::Auto)
        );
        assert_eq!(
            LanguagePreference::parse("AUTO"),
            Some(LanguagePreference::Auto)
        );
        assert_eq!(
            LanguagePreference::parse("zh-CN"),
            Some(LanguagePreference::Fixed(Language::Zh))
        );
        assert_eq!(
            LanguagePreference::parse("se"),
            Some(LanguagePreference::Fixed(Language::Sv))
        );
        assert_eq!(LanguagePreference::parse("klingon"), None);
        let codes = LanguagePreference::supported_codes();
        assert!(codes.contains("auto"));
        assert!(codes.contains("zh"));
        assert!(codes.contains("sv"));
        assert!(!codes.contains("se,"));
    }

    #[test]
    fn english_catalog_parses_and_has_no_empty_values() {
        let english = english_catalog();
        assert!(!english.is_empty(), "en.json should define keys");
        for (key, value) in english {
            assert!(!value.is_empty(), "empty English value for {key}");
        }
    }

    #[test]
    fn all_embedded_catalogs_are_valid_subsets_with_matching_placeholders() {
        let english = english_catalog();
        for language in Language::ALL {
            let raw = raw_catalog(language);
            let entries: HashMap<String, String> =
                serde_json::from_str(raw).unwrap_or_else(|error| {
                    panic!("{} catalog invalid JSON: {error}", language.code())
                });
            for (key, value) in &entries {
                let english_value = english
                    .get(key)
                    .unwrap_or_else(|| panic!("{} defines unknown key {key}", language.code()));
                if language == Language::En {
                    continue;
                }
                assert!(
                    !value.is_empty(),
                    "{} has empty translation for {key}",
                    language.code()
                );
                assert_eq!(
                    placeholder_names(value),
                    placeholder_names(english_value),
                    "{} placeholder mismatch for {key}",
                    language.code()
                );
            }
        }
    }

    #[test]
    fn every_catalog_is_complete_and_available() {
        let english = english_catalog();
        assert!(!english.is_empty());
        for language in Language::ALL {
            if language == Language::En {
                continue;
            }
            let entries = load_catalog(language);
            for key in english.keys() {
                let translated = entries
                    .get(key)
                    .unwrap_or_else(|| panic!("{} missing translation for {key}", language.code()));
                assert!(
                    !translated.is_empty(),
                    "{} has empty translation for {key}",
                    language.code()
                );
            }
        }
        let available = Language::available();
        assert_eq!(available, Language::ALL.to_vec());
    }

    #[test]
    fn missing_or_empty_translation_falls_back_to_english() {
        let catalog = with_entries(
            Language::Zh,
            &[("toolbar.retry", "重试"), ("toolbar.capture", "")],
        );
        assert_eq!(catalog.t("toolbar.retry"), "重试");
        assert_eq!(catalog.t("toolbar.capture"), "Capture");
        assert_eq!(catalog.t("toolbar.paste"), "Paste");
        // A key missing from English returns the key itself.
        assert_eq!(
            catalog.t("definitely.missing.key"),
            "definitely.missing.key"
        );
    }

    #[test]
    fn english_catalog_translation_lookup_returns_english() {
        let catalog = Catalog::new(Language::En);
        assert_eq!(catalog.language(), Language::En);
        assert_eq!(catalog.t("toolbar.retry"), "Retry");
    }

    #[test]
    fn placeholder_interpolation_replaces_known_names_only() {
        let catalog = with_entries(
            Language::Zh,
            &[(
                "banner.reconnecting",
                "正在重连：{error}（{attempts}/{max}）",
            )],
        );
        assert_eq!(
            catalog.tf(
                "banner.reconnecting",
                &[("error", "timeout"), ("attempts", "2"), ("max", "5")]
            ),
            "正在重连：timeout（2/5）"
        );
        assert_eq!(
            interpolate("hello {name} {unknown}", &[("name", "world")]),
            "hello world {unknown}"
        );
        assert_eq!(
            interpolate("no placeholders", &[("a", "b")]),
            "no placeholders"
        );
        assert_eq!(interpolate("broken {", &[]), "broken {");
        assert_eq!(interpolate("{}", &[("", "x")]), "{}");
    }

    #[test]
    fn detects_system_language_from_env_and_locale_list() {
        let empty_env = |_: &str| None;
        let locales = |tags: &[&str]| tags.iter().map(|tag| tag.to_string()).collect::<Vec<_>>();

        assert_eq!(
            detect_system_language(&empty_env, &locales(&["en-US"])),
            Some(Language::En)
        );
        assert_eq!(
            detect_system_language(&empty_env, &locales(&["zh-Hans-CN", "en-US"])),
            Some(Language::Zh)
        );
        assert_eq!(
            detect_system_language(&empty_env, &locales(&["ar-SA", "sv-SE"])),
            Some(Language::Sv)
        );
        assert_eq!(
            detect_system_language(&empty_env, &locales(&["ar-SA"])),
            None
        );
        assert_eq!(detect_system_language(&empty_env, &[]), None);

        // LANG override wins over the OS locale list.
        let env = |key: &str| match key {
            "LANG" => Some("zh_CN.UTF-8".to_string()),
            _ => None,
        };
        assert_eq!(
            detect_system_language(&env, &locales(&["en-US"])),
            Some(Language::Zh)
        );

        // LC_ALL wins over LANG, and C/POSIX are ignored.
        let env = |key: &str| match key {
            "LC_ALL" => Some("fr_FR.UTF-8".to_string()),
            "LANG" => Some("zh_CN.UTF-8".to_string()),
            _ => None,
        };
        assert_eq!(
            detect_system_language(&env, &locales(&["en-US"])),
            Some(Language::Fr)
        );
        let env = |key: &str| match key {
            "LC_ALL" => Some("C.UTF-8".to_string()),
            "LANG" => Some("de_DE.UTF-8".to_string()),
            _ => None,
        };
        assert_eq!(
            detect_system_language(&env, &locales(&["en-US"])),
            Some(Language::De)
        );
    }

    #[test]
    fn resolve_language_priority_cli_settings_system_default() {
        assert_eq!(
            resolve_language(
                Some(LanguagePreference::Fixed(Language::En)),
                Some(Language::Zh),
                Some(Language::Ja)
            ),
            Language::En
        );
        assert_eq!(
            resolve_language(
                Some(LanguagePreference::Auto),
                Some(Language::Zh),
                Some(Language::Ja)
            ),
            Language::Ja
        );
        assert_eq!(
            resolve_language(None, Some(Language::Zh), Some(Language::Ja)),
            Language::Zh
        );
        assert_eq!(
            resolve_language(None, None, Some(Language::Ja)),
            Language::Ja
        );
        assert_eq!(resolve_language(None, None, None), Language::En);
        assert_eq!(
            resolve_language(Some(LanguagePreference::Auto), None, Some(Language::Ko)),
            Language::Ko
        );
    }

    fn scan_source_keys() -> Vec<(String, String, String)> {
        let source_dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
        let mut found = Vec::new();
        let entries = std::fs::read_dir(&source_dir).expect("read src dir");
        for entry in entries {
            let entry = entry.expect("dir entry");
            let path = entry.path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("rs") {
                continue;
            }
            let file_name = path
                .file_name()
                .and_then(|name| name.to_str())
                .unwrap_or_default()
                .to_string();
            // i18n.rs intentionally calls t() with synthetic keys in tests.
            if file_name == "i18n.rs" {
                continue;
            }
            let source = std::fs::read_to_string(&path).expect("read source");
            // Skip trailing `#[cfg(test)] mod tests` blocks.
            let scan = source
                .find("\n#[cfg(test)]\nmod tests {")
                .map(|position| &source[..position])
                .unwrap_or(&source);
            for pattern in [".t(\"", ".tf(\""] {
                let mut rest = scan;
                while let Some(index) = rest.find(pattern) {
                    let after = &rest[index + pattern.len()..];
                    if let Some(end) = after.find('"') {
                        let key = &after[..end];
                        if !key.is_empty() {
                            found.push((file_name.clone(), key.to_string(), pattern.to_string()));
                        }
                        rest = &after[end + 1..];
                    } else {
                        break;
                    }
                }
            }
        }
        found
    }

    #[test]
    fn source_translation_keys_exist_in_english_catalog() {
        let english = english_catalog();
        let keys = scan_source_keys();
        assert!(
            !keys.is_empty(),
            "source scanner should find translation calls"
        );
        for (file, key, call) in keys {
            assert!(
                english.contains_key(&key),
                "{file} uses {call}key) for '{key}' which is missing from en.json"
            );
        }
    }
}
