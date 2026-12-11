//! H.264 and AAC encoding with Media Foundation.
//!
//! Encoders hold COM objects and are not `Send`: create and use each on one
//! thread. Every encoder joins its thread to the COM MTA and starts Media
//! Foundation for its own lifetime (both are reference counted).

use std::collections::VecDeque;
use std::mem::ManuallyDrop;
use std::ptr::null_mut;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use windows::Win32::Foundation::RPC_E_CHANGED_MODE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoTaskMemFree,
    CoUninitialize,
};
use windows::Win32::System::Variant::VARIANT;
use windows::core::{GUID, Interface, PWSTR};

use super::audio::AudioBlock;
use super::capture::VideoFrame;
use super::ts::adts_header;

const FPS: u32 = 30;
const GOP: u32 = 60;
const HW_BITRATE: u32 = 6_000_000;
const SW_BITRATE: u32 = 4_000_000;
const SAMPLE_RATE: u32 = 48_000;
const CHANNELS: u32 = 2;
/// 160 kbit/s.
const AAC_BYTES_PER_SEC: u32 = 20_000;
/// Interleaved samples per AAC frame (1024 per channel).
const AAC_FRAME_SAMPLES: usize = 1024 * CHANNELS as usize;
/// 1024 samples at 48 kHz in 90 kHz ticks.
const AAC_FRAME_TICKS: u64 = 1920;
/// Inputs an async MFT may hold back before `encode` waits for it.
const MAX_PENDING: usize = 3;
const STALL_TIMEOUT: Duration = Duration::from_secs(2);

pub struct EncodedVideo {
    /// 90 kHz.
    pub pts: u64,
    pub key: bool,
    /// Annex B with 4-byte start codes; keyframes carry SPS and PPS.
    pub annexb: Vec<u8>,
}

pub struct EncodedAudio {
    /// 90 kHz.
    pub pts: u64,
    /// One raw AAC-LC frame behind an ADTS header.
    pub adts: Vec<u8>,
}

/// `PARTYWATCH_SOFTWARE_ENCODER=1` skips the hardware encoder.
pub fn force_software() -> bool {
    std::env::var("PARTYWATCH_SOFTWARE_ENCODER").is_ok_and(|v| v == "1")
}

/// COM (MTA) and Media Foundation for the lifetime of one encoder.
struct MfGuard {
    com: bool,
}

impl MfGuard {
    fn start() -> Result<MfGuard> {
        // SAFETY: plain initialisation calls, balanced in `drop`.
        let hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        let com = hr.is_ok();
        if !com && hr != RPC_E_CHANGED_MODE {
            hr.ok().context("CoInitializeEx")?;
        }
        if let Err(e) = unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) } {
            if com {
                unsafe { CoUninitialize() };
            }
            return Err(e).context("MFStartup");
        }
        Ok(MfGuard { com })
    }
}

impl Drop for MfGuard {
    fn drop(&mut self) {
        // SAFETY: paired with the successful calls in `start`.
        unsafe {
            let _ = MFShutdown();
            if self.com {
                CoUninitialize();
            }
        }
    }
}

pub struct VideoEncoder {
    transform: IMFTransform,
    codec: Option<ICodecAPI>,
    /// Set for async (hardware) MFTs.
    events: Option<IMFMediaEventGenerator>,
    activate: Option<IMFActivate>,
    _manager: Option<IMFDXGIDeviceManager>,
    /// Software path: GPU → CPU copy, created on the first frame.
    staging: Option<(ID3D11DeviceContext, ID3D11Texture2D)>,
    name: String,
    w: u32,
    h: u32,
    provides_samples: bool,
    out_size: u32,
    seq_header: Vec<u8>,
    pending: VecDeque<IMFSample>,
    need_input: u32,
    last_pts: u64,
    _mf: MfGuard,
}

impl VideoEncoder {
    /// First hardware H.264 MFT that takes the DXGI device manager and the
    /// settings; frames stay on the GPU.
    pub fn hardware(device: &ID3D11Device, w: u32, h: u32) -> Result<VideoEncoder> {
        let mf = MfGuard::start()?;
        let input = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_NV12,
        };
        let output = MFT_REGISTER_TYPE_INFO {
            guidMajorType: MFMediaType_Video,
            guidSubtype: MFVideoFormat_H264,
        };
        let mut list: *mut Option<IMFActivate> = null_mut();
        let mut count = 0u32;
        // SAFETY: out pointers are valid; the returned array is read once and
        // freed, its entries are moved out (each released on drop).
        let activates: Vec<IMFActivate> = unsafe {
            MFTEnumEx(
                MFT_CATEGORY_VIDEO_ENCODER,
                MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SORTANDFILTER,
                Some(&raw const input),
                Some(&raw const output),
                &raw mut list,
                &raw mut count,
            )
            .context("MFTEnumEx")?;
            if list.is_null() {
                Vec::new()
            } else {
                let v = (0..count as usize)
                    .filter_map(|i| list.add(i).read())
                    .collect();
                CoTaskMemFree(Some(list as _));
                v
            }
        };
        if activates.is_empty() {
            bail!("no hardware H.264 encoder found");
        }

