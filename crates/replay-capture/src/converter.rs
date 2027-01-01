use std::ffi::c_void;

use anyhow::{Context, Result, bail};
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D::{D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP, ID3DBlob};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_CONSTANT_BUFFER, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_BLEND_DESC, D3D11_BLEND_INV_SRC_ALPHA, D3D11_BLEND_ONE, D3D11_BLEND_OP_ADD,
    D3D11_BLEND_SRC_ALPHA, D3D11_BUFFER_DESC, D3D11_COLOR_WRITE_ENABLE_ALL, D3D11_CPU_ACCESS_READ,
    D3D11_CULL_NONE, D3D11_FILL_SOLID, D3D11_FILTER_MIN_MAG_MIP_LINEAR, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_RASTERIZER_DESC, D3D11_RENDER_TARGET_BLEND_DESC,
    D3D11_SAMPLER_DESC, D3D11_SUBRESOURCE_DATA, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE_ADDRESS_CLAMP, D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CAPS,
    D3D11_VIDEO_PROCESSOR_COLOR_SPACE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ALPHA_STREAM, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_RATE_NORMAL, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_OPTIMAL_QUALITY, D3D11_VIEWPORT, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11BlendState, ID3D11Buffer, ID3D11Device,
    ID3D11DeviceContext, ID3D11PixelShader, ID3D11RasterizerState, ID3D11RenderTargetView,
    ID3D11SamplerState, ID3D11ShaderResourceView, ID3D11Texture2D, ID3D11VertexShader,
    ID3D11VideoContext, ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor,
    ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::core::{HSTRING, Interface, PCSTR};

use replay_core::{ColorRangeMode, OutputResolution, ScaleMode};

use crate::capture::CursorOverlay;

/// Thread-safe wrapper for sending a GPU-resident VRAM `ID3D11Texture2D` from the capture/convert
/// thread to the dedicated hardware encoder thread over a bounded channel.
pub struct SendTexture2D(pub ID3D11Texture2D);

// SAFETY: Both threads initialize COM in MTA (`RO_INIT_MULTITHREADED` / `COINIT_MULTITHREADED`),
// `ID3D11Device` has `SetMultithreadProtected(true)`, and `GpuConverter` uses a 6-slot NV12 ring
// pool with a bounded(2) channel so textures are read-only while in flight to the encoder.
unsafe impl Send for SendTexture2D {}

/// Number of NV12 textures in the GPU ring pool so async hardware encoders (especially NVIDIA
/// NVENC at 120 FPS) never receive an `ID3D11Texture2D` that is still mapped/in-flight inside the
/// encoder or queued in the bounded(4) channel, including during static-screen `CopyResource` reuses.
const NV12_POOL_SIZE: usize = 12;

struct Nv12Slot {
    texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CursorCompositorMode {
    VideoProcessorStream1,
    D3d11ShaderQuad,
    Disabled,
}

impl CursorCompositorMode {
    fn as_str(self) -> &'static str {
        match self {
            Self::VideoProcessorStream1 => "vp-stream1",
            Self::D3d11ShaderQuad => "d3d11-shader",
            Self::Disabled => "none",
        }
    }
}

/// Lightweight zero-CPU-readback D3D11 HLSL alpha-blend cursor renderer used as a guaranteed
/// fallback whenever `ID3D11VideoProcessor` Stream 1 does not support or silently ignores
/// per-pixel alpha cursor compositing on a given GPU driver.
struct GpuCursorShaderBlitter {
    vs: ID3D11VertexShader,
    ps: ID3D11PixelShader,
    blend_state: ID3D11BlendState,
    raster_state: ID3D11RasterizerState,
    sampler: ID3D11SamplerState,
    cbuf: ID3D11Buffer,
    composite_tex: Option<ID3D11Texture2D>,
    composite_rtv: Option<ID3D11RenderTargetView>,
    comp_w: u32,
    comp_h: u32,
    comp_fmt: DXGI_FORMAT,
    cached_cursor_srv: Option<(usize, u32, u32, ID3D11ShaderResourceView)>,
}

const CURSOR_HLSL_SRC: &str = r#"
cbuffer CursorParams : register(b0) { float4 uv_rect; };
struct VSOut { float4 pos : SV_Position; float2 uv : TEXCOORD0; };
VSOut vs_main(uint id : SV_VertexID) {
    float2 p = float2((id & 1) ? 1.0 : -1.0, (id & 2) ? -1.0 : 1.0);
    float2 uv = float2((id & 1) ? uv_rect.z : uv_rect.x, (id & 2) ? uv_rect.w : uv_rect.y);
    VSOut o;
    o.pos = float4(p, 0.0, 1.0);
    o.uv = uv;
    return o;
}
Texture2D cursor_tex : register(t0);
SamplerState samp : register(s0);
float4 ps_main(VSOut i) : SV_Target {
    return cursor_tex.Sample(samp, i.uv);
}
"#;

type FnD3dCompile = unsafe extern "system" fn(
    *const c_void,
    usize,
    *const i8,
    *const c_void,
    *const c_void,
    *const i8,
    *const i8,
    u32,
    u32,
    *mut Option<ID3DBlob>,
    *mut Option<ID3DBlob>,
) -> windows::core::HRESULT;

fn compile_hlsl_d3dcompiler47(source: &str, entry: &[u8], target: &[u8]) -> Result<Vec<u8>> {
    let dll_name = HSTRING::from("d3dcompiler_47.dll");
    let module = unsafe {
        GetModuleHandleW(&dll_name)
            .ok()
            .filter(|m| !m.is_invalid())
            .or_else(|| LoadLibraryW(&dll_name).ok())
            .context("Failed to load system d3dcompiler_47.dll")?
    };
    let proc_ptr = unsafe {
        GetProcAddress(module, PCSTR(b"D3DCompile\0".as_ptr()))
            .context("Missing D3DCompile in d3dcompiler_47.dll")?
    };
    let d3d_compile: FnD3dCompile = unsafe { std::mem::transmute(proc_ptr) };

    let mut code_blob: Option<ID3DBlob> = None;
    let mut err_blob: Option<ID3DBlob> = None;
    let hr = unsafe {
        d3d_compile(
            source.as_ptr() as *const c_void,
            source.len(),
            std::ptr::null(),
            std::ptr::null(),
            std::ptr::null(),
            entry.as_ptr() as *const i8,
            target.as_ptr() as *const i8,
            0,
            0,
            &mut code_blob,
            &mut err_blob,
        )
    };
    if hr.is_err() {
        bail!("D3DCompile failed with HRESULT 0x{:08X}", hr.0 as u32);
    }
    let blob = code_blob.context("D3DCompile returned null bytecode blob")?;
    let ptr = unsafe { blob.GetBufferPointer() } as *const u8;
    let len = unsafe { blob.GetBufferSize() };
    if ptr.is_null() || len == 0 {
        bail!("D3DCompile produced empty bytecode");
    }
    Ok(unsafe { std::slice::from_raw_parts(ptr, len) }.to_vec())
}

