//! Remote firmware lookup and version parsing, ported from the Qt
//! `FirmwareNetworkClient`.

use std::io::Read;
use std::time::Duration;

use openterface_kvm_essential_core::VideoChipKind;

/// Firmware index URL shared with Openterface_QT.
pub const INDEX_URL: &str =
    "https://assets.openterface.com/openterface/firmware/minikvm_latest_firmware2.txt";
/// User-Agent sent with the index request (mirrors the Qt checker).
pub const USER_AGENT: &str = "OpenterfaceFirmwareChecker/1.0";
/// Network timeout per request (Qt default: 5000 ms).
pub const REQUEST_TIMEOUT_MS: u64 = 5_000;

/// Reason a network firmware lookup failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NetErrorKind {
    Timeout,
    Failed,
}

/// Network failure with timeout classification.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NetError {
    pub kind: NetErrorKind,
    pub message: String,
}

impl std::fmt::Display for NetError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.message)
    }
}

/// Downloaded firmware image and its parsed version.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemoteFirmware {
    /// File name selected from the index (e.g. `Openterface_Firmware_2130s_250522.bin`).
    pub filename: String,
    /// Version parsed from bytes 12..16 of the binary as a decimal byte string.
    pub version: String,
    /// Raw `.bin` contents.
    pub firmware: Vec<u8>,
}

/// Outcome of comparing the device firmware version against the remote one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VersionComparison {
    Latest,
    Upgradable,
}

/// A candidate entry parsed from one index line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Candidate {
    version: String,
    filename: String,
    chip_token: String,
}

fn is_upgrade_like(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    ["upg", "upgrade", "boot", "loader", "hidonly", "tool", "ram"]
        .iter()
        .any(|needle| lower.contains(needle))
}

fn token_matches_chip(token: &str, chip: VideoChipKind) -> bool {
    if token.is_empty() {
        return false;
    }
    let token = token.to_ascii_lowercase();
    match chip {
        VideoChipKind::Ms2109 => token.contains("2109") && !token.contains('s'),
        VideoChipKind::Ms2109s => {
            token.contains("2109s") || (token.contains("2109") && token.contains('s'))
        }
        VideoChipKind::Ms2130s => {
            token.contains("2130") || token.contains("2130s") || token.contains("2130_s")
        }
        VideoChipKind::Unknown => false,
    }
}

fn version_key(version: &str) -> i64 {
    if let Ok(parsed) = version.trim().parse::<i64>() {
        return parsed;
    }
    let digits: String = version.chars().filter(|ch| ch.is_ascii_digit()).collect();
    if digits.is_empty() {
        0
    } else {
        digits.parse::<i64>().unwrap_or(0)
    }
}

/// Parse the text firmware index and pick the best firmware file for `chip`.
///
/// Mirrors `FirmwareNetworkClient::pickFirmwareFileNameFromIndex` in
/// Openterface_QT, including the token match, filename fallback, non-upgrader
/// preference, highest-version selection and final rejection of
/// bootloader/upgrader images. Returns `None` when no usable file exists.
pub fn pick_firmware_file_name_from_index(
    index_content: &str,
    chip: VideoChipKind,
) -> Option<String> {
    if index_content.trim().is_empty() {
        return None;
    }
    let mut candidates: Vec<Candidate> = Vec::new();
    for raw_line in index_content.split('\n') {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let parts: Vec<&str> = line.split(',').map(str::trim).collect();
        if parts.len() == 1 {
            if !parts[0].is_empty() {
                candidates.push(Candidate {
                    version: "0".to_string(),
                    filename: parts[0].to_string(),
                    chip_token: String::new(),
                });
            }
            continue;
        }
        if parts.len() < 2 {
            continue;
        }
        candidates.push(Candidate {
            version: parts[0].to_string(),
            filename: parts[1].to_string(),
            chip_token: parts
                .get(2)
                .map(|token| token.to_ascii_lowercase())
                .unwrap_or_default(),
        });
    }
    if candidates.is_empty() {
        return None;
    }

    let mut matched: Vec<Candidate> = Vec::new();
    if chip != VideoChipKind::Unknown {
        for candidate in &candidates {
            if token_matches_chip(&candidate.chip_token, chip) {
                matched.push(candidate.clone());
            }
        }
    }

    if matched.is_empty() {
        for candidate in &candidates {
            let filename = candidate.filename.to_ascii_lowercase();
            if filename.contains("2130")
                || filename.contains("2109s")
                || filename.contains("2109_s")
                || filename.contains("2109")
            {
                matched.push(candidate.clone());
            }
        }
    }

    // Prefer non-upgrader images to avoid flashing HID-only firmware.
    let non_upgrade: Vec<Candidate> = matched
        .iter()
        .filter(|candidate| {
            !is_upgrade_like(&candidate.filename) && !is_upgrade_like(&candidate.chip_token)
        })
        .cloned()
        .collect();
    if !non_upgrade.is_empty() {
        matched = non_upgrade;
    }

    if matched.is_empty() {
        matched = candidates;
    }
    if matched.is_empty() {
        return None;
    }

    let mut best = &matched[0];
    let mut best_version = version_key(&best.version);
    for candidate in matched.iter().skip(1) {
        let version = version_key(&candidate.version);
        if version > best_version {
            best = candidate;
            best_version = version;
        }
    }

    if is_upgrade_like(&best.filename) || is_upgrade_like(&best.chip_token) {
        return None;
    }
    Some(best.filename.clone())
}