        let mut token = 0u32;
        let mut manager = None;
        // SAFETY: valid out pointers.
        unsafe { MFCreateDXGIDeviceManager(&raw mut token, &raw mut manager) }
            .context("MFCreateDXGIDeviceManager")?;
        let manager = manager.context("no DXGI device manager")?;
        unsafe { manager.ResetDevice(device, token) }.context("ResetDevice")?;

        let mut errors = Vec::new();
        for activate in activates {
            let name = friendly_name(&activate);
            match open_hardware(&activate, &manager, w, h, &name) {
                Ok((transform, events)) => {
                    tracing::info!("hardware H.264 encoder: {name}");
                    return VideoEncoder::finish(
                        transform,
                        events,
                        Some(activate),
                        Some(manager),
                        name,
                        w,
                        h,
                        mf,
                    );
                }
                Err(e) => {
                    tracing::warn!("hardware encoder {name} unusable: {e:#}");
                    errors.push(format!("{name}: {e:#}"));
                    // SAFETY: plain COM call on an object we own.
                    unsafe {
                        let _ = activate.ShutdownObject();
                    }
                }
            }
        }
        bail!("no usable hardware H.264 encoder ({})", errors.join("; "))
    }

    /// Microsoft's software H.264 encoder; frames are copied from the GPU.
    pub fn software(w: u32, h: u32) -> Result<VideoEncoder> {
        let mf = MfGuard::start()?;
        // SAFETY: plain COM creation.
        let transform: IMFTransform =
            unsafe { CoCreateInstance(&CLSID_MSH264EncoderMFT, None, CLSCTX_INPROC_SERVER) }
                .context("Microsoft H.264 encoder")?;
        let name = clsid_name(&CLSID_MSH264EncoderMFT)
            .unwrap_or_else(|| "Microsoft H.264 Encoder".to_owned());
        configure(&transform, w, h, SW_BITRATE, &name)?;
        VideoEncoder::finish(transform, None, None, None, name, w, h, mf)
    }

    #[allow(clippy::too_many_arguments)]
    fn finish(
        transform: IMFTransform,
        events: Option<IMFMediaEventGenerator>,
        activate: Option<IMFActivate>,
        manager: Option<IMFDXGIDeviceManager>,
        name: String,
        w: u32,
        h: u32,
        mf: MfGuard,
    ) -> Result<VideoEncoder> {
        let (provides_samples, out_size) = output_info(&transform, w * h)?;
        // SAFETY: plain COM calls.
        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(VideoEncoder {
            codec: transform.cast().ok(),
            seq_header: seq_header(&transform),
            transform,
            events,
            activate,
            _manager: manager,
            staging: None,
            name,
            w,
            h,
            provides_samples,
            out_size,
            pending: VecDeque::new(),
            need_input: 0,
            last_pts: 0,
            _mf: mf,
        })
    }

    /// Encodes one NV12 frame of the configured size. Output may lag input
    /// by a few frames.
    pub fn encode(&mut self, frame: &VideoFrame, pts: u64) -> Result<Vec<EncodedVideo>> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid out pointer.
        unsafe { frame.texture.GetDesc(&raw mut desc) };
        if (desc.Format, desc.Width, desc.Height) != (DXGI_FORMAT_NV12, self.w, self.h) {
            bail!(
                "frame is {:?} {}x{}, encoder wants NV12 {}x{}",
                desc.Format,
                desc.Width,
                desc.Height,
                self.w,
                self.h
            );
        }
        let sample = self.input_sample(&frame.texture, pts)?;
        let mut out = Vec::new();
        if self.events.is_some() {
            self.pending.push_back(sample);
            let deadline = Instant::now() + STALL_TIMEOUT;
            loop {
                self.pump_events(&mut out)?;
                if self.pending.len() <= MAX_PENDING {
                    break;
                }
                if Instant::now() > deadline {
                    bail!("hardware encoder {} stalled", self.name);
                }
                std::thread::sleep(Duration::from_millis(1));
            }
        } else {
            loop {
                // SAFETY: plain COM call.
                match unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                    Ok(()) => break,
                    Err(e) if e.code() == MF_E_NOTACCEPTING => {
                        let before = out.len();
                        self.drain_sync(&mut out)?;
                        if out.len() == before {
                            return Err(e).context("ProcessInput");
                        }
                    }
                    Err(e) => return Err(e).context("ProcessInput"),
                }
            }
            self.drain_sync(&mut out)?;
        }
        Ok(out)
    }

    /// Makes the next encoded frame an IDR frame.
    pub fn force_keyframe(&mut self) {
        set_codec(
            self.codec.as_ref(),
            CODECAPI_AVEncVideoForceKeyFrame,
            VARIANT::from(1u32),
        )
        .unwrap_or_else(|e| tracing::warn!("{}: force keyframe failed: {e}", self.name));
    }

    /// MFT friendly name.
    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn is_hardware(&self) -> bool {
        self.activate.is_some()
    }

    fn input_sample(&mut self, texture: &ID3D11Texture2D, pts: u64) -> Result<IMFSample> {
        let buffer = if self.is_hardware() {
            // SAFETY: plain MF calls on a valid texture.
            unsafe {
                let buffer = MFCreateDXGISurfaceBuffer(&ID3D11Texture2D::IID, texture, 0, false)
                    .context("MFCreateDXGISurfaceBuffer")?;
                let len = buffer.cast::<IMF2DBuffer>()?.GetContiguousLength()?;
                buffer.SetCurrentLength(len)?;
                buffer
            }
        } else {
            self.cpu_buffer(texture)?
        };
        // SAFETY: plain MF calls.
        unsafe {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&buffer)?;
            sample.SetSampleTime(pts_to_hns(pts))?;
            sample.SetSampleDuration(10_000_000 / FPS as i64)?;
            Ok(sample)
        }
    }

    /// Copies the NV12 texture into a tightly packed memory buffer.
    fn cpu_buffer(&mut self, texture: &ID3D11Texture2D) -> Result<IMFMediaBuffer> {
        if self.staging.is_none() {
            self.staging = Some(staging_texture(texture, self.w, self.h)?);
        }
        let (context, staging) = self.staging.as_ref().expect("staging just set");
        let (w, h) = (self.w as usize, self.h as usize);
        let size = w * h * 3 / 2;
        // SAFETY: the mapped staging texture holds `h * 3 / 2` rows of
        // `RowPitch >= w` bytes (UV plane directly after the Y plane), the
        // locked buffer holds `size` bytes; both are released before return.
        unsafe {
            let buffer = MFCreateMemoryBuffer(size as u32)?;
            context.CopyResource(staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&raw mut mapped))
                .context("Map staging texture")?;
            let mut dst = null_mut();
            let locked = buffer.Lock(&raw mut dst, None, None);
            if locked.is_ok() {
                let src = mapped.pData as *const u8;
                let pitch = mapped.RowPitch as usize;
                for row in 0..h + h / 2 {
                    std::ptr::copy_nonoverlapping(src.add(row * pitch), dst.add(row * w), w);
                }
                let _ = buffer.Unlock();
            }
            context.Unmap(staging, 0);
            locked.context("Lock media buffer")?;
            buffer.SetCurrentLength(size as u32)?;
            Ok(buffer)
        }
    }

    /// Handles all queued MFT events without blocking (async MFTs).
    fn pump_events(&mut self, out: &mut Vec<EncodedVideo>) -> Result<()> {
        let events = self.events.clone().expect("async MFT");
        loop {
            while self.need_input > 0 {
                let Some(sample) = self.pending.pop_front() else {
                    break;
                };
                // SAFETY: plain COM call.
                unsafe { self.transform.ProcessInput(0, &sample, 0) }.context("ProcessInput")?;
                self.need_input -= 1;
            }
            // SAFETY: plain COM call.
            let event = match unsafe { events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => event,
                Err(e) if e.code() == MF_E_NO_EVENTS_AVAILABLE => return Ok(()),
                Err(e) => return Err(e).context("GetEvent"),
            };
            // SAFETY: plain COM calls.
            let (kind, status) = unsafe { (event.GetType()?, event.GetStatus()?) };
            status.ok().context("encoder reported an error")?;
            if kind == METransformNeedInput.0 as u32 {
                self.need_input += 1;
            } else if kind == METransformHaveOutput.0 as u32
                && let Some(encoded) = self.output()?
            {
                out.push(encoded);
            }
        }
    }

    fn drain_sync(&mut self, out: &mut Vec<EncodedVideo>) -> Result<()> {
        while let Some(encoded) = self.output()? {
            out.push(encoded);
        }
        Ok(())
    }

    /// One `ProcessOutput`; `None` when the MFT needs more input.
    fn output(&mut self) -> Result<Option<EncodedVideo>> {
        loop {
            match process_output(&self.transform, self.provides_samples, self.out_size) {
                Ok(Some(sample)) => return self.package(&sample).map(Some),
                Ok(None) => return Ok(None),
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    // SAFETY: plain COM calls.
                    unsafe {
                        let ty = self.transform.GetOutputAvailableType(0, 0)?;
                        self.transform.SetOutputType(0, &ty, 0)?;
                    }
                    self.seq_header = seq_header(&self.transform);
                    (self.provides_samples, self.out_size) =
                        output_info(&self.transform, self.w * self.h)?;
                    // Async MFTs announce the next output with a new event.
                    if self.events.is_some() {
                        return Ok(None);
                    }
                }
                Err(e) => return Err(e).context("ProcessOutput"),
            }
        }
    }

    fn package(&mut self, sample: &IMFSample) -> Result<EncodedVideo> {
        // SAFETY: plain MF calls.
        let (mut data, time, clean) = unsafe {
            let buffer = sample.ConvertToContiguousBuffer()?;
            (
                buffer_bytes(&buffer)?,
                sample.GetSampleTime().ok(),
                sample.GetUINT32(&MFSampleExtension_CleanPoint).ok(),
            )
        };
        let raw_pts = time.map_or(self.last_pts, hns_to_pts);
        if raw_pts < self.last_pts {
            tracing::debug!("{}: output pts {raw_pts} went back, clamped", self.name);
        }
        let pts = raw_pts.max(self.last_pts);
        self.last_pts = pts;
        if data.starts_with(&[0, 0, 1]) {
            data.insert(0, 0);
        }
        let types = nal_types(&data);
        let key = types.contains(&5);
        if clean.is_some_and(|c| (c != 0) != key) {
            tracing::debug!("{}: CleanPoint {clean:?} but IDR {key}", self.name);
        }
        if key && !(types.contains(&7) && types.contains(&8)) {
            if self.seq_header.is_empty() {
                self.seq_header = seq_header(&self.transform);
            }
            let mut joined = self.seq_header.clone();
            joined.extend_from_slice(&data);
            data = joined;
        }
        Ok(EncodedVideo {
            pts,
            key,
            annexb: data,
        })
    }
}

