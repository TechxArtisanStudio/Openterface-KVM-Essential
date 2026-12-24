//! Locale catalog audit for the 13-language UI catalogs.
//!
//! Checks that every locale file exists and parses, mirrors the English key
//! set with non-empty values, covers every `burn.*` key used by the firmware
//! tool, keeps `{placeholder}` sets in sync, is embedded by `i18n.rs`, and
//! that every `burn.*` key referenced from the firmware UI sources exists in
//! the English catalog.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::Path;

use serde_json::{json, Map, Value};

use crate::report::Check;

/// All UI languages supported by the application, in catalog order.
pub const LANGUAGES: [&str; 13] = [
    "en", "zh", "ja", "ko", "de", "fr", "es", "it", "pt", "ru", "da", "sv", "ro",
];

/// Repository-relative directory holding the locale catalogs.
pub const LOCALES_DIR: &str = "crates/app/locales";
/// Repository-relative i18n source that embeds the catalogs.
pub const I18N_SOURCE: &str = "crates/app/src/i18n.rs";
/// Repository-relative sources scanned for `burn.*` key literals.
pub const UI_SOURCES: [&str; 2] = ["crates/app/src/firmware/ui.rs", "crates/app/src/preview.rs"];
/// Core keys that must exist in English even if a reference were removed.
pub const REQUIRED_BURN_KEYS: [&str; 4] = [
    "burn.title",
    "burn.tab.wch",
    "burn.tab.ms",
    "burn.toolbar_tip",
];

/// Extract `{name}` placeholders from a catalog value, sorted so translations
/// may reorder sentence parts.
pub fn extract_placeholders(text: &str) -> Vec<String> {
    let chars: Vec<char> = text.chars().collect();
    let mut placeholders = Vec::new();
    let mut index = 0;
    while index < chars.len() {
        if chars[index] == '{' {
            if let Some(offset) = chars[index + 1..].iter().position(|c| *c == '}') {
                let end = index + 1 + offset;
                let name: String = chars[index + 1..end].iter().collect();
                if !name.is_empty() && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_') {
                    placeholders.push(name);
                    index = end + 1;
                    continue;
                }
            }
        }
        index += 1;
    }
    placeholders.sort();
    placeholders
}

/// Extract string literals that look like `burn.*` translation keys.
pub fn extract_burn_keys(source: &str) -> BTreeSet<String> {
    let bytes = source.as_bytes();
    let mut keys = BTreeSet::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] != b'"' {
            index += 1;
            continue;
        }
        let start = index + 1;
        let mut cursor = start;
        let mut single_line = true;
        while cursor < bytes.len() {
            match bytes[cursor] {
                b'\\' => cursor += 2,
                b'"' => break,
                b'\n' => {
                    single_line = false;
                    break;
                }
                _ => cursor += 1,
            }
        }
        if single_line && cursor < bytes.len() {
            if let Ok(literal) = std::str::from_utf8(&bytes[start..cursor]) {
                if literal.starts_with("burn.")
                    && literal.len() > "burn.".len()
                    && literal
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '_')
                {
                    keys.insert(literal.to_string());
                }
            }
        }
        index = cursor + 1;
    }
    keys
}

fn load_catalog(root: &Path, code: &str) -> Result<BTreeMap<String, String>, String> {
    let path = root.join(LOCALES_DIR).join(format!("{code}.json"));
    let raw = fs::read_to_string(&path).map_err(|error| error.to_string())?;
    let catalog: BTreeMap<String, String> =
        serde_json::from_str(&raw).map_err(|error| error.to_string())?;
    Ok(catalog)
}

fn sorted_difference(left: &BTreeSet<String>, right: &BTreeSet<String>) -> Vec<String> {
    left.difference(right).cloned().collect()
}

fn string_vec(set: &BTreeSet<String>) -> Vec<String> {
    set.iter().cloned().collect()
}

