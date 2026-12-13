//! Media Foundation / COM lifetime helpers.

use anyhow::Result;
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Media::MediaFoundation::{MF_VERSION, MFShutdown, MFStartup};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

/// Holds COM apartment + Media Foundation platform for the process lifetime.
pub struct MfGuard;

impl MfGuard {
    pub fn init() -> Result<Self> {
        unsafe {
            let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
            // RPC_E_CHANGED_MODE means somebody else already initialized this
            // thread with a different apartment: fine, we just do not own it.
            if hr.is_err() && hr != RPC_E_CHANGED_MODE {
                hr.ok()?;
            }
            MFStartup(MF_VERSION, 0)?;
        }
        Ok(Self)
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// Pack two u32 into the u64 layout Media Foundation uses for ratios
/// (frame rate, frame size, aspect ratio).
pub fn pack_u64(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

pub fn unpack_u64(v: u64) -> (u32, u32) {
    ((v >> 32) as u32, v as u32)
}
