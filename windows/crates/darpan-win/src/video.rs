//! D3D11 + Media Foundation H.264 decoder, BT.709 NV12→BGRA HLSL renderer, DXGI Flip-Discard
//! swapchain, and offscreen BGRA readback for `--self-test`.

use std::ptr;

use darpan_core::annexb;
use darpan_core::input::{Point2D, Rect2D, ScaleMode, Size2D, VideoGeometry};
use windows::core::{Interface, GUID, HRESULT, PCSTR};
use windows::Win32::Foundation::{HMODULE, HWND, RECT};
use windows::Win32::Graphics::Direct3D::Fxc::D3DCompile;
use windows::Win32::Graphics::Direct3D::{
    ID3DBlob, D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL,
    D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1, D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP,
    D3D_SRV_DIMENSION_TEXTURE2D,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11CreateDevice, ID3D11Buffer, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
    ID3D11PixelShader, ID3D11RenderTargetView, ID3D11SamplerState, ID3D11ShaderResourceView,
    ID3D11Texture2D, ID3D11VertexShader, D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET,
    D3D11_BIND_SHADER_RESOURCE, D3D11_BUFFER_DESC, D3D11_COMPARISON_NEVER,
    D3D11_CPU_ACCESS_READ, D3D11_CPU_ACCESS_WRITE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_FILTER_MIN_MAG_MIP_LINEAR,
    D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ, D3D11_MAP_WRITE_DISCARD, D3D11_SAMPLER_DESC,
    D3D11_SDK_VERSION, D3D11_SHADER_RESOURCE_VIEW_DESC, D3D11_SHADER_RESOURCE_VIEW_DESC_0,
    D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_SRV, D3D11_TEXTURE2D_DESC, D3D11_TEXTURE_ADDRESS_CLAMP,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_DYNAMIC, D3D11_USAGE_STAGING, D3D11_VIEWPORT,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_IGNORE, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12,
    DXGI_FORMAT_R8G8_UNORM, DXGI_FORMAT_R8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGIAdapter1, IDXGIDevice, IDXGIFactory2, IDXGISwapChain1, DXGI_ADAPTER_FLAG_SOFTWARE,
    DXGI_MWA_NO_ALT_ENTER, DXGI_SCALING_STRETCH, DXGI_SWAP_CHAIN_DESC1,
    DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Media::MediaFoundation::{
    ICodecAPI, IMF2DBuffer, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaType, IMFSample,
    IMFTransform, MFCreateDXGIDeviceManager, MFCreateMediaType, MFCreateMemoryBuffer,
    MFCreateSample, MFMediaType_Video, MFShutdown, MFStartup, MFVideoArea, MFVideoFormat_H264,
    MFVideoFormat_NV12, CODECAPI_AVLowLatencyMode, MFSTARTUP_FULL, MFT_MESSAGE_COMMAND_DRAIN,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE,
    MF_MT_GEOMETRIC_APERTURE, MF_MT_MAJOR_TYPE, MF_MT_MINIMUM_DISPLAY_APERTURE, MF_MT_SUBTYPE,
    MF_SA_D3D11_AWARE, MF_VERSION,
};
use windows::Win32::System::Com::{CoCreateInstance, CLSCTX_INPROC_SERVER};
use windows::Win32::System::Variant::VARIANT;

/// Microsoft H.264 Video Decoder MFT CLSID (`{62CE7E72-4C71-4D20-B15D-452831A87D9D}`).
const CLSID_CMSH264_DECODER_MFT: GUID = GUID::from_u128(0x62ce7e72_4c71_4d20_b15d_452831a87d9d);

/// `REGDB_E_CLASSNOTREG` (`0x80040154`) returned on Windows Server without `Server-Media-Foundation`.
pub const REGDB_E_CLASSNOTREG: HRESULT = HRESULT(0x8004_0154_u32 as i32);

/// Returns true when a Media Foundation decoder error indicates `msmpeg2vdec.dll` is not registered.
pub fn is_mf_class_not_registered(err: &str) -> bool {
    err.contains("0x80040154") || err.contains("REGDB_E_CLASSNOTREG")
}

const NV12_SHADER_HLSL: &str = r#"
cbuffer CropParams : register(b0) {
    float2 uv_origin;
    float2 uv_scale;
};

struct VsOut {
    float4 pos : SV_POSITION;
    float2 uv  : TEXCOORD0;
};

VsOut vs_main(uint vid : SV_VertexID) {
    float2 quad[4] = {
        float2(-1.0,  1.0),
        float2( 1.0,  1.0),
        float2(-1.0, -1.0),
        float2( 1.0, -1.0)
    };
    float2 tex[4] = {
        float2(0.0, 0.0),
        float2(1.0, 0.0),
        float2(0.0, 1.0),
        float2(1.0, 1.0)
    };
    VsOut o;
    o.pos = float4(quad[vid], 0.0, 1.0);
    o.uv  = uv_origin + tex[vid] * uv_scale;
    return o;
}

Texture2D<float>  texY  : register(t0);
Texture2D<float2> texUV : register(t1);
SamplerState      samp  : register(s0);

// BT.709 limited-range (Y: 16..235, UV: 16..240) -> sRGB/BGRA
float4 ps_main(VsOut inp) : SV_TARGET {
    float y_raw = texY.Sample(samp, inp.uv);
    float2 uv_raw = texUV.Sample(samp, inp.uv);
    float y = (y_raw - (16.0 / 255.0)) * (255.0 / 219.0);
    float u = (uv_raw.x - (128.0 / 255.0)) * (255.0 / 224.0);
    float v = (uv_raw.y - (128.0 / 255.0)) * (255.0 / 224.0);
    float r = saturate(y + 1.5748 * v);
    float g = saturate(y - 0.187324 * u - 0.468124 * v);
    float b = saturate(y + 1.8556 * u);
    return float4(r, g, b, 1.0);
}
"#;

#[repr(C)]
#[derive(Clone, Copy)]
struct CropParams {
    uv_origin: [f32; 2],
    uv_scale: [f32; 2],
}

/// Process-wide Media Foundation lifetime guard.
pub struct MediaFoundationGuard;

impl MediaFoundationGuard {
    pub fn startup() -> Result<Self, String> {
        unsafe { MFStartup(MF_VERSION, MFSTARTUP_FULL) }
            .map_err(|e| format!("MFStartup failed: {e}"))?;
        Ok(Self)
    }
}

impl Drop for MediaFoundationGuard {
    fn drop(&mut self) {
        unsafe {
            let _ = MFShutdown();
        }
    }
}

/// GPU device + NV12→BGRA shader pipeline (hardware D3D11 preferred, automatic WARP fallback).
pub struct D3dContext {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter_name: String,
    pub is_warp: bool,
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    sampler: ID3D11SamplerState,
    crop_cb: ID3D11Buffer,
    // Reusable upload / GPU copy textures for NV12 planes.
    nv12_copy_tex: Option<(u32, u32, ID3D11Texture2D, ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
    cpu_planes: Option<(u32, u32, ID3D11Texture2D, ID3D11Texture2D, ID3D11ShaderResourceView, ID3D11ShaderResourceView)>,
}

impl D3dContext {
    pub fn new(prefer_warp: bool) -> Result<Self, String> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut achieved = D3D_FEATURE_LEVEL::default();
        let mut is_warp = false;

        if !prefer_warp {
            let hw_flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
            let res = unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    HMODULE::default(),
                    hw_flags,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    Some(&mut achieved),
                    Some(&mut context),
                )
            };
            if res.is_err() {
                // Retry hardware without VIDEO_SUPPORT before falling back to WARP.
                let _ = unsafe {
                    D3D11CreateDevice(
                        None,
                        D3D_DRIVER_TYPE_HARDWARE,
                        HMODULE::default(),
                        D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                        Some(&levels),
                        D3D11_SDK_VERSION,
                        Some(&mut device),
                        Some(&mut achieved),
                        Some(&mut context),
                    )
                };
            }
        }

        if device.is_none() {
            is_warp = true;
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_FLAG(D3D11_CREATE_DEVICE_BGRA_SUPPORT.0),
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    Some(&mut achieved),
                    Some(&mut context),
                )
            }
            .map_err(|e| format!("D3D11CreateDevice (WARP) failed: {e}"))?;
        }

        let device = device.ok_or_else(|| "D3D11 device missing".to_string())?;
        let context = context.ok_or_else(|| "D3D11 context missing".to_string())?;

        // Enable multithread protection for shared DXGI/MF/D2D access.
        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let (adapter_name, adapter_is_software) = query_adapter_info(&device).unwrap_or_else(|| {
            (
                if is_warp {
                    "Microsoft Basic Render Driver (WARP)".to_string()
                } else {
                    "Direct3D 11 Hardware Adapter".to_string()
                },
                is_warp,
            )
        });
        if adapter_is_software {
            is_warp = true;
        }

        let vs_blob = compile_hlsl(NV12_SHADER_HLSL, "vs_main\0", "vs_5_0\0")?;
        let ps_blob = compile_hlsl(NV12_SHADER_HLSL, "ps_main\0", "ps_5_0\0")?;

        let mut vs: Option<ID3D11VertexShader> = None;
        let mut ps: Option<ID3D11PixelShader> = None;
        unsafe {
            let vs_bytes =
                std::slice::from_raw_parts(vs_blob.GetBufferPointer().cast::<u8>(), vs_blob.GetBufferSize());
            device
                .CreateVertexShader(vs_bytes, None, Some(&mut vs))
                .map_err(|e| format!("CreateVertexShader: {e}"))?;
            let ps_bytes =
                std::slice::from_raw_parts(ps_blob.GetBufferPointer().cast::<u8>(), ps_blob.GetBufferSize());
            device
                .CreatePixelShader(ps_bytes, None, Some(&mut ps))
                .map_err(|e| format!("CreatePixelShader: {e}"))?;
        }
        let vs = vs.ok_or_else(|| "VS creation returned None".to_string())?;
        let ps = ps.ok_or_else(|| "PS creation returned None".to_string())?;

        let samp_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            ComparisonFunc: D3D11_COMPARISON_NEVER,
            MinLOD: 0.0,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler: Option<ID3D11SamplerState> = None;
        unsafe { device.CreateSamplerState(&samp_desc, Some(&mut sampler)) }
            .map_err(|e| format!("CreateSamplerState: {e}"))?;
        let sampler = sampler.ok_or_else(|| "Sampler creation returned None".to_string())?;

        let init_crop = CropParams {
            uv_origin: [0.0, 0.0],
            uv_scale: [1.0, 1.0],
        };
        let cb_desc = D3D11_BUFFER_DESC {
            ByteWidth: std::mem::size_of::<CropParams>() as u32,
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let cb_init = D3D11_SUBRESOURCE_DATA {
            pSysMem: (&init_crop as *const CropParams).cast(),
            ..Default::default()
        };
        let mut crop_cb: Option<ID3D11Buffer> = None;
        unsafe { device.CreateBuffer(&cb_desc, Some(&cb_init), Some(&mut crop_cb)) }
            .map_err(|e| format!("CreateBuffer(crop_cb): {e}"))?;
        let crop_cb = crop_cb.ok_or_else(|| "Crop CB creation returned None".to_string())?;

        Ok(Self {
            device,
            context,
            adapter_name,
            is_warp,
            vs,
            ps,
            sampler,
            crop_cb,
            nv12_copy_tex: None,
            cpu_planes: None,
        })
    }

    pub fn create_swapchain(
        &self,
        hwnd: HWND,
        width: u32,
        height: u32,
    ) -> Result<IDXGISwapChain1, String> {
        let dxgi_dev: IDXGIDevice = self
            .device
            .cast()
            .map_err(|e| format!("cast IDXGIDevice: {e}"))?;
        let adapter = unsafe { dxgi_dev.GetAdapter() }
            .map_err(|e| format!("GetAdapter: {e}"))?;
        let factory: IDXGIFactory2 = unsafe { adapter.GetParent() }
            .map_err(|e| format!("GetParent(IDXGIFactory2): {e}"))?;

        let desc = DXGI_SWAP_CHAIN_DESC1 {
            Width: width.max(1),
            Height: height.max(1),
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            Stereo: false.into(),
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
            BufferCount: 2,
            Scaling: DXGI_SCALING_STRETCH,
            SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
            AlphaMode: DXGI_ALPHA_MODE_IGNORE,
            Flags: 0,
        };
        let sc = unsafe { factory.CreateSwapChainForHwnd(&self.device, hwnd, &desc, None, None) }
            .map_err(|e| format!("CreateSwapChainForHwnd: {e}"))?;
        unsafe {
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);
        }
        Ok(sc)
    }

    /// Uploads a decoded frame (either GPU NV12 texture or CPU NV12 planes) and renders BT.709 BGRA
    /// into `rtv` inside `viewport` (clearing letterbox areas to pure black).
    pub fn render_frame(
        &mut self,
        frame: &DecodedFrame,
        rtv: &ID3D11RenderTargetView,
        target_w: u32,
        target_h: u32,
        dest_rect: Rect2D,
    ) -> Result<(), String> {
        let (y_srv, uv_srv, tex_w, tex_h) = match &frame.storage {
            FrameStorage::GpuNv12 {
                texture,
                subresource,
                tex_w,
                tex_h,
            } => {
                self.ensure_nv12_copy(*tex_w, *tex_h)?;
                let (_, _, dst_tex, y_srv, uv_srv) = self.nv12_copy_tex.as_ref().unwrap();
                unsafe {
                    self.context.CopySubresourceRegion(
                        dst_tex,
                        0,
                        0,
                        0,
                        0,
                        texture,
                        *subresource,
                        None,
                    );
                }
                (y_srv.clone(), uv_srv.clone(), *tex_w, *tex_h)
            }
            FrameStorage::CpuNv12 {
                y_plane,
                uv_plane,
                coded_w,
                coded_h,
            } => {
                self.ensure_cpu_planes(*coded_w, *coded_h)?;
                let (_, _, y_tex, uv_tex, y_srv, uv_srv) = self.cpu_planes.as_ref().unwrap();
                upload_dynamic_plane(&self.context, y_tex, y_plane, *coded_w as usize, *coded_h as usize)?;
                upload_dynamic_plane(
                    &self.context,
                    uv_tex,
                    uv_plane,
                    *coded_w as usize,
                    (*coded_h / 2) as usize,
                )?;
                (y_srv.clone(), uv_srv.clone(), *coded_w, *coded_h)
            }
        };

        let crop = CropParams {
            uv_origin: [
                frame.crop_x as f32 / tex_w.max(1) as f32,
                frame.crop_y as f32 / tex_h.max(1) as f32,
            ],
            uv_scale: [
                frame.width as f32 / tex_w.max(1) as f32,
                frame.height as f32 / tex_h.max(1) as f32,
            ],
        };
        unsafe {
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&self.crop_cb, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
                .map_err(|e| format!("Map crop_cb: {e}"))?;
            ptr::copy_nonoverlapping(&crop, mapped.pData.cast::<CropParams>(), 1);
            self.context.Unmap(&self.crop_cb, 0);

            let clear = [0.0f32, 0.0, 0.0, 1.0];
            self.context.ClearRenderTargetView(rtv, &clear);
            self.context.OMSetRenderTargets(Some(&[Some(rtv.clone())]), None);

            let vp = D3D11_VIEWPORT {
                TopLeftX: dest_rect.x as f32,
                TopLeftY: dest_rect.y as f32,
                Width: (dest_rect.width as f32).clamp(1.0, target_w.max(1) as f32 * 4.0),
                Height: (dest_rect.height as f32).clamp(1.0, target_h.max(1) as f32 * 4.0),
                MinDepth: 0.0,
                MaxDepth: 1.0,
            };
            self.context.RSSetViewports(Some(&[vp]));
            self.context.IASetInputLayout(None);
            self.context
                .IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            self.context.VSSetShader(&self.vs, None);
            self.context
                .VSSetConstantBuffers(0, Some(&[Some(self.crop_cb.clone())]));
            self.context.PSSetShader(&self.ps, None);
            self.context
                .PSSetShaderResources(0, Some(&[Some(y_srv), Some(uv_srv)]));
            self.context
                .PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            self.context.Draw(4, 0);

            // Unbind SRVs to avoid D3D11 hazard warnings on subsequent copies.
            self.context.PSSetShaderResources(0, Some(&[None, None]));
        }
        Ok(())
    }

    /// Renders `frame` into a fresh offscreen BGRA texture and reads back tightly-packed BGRA bytes.
    pub fn render_frame_to_bgra(&mut self, frame: &DecodedFrame) -> Result<(u32, u32, Vec<u8>), String> {
        let w = frame.width.max(1);
        let h = frame.height.max(1);
        let rt_desc = D3D11_TEXTURE2D_DESC {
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
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut rt_tex: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&rt_desc, None, Some(&mut rt_tex)) }
            .map_err(|e| format!("CreateTexture2D(offscreen RT): {e}"))?;
        let rt_tex = rt_tex.ok_or_else(|| "offscreen RT is None".to_string())?;
        let mut rtv: Option<ID3D11RenderTargetView> = None;
        unsafe { self.device.CreateRenderTargetView(&rt_tex, None, Some(&mut rtv)) }
            .map_err(|e| format!("CreateRenderTargetView: {e}"))?;
        let rtv = rtv.ok_or_else(|| "offscreen RTV is None".to_string())?;

        let full = Rect2D {
            x: 0.0,
            y: 0.0,
            width: w as f64,
            height: h as f64,
        };
        self.render_frame(frame, &rtv, w, h, full)?;

        let stage_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut stage: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&stage_desc, None, Some(&mut stage)) }
            .map_err(|e| format!("CreateTexture2D(staging): {e}"))?;
        let stage = stage.ok_or_else(|| "staging texture is None".to_string())?;

        let mut out = vec![0u8; (w * h * 4) as usize];
        unsafe {
            self.context.CopyResource(&stage, &rt_tex);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(&stage, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(|e| format!("Map staging BGRA: {e}"))?;
            let row_bytes = (w * 4) as usize;
            let pitch = mapped.RowPitch as usize;
            let src_base = mapped.pData.cast::<u8>();
            for y in 0..h as usize {
                ptr::copy_nonoverlapping(
                    src_base.add(y * pitch),
                    out.as_mut_ptr().add(y * row_bytes),
                    row_bytes,
                );
            }
            self.context.Unmap(&stage, 0);
        }
        Ok((w, h, out))
    }

    fn ensure_nv12_copy(&mut self, w: u32, h: u32) -> Result<(), String> {
        if let Some((cw, ch, _, _, _)) = &self.nv12_copy_tex {
            if *cw == w && *ch == h {
                return Ok(());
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
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let mut tex: Option<ID3D11Texture2D> = None;
        unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex)) }
            .map_err(|e| format!("CreateTexture2D(NV12): {e}"))?;
        let tex = tex.ok_or_else(|| "NV12 texture is None".to_string())?;

        let y_srv = create_2d_srv(&self.device, &tex, DXGI_FORMAT_R8_UNORM)?;
        let uv_srv = create_2d_srv(&self.device, &tex, DXGI_FORMAT_R8G8_UNORM)?;
        self.nv12_copy_tex = Some((w, h, tex, y_srv, uv_srv));
        Ok(())
    }

    fn ensure_cpu_planes(&mut self, w: u32, h: u32) -> Result<(), String> {
        if let Some((cw, ch, _, _, _, _)) = &self.cpu_planes {
            if *cw == w && *ch == h {
                return Ok(());
            }
        }
        let y_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let uv_desc = D3D11_TEXTURE2D_DESC {
            Width: (w / 2).max(1),
            Height: (h / 2).max(1),
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_R8G8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DYNAMIC,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            CPUAccessFlags: D3D11_CPU_ACCESS_WRITE.0 as u32,
            ..Default::default()
        };
        let mut y_tex: Option<ID3D11Texture2D> = None;
        let mut uv_tex: Option<ID3D11Texture2D> = None;
        unsafe {
            self.device
                .CreateTexture2D(&y_desc, None, Some(&mut y_tex))
                .map_err(|e| format!("CreateTexture2D(Y): {e}"))?;
            self.device
                .CreateTexture2D(&uv_desc, None, Some(&mut uv_tex))
                .map_err(|e| format!("CreateTexture2D(UV): {e}"))?;
        }
        let y_tex = y_tex.ok_or_else(|| "Y texture is None".to_string())?;
        let uv_tex = uv_tex.ok_or_else(|| "UV texture is None".to_string())?;
        let y_srv = create_2d_srv(&self.device, &y_tex, DXGI_FORMAT_R8_UNORM)?;
        let uv_srv = create_2d_srv(&self.device, &uv_tex, DXGI_FORMAT_R8G8_UNORM)?;
        self.cpu_planes = Some((w, h, y_tex, uv_tex, y_srv, uv_srv));
        Ok(())
    }
}