/// Parse the firmware version from bytes 12..16 of a `.bin` image as four
/// two-digit decimal bytes (missing bytes count as 0).
pub fn firmware_version_from_bin(data: &[u8]) -> String {
    let byte_at = |index: usize| -> u8 { data.get(index).copied().unwrap_or(0) };
    format!(
        "{:02}{:02}{:02}{:02}",
        byte_at(12),
        byte_at(13),
        byte_at(14),
        byte_at(15)
    )
}

/// Compare the current device version against the downloaded version using
/// the same rule as the Qt client: equal → latest, otherwise current <=
/// latest → upgradable, unparsable values treated as 0.
pub fn compare_versions(current: &str, latest: &str) -> VersionComparison {
    if current == latest {
        return VersionComparison::Latest;
    }
    let current_value = current.trim().parse::<i64>().unwrap_or(0);
    let latest_value = latest.trim().parse::<i64>().unwrap_or(0);
    if current_value <= latest_value {
        VersionComparison::Upgradable
    } else {
        VersionComparison::Latest
    }
}

fn transport_is_timeout(transport: &ureq::Transport) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(transport);
    while let Some(error) = source {
        if let Some(io) = error.downcast_ref::<std::io::Error>() {
            if matches!(
                io.kind(),
                std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
            ) {
                return true;
            }
        }
        if error.downcast_ref::<ureq::Transport>().is_some() {
            let text = error.to_string().to_ascii_lowercase();
            if text.contains("timed out") || text.contains("timeout") {
                return true;
            }
        }
        source = error.source();
    }
    false
}

fn http_get(url: &str, with_user_agent: bool) -> Result<Vec<u8>, NetError> {
    let agent = ureq::AgentBuilder::new()
        .timeout(Duration::from_millis(REQUEST_TIMEOUT_MS))
        .try_proxy_from_env(true)
        .build();
    let mut request = agent.get(url);
    if with_user_agent {
        request = request.set("User-Agent", USER_AGENT);
    }
    match request.call() {
        Ok(response) => {
            let mut data = Vec::new();
            response
                .into_reader()
                .read_to_end(&mut data)
                .map_err(|error| {
                    let kind = if matches!(
                        error.kind(),
                        std::io::ErrorKind::TimedOut | std::io::ErrorKind::WouldBlock
                    ) {
                        NetErrorKind::Timeout
                    } else {
                        NetErrorKind::Failed
                    };
                    NetError {
                        kind,
                        message: format!("read firmware response: {error}"),
                    }
                })?;
            Ok(data)
        }
        Err(ureq::Error::Status(code, _)) => Err(NetError {
            kind: NetErrorKind::Failed,
            message: format!("HTTP {code}"),
        }),
        Err(ureq::Error::Transport(transport)) => {
            let kind = if transport_is_timeout(&transport) {
                NetErrorKind::Timeout
            } else {
                NetErrorKind::Failed
            };
            Err(NetError {
                kind,
                message: transport.to_string(),
            })
        }
    }
}

