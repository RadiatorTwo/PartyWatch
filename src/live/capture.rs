//! Window capture via Windows.Graphics.Capture, tone-mapped to SDR, converted
//! to NV12 at a fixed output size and paced to 30 fps on the QPC clock.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{Context, Result, bail};
use windows::Foundation::Metadata::ApiInformation;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::D3D_DRIVER_TYPE_HARDWARE;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::System::Performance::{QueryPerformanceCounter, QueryPerformanceFrequency};
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{
    GetWindowPlacement, IsIconic, IsWindow, WINDOWPLACEMENT,
};
use windows::core::{HSTRING, Interface};

use super::fit::fit;
use super::tonemap::{Tonemap, sdr_white};

/// One frame period at 30 fps in 100 ns units.
const FRAME_100NS: i64 = 10_000_000 / 30;
const POOL_BUFFERS: i32 = 2;
/// FP16 scRGB: an HDR desktop delivered as BGRA8 is clipped and overexposed.
const PIXEL_FORMAT: DirectXPixelFormat = DirectXPixelFormat::R16G16B16A16Float;
/// Ticks between SDR white level queries, so a moved window follows its monitor.
const WHITE_REFRESH_TICKS: i64 = 30;

pub struct VideoFrame {
    /// NV12, `out_w × out_h`. A fresh texture per converted frame; repeats share it.
    pub texture: ID3D11Texture2D,
    /// QPC time of the frame's 30 fps tick, in 100 ns units.
    pub qpc: i64,
}

/// D3D11 hardware device with BGRA and video support, multithread protected.
pub fn create_device() -> Result<ID3D11Device> {
    let mut device = None;
    // SAFETY: out pointer is valid for the call.
    unsafe {
        D3D11CreateDevice(
            None,
            D3D_DRIVER_TYPE_HARDWARE,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
            None,
            D3D11_SDK_VERSION,
            Some(&raw mut device),
            None,
            None,
        )
    }
    .context("D3D11CreateDevice")?;
    let device = device.context("D3D11CreateDevice returned no device")?;
    // SAFETY: plain COM call.
    unsafe {
        let _ = device
            .cast::<ID3D11Multithread>()?
            .SetMultithreadProtected(true);
    }
    Ok(device)
}

/// Smallest window side taken as a real size; a minimized window reports less.
const MIN_WINDOW_SIDE: i32 = 64;

/// Size of the window as captured (frame included), to pick the output size.
/// A minimized window reports a tiny size, so its restored size is used instead.
pub fn window_size(hwnd: isize) -> Result<(u32, u32)> {
    let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
    let hwnd = HWND(hwnd as _);
    // SAFETY: an invalid handle fails here.
    let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(hwnd) }
        .context("Fenster kann nicht aufgenommen werden")?;
    let size = item.Size()?;
    let usable = |w: i32, h: i32| w >= MIN_WINDOW_SIDE && h >= MIN_WINDOW_SIDE;
    // SAFETY: plain Win32 query; a stale handle just reports false.
    let (w, h) = if unsafe { IsIconic(hwnd) }.as_bool() || !usable(size.Width, size.Height) {
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        // SAFETY: `placement` is a valid out pointer with `length` set.
        unsafe { GetWindowPlacement(hwnd, &raw mut placement) }.context("GetWindowPlacement")?;
        let r = placement.rcNormalPosition;
        (r.right - r.left, r.bottom - r.top)
    } else {
        (size.Width, size.Height)
    };
    if !usable(w, h) {
        bail!("Das Fenster ist minimiert – bitte erst wiederherstellen.");
    }
    Ok((w as u32, h as u32))
}

pub struct Capture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext1,
    rt_device: IDirect3DDevice,
    hwnd: HWND,
    item: GraphicsCaptureItem,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    pool_size: SizeInt32,
    latest: Arc<Mutex<Option<Direct3D11CaptureFrame>>>,
    closed: Arc<AtomicBool>,
    frame_token: i64,
    closed_token: i64,
    out_w: u32,
    out_h: u32,
    processor: Option<Processor>,
    tonemap: Tonemap,
    /// SDR white of the window's monitor in scRGB units.
    white: f32,
    last: Option<ID3D11Texture2D>,
    qpc_freq: i64,
    t0: i64,
    tick: i64,
}

/// Video processor for one input size.
struct Processor {
    in_w: u32,
    in_h: u32,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
}