impl Drop for VideoEncoder {
    fn drop(&mut self) {
        // SAFETY: plain COM calls.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
            if let Some(activate) = &self.activate {
                let _ = activate.ShutdownObject();
            }
        }
    }
}

/// Activates and configures one hardware MFT.
fn open_hardware(
    activate: &IMFActivate,
    manager: &IMFDXGIDeviceManager,
    w: u32,
    h: u32,
    name: &str,
) -> Result<(IMFTransform, Option<IMFMediaEventGenerator>)> {
    // SAFETY: plain COM calls; the manager outlives the transform (both are
    // kept in the encoder).
    unsafe {
        let transform: IMFTransform = activate.ActivateObject().context("ActivateObject")?;
        let attrs = transform.GetAttributes().context("GetAttributes")?;
        let is_async = attrs.GetUINT32(&MF_TRANSFORM_ASYNC).unwrap_or(0) != 0;
        if is_async {
            attrs
                .SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1)
                .context("MF_TRANSFORM_ASYNC_UNLOCK")?;
        }
        transform
            .ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager.as_raw() as usize)
            .context("DXGI device manager rejected")?;
        let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
        configure(&transform, w, h, HW_BITRATE, name)?;
        let events = if is_async {
            Some(transform.cast::<IMFMediaEventGenerator>()?)
        } else {
            None
        };
        Ok((transform, events))
    }
}