fn create_2d_srv(
    device: &ID3D11Device,
    tex: &ID3D11Texture2D,
    format: windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
) -> Result<ID3D11ShaderResourceView, String> {
    let desc = D3D11_SHADER_RESOURCE_VIEW_DESC {
        Format: format,
        ViewDimension: D3D_SRV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_SHADER_RESOURCE_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_SRV {
                MostDetailedMip: 0,
                MipLevels: 1,
            },
        },
    };
    let mut srv: Option<ID3D11ShaderResourceView> = None;
    unsafe { device.CreateShaderResourceView(tex, Some(&desc), Some(&mut srv)) }
        .map_err(|e| format!("CreateShaderResourceView: {e}"))?;
    srv.ok_or_else(|| "SRV creation returned None".to_string())
}

fn upload_dynamic_plane(
    ctx: &ID3D11DeviceContext,
    tex: &ID3D11Texture2D,
    src: &[u8],
    row_bytes: usize,
    rows: usize,
) -> Result<(), String> {
    unsafe {
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        ctx.Map(tex, 0, D3D11_MAP_WRITE_DISCARD, 0, Some(&mut mapped))
            .map_err(|e| format!("Map dynamic plane: {e}"))?;
        let dst_pitch = mapped.RowPitch as usize;
        let dst_base = mapped.pData.cast::<u8>();
        let copy_rows = rows.min(src.len() / row_bytes.max(1));
        for y in 0..copy_rows {
            ptr::copy_nonoverlapping(
                src.as_ptr().add(y * row_bytes),
                dst_base.add(y * dst_pitch),
                row_bytes,
            );
        }
        ctx.Unmap(tex, 0);
    }
    Ok(())
}

