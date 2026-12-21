//! Host-independent audio device descriptors and matching rules.
//!
//! Auto-selection only ever picks an Openterface USB audio input device:
//!
//! 1. a CoreAudio `model_uid` such as `"USB3 Digital Audio:345F:2132"` whose
//!    trailing `VID:PID` belongs to a supported Openterface composite device
//!    (Mini-KVM `534D:2109`, KVM-GO Gen3 `345F:2132`, V3 `345F:2109`);
//! 2. otherwise a legacy name/UID/model/manufacturer containing
//!    `"Openterface"` (case-insensitive).
//!
//! When nothing matches the result is an error and callers must stay silent:
//! the system default microphone or arbitrary USB audio input is never used.
//! Output goes to the system default output device.

use std::fmt;

use serde::Serialize;

use crate::format::{negotiate_format, AudioFormat, SampleFormat, TARGET_LATENCY_MS};

/// USB composite IDs of supported Openterface KVM devices.
pub const OPENTERFACE_USB_IDS: [(u16, u16); 3] =
    [(0x534D, 0x2109), (0x345F, 0x2132), (0x345F, 0x2109)];

/// Reduced view of a host audio device (CoreAudio HAL on macOS).
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AudioDeviceDescriptor {
    /// OS unique device id (CoreAudio `kAudioDevicePropertyDeviceUID`).
    pub uid: String,
    pub name: String,
    /// CoreAudio `kAudioDevicePropertyModelUID`, e.g. `"USB3 Digital Audio:345F:2132"`.
    pub model_uid: String,
    pub manufacturer: String,
    /// Four-character transport code (`"usb"`, `"bltn"`, `"hdmi"`, `"virt"`).
    pub transport: String,
    pub input_channels: u16,
    pub output_channels: u16,
    pub sample_rate: u32,
    pub is_default_input: bool,
    pub is_default_output: bool,
    /// USB vendor/product id when the host can resolve the endpoint's parent
    /// device (Windows MMDevices registry instance path).
    #[serde(default)]
    pub vendor_id: Option<u16>,
    #[serde(default)]
    pub product_id: Option<u16>,
}

impl AudioDeviceDescriptor {
    pub fn has_input(&self) -> bool {
        self.input_channels > 0
    }

    pub fn has_output(&self) -> bool {
        self.output_channels > 0
    }
}

/// Selected audio input device and why it was chosen.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioInputSelection {
    pub index: usize,
    pub uid: String,
    /// `"requested"`, `"matched:345f:2132"` or `"matched:name"`.
    pub reason: String,
    pub matched_vid_pid: Option<(u16, u16)>,
}

/// Why no usable audio input/output device could be selected.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum AudioMatchError {
    #[error("{0}")]
    NotFound(String),
    #[error("{0}")]
    Unsupported(String),
}

/// Parse the trailing `VID:PID` from a CoreAudio model UID.
///
/// `"USB3 Digital Audio:345F:2132"` -> `Some((0x345F, 0x2132))`.
pub fn parse_model_uid_vid_pid(model_uid: &str) -> Option<(u16, u16)> {
    let mut parts = model_uid.rsplit(':');
    let pid = parts.next()?;
    let vid = parts.next()?;
    if vid.len() != 4 || pid.len() != 4 {
        return None;
    }
    if !vid.bytes().all(|byte| byte.is_ascii_hexdigit())
        || !pid.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return None;
    }
    let vendor = u16::from_str_radix(vid, 16).ok()?;
    let product = u16::from_str_radix(pid, 16).ok()?;
    Some((vendor, product))
}

/// True when `vid:pid` belongs to a supported Openterface composite device.
pub fn is_openterface_usb_id(vendor_id: u16, product_id: u16) -> bool {
    OPENTERFACE_USB_IDS.contains(&(vendor_id, product_id))
}

/// Legacy name/model/uid/manufacturer match for `"Openterface"`.
pub fn device_mentions_openterface(device: &AudioDeviceDescriptor) -> bool {
    [
        device.name.as_str(),
        device.uid.as_str(),
        device.model_uid.as_str(),
        device.manufacturer.as_str(),
    ]
    .iter()
    .any(|field| field.to_ascii_lowercase().contains("openterface"))
}

