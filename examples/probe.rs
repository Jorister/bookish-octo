//! Hardware capability probe: D3D11 device, MF video processor, and the list of
//! hardware video encoder MFTs available on this machine.
//!
//! Run with: cargo run --example probe

// Same rationale as the library: these helpers are thin Win32 wrappers whose
// callers already hold the unsafe contract.
#![allow(unsafe_op_in_unsafe_fn)]

use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::*;
use windows::core::*;

fn main() {
    unsafe {
        if let Err(e) = run() {
            eprintln!("probe failed: {e:?}");
            std::process::exit(1);
        }
    }
}

unsafe fn run() -> Result<()> {
    CoInitializeEx(None, COINIT_MULTITHREADED).ok()?;
    MFStartup(MF_VERSION, 0)?;

    println!("== D3D11 device ==");
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let mut dev: Option<ID3D11Device> = None;
    let mut got_level = D3D_FEATURE_LEVEL_11_0;
    let mut ctx: Option<ID3D11DeviceContext> = None;
    D3D11CreateDevice(
        None,
        D3D_DRIVER_TYPE_HARDWARE,
        HMODULE::default(),
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
        Some(&levels),
        D3D11_SDK_VERSION,
        Some(&mut dev),
        Some(&mut got_level),
        Some(&mut ctx),
    )?;
    let dev = dev.unwrap();
    let _ctx = ctx.unwrap();
    let mt: ID3D11Multithread = dev.cast()?;
    let _ = mt.SetMultithreadProtected(true);

    let dxgi_dev: IDXGIDevice = dev.cast()?;
    let adapter = dxgi_dev.GetAdapter()?;
    let desc = adapter.GetDesc()?;
    println!(
        "  adapter: {} (feature level {:?})",
        PCWSTR(desc.Description.as_ptr())
            .to_string()
            .unwrap_or_default(),
        got_level
    );

    println!("\n== DXGI device manager ==");
    let mut token = 0u32;
    let mut mgr: Option<IMFDXGIDeviceManager> = None;
    MFCreateDXGIDeviceManager(&mut token, &mut mgr)?;
    let mgr = mgr.unwrap();
    mgr.ResetDevice(&dev, token)?;
    println!("  ok, reset token = {token}");

    println!("\n== Video Processor MFT ==");
    println!("  skipped: using custom BGRA->NV12 shader instead");

    for (label, subtype) in [("H.264", MFVideoFormat_H264), ("HEVC", MFVideoFormat_HEVC)] {
        println!("\n== {label} hardware encoders ==");
        let out = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: subtype,
        };
        let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        let hr = MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            MFT_ENUM_FLAG_ALL,
            None,
            Some(&out),
            &mut acts,
            &mut count,
        );
        if hr.is_err() {
            println!("  enumeration failed: {hr:?}");
            continue;
        }
        if count == 0 {
            println!("  none");
            continue;
        }
        let list = std::slice::from_raw_parts(acts, count as usize);
        for (i, act) in list.iter().enumerate() {
            let act = match act {
                Some(a) => a,
                None => continue,
            };
            let name = friendly_name(act).unwrap_or_else(|| "<unnamed>".into());
            let hw = act
                .GetStringLength(&MFT_ENUM_HARDWARE_URL_Attribute)
                .map(|_| true)
                .unwrap_or(false);
            let mut d3d11 = false;
            let mut async_mft = false;
            if let Ok(t) = act.ActivateObject::<IMFTransform>() {
                if let Ok(a) = t.GetAttributes() {
                    d3d11 = a
                        .GetUINT32(&MF_SA_D3D11_AWARE)
                        .map(|v| v != 0)
                        .unwrap_or(false);
                }
                async_mft = t
                    .GetAttributes()
                    .map(|a| {
                        a.GetUINT32(&MF_TRANSFORM_ASYNC)
                            .map(|v| v != 0)
                            .unwrap_or(false)
                    })
                    .unwrap_or(false);
            }
            println!("  [{i}] {name}\n       hardware={hw} d3d11={d3d11} async={async_mft}");
        }
        CoTaskMemFree(Some(acts as *const core::ffi::c_void));
    }

    println!("\n== audio endpoints ==");
    probe_audio_endpoints();

    println!("\n== audio encoders ==");
    probe_audio_encoders();

    println!("\n== done ==");
    let _ = MFShutdown();
    Ok(())
}