fn compile_hlsl(src: &str, entry: &str, target: &str) -> Result<ID3DBlob, String> {
    let mut blob: Option<ID3DBlob> = None;
    let mut err: Option<ID3DBlob> = None;
    let res = unsafe {
        D3DCompile(
            src.as_ptr().cast(),
            src.len(),
            PCSTR::null(),
            None,
            None,
            PCSTR(entry.as_ptr()),
            PCSTR(target.as_ptr()),
            0,
            0,
            &mut blob,
            Some(&mut err),
        )
    };
    if let Err(e) = res {
        let msg = err
            .map(|b| unsafe {
                let s = std::slice::from_raw_parts(
                    b.GetBufferPointer().cast::<u8>(),
                    b.GetBufferSize(),
                );
                String::from_utf8_lossy(s).trim().to_string()
            })
            .unwrap_or_default();
        return Err(format!("D3DCompile failed: {e} {msg}"));
    }
    blob.ok_or_else(|| "D3DCompile returned null blob".to_string())
}

fn query_adapter_info(device: &ID3D11Device) -> Option<(String, bool)> {
    let dxgi_dev: IDXGIDevice = device.cast().ok()?;
    let adapter = unsafe { dxgi_dev.GetAdapter().ok()? };
    if let Ok(adapter1) = adapter.cast::<IDXGIAdapter1>() {
        if let Ok(desc1) = unsafe { adapter1.GetDesc1() } {
            let len = desc1
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc1.Description.len());
            let name = String::from_utf16_lossy(&desc1.Description[..len]);
            let is_sw = (desc1.Flags & (DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32)) != 0;
            return Some((name, is_sw));
        }
    }
    let desc = unsafe { adapter.GetDesc().ok()? };
    let len = desc
        .Description
        .iter()
        .position(|&c| c == 0)
        .unwrap_or(desc.Description.len());
    Some((String::from_utf16_lossy(&desc.Description[..len]), false))
}