/// Codec settings, then output and input type.
fn configure(transform: &IMFTransform, w: u32, h: u32, bitrate: u32, name: &str) -> Result<()> {
    let codec = transform.cast::<ICodecAPI>().ok();
    let settings = |codec: Option<&ICodecAPI>| -> Vec<(&'static str, windows::core::Error)> {
        [
            (
                "CBR",
                CODECAPI_AVEncCommonRateControlMode,
                VARIANT::from(eAVEncCommonRateControlMode_CBR.0 as u32),
            ),
            (
                "bitrate",
                CODECAPI_AVEncCommonMeanBitRate,
                VARIANT::from(bitrate),
            ),
            (
                "low latency",
                CODECAPI_AVLowLatencyMode,
                VARIANT::from(true),
            ),
            (
                "no B-frames",
                CODECAPI_AVEncMPVDefaultBPictureCount,
                VARIANT::from(0u32),
            ),
            ("GOP", CODECAPI_AVEncMPVGOPSize, VARIANT::from(GOP)),
        ]
        .into_iter()
        .filter_map(|(what, api, value)| set_codec(codec, api, value).err().map(|e| (what, e)))
        .collect()
    };
    // Some MFTs take settings only before the types are set, others only after.
    let before = settings(codec.as_ref());
    set_type(transform, true, || video_output_type(w, h, bitrate)).context("H.264 output type")?;
    set_type(transform, false, || video_input_type(w, h)).context("NV12 input type")?;
    if !before.is_empty() {
        for (what, e) in settings(codec.as_ref()) {
            if before.iter().any(|(w, _)| *w == what) {
                tracing::warn!("{name}: setting {what} not supported: {e}");
            }
        }
    }
    Ok(())
}