/// List the default render/capture devices and the shared-mode mix format, which
/// is what WASAPI loopback will hand us.
unsafe fn probe_audio_endpoints() {
    use windows::Win32::Media::Audio::*;
    use windows::Win32::System::Com::*;

    let enumerator: IMMDeviceEnumerator =
        match CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL) {
            Ok(e) => e,
            Err(e) => {
                println!("  CoCreateInstance(MMDeviceEnumerator) failed: {e:?}");
                return;
            }
        };

    for (flow, label) in [(eRender, "render"), (eCapture, "capture")] {
        let dev = match enumerator.GetDefaultAudioEndpoint(flow, eConsole) {
            Ok(d) => d,
            Err(e) => {
                println!("  default {label}: unavailable ({e:?})");
                continue;
            }
        };
        let id = dev
            .GetId()
            .ok()
            .map(|s| s.to_string().unwrap_or_default())
            .unwrap_or_default();
        // WAAPI style: shorten the endpoint ID for readability.
        let short = id.rsplit('.').next().unwrap_or(&id).to_string();
        let client: IAudioClient = match dev.Activate(CLSCTX_ALL, None) {
            Ok(c) => c,
            Err(e) => {
                println!("  {label}: IAudioClient activation failed: {e:?}");
                continue;
            }
        };
        match client.GetMixFormat() {
            Ok(fmt) => {
                let (sr, ch, bits, tag) = {
                    let f = *fmt;
                    (
                        f.nSamplesPerSec,
                        f.nChannels,
                        f.wBitsPerSample,
                        f.wFormatTag,
                    )
                };
                println!("  {label}: {short} mix {sr} Hz, {ch} ch, {bits} bits, tag 0x{tag:04x}");
                CoTaskMemFree(Some(fmt as *const core::ffi::c_void));
            }
            Err(e) => println!("  {label}: {short} GetMixFormat failed: {e:?}"),
        }

        if flow == eRender {
            // The thing we actually rely on: loopback initialize on the render
            // endpoint.
            if let Ok(client2) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) {
                if let Ok(fmt) = client2.GetMixFormat() {
                    let flags = AUDCLNT_STREAMFLAGS_LOOPBACK | AUDCLNT_STREAMFLAGS_EVENTCALLBACK;
                    let hr = client2.Initialize(
                        AUDCLNT_SHAREMODE_SHARED,
                        flags,
                        10_000_000, // 1 s
                        0,
                        fmt,
                        None,
                    );
                    println!("  loopback initialize (mix format): {hr:?}");
                    CoTaskMemFree(Some(fmt as *const core::ffi::c_void));
                }
            }
        }

        // Can WASAPI do the format conversion for us? If so we can ask every
        // device for 48 kHz stereo s16 and skip our own resampler.
        if let Ok(client3) = dev.Activate::<IAudioClient>(CLSCTX_ALL, None) {
            let fmt48 = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 2,
                nSamplesPerSec: 48_000,
                nAvgBytesPerSec: 48_000 * 4,
                nBlockAlign: 4,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            let flags = if flow == eRender {
                AUDCLNT_STREAMFLAGS_LOOPBACK
                    | AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM
                    | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
            } else {
                AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY
            };
            let hr =
                client3.Initialize(AUDCLNT_SHAREMODE_SHARED, flags, 10_000_000, 0, &fmt48, None);
            println!("  {label} initialize (48k stereo s16, autoconvert): {hr:?}");
        }
    }
}

/// List audio encoder MFTs capable of AAC/MP3, and check which input types the
/// AAC encoder advertises.
unsafe fn probe_audio_encoders() {
    use windows::Win32::Media::MediaFoundation::*;
    use windows::Win32::System::Com::CoTaskMemFree;

    for (label, subtype) in [("AAC", MFAudioFormat_AAC), ("MP3", MFAudioFormat_MP3)] {
        println!("  -- {label} output --");
        let out = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Audio,
            guidSubtype: subtype,
        };
        let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0u32;
        let hr = MFTEnumEx(
            MFT_CATEGORY_AUDIO_ENCODER,
            MFT_ENUM_FLAG_ALL | MFT_ENUM_FLAG_SORTANDFILTER,
            None,
            Some(&out),
            &mut acts,
            &mut count,
        );
        if hr.is_err() {
            println!("     enumeration failed: {hr:?}");
            continue;
        }
        if count == 0 {
            println!("     none");
            continue;
        }
        let list = std::slice::from_raw_parts(acts, count as usize);
        for (i, act) in list.iter().enumerate() {
            let Some(act) = act else { continue };
            let name = friendly_name(act).unwrap_or_else(|| "<unnamed>".into());
            match act.ActivateObject::<IMFTransform>() {
                Ok(t) => {
                    let mut inputs = Vec::new();
                    for idx in 0..8 {
                        let Ok(mt) = t.GetInputAvailableType(0, idx) else {
                            break;
                        };
                        let st = mt.GetGUID(&MF_MT_SUBTYPE).unwrap_or_default();
                        let ch = mt.GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS).unwrap_or(0);
                        let sr = mt.GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND).unwrap_or(0);
                        let bits = mt.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).unwrap_or(0);
                        let code = subtype_code(&st);
                        inputs.push(format!("{code} {sr}Hz/{ch}ch/{bits}bit"));
                    }
                    println!(
                        "     [{i}] {name}\n          inputs: {}",
                        if inputs.is_empty() {
                            "<none>".to_string()
                        } else {
                            inputs.join(", ")
                        }
                    );
                }
                Err(e) => println!("     [{i}] {name} (activate failed: {e:?})"),
            }
        }
        CoTaskMemFree(Some(acts as *const core::ffi::c_void));
    }
}

fn subtype_code(guid: &windows::core::GUID) -> &'static str {
    use windows::Win32::Media::MediaFoundation::*;
    let g = *guid;
    if g == MFAudioFormat_PCM {
        "PCM"
    } else if g == MFAudioFormat_Float {
        "Float"
    } else if g == MFAudioFormat_AAC {
        "AAC"
    } else if g == MFAudioFormat_ADTS {
        "ADTS"
    } else if g == MFAudioFormat_MP3 {
        "MP3"
    } else {
        "other"
    }
}

unsafe fn friendly_name(act: &IMFActivate) -> Option<String> {
    let mut pw = PWSTR::null();
    let mut len = 0u32;
    act.GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &mut pw, &mut len)
        .ok()?;
    let s = pw.to_string().ok();
    CoTaskMemFree(Some(pw.0 as *const core::ffi::c_void));
    s
}