pub enum FrameStorage {
    GpuNv12 {
        texture: ID3D11Texture2D,
        subresource: u32,
        tex_w: u32,
        tex_h: u32,
    },
    CpuNv12 {
        y_plane: Vec<u8>,
        uv_plane: Vec<u8>,
        coded_w: u32,
        coded_h: u32,
    },
}

pub struct DecodedFrame {
    pub width: u32,
    pub height: u32,
    pub crop_x: u32,
    pub crop_y: u32,
    pub hardware: bool,
    pub storage: FrameStorage,
}

/// Windows Media Foundation `CLSID_CMSH264DecoderMFT` low-latency H.264 decoder.
pub struct H264Decoder {
    mft: IMFTransform,
    _dxgi_mgr: Option<IMFDXGIDeviceManager>,
    pub hardware: bool,
    coded_w: u32,
    coded_h: u32,
    crop_x: u32,
    crop_y: u32,
    visible_w: u32,
    visible_h: u32,
    stride: i32,
    provides_samples: bool,
    sample_index: i64,
}

impl H264Decoder {
    pub fn new(d3d: Option<&D3dContext>, width: u32, height: u32) -> Result<Self, String> {
        let mft: IMFTransform = unsafe {
            CoCreateInstance(&CLSID_CMSH264_DECODER_MFT, None, CLSCTX_INPROC_SERVER)
        }
        .map_err(|e| {
            if e.code() == REGDB_E_CLASSNOTREG {
                format!("CoCreateInstance(CMSH264DecoderMFT): REGDB_E_CLASSNOTREG (0x80040154): {e}")
            } else {
                format!("CoCreateInstance(CMSH264DecoderMFT): {e}")
            }
        })?;

        let mut dxgi_mgr: Option<IMFDXGIDeviceManager> = None;
        let mut hardware = false;

        if let Some(d3d_ctx) = d3d {
            if !d3d_ctx.is_warp {
                let d3d11_aware = unsafe {
                    mft.GetAttributes()
                        .ok()
                        .and_then(|a| a.GetUINT32(&MF_SA_D3D11_AWARE).ok())
                        .unwrap_or(0)
                };
                if d3d11_aware != 0 {
                    let mut token = 0u32;
                    let mut mgr: Option<IMFDXGIDeviceManager> = None;
                    if unsafe { MFCreateDXGIDeviceManager(&mut token, &mut mgr) }.is_ok() {
                        if let Some(mgr) = mgr {
                            let dev_unk: windows::core::IUnknown = d3d_ctx.device.clone().into();
                            if unsafe { mgr.ResetDevice(&dev_unk, token) }.is_ok() {
                                let mgr_unk: windows::core::IUnknown = mgr.clone().into();
                                if unsafe {
                                    mft.ProcessMessage(
                                        MFT_MESSAGE_SET_D3D_MANAGER,
                                        mgr_unk.as_raw() as usize,
                                    )
                                }
                                .is_ok()
                                {
                                    dxgi_mgr = Some(mgr);
                                    hardware = true;
                                }
                            }
                        }
                    }
                }
            }
        }

        // Enable low-latency decoding via both MFT attributes and ICodecAPI.
        // Per Microsoft Learn, the H.264 decoder expects VT_UI4 (1u32) for CODECAPI_AVLowLatencyMode.
        if let Ok(attrs) = unsafe { mft.GetAttributes() } {
            unsafe {
                let _ = attrs.SetUINT32(&MF_LOW_LATENCY, 1);
            }
        }
        if let Ok(codec_api) = mft.cast::<ICodecAPI>() {
            let v = VARIANT::from(1u32);
            unsafe {
                let _ = codec_api.SetValue(&CODECAPI_AVLowLatencyMode, &v);
            }
        }

        // Input media type: H.264 Annex-B byte-stream.
        let in_type = unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType: {e}"))?;
        unsafe {
            in_type
                .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                .map_err(|e| format!("SetGUID(major): {e}"))?;
            in_type
                .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
                .map_err(|e| format!("SetGUID(H264): {e}"))?;
            if width > 0 && height > 0 {
                let packed = ((width as u64) << 32) | (height as u64);
                let _ = in_type.SetUINT64(&MF_MT_FRAME_SIZE, packed);
            }
            mft.SetInputType(0, &in_type, 0)
                .map_err(|e| format!("MFT SetInputType(H264): {e}"))?;
        }

        let mut dec = Self {
            mft,
            _dxgi_mgr: dxgi_mgr,
            hardware,
            coded_w: width.max(16),
            coded_h: height.max(16),
            crop_x: 0,
            crop_y: 0,
            visible_w: width.max(16),
            visible_h: height.max(16),
            stride: width.max(16) as i32,
            provides_samples: false,
            sample_index: 0,
        };
        dec.select_nv12_output_type()?;
        unsafe {
            let _ = dec
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = dec
                .mft
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
        }
        Ok(dec)
    }