fn set_codec(codec: Option<&ICodecAPI>, api: GUID, value: VARIANT) -> windows::core::Result<()> {
    let codec = codec
        .ok_or_else(|| windows::core::Error::from(windows::Win32::Foundation::E_NOINTERFACE))?;
    // SAFETY: both pointers are valid for the call; `value` owns no memory.
    unsafe { codec.SetValue(&raw const api, &raw const value) }
}

/// Sets a stream type with BT.709 limited-range colour attributes, without
/// them if the MFT refuses.
fn set_type(
    transform: &IMFTransform,
    output: bool,
    build: impl Fn() -> Result<IMFMediaType>,
) -> Result<()> {
    // SAFETY: plain COM calls.
    let apply = |ty: &IMFMediaType| unsafe {
        if output {
            transform.SetOutputType(0, ty, 0)
        } else {
            transform.SetInputType(0, ty, 0)
        }
    };
    let ty = build()?;
    // SAFETY: plain attribute setters.
    unsafe {
        ty.SetUINT32(&MF_MT_YUV_MATRIX, MFVideoTransferMatrix_BT709.0 as u32)?;
        ty.SetUINT32(&MF_MT_VIDEO_PRIMARIES, MFVideoPrimaries_BT709.0 as u32)?;
        ty.SetUINT32(&MF_MT_TRANSFER_FUNCTION, MFVideoTransFunc_709.0 as u32)?;
        ty.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)?;
    }
    if let Err(e) = apply(&ty) {
        tracing::debug!("type with colour attributes rejected ({e}), retrying without");
        apply(&build()?)?;
    }
    Ok(())
}

fn video_type(subtype: GUID, w: u32, h: u32) -> Result<IMFMediaType> {
    // SAFETY: plain MF calls.
    unsafe {
        let ty = MFCreateMediaType()?;
        ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        ty.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        ty.SetUINT64(&MF_MT_FRAME_SIZE, pair(w, h))?;
        ty.SetUINT64(&MF_MT_FRAME_RATE, pair(FPS, 1))?;
        ty.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pair(1, 1))?;
        ty.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)?;
        Ok(ty)
    }
}

fn video_output_type(w: u32, h: u32, bitrate: u32) -> Result<IMFMediaType> {
    let ty = video_type(MFVideoFormat_H264, w, h)?;
    // SAFETY: plain attribute setters.
    unsafe {
        ty.SetUINT32(&MF_MT_AVG_BITRATE, bitrate)?;
        ty.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)?;
    }
    Ok(ty)
}

fn video_input_type(w: u32, h: u32) -> Result<IMFMediaType> {
    video_type(MFVideoFormat_NV12, w, h)
}

fn staging_texture(
    texture: &ID3D11Texture2D,
    w: u32,
    h: u32,
) -> Result<(ID3D11DeviceContext, ID3D11Texture2D)> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: w,
        Height: h,
        MipLevels: 1,
        ArraySize: 1,
        Format: DXGI_FORMAT_NV12,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: D3D11_USAGE_STAGING,
        BindFlags: 0,
        CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
        MiscFlags: 0,
    };
    // SAFETY: plain D3D11 calls with valid pointers.
    unsafe {
        let device = texture.GetDevice()?;
        let context = device.GetImmediateContext()?;
        let mut staging = None;
        device
            .CreateTexture2D(&raw const desc, None, Some(&raw mut staging))
            .context("staging texture")?;
        Ok((context, staging.context("no staging texture")?))
    }
}

/// Whether the MFT allocates output samples, and the size to allocate if not.
fn output_info(transform: &IMFTransform, min_size: u32) -> Result<(bool, u32)> {
    // SAFETY: plain COM call.
    let info = unsafe { transform.GetOutputStreamInfo(0) }.context("GetOutputStreamInfo")?;
    let provides =
        (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 | MFT_OUTPUT_STREAM_CAN_PROVIDE_SAMPLES.0) as u32;
    Ok((info.dwFlags & provides != 0, info.cbSize.max(min_size)))
}

/// One `ProcessOutput` call; `Ok(None)` when the MFT needs more input.
fn process_output(
    transform: &IMFTransform,
    provides_samples: bool,
    size: u32,
) -> windows::core::Result<Option<IMFSample>> {
    let sample = if provides_samples {
        None
    } else {
        // SAFETY: plain MF calls.
        unsafe {
            let sample = MFCreateSample()?;
            sample.AddBuffer(&MFCreateMemoryBuffer(size)?)?;
            Some(sample)
        }
    };
    let mut buffers = [MFT_OUTPUT_DATA_BUFFER {
        dwStreamID: 0,
        pSample: ManuallyDrop::new(sample),
        dwStatus: 0,
        pEvents: ManuallyDrop::new(None),
    }];
    let mut status = 0;
    // SAFETY: `buffers` is valid for the call; afterwards we own its sample
    // and event references and release them.
    let result = unsafe { transform.ProcessOutput(0, &mut buffers, &raw mut status) };
    let [mut buffer] = buffers;
    let sample = unsafe { ManuallyDrop::take(&mut buffer.pSample) };
    unsafe { ManuallyDrop::drop(&mut buffer.pEvents) };
    match result {
        Ok(()) => Ok(sample),
        Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => Ok(None),
        Err(e) => Err(e),
    }
}