impl GpuCursorShaderBlitter {
    fn new(device: &ID3D11Device) -> Result<Self> {
        let vs_bytes = compile_hlsl_d3dcompiler47(CURSOR_HLSL_SRC, b"vs_main\0", b"vs_5_0\0")?;
        let ps_bytes = compile_hlsl_d3dcompiler47(CURSOR_HLSL_SRC, b"ps_main\0", b"ps_5_0\0")?;

        let mut vs: Option<ID3D11VertexShader> = None;
        let mut ps: Option<ID3D11PixelShader> = None;
        unsafe {
            device
                .CreateVertexShader(&vs_bytes, None, Some(&mut vs))
                .context("CreateVertexShader(cursor) failed")?;
            device
                .CreatePixelShader(&ps_bytes, None, Some(&mut ps))
                .context("CreatePixelShader(cursor) failed")?;
        }
        let vs = vs.context("CreateVertexShader returned null")?;
        let ps = ps.context("CreatePixelShader returned null")?;

        let mut blend_desc = D3D11_BLEND_DESC::default();
        blend_desc.RenderTarget[0] = D3D11_RENDER_TARGET_BLEND_DESC {
            BlendEnable: true.into(),
            SrcBlend: D3D11_BLEND_SRC_ALPHA,
            DestBlend: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOp: D3D11_BLEND_OP_ADD,
            SrcBlendAlpha: D3D11_BLEND_ONE,
            DestBlendAlpha: D3D11_BLEND_INV_SRC_ALPHA,
            BlendOpAlpha: D3D11_BLEND_OP_ADD,
            RenderTargetWriteMask: D3D11_COLOR_WRITE_ENABLE_ALL.0 as u8,
        };
        let mut blend_state: Option<ID3D11BlendState> = None;
        unsafe {
            device
                .CreateBlendState(&blend_desc, Some(&mut blend_state))
                .context("CreateBlendState(cursor) failed")?;
        }
        let blend_state = blend_state.context("CreateBlendState returned null")?;

        let raster_desc = D3D11_RASTERIZER_DESC {
            FillMode: D3D11_FILL_SOLID,
            CullMode: D3D11_CULL_NONE,
            DepthClipEnable: false.into(),
            ..Default::default()
        };
        let mut raster_state: Option<ID3D11RasterizerState> = None;
        unsafe {
            device
                .CreateRasterizerState(&raster_desc, Some(&mut raster_state))
                .context("CreateRasterizerState(cursor) failed")?;
        }
        let raster_state = raster_state.context("CreateRasterizerState returned null")?;

        let samp_desc = D3D11_SAMPLER_DESC {
            Filter: D3D11_FILTER_MIN_MAG_MIP_LINEAR,
            AddressU: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressV: D3D11_TEXTURE_ADDRESS_CLAMP,
            AddressW: D3D11_TEXTURE_ADDRESS_CLAMP,
            MaxLOD: f32::MAX,
            ..Default::default()
        };
        let mut sampler: Option<ID3D11SamplerState> = None;
        unsafe {
            device
                .CreateSamplerState(&samp_desc, Some(&mut sampler))
                .context("CreateSamplerState(cursor) failed")?;
        }
        let sampler = sampler.context("CreateSamplerState returned null")?;

        let init_uv = [0.0f32, 0.0, 1.0, 1.0];
        let cbuf_desc = D3D11_BUFFER_DESC {
            ByteWidth: 16,
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_CONSTANT_BUFFER.0 as u32,
            ..Default::default()
        };
        let init_data = D3D11_SUBRESOURCE_DATA {
            pSysMem: init_uv.as_ptr() as *const c_void,
            ..Default::default()
        };
        let mut cbuf: Option<ID3D11Buffer> = None;
        unsafe {
            device
                .CreateBuffer(&cbuf_desc, Some(&init_data), Some(&mut cbuf))
                .context("CreateBuffer(cursor cbuf) failed")?;
        }
        let cbuf = cbuf.context("CreateBuffer returned null")?;

        Ok(Self {
            vs,
            ps,
            blend_state,
            raster_state,
            sampler,
            cbuf,
            composite_tex: None,
            composite_rtv: None,
            comp_w: 0,
            comp_h: 0,
            comp_fmt: DXGI_FORMAT_B8G8R8A8_UNORM,
            cached_cursor_srv: None,
        })
    }

    fn invalidate_cache(&mut self) {
        self.cached_cursor_srv = None;
    }

