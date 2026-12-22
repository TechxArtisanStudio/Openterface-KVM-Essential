//! Host clipboard text reader for Host Paste (macOS / Linux / Windows).

#[cfg(target_os = "windows")]
mod platform {
    use std::sync::Mutex;

    use ::windows::Win32::Foundation::HGLOBAL;
    use ::windows::Win32::System::DataExchange::{
        CloseClipboard, GetClipboardData, IsClipboardFormatAvailable, OpenClipboard,
    };
    use ::windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};

    const CF_UNICODETEXT_FORMAT: u32 = 13;

    static CLIPBOARD_LOCK: Mutex<()> = Mutex::new(());

    pub fn read_text() -> Result<String, String> {
        let _guard = CLIPBOARD_LOCK
            .lock()
            .map_err(|_| "clipboard lock poisoned".to_string())?;
        unsafe {
            OpenClipboard(None).map_err(|error| format!("open clipboard: {error}"))?;
            let result = read_locked();
            let _ = CloseClipboard();
            result
        }
    }

    unsafe fn read_locked() -> Result<String, String> {
        if IsClipboardFormatAvailable(CF_UNICODETEXT_FORMAT).is_err() {
            return Err("clipboard has no text".to_string());
        }
        let handle = GetClipboardData(CF_UNICODETEXT_FORMAT)
            .map_err(|error| format!("get clipboard data: {error}"))?;
        if handle.0.is_null() {
            return Ok(String::new());
        }
        let global = HGLOBAL(handle.0);
        let pointer = GlobalLock(global) as *const u16;
        if pointer.is_null() {
            return Err("lock clipboard memory failed".to_string());
        }
        let bytes = GlobalSize(global);
        let units = bytes / std::mem::size_of::<u16>();
        let slice = std::slice::from_raw_parts(pointer, units);
        let text = decode_utf16_units(slice);
        let _ = GlobalUnlock(global);
        Ok(text)
    }

    fn decode_utf16_units(units: &[u16]) -> String {
        let end = units
            .iter()
            .position(|&unit| unit == 0)
            .unwrap_or(units.len());
        String::from_utf16_lossy(&units[..end])
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn decodes_utf16_until_nul() {
            let units = [
                b'P' as u16,
                b'a' as u16,
                b's' as u16,
                b't' as u16,
                b'e' as u16,
                0,
                b'X' as u16,
            ];
            assert_eq!(decode_utf16_units(&units), "Paste");
            assert_eq!(decode_utf16_units(&[]), "");
        }
    }
}

#[cfg(target_os = "linux")]
mod platform {
    use std::process::Command;

    /// Command-line clipboard readers tried in order. There is no stable
    /// desktop-neutral clipboard API on Linux, so we shell out to the common
    /// tools: `wl-paste` for Wayland sessions (preferred when
    /// `WAYLAND_DISPLAY` is set), plus `xclip`/`xsel` for X11/XWayland.
    struct Reader {
        program: &'static str,
        args: &'static [&'static str],
    }

    const WAYLAND_READERS: &[Reader] = &[Reader {
        program: "wl-paste",
        args: &["--no-newline"],
    }];
    const X11_READERS: &[Reader] = &[
        Reader {
            program: "xclip",
            args: &["-selection", "clipboard", "-o"],
        },
        Reader {
            program: "xsel",
            args: &["--clipboard", "--output"],
        },
    ];

    pub fn read_text() -> Result<String, String> {
        let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some_and(|value| !value.is_empty());
        let ordered: Vec<&Reader> = if wayland {
            WAYLAND_READERS
                .iter()
                .chain(X11_READERS.iter())
                .collect()
        } else {
            X11_READERS
                .iter()
                .chain(WAYLAND_READERS.iter())
                .collect()
        };
        let mut errors = Vec::new();
        for reader in ordered {
            match Command::new(reader.program).args(reader.args).output() {
                Ok(output) if output.status.success() => {
                    return Ok(String::from_utf8_lossy(&output.stdout).into_owned());
                }
                Ok(output) => {
                    let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
                    errors.push(format!(
                        "{} failed ({}{})",
                        reader.program,
                        output.status,
                        if detail.is_empty() {
                            String::new()
                        } else {
                            format!(": {detail}")
                        }
                    ));
                }
                Err(error) => {
                    errors.push(format!("{} failed to start: {error}", reader.program));
                }
            }
        }
        Err(format!(
            "no clipboard tool available ({})",
            errors.join("; ")
        ))
    }
}

#[cfg(target_os = "macos")]
mod platform {
    use std::process::Command;

    pub fn read_text() -> Result<String, String> {
        let output = Command::new("/usr/bin/pbpaste")
            .output()
            .map_err(|error| format!("pbpaste failed to start: {error}"))?;
        if !output.status.success() {
            return Err(format!(
                "pbpaste failed ({})",
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
        Ok(String::from_utf8_lossy(&output.stdout).into_owned())
    }
}

pub fn read_clipboard_text() -> Result<String, String> {
    platform::read_text()
}
