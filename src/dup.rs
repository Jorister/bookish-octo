//! DXGI Desktop Duplication capture.
//!
//! The reason this backend exists: Windows Graphics Capture draws a yellow
//! border around the captured display, and the API that hides it
//! (`IGraphicsCaptureSession3::SetIsBorderRequired`) only exists from build
//! 20348 onwards, plus needs a package capability. Desktop Duplication is the
//! documented, pre-WGC way to read the composed desktop and has no border at
//! all. It is what OBS's normal display capture uses.
//!
//! Like WGC this is a passive OS API: no injection, no hooks, nothing that
//! touches the game process, so it is anti-cheat safe. It also matches what
//! windowed-fullscreen games present to the desktop.
//!
//! Frames are copied into a private texture before the duplication surface is
//! released, so a desktop update can never overwrite pixels that are still
//! queued for the converter.

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::LUID;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_SESSION_DISCONNECTED,
    DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO, DXGI_OUTPUT_DESC, IDXGIDevice, IDXGIFactory1,
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::core::{HRESULT, IUnknown, Interface};

/// 100 ns ticks per second, matching Media Foundation timestamps.
const TICKS: i64 = 10_000_000;

/// `E_ACCESSDENIED` shows up when the secure desktop (UAC / lock screen) takes
/// over; it is temporary, so the buffer keeps running and skips those frames.
const E_ACCESSDENIED: HRESULT = HRESULT(0x8007_0005u32 as i32);

pub struct DesktopDuplication {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    monitor: HMONITOR,
    output: IDXGIOutput1,
    duplication: IDXGIOutputDuplication,
    /// Private copy of the last desktop frame, so `ReleaseFrame` is safe.
    copy: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
    qpc_freq: i64,
    secure_desktop_logged: bool,
}

impl DesktopDuplication {
    /// Start duplicating the output that shows `monitor`.
    pub fn open(device: &ID3D11Device, monitor: HMONITOR) -> Result<Self> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
            let (adapter, output, width, height) = find_output(&factory, monitor)?;

            // Duplication only works when the device lives on the adapter that
            // drives the output. On a single-GPU machine this always matches;
            // on a laptop with a muxed iGPU it can legitimately refuse.
            let dxgi_device: IDXGIDevice = device.cast().context("IDXGIDevice")?;
            let device_adapter = dxgi_device.GetAdapter().context("device adapter")?;
            let device_luid: LUID = device_adapter.GetDesc()?.AdapterLuid;
            let output_luid = adapter.GetDesc()?.AdapterLuid;
            if device_luid.LowPart != output_luid.LowPart
                || device_luid.HighPart != output_luid.HighPart
            {
                bail!(
                    "the display is driven by a different GPU than the encoder; \
                     use the Windows Graphics Capture backend instead"
                );
            }

            let unknown: IUnknown = device.cast()?;
            let duplication = output
                .DuplicateOutput(&unknown)
                .context("DuplicateOutput")?;

            let mut freq = 0i64;
            let _ = QueryPerformanceFrequency(&mut freq);
            let context = device.GetImmediateContext().context("immediate context")?;

