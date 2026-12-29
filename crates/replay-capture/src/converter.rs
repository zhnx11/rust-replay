use anyhow::{Context, Result, bail};
use tracing::{debug, error, info, warn};
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_VIDEO_COLOR, D3D11_VIDEO_COLOR_0, D3D11_VIDEO_COLOR_RGBA,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_FORMAT_SUPPORT_INPUT,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_STREAM, D3D11_VIDEO_USAGE_OPTIMAL_QUALITY,
    D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D, ID3D11Device,
    ID3D11DeviceContext, ID3D11Texture2D, ID3D11VideoContext, ID3D11VideoContext1,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::core::Interface;

use replay_core::{ColorRangeMode, OutputResolution, ScaleMode};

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

        let (enumerator, processor) = Self::create_processor(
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

    /// Drops the cached `ID3D11VideoProcessorInputView` cleanly (e.g. right after an automatic
    /// capture backend switch from DXGI to WGC) so no view keeps referencing an old surface.
    pub fn invalidate_input_cache(&mut self) {
        self.cached_input = None;
    }

    /// Converts & scales an input GPU texture of ANY resolution into our fixed-resolution `NV12`
    /// VRAM texture. Automatically rebuilds the video processor & views when the game/desktop changes
    /// resolution (e.g. 2560x1440 <-> 1280x960 4:3) while leaving the output NV12 size untouched.
    pub fn convert(&mut self, input_bgra: &ID3D11Texture2D) -> Result<ID3D11Texture2D> {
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

        let input_ptr = input_bgra.as_raw() as usize;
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
                        input_bgra,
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

        let Some((_, _, _, _, ref input_view)) = self.cached_input else {
            bail!("Missing cached ID3D11VideoProcessorInputView");
        };
        let slot = &self.nv12_pool[self.pool_index];

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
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
        };

        let blt_res = unsafe {
            self.video_context.VideoProcessorBlt(
                &self.processor,
                &slot.output_view,
                self.frame_counter,
                std::slice::from_ref(&stream),
            )
        };

        let mut stream = stream;
        unsafe {
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurfaceRight);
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

        // Drop cached input view and stale NV12 handle before replacing enumerator/processor.
        self.cached_input = None;
        self.last_nv12 = None;

        let (new_enum, new_proc) = Self::create_processor(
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
        self.input_width = new_in_w;
        self.input_height = new_in_h;
        self.input_format = new_in_format;
        Ok(())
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
    ) -> Result<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)> {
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
        let processor = unsafe {
            video_device
                .CreateVideoProcessor(&enumerator, 0)
                .context("CreateVideoProcessor failed")?
        };

        Self::configure_processor(
            video_context,
            &processor,
            in_w,
            in_h,
            out_w,
            out_h,
            color_range,
            scale_mode,
        );
        Ok((enumerator, processor))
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
    ) {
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