fn device_vid_pid(device: &AudioDeviceDescriptor) -> Option<(u16, u16)> {
    if let (Some(vendor), Some(product)) = (device.vendor_id, device.product_id) {
        if vendor != 0 && product != 0 {
            return Some((vendor, product));
        }
    }
    parse_model_uid_vid_pid(&device.model_uid).or_else(|| {
        // Some hosts put the id in the UID instead, e.g. `...:345F:2132:...`.
        let lowercase = device.uid.to_ascii_lowercase();
        for (vid, pid) in OPENTERFACE_USB_IDS {
            let token = format!(":{vid:04x}:{pid:04x}");
            if lowercase.contains(&token) {
                return Some((vid, pid));
            }
        }
        None
    })
}

/// Select the capture input device.
///
/// `requested` (an explicit `--device <uid>`) overrides auto-matching for
/// diagnostics but still requires an input-capable device. Without it only an
/// Openterface USB audio input is accepted; anything else yields an error so
/// the caller stays muted.
pub fn match_audio_input(
    devices: &[AudioDeviceDescriptor],
    requested: Option<&str>,
) -> Result<AudioInputSelection, AudioMatchError> {
    if let Some(requested) = requested {
        let Some((index, device)) = devices
            .iter()
            .enumerate()
            .find(|(_, device)| device.uid == requested)
        else {
            let available: Vec<&str> = devices
                .iter()
                .filter(|device| device.has_input())
                .map(|device| device.uid.as_str())
                .collect();
            return Err(AudioMatchError::NotFound(format!(
                "requested audio input device '{requested}' was not found (input devices: {})",
                if available.is_empty() {
                    "none".to_string()
                } else {
                    available.join(", ")
                }
            )));
        };
        if !device.has_input() {
            return Err(AudioMatchError::NotFound(format!(
                "requested audio device '{requested}' has no capture channels"
            )));
        }
        return Ok(AudioInputSelection {
            index,
            uid: device.uid.clone(),
            reason: "requested".to_string(),
            matched_vid_pid: device_vid_pid(device),
        });
    }

    for (index, device) in devices.iter().enumerate() {
        if !device.has_input() {
            continue;
        }
        if let Some((vendor, product)) = device_vid_pid(device) {
            if is_openterface_usb_id(vendor, product) {
                return Ok(AudioInputSelection {
                    index,
                    uid: device.uid.clone(),
                    reason: format!("matched:{vendor:04x}:{product:04x}"),
                    matched_vid_pid: Some((vendor, product)),
                });
            }
        }
    }
    for (index, device) in devices.iter().enumerate() {
        if device.has_input() && device_mentions_openterface(device) {
            return Ok(AudioInputSelection {
                index,
                uid: device.uid.clone(),
                reason: "matched:name".to_string(),
                matched_vid_pid: device_vid_pid(device),
            });
        }
    }
    Err(AudioMatchError::NotFound(
        "no Openterface USB audio input device found; staying silent (the system default microphone is never used)"
            .to_string(),
    ))
}

/// Index of the system default output device, when it has output channels.
pub fn select_audio_output(devices: &[AudioDeviceDescriptor]) -> Option<usize> {
    devices
        .iter()
        .position(|device| device.is_default_output && device.has_output())
}

/// Choose the capture/playback format for a device from its nominal rate and
/// channel count: I16 at the nominal rate with 1-2 channels, falling back to
/// the shared preference table (`48 kHz / 2ch / i16`, then `44.1 kHz`).
pub fn negotiate_device_format(sample_rate: u32, channels: u16) -> Option<AudioFormat> {
    if channels == 0 {
        return None;
    }
    let usable_channels = channels.clamp(1, 2);
    let mut available = Vec::new();
    if (8_000..=192_000).contains(&sample_rate) {
        available.push(AudioFormat::new(
            sample_rate,
            usable_channels,
            SampleFormat::I16,
        ));
    }
    for pref in crate::format::default_preferences() {
        let adjusted = AudioFormat::new(pref.sample_rate, usable_channels, pref.sample_format);
        if !available.contains(&adjusted) {
            available.push(adjusted);
        }
    }
    let preferred = available.first().copied();
    negotiate_format(&available, preferred)
}

/// Default loopback ring latency in milliseconds.
pub fn default_latency_ms() -> u32 {
    TARGET_LATENCY_MS
}