    pub fn flush(&mut self) {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0);
        }
    }

    /// Feeds one Darpan access unit (`avcc` + optional `sps`/`pps` converted to Annex-B) and
    /// collects any immediately available decoded frames.
    pub fn decode_job(
        &mut self,
        avcc: &[u8],
        sps: Option<&[u8]>,
        pps: Option<&[u8]>,
    ) -> Result<Vec<DecodedFrame>, String> {
        let mut prepend: Vec<&[u8]> = Vec::new();
        if let Some(s) = sps {
            prepend.push(s);
        }
        if let Some(p) = pps {
            prepend.push(p);
        }
        let annexb = annexb::from_avcc(avcc, 4, &prepend);
        self.decode_annexb(&annexb)
    }

    /// Feeds one Annex-B access unit directly into the MFT and returns decoded frames.
    pub fn decode_annexb(&mut self, annexb_au: &[u8]) -> Result<Vec<DecodedFrame>, String> {
        let sample = create_input_sample(annexb_au, self.sample_index)?;
        self.sample_index += 1;

        let mut frames = Vec::new();
        let mut input_accepted = false;
        for _ in 0..8 {
            match unsafe { self.mft.ProcessInput(0, &sample, 0) } {
                Ok(()) => {
                    input_accepted = true;
                    break;
                }
                Err(_) => {
                    // Output buffer full: drain before retrying input.
                    let drained = self.pull_available_outputs()?;
                    if drained.is_empty() {
                        break;
                    }
                    frames.extend(drained);
                }
            }
        }
        if !input_accepted {
            return Err("MFT ProcessInput rejected sample".to_string());
        }
        frames.extend(self.pull_available_outputs()?);
        Ok(frames)
    }

    /// Sends `MFT_MESSAGE_COMMAND_DRAIN` and pulls any buffered frames (used at end of fixture).
    pub fn drain(&mut self) -> Result<Vec<DecodedFrame>, String> {
        unsafe {
            let _ = self.mft.ProcessMessage(MFT_MESSAGE_COMMAND_DRAIN, 0);
        }
        self.pull_available_outputs()
    }

    fn pull_available_outputs(&mut self) -> Result<Vec<DecodedFrame>, String> {
        let mut out = Vec::new();
        for _ in 0..32 {
            let alloc_sample = if !self.provides_samples {
                let info = unsafe { self.mft.GetOutputStreamInfo(0) }
                    .map_err(|e| format!("GetOutputStreamInfo: {e}"))?;
                let sample = unsafe { MFCreateSample() }
                    .map_err(|e| format!("MFCreateSample(out): {e}"))?;
                let buf_size = info
                    .cbSize
                    .max(self.coded_w.max(64) * self.coded_h.max(64) * 2);
                let mem = unsafe { MFCreateMemoryBuffer(buf_size) }
                    .map_err(|e| format!("MFCreateMemoryBuffer(out): {e}"))?;
                unsafe { sample.AddBuffer(&mem) }
                    .map_err(|e| format!("AddBuffer(out): {e}"))?;
                Some(sample)
            } else {
                None
            };

            let mut out_buf = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: std::mem::ManuallyDrop::new(alloc_sample),
                dwStatus: 0,
                pEvents: std::mem::ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let res = unsafe { self.mft.ProcessOutput(0, &mut out_buf, &mut status) };

            let sample_opt = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pSample) };
            let _events_opt = unsafe { std::mem::ManuallyDrop::take(&mut out_buf[0].pEvents) };

            match res {
                Ok(()) => {
                    if let Some(sample) = sample_opt {
                        out.push(self.extract_frame(&sample)?);
                    }
                }
                Err(e) if e.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    self.select_nv12_output_type()?;
                }
                Err(e) => return Err(format!("MFT ProcessOutput failed: {e}")),
            }
        }
        Ok(out)
    }

    fn select_nv12_output_type(&mut self) -> Result<(), String> {
        let mut chosen: Option<IMFMediaType> = None;
        for idx in 0..32u32 {
            let Ok(mt) = (unsafe { self.mft.GetOutputAvailableType(0, idx) }) else {
                break;
            };
            if let Ok(sub) = unsafe { mt.GetGUID(&MF_MT_SUBTYPE) } {
                if sub == MFVideoFormat_NV12 {
                    chosen = Some(mt);
                    break;
                }
            }
        }
        let mt = chosen.ok_or_else(|| "H.264 MFT did not offer NV12 output".to_string())?;
        unsafe {
            self.mft
                .SetOutputType(0, &mt, 0)
                .map_err(|e| format!("MFT SetOutputType(NV12): {e}"))?;
        }
        self.refresh_output_geometry()?;
        Ok(())
    }

    fn refresh_output_geometry(&mut self) -> Result<(), String> {
        let mt = unsafe { self.mft.GetOutputCurrentType(0) }
            .map_err(|e| format!("GetOutputCurrentType: {e}"))?;
        if let Ok(packed) = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE) } {
            let w = (packed >> 32) as u32;
            let h = (packed & 0xFFFF_FFFF) as u32;
            if w > 0 && h > 0 {
                self.coded_w = w;
                self.coded_h = h;
                self.visible_w = w;
                self.visible_h = h;
                self.crop_x = 0;
                self.crop_y = 0;
            }
        }
        self.stride = unsafe { mt.GetUINT32(&MF_MT_DEFAULT_STRIDE) }
            .map(|s| s as i32)
            .unwrap_or(self.coded_w as i32);

        // Read display/geometric aperture to strip H.264 16x16 macroblock padding (e.g. 640x368 -> 640x360).
        let mut area = MFVideoArea::default();
        let area_bytes = std::mem::size_of::<MFVideoArea>();
        let got_ap = unsafe {
            let slice = std::slice::from_raw_parts_mut(
                (&mut area as *mut MFVideoArea).cast::<u8>(),
                area_bytes,
            );
            mt.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, slice, None)
                .or_else(|_| mt.GetBlob(&MF_MT_GEOMETRIC_APERTURE, slice, None))
                .is_ok()
        };
        if got_ap && area.Area.cx > 0 && area.Area.cy > 0 {
            self.crop_x = area.OffsetX.value.max(0) as u32;
            self.crop_y = area.OffsetY.value.max(0) as u32;
            self.visible_w = (area.Area.cx as u32).min(self.coded_w);
            self.visible_h = (area.Area.cy as u32).min(self.coded_h);
        }

        if let Ok(info) = unsafe { self.mft.GetOutputStreamInfo(0) } {
            self.provides_samples = (info.dwFlags & (MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32)) != 0;
        }
        Ok(())
    }

    fn extract_frame(&self, sample: &IMFSample) -> Result<DecodedFrame, String> {
        let buf = unsafe { sample.ConvertToContiguousBuffer() }
            .map_err(|e| format!("ConvertToContiguousBuffer: {e}"))?;

        // Fast zero-copy path: GPU DXGI NV12 texture surface.
        if let Ok(dxgi_buf) = buf.cast::<IMFDXGIBuffer>() {
            let mut tex_ptr: *mut std::ffi::c_void = ptr::null_mut();
            if unsafe { dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut tex_ptr) }.is_ok()
                && !tex_ptr.is_null()
            {
                let texture: ID3D11Texture2D = unsafe { ID3D11Texture2D::from_raw(tex_ptr) };
                let subresource = unsafe { dxgi_buf.GetSubresourceIndex() }.unwrap_or(0);
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                unsafe { texture.GetDesc(&mut desc) };
                return Ok(DecodedFrame {
                    width: self.visible_w.min(desc.Width),
                    height: self.visible_h.min(desc.Height),
                    crop_x: self.crop_x,
                    crop_y: self.crop_y,
                    hardware: self.hardware,
                    storage: FrameStorage::GpuNv12 {
                        texture,
                        subresource,
                        tex_w: desc.Width,
                        tex_h: desc.Height,
                    },
                });
            }
        }

        // Software / CPU NV12 path (used on WARP / CI VMs without GPU DXVA).
        let cw = self.coded_w as usize;
        let ch = self.coded_h as usize;
        let mut y_plane = vec![0u8; cw * ch];
        let mut uv_plane = vec![0u8; cw * (ch / 2)];

        if let Ok(buf2d) = buf.cast::<IMF2DBuffer>() {
            let mut scan0: *mut u8 = ptr::null_mut();
            let mut pitch = 0i32;
            unsafe { buf2d.Lock2D(&mut scan0, &mut pitch) }
                .map_err(|e| format!("IMF2DBuffer::Lock2D: {e}"))?;
            let abs_pitch = pitch.unsigned_abs() as usize;
            unsafe {
                for row in 0..ch {
                    let src_row = if pitch >= 0 {
                        scan0.add(row * abs_pitch)
                    } else {
                        scan0.sub(row * abs_pitch)
                    };
                    ptr::copy_nonoverlapping(src_row, y_plane.as_mut_ptr().add(row * cw), cw);
                }
                let uv_base = if pitch >= 0 {
                    scan0.add(ch * abs_pitch)
                } else {
                    scan0.sub(ch * abs_pitch)
                };
                for row in 0..(ch / 2) {
                    let src_row = if pitch >= 0 {
                        uv_base.add(row * abs_pitch)
                    } else {
                        uv_base.sub(row * abs_pitch)
                    };
                    ptr::copy_nonoverlapping(src_row, uv_plane.as_mut_ptr().add(row * cw), cw);
                }
                let _ = buf2d.Unlock2D();
            }
        } else {
            let mut data: *mut u8 = ptr::null_mut();
            let mut cur_len = 0u32;
            unsafe { buf.Lock(&mut data, None, Some(&mut cur_len)) }
                .map_err(|e| format!("IMFMediaBuffer::Lock: {e}"))?;
            let pitch = (self.stride.unsigned_abs() as usize).max(cw);
            let total = cur_len as usize;
            unsafe {
                for row in 0..ch {
                    let off = row * pitch;
                    if off + cw <= total {
                        ptr::copy_nonoverlapping(data.add(off), y_plane.as_mut_ptr().add(row * cw), cw);
                    }
                }
                let uv_start = ch * pitch;
                for row in 0..(ch / 2) {
                    let off = uv_start + row * pitch;
                    if off + cw <= total {
                        ptr::copy_nonoverlapping(
                            data.add(off),
                            uv_plane.as_mut_ptr().add(row * cw),
                            cw,
                        );
                    }
                }
                let _ = buf.Unlock();
            }
        }

        Ok(DecodedFrame {
            width: self.visible_w,
            height: self.visible_h,
            crop_x: self.crop_x,
            crop_y: self.crop_y,
            hardware: false,
            storage: FrameStorage::CpuNv12 {
                y_plane,
                uv_plane,
                coded_w: self.coded_w,
                coded_h: self.coded_h,
            },
        })
    }
}

