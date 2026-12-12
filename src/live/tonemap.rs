//! HDR desktop to SDR: captured scRGB (linear FP16, 1.0 = 80 nits) is scaled
//! by the monitor's SDR white level, clipped at SDR white, and sRGB-encoded
//! into BGRA8 for the video processor.

use anyhow::{Context, Result, bail};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
    DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_DEVICE_INFO_TYPE,
    DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO, DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO,
    DISPLAYCONFIG_SDR_WHITE_LEVEL, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{HWND, LUID};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC};
use windows::Win32::Graphics::Gdi::{
    GetMonitorInfoW, MONITOR_DEFAULTTONEAREST, MONITORINFO, MONITORINFOEXW, MonitorFromWindow,
};
use windows::core::{PCSTR, s};

const SHADER: &str = r"
Texture2D<float4> src : register(t0);
cbuffer Params : register(b0) { float inv_white; float3 pad; };

float4 vs(uint id : SV_VertexID) : SV_Position {
    float2 uv = float2((id << 1) & 2, id & 2);
    return float4(uv * float2(2, -2) + float2(-1, 1), 0, 1);
}

float4 ps(float4 pos : SV_Position) : SV_Target {
    // SDR content ends at 1.0 and stays exact; HDR highlights above it clip.
    float3 c = saturate(src.Load(int3(pos.xy, 0)).rgb * inv_white);
    float3 s = c <= 0.0031308 ? c * 12.92 : 1.055 * pow(c, 1 / 2.4) - 0.055;
    return float4(s, 1);
}
";

/// SDR white of the monitor showing `hwnd`, in scRGB units (1.0 = 80 nits).
/// 1.0 when the monitor is not in HDR mode or the query fails.
pub fn sdr_white(hwnd: HWND) -> f32 {
    query_sdr_white(hwnd).unwrap_or(1.0)
}

fn query_sdr_white(hwnd: HWND) -> Option<f32> {
    let mut info = MONITORINFOEXW {
        monitorInfo: MONITORINFO {
            cbSize: size_of::<MONITORINFOEXW>() as u32,
            ..Default::default()
        },
        ..Default::default()
    };
    // SAFETY: `info` is a valid MONITORINFOEXW with cbSize set.
    unsafe {
        let monitor = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        GetMonitorInfoW(monitor, (&raw mut info).cast()).ok().ok()?;
    }
    let device = info.szDevice;

    let (mut n_paths, mut n_modes) = (0u32, 0u32);
    // SAFETY: valid out pointers; buffers are sized from the first call.
    let paths = unsafe {
        GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &raw mut n_paths, &raw mut n_modes)
            .ok()
            .ok()?;
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); n_paths as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); n_modes as usize];
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &raw mut n_paths,
            paths.as_mut_ptr(),
            &raw mut n_modes,
            modes.as_mut_ptr(),
            None,
        )
        .ok()
        .ok()?;
        paths.truncate(n_paths as usize);
        paths
    };

    for path in paths {
        let mut name = DISPLAYCONFIG_SOURCE_DEVICE_NAME {
            header: header::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>(
                DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
                path.sourceInfo.adapterId,
                path.sourceInfo.id,
            ),
            ..Default::default()
        };
        if !device_info(&mut name.header) || name.viewGdiDeviceName != device {
            continue;
        }
        let target = (path.targetInfo.adapterId, path.targetInfo.id);
        let mut color = DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO {
            header: header::<DISPLAYCONFIG_GET_ADVANCED_COLOR_INFO>(
                DISPLAYCONFIG_DEVICE_INFO_GET_ADVANCED_COLOR_INFO,
                target.0,
                target.1,
            ),
            ..Default::default()
        };
        if !device_info(&mut color.header) {
            return None;
        }
        // SAFETY: the union is a plain bitfield word.
        let enabled = unsafe { color.Anonymous.value } & 0b10 != 0;
        if !enabled {
            return Some(1.0);
        }
        let mut white = DISPLAYCONFIG_SDR_WHITE_LEVEL {
            header: header::<DISPLAYCONFIG_SDR_WHITE_LEVEL>(
                DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL,
                target.0,
                target.1,
            ),
            ..Default::default()
        };
        if !device_info(&mut white.header) {
            return None;
        }
        // 1000 means 80 nits, i.e. scRGB 1.0.
        return Some((white.SDRWhiteLevel as f32 / 1000.0).max(1.0));
    }
    None
}