impl Capture {
    pub fn start(device: &ID3D11Device, hwnd: isize, out_w: u32, out_h: u32) -> Result<Capture> {
        let interop = windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>()?;
        // SAFETY: the handle comes from the window list; an invalid one fails here.
        let item: GraphicsCaptureItem = unsafe { interop.CreateForWindow(HWND(hwnd as _)) }
            .context("Fenster kann nicht aufgenommen werden")?;
        // SAFETY: plain COM conversion of a valid device.
        let rt_device: IDirect3DDevice =
            unsafe { CreateDirect3D11DeviceFromDXGIDevice(&device.cast::<IDXGIDevice>()?)? }
                .cast()?;
        let pool_size = item.Size()?;
        let pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &rt_device,
            PIXEL_FORMAT,
            POOL_BUFFERS,
            pool_size,
        )?;

        let latest: Arc<Mutex<Option<Direct3D11CaptureFrame>>> = Arc::default();
        let frame_token = pool.FrameArrived(&TypedEventHandler::new({
            let latest = latest.clone();
            move |pool: windows::core::Ref<Direct3D11CaptureFramePool>, _| {
                let frame = pool.ok()?.TryGetNextFrame()?;
                if let Some(old) = latest.lock().unwrap().replace(frame) {
                    let _ = old.Close();
                }
                Ok(())
            }
        }))?;
        let closed = Arc::new(AtomicBool::new(false));
        let closed_token = item.Closed(&TypedEventHandler::new({
            let closed = closed.clone();
            move |_, _| {
                closed.store(true, Ordering::SeqCst);
                Ok(())
            }
        }))?;

        let session = pool.CreateCaptureSession(&item)?;
        session.SetIsCursorCaptureEnabled(false)?;
        let border_settable = ApiInformation::IsPropertyPresent(
            &HSTRING::from("Windows.Graphics.Capture.GraphicsCaptureSession"),
            &HSTRING::from("IsBorderRequired"),
        )
        .unwrap_or(false);
        if border_settable {
            let _ = session.SetIsBorderRequired(false);
        }

        // SAFETY: plain COM calls.
        let context = unsafe { device.GetImmediateContext()? };
        let video_device: ID3D11VideoDevice = device.cast()?;
        let video_context: ID3D11VideoContext1 = context.cast()?;
        let qpc_freq = {
            let mut f = 0;
            // SAFETY: valid out pointer.
            unsafe { QueryPerformanceFrequency(&raw mut f)? };
            f
        };