/// Run every locale check against `root`.
pub fn audit_locales(root: &Path) -> Vec<Check> {
    let mut checks = Vec::new();
    let mut catalogs: BTreeMap<&'static str, BTreeMap<String, String>> = BTreeMap::new();
    let mut parse_errors = Vec::new();
    let mut files_evidence = Map::new();
    for code in LANGUAGES {
        match load_catalog(root, code) {
            Ok(catalog) => {
                files_evidence.insert(
                    code.to_string(),
                    json!({
                        "file": format!("{LOCALES_DIR}/{code}.json"),
                        "keys": catalog.len(),
                        "burn_keys": catalog.keys().filter(|key| key.starts_with("burn.")).count(),
                    }),
                );
                catalogs.insert(code, catalog);
            }
            Err(error) => {
                let message = format!("{LOCALES_DIR}/{code}.json: {error}");
                files_evidence.insert(
                    code.to_string(),
                    json!({"file": format!("{LOCALES_DIR}/{code}.json"), "error": error}),
                );
                parse_errors.push(message);
            }
        }
    }
    if parse_errors.is_empty() {
        checks.push(
            Check::pass(
                "locales.files",
                "locales",
                "Locale catalogs present and valid JSON",
                format!(
                    "{} locale catalogs parsed under {LOCALES_DIR}",
                    LANGUAGES.len()
                ),
            )
            .with_evidence(Value::Object(files_evidence)),
        );
    } else {
        checks.push(
            Check::fail(
                "locales.files",
                "locales",
                "Locale catalogs present and valid JSON",
                format!("unusable catalogs: {}", parse_errors.join("; ")),
            )
            .with_evidence(Value::Object(files_evidence)),
        );
    }

    let Some(english) = catalogs.get("en") else {
        let reason = "English catalog is missing or unreadable; cannot compare catalogs";
        checks.push(Check::fail(
            "locales.key_parity",
            "locales",
            "Every language covers all English keys",
            reason,
        ));
        checks.push(Check::fail(
            "locales.burn_keys",
            "locales",
            "Firmware burn.* keys translated in every language",
            reason,
        ));
        checks.push(Check::fail(
            "locales.placeholders",
            "locales",
            "Translation placeholders match English",
            reason,
        ));
        checks.push(i18n_embedding_check(root));
        checks.push(ui_keys_check(root, &BTreeMap::new()));
        return checks;
    };

    checks.push(key_parity_check(&catalogs, english));
    checks.push(burn_keys_check(&catalogs, english));
    checks.push(placeholder_check(&catalogs, english));
    checks.push(i18n_embedding_check(root));
    checks.push(ui_keys_check(root, english));
    checks
}

fn key_parity_check(
    catalogs: &BTreeMap<&'static str, BTreeMap<String, String>>,
    english: &BTreeMap<String, String>,
) -> Check {
    let english_keys: BTreeSet<String> = english.keys().cloned().collect();
    let mut problems = Vec::new();
    let mut evidence = Map::new();
    for code in LANGUAGES {
        if code == "en" {
            continue;
        }
        let Some(catalog) = catalogs.get(code) else {
            continue;
        };
        let keys: BTreeSet<String> = catalog.keys().cloned().collect();
        let missing = sorted_difference(&english_keys, &keys);
        let extra = sorted_difference(&keys, &english_keys);
        let empty: Vec<String> = catalog
            .iter()
            .filter(|(_, value)| value.trim().is_empty())
            .map(|(key, _)| key.clone())
            .collect();
        if !missing.is_empty() || !extra.is_empty() || !empty.is_empty() {
            problems.push(format!(
                "{code}: {} missing, {} extra, {} empty",
                missing.len(),
                extra.len(),
                empty.len()
            ));
        }
        if !missing.is_empty() || !extra.is_empty() || !empty.is_empty() {
            evidence.insert(
                code.to_string(),
                json!({"missing": missing, "extra": extra, "empty": empty}),
            );
        }
    }
    let check = if problems.is_empty() {
        Check::pass(
            "locales.key_parity",
            "locales",
            "Every language covers all English keys",
            format!(
                "{} languages cover all {} English keys with non-empty values",
                LANGUAGES.len(),
                english.len()
            ),
        )
    } else {
        Check::fail(
            "locales.key_parity",
            "locales",
            "Every language covers all English keys",
            format!("catalog drift: {}", problems.join("; ")),
        )
    };
    check.with_evidence(Value::Object(evidence))
}

