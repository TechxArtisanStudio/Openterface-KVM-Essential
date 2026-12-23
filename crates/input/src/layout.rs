//! Target keyboard layout engine (multi-language layouts + Host Paste steps).
//!
//! A [`KeyboardLayout`] describes how a *target* operating system's keyboard
//! layout maps logical keys and characters to HID usage codes and the
//! Shift/AltGr modifiers needed to produce a character. Layouts are loaded
//! from Qt-JSON-compatible files (`key_map`, `char_mapping`, `unicode_map`,
//! `need_shift_keys`, `need_altgr_keys`): the built-in catalog embeds the
//! assets in `crates/input/assets/keyboards/`, and [`LayoutCatalog`] can merge
//! user-provided layouts from `<config>/keyboards/*.json` (same file stem /
//! id overrides the built-in layout).
//!
//! The parser is deliberately tolerant of the naming differences found in Qt
//! layouts (`Key_A` vs `key_Dead_Acute`, `Shift+Key_A`, `AltGr+Key_E`,
//! `U+XXXX` references into `unicode_map`, step arrays for dead-key
//! sequences, JIS names like `Key_Yen`/`Key_Henkan`/`Key_Muhenkan`). Entries
//! with unknown keys or malformed values are skipped and recorded in
//! [`KeyboardLayout::warnings`] instead of failing the whole file.
//!
//! No egui/window dependency lives here: the module is pure data + lookup so
//! it can be unit-tested offline and reused by the router and paste planner.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

use openterface_kvm_essential_core::input::modifiers;
use serde_json::Value;

/// Layout id of the built-in US QWERTY layout (the default target layout).
pub const DEFAULT_LAYOUT_ID: &str = "qwerty_us";

/// Embedded built-in layouts, keyed by layout id (file stem, matching the Qt
/// layout file names so custom files can override them by name).
const BUILTIN_LAYOUTS: [(&str, &str); 14] = [
    (
        "azerty_be",
        include_str!("../assets/keyboards/azerty_be.json"),
    ),
    (
        "azerty_ch_fr",
        include_str!("../assets/keyboards/azerty_ch_fr.json"),
    ),
    (
        "azerty_fr",
        include_str!("../assets/keyboards/azerty_fr.json"),
    ),
    (
        "japanese",
        include_str!("../assets/keyboards/japanese.json"),
    ),
    (
        "qwerty_dk",
        include_str!("../assets/keyboards/qwerty_dk.json"),
    ),
    (
        "qwerty_es",
        include_str!("../assets/keyboards/qwerty_es.json"),
    ),
    (
        "qwerty_fi",
        include_str!("../assets/keyboards/qwerty_fi.json"),
    ),
    (
        "qwerty_it",
        include_str!("../assets/keyboards/qwerty_it.json"),
    ),
    (
        "qwerty_no",
        include_str!("../assets/keyboards/qwerty_no.json"),
    ),
    (
        "qwerty_se",
        include_str!("../assets/keyboards/qwerty_se.json"),
    ),
    (
        "qwerty_uk",
        include_str!("../assets/keyboards/qwerty_uk.json"),
    ),
    (
        "qwerty_us",
        include_str!("../assets/keyboards/qwerty_us.json"),
    ),
    (
        "qwertz_ch",
        include_str!("../assets/keyboards/qwertz_ch.json"),
    ),
    (
        "qwertz_de",
        include_str!("../assets/keyboards/qwertz_de.json"),
    ),
];

/// Host-side modifier state used to decide between character mapping and
/// `key_map` shortcut lookup.
///
/// Ctrl/Alt/GUI held together with a key is treated as a host shortcut: the
/// target layout `key_map` resolves the key without adding character-level
/// Shift/AltGr modifiers (the host modifier bits themselves are synchronized
/// separately by the router).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct HostModifiers {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub gui: bool,
}

impl HostModifiers {
    pub const NONE: Self = Self {
        ctrl: false,
        shift: false,
        alt: false,
        gui: false,
    };

    /// True when the host has Ctrl/Alt/GUI held (shortcut), so character
    /// Shift/AltGr derivation must be skipped.
    pub fn is_shortcut(self) -> bool {
        self.ctrl || self.alt || self.gui
    }

    /// Modifier bitmask using the left-hand physical modifier bits
    /// (`modifiers::LCTRL`/`LSHIFT`/`LALT`/`LGUI`), matching
    /// `router::ModifierSnapshot::bits`.
    pub fn bits(self) -> u8 {
        let mut bits = modifiers::NONE;
        if self.ctrl {
            bits |= modifiers::LCTRL;
        }
        if self.shift {
            bits |= modifiers::LSHIFT;
        }
        if self.alt {
            bits |= modifiers::LALT;
        }
        if self.gui {
            bits |= modifiers::LGUI;
        }
        bits
    }
}

/// One step of a character's key sequence as parsed from `char_mapping`
/// (e.g. `Shift+Key_Dead_Diaeresis` or `Key_E`).
///
/// `key_name` is normalized to lower-case with a `key_` prefix
/// (`key_a`, `key_dead_acute`) or a canonical Unicode reference (`u+20ac`) for
/// entries that go through `unicode_map`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyStep {
    pub key_name: String,
    pub shift: bool,
    pub altgr: bool,
}

/// A resolved key press: target HID usage plus injected modifier bits
/// (`modifiers::LSHIFT` / `modifiers::RALT`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ResolvedStep {
    pub usage: u8,
    pub modifiers: u8,
}

/// Inline capacity for [`ResolvedSteps`] (built-in layouts use at most two
/// steps per character; dead-key fallbacks beyond this spill to a `Vec`).
const INLINE_RESOLVED_STEPS: usize = 4;

/// Ordered key steps for one character, stored inline for up to
/// [`INLINE_RESOLVED_STEPS`] steps so layout resolution does not allocate on
/// the input hot path.
#[derive(Debug, Clone)]
pub struct ResolvedSteps {
    inline: [ResolvedStep; INLINE_RESOLVED_STEPS],
    len: u8,
    extra: Option<Vec<ResolvedStep>>,
}

impl ResolvedSteps {
    const EMPTY_STEP: ResolvedStep = ResolvedStep {
        usage: 0,
        modifiers: 0,
    };

    fn inline(steps: [ResolvedStep; INLINE_RESOLVED_STEPS], len: usize) -> Self {
        Self {
            inline: steps,
            len: len as u8,
            extra: None,
        }
    }

    pub(crate) fn single(step: ResolvedStep) -> Self {
        let mut inline = [Self::EMPTY_STEP; INLINE_RESOLVED_STEPS];
        inline[0] = step;
        Self::inline(inline, 1)
    }

    fn from_vec(steps: Vec<ResolvedStep>) -> Self {
        Self {
            inline: [Self::EMPTY_STEP; INLINE_RESOLVED_STEPS],
            len: 0,
            extra: Some(steps),
        }
    }