        session.StartCapture()?;
        let mut capture = Capture {
            device: device.clone(),
            context,
            video_device,
            video_context,
            rt_device,
            hwnd: HWND(hwnd as _),
            item,
            pool,
            session,
            pool_size,
            latest,
            closed,
            frame_token,
            closed_token,
            out_w,
            out_h,
            processor: None,
            tonemap: Tonemap::new(device)?,
            white: sdr_white(HWND(hwnd as _)),
            last: None,
            qpc_freq,
            t0: 0,
            tick: 0,
        };
        capture.t0 = capture.now();
        Ok(capture)
    }

    /// Blocks until the next 30 fps tick and returns the newest content, or the
    /// previous frame again. `None` once the window is closed.
    pub fn next_frame(&mut self) -> Result<Option<VideoFrame>> {
        let mut target = self.t0 + self.tick * FRAME_100NS;
        loop {
            // `Closed` fires on an MTA thread without a message pump and may never
            // arrive, so the window handle is checked as well.
            // SAFETY: plain Win32 query; a destroyed handle reports false.
            if self.closed.load(Ordering::SeqCst) || !unsafe { IsWindow(Some(self.hwnd)) }.as_bool()
            {
                return Ok(None);
            }
            let now = self.now();
            if now >= target {
                if now - target >= FRAME_100NS {
                    // Too late: skip to the most recent tick instead of bursting.
                    self.tick = (now - self.t0) / FRAME_100NS;
                    target = self.t0 + self.tick * FRAME_100NS;
                }
                break;
            }
            // Short sleeps so a close is noticed promptly.
            let wait = (target - now).min(FRAME_100NS) as u64 * 100;
            std::thread::sleep(Duration::from_nanos(wait));
        }
        self.tick += 1;
        if self.tick % WHITE_REFRESH_TICKS == 0 {
            self.white = sdr_white(self.hwnd);
        }

        let frame = self.latest.lock().unwrap().take();
        if let Some(frame) = frame {
            let res = self.convert(&frame);
            let _ = frame.Close();
            if let Some(texture) = res? {
                self.last = Some(texture);
            }
        }
        let texture = match &self.last {
            Some(t) => t.clone(),
            None => {
                let black = self.black()?;
                self.last = Some(black.clone());
                black
            }
        };
        Ok(Some(VideoFrame {
            texture,
            qpc: target,
        }))
    }

    /// Converts a captured frame to a new NV12 texture. `None` for an empty
    /// (minimized) frame.
    fn convert(&mut self, frame: &Direct3D11CaptureFrame) -> Result<Option<ID3D11Texture2D>> {
        let content = frame.ContentSize()?;
        if content.Width <= 0 || content.Height <= 0 {
            return Ok(None);
        }
        if content != self.pool_size {
            self.pool
                .Recreate(&self.rt_device, PIXEL_FORMAT, POOL_BUFFERS, content)?;
            self.pool_size = content;
        }
        let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
        // SAFETY: plain COM calls on live objects.
        let captured: ID3D11Texture2D = unsafe { access.GetInterface()? };
        let source = self.tonemap.run(&captured, self.white)?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { source.GetDesc(&raw mut desc) };
        // The surface keeps the old pool size until the recreated pool delivers.
        let src_w = (content.Width as u32).min(desc.Width);
        let src_h = (content.Height as u32).min(desc.Height);
        let Some(dest) = fit(src_w, src_h, self.out_w, self.out_h) else {
            return Ok(None);
        };

        if self
            .processor
            .as_ref()
            .is_none_or(|p| (p.in_w, p.in_h) != (desc.Width, desc.Height))
        {
            self.processor = Some(self.make_processor(desc.Width, desc.Height)?);
        }
        let p = self.processor.as_ref().expect("set above");
        let output = self.nv12_texture(None)?;

        // SAFETY: all views and resources are created on `self.device` and live
        // for the duration of the blit.
        unsafe {
            let in_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut in_view = None;
            self.video_device.CreateVideoProcessorInputView(
                &source,
                &p.enumerator,
                &raw const in_desc,
                Some(&raw mut in_view),
            )?;
            let out_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut out_view = None;
            self.video_device.CreateVideoProcessorOutputView(
                &output,
                &p.enumerator,
                &raw const out_desc,
                Some(&raw mut out_view),
            )?;
            let out_view = out_view.context("no output view")?;

            let vc = &self.video_context;
            let src_rect = rect(0, 0, src_w, src_h);
            let dst_rect = rect(dest.x, dest.y, dest.w, dest.h);
            let full = rect(0, 0, self.out_w, self.out_h);
            vc.VideoProcessorSetStreamSourceRect(&p.processor, 0, true, Some(&raw const src_rect));
            vc.VideoProcessorSetStreamDestRect(&p.processor, 0, true, Some(&raw const dst_rect));
            vc.VideoProcessorSetOutputTargetRect(&p.processor, true, Some(&raw const full));

            let stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(in_view),
                ..Default::default()
            };
            let mut streams = [stream];
            let res = vc.VideoProcessorBlt(&p.processor, &out_view, 0, &streams);
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            res.context("VideoProcessorBlt")?;
        }
        Ok(Some(output))
    }

    fn make_processor(&self, in_w: u32, in_h: u32) -> Result<Processor> {
        let rate = DXGI_RATIONAL {
            Numerator: 30,
            Denominator: 1,
        };
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: rate,
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: rate,
            OutputWidth: self.out_w,
            OutputHeight: self.out_h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: plain COM calls with valid descriptors.
        unsafe {
            let enumerator = self
                .video_device
                .CreateVideoProcessorEnumerator(&raw const content)
                .context("CreateVideoProcessorEnumerator")?;
            let processor = self.video_device.CreateVideoProcessor(&enumerator, 0)?;
            let vc = &self.video_context;
            let black = D3D11_VIDEO_COLOR {
                Anonymous: D3D11_VIDEO_COLOR_0 {
                    RGBA: D3D11_VIDEO_COLOR_RGBA {
                        R: 0.0,
                        G: 0.0,
                        B: 0.0,
                        A: 1.0,
                    },
                },
            };
            vc.VideoProcessorSetOutputBackgroundColor(&processor, false, &raw const black);
            vc.VideoProcessorSetStreamFrameFormat(
                &processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            vc.VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);
            vc.VideoProcessorSetStreamColorSpace1(
                &processor,
                0,
                DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
            );
            vc.VideoProcessorSetOutputColorSpace1(
                &processor,
                DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            );
            Ok(Processor {
                in_w,
                in_h,
                enumerator,
                processor,
            })
        }
    }

    /// New NV12 output texture, optionally with initial contents.
    fn nv12_texture(&self, init: Option<&[u8]>) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: self.out_w,
            Height: self.out_h,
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
        let data = init.map(|bytes| D3D11_SUBRESOURCE_DATA {
            pSysMem: bytes.as_ptr().cast(),
            SysMemPitch: self.out_w,
            SysMemSlicePitch: 0,
        });
        let mut texture = None;
        // SAFETY: `data` points into `init`, which outlives the call.
        unsafe {
            self.device.CreateTexture2D(
                &raw const desc,
                data.as_ref().map(|d| d as *const _),
                Some(&raw mut texture),
            )?
        };
        texture.context("CreateTexture2D returned no texture")
    }

    /// Black NV12 frame (studio range), used until the first capture arrives.
    fn black(&self) -> Result<ID3D11Texture2D> {
        let luma = (self.out_w * self.out_h) as usize;
        let mut bytes = vec![16u8; luma + luma / 2];
        bytes[luma..].fill(128);
        self.nv12_texture(Some(&bytes))
    }

    /// Current QPC time in 100 ns units.
    fn now(&self) -> i64 {
        let mut c = 0;
        // SAFETY: valid out pointer; QPC cannot fail on XP and later.
        let _ = unsafe { QueryPerformanceCounter(&raw mut c) };
        (c as i128 * 10_000_000 / self.qpc_freq as i128) as i64
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.frame_token);
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.pool.Close();
        if let Some(frame) = self.latest.lock().unwrap().take() {
            let _ = frame.Close();
        }
        // SAFETY: plain COM call.
        unsafe { self.context.Flush() };
    }
}