fn buffer_bytes(buffer: &IMFMediaBuffer) -> Result<Vec<u8>> {
    let mut ptr = null_mut();
    let mut len = 0u32;
    // SAFETY: the locked buffer holds `len` valid bytes until `Unlock`.
    unsafe {
        buffer.Lock(&raw mut ptr, None, Some(&raw mut len))?;
        let data = std::slice::from_raw_parts(ptr, len as usize).to_vec();
        buffer.Unlock()?;
        Ok(data)
    }
}

/// SPS/PPS of the current output type in Annex B with 4-byte start codes,
/// empty if the MFT does not provide them.
fn seq_header(transform: &IMFTransform) -> Vec<u8> {
    // SAFETY: plain MF calls; the buffer has the size the MFT reported.
    let mut header = unsafe {
        let Ok(ty) = transform.GetOutputCurrentType(0) else {
            return Vec::new();
        };
        let Ok(size) = ty.GetBlobSize(&MF_MT_MPEG_SEQUENCE_HEADER) else {
            return Vec::new();
        };
        let mut buf = vec![0u8; size as usize];
        if ty
            .GetBlob(&MF_MT_MPEG_SEQUENCE_HEADER, &mut buf, None)
            .is_err()
        {
            return Vec::new();
        }
        buf
    };
    if header.starts_with(&[0, 0, 1]) {
        header.insert(0, 0);
    }
    header
}

/// NAL unit types in an Annex B stream.
fn nal_types(annexb: &[u8]) -> Vec<u8> {
    let mut types = Vec::new();
    let mut i = 0;
    while i + 3 < annexb.len() {
        if annexb[i..i + 3] == [0, 0, 1] {
            types.push(annexb[i + 3] & 0x1F);
            i += 3;
        } else {
            i += 1;
        }
    }
    types
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut name = PWSTR::null();
    let mut len = 0;
    // SAFETY: on success `name` is a CoTaskMem string we free after copying.
    unsafe {
        if activate
            .GetAllocatedString(&MFT_FRIENDLY_NAME_Attribute, &raw mut name, &raw mut len)
            .is_err()
        {
            return "Hardware H.264 encoder".to_owned();
        }
        let s = name.to_string().unwrap_or_default();
        CoTaskMemFree(Some(name.0 as _));
        s
    }
}

fn clsid_name(clsid: &GUID) -> Option<String> {
    let mut name = PWSTR::null();
    // SAFETY: on success `name` is a CoTaskMem string we free after copying.
    unsafe {
        MFTGetInfo(*clsid, Some(&raw mut name), None, None, None, None, None).ok()?;
        let s = name.to_string().ok();
        CoTaskMemFree(Some(name.0 as _));
        s
    }
}

fn pair(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | lo as u64
}

/// 90 kHz → 100 ns, rounded; `hns_to_pts` inverts it exactly.
fn pts_to_hns(pts: u64) -> i64 {
    ((pts as i128 * 1000 + 4) / 9) as i64
}

fn hns_to_pts(hns: i64) -> u64 {
    ((hns.max(0) as i128 * 9 + 500) / 1000) as u64
}

pub struct AudioEncoder {
    transform: IMFTransform,
    out_size: u32,
    provides_samples: bool,
    /// Interleaved samples not yet fed (less than one frame).
    buffered: Vec<i16>,
    fed_frames: u64,
    next_pts: Option<u64>,
    _mf: MfGuard,
}