fn burn_keys_check(
    catalogs: &BTreeMap<&'static str, BTreeMap<String, String>>,
    english: &BTreeMap<String, String>,
) -> Check {
    let burn_keys: BTreeSet<String> = english
        .keys()
        .filter(|key| key.starts_with("burn."))
        .cloned()
        .collect();
    let missing_required: Vec<&str> = REQUIRED_BURN_KEYS
        .iter()
        .filter(|key| {
            english
                .get(**key)
                .map(|value| value.trim().is_empty())
                .unwrap_or(true)
        })
        .copied()
        .collect();
    let mut missing_by_language = Map::new();
    for code in LANGUAGES {
        let Some(catalog) = catalogs.get(code) else {
            continue;
        };
        let missing: Vec<String> = burn_keys
            .iter()
            .filter(|key| {
                catalog
                    .get(*key)
                    .map(|value| value.trim().is_empty())
                    .unwrap_or(true)
            })
            .cloned()
            .collect();
        if !missing.is_empty() {
            missing_by_language.insert(code.to_string(), json!(missing));
        }
    }
    let evidence = json!({
        "burn_key_count": burn_keys.len(),
        "required_keys_missing_in_english": missing_required,
        "missing_by_language": Value::Object(missing_by_language.clone()),
    });
    if burn_keys.is_empty() {
        return Check::fail(
            "locales.burn_keys",
            "locales",
            "Firmware burn.* keys translated in every language",
            "English catalog contains no burn.* keys",
        )
        .with_evidence(evidence);
    }
    if !missing_required.is_empty() {
        return Check::fail(
            "locales.burn_keys",
            "locales",
            "Firmware burn.* keys translated in every language",
            format!(
                "required English keys missing or empty: {}",
                missing_required.join(", ")
            ),
        )
        .with_evidence(evidence);
    }
    if !missing_by_language.is_empty() {
        let detail = missing_by_language
            .iter()
            .map(|(code, missing)| {
                format!(
                    "{code}: {} missing",
                    missing.as_array().map(|items| items.len()).unwrap_or(0)
                )
            })
            .collect::<Vec<_>>()
            .join("; ");
        return Check::fail(
            "locales.burn_keys",
            "locales",
            "Firmware burn.* keys translated in every language",
            format!("untranslated burn.* keys: {detail}"),
        )
        .with_evidence(evidence);
    }
    Check::pass(
        "locales.burn_keys",
        "locales",
        "Firmware burn.* keys translated in every language",
        format!(
            "all {} burn.* keys present and non-empty in all {} languages",
            burn_keys.len(),
            LANGUAGES.len()
        ),
    )
    .with_evidence(evidence)
}