    /// Copies `src_desktop` into an internal VRAM `BGRA8` render target and alpha-blends `cursor`
    /// onto it in source coordinates (`src_w x src_h`) with zero CPU readback.
    /// Returns `Ok(None)` without running `CopyResource` or the cursor shader when the cursor is
    /// empty or completely outside the capture region.
    fn composite_on_desktop(
        &mut self,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_desktop: &ID3D11Texture2D,
        src_w: u32,
        src_h: u32,
        src_fmt: DXGI_FORMAT,
        cursor: CursorOverlay<'_>,
    ) -> Result<Option<ID3D11Texture2D>> {
        if cursor.width == 0 || cursor.height == 0 {
            return Ok(None);
        }
        let full_src = RECT {
            left: 0,
            top: 0,
            right: src_w as i32,
            bottom: src_h as i32,
        };
        let Some((c_src, c_dst)) = compute_cursor_blt_rects(
            cursor.x,
            cursor.y,
            cursor.width,
            cursor.height,
            cursor.src_width.max(src_w),
            cursor.src_height.max(src_h),
            full_src,
            src_w,
            src_h,
        ) else {
            return Ok(None);
        };

        if self.composite_tex.is_none()
            || self.comp_w != src_w
            || self.comp_h != src_h
            || self.comp_fmt != src_fmt
        {
            // Release old composite surface first to avoid peak double-VRAM on 1440p <-> 960p flips.
            self.composite_rtv = None;
            self.composite_tex = None;
            self.comp_w = 0;
            self.comp_h = 0;
            let desc = D3D11_TEXTURE2D_DESC {
                Width: src_w,
                Height: src_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: src_fmt,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                ..Default::default()
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            let mut rtv: Option<ID3D11RenderTargetView> = None;
            unsafe {
                device
                    .CreateTexture2D(&desc, None, Some(&mut tex))
                    .context("CreateTexture2D(cursor composite) failed")?;
                let t = tex.as_ref().context("cursor composite tex null")?;
                device
                    .CreateRenderTargetView(t, None, Some(&mut rtv))
                    .context("CreateRenderTargetView(cursor composite) failed")?;
            }
            self.composite_tex = tex;
            self.composite_rtv = rtv;
            self.comp_w = src_w;
            self.comp_h = src_h;
            self.comp_fmt = src_fmt;
        }

        let Some(ref comp_tex) = self.composite_tex else {
            bail!("Missing cursor composite texture");
        };
        let Some(ref comp_rtv) = self.composite_rtv else {
            bail!("Missing cursor composite RTV");
        };

        let c_ptr = cursor.texture.as_raw() as usize;
        if self
            .cached_cursor_srv
            .as_ref()
            .is_none_or(|(p, cw, ch, _)| *p != c_ptr || *cw != cursor.width || *ch != cursor.height)
        {
            let mut srv: Option<ID3D11ShaderResourceView> = None;
            unsafe {
                device
                    .CreateShaderResourceView(cursor.texture, None, Some(&mut srv))
                    .context("CreateShaderResourceView(cursor) failed")?;
            }
            let srv = srv.context("CreateShaderResourceView returned null")?;
            self.cached_cursor_srv = Some((c_ptr, cursor.width, cursor.height, srv));
        }
        let Some((_, _, _, ref cursor_srv)) = self.cached_cursor_srv else {
            bail!("Missing cached cursor SRV");
        };

        let mut cdesc = D3D11_TEXTURE2D_DESC::default();
        unsafe { cursor.texture.GetDesc(&mut cdesc) };
        let tw = cdesc.Width.max(1) as f32;
        let th = cdesc.Height.max(1) as f32;
        let uv_rect = [
            c_src.left as f32 / tw,
            c_src.top as f32 / th,
            c_src.right as f32 / tw,
            c_src.bottom as f32 / th,
        ];

        let vp = D3D11_VIEWPORT {
            TopLeftX: c_dst.left as f32,
            TopLeftY: c_dst.top as f32,
            Width: (c_dst.right - c_dst.left) as f32,
            Height: (c_dst.bottom - c_dst.top) as f32,
            MinDepth: 0.0,
            MaxDepth: 1.0,
        };

        unsafe {
            context.CopyResource(comp_tex, src_desktop);
            context.UpdateSubresource(
                &self.cbuf,
                0,
                None,
                uv_rect.as_ptr() as *const c_void,
                0,
                0,
            );
            let rtvs = [Some(comp_rtv.clone())];
            context.OMSetRenderTargets(Some(&rtvs), None);
            context.OMSetBlendState(&self.blend_state, Some(&[0.0; 4]), 0xFFFF_FFFF);
            context.RSSetState(&self.raster_state);
            context.RSSetViewports(Some(&[vp]));
            context.IASetInputLayout(None);
            context.IASetPrimitiveTopology(D3D_PRIMITIVE_TOPOLOGY_TRIANGLESTRIP);
            context.VSSetShader(&self.vs, None);
            context.VSSetConstantBuffers(0, Some(&[Some(self.cbuf.clone())]));
            context.PSSetShader(&self.ps, None);
            context.PSSetShaderResources(0, Some(&[Some(cursor_srv.clone())]));
            context.PSSetSamplers(0, Some(&[Some(self.sampler.clone())]));
            context.Draw(4, 0);
            // Explicitly unbind RTV & SRV without calling ClearState() so shared NVENC state stays intact.
            let empty_rtv: [Option<ID3D11RenderTargetView>; 1] = [None];
            let empty_srv: [Option<ID3D11ShaderResourceView>; 1] = [None];
            context.OMSetRenderTargets(Some(&empty_rtv), None);
            context.PSSetShaderResources(0, Some(&empty_srv));
        }

        Ok(Some(comp_tex.clone()))
    }
}

/// Zero-copy GPU scaler & color-space converter (`BGRA8` -> `NV12`) backed by `ID3D11VideoProcessor`.
/// Supports dynamic input resolution changes (e.g. 2560x1440 desktop <-> 1280x960 4:3 CS2 fullscreen)
/// while keeping the output NV12 resolution fixed so the encoder and RingBuffer never reset!
pub struct GpuConverter {
    device: ID3D11Device,
    d3d_context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    nv12_pool: Vec<Nv12Slot>,
    pool_index: usize,
    last_nv12: Option<ID3D11Texture2D>,
    frame_counter: u32,
    /// Cached input view keyed by `(raw_com_ptr, width, height, dxgi_format)` to guard against
    /// allocator pointer reuse and dynamic BGRA8 <-> RGBA8 fullscreen format switches.
    cached_input: Option<(usize, u32, u32, i32, ID3D11VideoProcessorInputView)>,
    /// Cached Stream 1 input view for the DXGI hardware cursor VRAM texture.
    cached_cursor_input: Option<(usize, u32, u32, ID3D11VideoProcessorInputView)>,
    cursor_mode: CursorCompositorMode,
    cursor_blitter: Option<GpuCursorShaderBlitter>,
    logged_first_cursor_draw: bool,
    stream_dest_rect: RECT,
    input_width: u32,
    input_height: u32,
    input_format: DXGI_FORMAT,
    output_width: u32,
    output_height: u32,
    fps: u32,
    color_range: ColorRangeMode,
    scale_mode: ScaleMode,
}

impl GpuConverter {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        device: ID3D11Device,
        d3d_context: ID3D11DeviceContext,
        input_width: u32,
        input_height: u32,
        output_width: u32,
        output_height: u32,
        fps: u32,
        color_range: ColorRangeMode,
        scale_mode: ScaleMode,
    ) -> Result<Self> {
        let (out_w, out_h) = OutputResolution::clamp_even(output_width, output_height);
        let in_w = input_width.max(2);
        let in_h = input_height.max(2);

        let video_device: ID3D11VideoDevice = device
            .cast()
            .context("Failed to query ID3D11VideoDevice from ID3D11Device")?;
        let video_context: ID3D11VideoContext = d3d_context
            .cast()
            .context("Failed to query ID3D11VideoContext from ID3D11DeviceContext")?;

        let (enumerator, processor, vp_caps_cursor, stream_dest_rect) = Self::create_processor(
            &video_device,
            &video_context,
            in_w,
            in_h,
            out_w,
            out_h,
            fps,
            color_range,
            scale_mode,
        )?;

        // Verify on the real GPU via a 1-time tiny 16x16 self-test whether VideoProcessorBlt
        // Stream 1 actually honors per-pixel alpha on B8G8R8A8_UNORM. If the driver silently
        // ignores Stream 1 or breaks alpha, switch automatically to our D3D11 HLSL alpha-blend
        // quad fallback so cursor compositing is 100% reliable on every GPU!
        let vp_stream1_verified = vp_caps_cursor
            && Self::probe_vp_stream1_alpha_blending(
                &device,
                &d3d_context,
                &video_device,
                &video_context,
            );

        let (cursor_mode, cursor_blitter) = if vp_stream1_verified {
            (CursorCompositorMode::VideoProcessorStream1, None)
        } else {
            match GpuCursorShaderBlitter::new(&device) {
                Ok(blitter) => (CursorCompositorMode::D3d11ShaderQuad, Some(blitter)),
                Err(err) => {
                    warn!(
                        error = %err,
                        "Failed to initialize D3D11 HLSL cursor blitter fallback; cursor compositing disabled"
                    );
                    (CursorCompositorMode::Disabled, None)
                }
            }
        };

        // Pre-allocate ring pool of VRAM-only NV12 textures and their output views.
        let mut nv12_pool = Vec::with_capacity(NV12_POOL_SIZE);
        for _ in 0..NV12_POOL_SIZE {
            let texture = Self::create_nv12_texture(&device, out_w, out_h)?;
            let output_view = Self::create_output_view(&video_device, &enumerator, &texture)?;
            nv12_pool.push(Nv12Slot {
                texture,
                output_view,
            });
        }

        info!(
            input_width = in_w,
            input_height = in_h,
            output_width = out_w,
            output_height = out_h,
            pixel_1to1 = (in_w == out_w && in_h == out_h),
            color_range = ?color_range,
            scale_mode = ?scale_mode,
            pool_size = NV12_POOL_SIZE,
            vp_stream1_caps = vp_caps_cursor,
            vp_stream1_verified,
            cursor_mode = cursor_mode.as_str(),
            "D3D11 VideoProcessor BGRA -> NV12 converter initialized (zero-copy VRAM)"
        );

        Ok(Self {
            device,
            d3d_context,
            video_device,
            video_context,
            enumerator,
            processor,
            nv12_pool,
            pool_index: 0,
            last_nv12: None,
            frame_counter: 0,
            cached_input: None,
            cached_cursor_input: None,
            cursor_mode,
            cursor_blitter,
            logged_first_cursor_draw: false,
            stream_dest_rect,
            input_width: in_w,
            input_height: in_h,
            input_format: DXGI_FORMAT_B8G8R8A8_UNORM,
            output_width: out_w,
            output_height: out_h,
            fps,
            color_range,
            scale_mode,
        })
    }

    pub fn output_width(&self) -> u32 {
        self.output_width
    }

    pub fn output_height(&self) -> u32 {
        self.output_height
    }