impl AudioEncoder {
    /// Microsoft AAC encoder: AAC-LC, 48 kHz stereo, 160 kbit/s, raw frames.
    pub fn new() -> Result<AudioEncoder> {
        let mf = MfGuard::start()?;
        // SAFETY: plain COM/MF calls.
        let transform: IMFTransform = unsafe {
            CoCreateInstance(&AACMFTEncoder, None, CLSCTX_INPROC_SERVER)
                .context("Microsoft AAC encoder")?
        };
        let input = audio_type(MFAudioFormat_PCM)?;
        let output = audio_type(MFAudioFormat_AAC)?;
        // SAFETY: plain attribute setters and COM calls.
        unsafe {
            input.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, CHANNELS * 2)?;
            input.SetUINT32(
                &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
                SAMPLE_RATE * CHANNELS * 2,
            )?;
            output.SetUINT32(&MF_MT_AUDIO_AVG_BYTES_PER_SECOND, AAC_BYTES_PER_SEC)?;
            output.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0)?;
            transform
                .SetInputType(0, &input, 0)
                .context("AAC encoder input type")?;
            transform
                .SetOutputType(0, &output, 0)
                .context("AAC encoder output type")?;
        }
        let (provides_samples, out_size) = output_info(&transform, 8192)?;
        // SAFETY: plain COM calls.
        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }
        Ok(AudioEncoder {
            transform,
            out_size,
            provides_samples,
            buffered: Vec::new(),
            fed_frames: 0,
            next_pts: None,
            _mf: mf,
        })
    }

    /// Encodes a block continuous with the previous ones. `pts` is used only
    /// for the first block; later frames advance by exactly 1024 samples.
    pub fn encode(&mut self, block: &AudioBlock, pts: u64) -> Result<Vec<EncodedAudio>> {
        self.next_pts.get_or_insert(pts);
        self.buffered.extend_from_slice(&block.samples);
        let mut out = Vec::new();
        let mut start = 0;
        while self.buffered.len() - start >= AAC_FRAME_SAMPLES {
            let chunk = &self.buffered[start..start + AAC_FRAME_SAMPLES];
            start += AAC_FRAME_SAMPLES;
            let sample = pcm_sample(chunk, self.fed_frames)?;
            self.fed_frames += 1;
            // SAFETY: plain COM call.
            if let Err(e) = unsafe { self.transform.ProcessInput(0, &sample, 0) } {
                if e.code() != MF_E_NOTACCEPTING {
                    return Err(e).context("AAC ProcessInput");
                }
                self.drain(&mut out)?;
                // SAFETY: plain COM call.
                unsafe { self.transform.ProcessInput(0, &sample, 0) }
                    .context("AAC ProcessInput")?;
            }
            self.drain(&mut out)?;
        }
        self.buffered.drain(..start);
        Ok(out)
    }

    fn drain(&mut self, out: &mut Vec<EncodedAudio>) -> Result<()> {
        while let Some(sample) =
            process_output(&self.transform, self.provides_samples, self.out_size)
                .context("AAC ProcessOutput")?
        {
            // SAFETY: plain MF call.
            let raw = buffer_bytes(&unsafe { sample.ConvertToContiguousBuffer() }?)?;
            if raw.is_empty() {
                continue;
            }
            let pts = self.next_pts.expect("set in encode");
            self.next_pts = Some(pts + AAC_FRAME_TICKS);
            let mut adts = adts_header(raw.len()).to_vec();
            adts.extend_from_slice(&raw);
            out.push(EncodedAudio { pts, adts });
        }
        Ok(())
    }
}

impl Drop for AudioEncoder {
    fn drop(&mut self) {
        // SAFETY: plain COM call.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0);
        }
    }
}

fn audio_type(subtype: GUID) -> Result<IMFMediaType> {
    // SAFETY: plain MF calls.
    unsafe {
        let ty = MFCreateMediaType()?;
        ty.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        ty.SetGUID(&MF_MT_SUBTYPE, &subtype)?;
        ty.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 16)?;
        ty.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, SAMPLE_RATE)?;
        ty.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, CHANNELS)?;
        Ok(ty)
    }
}

