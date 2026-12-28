//! System font fallback for the egui preview UI (Linux / macOS / Windows).
//!
//! eframe's bundled `default_fonts` only cover Latin/Greek/Cyrillic basics and
//! emoji, so Chinese, Japanese and Korean UI text would render as tofu boxes.
//! Instead of embedding large CJK fonts in the binary, we look for a short list
//! of platform fonts at startup and append the ones that exist to the end of
//! both egui font families (proportional and monospace). Missing files are
//! skipped and reported so the preview diagnostic log records what was loaded.

use std::path::PathBuf;
use std::sync::Arc;

use eframe::egui;

/// Files tried as fallback fonts. `face` is the collection face index used for
/// `.ttc` files.
struct FontCandidate {
    /// Label used for diagnostics and the egui font key.
    label: &'static str,
    /// Absolute path or a file name relative to the platform font directory.
    file: &'static str,
    /// Face index inside a font collection (`.ttc`).
    face: u32,
}

#[cfg(target_os = "macos")]
const PLATFORM_FONT_DIR: &str = "/System/Library/Fonts";

#[cfg(target_os = "windows")]
const WINDOWS_FONT_DIR: &str = "C:\\Windows\\Fonts";

#[cfg(target_os = "macos")]
const CANDIDATES: &[FontCandidate] = &[
    FontCandidate {
        label: "PingFang",
        file: "/System/Library/Fonts/PingFang.ttc",
        face: 0,
    },
    FontCandidate {
        label: "PingFangSupplemental",
        file: "/System/Library/Fonts/Supplemental/PingFang.ttc",
        face: 0,
    },
    FontCandidate {
        label: "HiraginoSansGB",
        file: "/System/Library/Fonts/Hiragino Sans GB.ttc",
        face: 0,
    },
    FontCandidate {
        label: "STHeiti",
        file: "/System/Library/Fonts/STHeiti Medium.ttc",
        face: 0,
    },
    FontCandidate {
        label: "AppleSDGothicNeo",
        file: "/System/Library/Fonts/AppleSDGothicNeo.ttc",
        face: 0,
    },
    FontCandidate {
        label: "ArialUnicode",
        file: "/System/Library/Fonts/Supplemental/Arial Unicode.ttf",
        face: 0,
    },
];

#[cfg(target_os = "windows")]
const CANDIDATES: &[FontCandidate] = &[
    FontCandidate {
        label: "MicrosoftYaHei",
        file: "msyh.ttc",
        face: 0,
    },
    FontCandidate {
        label: "YuGothicMedium",
        file: "YuGothM.ttc",
        face: 0,
    },
    FontCandidate {
        label: "YuGothicRegular",
        file: "YuGothR.ttc",
        face: 0,
    },
    FontCandidate {
        label: "MalgunGothic",
        file: "malgun.ttf",
        face: 0,
    },
    FontCandidate {
        label: "SegoeUI",
        file: "segoeui.ttf",
        face: 0,
    },
    FontCandidate {
        label: "Arial",
        file: "arial.ttf",
        face: 0,
    },
];

/// Linux candidates use absolute paths because fonts live under different
/// prefixes depending on the distribution (`/usr/share/fonts/...`,
/// `/usr/share/fonts/truetype/...`, `/usr/share/fonts/opentype/...`). TTC
/// collections list faces as JP, KR, SC, TC, HK, so index 2 selects the
/// Simplified Chinese face which still covers Japanese kana and Hangul.
#[cfg(target_os = "linux")]
const CANDIDATES: &[FontCandidate] = &[
    // Flatpak bundle: the Freedesktop runtime ships no CJK fonts and /usr is
    // read-only inside the sandbox, so the Flatpak manifest installs a
    // fallback font under /app.
    FontCandidate {
        label: "DroidSansFallbackFlatpak",
        file: "/app/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        face: 0,
    },
    FontCandidate {
        label: "NotoSansCJKSC",
        file: "/usr/share/fonts/google-noto-sans-cjk-vf-fonts/NotoSansCJK-VF.ttc",
        face: 2,
    },
    FontCandidate {
        label: "NotoSansCJKRaw",
        file: "/usr/share/fonts/noto-cjk/NotoSansCJK-Regular.ttc",
        face: 2,
    },
    FontCandidate {
        label: "NotoSansCJKOpendtype",
        file: "/usr/share/fonts/opentype/noto/NotoSansCJK-Regular.ttc",
        face: 2,
    },
    FontCandidate {
        label: "NotoSansCJKTruetype",
        file: "/usr/share/fonts/truetype/noto/NotoSansCJK-Regular.ttc",
        face: 2,
    },
    FontCandidate {
        label: "NotoSansMonoCJKSC",
        file: "/usr/share/fonts/google-noto-sans-mono-cjk-vf-fonts/NotoSansMonoCJK-VF.ttc",
        face: 2,
    },
    FontCandidate {
        label: "DroidSansFallback",
        file: "/usr/share/fonts/google-droid-sans-fonts/DroidSansFallbackFull.ttf",
        face: 0,
    },
    FontCandidate {
        label: "DroidSansFallbackTruetype",
        file: "/usr/share/fonts/truetype/droid/DroidSansFallbackFull.ttf",
        face: 0,
    },
    FontCandidate {
        label: "WenQuanYiZenHei",
        file: "/usr/share/fonts/wqy-zenhei/wqy-zenhei.ttc",
        face: 0,
    },
    FontCandidate {
        label: "WenQuanYiZenHeiTruetype",
        file: "/usr/share/fonts/truetype/wqy/wqy-zenhei.ttc",
        face: 0,
    },
];

