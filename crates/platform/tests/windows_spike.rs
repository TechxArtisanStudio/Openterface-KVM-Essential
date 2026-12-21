//! W0 FFI spike: verify the `windows` crate links Media Foundation, WASAPI
//! (COM) and SetupAPI on the active Windows toolchain.

#![cfg(target_os = "windows")]

use windows::core::GUID;
use windows::Win32::Media::Audio::IMMDeviceEnumerator;
use windows::Win32::Media::MediaFoundation::{
    MFShutdown, MFStartup, MFSTARTUP_NOSOCKET, MF_VERSION,
};
use windows::Win32::System::Com::{
    CoCreateInstance, CoInitializeEx, CoUninitialize, CLSCTX_ALL, COINIT_MULTITHREADED,
};

const CLSID_MMDEVICE_ENUMERATOR: GUID = GUID::from_u128(0xbcde0395_e52f_467c_8e3d_c4579291692e);

#[test]
fn links_com_wasapi_and_media_foundation() {
    let initialized = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    // RPC_E_CHANGED_MODE is fine when another test initialized the thread as STA.
    assert!(
        initialized.is_ok() || initialized.0 == 0x8001_0106_u32 as i32,
        "CoInitializeEx failed: 0x{:08x}",
        initialized.0
    );

    // WASAPI endpoint enumerator (ole32 + MMDevAPI service).
    let enumerator: windows::core::Result<IMMDeviceEnumerator> =
        unsafe { CoCreateInstance(&CLSID_MMDEVICE_ENUMERATOR, None, CLSCTX_ALL) };
    assert!(
        enumerator.is_ok(),
        "CoCreateInstance(MMDeviceEnumerator) failed: {:?}",
        enumerator.err()
    );
    drop(enumerator);

    // Media Foundation startup/shutdown (mfplat + mfuuid).
    let started = unsafe { MFStartup(MF_VERSION, MFSTARTUP_NOSOCKET) };
    assert!(started.is_ok(), "MFStartup failed: {:?}", started.err());
    let stopped = unsafe { MFShutdown() };
    assert!(stopped.is_ok(), "MFShutdown failed: {:?}", stopped.err());

    unsafe { CoUninitialize() };
}