    pub fn as_slice(&self) -> &[ResolvedStep] {
        match &self.extra {
            Some(steps) => steps,
            None => &self.inline[..usize::from(self.len)],
        }
    }

    pub fn len(&self) -> usize {
        self.as_slice().len()
    }

    pub fn is_empty(&self) -> bool {
        self.as_slice().is_empty()
    }

    pub fn iter(&self) -> std::slice::Iter<'_, ResolvedStep> {
        self.as_slice().iter()
    }
}

impl Deref for ResolvedSteps {
    type Target = [ResolvedStep];

    fn deref(&self) -> &Self::Target {
        self.as_slice()
    }
}

impl PartialEq for ResolvedSteps {
    fn eq(&self, other: &Self) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl Eq for ResolvedSteps {}

impl PartialEq<Vec<ResolvedStep>> for ResolvedSteps {
    fn eq(&self, other: &Vec<ResolvedStep>) -> bool {
        self.as_slice() == other.as_slice()
    }
}

impl PartialEq<[ResolvedStep]> for ResolvedSteps {
    fn eq(&self, other: &[ResolvedStep]) -> bool {
        self.as_slice() == other
    }
}

impl<'a> IntoIterator for &'a ResolvedSteps {
    type Item = &'a ResolvedStep;
    type IntoIter = std::slice::Iter<'a, ResolvedStep>;

    fn into_iter(self) -> Self::IntoIter {
        self.as_slice().iter()
    }
}

/// One target keyboard layout.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyboardLayout {
    pub id: String,
    pub name: String,
    pub right_to_left: bool,
    /// Normalized logical key name (`key_a`, `key_dead_acute`, ...) → HID usage.
    pub key_map: HashMap<String, u8>,
    /// Character → ordered key steps (single key or dead-key sequence).
    pub char_mapping: HashMap<char, Vec<KeyStep>>,
    /// Character (parsed from `U+XXXX`) → HID usage.
    pub unicode_map: HashMap<char, u8>,
    pub need_shift_keys: HashSet<char>,
    pub need_altgr_keys: HashSet<char>,
    /// Non-fatal parse diagnostics (unknown key names, malformed entries...).
    pub warnings: Vec<String>,
}

/// Errors that make a whole layout file unusable.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum LayoutError {
    #[error("invalid layout JSON: {0}")]
    Json(String),
}

/// A user layout file that could not be loaded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LayoutFileError {
    pub path: PathBuf,
    pub error: String,
}

/// Outcome of scanning a user layout directory.
#[derive(Debug, Default, Clone)]
pub struct LayoutLoadReport {
    /// Successfully parsed layouts in file-name order (later duplicates win
    /// when merged into a catalog).
    pub layouts: Vec<KeyboardLayout>,
    /// Layout ids that were loaded (same order as `layouts`).
    pub loaded_ids: Vec<String>,
    /// Non-fatal warnings, prefixed with the layout id.
    pub warnings: Vec<String>,
    /// Files that failed to read or parse; they are skipped without
    /// preventing other layouts from loading.
    pub errors: Vec<LayoutFileError>,
}

impl KeyboardLayout {
    /// Resolve a logical key name directly through `key_map`.
    pub fn key_usage(&self, key_name: &str) -> Option<u8> {
        let trimmed = key_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(ch) = parse_unicode_ref(trimmed) {
            return self.unicode_map.get(&ch).copied();
        }
        with_normalized_key_name(trimmed, |normalized| {
            lookup_key_usage_in(&self.key_map, normalized)
        })
    }

    /// Modifier bits required for a character because it lives in
    /// `need_shift_keys` / `need_altgr_keys`.
    pub fn modifier_bits_for_char(&self, c: char) -> u8 {
        let mut bits = modifiers::NONE;
        if self.need_shift_keys.contains(&c) {
            bits |= modifiers::LSHIFT;
        }
        if self.need_altgr_keys.contains(&c) {
            bits |= modifiers::RALT;
        }
        bits
    }

    /// Resolve a list of parsed key steps using only the step flags.
    ///
    /// Character-level `need_shift_keys`/`need_altgr_keys` modifiers are not
    /// applied here; [`Self::steps_for_char`] merges them.
    pub fn resolve_steps(&self, steps: &[KeyStep]) -> Option<Vec<ResolvedStep>> {
        if steps.is_empty() {
            return None;
        }
        let mut resolved = Vec::with_capacity(steps.len());
        for step in steps {
            resolved.push(self.resolve_step(step, modifiers::NONE)?);
        }
        Some(resolved)
    }

    /// Resolve the character `c` into the target key steps needed to type it
    /// on this layout. Returns `None` when the character is not mapped.
    ///
    /// `char_mapping` is authoritative; when it has no entry, `unicode_map`
    /// is used as a direct fallback. The result includes the character-level
    /// Shift/AltGr modifiers derived from `need_shift_keys` /
    /// `need_altgr_keys` merged with any `Shift+`/`AltGr+` step prefixes.
    ///
    /// The common one/two-step case is stored inline in [`ResolvedSteps`] and
    /// performs no heap allocation.
    pub fn steps_for_char(&self, c: char) -> Option<ResolvedSteps> {
        let char_mods = self.modifier_bits_for_char(c);
        if let Some(steps) = self.char_mapping.get(&c) {
            if steps.is_empty() {
                return None;
            }
            if steps.len() <= INLINE_RESOLVED_STEPS {
                let mut inline = [ResolvedSteps::EMPTY_STEP; INLINE_RESOLVED_STEPS];
                for (slot, step) in inline.iter_mut().zip(steps) {
                    *slot = self.resolve_step(step, char_mods)?;
                }
                return Some(ResolvedSteps::inline(inline, steps.len()));
            }
            let mut resolved = Vec::with_capacity(steps.len());
            for step in steps {
                resolved.push(self.resolve_step(step, char_mods)?);
            }
            return Some(ResolvedSteps::from_vec(resolved));
        }
        let usage = *self.unicode_map.get(&c)?;
        Some(ResolvedSteps::single(ResolvedStep {
            usage,
            modifiers: char_mods,
        }))
    }

    /// Resolve `c` only when it maps to exactly one key step, without
    /// allocating or materializing the full step list.
    pub fn single_step_for_char(&self, c: char) -> Option<ResolvedStep> {
        let char_mods = self.modifier_bits_for_char(c);
        if let Some(steps) = self.char_mapping.get(&c) {
            if steps.len() != 1 {
                return None;
            }
            return self.resolve_step(&steps[0], char_mods);
        }
        let usage = *self.unicode_map.get(&c)?;
        Some(ResolvedStep {
            usage,
            modifiers: char_mods,
        })
    }

    /// True when [`Self::steps_for_char`] can produce `c`.
    pub fn has_char(&self, c: char) -> bool {
        self.steps_for_char(c).is_some()
    }