/// Result of installing the platform font fallbacks.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FontReport {
    pub loaded: Vec<String>,
    pub missing: Vec<String>,
    pub failed: Vec<String>,
}

impl FontReport {
    /// Single diagnostic log line (English, stable field names).
    pub fn log_line(&self) -> String {
        format!(
            "fonts loaded=[{}] missing=[{}] failed=[{}]",
            self.loaded.join(", "),
            self.missing.join(", "),
            self.failed.join(", ")
        )
    }
}

fn candidate_path(candidate: &FontCandidate) -> PathBuf {
    let path = PathBuf::from(candidate.file);
    if path.is_absolute() {
        return path;
    }
    #[cfg(target_os = "windows")]
    {
        if let Some(windir) = std::env::var_os("WINDIR") {
            PathBuf::from(windir).join("Fonts").join(candidate.file)
        } else {
            PathBuf::from(WINDOWS_FONT_DIR).join(candidate.file)
        }
    }
    #[cfg(target_os = "macos")]
    {
        PathBuf::from(PLATFORM_FONT_DIR).join(candidate.file)
    }
    #[cfg(any(
        target_os = "linux",
        not(any(target_os = "macos", target_os = "windows"))
    ))]
    {
        path
    }
}

/// Load platform fallback fonts into `ctx` and append them to the default
/// proportional and monospace families. Returns a report for the diagnostic
/// log; failures never prevent the preview from opening.
pub fn install(ctx: &egui::Context) -> FontReport {
    let mut report = FontReport::default();
    let mut definitions = egui::FontDefinitions::default();
    let mut loaded_any = false;

    for candidate in CANDIDATES {
        let path = candidate_path(candidate);
        if !path.is_file() {
            report.missing.push(candidate.label.to_string());
            continue;
        }
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(_) => {
                report.failed.push(candidate.label.to_string());
                continue;
            }
        };
        let mut data = egui::FontData::from_owned(bytes);
        data.index = candidate.face;
        let font_key = format!("openterface-fallback-{}", candidate.label);
        definitions
            .font_data
            .insert(font_key.clone(), Arc::new(data));
        for family in [egui::FontFamily::Proportional, egui::FontFamily::Monospace] {
            definitions
                .families
                .entry(family)
                .or_default()
                .push(font_key.clone());
        }
        report
            .loaded
            .push(format!("{} ({})", candidate.label, path.display()));
        loaded_any = true;
    }

    if loaded_any {
        ctx.set_fonts(definitions);
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installs_system_fallback_fonts_covering_target_scripts() {
        let ctx = egui::Context::default();
        let report = install(&ctx);
        assert!(
            !report.loaded.is_empty(),
            "expected at least one system CJK fallback font, report: {}",
            report.log_line()
        );

        let proportional = egui::FontId::proportional(12.0);
        let monospace = egui::FontId::monospace(10.5);
        let samples = [
            ("zh", "等待视频帧 · 设备已连接 · 正在粘贴到目标设备"),
            ("ja", "デバイスを検索中 · 音声とミュート"),
            ("ko", "장치 연결 · 오디오와 음소거"),
            ("ru", "Привет мир · Подключение устройства"),
            ("de", "Größe · Zurück · Sprache"),
            ("fr", "Français · Paramètres · Réessayer"),
        ];
        // `Context::fonts` is only available after the first frame has been
        // run, which is when egui builds its font atlas.
        let _ = ctx.run(egui::RawInput::default(), |ctx| {
            for (language, sample) in samples {
                assert!(
                    ctx.fonts(|fonts| fonts.has_glyphs(&proportional, sample)),
                    "{language} sample not covered by proportional fallback fonts: {sample}"
                );
                assert!(
                    ctx.fonts(|fonts| fonts.has_glyphs(&monospace, sample)),
                    "{language} sample not covered by monospace fallback fonts: {sample}"
                );
            }
        });
    }

    #[test]
    fn report_line_lists_loaded_and_missing_fonts() {
        let report = FontReport {
            loaded: vec!["PingFang (/x/PingFang.ttc)".to_string()],
            missing: vec!["STHeiti".to_string()],
            failed: vec![],
        };
        assert_eq!(
            report.log_line(),
            "fonts loaded=[PingFang (/x/PingFang.ttc)] missing=[STHeiti] failed=[]"
        );
    }
}