impl fmt::Display for AudioInputSelection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{} ({})", self.uid, self.reason)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(
        uid: &str,
        name: &str,
        model_uid: &str,
        manufacturer: &str,
        input_channels: u16,
        output_channels: u16,
    ) -> AudioDeviceDescriptor {
        AudioDeviceDescriptor {
            uid: uid.to_string(),
            name: name.to_string(),
            model_uid: model_uid.to_string(),
            manufacturer: manufacturer.to_string(),
            transport: "usb".to_string(),
            input_channels,
            output_channels,
            sample_rate: 48_000,
            is_default_input: false,
            is_default_output: false,
            vendor_id: None,
            product_id: None,
        }
    }

    #[test]
    fn matches_windows_endpoint_by_usb_vid_pid_fields() {
        let mut windows_input = device(
            r"{0.0.1.00000000}.{146a655c-7333-4d17-b937-26d476dc4975}",
            "数字音频接口 (OpenterfaceA)",
            "",
            "OpenterfaceA",
            2,
            0,
        );
        windows_input.vendor_id = Some(0x345F);
        windows_input.product_id = Some(0x2132);
        let mut built_in = device(
            r"{0.0.1.00000000}.{08cc88f4-e99e-4909-8aea-bb91d158e564}",
            "麦克风 (Realtek Audio)",
            "",
            "Realtek",
            2,
            0,
        );
        built_in.vendor_id = Some(0x10EC);
        built_in.product_id = Some(0x0256);
        built_in.is_default_input = true;
        let selected = match_audio_input(&[built_in, windows_input], None).unwrap();
        assert_eq!(selected.reason, "matched:345f:2132");
        assert_eq!(selected.matched_vid_pid, Some((0x345F, 0x2132)));
    }

    fn kvmgo_audio() -> AudioDeviceDescriptor {
        device(
            "AppleUSBAudioEngine:MACROSILICON:USB3 Video:20210623:3",
            "USB2 Digital Audio",
            "USB3 Digital Audio:345F:2132",
            "MACROSILICON",
            2,
            0,
        )
    }

    fn mac_mini_speakers() -> AudioDeviceDescriptor {
        let mut speakers = device(
            "BuiltInSpeakerDevice",
            "Mac mini Speakers",
            "Speaker",
            "Apple Inc.",
            0,
            2,
        );
        speakers.transport = "bltn".to_string();
        speakers.sample_rate = 48_000;
        speakers.is_default_output = true;
        speakers
    }

    fn earpods_mic() -> AudioDeviceDescriptor {
        let mut mic = device(
            "AppleUSBAudioEngine:Apple, Inc.:EarPods:FCC63476YV:2",
            "EarPods Microphone",
            "EarPods:05AC:110B",
            "Apple, Inc.",
            1,
            0,
        );
        mic.is_default_input = true;
        mic.sample_rate = 44_100;
        mic
    }

    #[test]
    fn parses_model_uid_vid_pid() {
        assert_eq!(
            parse_model_uid_vid_pid("USB3 Digital Audio:345F:2132"),
            Some((0x345F, 0x2132))
        );
        assert_eq!(
            parse_model_uid_vid_pid("USB Audio:534d:2109"),
            Some((0x534D, 0x2109))
        );
        assert_eq!(
            parse_model_uid_vid_pid("EarPods:05AC:110B"),
            Some((0x05AC, 0x110B))
        );
        assert_eq!(parse_model_uid_vid_pid("iPhone Mic"), None);
        assert_eq!(parse_model_uid_vid_pid("broken:345:2132"), None);
        assert_eq!(parse_model_uid_vid_pid("broken:ZZZZ:2132"), None);
        assert_eq!(parse_model_uid_vid_pid(""), None);
    }

    #[test]
    fn matches_kvmgo_by_model_uid_vid_pid_not_default_mic() {
        let devices = vec![earpods_mic(), kvmgo_audio(), mac_mini_speakers()];
        let selected = match_audio_input(&devices, None).unwrap();
        assert_eq!(
            selected.uid,
            "AppleUSBAudioEngine:MACROSILICON:USB3 Video:20210623:3"
        );
        assert_eq!(selected.reason, "matched:345f:2132");
        assert_eq!(selected.matched_vid_pid, Some((0x345F, 0x2132)));
        assert_eq!(selected.index, 1);
        // The default microphone (05AC:110B) is never chosen.
        assert!(!is_openterface_usb_id(0x05AC, 0x110B));
    }

    #[test]
    fn matches_legacy_openterface_name_and_other_generations() {
        let legacy = device(
            "AppleUSBAudioEngine:Openterface:OpenterfaceA:1234:1",
            "OpenterfaceA",
            "Unknown",
            "Openterface",
            2,
            0,
        );
        let selected = match_audio_input(&[earpods_mic(), legacy.clone()], None).unwrap();
        assert_eq!(selected.index, 1);
        assert_eq!(selected.reason, "matched:name");
        assert_eq!(selected.matched_vid_pid, None);

        let v3 = device(
            "uid-v3",
            "USB Digital Audio",
            "USB3 Digital Audio:345F:2109",
            "MACROSILICON",
            2,
            0,
        );
        let selected = match_audio_input(&[earpods_mic(), v3], None).unwrap();
        assert_eq!(selected.reason, "matched:345f:2109");

        let mini = device(
            "uid-mini",
            "USB Audio",
            "USB Audio:534D:2109",
            "Openterface",
            2,
            0,
        );
        let selected = match_audio_input(&[earpods_mic(), mini], None).unwrap();
        assert_eq!(selected.reason, "matched:534d:2109");
    }

    #[test]
    fn stays_silent_when_only_unrelated_devices_exist() {
        let unrelated = vec![
            earpods_mic(),
            mac_mini_speakers(),
            device(
                "usb-speakers",
                "USB2 Digital Audio",
                "USB2 Digital Audio:AABB:CCDD",
                "Some Vendor",
                0,
                2,
            ),
        ];
        let error = match_audio_input(&unrelated, None).unwrap_err();
        assert!(error.to_string().contains("staying silent"));
        assert!(error.to_string().contains("never used"));

        let speaker_only = vec![device(
            "uid-openterface-output",
            "Openterface Speaker",
            "USB Audio:345F:2132",
            "Openterface",
            0,
            2,
        )];
        assert!(match_audio_input(&speaker_only, None).is_err());
    }

    #[test]
    fn requested_device_overrides_auto_match() {
        let devices = vec![earpods_mic(), kvmgo_audio()];
        let selected = match_audio_input(&devices, Some(&earpods_mic().uid)).unwrap();
        assert_eq!(selected.reason, "requested");
        assert_eq!(selected.index, 0);

        let missing = match_audio_input(&devices, Some("no-such-uid")).unwrap_err();
        assert!(missing.to_string().contains("no-such-uid"));
        assert!(missing.to_string().contains("AppleUSBAudioEngine"));

        let output_only = device("spk", "Speakers", "Speaker", "Apple", 0, 2);
        let error = match_audio_input(&[output_only], Some("spk")).unwrap_err();
        assert!(error.to_string().contains("no capture channels"));
    }

    #[test]
    fn output_selection_requires_system_default_output() {
        let mut earpods = mac_mini_speakers();
        earpods.uid = "default-output".to_string();
        earpods.is_default_output = true;
        let mut speakers = mac_mini_speakers();
        speakers.is_default_output = false;
        let devices = vec![earpods_mic(), kvmgo_audio(), speakers, earpods];
        let index = select_audio_output(&devices).unwrap();
        assert_eq!(devices[index].uid, "default-output");

        let no_default = vec![
            earpods_mic(),
            kvmgo_audio(),
            AudioDeviceDescriptor {
                is_default_output: false,
                ..mac_mini_speakers()
            },
        ];
        assert_eq!(select_audio_output(&no_default), None);
    }

    #[test]
    fn device_format_negotiation_table() {
        assert_eq!(
            negotiate_device_format(48_000, 2),
            Some(AudioFormat::new(48_000, 2, SampleFormat::I16))
        );
        assert_eq!(
            negotiate_device_format(44_100, 2),
            Some(AudioFormat::new(44_100, 2, SampleFormat::I16))
        );
        assert_eq!(
            negotiate_device_format(44_100, 1),
            Some(AudioFormat::new(44_100, 1, SampleFormat::I16))
        );
        assert_eq!(
            negotiate_device_format(48_000, 4),
            Some(AudioFormat::new(48_000, 2, SampleFormat::I16))
        );
        // Invalid nominal rate falls back to the preference table.
        assert_eq!(
            negotiate_device_format(0, 2),
            Some(AudioFormat::new(48_000, 2, SampleFormat::I16))
        );
        assert_eq!(
            negotiate_device_format(0, 1),
            Some(AudioFormat::new(48_000, 1, SampleFormat::I16))
        );
        // Unusual but valid rates are used directly.
        assert_eq!(
            negotiate_device_format(96_000, 2),
            Some(AudioFormat::new(96_000, 2, SampleFormat::I16))
        );
        assert_eq!(negotiate_device_format(48_000, 0), None);
    }
}