fn create_input_sample(bytes: &[u8], index: i64) -> Result<IMFSample, String> {
    let sample = unsafe { MFCreateSample() }.map_err(|e| format!("MFCreateSample: {e}"))?;
    let buf = unsafe { MFCreateMemoryBuffer(bytes.len() as u32) }
        .map_err(|e| format!("MFCreateMemoryBuffer: {e}"))?;
    unsafe {
        let mut dst: *mut u8 = ptr::null_mut();
        buf.Lock(&mut dst, None, None)
            .map_err(|e| format!("Lock input buffer: {e}"))?;
        ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
        buf.Unlock().map_err(|e| format!("Unlock input buffer: {e}"))?;
        buf.SetCurrentLength(bytes.len() as u32)
            .map_err(|e| format!("SetCurrentLength: {e}"))?;
        sample
            .AddBuffer(&buf)
            .map_err(|e| format!("AddBuffer: {e}"))?;
        // 60 fps nominal 100-ns timestamps keep MFT monotonic.
        let _ = sample.SetSampleTime(index * 166_667);
        let _ = sample.SetSampleDuration(166_667);
    }
    Ok(sample)
}

/// Computes destination video rectangle in physical client pixels for the swapchain.
pub fn compute_video_rect(
    scale_mode: ScaleMode,
    stream_w: u32,
    stream_h: u32,
    client_rect: RECT,
    backing_scale: f64,
    pointer_px: Option<(f64, f64)>,
) -> Rect2D {
    let bw = (client_rect.right - client_rect.left).max(0) as f64;
    let bh = (client_rect.bottom - client_rect.top).max(0) as f64;
    let dip_bounds = Size2D::new(bw / backing_scale.max(1.0), bh / backing_scale.max(1.0));
    let dip_ptr = pointer_px.map(|(x, y)| Point2D::new(x / backing_scale.max(1.0), y / backing_scale.max(1.0)));
    let r = VideoGeometry::video_rect(
        scale_mode,
        Size2D::new(stream_w as f64, stream_h as f64),
        dip_bounds,
        backing_scale,
        dip_ptr,
    );
    Rect2D {
        x: r.x * backing_scale,
        y: r.y * backing_scale,
        width: r.width * backing_scale,
        height: r.height * backing_scale,
    }
}