/// One frame of interleaved PCM as an MF sample, timed by frame index.
fn pcm_sample(chunk: &[i16], index: u64) -> Result<IMFSample> {
    let bytes = chunk.len() * 2;
    let hns = |frames: u64| (frames * 10_000_000 / SAMPLE_RATE as u64) as i64;
    // SAFETY: the locked buffer holds `bytes` bytes; `chunk` is plain data.
    unsafe {
        let buffer = MFCreateMemoryBuffer(bytes as u32)?;
        let mut dst = null_mut();
        buffer.Lock(&raw mut dst, None, None)?;
        std::ptr::copy_nonoverlapping(chunk.as_ptr().cast::<u8>(), dst, bytes);
        buffer.Unlock()?;
        buffer.SetCurrentLength(bytes as u32)?;
        let sample = MFCreateSample()?;
        sample.AddBuffer(&buffer)?;
        sample.SetSampleTime(hns(index * 1024))?;
        sample.SetSampleDuration(hns((index + 1) * 1024) - hns(index * 1024))?;
        Ok(sample)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::capture::create_device;

    const START_PTS: u64 = 90_000;
    const FRAMES: u64 = 90;

    /// NV12 texture with a diagonal gradient shifted by `shift` (studio range).
    fn gradient(device: &ID3D11Device, w: u32, h: u32, shift: u32) -> ID3D11Texture2D {
        let (wu, hu) = (w as usize, h as usize);
        let mut bytes = vec![0u8; wu * hu * 3 / 2];
        for y in 0..hu {
            for x in 0..wu {
                bytes[y * wu + x] = 16 + ((x + y + shift as usize * 8) % 220) as u8;
            }
        }
        for y in 0..hu / 2 {
            for x in 0..wu / 2 {
                let i = wu * hu + y * wu + x * 2;
                bytes[i] = 16 + ((x + shift as usize * 4) % 224) as u8;
                bytes[i + 1] = 16 + ((y * 2 + shift as usize) % 224) as u8;
            }
        }
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast(),
            SysMemPitch: w,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        // SAFETY: `data` points into `bytes`, which outlives the call.
        unsafe {
            device
                .CreateTexture2D(
                    &raw const desc,
                    Some(&raw const data),
                    Some(&raw mut texture),
                )
                .expect("CreateTexture2D")
        };
        texture.expect("texture")
    }

    /// Feeds 90 synthetic frames and checks keyframes, GOP and pts order.
    fn check_video(mut enc: VideoEncoder, device: &ID3D11Device, w: u32, h: u32) {
        println!("encoder: {} (hardware: {})", enc.name(), enc.is_hardware());
        let mut out = Vec::new();
        for i in 0..FRAMES {
            let frame = VideoFrame {
                texture: gradient(device, w, h, i as u32),
                qpc: i as i64 * 333_333,
            };
            out.extend(enc.encode(&frame, START_PTS + i * 3000).expect("encode"));
        }
        println!("{} outputs for {FRAMES} frames", out.len());
        assert!(!out.is_empty(), "no output");
        let first = &out[0];
        assert!(first.key, "first output not key");
        assert_eq!(first.pts, START_PTS);
        assert_eq!(&first.annexb[..4], &[0, 0, 0, 1]);
        let types = nal_types(&first.annexb);
        for t in [7, 8, 5] {
            assert!(
                types.contains(&t),
                "NAL {t} missing in first output: {types:?}"
            );
        }
        let keys: Vec<u64> = out
            .iter()
            .filter(|e| e.key)
            .map(|e| (e.pts - START_PTS) / 3000)
            .collect();
        println!("keyframes at frames {keys:?}");
        assert!(
            keys.iter().any(|&k| (60..=61).contains(&k)),
            "no keyframe at frame 60/61: {keys:?}"
        );
        for e in out.iter().filter(|e| e.key) {
            let types = nal_types(&e.annexb);
            assert!(
                types.contains(&7) && types.contains(&8),
                "key without SPS/PPS"
            );
        }
        // Strictly increasing: reordered (B-)frames would be clamped to equal pts.
        for pair in out.windows(2) {
            assert!(pair[1].pts > pair[0].pts, "pts not increasing");
        }
    }

    #[test]
    #[ignore = "needs a GPU"]
    fn software_h264_encodes_synthetic_frames() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let device = create_device().expect("device");
        let enc = VideoEncoder::software(1280, 720).expect("software encoder");
        assert!(!enc.is_hardware());
        check_video(enc, &device, 1280, 720);
    }

    #[test]
    #[ignore = "needs a GPU"]
    fn hardware_h264_encodes_or_is_absent() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let device = create_device().expect("device");
        match VideoEncoder::hardware(&device, 1920, 1080) {
            Err(e) => println!("no hardware H.264 encoder: {e:#}"),
            Ok(enc) => {
                assert!(enc.is_hardware());
                check_video(enc, &device, 1920, 1080);
            }
        }
    }

    #[test]
    #[ignore = "needs Media Foundation"]
    fn aac_encodes_sine() {
        let _ = tracing_subscriber::fmt().with_test_writer().try_init();
        let mut enc = AudioEncoder::new().expect("aac encoder");
        let samples: Vec<i16> = (0..48_000)
            .flat_map(|n| {
                let v =
                    ((n as f64 * 440.0 * std::f64::consts::TAU / 48_000.0).sin() * 8000.0) as i16;
                [v, v]
            })
            .collect();
        let mut out = Vec::new();
        // Uneven block sizes exercise the internal buffering.
        let mut pos = 0;
        let mut pts = START_PTS;
        for len in [480usize, 1000, 4096, 333].iter().cycle() {
            if pos >= samples.len() {
                break;
            }
            let end = (pos + len * 2).min(samples.len());
            let block = AudioBlock {
                qpc: 0,
                samples: samples[pos..end].to_vec(),
            };
            out.extend(enc.encode(&block, pts).expect("encode"));
            pts += ((end - pos) / 2) as u64 * 90_000 / 48_000;
            pos = end;
        }
        println!("{} AAC frames for 1 s", out.len());
        assert!((44..=48).contains(&out.len()), "{} frames", out.len());
        assert_eq!(out[0].pts, START_PTS);
        for (i, f) in out.iter().enumerate() {
            assert_eq!(&f.adts[..2], &[0xFF, 0xF1]);
            let len = (((f.adts[3] & 0x03) as usize) << 11)
                | ((f.adts[4] as usize) << 3)
                | ((f.adts[5] >> 5) as usize);
            assert_eq!(len, f.adts.len(), "ADTS length");
            assert!(f.adts.len() > 7, "empty AAC frame");
            assert_eq!(f.pts, START_PTS + i as u64 * 1920, "pts step");
        }
    }
}