            Ok(Self {
                device: device.clone(),
                context,
                monitor,
                output,
                duplication,
                copy: None,
                width,
                height,
                qpc_freq: freq.max(1),
                secure_desktop_logged: false,
            })
        }
    }

    pub fn size(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    /// Wait up to `timeout_ms` for the next desktop update. Returns the frame's
    /// timestamp in 100 ns units and a private copy of the pixels.
    pub fn acquire(&mut self, timeout_ms: u32) -> Result<Option<(i64, ID3D11Texture2D)>> {
        let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;

        let acquired = unsafe {
            self.duplication
                .AcquireNextFrame(timeout_ms, &mut info, &mut resource)
        };
        let code = match acquired {
            Ok(()) => None,
            Err(e) => Some(e.code()),
        };
        if let Some(code) = code {
            if code == DXGI_ERROR_WAIT_TIMEOUT {
                return Ok(None);
            }
            if code == DXGI_ERROR_ACCESS_LOST || code == DXGI_ERROR_SESSION_DISCONNECTED {
                self.reopen().context("re-acquire desktop duplication")?;
                return Ok(None);
            }
            if code == E_ACCESSDENIED {
                if !self.secure_desktop_logged {
                    self.secure_desktop_logged = true;
                    crate::config::log_line(
                        "capture: desktop is locked or a secure prompt is up; pausing frames",
                    );
                }
                return Ok(None);
            }
            return Err(windows::core::Error::from(code)).context("AcquireNextFrame");
        }

        let result = self.copy_frame(&info, resource.as_ref());
        // ReleaseFrame must happen exactly once per successful acquire, even if
        // copying failed, or the next AcquireNextFrame stalls.
        unsafe {
            let _ = self.duplication.ReleaseFrame();
        }
        self.secure_desktop_logged = false;
        result
    }

    fn copy_frame(
        &mut self,
        info: &DXGI_OUTDUPL_FRAME_INFO,
        resource: Option<&IDXGIResource>,
    ) -> Result<Option<(i64, ID3D11Texture2D)>> {
        let Some(resource) = resource else {
            return Ok(None);
        };
        // Pointer-only updates carry no new desktop image; the worker already
        // duplicates the newest frame on a timer, so dropping these is cheaper
        // than encoding an identical picture.
        if info.LastPresentTime <= 0 && info.AccumulatedFrames == 0 {
            return Ok(None);
        }

        let texture: ID3D11Texture2D = resource.cast().context("duplicated resource")?;
        self.ensure_copy(&texture)?;
        let copy = self
            .copy
            .as_ref()
            .expect("copy texture created above")
            .clone();
        unsafe {
            self.context.CopyResource(&copy, &texture);
        }

        let pts = if info.LastPresentTime > 0 {
            self.to_ticks(info.LastPresentTime)
        } else {
            now_ticks()
        };
        Ok(Some((pts, copy)))
    }

    /// Keep a private texture that matches the duplication surface. Its
    /// lifetime is independent of the frame the OS hands out.
    fn ensure_copy(&mut self, source: &ID3D11Texture2D) -> Result<()> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&mut desc) };
        if let Some(copy) = &self.copy {
            let mut have = D3D11_TEXTURE2D_DESC::default();
            unsafe { copy.GetDesc(&mut have) };
            if have.Width == desc.Width
                && have.Height == desc.Height
                && have.Format == desc.Format
                && have.SampleDesc.Count == desc.SampleDesc.Count
            {
                return Ok(());
            }
        }
        desc.Usage = D3D11_USAGE_DEFAULT;
        desc.BindFlags = 0;
        desc.CPUAccessFlags = 0;
        desc.MiscFlags = 0;
        desc.MipLevels = 1;
        desc.ArraySize = 1;
        let mut texture: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut texture)) }
            .context("create duplication copy texture")?;
        let texture = texture.context("CreateTexture2D returned no texture")?;
        self.copy = Some(texture);
        Ok(())
    }

    /// Re-create the duplication after a display mode change, lock screen or
    /// driver reset. The device and output handle stay valid in practice, but
    /// re-enumerating costs nothing and covers a monitor being re-attached.
    fn reopen(&mut self) -> Result<()> {
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1().context("CreateDXGIFactory1")?;
            let (_adapter, output, width, height) = find_output(&factory, self.monitor)?;
            let unknown: IUnknown = self.device.cast()?;
            self.output = output;
            self.duplication = self
                .output
                .DuplicateOutput(&unknown)
                .context("DuplicateOutput (reopen)")?;
            self.copy = None;
            self.width = width;
            self.height = height;
        }
        crate::config::log_line("capture: desktop duplication re-acquired after a display change");
        Ok(())
    }

    fn to_ticks(&self, qpc: i64) -> i64 {
        (qpc as u128 * TICKS as u128 / self.qpc_freq as u128) as i64
    }
}

/// Locate the adapter and output that display `monitor`.
fn find_output(
    factory: &IDXGIFactory1,
    monitor: HMONITOR,
) -> Result<(
    windows::Win32::Graphics::Dxgi::IDXGIAdapter1,
    IDXGIOutput1,
    u32,
    u32,
)> {
    unsafe {
        for i in 0.. {
            let Ok(adapter) = factory.EnumAdapters1(i) else {
                break;
            };
            for j in 0.. {
                let Ok(output) = adapter.EnumOutputs(j) else {
                    break;
                };
                let desc: DXGI_OUTPUT_DESC = output.GetDesc().context("IDXGIOutput::GetDesc")?;
                if desc.Monitor != monitor {
                    continue;
                }
                let RECT {
                    left,
                    top,
                    right,
                    bottom,
                } = desc.DesktopCoordinates;
                let width = (right - left).max(0) as u32;
                let height = (bottom - top).max(0) as u32;
                return Ok((adapter, output.cast()?, width, height));
            }
        }
    }
    bail!("no DXGI output is attached to the selected monitor")
}

fn now_ticks() -> i64 {
    let mut freq = 0i64;
    let mut qpc = 0i64;
    unsafe {
        if QueryPerformanceFrequency(&mut freq).is_err() || freq <= 0 {
            return 0;
        }
        if QueryPerformanceCounter(&mut qpc).is_err() {
            return 0;
        }
    }
    (qpc as u128 * TICKS as u128 / freq as u128) as i64
}