fn header<T>(
    kind: DISPLAYCONFIG_DEVICE_INFO_TYPE,
    adapter: LUID,
    id: u32,
) -> DISPLAYCONFIG_DEVICE_INFO_HEADER {
    DISPLAYCONFIG_DEVICE_INFO_HEADER {
        r#type: kind,
        size: size_of::<T>() as u32,
        adapterId: adapter,
        id,
    }
}

/// Fills the packet that `header` starts; `header.size` covers the whole packet.
fn device_info(header: &mut DISPLAYCONFIG_DEVICE_INFO_HEADER) -> bool {
    // SAFETY: every caller passes the header field of a packet of `header.size` bytes.
    unsafe { DisplayConfigGetDeviceInfo(header) == 0 }
}

/// GPU pass from an FP16 scRGB texture to a BGRA8 sRGB texture of the same size.
pub struct Tonemap {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    params: ID3D11Buffer,
    target: Option<Target>,
}

struct Target {
    w: u32,
    h: u32,
    texture: ID3D11Texture2D,
    rtv: ID3D11RenderTargetView,
}

impl Tonemap {
    pub fn new(device: &ID3D11Device) -> Result<Tonemap> {
        let vs_code = compile(s!("vs"), s!("vs_5_0"))?;
        let ps_code = compile(s!("ps"), s!("ps_5_0"))?;
        let params_desc = D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let (mut vs, mut ps, mut params) = (None, None, None);
        // SAFETY: bytecode slices come from live blobs; out pointers are valid.
        unsafe {
            device.CreateVertexShader(blob_bytes(&vs_code), None, Some(&raw mut vs))?;
            device.CreatePixelShader(blob_bytes(&ps_code), None, Some(&raw mut ps))?;
            device.CreateBuffer(&raw const params_desc, None, Some(&raw mut params))?;
        }
        Ok(Tonemap {
            device: device.clone(),
            // SAFETY: plain COM call.
            context: unsafe { device.GetImmediateContext()? },
            vs: vs.context("no vertex shader")?,
            ps: ps.context("no pixel shader")?,
            params: params.context("no constant buffer")?,
            target: None,
        })
    }

    /// Renders `source` (FP16 scRGB) into the BGRA8 target, divided by `white`.
    /// The target is reused across calls of the same size.
    pub fn run(&mut self, source: &ID3D11Texture2D, white: f32) -> Result<ID3D11Texture2D> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: plain COM call.
        unsafe { source.GetDesc(&raw mut desc) };
        if self
            .target
            .as_ref()
            .is_none_or(|t| (t.w, t.h) != (desc.Width, desc.Height))
        {
            self.target = Some(self.make_target(desc.Width, desc.Height)?);
        }
        let target = self.target.as_ref().expect("set above");

        let params = [1.0 / white, 0.0, 0.0, 0.0];
        let mut srv = None;
        // SAFETY: all resources live on `self.device` for the duration of the draw.
        unsafe {
            self.device
                .CreateShaderResourceView(source, None, Some(&raw mut srv))
                .context("CreateShaderResourceView")?;
            let ctx = &self.context;
            ctx.UpdateSubresource(&self.params, 0, None, params.as_ptr().cast(), 0, 0);
            ctx.IASetInputLayout(None);
            ctx.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLELIST);
            ctx.VSSetShader(&self.vs, None);
            ctx.PSSetShader(&self.ps, None);
            ctx.PSSetShaderResources(0, Some(&[srv]));
            ctx.PSSetConstantBuffers(0, Some(&[Some(self.params.clone())]));
            ctx.OMSetRenderTargets(Some(&[Some(target.rtv.clone())]), None);
            ctx.RSSetViewports(Some(&[D3D11_VIEWPORT {
                Width: desc.Width as f32,
                Height: desc.Height as f32,
                MaxDepth: 1.0,
                ..Default::default()
            }]));
            ctx.Draw(3, 0);
            // Unbind so the source can go back to the frame pool.
            ctx.PSSetShaderResources(0, Some(&[None]));
            ctx.OMSetRenderTargets(None, None);
        }
        Ok(target.texture.clone())
    }

    fn make_target(&self, w: u32, h: u32) -> Result<Target> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let (mut texture, mut rtv) = (None, None);
        // SAFETY: valid descriptor and out pointers.
        unsafe {
            self.device
                .CreateTexture2D(&raw const desc, None, Some(&raw mut texture))?;
            let texture = texture.as_ref().context("no tonemap target")?;
            self.device
                .CreateRenderTargetView(texture, None, Some(&raw mut rtv))?;
        }
        Ok(Target {
            w,
            h,
            texture: texture.expect("checked above"),
            rtv: rtv.context("no render target view")?,
        })
    }
}

