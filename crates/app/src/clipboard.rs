//! Host clipboard text reader for Host Paste (macOS / Windows).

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