    /// Resolve a logical key press (e.g. `Key_Y`, `Key_Henkan`, `key_dead_acute`,
    /// `Key_At`) to a target usage and injected modifiers.
    ///
    /// * Host shortcuts (Ctrl/Alt/GUI held) always use `key_map` and never add
    ///   character Shift/AltGr.
    /// * Otherwise, if the key name corresponds to a character (letter, digit,
    ///   punctuation, accented key, `Key_Yen`...), the character's mapping is
    ///   used so target Shift/AltGr are derived from the layout's tables.
    /// * Keys without a character (arrows, F-keys, dead keys, Henkan/Muhenkan)
    ///   fall back to `key_map`.
    pub fn usage_for_logical_key(
        &self,
        key_name: &str,
        host_modifiers: HostModifiers,
    ) -> Option<ResolvedStep> {
        let trimmed = key_name.trim();
        if trimmed.is_empty() {
            return None;
        }
        if let Some(ch) = parse_unicode_ref(trimmed) {
            return self.single_step_for_char(ch);
        }
        with_normalized_key_name(trimmed, |normalized| {
            if !host_modifiers.is_shortcut() {
                if let Some(ch) = char_for_normalized_key(normalized) {
                    if let Some(step) = self.single_step_for_char(ch) {
                        return Some(step);
                    }
                }
            }
            let usage = lookup_key_usage_in(&self.key_map, normalized)?;
            Some(ResolvedStep {
                usage,
                modifiers: modifiers::NONE,
            })
        })
    }

    fn resolve_step(&self, step: &KeyStep, char_mods: u8) -> Option<ResolvedStep> {
        let usage = if let Some(ch) = parse_unicode_ref(&step.key_name) {
            *self.unicode_map.get(&ch)?
        } else {
            lookup_key_usage_in(&self.key_map, &step.key_name)?
        };
        let mut bits = char_mods;
        if step.shift {
            bits |= modifiers::LSHIFT;
        }
        if step.altgr {
            bits |= modifiers::RALT;
        }
        Some(ResolvedStep {
            usage,
            modifiers: bits,
        })
    }
}

/// The built-in default (`qwerty_us`) layout, parsed once.
pub fn builtin_default_layout() -> &'static KeyboardLayout {
    static DEFAULT: OnceLock<KeyboardLayout> = OnceLock::new();
    DEFAULT.get_or_init(|| {
        parse_layout_json(
            DEFAULT_LAYOUT_ID,
            include_str!("../assets/keyboards/qwerty_us.json"),
        )
        .expect("built-in qwerty_us layout must parse")
    })
}

/// Catalog of available target layouts keyed by id.
#[derive(Debug, Clone)]
pub struct LayoutCatalog {
    layouts: BTreeMap<String, KeyboardLayout>,
}

impl Default for LayoutCatalog {
    fn default() -> Self {
        Self::builtin()
    }
}

impl LayoutCatalog {
    /// Build the catalog from the layouts embedded in the binary.
    pub fn builtin() -> Self {
        let mut layouts = BTreeMap::new();
        for (id, json) in BUILTIN_LAYOUTS {
            let layout = parse_layout_json(id, json)
                .unwrap_or_else(|err| panic!("built-in layout {id} must parse: {err}"));
            layouts.insert(id.to_string(), layout);
        }
        Self { layouts }
    }

    /// Empty catalog (useful for tests with custom layouts only).
    pub fn empty() -> Self {
        Self {
            layouts: BTreeMap::new(),
        }
    }

    pub fn insert(&mut self, layout: KeyboardLayout) -> Option<KeyboardLayout> {
        self.layouts.insert(layout.id.clone(), layout)
    }

    pub fn get(&self, id: &str) -> Option<&KeyboardLayout> {
        self.layouts.get(id)
    }

    pub fn contains(&self, id: &str) -> bool {
        self.layouts.contains_key(id)
    }

    pub fn len(&self) -> usize {
        self.layouts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.layouts.is_empty()
    }

    /// Layout ids in sorted order.
    pub fn ids(&self) -> impl Iterator<Item = &str> + '_ {
        self.layouts.keys().map(String::as_str)
    }

    pub fn layouts(&self) -> impl Iterator<Item = &KeyboardLayout> + '_ {
        self.layouts.values()
    }

    /// Default layout (`qwerty_us`), falling back to the first available one.
    pub fn default_layout(&self) -> &KeyboardLayout {
        self.layouts
            .get(DEFAULT_LAYOUT_ID)
            .or_else(|| self.layouts.values().next())
            .expect("layout catalog must contain at least one layout")
    }

    /// The layout for `id`, or the default layout when `id` is unknown.
    pub fn get_or_default(&self, id: &str) -> &KeyboardLayout {
        self.get(id).unwrap_or_else(|| self.default_layout())
    }

    /// Merge `*.json` layouts from `dir`, overriding built-ins with the same
    /// id. Bad files are reported and skipped.
    pub fn load_from_dir(&mut self, dir: &Path) -> LayoutLoadReport {
        let report = load_layouts_from_dir(dir);
        for layout in &report.layouts {
            self.layouts.insert(layout.id.clone(), layout.clone());
        }
        report
    }
}