fn compile(entry: PCSTR, target: PCSTR) -> Result<ID3DBlob> {
    let (mut code, mut errors) = (None, None);
    // SAFETY: the source slice and out pointers are valid for the call.
    let res = unsafe {
        D3DCompile(
            SHADER.as_ptr().cast(),
            SHADER.len(),
            None,
            None,
            None,
            entry,
            target,
            0,
            0,
            &raw mut code,
            Some(&raw mut errors),
        )
    };
    if let Err(e) = res {
        let msg = errors
            .map(|b| String::from_utf8_lossy(blob_bytes(&b)).into_owned())
            .unwrap_or_default();
        bail!("D3DCompile: {e}: {msg}");
    }
    code.context("D3DCompile returned no code")
}

fn blob_bytes(blob: &ID3DBlob) -> &[u8] {
    // SAFETY: the blob owns this buffer for its lifetime.
    unsafe { std::slice::from_raw_parts(blob.GetBufferPointer().cast(), blob.GetBufferSize()) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::live::capture::create_device;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT;
    use windows::Win32::UI::WindowsAndMessaging::GetDesktopWindow;

    fn f16(v: f32) -> u16 {
        // Exact for the test values: zero or normal, no rounding needed.
        if v == 0.0 {
            return 0;
        }
        let bits = v.to_bits();
        let exp = ((bits >> 23) & 0xff) as i32 - 127 + 15;
        (((bits >> 16) & 0x8000) | ((exp as u32) << 10) | ((bits >> 13) & 0x3ff)) as u16
    }

    /// Tone-maps grey pixels on the GPU and reads back the BGRA bytes.
    fn render(values: &[f32], white: f32) -> Vec<u8> {
        let device = create_device().expect("device");
        let w = values.len() as u32;
        let pixels: Vec<u16> = values
            .iter()
            .flat_map(|&v| [f16(v), f16(v), f16(v), f16(1.0)])
            .collect();
        let desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: 1,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R16G16B16A16_FLOAT,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let init = D3D11_SUBRESOURCE_DATA {
            pSysMem: pixels.as_ptr().cast(),
            SysMemPitch: w * 8,
            SysMemSlicePitch: 0,
        };
        let mut source = None;
        unsafe {
            device.CreateTexture2D(
                &raw const desc,
                Some(&raw const init),
                Some(&raw mut source),
            )
        }
        .expect("source");
        let mut tonemap = Tonemap::new(&device).expect("tonemap");
        let out = tonemap.run(&source.unwrap(), white).expect("run");

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..desc
        };
        let mut staging = None;
        unsafe {
            device
                .CreateTexture2D(&raw const staging_desc, None, Some(&raw mut staging))
                .expect("staging");
            let staging = staging.unwrap();
            let ctx = device.GetImmediateContext().unwrap();
            ctx.CopyResource(&staging, &out);
            let mut map = D3D11_MAPPED_SUBRESOURCE::default();
            ctx.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&raw mut map))
                .expect("map");
            let bytes =
                std::slice::from_raw_parts(map.pData.cast::<u8>(), (w * 4) as usize).to_vec();
            ctx.Unmap(&staging, 0);
            bytes
        }
    }

    #[test]
    #[ignore = "needs a GPU"]
    fn sdr_white_maps_to_full_white() {
        // White at 200 nits (scRGB 2.5), mid grey, black, an HDR highlight.
        let out = render(&[2.5, 0.25 * 2.5, 0.0, 10.0], 2.5);
        let grey: Vec<u8> = out.chunks(4).map(|p| p[0]).collect();
        println!("{grey:?}");
        assert_eq!(grey[0], 255);
        // Linear 0.25 is sRGB ~137.
        assert!((130..=144).contains(&grey[1]), "grey {}", grey[1]);
        assert_eq!(grey[2], 0);
        assert_eq!(grey[3], 255);
        assert!(
            out.chunks(4)
                .all(|p| p[0] == p[1] && p[1] == p[2] && p[3] == 255)
        );
    }

    #[test]
    #[ignore = "needs a display"]
    fn reports_sdr_white() {
        // SAFETY: plain Win32 call.
        let white = sdr_white(unsafe { GetDesktopWindow() });
        println!("SDR white: {white} ({} nits)", white * 80.0);
        assert!(white >= 1.0);
    }
}