    pub fn cursor_compositor_mode(&self) -> &'static str {
        self.cursor_mode.as_str()
    }

    /// Returns a cloned COM handle to the most recently converted NV12 VRAM texture (read-only).
    pub fn last_nv12(&self) -> Option<ID3D11Texture2D> {
        self.last_nv12.clone()
    }

    /// Reuses the last converted NV12 frame on static ticks (`Timeout` / `CursorOnly`) by copying
    /// it in VRAM (`CopyResource`) into the next free ring-pool `ID3D11Texture2D` slot.
    /// Avoids redundant `VideoProcessorBlt` color conversion while guaranteeing NVIDIA NVENC MFT
    /// NEVER receives the exact same `ID3D11Texture2D` pointer that is still mapped in flight.
    pub fn reuse_last_nv12(&mut self) -> Result<Option<ID3D11Texture2D>> {
        let Some(src_tex) = self.last_nv12.clone() else {
            return Ok(None);
        };
        if let Err(removed_err) = unsafe { self.device.GetDeviceRemovedReason() } {
            error!(
                error = %removed_err,
                "D3D11 device reported DEVICE_REMOVED/RESET before NV12 reuse CopyResource; skipping frame safely"
            );
            return Err(removed_err).context("D3D11 device removed before NV12 reuse CopyResource");
        }

        let pool_len = self.nv12_pool.len();
        if pool_len < 2 {
            return Ok(Some(src_tex));
        }

        // Guarantee destination slot is strictly distinct from `src_tex` (never self-copy).
        if self.nv12_pool[self.pool_index].texture.as_raw() == src_tex.as_raw() {
            self.pool_index = (self.pool_index + 1) % pool_len;
        }
        let dst_tex = self.nv12_pool[self.pool_index].texture.clone();
        self.pool_index = (self.pool_index + 1) % pool_len;

        // Single Flush() per frame (capture.rs does NOT flush on normal frames): ensures the
        // VRAM CopyResource is submitted to WDDM before the separate `replay-encoder` thread
        // maps `dst_tex` into NVENC/AMF via IMFDXGIDeviceManager.
        unsafe {
            self.d3d_context.CopyResource(&dst_tex, &src_tex);
            self.d3d_context.Flush();
        }
        self.last_nv12 = Some(dst_tex.clone());
        Ok(Some(dst_tex))
    }

    /// Drops the cached `ID3D11VideoProcessorInputView`s cleanly (e.g. right after an automatic
    /// capture backend switch from DXGI to WGC) so no view keeps referencing an old surface.
    pub fn invalidate_input_cache(&mut self) {
        self.cached_input = None;
        self.cached_cursor_input = None;
        if let Some(ref mut blitter) = self.cursor_blitter {
            blitter.invalidate_cache();
        }
    }

    /// Converts & scales an input GPU texture of ANY resolution into our fixed-resolution `NV12`
    /// VRAM texture, optionally alpha-compositing a DXGI hardware cursor on Stream 1 in VRAM.
    /// Automatically rebuilds the video processor & views when the game/desktop changes
    /// resolution (e.g. 2560x1440 <-> 1280x960 4:3) while leaving the output NV12 size untouched.
    pub fn convert(
        &mut self,
        input_bgra: &ID3D11Texture2D,
        cursor: Option<CursorOverlay<'_>>,
    ) -> Result<ID3D11Texture2D> {
        if let Err(removed_err) = unsafe { self.device.GetDeviceRemovedReason() } {
            error!(
                error = %removed_err,
                "D3D11 device reported DEVICE_REMOVED/RESET before VideoProcessorBlt; skipping frame safely"
            );
            return Err(removed_err).context("D3D11 device removed before VideoProcessorBlt");
        }

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { input_bgra.GetDesc(&mut desc) };
        if desc.Width < 2 || desc.Height < 2 {
            bail!(
                "Skipping invalid captured frame dimensions ({}x{}) before VideoProcessorBlt",
                desc.Width,
                desc.Height
            );
        }
        let src_w = desc.Width;
        let src_h = desc.Height;

        // If the input texture dimensions OR pixel format changed (e.g., CS2 launched in 4:3
        // 1024x768 / 1280x960 fullscreen switching BGRA8 format=87 -> RGBA8 format=28), rebuild
        // the VideoProcessor + input/output views cleanly while keeping the output NV12 textures
        // and resolution completely unchanged!
        if src_w != self.input_width || src_h != self.input_height || desc.Format != self.input_format
        {
            info!(
                reason = "converter_input_change",
                src_res = format_args!(
                    "{}x{} -> {}x{}",
                    self.input_width, self.input_height, src_w, src_h
                ),
                old_format = self.input_format.0,
                new_format = desc.Format.0,
                fixed_out_w = self.output_width,
                fixed_out_h = self.output_height,
                hresult = "0x00000000",
                "Reinitializing capture/encoder: reason=converter_input_change, src_res={}x{} -> {}x{}, hresult=0x00000000",
                self.input_width,
                self.input_height,
                src_w,
                src_h
            );
            self.reconfigure_for_input_size(src_w, src_h, desc.Format)?;
        }

        // When using the D3D11 HLSL alpha-blend fallback, composite the cursor onto a VRAM copy
        // of `input_bgra` BEFORE Stream 0 VideoProcessorBlt (so Stretch/Fit scaling scales the
        // cursor identically with the game image).
        let mut shader_composited_tex: Option<ID3D11Texture2D> = None;
        if self.cursor_mode == CursorCompositorMode::D3d11ShaderQuad {
            if let (Some(c), Some(blitter)) = (cursor, self.cursor_blitter.as_mut()) {
                match blitter.composite_on_desktop(
                    &self.device,
                    &self.d3d_context,
                    input_bgra,
                    src_w,
                    src_h,
                    desc.Format,
                    c,
                ) {
                    Ok(Some(tex)) => {
                        shader_composited_tex = Some(tex);
                        if !self.logged_first_cursor_draw {
                            self.logged_first_cursor_draw = true;
                            info!(
                                cursor_mode = "d3d11-shader",
                                x = c.x,
                                y = c.y,
                                w = c.width,
                                h = c.height,
                                src_w,
                                src_h,
                                "First cursor frame composited via D3D11 HLSL alpha-blend quad"
                            );
                        }
                    }
                    Ok(None) => {}
                    Err(err) => {
                        warn!(
                            error = %err,
                            "D3D11 HLSL cursor composite failed transiently; falling back to desktop texture"
                        );
                    }
                }
            }
        }
        let effective_input: &ID3D11Texture2D = shader_composited_tex.as_ref().unwrap_or(input_bgra);

        let input_ptr = effective_input.as_raw() as usize;
        let fmt_id = desc.Format.0;
        let need_new_view = match &self.cached_input {
            Some((ptr, w, h, fmt, _)) => {
                *ptr != input_ptr || *w != src_w || *h != src_h || *fmt != fmt_id
            }
            None => true,
        };

        if need_new_view {
            let input_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
            unsafe {
                self.video_device
                    .CreateVideoProcessorInputView(
                        effective_input,
                        &self.enumerator,
                        &input_view_desc,
                        Some(&mut input_view),
                    )
                    .with_context(|| {
                        format!(
                            "CreateVideoProcessorInputView failed for {}x{} format={fmt_id}",
                            src_w, src_h
                        )
                    })?;
            }
            let input_view = input_view.context("CreateVideoProcessorInputView returned null")?;
            self.cached_input = Some((input_ptr, src_w, src_h, fmt_id, input_view));
            debug!(src_w, src_h, format = fmt_id, "Created cached ID3D11VideoProcessorInputView");
        }

        // Prepare optional Stream 1 DXGI hardware cursor input view and scaled source/dest rects
        // when `VideoProcessorBlt` Stream 1 passed the hardware alpha self-test.
        let cursor_rects = if self.cursor_mode == CursorCompositorMode::VideoProcessorStream1 {
            cursor.and_then(|c| {
                compute_cursor_blt_rects(
                    c.x,
                    c.y,
                    c.width,
                    c.height,
                    c.src_width.max(src_w),
                    c.src_height.max(src_h),
                    self.stream_dest_rect,
                    self.output_width,
                    self.output_height,
                )
                .map(|rects| (c, rects))
            })
        } else {
            None
        };

        let mut cursor_view_opt: Option<ID3D11VideoProcessorInputView> = None;
        if let Some((c, (c_src_rect, c_dst_rect))) = cursor_rects {
            let c_ptr = c.texture.as_raw() as usize;
            let need_new_cview = match &self.cached_cursor_input {
                Some((ptr, w, h, _)) => *ptr != c_ptr || *w != c.width || *h != c.height,
                None => true,
            };
            if need_new_cview {
                let cview_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                    FourCC: 0,
                    ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPIV {
                            MipSlice: 0,
                            ArraySlice: 0,
                        },
                    },
                };
                let mut cv: Option<ID3D11VideoProcessorInputView> = None;
                if unsafe {
                    self.video_device.CreateVideoProcessorInputView(
                        c.texture,
                        &self.enumerator,
                        &cview_desc,
                        Some(&mut cv),
                    )
                }
                .is_ok()
                {
                    if let Some(created) = cv {
                        self.cached_cursor_input = Some((c_ptr, c.width, c.height, created));
                    }
                }
            }
            if let Some((_, _, _, ref cv)) = self.cached_cursor_input {
                Self::configure_cursor_stream1(
                    &self.video_context,
                    &self.processor,
                    &c_src_rect,
                    &c_dst_rect,
                );
                cursor_view_opt = Some(cv.clone());
                if !self.logged_first_cursor_draw {
                    self.logged_first_cursor_draw = true;
                    info!(
                        cursor_mode = "vp-stream1",
                        x = c.x,
                        y = c.y,
                        w = c.width,
                        h = c.height,
                        dst_l = c_dst_rect.left,
                        dst_t = c_dst_rect.top,
                        dst_r = c_dst_rect.right,
                        dst_b = c_dst_rect.bottom,
                        "First cursor frame composited via VideoProcessorBlt Stream 1"
                    );
                }
            }
        }

        let Some((_, _, _, _, ref input_view)) = self.cached_input else {
            bail!("Missing cached ID3D11VideoProcessorInputView");
        };
        let slot = &self.nv12_pool[self.pool_index];

        let mut streams = [
            D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(input_view.clone())),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            },
            D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: cursor_view_opt.is_some().into(),
                OutputIndex: 0,
                InputFrameOrField: 0,
                PastFrames: 0,
                FutureFrames: 0,
                ppPastSurfaces: std::ptr::null_mut(),
                pInputSurface: std::mem::ManuallyDrop::new(cursor_view_opt),
                ppFutureSurfaces: std::ptr::null_mut(),
                ppPastSurfacesRight: std::ptr::null_mut(),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ppFutureSurfacesRight: std::ptr::null_mut(),
            },
        ];

        let use_two_streams = streams[1].Enable.as_bool();
        let mut blt_res = unsafe {
            let slice = if use_two_streams {
                &streams[..2]
            } else {
                &streams[..1]
            };
            self.video_context.VideoProcessorBlt(
                &self.processor,
                &slot.output_view,
                self.frame_counter,
                slice,
            )
        };

        // If a driver ever rejects 2-stream cursor compositing, fall back immediately to our D3D11
        // HLSL alpha-blend quad blitter so cursor capture keeps working cleanly without failing video!
        if blt_res.is_err() && use_two_streams {
            warn!(
                error = ?blt_res.as_ref().err(),
                "D3D11 VideoProcessor 2-stream cursor compositing rejected by driver; switching to D3D11 HLSL alpha-blend fallback"
            );
            self.cached_cursor_input = None;
            if self.cursor_blitter.is_none() {
                self.cursor_blitter = GpuCursorShaderBlitter::new(&self.device).ok();
            }
            self.cursor_mode = if self.cursor_blitter.is_some() {
                CursorCompositorMode::D3d11ShaderQuad
            } else {
                CursorCompositorMode::Disabled
            };
            blt_res = unsafe {
                self.video_context.VideoProcessorBlt(
                    &self.processor,
                    &slot.output_view,
                    self.frame_counter,
                    &streams[..1],
                )
            };
        }

        for s in &mut streams {
            unsafe {
                std::mem::ManuallyDrop::drop(&mut s.pInputSurface);
                std::mem::ManuallyDrop::drop(&mut s.pInputSurfaceRight);
            }
        }

        blt_res.context("ID3D11VideoContext::VideoProcessorBlt failed")?;

        // Single Flush() per frame (capture.rs does NOT flush on normal frames): ensures
        // VideoProcessorBlt completes in the D3D11 command queue before `replay-encoder` submits
        // this NV12 texture to NVENC/AMF MFT on a separate thread.
        unsafe {
            self.d3d_context.Flush();
        }

        let output_tex = slot.texture.clone();
        self.last_nv12 = Some(output_tex.clone());
        self.pool_index = (self.pool_index + 1) % self.nv12_pool.len();
        self.frame_counter = self.frame_counter.wrapping_add(1);

        let _ = &self.device;
        Ok(output_tex)
    }

    fn reconfigure_for_input_size(
        &mut self,
        new_in_w: u32,
        new_in_h: u32,
        new_in_format: DXGI_FORMAT,
    ) -> Result<()> {
        if new_in_w < 2 || new_in_h < 2 {
            bail!("Invalid input dimensions for VideoProcessor reconfigure: {new_in_w}x{new_in_h}");
        }
        if let Err(removed_err) = unsafe { self.device.GetDeviceRemovedReason() } {
            error!(
                error = %removed_err,
                "D3D11 device removed during VideoProcessor reconfigure"
            );
            return Err(removed_err).context("D3D11 device removed during VideoProcessor reconfigure");
        }

        // Flush pending VideoProcessor commands WITHOUT calling ClearState() on the shared
        // D3D11 immediate context: `replay-encoder` (NVIDIA NVENC MFT / nvwgf2umx.dll) shares
        // this exact ID3D11DeviceContext concurrently, and ClearState() wipes its pipeline state
        // mid-frame during CS2 1920x1080 <-> 1280x960 Alt-Tab transitions!
        unsafe {
            self.d3d_context.Flush();
        }

        // Drop cached input views and stale NV12 handle before replacing enumerator/processor.
        self.cached_input = None;
        self.cached_cursor_input = None;
        self.last_nv12 = None;

        let (new_enum, new_proc, supports_cursor_stream, stream_dest_rect) =
            Self::create_processor(
                &self.video_device,
                &self.video_context,
                new_in_w,
                new_in_h,
                self.output_width,
                self.output_height,
                self.fps,
                self.color_range,
                self.scale_mode,
            )?;

        // Verify GPU VideoProcessor explicitly advertises input support for `new_in_format`
        // (e.g. DXGI_FORMAT_R8G8B8A8_UNORM format=28 on fullscreen 4:3 games).
        let fmt_flags = unsafe { new_enum.CheckVideoProcessorFormat(new_in_format).unwrap_or(0) };
        if (fmt_flags & D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT.0 as u32) == 0 {
            warn!(
                format = new_in_format.0,
                flags = fmt_flags,
                "GPU VideoProcessor did not advertise D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT for incoming format; attempting input view creation anyway"
            );
        }

        // Recreate output views against the new enumerator (reusing existing NV12 VRAM textures!).
        for slot in &mut self.nv12_pool {
            slot.output_view =
                Self::create_output_view(&self.video_device, &new_enum, &slot.texture)?;
        }

        self.enumerator = new_enum;
        self.processor = new_proc;
        if !supports_cursor_stream && self.cursor_mode == CursorCompositorMode::VideoProcessorStream1 {
            if self.cursor_blitter.is_none() {
                self.cursor_blitter = GpuCursorShaderBlitter::new(&self.device).ok();
            }
            self.cursor_mode = if self.cursor_blitter.is_some() {
                CursorCompositorMode::D3d11ShaderQuad
            } else {
                CursorCompositorMode::Disabled
            };
        }
        self.stream_dest_rect = stream_dest_rect;
        self.input_width = new_in_w;
        self.input_height = new_in_h;
        self.input_format = new_in_format;
        Ok(())
    }

    fn configure_cursor_stream1(
        video_context: &ID3D11VideoContext,
        processor: &ID3D11VideoProcessor,
        src_rect: &RECT,
        dst_rect: &RECT,
    ) {
        unsafe {
            video_context.VideoProcessorSetStreamFrameFormat(
                processor,
                1,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            video_context.VideoProcessorSetStreamOutputRate(
                processor,
                1,
                D3D11_VIDEO_PROCESSOR_OUTPUT_RATE_NORMAL,
                false,
                None,
            );
            video_context.VideoProcessorSetStreamAutoProcessingMode(processor, 1, false);
            video_context.VideoProcessorSetStreamSourceRect(processor, 1, true, Some(src_rect));
            video_context.VideoProcessorSetStreamDestRect(processor, 1, true, Some(dst_rect));
            video_context.VideoProcessorSetStreamAlpha(processor, 1, true, 1.0);
            if let Ok(vctx1) = video_context.cast::<ID3D11VideoContext1>() {
                vctx1.VideoProcessorSetStreamColorSpace1(
                    processor,
                    1,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
            } else {
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (2 << 4),
                };
                video_context.VideoProcessorSetStreamColorSpace(processor, 1, &in_cs);
            }
        }
    }

    /// 1-time 128x128 GPU self-test verifying that `VideoProcessorBlt` Stream 1 actually blends
    /// per-pixel alpha `B8G8R8A8_UNORM` cursors (opaque white pixels become bright while
    /// alpha=0 transparent pixels remain dark). Runs in < 0.5 ms once at startup.
    fn probe_vp_stream1_alpha_blending(
        device: &ID3D11Device,
        d3d_context: &ID3D11DeviceContext,
        video_device: &ID3D11VideoDevice,
        video_context: &ID3D11VideoContext,
    ) -> bool {
        const PROBE_SIZE: u32 = 128;
        let Ok((vp_enum, vp, _, _)) = Self::create_processor(
            video_device,
            video_context,
            PROBE_SIZE,
            PROBE_SIZE,
            PROBE_SIZE,
            PROBE_SIZE,
            60,
            ColorRangeMode::Full,
            ScaleMode::Stretch,
        ) else {
            return false;
        };

        // 128x128 solid black background (BGRA = 0,0,0,255)
        let bg_pixels = [0u8, 0, 0, 255].repeat((PROBE_SIZE * PROBE_SIZE) as usize);
        // 32x32 cursor: left half (x=0..16) transparent (0,0,0,0), right half (x=16..32) opaque white
        let mut cur_pixels = vec![0u8; 32 * 32 * 4];
        for y in 0..32usize {
            for x in 16..32usize {
                let i = (y * 32 + x) * 4;
                cur_pixels[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }

        let make_bgra = |w: u32, h: u32, data: &[u8]| -> Option<ID3D11Texture2D> {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: data.as_ptr() as *const c_void,
                SysMemPitch: w * 4,
                SysMemSlicePitch: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe { device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)) }.ok()?;
            tex
        };

        let Some(bg_tex) = make_bgra(PROBE_SIZE, PROBE_SIZE, &bg_pixels) else {
            return false;
        };
        let Some(cur_tex) = make_bgra(32, 32, &cur_pixels) else {
            return false;
        };
        let Ok(out_nv12) = Self::create_nv12_texture(device, PROBE_SIZE, PROBE_SIZE) else {
            return false;
        };
        let Ok(out_view) = Self::create_output_view(video_device, &vp_enum, &out_nv12) else {
            return false;
        };

        let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut bg_view: Option<ID3D11VideoProcessorInputView> = None;
        let mut cur_view: Option<ID3D11VideoProcessorInputView> = None;
        if unsafe {
            video_device.CreateVideoProcessorInputView(&bg_tex, &vp_enum, &vpiv_desc, Some(&mut bg_view))
        }
        .is_err()
            || unsafe {
                video_device.CreateVideoProcessorInputView(
                    &cur_tex,
                    &vp_enum,
                    &vpiv_desc,
                    Some(&mut cur_view),
                )
            }
            .is_err()
        {
            return false;
        }
        let (Some(bg_view), Some(cur_view)) = (bg_view, cur_view) else {
            return false;
        };

        let c_src = RECT { left: 0, top: 0, right: 32, bottom: 32 };
        let c_dst = RECT { left: 32, top: 32, right: 64, bottom: 64 };
        Self::configure_cursor_stream1(video_context, &vp, &c_src, &c_dst);

        let mut streams = [
            D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(bg_view)),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ..Default::default()
            },
            D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: std::mem::ManuallyDrop::new(Some(cur_view)),
                pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
                ..Default::default()
            },
        ];
        let blt_ok = unsafe { video_context.VideoProcessorBlt(&vp, &out_view, 0, &streams) }.is_ok();
        for s in &mut streams {
            unsafe {
                std::mem::ManuallyDrop::drop(&mut s.pInputSurface);
                std::mem::ManuallyDrop::drop(&mut s.pInputSurfaceRight);
            }
        }
        if !blt_ok {
            return false;
        }

        // Read back the real NV12 output by blitting NV12 -> BGRA8 staging (direct NV12 CPU
        // staging readback is unreliable on some GPU drivers like AMD RDNA4, whereas BGRA8
        // staging is universally linear and exact).
        let readback_desc = D3D11_TEXTURE2D_DESC {
            Width: PROBE_SIZE,
            Height: PROBE_SIZE,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut readback_bgra: Option<ID3D11Texture2D> = None;
        if unsafe { device.CreateTexture2D(&readback_desc, None, Some(&mut readback_bgra)) }.is_err() {
            return false;
        }
        let Some(readback_bgra) = readback_bgra else {
            return false;
        };
        let Ok(readback_ov) = Self::create_output_view(video_device, &vp_enum, &readback_bgra) else {
            return false;
        };
        let mut nv12_iv: Option<ID3D11VideoProcessorInputView> = None;
        if unsafe {
            video_device.CreateVideoProcessorInputView(&out_nv12, &vp_enum, &vpiv_desc, Some(&mut nv12_iv))
        }
        .is_err()
        {
            return false;
        }
        let Some(nv12_iv) = nv12_iv else {
            return false;
        };
        let Ok(vp_back) = (unsafe { video_device.CreateVideoProcessor(&vp_enum, 0) }) else {
            return false;
        };
        let _ = Self::configure_processor(
            video_context,
            &vp_back,
            PROBE_SIZE,
            PROBE_SIZE,
            PROBE_SIZE,
            PROBE_SIZE,
            ColorRangeMode::Full,
            ScaleMode::Stretch,
        );
        unsafe {
            if let Ok(vctx1) = video_context.cast::<ID3D11VideoContext1>() {
                vctx1.VideoProcessorSetStreamColorSpace1(
                    &vp_back,
                    0,
                    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
                );
                vctx1.VideoProcessorSetOutputColorSpace1(
                    &vp_back,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
            }
        }
        let mut back_streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(nv12_iv)),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ..Default::default()
        }];
        let back_ok = unsafe { video_context.VideoProcessorBlt(&vp_back, &readback_ov, 0, &back_streams) }.is_ok();
        unsafe {
            std::mem::ManuallyDrop::drop(&mut back_streams[0].pInputSurface);
            std::mem::ManuallyDrop::drop(&mut back_streams[0].pInputSurfaceRight);
        }
        if !back_ok {
            return false;
        }

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: PROBE_SIZE,
            Height: PROBE_SIZE,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging: Option<ID3D11Texture2D> = None;
        if unsafe { device.CreateTexture2D(&staging_desc, None, Some(&mut staging)) }.is_err() {
            return false;
        }
        let Some(staging) = staging else {
            return false;
        };

        unsafe {
            d3d_context.CopyResource(&staging, &readback_bgra);
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        if unsafe { d3d_context.Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.is_err() {
            return false;
        }
        let passed = if !mapped.pData.is_null() && mapped.RowPitch >= PROBE_SIZE * 4 {
            let pitch = mapped.RowPitch as usize;
            let bytes = unsafe {
                std::slice::from_raw_parts(mapped.pData as *const u8, pitch * PROBE_SIZE as usize)
            };
            // Row 48: x=40 is inside transparent half of cursor (must stay dark), x=56 is opaque white (must be bright).
            let transparent_g = bytes[48 * pitch + 40 * 4 + 1];
            let opaque_g = bytes[48 * pitch + 56 * 4 + 1];
            let ok = transparent_g < 45 && opaque_g > 180;
            debug!(
                transparent_g,
                opaque_g,
                passed = ok,
                "VideoProcessorBlt Stream 1 per-pixel alpha self-test result"
            );
            ok
        } else {
            false
        };
        unsafe {
            d3d_context.Unmap(&staging, 0);
        }
        passed
    }

    #[allow(clippy::too_many_arguments)]
    fn create_processor(
        video_device: &ID3D11VideoDevice,
        video_context: &ID3D11VideoContext,
        in_w: u32,
        in_h: u32,
        out_w: u32,
        out_h: u32,
        fps: u32,
        color_range: ColorRangeMode,
        scale_mode: ScaleMode,
    ) -> Result<(
        ID3D11VideoProcessorEnumerator,
        ID3D11VideoProcessor,
        bool,
        RECT,
    )> {
        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            },
            InputWidth: in_w,
            InputHeight: in_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            },
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
        };

        let enumerator = unsafe {
            video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .context("CreateVideoProcessorEnumerator failed")?
        };
        let mut caps = D3D11_VIDEO_PROCESSOR_CAPS::default();
        let supports_cursor_stream = unsafe { enumerator.GetVideoProcessorCaps(&mut caps) }.is_ok()
            && caps.MaxStreamStates >= 2
            && caps.MaxInputStreams >= 2
            && (caps.FeatureCaps & D3D11_VIDEO_PROCESSOR_FEATURE_CAPS_ALPHA_STREAM.0 as u32) != 0;
        let processor = unsafe {
            video_device
                .CreateVideoProcessor(&enumerator, 0)
                .context("CreateVideoProcessor failed")?
        };

        let stream_dest_rect = Self::configure_processor(
            video_context,
            &processor,
            in_w,
            in_h,
            out_w,
            out_h,
            color_range,
            scale_mode,
        );
        Ok((enumerator, processor, supports_cursor_stream, stream_dest_rect))
    }

    fn create_output_view(
        video_device: &ID3D11VideoDevice,
        enumerator: &ID3D11VideoProcessorEnumerator,
        texture: &ID3D11Texture2D,
    ) -> Result<ID3D11VideoProcessorOutputView> {
        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
        unsafe {
            video_device
                .CreateVideoProcessorOutputView(
                    texture,
                    enumerator,
                    &view_desc,
                    Some(&mut output_view),
                )
                .context("CreateVideoProcessorOutputView failed")?;
        }
        output_view.context("CreateVideoProcessorOutputView returned null")
    }

    #[allow(clippy::too_many_arguments)]
    fn configure_processor(
        video_context: &ID3D11VideoContext,
        processor: &ID3D11VideoProcessor,
        in_w: u32,
        in_h: u32,
        out_w: u32,
        out_h: u32,
        color_range: ColorRangeMode,
        scale_mode: ScaleMode,
    ) -> RECT {
        let src_rect = RECT {
            left: 0,
            top: 0,
            right: in_w as i32,
            bottom: in_h as i32,
        };
        let target_rect = RECT {
            left: 0,
            top: 0,
            right: out_w as i32,
            bottom: out_h as i32,
        };
        // Exact 1:1 pixel-for-pixel mapping when input == output (zero subpixel shift or resampling).
        let stream_dest_rect = if in_w == out_w && in_h == out_h {
            target_rect
        } else {
            match scale_mode {
                ScaleMode::Stretch => target_rect,
                ScaleMode::Fit => {
                    let scale = (out_w as f64 / in_w.max(1) as f64)
                        .min(out_h as f64 / in_h.max(1) as f64);
                    let fit_w =
                        (((in_w as f64 * scale).round() as u32).clamp(2, out_w) & !1).max(2);
                    let fit_h =
                        (((in_h as f64 * scale).round() as u32).clamp(2, out_h) & !1).max(2);
                    let left = ((out_w - fit_w) / 2) as i32;
                    let top = ((out_h - fit_h) / 2) as i32;
                    RECT {
                        left,
                        top,
                        right: left + fit_w as i32,
                        bottom: top + fit_h as i32,
                    }
                }
            }
        };

        let out_dxgi_cs = match color_range {
            ColorRangeMode::Limited => DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709,
            ColorRangeMode::Full => DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
        };

        let black_bg = D3D11_VIDEO_COLOR {
            Anonymous: D3D11_VIDEO_COLOR_0 {
                RGBA: D3D11_VIDEO_COLOR_RGBA {
                    R: 0.0,
                    G: 0.0,
                    B: 0.0,
                    A: 1.0,
                },
            },
        };

        unsafe {
            video_context.VideoProcessorSetStreamAutoProcessingMode(processor, 0, false);
            video_context.VideoProcessorSetOutputBackgroundColor(processor, false, &black_bg);
            video_context.VideoProcessorSetStreamSourceRect(processor, 0, true, Some(&src_rect));
            video_context.VideoProcessorSetStreamDestRect(
                processor,
                0,
                true,
                Some(&stream_dest_rect),
            );
            video_context.VideoProcessorSetOutputTargetRect(processor, true, Some(&target_rect));

            if let Ok(video_ctx1) = video_context.cast::<ID3D11VideoContext1>() {
                video_ctx1.VideoProcessorSetStreamColorSpace1(
                    processor,
                    0,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
                video_ctx1.VideoProcessorSetOutputColorSpace1(processor, out_dxgi_cs);
            } else {
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (2 << 4),
                };
                let nom_range = match color_range {
                    ColorRangeMode::Limited => 1u32,
                    ColorRangeMode::Full => 2u32,
                };
                let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 1) | (1 << 2) | (nom_range << 4),
                };
                video_context.VideoProcessorSetStreamColorSpace(processor, 0, &in_cs);
                video_context.VideoProcessorSetOutputColorSpace(processor, &out_cs);
            }
        }
        stream_dest_rect
    }

    fn create_nv12_texture(
        device: &ID3D11Device,
        width: u32,
        height: u32,
    ) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: width,
            Height: height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };

        let mut texture: Option<ID3D11Texture2D> = None;
        unsafe {
            device
                .CreateTexture2D(&desc, None, Some(&mut texture))
                .context("Failed to create NV12 VRAM texture")?;
        }
        texture.context("CreateTexture2D returned null NV12 texture")
    }
}