/// Parse one Qt-JSON-compatible layout. `id` is usually the file stem.
///
/// Invalid JSON syntax or a non-object root returns [`LayoutError::Json`].
/// Per-entry problems are skipped and recorded in `KeyboardLayout::warnings`.
pub fn parse_layout_json(id: &str, json: &str) -> Result<KeyboardLayout, LayoutError> {
    if id.trim().is_empty() {
        return Err(LayoutError::Json("layout id must not be empty".into()));
    }
    let root: Value =
        serde_json::from_str(json).map_err(|err| LayoutError::Json(err.to_string()))?;
    let Some(obj) = root.as_object() else {
        return Err(LayoutError::Json("root must be a JSON object".into()));
    };

    let mut warnings = Vec::new();

    let name = obj
        .get("name")
        .and_then(Value::as_str)
        .filter(|name| !name.trim().is_empty())
        .unwrap_or(id)
        .to_string();
    let right_to_left = obj
        .get("right_to_left")
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // key_map: logical key name -> target HID usage.
    let mut key_map = HashMap::new();
    match obj.get("key_map") {
        Some(Value::Object(map)) => {
            for (raw_name, raw_usage) in map {
                if raw_name.trim().is_empty() {
                    warnings.push("key_map: empty key name skipped".into());
                    continue;
                }
                let normalized = normalize_key_name(raw_name);
                match parse_usage(raw_usage) {
                    Some(usage) => {
                        if let Some(previous) = key_map.insert(normalized.clone(), usage) {
                            if previous != usage {
                                warnings.push(format!(
                                    "key_map: '{raw_name}' overrides a different usage for '{normalized}' (0x{previous:02X} -> 0x{usage:02X})"
                                ));
                            }
                        }
                    }
                    None => {
                        warnings.push(format!("key_map: invalid usage for '{raw_name}' skipped"))
                    }
                }
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => warnings.push("key_map is not an object; ignored".into()),
    }

    // unicode_map: "U+XXXX" -> target HID usage.
    let mut unicode_map = HashMap::new();
    match obj.get("unicode_map") {
        Some(Value::Object(map)) => {
            for (raw_key, raw_usage) in map {
                let Some(ch) = parse_unicode_ref(raw_key) else {
                    warnings.push(format!(
                        "unicode_map: invalid code point '{raw_key}' skipped"
                    ));
                    continue;
                };
                match parse_usage(raw_usage) {
                    Some(usage) => {
                        if let Some(previous) = unicode_map.insert(ch, usage) {
                            if previous != usage {
                                warnings.push(format!(
                                    "unicode_map: '{raw_key}' overrides a different usage (0x{previous:02X} -> 0x{usage:02X})"
                                ));
                            }
                        }
                    }
                    None => warnings.push(format!(
                        "unicode_map: invalid usage for '{raw_key}' skipped"
                    )),
                }
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => warnings.push("unicode_map is not an object; ignored".into()),
    }

    let need_shift_keys = parse_char_set(obj, "need_shift_keys", &mut warnings);
    let need_altgr_keys = parse_char_set(obj, "need_altgr_keys", &mut warnings);

    // char_mapping: character -> key step string or step array.
    let mut char_mapping = HashMap::new();
    match obj.get("char_mapping") {
        Some(Value::Object(map)) => {
            for (raw_char, raw_value) in map {
                let mut chars = raw_char.chars();
                let Some(ch) = (match (chars.next(), chars.next()) {
                    (Some(ch), None) => Some(ch),
                    _ => None,
                }) else {
                    warnings.push(format!(
                        "char_mapping: key '{raw_char}' is not a single character; skipped"
                    ));
                    continue;
                };
                let raw_steps: Vec<&str> = match raw_value {
                    Value::String(step) => vec![step.as_str()],
                    Value::Array(items) => {
                        let mut steps = Vec::with_capacity(items.len());
                        let mut valid = true;
                        for item in items {
                            match item.as_str() {
                                Some(step) => steps.push(step),
                                None => {
                                    valid = false;
                                    break;
                                }
                            }
                        }
                        if !valid {
                            warnings
                                .push(format!("char_mapping[{ch:?}]: non-string key step skipped"));
                            continue;
                        }
                        steps
                    }
                    _ => {
                        warnings.push(format!(
                            "char_mapping[{ch:?}]: value must be a string or string array; skipped"
                        ));
                        continue;
                    }
                };
                if raw_steps.is_empty() {
                    warnings.push(format!("char_mapping[{ch:?}]: empty step list; skipped"));
                    continue;
                }
                let mut steps = Vec::with_capacity(raw_steps.len());
                let mut valid = true;
                for raw_step in raw_steps {
                    match parse_step(raw_step) {
                        Ok(step) => {
                            if !step_resolves_in(&key_map, &unicode_map, &step) {
                                warnings.push(format!(
                                    "char_mapping[{ch:?}]: unknown key '{}' in '{raw_step}'; entry skipped",
                                    step.key_name
                                ));
                                valid = false;
                                break;
                            }
                            steps.push(step);
                        }
                        Err(err) => {
                            warnings.push(format!("char_mapping[{ch:?}]: {err}; entry skipped"));
                            valid = false;
                            break;
                        }
                    }
                }
                if valid {
                    char_mapping.insert(ch, steps);
                }
            }
        }
        Some(Value::Null) | None => {}
        Some(_) => warnings.push("char_mapping is not an object; ignored".into()),
    }

    Ok(KeyboardLayout {
        id: id.to_string(),
        name,
        right_to_left,
        key_map,
        char_mapping,
        unicode_map,
        need_shift_keys,
        need_altgr_keys,
        warnings,
    })
}

/// Scan `dir` for `*.json` layout files.
///
/// A missing directory is not an error (returns an empty report). Files that
/// fail to read or parse are collected in [`LayoutLoadReport::errors`] and
/// skipped; non-JSON files are ignored.
pub fn load_layouts_from_dir(dir: &Path) -> LayoutLoadReport {
    let mut report = LayoutLoadReport::default();
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return report,
        Err(err) => {
            report.errors.push(LayoutFileError {
                path: dir.to_path_buf(),
                error: format!("cannot read layout directory: {err}"),
            });
            return report;
        }
    };

    let mut paths: Vec<PathBuf> = entries
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    paths.sort();

    let mut seen = HashSet::new();
    for path in paths {
        if !path.is_file() {
            continue;
        }
        let is_json = path
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("json"));
        if !is_json {
            continue;
        }
        let Some(id) = path
            .file_stem()
            .and_then(|stem| stem.to_str())
            .filter(|stem| !stem.trim().is_empty())
            .map(str::to_string)
        else {
            report.errors.push(LayoutFileError {
                path,
                error: "layout file has no usable file stem".into(),
            });
            continue;
        };
        let content = match std::fs::read_to_string(&path) {
            Ok(content) => content,
            Err(err) => {
                report.errors.push(LayoutFileError {
                    path,
                    error: format!("cannot read layout file: {err}"),
                });
                continue;
            }
        };
        match parse_layout_json(&id, &content) {
            Ok(layout) => {
                if !seen.insert(id.clone()) {
                    report
                        .warnings
                        .push(format!("{id}: duplicate layout id; later file wins"));
                }
                report
                    .warnings
                    .extend(layout.warnings.iter().map(|w| format!("{id}: {w}")));
                report.loaded_ids.push(id);
                report.layouts.push(layout);
            }
            Err(err) => report.errors.push(LayoutFileError {
                path,
                error: err.to_string(),
            }),
        }
    }
    report
}

/// Normalize a layout key name: trim, lower-case, and ensure a `key_` prefix.
///
/// `Key_A` / `key_a` / `A` all become `key_a`; `key_Dead_Acute` becomes
/// `key_dead_acute`. Unicode references (`U+XXXX`) are lower-cased as-is.
pub fn normalize_key_name(raw: &str) -> String {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if lower.starts_with("u+") || lower.starts_with("key_") {
        lower
    } else {
        format!("key_{lower}")
    }
}

/// Run `f` with the normalized key name, avoiding a heap allocation for the
/// common short ASCII names by formatting into a stack buffer.
fn with_normalized_key_name<R>(raw: &str, f: impl FnOnce(&str) -> R) -> R {
    const BUFFER: usize = 64;
    let trimmed = raw.trim();
    let already_prefixed = starts_with_ignore_ascii_case(trimmed, b"u+")
        || starts_with_ignore_ascii_case(trimmed, b"key_");
    let prefix_len = usize::from(!already_prefixed) * 4;
    let total = prefix_len + trimmed.len();
    if trimmed.is_ascii() && total <= BUFFER {
        let mut buffer = [0u8; BUFFER];
        if !already_prefixed {
            buffer[..4].copy_from_slice(b"key_");
        }
        for (slot, byte) in buffer[prefix_len..total].iter_mut().zip(trimmed.bytes()) {
            *slot = byte.to_ascii_lowercase();
        }
        f(std::str::from_utf8(&buffer[..total]).expect("ASCII key name"))
    } else {
        let normalized = normalize_key_name(raw);
        f(&normalized)
    }
}

fn starts_with_ignore_ascii_case(text: &str, prefix: &[u8]) -> bool {
    text.len() >= prefix.len() && text.as_bytes()[..prefix.len()].eq_ignore_ascii_case(prefix)
}

fn parse_unicode_ref(raw: &str) -> Option<char> {
    let trimmed = raw.trim();
    let bytes = trimmed.as_bytes();
    if bytes.len() < 2 || !bytes[0].eq_ignore_ascii_case(&b'u') || bytes[1] != b'+' {
        return None;
    }
    let hex = &trimmed[2..];
    if hex.is_empty() || hex.len() > 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    let code = u32::from_str_radix(hex, 16).ok()?;
    char::from_u32(code)
}

fn parse_usage(value: &Value) -> Option<u8> {
    match value {
        Value::String(text) => {
            let trimmed = text.trim();
            if let Some(hex) = trimmed
                .strip_prefix("0x")
                .or_else(|| trimmed.strip_prefix("0X"))
            {
                u8::from_str_radix(hex, 16).ok()
            } else {
                trimmed.parse::<u8>().ok()
            }
        }
        Value::Number(number) => number.as_u64().and_then(|n| u8::try_from(n).ok()),
        _ => None,
    }
}

fn parse_step(raw: &str) -> Result<KeyStep, String> {
    let mut rest = raw.trim();
    if rest.is_empty() {
        return Err("empty key step".into());
    }
    let mut shift = false;
    let mut altgr = false;
    loop {
        let lower = rest.to_ascii_lowercase();
        if lower.starts_with("shift+") {
            shift = true;
            rest = rest[6..].trim_start();
        } else if lower.starts_with("altgr+") {
            altgr = true;
            rest = rest[6..].trim_start();
        } else {
            break;
        }
    }
    if rest.is_empty() {
        return Err(format!("missing key name in step '{raw}'"));
    }
    if rest.to_ascii_lowercase().starts_with("u+") {
        let Some(ch) = parse_unicode_ref(rest) else {
            return Err(format!("invalid unicode reference '{rest}'"));
        };
        return Ok(KeyStep {
            key_name: format!("u+{:04x}", ch as u32),
            shift,
            altgr,
        });
    }
    Ok(KeyStep {
        key_name: normalize_key_name(rest),
        shift,
        altgr,
    })
}

fn parse_char_set(
    obj: &serde_json::Map<String, Value>,
    field: &str,
    warnings: &mut Vec<String>,
) -> HashSet<char> {
    let mut set = HashSet::new();
    match obj.get(field) {
        Some(Value::Array(items)) => {
            for item in items {
                match item.as_str() {
                    Some(text) => {
                        let mut chars = text.chars();
                        match (chars.next(), chars.next()) {
                            (Some(ch), None) => {
                                set.insert(ch);
                            }
                            _ => warnings.push(format!(
                                "{field}: '{text}' is not a single character; skipped"
                            )),
                        }
                    }
                    None => warnings.push(format!("{field}: non-string entry skipped")),
                }
            }
        }
        Some(Value::String(text)) => {
            // Tolerate a single-string value by treating its characters as entries.
            set.extend(text.chars());
        }
        Some(Value::Null) | None => {}
        Some(_) => warnings.push(format!("{field} is not an array; ignored")),
    }
    set
}

fn step_resolves_in(
    key_map: &HashMap<String, u8>,
    unicode_map: &HashMap<char, u8>,
    step: &KeyStep,
) -> bool {
    if let Some(ch) = parse_unicode_ref(&step.key_name) {
        unicode_map.contains_key(&ch)
    } else {
        lookup_key_usage_in(key_map, &step.key_name).is_some()
    }
}

fn lookup_key_usage_in(key_map: &HashMap<String, u8>, normalized: &str) -> Option<u8> {
    if let Some(usage) = key_map.get(normalized) {
        return Some(*usage);
    }
    let alias = match normalized {
        "key_enter" => "key_return",
        "key_esc" => "key_escape",
        "key_del" => "key_delete",
        "key_grave" | "key_backquote" | "key_backtick" => "key_quoteleft",
        "key_quote" => "key_apostrophe",
        "key_pgup" => "key_pageup",
        "key_pgdn" => "key_pagedown",
        "key_arrowleft" => "key_left",
        "key_arrowright" => "key_right",
        "key_arrowup" => "key_up",
        "key_arrowdown" => "key_down",
        "key_printscreen" => "key_print",
        _ => return None,
    };
    key_map.get(alias).copied()
}

/// Map a normalized Qt key name that represents a printable character
/// (letters, digits, punctuation, accented letter keys, `Key_Yen`...) to that
/// character. Returns `None` for navigation/function/dead keys.
fn char_for_normalized_key(normalized: &str) -> Option<char> {
    let rest = normalized.strip_prefix("key_")?;
    let mut chars = rest.chars();
    if let (Some(ch), None) = (chars.next(), chars.next()) {
        if ch.is_ascii_lowercase() || ch.is_ascii_digit() {
            return Some(ch);
        }
    }
    let ch = match rest {
        "exclam" => '!',
        "quotedbl" => '"',
        "numbersign" => '#',
        "dollar" => '$',
        "percent" => '%',
        "ampersand" => '&',
        "apostrophe" => '\'',
        "parenleft" => '(',
        "parenright" => ')',
        "asterisk" => '*',
        "plus" => '+',
        "comma" => ',',
        "minus" => '-',
        "period" => '.',
        "slash" => '/',
        "colon" => ':',
        "semicolon" => ';',
        "less" => '<',
        "equal" | "equals" => '=',
        "greater" => '>',
        "question" | "questionmark" => '?',
        "exclamationmark" => '!',
        "at" | "at_sign" => '@',
        "bracketleft" | "openbracket" => '[',
        "backslash" => '\\',
        "bracketright" | "closebracket" => ']',
        "asciicircum" | "circumflex" => '^',
        "underscore" => '_',
        "quoteleft" | "backtick" | "backquote" | "grave" => '`',
        "quote" => '\'',
        "braceleft" | "opencurlybracket" => '{',
        "bar" | "pipe" => '|',
        "braceright" | "closecurlybracket" => '}',
        "asciitilde" | "tilde" => '~',
        "space" => ' ',
        "adiaeresis" => 'ä',
        "odiaeresis" => 'ö',
        "udiaeresis" => 'ü',
        "ssharp" => 'ß',
        "eacute" => 'é',
        "egrave" => 'è',
        "agrave" => 'à',
        "ccedilla" => 'ç',
        "ugrave" => 'ù',
        "acircumflex" => 'â',
        "ecircumflex" => 'ê',
        "icircumflex" => 'î',
        "ocircumflex" => 'ô',
        "ucircumflex" => 'û',
        "ediaeresis" => 'ë',
        "idiaeresis" => 'ï',
        "ydiaeresis" => 'ÿ',
        "aacute" => 'á',
        "iacute" => 'í',
        "oacute" => 'ó',
        "uacute" => 'ú',
        "igrave" => 'ì',
        "ograve" => 'ò',
        "ntilde" => 'ñ',
        "aring" => 'å',
        "ooblique" => 'ø',
        "ae" => 'æ',
        "oe" => 'œ',
        "section" => '§',
        "degree" => '°',
        "twosuperior" => '²',
        "threesuperior" => '³',
        "mu" => 'µ',
        "sterling" => '£',
        "eurosign" => '€',
        "yen" => '¥',
        "cent" => '¢',
        "currency" => '¤',
        "notsign" => '¬',
        "brokenbar" => '¦',
        "acute" => '´',
        "diaeresis" => '¨',
        "multiply" => '×',
        "division" => '÷',
        "masculine" => 'º',
        "feminine" => 'ª',
        "questiondown" => '¿',
        "exclamdown" => '¡',
        "guillemotleft" => '«',
        "guillemotright" => '»',
        "periodcentered" => '·',
        "onehalf" => '½',
        "copyright" => '©',
        "registered" => '®',
        "plusminus" => '±',
        _ => return None,
    };
    Some(ch)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved_vec(layout: &KeyboardLayout, ch: char) -> Option<Vec<ResolvedStep>> {
        layout
            .steps_for_char(ch)
            .map(|steps| steps.as_slice().to_vec())
    }

    fn builtin(id: &str) -> KeyboardLayout {
        LayoutCatalog::builtin()
            .get(id)
            .unwrap_or_else(|| panic!("missing built-in layout {id}"))
            .clone()
    }

    #[test]
    fn builtin_catalog_parses_all_layouts_without_warnings() {
        let catalog = LayoutCatalog::builtin();
        let expected_ids = [
            "azerty_be",
            "azerty_ch_fr",
            "azerty_fr",
            "japanese",
            "qwerty_dk",
            "qwerty_es",
            "qwerty_fi",
            "qwerty_it",
            "qwerty_no",
            "qwerty_se",
            "qwerty_uk",
            "qwerty_us",
            "qwertz_ch",
            "qwertz_de",
        ];
        assert_eq!(catalog.len(), expected_ids.len());
        assert_eq!(catalog.ids().collect::<Vec<_>>(), expected_ids.to_vec());
        assert_eq!(catalog.default_layout().id, DEFAULT_LAYOUT_ID);

        for layout in catalog.layouts() {
            assert!(!layout.name.trim().is_empty(), "{} missing name", layout.id);
            assert!(!layout.key_map.is_empty(), "{} empty key_map", layout.id);
            assert!(
                !layout.char_mapping.is_empty(),
                "{} empty char_mapping",
                layout.id
            );
            assert!(
                !layout.need_shift_keys.is_empty(),
                "{} empty need_shift_keys",
                layout.id
            );
            assert!(
                layout.warnings.is_empty(),
                "{} has parse warnings: {:?}",
                layout.id,
                layout.warnings
            );
            // Every parsed character mapping resolves through the public API.
            for ch in layout.char_mapping.keys() {
                assert!(
                    resolved_vec(layout, *ch).is_some(),
                    "{}: cannot resolve char {ch:?}",
                    layout.id
                );
            }
            // Every unicode_map entry resolves even without char_mapping.
            for ch in layout.unicode_map.keys() {
                assert!(
                    resolved_vec(layout, *ch).is_some(),
                    "{}: cannot resolve U+{:04X}",
                    layout.id,
                    *ch as u32
                );
            }
        }
    }

    #[test]
    fn german_layout_maps_qwertz_umlauts_altgr_and_unicode() {
        let de = builtin("qwertz_de");
        assert_eq!(de.key_usage("Key_Y"), Some(0x1D));
        assert_eq!(de.key_usage("Key_Z"), Some(0x1C));
        assert_eq!(
            de.usage_for_logical_key("Key_Y", HostModifiers::NONE),
            Some(ResolvedStep {
                usage: 0x1D,
                modifiers: 0
            })
        );
        assert_eq!(
            de.usage_for_logical_key("Key_Z", HostModifiers::NONE),
            Some(ResolvedStep {
                usage: 0x1C,
                modifiers: 0
            })
        );

        // '@' is AltGr+Q on a German target.
        assert_eq!(
            resolved_vec(&de, '@'),
            Some(vec![ResolvedStep {
                usage: 0x14,
                modifiers: modifiers::RALT,
            }])
        );
        assert_eq!(
            de.char_mapping[&'@'],
            vec![KeyStep {
                key_name: "key_q".into(),
                shift: false,
                altgr: false,
            }]
        );
        assert!(de.need_altgr_keys.contains(&'@'));

        // Umlauts use dedicated key names and only need Shift when uppercase.
        assert_eq!(
            resolved_vec(&de, 'ä'),
            Some(vec![ResolvedStep {
                usage: de.key_usage("Key_Adiaeresis").unwrap(),
                modifiers: 0,
            }])
        );
        assert_eq!(
            resolved_vec(&de, 'Ä'),
            Some(vec![ResolvedStep {
                usage: de.key_usage("Key_Adiaeresis").unwrap(),
                modifiers: modifiers::LSHIFT,
            }])
        );
        assert_eq!(
            resolved_vec(&de, 'ß'),
            Some(vec![ResolvedStep {
                usage: de.key_usage("Key_ssharp").unwrap(),
                modifiers: 0,
            }])
        );

        // € and µ go through unicode_map (U+20AC / U+00B5) with AltGr.
        assert_eq!(de.unicode_map[&'€'], 0x08);
        assert_eq!(de.unicode_map[&'µ'], 0x10);
        assert_eq!(
            resolved_vec(&de, '€'),
            Some(vec![ResolvedStep {
                usage: 0x08,
                modifiers: modifiers::RALT,
            }])
        );
        assert_eq!(
            resolved_vec(&de, 'µ'),
            Some(vec![ResolvedStep {
                usage: 0x10,
                modifiers: modifiers::RALT,
            }])
        );
        // ° is Shift+^ (0x35), not AltGr.
        assert_eq!(
            resolved_vec(&de, '°'),
            Some(vec![ResolvedStep {
                usage: 0x35,
                modifiers: modifiers::LSHIFT,
            }])
        );
    }

    #[test]
    fn french_layout_maps_azerty_digits_and_dead_key_sequences() {
        let fr = builtin("azerty_fr");
        assert_eq!(
            fr.usage_for_logical_key("Key_A", HostModifiers::NONE),
            Some(ResolvedStep {
                usage: 0x14,
                modifiers: 0
            })
        );
        assert_eq!(
            fr.usage_for_logical_key("Key_Q", HostModifiers::NONE),
            Some(ResolvedStep {
                usage: 0x04,
                modifiers: 0
            })
        );

        // Digit '1' lives on the unshifted '&' key (Key_Ampersand) + Shift.
        assert_eq!(
            fr.char_mapping[&'1'],
            vec![KeyStep {
                key_name: "key_ampersand".into(),
                shift: false,
                altgr: false,
            }]
        );
        assert_eq!(fr.key_usage("Key_Ampersand"), Some(0x1E));
        assert_eq!(
            resolved_vec(&fr, '1'),
            Some(vec![ResolvedStep {
                usage: 0x1E,
                modifiers: modifiers::LSHIFT,
            }])
        );

        // € via unicode_map + AltGr.
        assert_eq!(fr.unicode_map[&'€'], 0x08);
        assert_eq!(
            resolved_vec(&fr, '€'),
            Some(vec![ResolvedStep {
                usage: 0x08,
                modifiers: modifiers::RALT,
            }])
        );

        // Dead-key sequences: â = ^ then a; ë = Shift+¨ then e.
        assert_eq!(
            resolved_vec(&fr, 'â'),
            Some(vec![
                ResolvedStep {
                    usage: fr.key_usage("Key_Dead_Circumflex").unwrap(),
                    modifiers: 0,
                },
                ResolvedStep {
                    usage: fr.key_usage("Key_A").unwrap(),
                    modifiers: 0,
                },
            ])
        );
        assert_eq!(
            resolved_vec(&fr, 'ë'),
            Some(vec![
                ResolvedStep {
                    usage: fr.key_usage("Key_Dead_Diaeresis").unwrap(),
                    modifiers: modifiers::LSHIFT,
                },
                ResolvedStep {
                    usage: fr.key_usage("Key_E").unwrap(),
                    modifiers: 0,
                },
            ])
        );
    }

    #[test]
    fn uk_and_japanese_layouts_map_significant_keys() {
        let uk = builtin("qwerty_uk");
        assert_eq!(
            uk.char_mapping[&'@'],
            vec![KeyStep {
                key_name: "key_apostrophe".into(),
                shift: false,
                altgr: false,
            }]
        );
        assert_eq!(
            resolved_vec(&uk, '@'),
            Some(vec![ResolvedStep {
                usage: uk.key_usage("Key_Apostrophe").unwrap(),
                modifiers: modifiers::LSHIFT,
            }])
        );

        let jp = builtin("japanese");
        assert_eq!(jp.key_usage("Key_Yen"), Some(0x89));
        assert_eq!(jp.key_usage("Key_Henkan"), Some(0x8A));
        assert_eq!(jp.key_usage("Key_Muhenkan"), Some(0x8B));
        assert_eq!(
            jp.usage_for_logical_key("Key_Yen", HostModifiers::NONE),
            Some(ResolvedStep {
                usage: 0x89,
                modifiers: 0
            })
        );
        assert_eq!(
            jp.usage_for_logical_key("Key_Henkan", HostModifiers::NONE),
            Some(ResolvedStep {
                usage: 0x8A,
                modifiers: 0
            })
        );
        assert_eq!(
            jp.usage_for_logical_key("Key_Muhenkan", HostModifiers::NONE),
            Some(ResolvedStep {
                usage: 0x8B,
                modifiers: 0
            })
        );
        // ¥ is reachable from the plain character table too.
        assert_eq!(
            resolved_vec(&jp, '¥'),
            Some(vec![ResolvedStep {
                usage: 0x89,
                modifiers: 0,
            }])
        );
        assert_eq!(
            jp.usage_for_logical_key("Key_Yen", HostModifiers::NONE),
            jp.usage_for_logical_key("Key_yen", HostModifiers::NONE)
        );
    }

    #[test]
    fn us_char_mapping_matches_core_for_all_printable_ascii() {
        let us = builtin("qwerty_us");
        assert!(us.unicode_map.is_empty());
        for code in 0x20u8..=0x7E {
            let ch = code as char;
            let (usage, needs_shift) =
                openterface_kvm_essential_core::input::hid_code_from_char(ch)
                    .unwrap_or_else(|| panic!("Core must map printable ASCII {ch:?}"));
            let steps = us
                .steps_for_char(ch)
                .unwrap_or_else(|| panic!("US layout must map printable ASCII {ch:?}"));
            assert_eq!(steps.len(), 1, "{ch:?}");
            assert_eq!(steps[0].usage, usage, "usage mismatch for {ch:?}");
            let expected_mods = if needs_shift { modifiers::LSHIFT } else { 0 };
            assert_eq!(
                steps[0].modifiers, expected_mods,
                "shift mismatch for {ch:?}"
            );
            assert!(us.has_char(ch));
        }
    }

    #[test]
    fn logical_key_shortcuts_skip_character_modifiers() {
        let de = builtin("qwertz_de");
        // '@' as a character requires AltGr...
        assert_eq!(
            de.usage_for_logical_key("Key_At", HostModifiers::NONE),
            Some(ResolvedStep {
                usage: 0x14,
                modifiers: modifiers::RALT
            })
        );
        // ...but Ctrl+@ (shortcut) resolves through key_map without AltGr.
        let shortcut = HostModifiers {
            ctrl: true,
            ..HostModifiers::NONE
        };
        assert_eq!(
            de.usage_for_logical_key("Key_At", shortcut),
            Some(ResolvedStep {
                usage: 0x14,
                modifiers: 0
            })
        );
        // US: logical Key_1 with Ctrl is plain usage, no Shift.
        let us = builtin("qwerty_us");
        let fr = builtin("azerty_fr");
        assert_eq!(
            us.usage_for_logical_key("Key_1", shortcut),
            Some(ResolvedStep {
                usage: 0x1E,
                modifiers: 0
            })
        );
        assert_eq!(
            fr.usage_for_logical_key("Key_1", shortcut),
            Some(ResolvedStep {
                usage: 0x1E,
                modifiers: 0
            })
        );
        // Unknown key names resolve to None rather than panicking.
        assert_eq!(
            de.usage_for_logical_key("Key_NotAKey", HostModifiers::NONE),
            None
        );
        assert_eq!(de.usage_for_logical_key("", HostModifiers::NONE), None);
    }

    #[test]
    fn resolved_steps_spill_past_inline_capacity_without_losing_order() {
        let json = r#"{
            "name": "Spill",
            "key_map": {
                "Key_A": "0x04",
                "Key_B": "0x05",
                "Key_C": "0x06",
                "Key_D": "0x07",
                "Key_E": "0x08"
            },
            "char_mapping": {
                "a": "Key_A",
                "x": ["Key_A", "Key_B", "Key_C", "Key_D", "Key_E"]
            }
        }"#;
        let layout = parse_layout_json("spill", json).expect("parse spill layout");
        let single = layout.single_step_for_char('a').expect("single step");
        assert_eq!(single.usage, 0x04);
        assert_eq!(layout.single_step_for_char('x'), None);

        let steps = layout.steps_for_char('x').expect("five steps");
        assert_eq!(steps.len(), 5);
        assert_eq!(
            steps.iter().map(|step| step.usage).collect::<Vec<_>>(),
            vec![0x04, 0x05, 0x06, 0x07, 0x08]
        );
        assert!(layout.has_char('x'));
        assert_eq!(layout.steps_for_char('q'), None);
    }

    #[test]
    fn tolerant_parsing_handles_qt_quirks_and_records_warnings() {
        let json = r#"{
            "name": "Test Layout",
            "right_to_left": false,
            "key_map": {
                "key_Dead_Acute": "0x2E",
                "Key_A": "0x1C",
                "Key_Ccedilla": "0x22",
                "BadKey": "not-hex",
                "Key_At": "0x14",
                "Key_Shifted": 30
            },
            "unicode_map": {
                "U+00C7": "0x22"
            },
            "char_mapping": {
                "a": "Shift+Key_A",
                "ç": "U+00C7",
                "é": "key_dead_acute",
                "ê": ["Shift+key_Dead_Acute", "AltGr+Key_A"],
                "x": "Key_Unknown",
                "\u00e9\u00e9": "Key_A",
                "z": 42,
                "y": []
            },
            "need_shift_keys": ["A", "!"],
            "need_altgr_keys": "@"
        }"#;
        let layout = parse_layout_json("test", json).expect("tolerant parse");
        assert_eq!(layout.name, "Test Layout");
        assert_eq!(layout.key_usage("Key_Dead_Acute"), Some(0x2E));
        assert_eq!(layout.key_usage("key_dead_acute"), Some(0x2E));
        assert_eq!(layout.key_usage("Key_Shifted"), Some(30));
        assert_eq!(layout.unicode_map[&'Ç'], 0x22);

        assert_eq!(
            resolved_vec(&layout, 'a'),
            Some(vec![ResolvedStep {
                usage: 0x1C,
                modifiers: modifiers::LSHIFT,
            }])
        );
        assert_eq!(
            resolved_vec(&layout, 'ç'),
            Some(vec![ResolvedStep {
                usage: 0x22,
                modifiers: 0,
            }])
        );
        assert_eq!(
            resolved_vec(&layout, 'é'),
            Some(vec![ResolvedStep {
                usage: 0x2E,
                modifiers: 0,
            }])
        );
        assert_eq!(
            resolved_vec(&layout, 'ê'),
            Some(vec![
                ResolvedStep {
                    usage: 0x2E,
                    modifiers: modifiers::LSHIFT,
                },
                ResolvedStep {
                    usage: 0x1C,
                    modifiers: modifiers::RALT,
                },
            ])
        );
        // Unknown keys and malformed entries are skipped with warnings.
        assert!(!layout.char_mapping.contains_key(&'x'));
        assert!(!layout.char_mapping.contains_key(&'z'));
        assert!(!layout.char_mapping.contains_key(&'y'));
        assert!(layout.warnings.iter().any(|w| w.contains("BadKey")));
        assert!(layout.warnings.iter().any(|w| w.contains("Key_Unknown")));
        assert!(layout.warnings.iter().any(|w| w.contains("char_mapping")));
        assert!(layout.warnings.len() >= 4, "{:?}", layout.warnings);

        // Invalid JSON and non-object roots are hard errors.
        assert!(matches!(
            parse_layout_json("bad", "{not json"),
            Err(LayoutError::Json(_))
        ));
        assert!(matches!(
            parse_layout_json("bad", "[]"),
            Err(LayoutError::Json(_))
        ));
        assert!(matches!(
            parse_layout_json("", "{}"),
            Err(LayoutError::Json(_))
        ));
    }

    #[test]
    fn catalog_loads_custom_directory_overrides_and_skips_broken_files() {
        let dir =
            std::env::temp_dir().join(format!("openterface-layout-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create temp layout dir");

        std::fs::write(
            dir.join("custom_de.json"),
            r#"{
                "name": "Custom German",
                "key_map": {"Key_A": "0x1C"},
                "char_mapping": {"a": "Key_A"},
                "need_shift_keys": ["A"]
            }"#,
        )
        .unwrap();
        std::fs::write(
            dir.join("qwerty_us.json"),
            r#"{
                "name": "Overridden US",
                "key_map": {"Key_A": "0x1D"},
                "char_mapping": {"a": "Key_A"},
                "need_shift_keys": ["A"]
            }"#,
        )
        .unwrap();
        std::fs::write(dir.join("broken.json"), "{ definitely not json").unwrap();
        std::fs::write(dir.join("notes.txt"), "ignore me").unwrap();
        // A valid file with a non-fatal warning still loads.
        std::fs::write(
            dir.join("warned.json"),
            r#"{
                "name": "Warned",
                "key_map": {"Key_A": "0x04", "Bad": "xx"},
                "char_mapping": {"a": "Key_A"}
            }"#,
        )
        .unwrap();

        let mut catalog = LayoutCatalog::builtin();
        let report = catalog.load_from_dir(&dir);
        assert!(report
            .errors
            .iter()
            .any(|e| e.path.ends_with("broken.json")));
        assert!(!report
            .errors
            .iter()
            .any(|e| e.path.ends_with("warned.json")));
        assert_eq!(report.loaded_ids.len(), 3);
        assert!(report
            .warnings
            .iter()
            .any(|w| w.starts_with("warned:") && w.contains("Bad")));

        let custom = catalog.get("custom_de").expect("custom layout");
        assert_eq!(custom.name, "Custom German");
        assert_eq!(custom.key_usage("Key_A"), Some(0x1C));
        let overridden = catalog.get("qwerty_us").expect("overridden us");
        assert_eq!(overridden.name, "Overridden US");
        assert_eq!(overridden.key_usage("Key_A"), Some(0x1D));
        // Other built-ins remain untouched.
        assert_eq!(
            catalog.get("qwertz_de").unwrap().key_usage("Key_Y"),
            Some(0x1D)
        );
        assert_eq!(catalog.len(), 14 + 2);

        let _ = std::fs::remove_dir_all(&dir);

        // Missing directory is an empty, error-free report.
        let missing = load_layouts_from_dir(&dir.join("does-not-exist"));
        assert!(missing.layouts.is_empty());
        assert!(missing.errors.is_empty());
    }

    #[test]
    fn host_modifiers_bits_and_shortcut_flag() {
        assert!(!HostModifiers::NONE.is_shortcut());
        assert_eq!(HostModifiers::NONE.bits(), 0);
        let mods = HostModifiers {
            ctrl: true,
            shift: true,
            alt: false,
            gui: true,
        };
        assert!(mods.is_shortcut());
        assert_eq!(
            mods.bits(),
            modifiers::LCTRL | modifiers::LSHIFT | modifiers::LGUI
        );
        let shift_only = HostModifiers {
            shift: true,
            ..HostModifiers::NONE
        };
        assert!(!shift_only.is_shortcut());
    }
}