/// Core of [`fetch_remote_firmware`] with an injectable HTTP getter so tests
/// can exercise index parsing and error classification without the network.
#[allow(clippy::type_complexity)]
fn fetch_remote_firmware_with(
    index_url: &str,
    chip: VideoChipKind,
    get: &dyn Fn(&str, bool) -> Result<Vec<u8>, NetError>,
) -> Result<RemoteFirmware, NetError> {
    let index_bytes = get(index_url, true)?;
    let index_content = String::from_utf8_lossy(&index_bytes);
    if index_content.trim().is_empty() {
        return Err(NetError {
            kind: NetErrorKind::Failed,
            message: "firmware index is empty".to_string(),
        });
    }
    let filename =
        pick_firmware_file_name_from_index(&index_content, chip).ok_or_else(|| NetError {
            kind: NetErrorKind::Failed,
            message: "no firmware file selected for chip".to_string(),
        })?;
    let bin_url = match index_url.rfind('/') {
        Some(index) => format!("{}{}", &index_url[..=index], filename),
        None => filename.clone(),
    };
    let firmware = get(&bin_url, false)?;
    let version = firmware_version_from_bin(&firmware);
    Ok(RemoteFirmware {
        filename,
        version,
        firmware,
    })
}

/// Download the latest firmware index and matching binary for `chip`.
pub fn fetch_remote_firmware(chip: VideoChipKind) -> Result<RemoteFirmware, NetError> {
    fetch_remote_firmware_with(INDEX_URL, chip, &http_get)
}

#[cfg(test)]
mod tests {
    use super::*;

    const REAL_INDEX: &str = "25022713,Openterface_Firmware_250306.bin,2109\n\
25052210,Openterface_Firmware_2130s_250522.bin,2130s\n\
26012113,Openterface_Firmware_2109s_260121.bin,2109s\n";

    #[test]
    fn picks_matching_firmware_for_each_chip_from_real_index() {
        assert_eq!(
            pick_firmware_file_name_from_index(REAL_INDEX, VideoChipKind::Ms2109).as_deref(),
            Some("Openterface_Firmware_250306.bin")
        );
        assert_eq!(
            pick_firmware_file_name_from_index(REAL_INDEX, VideoChipKind::Ms2109s).as_deref(),
            Some("Openterface_Firmware_2109s_260121.bin")
        );
        assert_eq!(
            pick_firmware_file_name_from_index(REAL_INDEX, VideoChipKind::Ms2130s).as_deref(),
            Some("Openterface_Firmware_2130s_250522.bin")
        );
        assert_eq!(
            pick_firmware_file_name_from_index("  \n# c\n", VideoChipKind::Ms2109),
            None
        );
    }

    #[test]
    fn fallback_matches_filename_when_token_missing_or_unknown_chip() {
        // Without chip tokens the filename fallback matches every 21xx image,
        // and the highest numeric version wins (2109s 26012113 here).
        let index = "26012113,Openterface_Firmware_2109s_260121.bin,\n\
25052210,Openterface_Firmware_2130s_250522.bin,\n";
        assert_eq!(
            pick_firmware_file_name_from_index(index, VideoChipKind::Ms2130s).as_deref(),
            Some("Openterface_Firmware_2109s_260121.bin")
        );
        assert_eq!(
            pick_firmware_file_name_from_index(index, VideoChipKind::Unknown).as_deref(),
            Some("Openterface_Firmware_2109s_260121.bin")
        );
        // A single matching candidate is picked through the filename fallback.
        let only_2130 = "25052210,Openterface_Firmware_2130s_250522.bin,\n";
        assert_eq!(
            pick_firmware_file_name_from_index(only_2130, VideoChipKind::Ms2130s).as_deref(),
            Some("Openterface_Firmware_2130s_250522.bin")
        );
        // With no token/filename match the candidate list itself is used.
        let no_match = "1,firmware.bin,\n";
        assert_eq!(
            pick_firmware_file_name_from_index(no_match, VideoChipKind::Ms2109).as_deref(),
            Some("firmware.bin")
        );
    }