/// Computes BT.709 luma PSNR (dB) between rendered BGRA pixels and RGBA/RGB reference pixels.
pub fn luma_psnr_bgra_vs_rgba(w: u32, h: u32, bgra: &[u8], ref_rgba: &[u8]) -> f64 {
    let n = (w as usize) * (h as usize);
    if n == 0 || bgra.len() < n * 4 || ref_rgba.len() < n * 4 {
        return 0.0;
    }
    let mut sum_sq = 0.0f64;
    for i in 0..n {
        let b1 = bgra[i * 4] as f64;
        let g1 = bgra[i * 4 + 1] as f64;
        let r1 = bgra[i * 4 + 2] as f64;
        let y1 = 0.2126 * r1 + 0.7152 * g1 + 0.0722 * b1;

        let r2 = ref_rgba[i * 4] as f64;
        let g2 = ref_rgba[i * 4 + 1] as f64;
        let b2 = ref_rgba[i * 4 + 2] as f64;
        let y2 = 0.2126 * r2 + 0.7152 * g2 + 0.0722 * b2;

        let d = y1 - y2;
        sum_sq += d * d;
    }
    let mse = sum_sq / (n as f64);
    if mse <= 1e-9 {
        99.0
    } else {
        10.0 * (255.0_f64 * 255.0 / mse).log10()
    }
}