/// Maps a DXGI hardware cursor rectangle from source desktop space (`src_w x src_h`) into the
/// VideoProcessor output space (`video_dest` inside `out_w x out_h`), clipping both source and
/// destination rectangles cleanly when the cursor overhangs any screen edge.
#[allow(clippy::too_many_arguments)]
fn compute_cursor_blt_rects(
    cursor_x: i32,
    cursor_y: i32,
    cursor_w: u32,
    cursor_h: u32,
    src_w: u32,
    src_h: u32,
    video_dest: RECT,
    out_w: u32,
    out_h: u32,
) -> Option<(RECT, RECT)> {
    if cursor_w == 0 || cursor_h == 0 || src_w == 0 || src_h == 0 || out_w == 0 || out_h == 0 {
        return None;
    }
    let cw = cursor_w as i32;
    let ch = cursor_h as i32;
    let sw = src_w as i32;
    let sh = src_h as i32;

    // Clip cursor rectangle in source desktop coordinates first.
    let vis_left = cursor_x.max(0);
    let vis_top = cursor_y.max(0);
    let vis_right = cursor_x.saturating_add(cw).min(sw);
    let vis_bottom = cursor_y.saturating_add(ch).min(sh);
    if vis_right <= vis_left || vis_bottom <= vis_top {
        return None;
    }

    let src_rect = RECT {
        left: (vis_left - cursor_x).clamp(0, cw),
        top: (vis_top - cursor_y).clamp(0, ch),
        right: (vis_right - cursor_x).clamp(0, cw),
        bottom: (vis_bottom - cursor_y).clamp(0, ch),
    };
    if src_rect.right <= src_rect.left || src_rect.bottom <= src_rect.top {
        return None;
    }

    // Scale visible cursor rect into `video_dest` (works for 1:1, Stretch 4:3 -> 16:9, and Fit).
    let dest_w = (video_dest.right - video_dest.left).max(1) as f64;
    let dest_h = (video_dest.bottom - video_dest.top).max(1) as f64;
    let sx = dest_w / (src_w as f64);
    let sy = dest_h / (src_h as f64);

    let dl = (video_dest.left as f64 + (vis_left as f64) * sx).round() as i32;
    let dt = (video_dest.top as f64 + (vis_top as f64) * sy).round() as i32;
    let dr = (video_dest.left as f64 + (vis_right as f64) * sx).round() as i32;
    let db = (video_dest.top as f64 + (vis_bottom as f64) * sy).round() as i32;

    let ow = out_w as i32;
    let oh = out_h as i32;
    let dst_rect = RECT {
        left: dl.clamp(0, ow),
        top: dt.clamp(0, oh),
        right: dr.clamp(0, ow),
        bottom: db.clamp(0, oh),
    };
    if dst_rect.right <= dst_rect.left || dst_rect.bottom <= dst_rect.top {
        return None;
    }
    Some((src_rect, dst_rect))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cursor_blt_rects_scale_and_clip_accurately_across_stretch_and_fit() {
        // 1:1 1920x1080
        let full = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let (sr, dr) =
            compute_cursor_blt_rects(100, 200, 32, 32, 1920, 1080, full, 1920, 1080).unwrap();
        assert_eq!((sr.left, sr.top, sr.right, sr.bottom), (0, 0, 32, 32));
        assert_eq!((dr.left, dr.top, dr.right, dr.bottom), (100, 200, 132, 232));

        // 4:3 CS2 1280x960 stretched to 1920x1080 (sx=1.5, sy=1.125)
        let (sr, dr) =
            compute_cursor_blt_rects(640, 480, 32, 32, 1280, 960, full, 1920, 1080).unwrap();
        assert_eq!((sr.left, sr.top, sr.right, sr.bottom), (0, 0, 32, 32));
        assert_eq!((dr.left, dr.top, dr.right, dr.bottom), (960, 540, 1008, 576));

        // 4:3 1280x960 letterboxed (Fit) inside 1920x1080 (dest 240..1680 x 0..1080, scale=1.125)
        let fit = RECT { left: 240, top: 0, right: 1680, bottom: 1080 };
        let (_, dr) =
            compute_cursor_blt_rects(0, 0, 32, 32, 1280, 960, fit, 1920, 1080).unwrap();
        assert_eq!((dr.left, dr.top, dr.right, dr.bottom), (240, 0, 276, 36));

        // Edge clipping (negative X overhang on left edge)
        let (sr, dr) =
            compute_cursor_blt_rects(-10, 50, 32, 32, 1920, 1080, full, 1920, 1080).unwrap();
        assert_eq!((sr.left, sr.top, sr.right, sr.bottom), (10, 0, 32, 32));
        assert_eq!((dr.left, dr.top, dr.right, dr.bottom), (0, 50, 22, 82));

        // Completely off-screen or zero-sized -> None
        assert!(compute_cursor_blt_rects(1920, 0, 32, 32, 1920, 1080, full, 1920, 1080).is_none());
        assert!(compute_cursor_blt_rects(-32, 0, 32, 32, 1920, 1080, full, 1920, 1080).is_none());
        assert!(compute_cursor_blt_rects(0, 1080, 32, 32, 1920, 1080, full, 1920, 1080).is_none());
        assert!(compute_cursor_blt_rects(0, -32, 32, 32, 1920, 1080, full, 1920, 1080).is_none());
        assert!(compute_cursor_blt_rects(100, 100, 0, 32, 1920, 1080, full, 1920, 1080).is_none());
        assert!(compute_cursor_blt_rects(100, 100, 32, 0, 1920, 1080, full, 1920, 1080).is_none());
    }

    fn readback_nv12_as_bgra(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        nv12: &ID3D11Texture2D,
        w: u32,
        h: u32,
    ) -> Vec<u8> {
        let vdev: ID3D11VideoDevice = device.cast().unwrap();
        let vctx: ID3D11VideoContext = context.cast().unwrap();
        let (vpenum, vp, _, _) = GpuConverter::create_processor(
            &vdev,
            &vctx,
            w,
            h,
            w,
            h,
            60,
            ColorRangeMode::Full,
            ScaleMode::Stretch,
        )
        .unwrap();
        unsafe {
            if let Ok(vctx1) = vctx.cast::<ID3D11VideoContext1>() {
                vctx1.VideoProcessorSetStreamColorSpace1(
                    &vp,
                    0,
                    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
                );
                vctx1.VideoProcessorSetOutputColorSpace1(
                    &vp,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
            }
        }
        let bgra_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            ..Default::default()
        };
        let mut bgra: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&bgra_desc, None, Some(&mut bgra)) }.unwrap();
        let bgra = bgra.unwrap();
        let ov = GpuConverter::create_output_view(&vdev, &vpenum, &bgra).unwrap();
        let iv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV { MipSlice: 0, ArraySlice: 0 },
            },
        };
        let mut iv: Option<ID3D11VideoProcessorInputView> = None;
        unsafe { vdev.CreateVideoProcessorInputView(nv12, &vpenum, &iv_desc, Some(&mut iv)) }
            .unwrap();
        let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(iv),
            pInputSurfaceRight: std::mem::ManuallyDrop::new(None),
            ..Default::default()
        }];
        unsafe { vctx.VideoProcessorBlt(&vp, &ov, 0, &streams) }.unwrap();
        unsafe {
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurfaceRight);
        }

        let stg_desc = D3D11_TEXTURE2D_DESC {
            Width: w,
            Height: h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            ..Default::default()
        };
        let mut stg: Option<ID3D11Texture2D> = None;
        unsafe { device.CreateTexture2D(&stg_desc, None, Some(&mut stg)) }.unwrap();
        let stg = stg.unwrap();
        unsafe { context.CopyResource(&stg, &bgra) };
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe { context.Map(&stg, 0, D3D11_MAP_READ, 0, Some(&mut mapped)) }.unwrap();
        let pitch = mapped.RowPitch as usize;
        let src = unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, pitch * h as usize) };
        let mut out = vec![0u8; (w * h * 4) as usize];
        for row in 0..h as usize {
            out[row * (w as usize) * 4..(row + 1) * (w as usize) * 4]
                .copy_from_slice(&src[row * pitch..row * pitch + (w as usize) * 4]);
        }
        unsafe { context.Unmap(&stg, 0) };
        out
    }

    #[test]
    fn gpu_converter_composites_cursor_pixels_into_nv12_output() {
        let Ok(gfx) = crate::d3d::GraphicsContext::new() else {
            return; // headless CI without hardware D3D11
        };
        const W: u32 = 320;
        const H: u32 = 256;
        let mut conv = GpuConverter::new(
            gfx.device.clone(),
            gfx.context.clone(),
            W,
            H,
            W,
            H,
            60,
            ColorRangeMode::Full,
            ScaleMode::Stretch,
        )
        .expect("GpuConverter::new");

        // 256x256 solid black desktop + 32x32 cursor (left half transparent, right half opaque white)
        let bg_pixels = [0u8, 0, 0, 255].repeat((W * H) as usize);
        let mut cur_pixels = vec![0u8; 32 * 32 * 4];
        for y in 0..32usize {
            for x in 16..32usize {
                let i = (y * 32 + x) * 4;
                cur_pixels[i..i + 4].copy_from_slice(&[255, 255, 255, 255]);
            }
        }
        let mk = |w: u32, h: u32, data: &[u8]| -> ID3D11Texture2D {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: w,
                Height: h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                ..Default::default()
            };
            let init = D3D11_SUBRESOURCE_DATA {
                pSysMem: data.as_ptr() as *const c_void,
                SysMemPitch: w * 4,
                SysMemSlicePitch: 0,
            };
            let mut tex: Option<ID3D11Texture2D> = None;
            unsafe { gfx.device.CreateTexture2D(&desc, Some(&init), Some(&mut tex)) }.expect("tex");
            tex.expect("tex non-null")
        };
        let bg_tex = mk(W, H, &bg_pixels);
        let cur_tex = mk(32, 32, &cur_pixels);

        let verify = |conv: &mut GpuConverter, label: &str| {
            let nv12 = conv
                .convert(
                    &bg_tex,
                    Some(CursorOverlay {
                        texture: &cur_tex,
                        x: 64,
                        y: 64,
                        width: 32,
                        height: 32,
                        src_width: W,
                        src_height: H,
                    }),
                )
                .expect("convert with cursor");
            let bgra = readback_nv12_as_bgra(&gfx.device, &gfx.context, &nv12, W, H);
            let px_g = |x: usize, y: usize| bgra[(y * W as usize + x) * 4 + 1];
            let outside_g = px_g(8, 8);
            let transparent_g = px_g(72, 80);
            let opaque_g = px_g(88, 80);
            assert!(
                outside_g < 30 && transparent_g < 45 && opaque_g > 180,
                "Cursor alpha compositing failed ({label}, mode={}): outside_g={outside_g}, transparent_g={transparent_g}, opaque_g={opaque_g}",
                conv.cursor_compositor_mode()
            );
        };

        // 1. Verify auto-selected hardware path (vp-stream1 or d3d11-shader)
        verify(&mut conv, "auto");

        // 2. Also explicitly verify the D3D11 HLSL alpha-blend fallback path on real hardware!
        if conv.cursor_blitter.is_none() {
            conv.cursor_blitter = Some(GpuCursorShaderBlitter::new(&gfx.device).expect("blitter"));
        }
        conv.cursor_mode = CursorCompositorMode::D3d11ShaderQuad;
        verify(&mut conv, "forced_d3d11_shader");
    }
}