    #[test]
    fn picks_highest_numeric_version_and_handles_non_numeric_versions() {
        let index = "100,alpha_2109.bin,2109\n\
900,beta_2109.bin,2109\n\
v12.3,gamma_2109.bin,2109\n";
        // "123" > 900? No: 123 < 900, so beta wins.
        assert_eq!(
            pick_firmware_file_name_from_index(index, VideoChipKind::Ms2109).as_deref(),
            Some("beta_2109.bin")
        );
        let legacy = "Openterface_2109_old.bin\n";
        assert_eq!(
            pick_firmware_file_name_from_index(legacy, VideoChipKind::Ms2109).as_deref(),
            Some("Openterface_2109_old.bin")
        );
    }

    #[test]
    fn rejects_upgrader_or_bootloader_images() {
        let index = "1,op_2109_upgrade.bin,2109\n2,op_2109_bootloader.bin,2109\n";
        assert_eq!(
            pick_firmware_file_name_from_index(index, VideoChipKind::Ms2109),
            None
        );
        let mixed = "1,op_2109_upgrade.bin,2109\n2,op_2109.bin,2109\n";
        assert_eq!(
            pick_firmware_file_name_from_index(mixed, VideoChipKind::Ms2109).as_deref(),
            Some("op_2109.bin")
        );
    }

    #[test]
    fn parses_version_from_binary_header_and_compares() {
        let mut bin = vec![0u8; 16];
        bin[12] = 25;
        bin[13] = 5;
        bin[14] = 22;
        bin[15] = 10;
        assert_eq!(firmware_version_from_bin(&bin), "25052210");
        assert_eq!(firmware_version_from_bin(&[1, 2, 3]), "00000000");
        assert_eq!(
            compare_versions("25052210", "25052210"),
            VersionComparison::Latest
        );
        assert_eq!(
            compare_versions("25022713", "25052210"),
            VersionComparison::Upgradable
        );
        assert_eq!(
            compare_versions("26012113", "25052210"),
            VersionComparison::Latest
        );
        assert_eq!(
            compare_versions("garbage", "25052210"),
            VersionComparison::Upgradable
        );
    }

    #[test]
    fn fetch_flow_builds_bin_url_and_sets_version() {
        let index = "25052210,Openterface_Firmware_2130s_250522.bin,2130s\n";
        let mut bin = vec![0u8; 32];
        bin[12..16].copy_from_slice(&[25, 5, 22, 10]);
        let bin_for_get = bin.clone();
        let requested: std::cell::RefCell<Vec<(String, bool)>> =
            std::cell::RefCell::new(Vec::new());
        let get = |url: &str, with_ua: bool| -> Result<Vec<u8>, NetError> {
            requested.borrow_mut().push((url.to_string(), with_ua));
            if url.ends_with("index.txt") {
                Ok(index.as_bytes().to_vec())
            } else {
                Ok(bin_for_get.clone())
            }
        };
        let result = fetch_remote_firmware_with(
            "https://example.test/fw/index.txt",
            VideoChipKind::Ms2130s,
            &get,
        )
        .expect("firmware");
        assert_eq!(result.filename, "Openterface_Firmware_2130s_250522.bin");
        assert_eq!(result.version, "25052210");
        assert_eq!(result.firmware, bin);
        let recorded = requested.borrow();
        assert_eq!(recorded[0].0, "https://example.test/fw/index.txt");
        assert!(recorded[0].1);
        assert_eq!(
            recorded[1].0,
            "https://example.test/fw/Openterface_Firmware_2130s_250522.bin"
        );
        assert!(!recorded[1].1);
    }

    #[test]
    fn fetch_flow_classifies_timeouts_and_failures() {
        let timeout = NetError {
            kind: NetErrorKind::Timeout,
            message: "timed out".to_string(),
        };
        let get = move |_: &str, _: bool| -> Result<Vec<u8>, NetError> { Err(timeout.clone()) };
        let error = fetch_remote_firmware_with(
            "https://example.test/index.txt",
            VideoChipKind::Ms2130s,
            &get,
        )
        .unwrap_err();
        assert_eq!(error.kind, NetErrorKind::Timeout);

        let get =
            |_: &str, _: bool| -> Result<Vec<u8>, NetError> { Ok(b"# only comments\n\n".to_vec()) };
        let error = fetch_remote_firmware_with(
            "https://example.test/index.txt",
            VideoChipKind::Ms2130s,
            &get,
        )
        .unwrap_err();
        assert_eq!(error.kind, NetErrorKind::Failed);
    }
}