/// Builds a synthetic BT.709 limited-range NV12 frame (`w x h`, even dimensions) and verifies
/// the D3D11 HLSL NV12→BGRA shader conversion + readback accuracy independent of Media Foundation.
pub fn synthetic_bt709_nv12_frame(w: u32, h: u32, y_val: u8, u_val: u8, v_val: u8) -> DecodedFrame {
    let cw = (w.max(16) + 1) & !1;
    let ch = (h.max(16) + 1) & !1;
    let y_plane = vec![y_val; (cw * ch) as usize];
    let mut uv_plane = vec![0u8; (cw * (ch / 2)) as usize];
    for pair in uv_plane.chunks_exact_mut(2) {
        pair[0] = u_val;
        pair[1] = v_val;
    }
    DecodedFrame {
        width: cw,
        height: ch,
        crop_x: 0,
        crop_y: 0,
        hardware: false,
        storage: FrameStorage::CpuNv12 {
            y_plane,
            uv_plane,
            coded_w: cw,
            coded_h: ch,
        },
    }
}

/// Helper to probe DXGI + Media Foundation availability for `--doctor`.
pub fn doctor_video_summary() -> (String, bool, String) {
    match D3dContext::new(false) {
        Ok(d3d) => {
            let mf_status = match H264Decoder::new(Some(&d3d), 640, 360) {
                Ok(dec) if dec.hardware => "H.264 NV12 decoder ready (hardware DXVA)".to_string(),
                Ok(_) => "H.264 NV12 decoder ready (software MFT)".to_string(),
                Err(e) if is_mf_class_not_registered(&e) => {
                    "unavailable (REGDB_E_CLASSNOTREG — Server-Media-Foundation not installed)"
                        .to_string()
                }
                Err(e) => format!("unavailable ({e})"),
            };
            (d3d.adapter_name, !d3d.is_warp, mf_status)
        }
        Err(e) => (format!("unavailable ({e})"), false, "unavailable".to_string()),
    }
}