fn placeholder_check(
    catalogs: &BTreeMap<&'static str, BTreeMap<String, String>>,
    english: &BTreeMap<String, String>,
) -> Check {
    let mut checked = 0usize;
    let mut mismatches = Vec::new();
    for code in LANGUAGES {
        if code == "en" {
            continue;
        }
        let Some(catalog) = catalogs.get(code) else {
            continue;
        };
        for (key, english_value) in english {
            let Some(translated) = catalog.get(key) else {
                continue;
            };
            checked += 1;
            let expected = extract_placeholders(english_value);
            let actual = extract_placeholders(translated);
            if expected != actual {
                mismatches.push(json!({
                    "language": code,
                    "key": key,
                    "expected": expected,
                    "actual": actual,
                }));
            }
        }
    }
    let evidence = json!({"checked_entries": checked, "mismatches": mismatches});
    if mismatches.is_empty() {
        Check::pass(
            "locales.placeholders",
            "locales",
            "Translation placeholders match English",
            format!("placeholders match across {checked} translated entries"),
        )
        .with_evidence(evidence)
    } else {
        let detail = mismatches
            .iter()
            .take(5)
            .map(|mismatch| {
                format!(
                    "{}/{}",
                    mismatch["language"].as_str().unwrap_or("?"),
                    mismatch["key"].as_str().unwrap_or("?")
                )
            })
            .collect::<Vec<_>>()
            .join(", ");
        Check::fail(
            "locales.placeholders",
            "locales",
            "Translation placeholders match English",
            format!("{} placeholder mismatches: {detail}", mismatches.len()),
        )
        .with_evidence(evidence)
    }
}

fn i18n_embedding_check(root: &Path) -> Check {
    match fs::read_to_string(root.join(I18N_SOURCE)) {
        Ok(source) => {
            let missing: Vec<&str> = LANGUAGES
                .iter()
                .copied()
                .filter(|code| !source.contains(&format!("../locales/{code}.json")))
                .collect();
            let evidence = json!({"source": I18N_SOURCE, "missing": missing});
            if missing.is_empty() {
                Check::pass(
                    "locales.i18n_embedding",
                    "locales",
                    "i18n.rs embeds every locale catalog",
                    format!(
                        "all {} catalogs referenced via include_str! in {I18N_SOURCE}",
                        LANGUAGES.len()
                    ),
                )
                .with_evidence(evidence)
            } else {
                Check::fail(
                    "locales.i18n_embedding",
                    "locales",
                    "i18n.rs embeds every locale catalog",
                    format!("missing include_str! references: {}", missing.join(", ")),
                )
                .with_evidence(evidence)
            }
        }
        Err(error) => Check::fail(
            "locales.i18n_embedding",
            "locales",
            "i18n.rs embeds every locale catalog",
            format!("cannot read {I18N_SOURCE}: {error}"),
        ),
    }
}