fn rect(x: u32, y: u32, w: u32, h: u32) -> RECT {
    RECT {
        left: x as i32,
        top: y as i32,
        right: (x + w) as i32,
        bottom: (y + h) as i32,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::fit::output_size;
    use crate::live::window;
    use windows::Win32::UI::WindowsAndMessaging::{GetClientRect, IsIconic};

    /// Captures a real window into memory only; nothing is shown or played.
    #[test]
    #[ignore = "needs a GPU and a visible window"]
    fn capture_delivers_30fps() {
        let device = create_device().expect("device");
        let mut chosen = None;
        for entry in window::list() {
            let hwnd = HWND(entry.hwnd as _);
            let mut r = RECT::default();
            // SAFETY: plain Win32 queries.
            let usable =
                unsafe { !IsIconic(hwnd).as_bool() && GetClientRect(hwnd, &mut r).is_ok() }
                    && r.right > 0
                    && r.bottom > 0;
            if !usable {
                println!(
                    "skip {:?} ({}): minimized or empty",
                    entry.title, entry.process
                );
                continue;
            }
            let (w, h) = output_size(r.right as u32, r.bottom as u32, 1920, 1080);
            match Capture::start(&device, entry.hwnd, w, h) {
                Ok(c) => {
                    println!("capturing {:?} ({}) at {w}x{h}", entry.title, entry.process);
                    chosen = Some((c, w, h));
                    break;
                }
                Err(e) => println!("skip {:?} ({}): {e:#}", entry.title, entry.process),
            }
        }
        let (mut capture, w, h) = chosen.expect("no capturable window");

        let start = std::time::Instant::now();
        let mut frames = 0;
        let mut last_qpc = i64::MIN;
        let mut distinct = std::collections::HashSet::new();
        while start.elapsed() < Duration::from_secs(2) {
            let frame = capture.next_frame().expect("frame").expect("window closed");
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            unsafe { frame.texture.GetDesc(&raw mut desc) };
            assert_eq!(
                (desc.Format, desc.Width, desc.Height),
                (DXGI_FORMAT_NV12, w, h)
            );
            assert!(frame.qpc > last_qpc, "qpc not increasing");
            last_qpc = frame.qpc;
            distinct.insert(frame.texture.as_raw() as usize);
            frames += 1;
        }
        // The black placeholder is one texture; any further one is converted content.
        println!(
            "{frames} frames in 2 s, {} distinct textures",
            distinct.len()
        );
        assert!(distinct.len() >= 2, "no captured content converted");
        assert!((55..=65).contains(&frames), "{frames} frames");
    }
}