fn ui_keys_check(root: &Path, english: &BTreeMap<String, String>) -> Check {
    let mut used = BTreeSet::new();
    let mut errors = Vec::new();
    for source in UI_SOURCES {
        match fs::read_to_string(root.join(source)) {
            Ok(text) => used.extend(extract_burn_keys(&text)),
            Err(error) => errors.push(format!("{source}: {error}")),
        }
    }
    let missing: Vec<String> = used
        .iter()
        .filter(|key| {
            english
                .get(*key)
                .map(|value| value.trim().is_empty())
                .unwrap_or(true)
        })
        .cloned()
        .collect();
    let evidence = json!({
        "sources": UI_SOURCES,
        "used_key_count": used.len(),
        "used_keys": string_vec(&used),
        "missing_in_english": missing,
    });
    if !errors.is_empty() {
        return Check::fail(
            "locales.ui_keys",
            "locales",
            "Every burn.* key used by the UI exists in English",
            format!("cannot read UI sources: {}", errors.join("; ")),
        )
        .with_evidence(evidence);
    }
    if used.is_empty() {
        return Check::fail(
            "locales.ui_keys",
            "locales",
            "Every burn.* key used by the UI exists in English",
            "no burn.* key literals found in the firmware UI sources",
        )
        .with_evidence(evidence);
    }
    if !missing.is_empty() {
        return Check::fail(
            "locales.ui_keys",
            "locales",
            "Every burn.* key used by the UI exists in English",
            format!(
                "{} UI keys missing from en.json: {}",
                missing.len(),
                missing.join(", ")
            ),
        )
        .with_evidence(evidence);
    }
    Check::pass(
        "locales.ui_keys",
        "locales",
        "Every burn.* key used by the UI exists in English",
        format!(
            "{} burn.* keys referenced in the firmware UI exist in en.json",
            used.len()
        ),
    )
    .with_evidence(evidence)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::report::CheckStatus;
    use std::path::PathBuf;

    fn repo_root() -> PathBuf {
        PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..")
    }

    fn status_of<'a>(checks: &'a [Check], id: &str) -> &'a Check {
        checks
            .iter()
            .find(|check| check.id == id)
            .unwrap_or_else(|| panic!("missing check {id}"))
    }

    #[test]
    fn placeholders_are_extracted_sorted_and_validated() {
        assert_eq!(extract_placeholders("plain text"), Vec::<String>::new());
        assert_eq!(
            extract_placeholders("{b} then {a} then {b}"),
            vec!["a".to_string(), "b".to_string(), "b".to_string()]
        );
        assert_eq!(
            extract_placeholders("empty {}, invalid {not valid}, {123}_x"),
            vec!["123".to_string()]
        );
        assert_eq!(extract_placeholders("{unclosed"), Vec::<String>::new());
    }

    #[test]
    fn burn_keys_are_extracted_from_string_literals() {
        let source = r#"
            i18n.t("burn.title");
            let key = "burn.wch.flash_failed";
            format!("burn.{}", suffix);
            let other = "not.burn.key";
        "#;
        let keys = extract_burn_keys(source);
        assert!(keys.contains("burn.title"));
        assert!(keys.contains("burn.wch.flash_failed"));
        assert!(!keys.contains("burn."));
        assert!(!keys.contains("not.burn.key"));
    }

    #[test]
    fn repository_locales_pass_every_check() {
        let checks = audit_locales(&repo_root());
        assert_eq!(
            checks.len(),
            6,
            "all locale checks should be produced: {checks:#?}"
        );
        for check in &checks {
            assert_eq!(
                check.status,
                CheckStatus::Pass,
                "{} failed: {}",
                check.id,
                check.detail
            );
        }
        let burn = status_of(&checks, "locales.burn_keys");
        assert_eq!(burn.evidence.as_ref().unwrap()["burn_key_count"], json!(89));
    }

    #[test]
    fn missing_translation_and_bad_placeholder_are_detected() {
        let root = std::env::temp_dir().join(format!(
            "openterface-mcp-verify-locales-{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&root);
        let locales_dir = root.join(LOCALES_DIR);
        fs::create_dir_all(&locales_dir).unwrap();
        for code in LANGUAGES {
            let source = repo_root().join(LOCALES_DIR).join(format!("{code}.json"));
            let text = fs::read_to_string(source).unwrap();
            fs::write(locales_dir.join(format!("{code}.json")), text).unwrap();
        }
        // zh.json: drop one burn key and break a placeholder.
        let zh_path = locales_dir.join("zh.json");
        let mut zh: Value = serde_json::from_str(&fs::read_to_string(&zh_path).unwrap()).unwrap();
        zh.as_object_mut().unwrap().remove("burn.title");
        zh["burn.wch.scan_found"] = Value::String("found without placeholder".to_string());
        fs::write(&zh_path, serde_json::to_string_pretty(&zh).unwrap()).unwrap();

        let checks = audit_locales(&root);
        let burn = status_of(&checks, "locales.burn_keys");
        assert_eq!(burn.status, CheckStatus::Fail);
        assert!(burn.detail.contains("zh"));
        let parity = status_of(&checks, "locales.key_parity");
        assert_eq!(parity.status, CheckStatus::Fail);
        let placeholders = status_of(&checks, "locales.placeholders");
        assert_eq!(placeholders.status, CheckStatus::Fail);
        assert!(placeholders.detail.contains("burn.wch.scan_found"));
        // Missing i18n.rs / UI sources in the temp root fail those checks.
        assert_eq!(
            status_of(&checks, "locales.i18n_embedding").status,
            CheckStatus::Fail
        );
        let _ = fs::remove_dir_all(&root);
    }
}
