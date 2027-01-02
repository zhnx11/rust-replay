use std::collections::{HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail};
use image::{ImageBuffer, Rgba, RgbaImage, imageops::FilterType};
use tracing::{debug, info, warn};
use windows::Win32::Foundation::{HMODULE, RECT, S_OK};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_ASYNC_GETDATA_DONOTFLUSH, D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
    D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_MAP_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_QUERY_DESC, D3D11_QUERY_EVENT,
    D3D11_RESOURCE_MISC_SHARED, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING,
    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_COLOR_SPACE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Asynchronous, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11Query, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoContext1, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice, IDXGIResource};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709, DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709,
    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709, DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM,
    DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_SHAREMODE_SHARED, AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM,
    AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY, IAudioClient, IAudioRenderClient, IMMDeviceEnumerator,
    MMDeviceEnumerator, WAVEFORMATEX, eConsole, eRender,
};
use windows::Win32::Media::MediaFoundation::{
    IMF2DBuffer, IMFAttributes, IMFDXGIBuffer, IMFDXGIDeviceManager, IMFMediaBuffer, IMFSample,
    IMFSourceReader, MF_MT_AUDIO_AVG_BYTES_PER_SECOND, MF_MT_AUDIO_BITS_PER_SAMPLE,
    MF_MT_AUDIO_BLOCK_ALIGNMENT, MF_MT_AUDIO_NUM_CHANNELS, MF_MT_AUDIO_SAMPLES_PER_SECOND,
    MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_MT_VIDEO_NOMINAL_RANGE, MF_PD_DURATION, MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS,
    MF_SOURCE_READER_ALL_STREAMS, MF_SOURCE_READER_D3D_MANAGER,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_AUDIO_STREAM,
    MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_SOURCE_READER_MEDIASOURCE,
    MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED, MF_SOURCE_READERF_ENDOFSTREAM, MF_VERSION,
    MFAudioFormat_Float, MFCreateAttributes, MFCreateDXGIDeviceManager, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Audio, MFMediaType_Video, MFNominalRange_0_255,
    MFSTARTUP_FULL, MFShutdown, MFStartup, MFVideoFormat_NV12, MFVideoFormat_RGB32,
};
use windows::Win32::System::Com::StructuredStorage::PROPVARIANT;
use windows::Win32::System::Com::{
    CLSCTX_ALL, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::core::{GUID, HSTRING, Interface};

const THUMB_WIDTH: u32 = 320;
const THUMB_HEIGHT: u32 = 180;
/// Maximum preview width for the 3-slot CPU `staging_ring` fallback (keeps `ColorImage` upload fast
/// on 1440p/4K clips while preserving native resolution for <= 1080p clips).
const PREVIEW_MAX_WIDTH_CPU: u32 = 1920;

/// Returns the decode/output width limit for the active preview path:
/// - `0` (strictly native clip resolution, e.g. 2560×1440 / 3840×2160) when GPU zero-copy
///   (`WGL_NV_DX_interop2`) is active — zero downscaling and zero double-resampling.
/// - `1920` when running on the CPU `staging_ring` fallback so RAM readback stays smooth.
pub fn preview_max_width_for_mode(zero_copy: bool) -> u32 {
    if zero_copy {
        0
    } else {
        PREVIEW_MAX_WIDTH_CPU
    }
}
const PREVIEW_QUEUE_CAP: usize = 3;
const STAGING_RING_SIZE: usize = 3;
pub const SHARED_VRAM_SLOTS: usize = 3;
const PREVIEW_AUDIO_RATE: u32 = 48_000;
const PREVIEW_AUDIO_CHANNELS: u16 = 2;
const WAVE_FORMAT_IEEE_FLOAT_TAG: u16 = 3;

/// DXGI adapter LUID identifying the GPU where `PreviewGpuPipeline` allocated its shared textures,
/// ensuring the UI OpenGL/D3D11 interop presenter opens resources on the exact same physical GPU.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SharedAdapterLuid {
    pub low_part: u32,
    pub high_part: i32,
}

/// Explicit 4-state lifecycle for each of the 3 zero-copy shared VRAM slots.
/// Prevents overwriting a texture that is still executing `VideoProcessorBlt` on the GPU,
/// sitting in `frame_queue`, or mid-`glBlitFramebuffer` on the UI thread.
#[derive(Debug, Clone, Copy, PartialEq)]
enum SlotState {
    Free,
    GpuInFlight { pts_secs: f64, order: u64 },
    QueuedForUi { pts_secs: f64 },
    UiPresenting,
}

struct SharedVramPoolInner {
    generation: u64,
    next_order: u64,
    slots: [SlotState; SHARED_VRAM_SLOTS],
}

/// Thread-safe state machine managing the 3 zero-copy shared VRAM textures across the background
/// DXVA decoder thread and the UI OpenGL thread.
pub struct SharedVramPoolState {
    inner: Mutex<SharedVramPoolInner>,
}

impl SharedVramPoolState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            inner: Mutex::new(SharedVramPoolInner {
                generation: 1,
                next_order: 1,
                slots: [SlotState::Free; SHARED_VRAM_SLOTS],
            }),
        })
    }

    fn bump_generation_and_reset(&self) -> u64 {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        g.generation = g.generation.wrapping_add(1).max(1);
        g.next_order = 1;
        g.slots = [SlotState::Free; SHARED_VRAM_SLOTS];
        g.generation
    }

    fn generation(&self) -> u64 {
        self.inner
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .generation
    }

    /// Finds an available `Free` slot for the current generation without mutating its state yet
    /// (it transitions to `GpuInFlight` only once `VideoProcessorBlt` + `End(query)` succeed).
    fn find_free_slot(&self) -> Option<(usize, u64)> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        for (idx, st) in g.slots.iter().enumerate() {
            if matches!(st, SlotState::Free) {
                return Some((idx, g.generation));
            }
        }
        None
    }

    fn mark_in_flight(&self, slot_idx: usize, generation: u64, pts_secs: f64) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.generation != generation || slot_idx >= SHARED_VRAM_SLOTS {
            return false;
        }
        if !matches!(g.slots[slot_idx], SlotState::Free) {
            return false;
        }
        let order = g.next_order;
        g.next_order = g.next_order.wrapping_add(1);
        g.slots[slot_idx] = SlotState::GpuInFlight { pts_secs, order };
        true
    }

    /// Returns all currently `GpuInFlight` slots sorted in FIFO submission order (`order`).
    fn in_flight_ordered(&self, generation: u64) -> Vec<(usize, f64, u64)> {
        let g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.generation != generation {
            return Vec::new();
        }
        let mut list = Vec::with_capacity(SHARED_VRAM_SLOTS);
        for (idx, st) in g.slots.iter().enumerate() {
            if let SlotState::GpuInFlight { pts_secs, order } = *st {
                list.push((idx, pts_secs, order));
            }
        }
        list.sort_by_key(|&(_, _, ord)| ord);
        list
    }

    fn promote_to_queued(&self, slot_idx: usize, generation: u64) -> Option<f64> {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.generation != generation || slot_idx >= SHARED_VRAM_SLOTS {
            return None;
        }
        if let SlotState::GpuInFlight { pts_secs, .. } = g.slots[slot_idx] {
            g.slots[slot_idx] = SlotState::QueuedForUi { pts_secs };
            Some(pts_secs)
        } else {
            None
        }
    }

    fn mark_presenting(&self, slot_idx: usize, generation: u64) -> bool {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.generation != generation || slot_idx >= SHARED_VRAM_SLOTS {
            return false;
        }
        if matches!(g.slots[slot_idx], SlotState::QueuedForUi { .. }) {
            g.slots[slot_idx] = SlotState::UiPresenting;
            true
        } else {
            false
        }
    }

    fn discard_in_flight(&self, slot_idx: usize, generation: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.generation == generation
            && slot_idx < SHARED_VRAM_SLOTS
            && matches!(g.slots[slot_idx], SlotState::GpuInFlight { .. })
        {
            g.slots[slot_idx] = SlotState::Free;
        }
    }

    fn release_slot(&self, slot_idx: usize, generation: u64) {
        let mut g = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if g.generation == generation && slot_idx < SHARED_VRAM_SLOTS {
            g.slots[slot_idx] = SlotState::Free;
        }
    }

    #[cfg(test)]
    fn slot_state(&self, slot_idx: usize) -> SlotState {
        self.inner.lock().unwrap_or_else(|e| e.into_inner()).slots[slot_idx]
    }
}

/// RAII lease representing a GPU-completed shared VRAM slot (`DXGI_FORMAT_B8G8R8A8_UNORM`).
/// Dropping this lease — whether after `glBlitFramebuffer`, queue eviction, `Seek`, `Pause`,
/// or window close — deterministically returns the slot to `SlotState::Free`.
pub struct SharedSlotLease {
    pool: Arc<SharedVramPoolState>,
    slot_idx: usize,
    generation: u64,
    shared_handle: usize,
    all_slot_handles: [usize; SHARED_VRAM_SLOTS],
    adapter_luid: SharedAdapterLuid,
    width: u32,
    height: u32,
}

impl SharedSlotLease {
    pub fn slot_idx(&self) -> usize {
        self.slot_idx
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn shared_handle(&self) -> usize {
        self.shared_handle
    }

    pub fn all_slot_handles(&self) -> [usize; SHARED_VRAM_SLOTS] {
        self.all_slot_handles
    }

    pub fn adapter_luid(&self) -> SharedAdapterLuid {
        self.adapter_luid
    }

    pub fn width(&self) -> u32 {
        self.width
    }

    pub fn height(&self) -> u32 {
        self.height
    }

    /// Transitions the slot from `QueuedForUi` to `UiPresenting`. Returns `false` if the pool
    /// already moved to a newer `generation` (e.g. resolution change or close), in which case
    /// the presenter must skip blitting this stale lease.
    pub fn begin_presenting(&self) -> bool {
        self.pool.mark_presenting(self.slot_idx, self.generation)
    }
}

impl Drop for SharedSlotLease {
    fn drop(&mut self) {
        self.pool.release_slot(self.slot_idx, self.generation);
    }
}

struct SharedVramSlot {
    #[allow(dead_code)]
    tex: ID3D11Texture2D,
    view: ID3D11VideoProcessorOutputView,
    query: ID3D11Query,
    shared_handle: usize,
}

/// Checks `ID3D11DeviceContext::GetData` on a `D3D11_QUERY_EVENT` query using the raw COM vtable
/// so `S_FALSE` (`HRESULT(1)`, GPU still executing) is never confused with `S_OK` (`0`, finished).
fn is_d3d11_event_query_complete(
    context: &ID3D11DeviceContext,
    query: &ID3D11Query,
    flags: u32,
) -> Result<bool> {
    let mut done: i32 = 0;
    let async_obj: ID3D11Asynchronous = query
        .cast()
        .context("QueryInterface(ID3D11Asynchronous) failed")?;
    let hr = unsafe {
        (Interface::vtable(context).GetData)(
            Interface::as_raw(context),
            Interface::as_raw(&async_obj),
            (&mut done as *mut i32).cast(),
            std::mem::size_of::<i32>() as u32,
            flags,
        )
    };
    if hr.is_err() {
        return Err(windows::core::Error::from(hr))
            .context("ID3D11DeviceContext::GetData(D3D11_QUERY_EVENT) failed");
    }
    Ok(hr == S_OK && done != 0)
}

/// RAII guard for COM MTA + Media Foundation on worker threads.
struct MfWorkerGuard {
    com_ok: bool,
    mf_ok: bool,
}

impl MfWorkerGuard {
    fn init() -> Result<Self> {
        let com_hr = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
        // S_OK or S_FALSE both need a matching CoUninitialize; RPC_E_CHANGED_MODE does not.
        let com_ok = com_hr.is_ok();
        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup failed in preview worker")?;
        }
        Ok(Self {
            com_ok,
            mf_ok: true,
        })
    }
}

impl Drop for MfWorkerGuard {
    fn drop(&mut self) {
        if self.mf_ok {
            unsafe {
                let _ = MFShutdown();
            }
        }
        if self.com_ok {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

struct StagingSlot {
    tex: ID3D11Texture2D,
    pending_pts: Option<f64>,
    out_w: u32,
    out_h: u32,
}

enum GpuConvertOutcome {
    Frame {
        rgba: Vec<u8>,
        width: u32,
        height: u32,
        pts_secs: f64,
    },
    /// Frame was submitted asynchronously to the 3-slot staging ring; readback will arrive
    /// in 2 frames with zero GPU stall.
    Priming,
    /// Sample is not a D3D11 surface; returns the recycled buffer so the CPU fallback reuses it.
    NotDxgiSurface(Vec<u8>),
}

struct DecodedSharedFrame {
    width: u32,
    height: u32,
    lease: SharedSlotLease,
    pts_secs: f64,
}

enum DecodedPreviewPayload {
    Cpu(DecodedRgbaFrame),
    ZeroCopy(DecodedSharedFrame),
}

enum GpuZeroCopyOutcome {
    Frames(Vec<DecodedSharedFrame>),
    Priming,
    FallbackToStaging,
    NotDxgiSurface,
}

/// Maximum number of DXVA array-slice input views cached per active clip/enumerator.
const MAX_CACHED_PREVIEW_INPUT_VIEWS: usize = 32;

/// Hardware D3D11 + DXVA2/D3D11VA pipeline for smooth 1440p/4K preview decoding and GPU
/// `NV12 -> RGBA (<= 1280x720)` downscale + color conversion via `ID3D11VideoProcessor`.
/// Supports two paths with seamless runtime fallback:
/// 1. **Zero-Copy VRAM path (`shared_slots`):** `VideoProcessorBlt` writes directly into a 3-slot
///    `DXGI_FORMAT_B8G8R8A8_UNORM` (`D3D11_RESOURCE_MISC_SHARED`) pool governed by an explicit
///    4-state machine + `ID3D11Query(D3D11_QUERY_EVENT)` for `WGL_NV_DX_interop2` OpenGL blitting.
/// 2. **Automatic Fallback (`staging_ring`):** 3-slot async `D3D11_USAGE_STAGING` ring reading back
///    textures submitted 2 frames earlier with zero GPU stall.
struct PreviewGpuPipeline {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    dxgi_manager: IMFDXGIDeviceManager,
    adapter_luid: SharedAdapterLuid,
    enumerator: Option<ID3D11VideoProcessorEnumerator>,
    processor: Option<ID3D11VideoProcessor>,
    out_tex: Option<ID3D11Texture2D>,
    out_view: Option<ID3D11VideoProcessorOutputView>,
    /// Cached DXVA input views keyed by `(raw_tex_ptr, subresource_idx)` for the current clip &
    /// enumerator; deterministically cleared with `ClearState() + Flush()` on clip switch, media
    /// type change, processor rebuild, or `DXGI_ERROR_DEVICE_REMOVED`.
    cached_input_views: Vec<((usize, u32), ID3D11VideoProcessorInputView)>,
    shared_pool_state: Arc<SharedVramPoolState>,
    shared_slots: Vec<SharedVramSlot>,
    shared_handles: [usize; SHARED_VRAM_SLOTS],
    shared_init_warned: bool,
    staging_ring: Vec<StagingSlot>,
    staging_write_idx: usize,
    out_format: DXGI_FORMAT,
    cfg_src_tex_w: u32,
    cfg_src_tex_h: u32,
    cfg_vis_w: u32,
    cfg_vis_h: u32,
    cfg_out_w: u32,
    cfg_out_h: u32,
    cfg_full_range: bool,
    frame_index: u32,
}

impl PreviewGpuPipeline {
    fn new() -> Result<Self> {
        let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device_opt: Option<ID3D11Device> = None;
        let mut context_opt: Option<ID3D11DeviceContext> = None;
        let mut selected = D3D_FEATURE_LEVEL::default();
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

        unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device_opt),
                Some(&mut selected),
                Some(&mut context_opt),
            )
            .context("D3D11CreateDevice(preview DXVA) failed")?;
        }

        let device = device_opt.context("D3D11CreateDevice returned null device")?;
        let context = context_opt.context("D3D11CreateDevice returned null context")?;

        if let Ok(mt) = device.cast::<ID3D11Multithread>() {
            unsafe {
                let _ = mt.SetMultithreadProtected(true);
            }
        }

        let video_device: ID3D11VideoDevice = device
            .cast()
            .context("QueryInterface(ID3D11VideoDevice) failed")?;
        let video_context: ID3D11VideoContext = context
            .cast()
            .context("QueryInterface(ID3D11VideoContext) failed")?;

        let mut reset_token = 0u32;
        let mut manager_opt: Option<IMFDXGIDeviceManager> = None;
        unsafe {
            MFCreateDXGIDeviceManager(&mut reset_token, &mut manager_opt)
                .context("MFCreateDXGIDeviceManager(preview) failed")?;
        }
        let dxgi_manager = manager_opt.context("MFCreateDXGIDeviceManager returned None")?;
        unsafe {
            dxgi_manager
                .ResetDevice(&device, reset_token)
                .context("IMFDXGIDeviceManager::ResetDevice(preview) failed")?;
        }

        let adapter_luid = unsafe {
            device
                .cast::<IDXGIDevice>()
                .and_then(|dxgi_dev| dxgi_dev.GetAdapter())
                .and_then(|adapter: IDXGIAdapter| adapter.GetDesc())
                .map(|desc| SharedAdapterLuid {
                    low_part: desc.AdapterLuid.LowPart,
                    high_part: desc.AdapterLuid.HighPart,
                })
                .unwrap_or_default()
        };

        Ok(Self {
            device,
            context,
            video_device,
            video_context,
            dxgi_manager,
            adapter_luid,
            enumerator: None,
            processor: None,
            out_tex: None,
            out_view: None,
            cached_input_views: Vec::with_capacity(16),
            shared_pool_state: SharedVramPoolState::new(),
            shared_slots: Vec::new(),
            shared_handles: [0; SHARED_VRAM_SLOTS],
            shared_init_warned: false,
            staging_ring: Vec::new(),
            staging_write_idx: 0,
            out_format: DXGI_FORMAT_R8G8B8A8_UNORM,
            cfg_src_tex_w: 0,
            cfg_src_tex_h: 0,
            cfg_vis_w: 0,
            cfg_vis_h: 0,
            cfg_out_w: 0,
            cfg_out_h: 0,
            cfg_full_range: false,
            frame_index: 0,
        })
    }

    /// Drops all cached `ID3D11VideoProcessorInputView` handles and flushes the D3D11 context so
    /// no references to DXVA decoder surfaces remain bound in the pipeline.
    fn clear_input_view_cache(&mut self) {
        self.cached_input_views.clear();
        unsafe {
            self.context.ClearState();
            self.context.Flush();
        }
    }

    /// Deterministically releases all VideoProcessor views, shared VRAM textures, staging textures,
    /// and cached DXVA input views after unbinding and flushing D3D11 pipeline state.
    fn release_processor_resources(&mut self) {
        self.shared_pool_state.bump_generation_and_reset();
        self.cached_input_views.clear();
        unsafe {
            self.context.ClearState();
            self.context.Flush();
        }
        self.shared_slots.clear();
        self.shared_handles = [0; SHARED_VRAM_SLOTS];
        self.out_view = None;
        self.out_tex = None;
        self.staging_ring.clear();
        self.staging_write_idx = 0;
        self.processor = None;
        self.enumerator = None;
    }

    fn create_shared_vram_slots(
        device: &ID3D11Device,
        video_device: &ID3D11VideoDevice,
        enumerator: &ID3D11VideoProcessorEnumerator,
        out_w: u32,
        out_h: u32,
    ) -> Result<(Vec<SharedVramSlot>, [usize; SHARED_VRAM_SLOTS])> {
        let shared_desc = D3D11_TEXTURE2D_DESC {
            Width: out_w,
            Height: out_h,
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
            MiscFlags: D3D11_RESOURCE_MISC_SHARED.0 as u32,
        };
        let vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let query_desc = D3D11_QUERY_DESC {
            Query: D3D11_QUERY_EVENT,
            MiscFlags: 0,
        };

        let mut slots = Vec::with_capacity(SHARED_VRAM_SLOTS);
        let mut handles = [0usize; SHARED_VRAM_SLOTS];

        for slot_item in handles.iter_mut().take(SHARED_VRAM_SLOTS) {
            let mut tex_opt: Option<ID3D11Texture2D> = None;
            unsafe {
                device
                    .CreateTexture2D(&shared_desc, None, Some(&mut tex_opt))
                    .context("CreateTexture2D(preview shared VRAM slot) failed")?;
            }
            let tex = tex_opt.context("CreateTexture2D(preview shared VRAM slot) returned None")?;

            let dxgi_res: IDXGIResource = tex
                .cast()
                .context("QueryInterface(IDXGIResource) on shared preview texture failed")?;
            let handle = unsafe {
                dxgi_res
                    .GetSharedHandle()
                    .context("IDXGIResource::GetSharedHandle failed")?
            };
            if handle.is_invalid() || handle.0.is_null() {
                bail!("IDXGIResource::GetSharedHandle returned null handle");
            }
            let raw_handle = handle.0 as usize;

            let mut view_opt: Option<ID3D11VideoProcessorOutputView> = None;
            unsafe {
                video_device
                    .CreateVideoProcessorOutputView(&tex, enumerator, &vpov_desc, Some(&mut view_opt))
                    .context("CreateVideoProcessorOutputView(shared B8G8R8A8_UNORM) failed")?;
            }
            let view = view_opt.context("CreateVideoProcessorOutputView(shared) returned None")?;

            let mut query_opt: Option<ID3D11Query> = None;
            unsafe {
                device
                    .CreateQuery(&query_desc, Some(&mut query_opt))
                    .context("CreateQuery(D3D11_QUERY_EVENT) failed")?;
            }
            let query = query_opt.context("CreateQuery(D3D11_QUERY_EVENT) returned None")?;

            *slot_item = raw_handle;
            slots.push(SharedVramSlot {
                tex,
                view,
                query,
                shared_handle: raw_handle,
            });
        }

        Ok((slots, handles))
    }

    #[allow(clippy::too_many_arguments)]
    fn ensure_processor(
        &mut self,
        src_tex_w: u32,
        src_tex_h: u32,
        vis_w: u32,
        vis_h: u32,
        out_w: u32,
        out_h: u32,
        full_range: bool,
    ) -> Result<()> {
        if self.processor.is_some()
            && self.cfg_src_tex_w == src_tex_w
            && self.cfg_src_tex_h == src_tex_h
            && self.cfg_vis_w == vis_w
            && self.cfg_vis_h == vis_h
            && self.cfg_out_w == out_w
            && self.cfg_out_h == out_h
            && self.cfg_full_range == full_range
        {
            return Ok(());
        }

        self.release_processor_resources();

        let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: src_tex_w,
            InputHeight: src_tex_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };

        let enumerator = unsafe {
            self.video_device
                .CreateVideoProcessorEnumerator(&content_desc)
                .context("CreateVideoProcessorEnumerator(preview) failed")?
        };
        let processor = unsafe {
            self.video_device
                .CreateVideoProcessor(&enumerator, 0)
                .context("CreateVideoProcessor(preview) failed")?
        };

        // Prefer R8G8B8A8_UNORM directly so CPU readback needs zero R/B byte-swapping;
        // fall back cleanly to B8G8R8A8_UNORM if a GPU VideoProcessor only outputs BGRA.
        let mut chosen_fmt = DXGI_FORMAT_R8G8B8A8_UNORM;
        let mut created: Option<(ID3D11Texture2D, ID3D11VideoProcessorOutputView)> = None;
        for fmt in [DXGI_FORMAT_R8G8B8A8_UNORM, DXGI_FORMAT_B8G8R8A8_UNORM] {
            let desc = D3D11_TEXTURE2D_DESC {
                Width: out_w,
                Height: out_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: fmt,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut tex_opt: Option<ID3D11Texture2D> = None;
            if unsafe { self.device.CreateTexture2D(&desc, None, Some(&mut tex_opt)) }.is_err() {
                continue;
            }
            let Some(tex) = tex_opt else {
                continue;
            };
            let vpov_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut view_opt: Option<ID3D11VideoProcessorOutputView> = None;
            if unsafe {
                self.video_device.CreateVideoProcessorOutputView(
                    &tex,
                    &enumerator,
                    &vpov_desc,
                    Some(&mut view_opt),
                )
            }
            .is_ok()
            {
                if let Some(view) = view_opt {
                    chosen_fmt = fmt;
                    created = Some((tex, view));
                    break;
                }
            }
        }

        let (out_tex, out_view) =
            created.context("Failed to create GPU preview VideoProcessor output view")?;

        let staging_desc = D3D11_TEXTURE2D_DESC {
            Width: out_w,
            Height: out_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: chosen_fmt,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_STAGING,
            BindFlags: 0,
            CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
            MiscFlags: 0,
        };
        let mut staging_ring = Vec::with_capacity(STAGING_RING_SIZE);
        for _ in 0..STAGING_RING_SIZE {
            let mut staging_opt: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging_opt))
                    .context("CreateTexture2D(preview staging ring) failed")?;
            }
            let tex = staging_opt.context("CreateTexture2D(staging) returned None")?;
            staging_ring.push(StagingSlot {
                tex,
                pending_pts: None,
                out_w,
                out_h,
            });
        }

        let src_rect = RECT {
            left: 0,
            top: 0,
            right: vis_w.min(src_tex_w) as i32,
            bottom: vis_h.min(src_tex_h) as i32,
        };
        let dst_rect = RECT {
            left: 0,
            top: 0,
            right: out_w as i32,
            bottom: out_h as i32,
        };

        unsafe {
            self.video_context
                .VideoProcessorSetStreamFrameFormat(&processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            self.video_context
                .VideoProcessorSetStreamSourceRect(&processor, 0, true, Some(&src_rect));
            self.video_context
                .VideoProcessorSetStreamDestRect(&processor, 0, true, Some(&dst_rect));
            self.video_context
                .VideoProcessorSetOutputTargetRect(&processor, true, Some(&dst_rect));
            self.video_context
                .VideoProcessorSetStreamAutoProcessingMode(&processor, 0, false);

            if let Ok(vc1) = self.video_context.cast::<ID3D11VideoContext1>() {
                let in_cs = if full_range {
                    DXGI_COLOR_SPACE_YCBCR_FULL_G22_LEFT_P709
                } else {
                    DXGI_COLOR_SPACE_YCBCR_STUDIO_G22_LEFT_P709
                };
                vc1.VideoProcessorSetStreamColorSpace1(&processor, 0, in_cs);
                vc1.VideoProcessorSetOutputColorSpace1(
                    &processor,
                    DXGI_COLOR_SPACE_RGB_FULL_G22_NONE_P709,
                );
            } else {
                let nom_range = if full_range { 2u32 } else { 1u32 };
                // Input: YCbCr BT.709 (YCbCr_Matrix=1 at bit 2, Nominal_Range at bits 4..5)
                let in_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (nom_range << 4),
                };
                // Output: Full-range 0-255 RGB BT.709
                let out_cs = D3D11_VIDEO_PROCESSOR_COLOR_SPACE {
                    _bitfield: (1 << 2) | (2 << 4),
                };
                self.video_context
                    .VideoProcessorSetStreamColorSpace(&processor, 0, &in_cs);
                self.video_context
                    .VideoProcessorSetOutputColorSpace(&processor, &out_cs);
            }
        }

        let (shared_slots, shared_handles) = match Self::create_shared_vram_slots(
            &self.device,
            &self.video_device,
            &enumerator,
            out_w,
            out_h,
        ) {
            Ok(pair) => {
                self.shared_pool_state.bump_generation_and_reset();
                pair
            }
            Err(err) => {
                if !self.shared_init_warned {
                    self.shared_init_warned = true;
                    warn!(
                        error = %err,
                        "Shared VRAM output surfaces unavailable on this GPU; using 3-slot staging_ring fallback"
                    );
                }
                (Vec::new(), [0; SHARED_VRAM_SLOTS])
            }
        };

        self.enumerator = Some(enumerator);
        self.processor = Some(processor);
        self.out_tex = Some(out_tex);
        self.out_view = Some(out_view);
        self.shared_slots = shared_slots;
        self.shared_handles = shared_handles;
        self.staging_ring = staging_ring;
        self.staging_write_idx = 0;
        self.out_format = chosen_fmt;
        self.cfg_src_tex_w = src_tex_w;
        self.cfg_src_tex_h = src_tex_h;
        self.cfg_vis_w = vis_w;
        self.cfg_vis_h = vis_h;
        self.cfg_out_w = out_w;
        self.cfg_out_h = out_h;
        self.cfg_full_range = full_range;
        Ok(())
    }

    fn reset_staging_ring(&mut self) {
        for slot in &mut self.staging_ring {
            slot.pending_pts = None;
        }
        self.staging_write_idx = 0;
    }

    /// Waits briefly for any `GpuInFlight` shared VRAM slots to retire on the GPU and transitions
    /// them back to `SlotState::Free` without disturbing any slot currently in `UiPresenting`.
    fn reset_shared_in_flight(&mut self) {
        if self.shared_slots.len() != SHARED_VRAM_SLOTS {
            return;
        }
        let generation = self.shared_pool_state.generation();
        let in_flight = self.shared_pool_state.in_flight_ordered(generation);
        if in_flight.is_empty() {
            return;
        }
        unsafe {
            self.context.Flush();
        }
        let deadline = Instant::now() + Duration::from_millis(25);
        for (slot_idx, _, _) in in_flight {
            while Instant::now() < deadline {
                match is_d3d11_event_query_complete(
                    &self.context,
                    &self.shared_slots[slot_idx].query,
                    0,
                ) {
                    Ok(true) | Err(_) => break,
                    Ok(false) => std::thread::sleep(Duration::from_micros(200)),
                }
            }
            self.shared_pool_state
                .discard_in_flight(slot_idx, generation);
        }
    }

    fn reset_all_rings(&mut self) {
        self.reset_staging_ring();
        self.reset_shared_in_flight();
    }

    fn has_free_shared_slot(&self) -> bool {
        if self.shared_slots.len() != SHARED_VRAM_SLOTS {
            return true;
        }
        self.shared_pool_state.find_free_slot().is_some()
    }

    fn make_shared_lease(&self, slot_idx: usize, generation: u64) -> SharedSlotLease {
        SharedSlotLease {
            pool: Arc::clone(&self.shared_pool_state),
            slot_idx,
            generation,
            shared_handle: self.shared_slots[slot_idx].shared_handle,
            all_slot_handles: self.shared_handles,
            adapter_luid: self.adapter_luid,
            width: self.cfg_out_w,
            height: self.cfg_out_h,
        }
    }

    /// Non-blocking poll (or bounded wait when `wait_all == true`) promoting GPU-finished
    /// `GpuInFlight` slots to `QueuedForUi` in strict FIFO submission order.
    fn collect_completed_shared_frames(&mut self, wait_all: bool) -> Result<Vec<DecodedSharedFrame>> {
        let mut ready = Vec::new();
        if self.shared_slots.len() != SHARED_VRAM_SLOTS {
            return Ok(ready);
        }
        let generation = self.shared_pool_state.generation();
        let in_flight = self.shared_pool_state.in_flight_ordered(generation);
        if in_flight.is_empty() {
            return Ok(ready);
        }
        if wait_all {
            unsafe {
                self.context.Flush();
            }
        }
        let deadline = Instant::now() + Duration::from_millis(45);
        for (slot_idx, _, _) in in_flight {
            let query = &self.shared_slots[slot_idx].query;
            let done = if wait_all {
                let mut completed = false;
                while Instant::now() < deadline {
                    if is_d3d11_event_query_complete(&self.context, query, 0)? {
                        completed = true;
                        break;
                    }
                    std::thread::sleep(Duration::from_micros(200));
                }
                completed
            } else {
                is_d3d11_event_query_complete(
                    &self.context,
                    query,
                    D3D11_ASYNC_GETDATA_DONOTFLUSH.0 as u32,
                )?
            };

            if done {
                if let Some(pts_secs) = self
                    .shared_pool_state
                    .promote_to_queued(slot_idx, generation)
                {
                    ready.push(DecodedSharedFrame {
                        width: self.cfg_out_w,
                        height: self.cfg_out_h,
                        lease: self.make_shared_lease(slot_idx, generation),
                        pts_secs,
                    });
                }
            } else if !wait_all {
                // Preserve strict FIFO PTS ordering: stop at the first still-running slot.
                break;
            } else {
                // Timed out waiting for GPU event query: discard safely so we never hang.
                self.shared_pool_state
                    .discard_in_flight(slot_idx, generation);
            }
        }
        Ok(ready)
    }

    /// Zero-copy GPU conversion path: `VideoProcessorBlt` writes `DXGI_FORMAT_B8G8R8A8_UNORM`
    /// (`<= max_width`, BT.709 gamma 0..255) directly into a `SlotState::Free` shared VRAM texture,
    /// signals `ID3D11Query(D3D11_QUERY_EVENT)`, and promotes completed slots to `QueuedForUi`.
    #[allow(clippy::too_many_arguments)]
    fn try_convert_sample_zero_copy(
        &mut self,
        sample: &IMFSample,
        pts_secs: f64,
        vis_w: u32,
        vis_h: u32,
        full_range: bool,
        max_width: u32,
        sync_readback: bool,
        evict_oldest_queued: &mut dyn FnMut() -> bool,
    ) -> Result<GpuZeroCopyOutcome> {
        if let Err(removed_err) = unsafe { self.device.GetDeviceRemovedReason() } {
            self.release_processor_resources();
            return Err(removed_err).context("D3D11 preview device removed/reset");
        }

        let buf = match unsafe { sample.GetBufferByIndex(0) } {
            Ok(b) => b,
            Err(_) => return Ok(GpuZeroCopyOutcome::NotDxgiSurface),
        };
        let Ok(dxgi_buf) = buf.cast::<IMFDXGIBuffer>() else {
            return Ok(GpuZeroCopyOutcome::NotDxgiSurface);
        };
        let mut raw_tex: *mut std::ffi::c_void = std::ptr::null_mut();
        unsafe {
            dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw_tex)?;
        }
        if raw_tex.is_null() {
            return Ok(GpuZeroCopyOutcome::NotDxgiSurface);
        }
        let src_tex: ID3D11Texture2D = unsafe { ID3D11Texture2D::from_raw(raw_tex) };
        let subresource_idx = unsafe { dxgi_buf.GetSubresourceIndex().unwrap_or(0) };

        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut src_desc) };
        if src_desc.Width < 2 || src_desc.Height < 2 {
            return Ok(GpuZeroCopyOutcome::NotDxgiSurface);
        }

        let eff_w = vis_w.clamp(2, src_desc.Width);
        let eff_h = vis_h.clamp(2, src_desc.Height);
        let (out_w, out_h) = compute_downscale_size(eff_w, eff_h, max_width);
        let out_w = (out_w.max(2)) & !1;
        let out_h = (out_h.max(2)) & !1;

        if let Err(err) = self.ensure_processor(
            src_desc.Width,
            src_desc.Height,
            eff_w,
            eff_h,
            out_w,
            out_h,
            full_range,
        ) {
            self.release_processor_resources();
            return Err(err);
        }

        if self.shared_slots.len() != SHARED_VRAM_SLOTS {
            return Ok(GpuZeroCopyOutcome::FallbackToStaging);
        }

        if sync_readback {
            self.reset_all_rings();
        }

        // 1. Promote any previously submitted `GpuInFlight` frames that have already finished on GPU.
        let mut ready_frames = self.collect_completed_shared_frames(false)?;

        // 2. Acquire a `SlotState::Free` slot (never writing over `GpuInFlight`, `QueuedForUi`, or `UiPresenting`).
        let mut free_slot = self.shared_pool_state.find_free_slot();
        if free_slot.is_none() {
            // Wait up to 8 ms for an older `GpuInFlight` query to complete first.
            let wait_deadline = Instant::now() + Duration::from_millis(8);
            while free_slot.is_none() && Instant::now() < wait_deadline {
                let newly_ready = self.collect_completed_shared_frames(false)?;
                ready_frames.extend(newly_ready);
                free_slot = self.shared_pool_state.find_free_slot();
                if free_slot.is_none() {
                    // Reclaim the oldest `QueuedForUi` lease from `frame_queue` or local `ready_frames`.
                    if !evict_oldest_queued() {
                        if !ready_frames.is_empty() {
                            ready_frames.remove(0);
                        } else {
                            std::thread::sleep(Duration::from_micros(250));
                        }
                    }
                    free_slot = self.shared_pool_state.find_free_slot();
                }
            }
        }
        let Some((slot_idx, generation)) = free_slot else {
            warn!("Zero-copy 3-slot VRAM pool stayed saturated for 8 ms; falling back to staging_ring");
            return Ok(GpuZeroCopyOutcome::FallbackToStaging);
        };

        let cache_key = (raw_tex as usize, subresource_idx);
        let in_view = if let Some((_, view)) = self
            .cached_input_views
            .iter()
            .find(|(k, _)| *k == cache_key)
        {
            view.clone()
        } else {
            let enumerator = self.enumerator.as_ref().context("Missing VP enumerator")?;
            let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: subresource_idx,
                    },
                },
            };
            let mut in_view_opt = None;
            if let Err(err) = unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    &src_tex,
                    enumerator,
                    &vpiv_desc,
                    Some(&mut in_view_opt),
                )
            } {
                if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                    self.release_processor_resources();
                }
                return Err(err).context("CreateVideoProcessorInputView(preview zero-copy) failed");
            }
            let created_view = in_view_opt.context("CreateVideoProcessorInputView returned None")?;
            if self.cached_input_views.len() >= MAX_CACHED_PREVIEW_INPUT_VIEWS {
                self.cached_input_views.clear();
            }
            self.cached_input_views
                .push((cache_key, created_view.clone()));
            created_view
        };

        let processor = self.processor.as_ref().context("Missing VideoProcessor")?;
        let target_view = &self.shared_slots[slot_idx].view;
        let target_query = &self.shared_slots[slot_idx].query;

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
            ..Default::default()
        };
        let blt_res = unsafe {
            self.video_context.VideoProcessorBlt(
                processor,
                target_view,
                self.frame_index,
                std::slice::from_ref(&stream),
            )
        };
        let mut stream = stream;
        unsafe {
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurfaceRight);
        }
        if let Err(err) = blt_res {
            if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                self.release_processor_resources();
            }
            return Err(err).context("VideoProcessorBlt(preview shared VRAM) failed");
        }
        self.frame_index = self.frame_index.wrapping_add(1);

        unsafe {
            self.context.End(target_query);
            self.context.Flush();
        }
        if !self
            .shared_pool_state
            .mark_in_flight(slot_idx, generation, pts_secs)
        {
            return Ok(GpuZeroCopyOutcome::FallbackToStaging);
        }

        let newly_completed = self.collect_completed_shared_frames(sync_readback)?;
        ready_frames.extend(newly_completed);

        if sync_readback && ready_frames.is_empty() {
            // GPU event query timed out during sync readback: fall back safely to staging_ring.
            return Ok(GpuZeroCopyOutcome::FallbackToStaging);
        }

        if ready_frames.is_empty() {
            Ok(GpuZeroCopyOutcome::Priming)
        } else {
            Ok(GpuZeroCopyOutcome::Frames(ready_frames))
        }
    }

    fn readback_staging_slot(&mut self, slot_idx: usize, mut rgba: Vec<u8>) -> Result<(Vec<u8>, u32, u32)> {
        let slot = &self.staging_ring[slot_idx];
        let out_w = slot.out_w;
        let out_h = slot.out_h;
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(&slot.tex, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .context("ID3D11DeviceContext::Map(preview staging) failed")?;
        }

        let ow = out_w as usize;
        let oh = out_h as usize;
        let row_bytes = ow * 4;
        let pitch = mapped.RowPitch as usize;
        rgba.resize(ow * oh * 4, 0);

        if !mapped.pData.is_null() && pitch >= row_bytes {
            let src_slice =
                unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, pitch * oh) };
            if self.out_format == DXGI_FORMAT_R8G8B8A8_UNORM {
                if pitch == row_bytes {
                    rgba.copy_from_slice(&src_slice[..row_bytes * oh]);
                } else {
                    for y in 0..oh {
                        let s0 = y * pitch;
                        let d0 = y * row_bytes;
                        rgba[d0..d0 + row_bytes].copy_from_slice(&src_slice[s0..s0 + row_bytes]);
                    }
                }
            } else {
                for y in 0..oh {
                    let src_row = &src_slice[y * pitch..y * pitch + row_bytes];
                    let dst_row = &mut rgba[y * row_bytes..(y + 1) * row_bytes];
                    for (sp, dp) in src_row.chunks_exact(4).zip(dst_row.chunks_exact_mut(4)) {
                        dp[0] = sp[2];
                        dp[1] = sp[1];
                        dp[2] = sp[0];
                        dp[3] = 255;
                    }
                }
            }
        }

        unsafe {
            self.context.Unmap(&slot.tex, 0);
        }
        Ok((rgba, out_w, out_h))
    }

    /// Drains any remaining frames queued inside the 3-slot staging ring in FIFO order at EOS.
    fn drain_staging_ring(&mut self, take_buf: impl Fn() -> Vec<u8>) -> Vec<DecodedRgbaFrame> {
        let mut out = Vec::new();
        let n = self.staging_ring.len();
        if n == 0 {
            return out;
        }
        for offset in 0..n {
            let idx = (self.staging_write_idx + offset) % n;
            if let Some(pts_secs) = self.staging_ring[idx].pending_pts.take() {
                if let Ok((rgba, width, height)) = self.readback_staging_slot(idx, take_buf()) {
                    out.push(DecodedRgbaFrame {
                        width,
                        height,
                        rgba,
                        pts_secs,
                    });
                }
            }
        }
        self.staging_write_idx = 0;
        out
    }

    /// Converts a DXVA hardware-decoded `IMFSample` directly in VRAM via `ID3D11VideoProcessor`
    /// to `<= max_width` RGBA and copies into the 3-slot `staging_ring`.
    /// - When `sync_readback == false` (active playback): copies into slot `write_idx`, flushes
    ///   asynchronously, and maps the oldest slot submitted 2 frames ago (zero GPU stall!).
    /// - When `sync_readback == true` (first frame / seek): reads back immediately.
    #[allow(clippy::too_many_arguments)]
    fn try_convert_sample_to_rgba(
        &mut self,
        sample: &IMFSample,
        pts_secs: f64,
        vis_w: u32,
        vis_h: u32,
        full_range: bool,
        max_width: u32,
        rgba: Vec<u8>,
        sync_readback: bool,
    ) -> Result<GpuConvertOutcome> {
        if let Err(removed_err) = unsafe { self.device.GetDeviceRemovedReason() } {
            self.release_processor_resources();
            return Err(removed_err).context("D3D11 preview device removed/reset");
        }

        let buf = match unsafe { sample.GetBufferByIndex(0) } {
            Ok(b) => b,
            Err(_) => return Ok(GpuConvertOutcome::NotDxgiSurface(rgba)),
        };
        let Ok(dxgi_buf) = buf.cast::<IMFDXGIBuffer>() else {
            return Ok(GpuConvertOutcome::NotDxgiSurface(rgba));
        };
        let mut raw_tex: *mut std::ffi::c_void = std::ptr::null_mut();
        unsafe {
            dxgi_buf.GetResource(&ID3D11Texture2D::IID, &mut raw_tex)?;
        }
        if raw_tex.is_null() {
            return Ok(GpuConvertOutcome::NotDxgiSurface(rgba));
        }
        let src_tex: ID3D11Texture2D = unsafe { ID3D11Texture2D::from_raw(raw_tex) };
        let subresource_idx = unsafe { dxgi_buf.GetSubresourceIndex().unwrap_or(0) };

        let mut src_desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { src_tex.GetDesc(&mut src_desc) };
        if src_desc.Width < 2 || src_desc.Height < 2 {
            return Ok(GpuConvertOutcome::NotDxgiSurface(rgba));
        }

        let eff_w = vis_w.clamp(2, src_desc.Width);
        let eff_h = vis_h.clamp(2, src_desc.Height);
        let (out_w, out_h) = compute_downscale_size(eff_w, eff_h, max_width);
        let out_w = (out_w.max(2)) & !1;
        let out_h = (out_h.max(2)) & !1;

        if let Err(err) = self.ensure_processor(
            src_desc.Width,
            src_desc.Height,
            eff_w,
            eff_h,
            out_w,
            out_h,
            full_range,
        ) {
            self.release_processor_resources();
            return Err(err);
        }

        if sync_readback {
            self.reset_staging_ring();
        }

        let cache_key = (raw_tex as usize, subresource_idx);
        let in_view = if let Some((_, view)) = self
            .cached_input_views
            .iter()
            .find(|(k, _)| *k == cache_key)
        {
            view.clone()
        } else {
            let enumerator = self.enumerator.as_ref().context("Missing VP enumerator")?;
            let vpiv_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: subresource_idx,
                    },
                },
            };
            let mut in_view_opt = None;
            if let Err(err) = unsafe {
                self.video_device.CreateVideoProcessorInputView(
                    &src_tex,
                    enumerator,
                    &vpiv_desc,
                    Some(&mut in_view_opt),
                )
            } {
                if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                    self.release_processor_resources();
                }
                return Err(err).context("CreateVideoProcessorInputView(preview) failed");
            }
            let created_view = in_view_opt.context("CreateVideoProcessorInputView returned None")?;
            if self.cached_input_views.len() >= MAX_CACHED_PREVIEW_INPUT_VIEWS {
                self.cached_input_views.clear();
            }
            self.cached_input_views
                .push((cache_key, created_view.clone()));
            created_view
        };

        let processor = self.processor.as_ref().context("Missing VideoProcessor")?;
        let out_view = self.out_view.as_ref().context("Missing VP output view")?;
        let out_tex = self.out_tex.as_ref().context("Missing VP output tex")?;

        let stream = D3D11_VIDEO_PROCESSOR_STREAM {
            Enable: true.into(),
            pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
            ..Default::default()
        };
        let blt_res = unsafe {
            self.video_context.VideoProcessorBlt(
                processor,
                out_view,
                self.frame_index,
                std::slice::from_ref(&stream),
            )
        };
        let mut stream = stream;
        unsafe {
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurface);
            std::mem::ManuallyDrop::drop(&mut stream.pInputSurfaceRight);
        }
        if let Err(err) = blt_res {
            if unsafe { self.device.GetDeviceRemovedReason() }.is_err() {
                self.release_processor_resources();
            }
            return Err(err).context("VideoProcessorBlt(preview) failed");
        }
        self.frame_index = self.frame_index.wrapping_add(1);

        let write_idx = self.staging_write_idx;
        unsafe {
            self.context.CopyResource(&self.staging_ring[write_idx].tex, out_tex);
            // Flush asynchronously so GPU starts the DMA transfer immediately while CPU continues.
            self.context.Flush();
        }
        self.staging_ring[write_idx].pending_pts = Some(pts_secs);
        self.staging_write_idx = (write_idx + 1) % self.staging_ring.len();

        let read_idx = if sync_readback {
            write_idx
        } else {
            self.staging_write_idx
        };
        if let Some(ready_pts) = self.staging_ring[read_idx].pending_pts.take() {
            let (out_rgba, rw, rh) = self.readback_staging_slot(read_idx, rgba)?;
            Ok(GpuConvertOutcome::Frame {
                rgba: out_rgba,
                width: rw,
                height: rh,
                pts_secs: ready_pts,
            })
        } else {
            Ok(GpuConvertOutcome::Priming)
        }
    }
}

impl Drop for PreviewGpuPipeline {
    fn drop(&mut self) {
        self.release_processor_resources();
    }
}

struct OpenedReader {
    // Field drop order matters: `reader` MUST drop BEFORE `gpu` so DXVA releases VRAM surfaces
    // while `ID3D11Device` and `IMFDXGIDeviceManager` are still alive!
    reader: IMFSourceReader,
    gpu: Option<PreviewGpuPipeline>,
    hw_decode_active: bool,
    width: u32,
    height: u32,
    stride: i32,
    is_nv12: bool,
    is_full_range: bool,
    duration_secs: f64,
}

impl Drop for OpenedReader {
    fn drop(&mut self) {
        // Release cached VideoProcessor input views and flush D3D11 state BEFORE `reader` drops so
        // no DXVA decoder surface reference outlives the IMFSourceReader!
        if let Some(ref mut gpu) = self.gpu {
            gpu.clear_input_view_cache();
        }
    }
}

fn open_video_reader(path: &Path) -> Result<OpenedReader> {
    open_video_reader_opts(path, false)
}

fn open_video_reader_hw(path: &Path) -> Result<OpenedReader> {
    open_video_reader_opts(path, true)
}

fn open_video_reader_opts(path: &Path, prefer_hw_dxva: bool) -> Result<OpenedReader> {
    if !path.exists() {
        bail!("Файл не найден: {}", path.display());
    }

    let url = HSTRING::from(path.as_os_str());

    // 1. Hardware DXVA path (`MF_SOURCE_READER_D3D_MANAGER` + `MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS`):
    //    decodes 1440p/4K AV1/HEVC/H.264 on GPU instead of CPU (~0.5 ms vs 21 ms per frame!).
    if prefer_hw_dxva {
        match PreviewGpuPipeline::new() {
            Ok(gpu) => {
                if let Ok(opened) = open_reader_with_dxva(&url, gpu) {
                    return Ok(opened);
                }
                warn!(
                    path = %path.display(),
                    "DXVA hardware preview reader unavailable for this clip; falling back to CPU decoder"
                );
            }
            Err(err) => {
                warn!(error = %err, "Could not initialize D3D11 DXVA device for preview; falling back to CPU");
            }
        }
    }

    // 2. Software / generic Media Foundation path (fallback or single-frame thumbnails).
    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe {
        MFCreateAttributes(&mut attrs_opt, 2).context("MFCreateAttributes failed")?;
    }
    let attrs = attrs_opt.context("MFCreateAttributes returned None")?;
    unsafe {
        let _ = attrs.SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1);
        let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
    }

    let reader = unsafe {
        MFCreateSourceReaderFromURL(&url, &attrs)
            .with_context(|| format!("MFCreateSourceReaderFromURL failed for {}", path.display()))?
    };

    let is_nv12 = configure_reader_video_stream(&reader)?;
    let (width, height, stride, is_full_range) = query_reader_geometry(&reader, is_nv12)?;
    let duration_secs = query_reader_duration_secs(&reader);

    Ok(OpenedReader {
        reader,
        gpu: None,
        hw_decode_active: false,
        width,
        height,
        stride,
        is_nv12,
        is_full_range,
        duration_secs,
    })
}

fn open_reader_with_dxva(url: &HSTRING, gpu: PreviewGpuPipeline) -> Result<OpenedReader> {
    let mut attrs_opt: Option<IMFAttributes> = None;
    unsafe {
        MFCreateAttributes(&mut attrs_opt, 2).context("MFCreateAttributes(DXVA) failed")?;
    }
    let attrs = attrs_opt.context("MFCreateAttributes(DXVA) returned None")?;
    unsafe {
        attrs
            .SetUnknown(&MF_SOURCE_READER_D3D_MANAGER, &gpu.dxgi_manager)
            .context("Failed to bind MF_SOURCE_READER_D3D_MANAGER")?;
        let _ = attrs.SetUINT32(&MF_READWRITE_ENABLE_HARDWARE_TRANSFORMS, 1);
    }

    let reader = unsafe {
        MFCreateSourceReaderFromURL(url, &attrs)
            .context("MFCreateSourceReaderFromURL(DXVA) failed")?
    };

    // Request native NV12 so DXVA outputs D3D11 NV12 surfaces directly in VRAM without CPU copies.
    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .context("Failed to select video stream in DXVA IMFSourceReader")?;
        let nv12_type = MFCreateMediaType()?;
        nv12_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        nv12_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &nv12_type,
            )
            .context("DXVA IMFSourceReader rejected NV12 output")?;
    }

    let (width, height, stride, is_full_range) = query_reader_geometry(&reader, true)?;
    let duration_secs = query_reader_duration_secs(&reader);

    Ok(OpenedReader {
        reader,
        gpu: Some(gpu),
        hw_decode_active: true,
        width,
        height,
        stride,
        is_nv12: true,
        is_full_range,
        duration_secs,
    })
}

fn configure_reader_video_stream(reader: &IMFSourceReader) -> Result<bool> {
    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32, true)
            .context("Failed to select video stream in IMFSourceReader")?;

        let nv12_type = MFCreateMediaType().context("MFCreateMediaType failed")?;
        nv12_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        nv12_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12)?;
        if reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                None,
                &nv12_type,
            )
            .is_ok()
        {
            Ok(true)
        } else {
            let rgb_type = MFCreateMediaType().context("MFCreateMediaType failed")?;
            rgb_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
            rgb_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
            reader
                .SetCurrentMediaType(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    None,
                    &rgb_type,
                )
                .context("Failed to configure MFVideoFormat_RGB32 on IMFSourceReader")?;
            Ok(false)
        }
    }
}

fn query_reader_geometry(reader: &IMFSourceReader, is_nv12: bool) -> Result<(u32, u32, i32, bool)> {
    let mt = unsafe {
        reader
            .GetCurrentMediaType(MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32)
            .context("GetCurrentMediaType failed")?
    };
    let packed = unsafe { mt.GetUINT64(&MF_MT_FRAME_SIZE).context("Missing MF_MT_FRAME_SIZE")? };
    let width = (packed >> 32) as u32;
    let height = (packed & 0xFFFF_FFFF) as u32;
    if width == 0 || height == 0 {
        bail!("Invalid decoded video frame size: {width}x{height}");
    }
    let default_row = if is_nv12 { width } else { width * 4 } as i32;
    let stride = unsafe {
        mt.GetUINT32(&MF_MT_DEFAULT_STRIDE)
            .map(|v| v as i32)
            .unwrap_or(default_row)
    };
    let is_full_range = unsafe {
        mt.GetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE)
            .map(|r| r == MFNominalRange_0_255.0 as u32)
            .unwrap_or(false)
    };
    Ok((width, height, stride, is_full_range))
}

fn query_reader_duration_secs(reader: &IMFSourceReader) -> f64 {
    let pv = unsafe {
        reader.GetPresentationAttribute(
            MF_SOURCE_READER_MEDIASOURCE.0 as u32,
            &MF_PD_DURATION,
        )
    };
    let Ok(pv) = pv else {
        return 0.0;
    };
    if let Ok(hns) = i64::try_from(&pv) {
        if hns > 0 {
            return hns as f64 / 10_000_000.0;
        }
    }
    if let Ok(hns) = u64::try_from(&pv) {
        if hns > 0 {
            return hns as f64 / 10_000_000.0;
        }
    }
    0.0
}

fn seek_reader_secs(reader: &IMFSourceReader, secs: f64) -> Result<()> {
    let hns = (secs.max(0.0) * 10_000_000.0).round() as i64;
    let pv = PROPVARIANT::from(hns);
    unsafe {
        reader
            .SetCurrentPosition(&GUID::zeroed(), &pv)
            .context("IMFSourceReader::SetCurrentPosition failed")
    }
}

struct DecodedRgbaFrame {
    width: u32,
    height: u32,
    rgba: Vec<u8>,
    pts_secs: f64,
}

enum ReadFrameOutcome {
    Frame(DecodedRgbaFrame),
    EndOfStream,
}

enum RawSampleOutcome {
    Sample { sample: IMFSample, pts_secs: f64 },
    EndOfStream,
}

fn read_next_raw_sample(opened: &mut OpenedReader) -> Result<RawSampleOutcome> {
    for _ in 0..8 {
        let mut flags = 0u32;
        let mut timestamp_hns = 0i64;
        let mut sample_opt = None;

        unsafe {
            opened
                .reader
                .ReadSample(
                    MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut timestamp_hns),
                    Some(&mut sample_opt),
                )
                .context("IMFSourceReader::ReadSample failed")?;
        }

        if (flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32) != 0 {
            if let Some(ref mut gpu) = opened.gpu {
                gpu.clear_input_view_cache();
            }
            if let Ok((w, h, s, full)) = query_reader_geometry(&opened.reader, opened.is_nv12) {
                opened.width = w;
                opened.height = h;
                opened.stride = s;
                opened.is_full_range = full;
            }
        }

        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            return Ok(RawSampleOutcome::EndOfStream);
        }

        if let Some(sample) = sample_opt {
            return Ok(RawSampleOutcome::Sample {
                sample,
                pts_secs: (timestamp_hns.max(0) as f64) / 10_000_000.0,
            });
        }
    }

    Ok(RawSampleOutcome::EndOfStream)
}

fn decode_raw_sample_to_rgba_into(
    opened: &mut OpenedReader,
    sample: &IMFSample,
    pts_secs: f64,
    max_width: u32,
    rgba_buf: Vec<u8>,
    sync_readback: bool,
) -> Result<Option<(DecodedRgbaFrame, bool)>> {
    // Fast path: DXVA D3D11 surface -> GPU `ID3D11VideoProcessor` (`NV12 -> RGBA <= 1280x720`)
    // using a 3-slot async staging ring so `Map(D3D11_MAP_READ)` never stalls the GPU queue.
    if let Some(ref mut gpu) = opened.gpu {
        match gpu.try_convert_sample_to_rgba(
            sample,
            pts_secs,
            opened.width,
            opened.height,
            opened.is_full_range,
            max_width,
            rgba_buf,
            sync_readback,
        ) {
            Ok(GpuConvertOutcome::Frame {
                rgba,
                width: out_w,
                height: out_h,
                pts_secs: ready_pts,
            }) => {
                return Ok(Some((
                    DecodedRgbaFrame {
                        width: out_w,
                        height: out_h,
                        rgba,
                        pts_secs: ready_pts,
                    },
                    true,
                )));
            }
            Ok(GpuConvertOutcome::Priming) => {
                return Ok(None);
            }
            Ok(GpuConvertOutcome::NotDxgiSurface(returned_buf)) => {
                let buffer: IMFMediaBuffer = unsafe {
                    sample
                        .ConvertToContiguousBuffer()
                        .context("ConvertToContiguousBuffer failed")?
                };
                let (rgba, out_w, out_h) = if opened.is_nv12 {
                    extract_nv12_to_rgba(
                        &buffer,
                        opened.width,
                        opened.height,
                        opened.stride,
                        opened.is_full_range,
                        max_width,
                        returned_buf,
                    )?
                } else {
                    extract_rgba_from_buffer(
                        &buffer,
                        opened.width,
                        opened.height,
                        opened.stride,
                        max_width,
                        returned_buf,
                    )?
                };
                return Ok(Some((
                    DecodedRgbaFrame {
                        width: out_w,
                        height: out_h,
                        rgba,
                        pts_secs,
                    },
                    false,
                )));
            }
            Err(err) => {
                warn!(error = %err, "GPU VideoProcessor preview convert failed; falling back to CPU");
                opened.gpu = None;
                let buffer: IMFMediaBuffer = unsafe {
                    sample
                        .ConvertToContiguousBuffer()
                        .context("ConvertToContiguousBuffer failed")?
                };
                let (rgba, out_w, out_h) = if opened.is_nv12 {
                    extract_nv12_to_rgba(
                        &buffer,
                        opened.width,
                        opened.height,
                        opened.stride,
                        opened.is_full_range,
                        max_width,
                        Vec::new(),
                    )?
                } else {
                    extract_rgba_from_buffer(
                        &buffer,
                        opened.width,
                        opened.height,
                        opened.stride,
                        max_width,
                        Vec::new(),
                    )?
                };
                return Ok(Some((
                    DecodedRgbaFrame {
                        width: out_w,
                        height: out_h,
                        rgba,
                        pts_secs,
                    },
                    false,
                )));
            }
        }
    }

    let buffer: IMFMediaBuffer = unsafe {
        sample
            .ConvertToContiguousBuffer()
            .context("ConvertToContiguousBuffer failed")?
    };

    let (rgba, out_w, out_h) = if opened.is_nv12 {
        extract_nv12_to_rgba(
            &buffer,
            opened.width,
            opened.height,
            opened.stride,
            opened.is_full_range,
            max_width,
            rgba_buf,
        )?
    } else {
        extract_rgba_from_buffer(
            &buffer,
            opened.width,
            opened.height,
            opened.stride,
            max_width,
            rgba_buf,
        )?
    };

    Ok(Some((
        DecodedRgbaFrame {
            width: out_w,
            height: out_h,
            rgba,
            pts_secs,
        },
        false,
    )))
}

fn read_next_rgba_frame_into(
    opened: &mut OpenedReader,
    max_width: u32,
    rgba_buf: Vec<u8>,
) -> Result<ReadFrameOutcome> {
    match read_next_raw_sample(opened)? {
        RawSampleOutcome::Sample { sample, pts_secs } => {
            if let Some((frame, _)) = decode_raw_sample_to_rgba_into(
                opened, &sample, pts_secs, max_width, rgba_buf, true,
            )? {
                Ok(ReadFrameOutcome::Frame(frame))
            } else {
                Ok(ReadFrameOutcome::EndOfStream)
            }
        }
        RawSampleOutcome::EndOfStream => Ok(ReadFrameOutcome::EndOfStream),
    }
}

fn read_next_rgba_frame(
    opened: &mut OpenedReader,
    max_width: u32,
) -> Result<ReadFrameOutcome> {
    read_next_rgba_frame_into(opened, max_width, Vec::new())
}

#[inline(always)]
fn yuv_bt709_to_rgb(y_val: i32, u_val: i32, v_val: i32, full_range: bool) -> (u8, u8, u8) {
    let u = u_val - 128;
    let v = v_val - 128;
    if full_range {
        let r = y_val + ((403 * v + 128) >> 8);
        let g = y_val - ((48 * u + 120 * v + 128) >> 8);
        let b = y_val + ((475 * u + 128) >> 8);
        (
            r.clamp(0, 255) as u8,
            g.clamp(0, 255) as u8,
            b.clamp(0, 255) as u8,
        )
    } else {
        let c = (y_val - 16).max(0) * 298;
        let r = (c + 459 * v + 128) >> 8;
        let g = (c - 55 * u - 136 * v + 128) >> 8;
        let b = (c + 541 * u + 128) >> 8;
        (
            r.clamp(0, 255) as u8,
            g.clamp(0, 255) as u8,
            b.clamp(0, 255) as u8,
        )
    }
}

fn extract_nv12_to_rgba(
    buffer: &IMFMediaBuffer,
    width: u32,
    height: u32,
    default_stride: i32,
    full_range: bool,
    max_width: u32,
    mut rgba: Vec<u8>,
) -> Result<(Vec<u8>, u32, u32)> {
    let w = width as usize;
    let h = height as usize;
    let mut data_ptr = std::ptr::null_mut();
    let mut cur_len = 0u32;
    unsafe {
        buffer
            .Lock(&mut data_ptr, None, Some(&mut cur_len))
            .context("IMFMediaBuffer::Lock(NV12) failed")?;
    }

    let result = (|| -> Result<(Vec<u8>, u32, u32)> {
        if data_ptr.is_null() {
            bail!("NV12 buffer pointer was null");
        }
        let stride = default_stride.unsigned_abs().max(width) as usize;
        let y_size = stride.saturating_mul(h);
        let uv_h = h / 2;
        let needed = y_size.saturating_add(stride.saturating_mul(uv_h));
        if (cur_len as usize) < needed {
            bail!("NV12 buffer smaller than expected ({cur_len} < {needed})");
        }
        let raw = unsafe { std::slice::from_raw_parts(data_ptr as *const u8, cur_len as usize) };
        let y_plane = &raw[..y_size];
        let uv_plane = &raw[y_size..y_size + stride * uv_h];

        let (out_w, out_h) = compute_downscale_size(width, height, max_width);
        let ow = out_w as usize;
        let oh = out_h as usize;
        rgba.resize(ow * oh * 4, 0);

        // Ultra-fast 2x downscale path (2560x1440 NV12 -> 1280x720 RGBA):
        // NV12 chroma (UV) is ALREADY at 1280x720, so each output pixel reads 1 UV pair + 2x2 Y!
        if w == ow * 2 && h == oh * 2 {
            for dy in 0..oh {
                let y_row0 = &y_plane[(dy * 2) * stride..(dy * 2) * stride + w];
                let y_row1 = &y_plane[(dy * 2 + 1) * stride..(dy * 2 + 1) * stride + w];
                let uv_row = &uv_plane[dy * stride..dy * stride + w];
                let dst_row = &mut rgba[dy * ow * 4..(dy + 1) * ow * 4];
                for dx in 0..ow {
                    let sx = dx * 2;
                    let y_avg = (y_row0[sx] as i32
                        + y_row0[sx + 1] as i32
                        + y_row1[sx] as i32
                        + y_row1[sx + 1] as i32
                        + 2)
                        >> 2;
                    let u = uv_row[sx] as i32;
                    let v = uv_row[sx + 1] as i32;
                    let (r, g, b) = yuv_bt709_to_rgb(y_avg, u, v, full_range);
                    let di = dx * 4;
                    dst_row[di] = r;
                    dst_row[di + 1] = g;
                    dst_row[di + 2] = b;
                    dst_row[di + 3] = 255;
                }
            }
            return Ok((rgba, out_w, out_h));
        }

        // General 1:1 or downscaled NV12 -> RGBA path (handles 1080p, 4K, 4:3, etc.).
        let scale_x = ((w as u64) << 16) / (ow as u64);
        let scale_y = ((h as u64) << 16) / (oh as u64);
        let max_x = w.saturating_sub(1);
        let max_y = h.saturating_sub(1);
        let max_uv_y = uv_h.saturating_sub(1);

        for dy in 0..oh {
            let sy = if oh == h {
                dy
            } else {
                (((dy as u64 * scale_y) >> 16) as usize).min(max_y)
            };
            let uv_y = (sy >> 1).min(max_uv_y);
            let y_row = &y_plane[sy * stride..sy * stride + w];
            let uv_row = &uv_plane[uv_y * stride..uv_y * stride + w];
            let dst_row = &mut rgba[dy * ow * 4..(dy + 1) * ow * 4];
            for dx in 0..ow {
                let sx = if ow == w {
                    dx
                } else {
                    (((dx as u64 * scale_x) >> 16) as usize).min(max_x)
                };
                let uv_x = (sx & !1).min(w.saturating_sub(2));
                let (r, g, b) = yuv_bt709_to_rgb(
                    y_row[sx] as i32,
                    uv_row[uv_x] as i32,
                    uv_row[uv_x + 1] as i32,
                    full_range,
                );
                let di = dx * 4;
                dst_row[di] = r;
                dst_row[di + 1] = g;
                dst_row[di + 2] = b;
                dst_row[di + 3] = 255;
            }
        }
        Ok((rgba, out_w, out_h))
    })();

    unsafe {
        let _ = buffer.Unlock();
    }
    result
}

fn extract_rgba_from_buffer(
    buffer: &IMFMediaBuffer,
    width: u32,
    height: u32,
    default_stride: i32,
    max_width: u32,
    rgba_buf: Vec<u8>,
) -> Result<(Vec<u8>, u32, u32)> {
    let w = width as usize;
    let h = height as usize;

    // Prefer IMF2DBuffer::Lock2D when available because hardware decoders may return strided surfaces.
    if let Ok(buf2d) = buffer.cast::<IMF2DBuffer>() {
        let mut scanline0 = std::ptr::null_mut();
        let mut pitch = 0i32;
        if unsafe { buf2d.Lock2D(&mut scanline0, &mut pitch) }.is_ok() {
            let valid = !scanline0.is_null() && (pitch.unsigned_abs() as usize) >= w * 4;
            if valid {
                let result = convert_bgrx_2d_to_rgba(scanline0, pitch, w, h, max_width, rgba_buf);
                unsafe {
                    let _ = buf2d.Unlock2D();
                }
                return Ok(result);
            }
            unsafe {
                let _ = buf2d.Unlock2D();
            }
        }
    }

    let mut data_ptr = std::ptr::null_mut();
    let mut cur_len = 0u32;
    unsafe {
        buffer
            .Lock(&mut data_ptr, None, Some(&mut cur_len))
            .context("IMFMediaBuffer::Lock failed")?;
    }
    let result = if !data_ptr.is_null() && cur_len as usize >= w * h * 4 {
        let abs_stride = default_stride.unsigned_abs().max(width * 4) as usize;
        let top_down = default_stride >= 0;
        let raw = unsafe { std::slice::from_raw_parts(data_ptr as *const u8, cur_len as usize) };
        Ok(convert_bgrx_slice_to_rgba(
            raw,
            abs_stride,
            top_down,
            w,
            h,
            max_width,
            rgba_buf,
        ))
    } else {
        Err(anyhow::anyhow!("Decoded RGB32 buffer smaller than expected frame"))
    };
    unsafe {
        let _ = buffer.Unlock();
    }
    result
}

fn convert_bgrx_2d_to_rgba(
    scanline0: *const u8,
    pitch: i32,
    w: usize,
    h: usize,
    max_width: u32,
    mut rgba: Vec<u8>,
) -> (Vec<u8>, u32, u32) {
    let (out_w, out_h) = compute_downscale_size(w as u32, h as u32, max_width);
    let ow = out_w as usize;
    let oh = out_h as usize;
    rgba.resize(ow * oh * 4, 0);

    if ow == w && oh == h {
        for y in 0..h {
            let src_row = unsafe { scanline0.offset((y as isize) * (pitch as isize)) };
            let dst_row = &mut rgba[y * w * 4..(y + 1) * w * 4];
            for x in 0..w {
                let si = x * 4;
                dst_row[si] = unsafe { *src_row.add(si + 2) };
                dst_row[si + 1] = unsafe { *src_row.add(si + 1) };
                dst_row[si + 2] = unsafe { *src_row.add(si) };
                dst_row[si + 3] = 255;
            }
        }
        return (rgba, out_w, out_h);
    }

    // Ultra-fast exact 2x2 box-average path (e.g. 2560x1440 -> 1280x720): crisp text in < 0.7 ms!
    if w == ow * 2 && h == oh * 2 {
        for dy in 0..oh {
            let y0 = (dy * 2) as isize;
            let row0 = unsafe { scanline0.offset(y0 * (pitch as isize)) };
            let row1 = unsafe { scanline0.offset((y0 + 1) * (pitch as isize)) };
            let dst_row = &mut rgba[dy * ow * 4..(dy + 1) * ow * 4];
            for dx in 0..ow {
                let s0 = dx * 8;
                let s1 = s0 + 4;
                unsafe {
                    let b = (*row0.add(s0) as u32
                        + *row0.add(s1) as u32
                        + *row1.add(s0) as u32
                        + *row1.add(s1) as u32
                        + 2)
                        >> 2;
                    let g = (*row0.add(s0 + 1) as u32
                        + *row0.add(s1 + 1) as u32
                        + *row1.add(s0 + 1) as u32
                        + *row1.add(s1 + 1) as u32
                        + 2)
                        >> 2;
                    let r = (*row0.add(s0 + 2) as u32
                        + *row0.add(s1 + 2) as u32
                        + *row1.add(s0 + 2) as u32
                        + *row1.add(s1 + 2) as u32
                        + 2)
                        >> 2;
                    let di = dx * 4;
                    dst_row[di] = r as u8;
                    dst_row[di + 1] = g as u8;
                    dst_row[di + 2] = b as u8;
                    dst_row[di + 3] = 255;
                }
            }
        }
        return (rgba, out_w, out_h);
    }

    // Fast fixed-point bilinear downscale so 1440p/4K UI & code text stays crisp (no jagged drops).
    let scale_x = ((w as u64) << 16) / (ow as u64);
    let scale_y = ((h as u64) << 16) / (oh as u64);
    let max_x = w.saturating_sub(1);
    let max_y = h.saturating_sub(1);

    for dy in 0..oh {
        let fy = (dy as u64) * scale_y;
        let y0 = ((fy >> 16) as usize).min(max_y);
        let y1 = (y0 + 1).min(max_y);
        let wy1 = ((fy & 0xFFFF) >> 8) as u32;
        let wy0 = 256 - wy1;
        let row0 = unsafe { scanline0.offset((y0 as isize) * (pitch as isize)) };
        let row1 = unsafe { scanline0.offset((y1 as isize) * (pitch as isize)) };
        let dst_row = &mut rgba[dy * ow * 4..(dy + 1) * ow * 4];

        for dx in 0..ow {
            let fx = (dx as u64) * scale_x;
            let x0 = ((fx >> 16) as usize).min(max_x);
            let x1 = (x0 + 1).min(max_x);
            let wx1 = ((fx & 0xFFFF) >> 8) as u32;
            let wx0 = 256 - wx1;

            let w00 = wx0 * wy0;
            let w10 = wx1 * wy0;
            let w01 = wx0 * wy1;
            let w11 = wx1 * wy1;

            let i0 = x0 * 4;
            let i1 = x1 * 4;
            unsafe {
                let b = (*row0.add(i0) as u32 * w00
                    + *row0.add(i1) as u32 * w10
                    + *row1.add(i0) as u32 * w01
                    + *row1.add(i1) as u32 * w11)
                    >> 16;
                let g = (*row0.add(i0 + 1) as u32 * w00
                    + *row0.add(i1 + 1) as u32 * w10
                    + *row1.add(i0 + 1) as u32 * w01
                    + *row1.add(i1 + 1) as u32 * w11)
                    >> 16;
                let r = (*row0.add(i0 + 2) as u32 * w00
                    + *row0.add(i1 + 2) as u32 * w10
                    + *row1.add(i0 + 2) as u32 * w01
                    + *row1.add(i1 + 2) as u32 * w11)
                    >> 16;
                let di = dx * 4;
                dst_row[di] = r as u8;
                dst_row[di + 1] = g as u8;
                dst_row[di + 2] = b as u8;
                dst_row[di + 3] = 255;
            }
        }
    }

    (rgba, out_w, out_h)
}

fn convert_bgrx_slice_to_rgba(
    raw: &[u8],
    abs_stride: usize,
    top_down: bool,
    w: usize,
    h: usize,
    max_width: u32,
    mut rgba: Vec<u8>,
) -> (Vec<u8>, u32, u32) {
    let (out_w, out_h) = compute_downscale_size(w as u32, h as u32, max_width);
    let ow = out_w as usize;
    let oh = out_h as usize;
    rgba.resize(ow * oh * 4, 0);

    if ow == w && oh == h {
        for y in 0..h {
            let row_idx = if top_down { y } else { h - 1 - y };
            let row_start = row_idx.saturating_mul(abs_stride);
            if row_start + w * 4 > raw.len() {
                continue;
            }
            let src_row = &raw[row_start..row_start + w * 4];
            let dst_row = &mut rgba[y * w * 4..(y + 1) * w * 4];
            for x in 0..w {
                let si = x * 4;
                dst_row[si] = src_row[si + 2];
                dst_row[si + 1] = src_row[si + 1];
                dst_row[si + 2] = src_row[si];
                dst_row[si + 3] = 255;
            }
        }
        return (rgba, out_w, out_h);
    }

    // Ultra-fast exact 2x2 box-average path (e.g. 2560x1440 -> 1280x720).
    if w == ow * 2 && h == oh * 2 {
        for dy in 0..oh {
            let y0 = dy * 2;
            let y1 = y0 + 1;
            let r0_idx = if top_down { y0 } else { h - 1 - y0 };
            let r1_idx = if top_down { y1 } else { h - 1 - y1 };
            let s0_off = r0_idx.saturating_mul(abs_stride);
            let s1_off = r1_idx.saturating_mul(abs_stride);
            if s0_off + w * 4 > raw.len() || s1_off + w * 4 > raw.len() {
                continue;
            }
            let row0 = &raw[s0_off..s0_off + w * 4];
            let row1 = &raw[s1_off..s1_off + w * 4];
            let dst_row = &mut rgba[dy * ow * 4..(dy + 1) * ow * 4];
            for dx in 0..ow {
                let s0 = dx * 8;
                let s1 = s0 + 4;
                let b = (row0[s0] as u32
                    + row0[s1] as u32
                    + row1[s0] as u32
                    + row1[s1] as u32
                    + 2)
                    >> 2;
                let g = (row0[s0 + 1] as u32
                    + row0[s1 + 1] as u32
                    + row1[s0 + 1] as u32
                    + row1[s1 + 1] as u32
                    + 2)
                    >> 2;
                let r = (row0[s0 + 2] as u32
                    + row0[s1 + 2] as u32
                    + row1[s0 + 2] as u32
                    + row1[s1 + 2] as u32
                    + 2)
                    >> 2;
                let di = dx * 4;
                dst_row[di] = r as u8;
                dst_row[di + 1] = g as u8;
                dst_row[di + 2] = b as u8;
                dst_row[di + 3] = 255;
            }
        }
        return (rgba, out_w, out_h);
    }

    let scale_x = ((w as u64) << 16) / (ow as u64);
    let scale_y = ((h as u64) << 16) / (oh as u64);
    let max_x = w.saturating_sub(1);
    let max_y = h.saturating_sub(1);

    for dy in 0..oh {
        let fy = (dy as u64) * scale_y;
        let y0 = ((fy >> 16) as usize).min(max_y);
        let y1 = (y0 + 1).min(max_y);
        let wy1 = ((fy & 0xFFFF) >> 8) as u32;
        let wy0 = 256 - wy1;
        let r0_idx = if top_down { y0 } else { h - 1 - y0 };
        let r1_idx = if top_down { y1 } else { h - 1 - y1 };
        let s0 = r0_idx.saturating_mul(abs_stride);
        let s1 = r1_idx.saturating_mul(abs_stride);
        if s0 + w * 4 > raw.len() || s1 + w * 4 > raw.len() {
            continue;
        }
        let row0 = &raw[s0..s0 + w * 4];
        let row1 = &raw[s1..s1 + w * 4];
        let dst_row = &mut rgba[dy * ow * 4..(dy + 1) * ow * 4];

        for dx in 0..ow {
            let fx = (dx as u64) * scale_x;
            let x0 = ((fx >> 16) as usize).min(max_x);
            let x1 = (x0 + 1).min(max_x);
            let wx1 = ((fx & 0xFFFF) >> 8) as u32;
            let wx0 = 256 - wx1;

            let w00 = wx0 * wy0;
            let w10 = wx1 * wy0;
            let w01 = wx0 * wy1;
            let w11 = wx1 * wy1;

            let i0 = x0 * 4;
            let i1 = x1 * 4;
            let b = (row0[i0] as u32 * w00
                + row0[i1] as u32 * w10
                + row1[i0] as u32 * w01
                + row1[i1] as u32 * w11)
                >> 16;
            let g = (row0[i0 + 1] as u32 * w00
                + row0[i1 + 1] as u32 * w10
                + row1[i0 + 1] as u32 * w01
                + row1[i1 + 1] as u32 * w11)
                >> 16;
            let r = (row0[i0 + 2] as u32 * w00
                + row0[i1 + 2] as u32 * w10
                + row1[i0 + 2] as u32 * w01
                + row1[i1 + 2] as u32 * w11)
                >> 16;
            let di = dx * 4;
            dst_row[di] = r as u8;
            dst_row[di + 1] = g as u8;
            dst_row[di + 2] = b as u8;
            dst_row[di + 3] = 255;
        }
    }

    (rgba, out_w, out_h)
}

fn compute_downscale_size(width: u32, height: u32, max_width: u32) -> (u32, u32) {
    if max_width == 0 || width <= max_width {
        return (width.max(1), height.max(1));
    }
    let scale = max_width as f64 / width as f64;
    let out_h = ((height as f64 * scale).round() as u32).max(1);
    (max_width, out_h)
}

// ---------------------------------------------------------------------------
// Background Thumbnail Generator & Disk Cache (`%TEMP%\rust-replay-thumbs`)
// ---------------------------------------------------------------------------

pub struct ReadyThumbnail {
    pub path: PathBuf,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

enum ThumbOutcome {
    Ready(ReadyThumbnail),
    Failed(PathBuf),
}

struct ThumbJob {
    path: PathBuf,
    file_size: u64,
    modified_secs: u64,
}

/// Asynchronous background thumbnail service with persistent disk cache in
/// `%TEMP%\rust-replay-thumbs` keyed by `(path, modified_time, file_size)`.
pub struct ThumbnailService {
    tx: Option<mpsc::Sender<ThumbJob>>,
    rx: mpsc::Receiver<ThumbOutcome>,
    in_flight: HashSet<PathBuf>,
    failed: HashSet<PathBuf>,
    worker: Option<JoinHandle<()>>,
}

impl ThumbnailService {
    pub fn new(on_ready: Arc<dyn Fn() + Send + Sync>) -> Self {
        let (job_tx, job_rx) = mpsc::channel::<ThumbJob>();
        let (ready_tx, ready_rx) = mpsc::channel::<ThumbOutcome>();

        let cache_dir = std::env::temp_dir().join("rust-replay-thumbs");
        let _ = std::fs::create_dir_all(&cache_dir);

        let worker = thread::Builder::new()
            .name("replay-thumbs".to_string())
            .spawn(move || {
                let _mf = match MfWorkerGuard::init() {
                    Ok(g) => g,
                    Err(err) => {
                        warn!(error = %err, "ThumbnailService failed to initialize Media Foundation");
                        return;
                    }
                };

                while let Ok(job) = job_rx.recv() {
                    let t0 = Instant::now();
                    match load_or_generate_thumbnail(&cache_dir, &job) {
                        Ok((w, h, rgba, from_cache)) => {
                            info!(
                                path = %job.path.display(),
                                from_cache,
                                width = w,
                                height = h,
                                elapsed_ms = format_args!("{:.1}", t0.elapsed().as_secs_f64() * 1000.0),
                                "Clip thumbnail ready"
                            );
                            let _ = ready_tx.send(ThumbOutcome::Ready(ReadyThumbnail {
                                path: job.path,
                                width: w,
                                height: h,
                                rgba,
                            }));
                            on_ready();
                        }
                        Err(err) => {
                            let err_text = format!("{err:#}");
                            let is_unsupported_fmt = err_text.contains("MFVideoFormat_RGB32")
                                || err_text.contains("0xC00D5212")
                                || err_text.contains("0xC00D36B4")
                                || err_text.contains("0xC00D36B9");
                            if is_unsupported_fmt {
                                debug!(
                                    path = %job.path.display(),
                                    error = %err_text,
                                    elapsed_ms = format_args!("{:.1}", t0.elapsed().as_secs_f64() * 1000.0),
                                    "Skipped clip thumbnail (unsupported Media Foundation decoder / RGB32 format)"
                                );
                            } else {
                                warn!(
                                    path = %job.path.display(),
                                    error = %err,
                                    elapsed_ms = format_args!("{:.1}", t0.elapsed().as_secs_f64() * 1000.0),
                                    "Failed to generate clip thumbnail"
                                );
                            }
                            let _ = ready_tx.send(ThumbOutcome::Failed(job.path));
                            on_ready();
                        }
                    }
                }
            })
            .ok();

        Self {
            tx: Some(job_tx),
            rx: ready_rx,
            in_flight: HashSet::new(),
            failed: HashSet::new(),
            worker,
        }
    }

    pub fn request(&mut self, path: PathBuf, file_size: u64, modified: SystemTime) {
        if self.in_flight.contains(&path) || self.failed.contains(&path) {
            return;
        }
        let modified_secs = modified
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        if let Some(ref tx) = self.tx {
            if tx
                .send(ThumbJob {
                    path: path.clone(),
                    file_size,
                    modified_secs,
                })
                .is_ok()
            {
                self.in_flight.insert(path);
            }
        }
    }

    pub fn has_pending(&self) -> bool {
        !self.in_flight.is_empty()
    }

    pub fn poll_ready(&mut self) -> Vec<ReadyThumbnail> {
        let mut out = Vec::new();
        while let Ok(outcome) = self.rx.try_recv() {
            match outcome {
                ThumbOutcome::Ready(item) => {
                    self.in_flight.remove(&item.path);
                    self.failed.remove(&item.path);
                    out.push(item);
                }
                ThumbOutcome::Failed(path) => {
                    self.in_flight.remove(&path);
                    self.failed.insert(path);
                }
            }
        }
        out
    }

    pub fn clear_tracking(&mut self) {
        self.in_flight.clear();
        self.failed.clear();
    }

    pub fn forget(&mut self, path: &Path) {
        self.in_flight.remove(path);
        self.failed.remove(path);
    }
}

impl Drop for ThumbnailService {
    fn drop(&mut self) {
        self.tx.take();
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

fn thumbnail_cache_path(cache_dir: &Path, job: &ThumbJob) -> PathBuf {
    // Stable FNV-1a 64-bit hash over normalized path + modified timestamp + size.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    let mix = |h: &mut u64, bytes: &[u8]| {
        for &b in bytes {
            *h ^= b as u64;
            *h = h.wrapping_mul(0x0000_0100_0000_01b3);
        }
    };
    let lower = job.path.to_string_lossy().to_lowercase();
    mix(&mut hash, lower.as_bytes());
    mix(&mut hash, &job.file_size.to_le_bytes());
    mix(&mut hash, &job.modified_secs.to_le_bytes());
    cache_dir.join(format!("thumb_{hash:016x}.png"))
}

fn load_or_generate_thumbnail(
    cache_dir: &Path,
    job: &ThumbJob,
) -> Result<(u32, u32, Vec<u8>, bool)> {
    let cache_file = thumbnail_cache_path(cache_dir, job);
    if cache_file.exists() {
        if let Ok(img) = image::open(&cache_file) {
            let rgba = img.to_rgba8();
            let (w, h) = rgba.dimensions();
            if w > 0 && h > 0 {
                return Ok((w, h, rgba.into_raw(), true));
            }
        }
    }

    let mut opened = open_video_reader(&job.path)?;

    // Try multiple candidate timestamps (0.5s, 1.0s, 2.0s, 0.0s) so clips whose first frame
    // fails to decode or starts black (e.g. LightBrowser / fade-in) still get a crisp preview.
    let dur = opened.duration_secs;
    let mut candidates: Vec<f64> = Vec::with_capacity(4);
    for &t in &[0.5_f64, 1.0, 2.0, 0.0] {
        if t == 0.0 || dur <= 0.0 || t < dur - 0.1 {
            candidates.push(t);
        }
    }
    if candidates.is_empty() {
        candidates.push(0.0);
    }

    let mut fallback_frame: Option<DecodedRgbaFrame> = None;
    let mut chosen_frame: Option<DecodedRgbaFrame> = None;

    for &t in &candidates {
        if t > 0.01 {
            let _ = seek_reader_secs(&opened.reader, t);
        } else {
            let _ = seek_reader_secs(&opened.reader, 0.0);
        }
        if let Ok(ReadFrameOutcome::Frame(frame)) = read_next_rgba_frame(&mut opened, 640) {
            if !is_frame_nearly_black(&frame.rgba) {
                chosen_frame = Some(frame);
                break;
            }
            if fallback_frame.is_none() {
                fallback_frame = Some(frame);
            }
        }
    }

    let frame = chosen_frame
        .or(fallback_frame)
        .context("No video frames found for thumbnail")?;
    drop(opened);

    let thumb_img = fit_to_16_9_thumbnail(frame.rgba, frame.width, frame.height)?;

    // Save to cache atomically with explicit PNG format (`.png.tmp` extension would fail auto-detect).
    let tmp_file = cache_file.with_extension("png.tmp");
    if thumb_img
        .save_with_format(&tmp_file, image::ImageFormat::Png)
        .is_ok()
    {
        if std::fs::rename(&tmp_file, &cache_file).is_err() {
            let _ = std::fs::remove_file(&tmp_file);
        }
    } else {
        let _ = std::fs::remove_file(&tmp_file);
    }

    let (w, h) = thumb_img.dimensions();
    Ok((w, h, thumb_img.into_raw(), false))
}

fn is_frame_nearly_black(rgba: &[u8]) -> bool {
    let pixel_count = rgba.len() / 4;
    if pixel_count == 0 {
        return true;
    }
    let step = (pixel_count / 256).max(1);
    let mut sum = 0u64;
    let mut samples = 0u64;
    let mut idx = 0usize;
    while idx < pixel_count {
        let base = idx * 4;
        let luma = (rgba[base] as u64 * 299
            + rgba[base + 1] as u64 * 587
            + rgba[base + 2] as u64 * 114)
            / 1000;
        sum += luma;
        samples += 1;
        idx += step;
    }
    samples == 0 || (sum / samples) < 6
}

fn fit_to_16_9_thumbnail(rgba: Vec<u8>, src_w: u32, src_h: u32) -> Result<RgbaImage> {
    let src: RgbaImage = ImageBuffer::from_raw(src_w, src_h, rgba)
        .context("Invalid RGBA buffer dimensions for thumbnail")?;

    let src_aspect = src_w as f32 / src_h.max(1) as f32;
    let dst_aspect = THUMB_WIDTH as f32 / THUMB_HEIGHT as f32;

    if (src_aspect - dst_aspect).abs() < 0.04 {
        return Ok(image::imageops::resize(
            &src,
            THUMB_WIDTH,
            THUMB_HEIGHT,
            FilterType::Triangle,
        ));
    }

    // Preserve aspect ratio with deep charcoal bars for ultrawide or 4:3 clips.
    let (fit_w, fit_h) = if src_aspect > dst_aspect {
        let h = ((THUMB_WIDTH as f32 / src_aspect).round() as u32).clamp(1, THUMB_HEIGHT);
        (THUMB_WIDTH, h)
    } else {
        let w = ((THUMB_HEIGHT as f32 * src_aspect).round() as u32).clamp(1, THUMB_WIDTH);
        (w, THUMB_HEIGHT)
    };

    let resized = image::imageops::resize(&src, fit_w, fit_h, FilterType::Triangle);
    let mut canvas = RgbaImage::from_pixel(THUMB_WIDTH, THUMB_HEIGHT, Rgba([11, 12, 16, 255]));
    let ox = (THUMB_WIDTH - fit_w) / 2;
    let oy = (THUMB_HEIGHT - fit_h) / 2;
    image::imageops::overlay(&mut canvas, &resized, ox as i64, oy as i64);
    Ok(canvas)
}

// ---------------------------------------------------------------------------
// Built-in In-Window Video Preview Player (`IMFSourceReader` -> RGBA frames)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
pub struct PreviewStateSnapshot {
    pub playing: bool,
    pub finished: bool,
    pub has_audio: bool,
    pub playback_speed: f32,
    pub position_secs: f64,
    pub duration_secs: f64,
    pub width: u32,
    pub height: u32,
    pub frame_seq: u64,
    pub error: Option<String>,
}

pub enum PreviewFramePayload {
    CpuRgba(Vec<u8>),
    SharedVram(SharedSlotLease),
}

pub struct PreviewFrame {
    pub width: u32,
    pub height: u32,
    pub payload: PreviewFramePayload,
    pub pts_secs: f64,
    pub seq: u64,
}

fn retire_preview_frame(frame: PreviewFrame, recycle_tx: &mpsc::Sender<Vec<u8>>) {
    match frame.payload {
        PreviewFramePayload::CpuRgba(rgba) => {
            if !rgba.is_empty() {
                let _ = recycle_tx.send(rgba);
            }
        }
        PreviewFramePayload::SharedVram(lease) => {
            drop(lease);
        }
    }
}

enum PreviewCmd {
    Play,
    Pause,
    TogglePlay,
    Seek(f64),
    /// Scrubbing seek while user drags the timeline: decodes & displays the exact target frame
    /// while keeping audio completely silent and holding auto-advance until `Seek` (`end_scrub`).
    Scrub(f64),
    SetSpeed(f32),
    Stop,
}

enum PreviewAudioCmd {
    Pause,
    Seek { secs: f64, playing: bool, speed: f32 },
    Stop,
}

struct SharedPreviewState {
    playing: bool,
    finished: bool,
    has_audio: bool,
    playback_speed: f32,
    drift_rate_scale: f64,
    base_pos: f64,
    start_instant: Instant,
    audio_clock_active: bool,
    audio_heard_pts: f64,
    audio_heard_at: Instant,
    duration_secs: f64,
    width: u32,
    height: u32,
    frame_seq: u64,
    error: Option<String>,
}

impl SharedPreviewState {
    fn live_audio_pos(&self) -> Option<f64> {
        if !self.audio_clock_active
            || !self.playing
            || self.finished
            || !speed_allows_audio(self.playback_speed)
        {
            return None;
        }
        let age = self.audio_heard_at.elapsed().as_secs_f64();
        if age > 0.25 {
            return None;
        }
        Some((self.audio_heard_pts + age * (self.playback_speed as f64)).max(0.0))
    }
}

#[inline]
fn speed_allows_audio(speed: f32) -> bool {
    speed.is_finite() && (0.25..=4.0).contains(&speed)
}

/// On-demand background video + WASAPI audio preview player backed by native Windows Media
/// Foundation (`IMFSourceReader`). Uses a unified master clock (`base_pos + elapsed * speed`),
/// pre-conversion drop-to-clock for high-FPS 1440p/4K clips, zero-clone frame channel, and
/// immediate WASAPI Stop/Reset on pause, seek, speed != 1.0x, or close.
#[derive(Debug, Clone, Default)]
pub struct MetricSummary {
    pub count: u64,
    pub avg_ms: f64,
    pub p95_ms: f64,
    pub max_ms: f64,
}

#[derive(Debug, Clone, Default)]
pub struct PreviewPerfReport {
    pub hw_decode_active: bool,
    pub gpu_convert_active: bool,
    pub zero_copy_active: bool,
    pub src_width: u32,
    pub src_height: u32,
    pub out_width: u32,
    pub out_height: u32,
    pub read_sample: MetricSummary,
    pub convert_rgba: MetricSummary,
    pub dropped_late: u64,
    pub dropped_paced: u64,
    pub dropped_queue: u64,
    pub av_drift_avg_ms: f64,
    pub av_drift_max_abs_ms: f64,
    pub av_drift_samples: u64,
}

#[derive(Default)]
struct PerfSamples {
    hw_decode_active: bool,
    gpu_convert_active: bool,
    zero_copy_active: bool,
    src_width: u32,
    src_height: u32,
    out_width: u32,
    out_height: u32,
    read_sample_ms: Vec<f32>,
    convert_rgba_ms: Vec<f32>,
    av_drift_ms: Vec<f32>,
    dropped_late: u64,
    dropped_paced: u64,
    dropped_queue: u64,
}

impl PerfSamples {
    fn push_capped(vec: &mut Vec<f32>, val_ms: f32) {
        if vec.len() >= 2048 {
            vec.drain(0..512);
        }
        vec.push(val_ms);
    }

    fn summarize(samples: &[f32]) -> MetricSummary {
        if samples.is_empty() {
            return MetricSummary::default();
        }
        let mut sorted = samples.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let sum: f64 = sorted.iter().map(|&v| v as f64).sum();
        let avg_ms = sum / sorted.len() as f64;
        let p95_idx = ((sorted.len() as f64 * 0.95).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len() - 1);
        MetricSummary {
            count: sorted.len() as u64,
            avg_ms,
            p95_ms: sorted[p95_idx] as f64,
            max_ms: *sorted.last().unwrap_or(&0.0) as f64,
        }
    }

    fn report(&self) -> PreviewPerfReport {
        let (av_drift_avg_ms, av_drift_max_abs_ms) = if self.av_drift_ms.is_empty() {
            (0.0, 0.0)
        } else {
            let sum: f64 = self.av_drift_ms.iter().map(|&v| v as f64).sum();
            let max_abs = self
                .av_drift_ms
                .iter()
                .map(|v| v.abs() as f64)
                .fold(0.0f64, f64::max);
            (sum / self.av_drift_ms.len() as f64, max_abs)
        };
        PreviewPerfReport {
            hw_decode_active: self.hw_decode_active,
            gpu_convert_active: self.gpu_convert_active,
            zero_copy_active: self.zero_copy_active,
            src_width: self.src_width,
            src_height: self.src_height,
            out_width: self.out_width,
            out_height: self.out_height,
            read_sample: Self::summarize(&self.read_sample_ms),
            convert_rgba: Self::summarize(&self.convert_rgba_ms),
            dropped_late: self.dropped_late,
            dropped_paced: self.dropped_paced,
            dropped_queue: self.dropped_queue,
            av_drift_avg_ms,
            av_drift_max_abs_ms,
            av_drift_samples: self.av_drift_ms.len() as u64,
        }
    }
}

pub struct VideoPreviewPlayer {
    path: PathBuf,
    cmd_tx: mpsc::Sender<PreviewCmd>,
    audio_tx: mpsc::Sender<PreviewAudioCmd>,
    frame_queue: Arc<Mutex<VecDeque<PreviewFrame>>>,
    recycle_tx: mpsc::Sender<Vec<u8>>,
    stop_flag: Arc<AtomicBool>,
    scrubbing: Arc<AtomicBool>,
    zero_copy_enabled: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedPreviewState>>,
    perf: Arc<Mutex<PerfSamples>>,
    volume_bits: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
    thread: Option<JoinHandle<()>>,
    audio_thread: Option<JoinHandle<()>>,
}

impl VideoPreviewPlayer {
    pub fn open(
        path: PathBuf,
        initial_volume: f32,
        initial_muted: bool,
        on_state: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self::open_with_options(path, initial_volume, initial_muted, true, on_state)
    }

    pub fn open_with_options(
        path: PathBuf,
        initial_volume: f32,
        initial_muted: bool,
        allow_zero_copy: bool,
        on_state: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self::open_with_max_width_override(
            path,
            initial_volume,
            initial_muted,
            allow_zero_copy,
            None,
            on_state,
        )
    }

    /// Opens a preview player with an optional explicit `max_width_override` (`Some(w)` caps width
    /// to `w` regardless of zero-copy mode — used by headless pixel-parity tests; `None` uses
    /// strictly native clip resolution for GPU zero-copy and `1920` cap for CPU fallback).
    pub fn open_with_max_width_override(
        path: PathBuf,
        initial_volume: f32,
        initial_muted: bool,
        allow_zero_copy: bool,
        max_width_override: Option<u32>,
        on_state: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::channel::<PreviewCmd>();
        let (audio_tx, audio_rx) = mpsc::channel::<PreviewAudioCmd>();
        let frame_queue = Arc::new(Mutex::new(VecDeque::with_capacity(PREVIEW_QUEUE_CAP + 1)));
        let (recycle_tx, recycle_rx) = mpsc::channel::<Vec<u8>>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let scrubbing = Arc::new(AtomicBool::new(false));
        let zero_copy_enabled = Arc::new(AtomicBool::new(allow_zero_copy));
        let volume_bits = Arc::new(AtomicU32::new(initial_volume.clamp(0.0, 1.0).to_bits()));
        let muted = Arc::new(AtomicBool::new(initial_muted));
        let shared = Arc::new(Mutex::new(SharedPreviewState {
            playing: true,
            finished: false,
            has_audio: false,
            playback_speed: 1.0,
            drift_rate_scale: 1.0,
            base_pos: 0.0,
            start_instant: Instant::now(),
            audio_clock_active: false,
            audio_heard_pts: 0.0,
            audio_heard_at: Instant::now(),
            duration_secs: 0.0,
            width: 0,
            height: 0,
            frame_seq: 0,
            error: None,
        }));
        let perf = Arc::new(Mutex::new(PerfSamples::default()));

        let audio_path = path.clone();
        let audio_stop = Arc::clone(&stop_flag);
        let audio_scrubbing = Arc::clone(&scrubbing);
        let audio_shared = Arc::clone(&shared);
        let audio_vol = Arc::clone(&volume_bits);
        let audio_muted = Arc::clone(&muted);
        let audio_notify = Arc::clone(&on_state);

        let audio_thread = thread::Builder::new()
            .name("replay-preview-audio".to_string())
            .spawn(move || {
                run_preview_audio_thread(
                    audio_path,
                    audio_rx,
                    audio_stop,
                    audio_scrubbing,
                    audio_shared,
                    audio_vol,
                    audio_muted,
                    audio_notify,
                );
            })
            .ok();

        let thread_path = path.clone();
        let thread_stop = Arc::clone(&stop_flag);
        let thread_zero_copy = Arc::clone(&zero_copy_enabled);
        let thread_shared = Arc::clone(&shared);
        let thread_perf = Arc::clone(&perf);
        let thread_queue = Arc::clone(&frame_queue);
        let thread_recycle_tx = recycle_tx.clone();
        let thread_audio_tx = audio_tx.clone();

        let thread = thread::Builder::new()
            .name("replay-preview".to_string())
            .spawn(move || {
                run_preview_thread(
                    thread_path,
                    cmd_rx,
                    thread_audio_tx,
                    thread_queue,
                    recycle_rx,
                    thread_recycle_tx,
                    thread_stop,
                    thread_zero_copy,
                    max_width_override,
                    thread_shared,
                    thread_perf,
                    on_state,
                );
            })
            .ok();

        Self {
            path,
            cmd_tx,
            audio_tx,
            frame_queue,
            recycle_tx,
            stop_flag,
            scrubbing,
            zero_copy_enabled,
            shared,
            perf,
            volume_bits,
            muted,
            thread,
            audio_thread,
        }
    }

    /// Seamlessly disables the zero-copy shared VRAM path at runtime so the background decoder
    /// immediately switches to the 3-slot `staging_ring` fallback without interrupting playback.
    pub fn disable_zero_copy_fallback(&self) {
        self.zero_copy_enabled.store(false, Ordering::SeqCst);
    }

    pub fn is_zero_copy_enabled(&self) -> bool {
        self.zero_copy_enabled.load(Ordering::Relaxed)
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn play(&self) {
        let _ = self.cmd_tx.send(PreviewCmd::Play);
    }

    pub fn pause(&self) {
        let _ = self.cmd_tx.send(PreviewCmd::Pause);
    }

    pub fn toggle_play(&self) {
        let _ = self.cmd_tx.send(PreviewCmd::TogglePlay);
    }

    pub fn seek(&self, secs: f64) {
        let target = secs.max(0.0);
        self.scrubbing.store(false, Ordering::SeqCst);
        // Instantly silence & flush WASAPI BEFORE video seeks so old audio never plays or crackles.
        let _ = self.audio_tx.send(PreviewAudioCmd::Pause);
        // Pin UI position immediately to `target` so the scrubber never snaps back to a keyframe.
        {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            g.base_pos = target;
            g.start_instant = Instant::now();
            g.audio_clock_active = false;
            g.finished = false;
        }
        let _ = self.cmd_tx.send(PreviewCmd::Seek(target));
    }

    /// Starts an interactive timeline scrub: immediately stops & flushes WASAPI audio so no
    /// intermediate or stale audio can play or crackle while dragging, and seeks video to `secs`.
    pub fn begin_scrub(&self, secs: f64) {
        let target = secs.max(0.0);
        self.scrubbing.store(true, Ordering::SeqCst);
        let _ = self.audio_tx.send(PreviewAudioCmd::Pause);
        {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            g.base_pos = target;
            g.start_instant = Instant::now();
            g.audio_clock_active = false;
            g.finished = false;
        }
        let _ = self.cmd_tx.send(PreviewCmd::Scrub(target));
    }

    /// Updates the video preview frame during an active scrub (audio stays completely muted/paused).
    pub fn scrub_to(&self, secs: f64) {
        let target = secs.max(0.0);
        {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            g.base_pos = target;
            g.start_instant = Instant::now();
            g.audio_clock_active = false;
            g.finished = false;
        }
        let _ = self.cmd_tx.send(PreviewCmd::Scrub(target));
    }

    /// Updates only the displayed scrub position between debounced video seeks.
    pub fn set_scrub_preview_pos(&self, secs: f64) {
        let target = secs.max(0.0);
        let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        g.base_pos = target;
        g.start_instant = Instant::now();
        g.audio_clock_active = false;
    }

    /// Ends an interactive timeline scrub: executes one final frame-accurate seek to `secs`,
    /// resets audio to the exact landed frame timestamp, and cleanly resumes playback if playing.
    pub fn end_scrub(&self, secs: f64) {
        let target = secs.max(0.0);
        self.scrubbing.store(false, Ordering::SeqCst);
        let _ = self.audio_tx.send(PreviewAudioCmd::Pause);
        {
            let mut g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
            g.base_pos = target;
            g.start_instant = Instant::now();
            g.audio_clock_active = false;
            g.finished = false;
        }
        let _ = self.cmd_tx.send(PreviewCmd::Seek(target));
    }

    pub fn set_speed(&self, speed: f32) {
        let _ = self.cmd_tx.send(PreviewCmd::SetSpeed(speed.clamp(0.25, 2.0)));
    }

    pub fn set_volume(&self, volume: f32) {
        self.volume_bits
            .store(volume.clamp(0.0, 1.0).to_bits(), Ordering::Relaxed);
    }

    pub fn set_muted(&self, muted: bool) {
        self.muted.store(muted, Ordering::Relaxed);
    }

    /// Returns a used RGBA pixel buffer back to the decoder pool so playback allocates zero
    /// multi-megabyte `Vec<u8>` chunks per frame.
    pub fn recycle_buffer(&self, buf: Vec<u8>) {
        if !buf.is_empty() {
            let _ = self.recycle_tx.send(buf);
        }
    }

    pub fn perf_report(&self) -> PreviewPerfReport {
        self.perf.lock().unwrap_or_else(|e| e.into_inner()).report()
    }

    /// Returns telemetry for the most recent measurement window and resets per-window samples &
    /// drop counters so periodic UI logs accurately reflect current live performance.
    pub fn take_perf_window(&self) -> PreviewPerfReport {
        let mut pf = self.perf.lock().unwrap_or_else(|e| e.into_inner());
        let rep = pf.report();
        pf.read_sample_ms.clear();
        pf.convert_rgba_ms.clear();
        pf.av_drift_ms.clear();
        pf.dropped_late = 0;
        pf.dropped_paced = 0;
        pf.dropped_queue = 0;
        rep
    }

    /// Returns the instantaneous `video_pts - audio_pts` drift in milliseconds when WASAPI audio
    /// is actively playing at `1.0x`, or `None` if muted/paused/no audio.
    pub fn current_av_drift_ms(&self) -> Option<f64> {
        let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let audio_pos = g.live_audio_pos()?;
        let video_pos = g.base_pos
            + g.start_instant.elapsed().as_secs_f64()
                * (g.playback_speed as f64)
                * g.drift_rate_scale;
        Some((video_pos - audio_pos) * 1000.0)
    }

    pub fn snapshot(&self) -> PreviewStateSnapshot {
        let g = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        let is_scrubbing = self.scrubbing.load(Ordering::Relaxed);
        let pos = if g.playing && !g.finished && !is_scrubbing {
            let live = g.base_pos
                + g.start_instant.elapsed().as_secs_f64()
                    * (g.playback_speed as f64)
                    * g.drift_rate_scale;
            if g.duration_secs > 0.0 {
                live.clamp(0.0, g.duration_secs)
            } else {
                live.max(0.0)
            }
        } else {
            g.base_pos
        };
        PreviewStateSnapshot {
            playing: g.playing,
            finished: g.finished,
            has_audio: g.has_audio,
            playback_speed: g.playback_speed,
            position_secs: pos,
            duration_secs: g.duration_secs,
            width: g.width,
            height: g.height,
            frame_seq: g.frame_seq,
            error: g.error.clone(),
        }
    }

    /// Pops at most **1** due frame per UI paint from the bounded 3-frame lookahead queue without
    /// blocking the UI thread. Only genuinely expired frames (`> 50 ms` behind the master clock)
    /// are skipped so video never bursts or visually speeds up.
    pub fn drain_latest_frame(&self, logical_pos: f64, playing: bool) -> Option<PreviewFrame> {
        let mut q = self.frame_queue.lock().unwrap_or_else(|e| e.into_inner());
        if q.is_empty() {
            return None;
        }
        if !playing {
            // When paused or right after seek, always show the freshest queued frame immediately.
            let mut latest = q.pop_front();
            while let Some(next) = q.pop_front() {
                if let Some(old) = latest.replace(next) {
                    retire_preview_frame(old, &self.recycle_tx);
                }
            }
            return latest;
        }

        // Softly discard only genuinely stale frames (> 50 ms behind logical_pos) when newer
        // frames are already queued behind them.
        let mut skipped: u64 = 0;
        while q.len() > 1
            && q.front()
                .is_some_and(|f| f.seq != 1 && f.pts_secs < logical_pos - 0.050)
        {
            if let Some(stale) = q.pop_front() {
                skipped += 1;
                retire_preview_frame(stale, &self.recycle_tx);
            }
        }
        if skipped > 0 {
            self.perf
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .dropped_queue += skipped;
        }

        // Release at most ONE due frame per paint so playback cadence stays rock-steady.
        if q.front()
            .is_some_and(|f| f.pts_secs <= logical_pos + 0.004 || f.seq == 1)
        {
            q.pop_front()
        } else {
            None
        }
    }
}

impl Drop for VideoPreviewPlayer {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        let _ = self.cmd_tx.send(PreviewCmd::Stop);
        if let Some(h) = self.thread.take() {
            let _ = h.join();
        }
        if let Some(ah) = self.audio_thread.take() {
            let _ = ah.join();
        }
        if let Ok(mut q) = self.frame_queue.lock() {
            q.clear();
        }
    }
}

fn clear_frame_queue(
    frame_queue: &Arc<Mutex<VecDeque<PreviewFrame>>>,
    recycle_tx: &mpsc::Sender<Vec<u8>>,
) {
    let mut q = frame_queue.lock().unwrap_or_else(|e| e.into_inner());
    while let Some(f) = q.pop_front() {
        retire_preview_frame(f, recycle_tx);
    }
}

fn evict_one_queued_frame(
    frame_queue: &Arc<Mutex<VecDeque<PreviewFrame>>>,
    recycle_tx: &mpsc::Sender<Vec<u8>>,
) -> bool {
    let popped = {
        let mut q = frame_queue.lock().unwrap_or_else(|e| e.into_inner());
        q.pop_front()
    };
    if let Some(f) = popped {
        retire_preview_frame(f, recycle_tx);
        true
    } else {
        false
    }
}

fn enqueue_preview_payload(
    shared: &Arc<Mutex<SharedPreviewState>>,
    frame_queue: &Arc<Mutex<VecDeque<PreviewFrame>>>,
    recycle_tx: &mpsc::Sender<Vec<u8>>,
    payload: DecodedPreviewPayload,
    playing: bool,
    finished: bool,
    notify_ui: Option<&Arc<dyn Fn() + Send + Sync>>,
) {
    let (width, height, pts_secs, frame_payload) = match payload {
        DecodedPreviewPayload::Cpu(f) => (
            f.width,
            f.height,
            f.pts_secs,
            PreviewFramePayload::CpuRgba(f.rgba),
        ),
        DecodedPreviewPayload::ZeroCopy(sf) => (
            sf.width,
            sf.height,
            sf.pts_secs,
            PreviewFramePayload::SharedVram(sf.lease),
        ),
    };
    let seq = {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.width = width;
        g.height = height;
        if pts_secs > g.duration_secs {
            g.duration_secs = pts_secs;
        }
        if !playing || finished {
            g.base_pos = pts_secs;
            g.start_instant = Instant::now();
        }
        g.playing = playing;
        g.finished = finished;
        g.frame_seq = g.frame_seq.saturating_add(1);
        g.frame_seq
    };
    {
        let mut q = frame_queue.lock().unwrap_or_else(|e| e.into_inner());
        while q.len() >= PREVIEW_QUEUE_CAP {
            if let Some(old) = q.pop_front() {
                retire_preview_frame(old, recycle_tx);
            }
        }
        q.push_back(PreviewFrame {
            width,
            height,
            payload: frame_payload,
            pts_secs,
            seq,
        });
    }
    if let Some(cb) = notify_ui {
        cb();
    }
}

struct PlayerDecodeBatch {
    frames: Vec<DecodedPreviewPayload>,
    used_gpu_convert: bool,
    used_zero_copy: bool,
}

#[allow(clippy::too_many_arguments)]
fn decode_sample_for_player(
    opened: &mut OpenedReader,
    sample: &IMFSample,
    pts_secs: f64,
    max_width: u32,
    zero_copy_enabled: &AtomicBool,
    frame_queue: &Arc<Mutex<VecDeque<PreviewFrame>>>,
    recycle_rx: &mpsc::Receiver<Vec<u8>>,
    recycle_tx: &mpsc::Sender<Vec<u8>>,
    sync_readback: bool,
) -> Result<PlayerDecodeBatch> {
    if zero_copy_enabled.load(Ordering::Relaxed) {
        if let Some(ref mut gpu) = opened.gpu {
            let mut evict_cb = || evict_one_queued_frame(frame_queue, recycle_tx);
            match gpu.try_convert_sample_zero_copy(
                sample,
                pts_secs,
                opened.width,
                opened.height,
                opened.is_full_range,
                max_width,
                sync_readback,
                &mut evict_cb,
            ) {
                Ok(GpuZeroCopyOutcome::Frames(shared_frames)) => {
                    return Ok(PlayerDecodeBatch {
                        frames: shared_frames
                            .into_iter()
                            .map(DecodedPreviewPayload::ZeroCopy)
                            .collect(),
                        used_gpu_convert: true,
                        used_zero_copy: true,
                    });
                }
                Ok(GpuZeroCopyOutcome::Priming) => {
                    return Ok(PlayerDecodeBatch {
                        frames: Vec::new(),
                        used_gpu_convert: true,
                        used_zero_copy: true,
                    });
                }
                Ok(GpuZeroCopyOutcome::FallbackToStaging) => {
                    zero_copy_enabled.store(false, Ordering::SeqCst);
                }
                Ok(GpuZeroCopyOutcome::NotDxgiSurface) => {
                    // Sample is CPU-resident; fall through to CPU conversion below.
                }
                Err(err) => {
                    warn!(
                        error = %err,
                        "Zero-copy GPU VideoProcessor convert failed; falling back seamlessly to 3-slot staging_ring"
                    );
                    zero_copy_enabled.store(false, Ordering::SeqCst);
                }
            }
        }
    }

    let rgba_buf = recycle_rx.try_recv().unwrap_or_default();
    match decode_raw_sample_to_rgba_into(opened, sample, pts_secs, max_width, rgba_buf, sync_readback)?
    {
        Some((frame, used_gpu)) => Ok(PlayerDecodeBatch {
            frames: vec![DecodedPreviewPayload::Cpu(frame)],
            used_gpu_convert: used_gpu,
            used_zero_copy: false,
        }),
        None => Ok(PlayerDecodeBatch {
            frames: Vec::new(),
            used_gpu_convert: true,
            used_zero_copy: false,
        }),
    }
}

enum SyncPlayerFrameOutcome {
    Frame {
        payload: DecodedPreviewPayload,
        pts_secs: f64,
        out_w: u32,
        out_h: u32,
        used_gpu_convert: bool,
        used_zero_copy: bool,
    },
    EndOfStream,
}

fn read_next_sync_player_frame(
    opened: &mut OpenedReader,
    max_width: u32,
    zero_copy_enabled: &AtomicBool,
    frame_queue: &Arc<Mutex<VecDeque<PreviewFrame>>>,
    recycle_rx: &mpsc::Receiver<Vec<u8>>,
    recycle_tx: &mpsc::Sender<Vec<u8>>,
) -> Result<SyncPlayerFrameOutcome> {
    match read_next_raw_sample(opened)? {
        RawSampleOutcome::Sample { sample, pts_secs } => {
            let mut batch = decode_sample_for_player(
                opened,
                &sample,
                pts_secs,
                max_width,
                zero_copy_enabled,
                frame_queue,
                recycle_rx,
                recycle_tx,
                true,
            )?;
            if let Some(payload) = batch.frames.pop() {
                let (out_w, out_h, frame_pts) = match &payload {
                    DecodedPreviewPayload::Cpu(f) => (f.width, f.height, f.pts_secs),
                    DecodedPreviewPayload::ZeroCopy(sf) => (sf.width, sf.height, sf.pts_secs),
                };
                Ok(SyncPlayerFrameOutcome::Frame {
                    payload,
                    pts_secs: frame_pts,
                    out_w,
                    out_h,
                    used_gpu_convert: batch.used_gpu_convert,
                    used_zero_copy: batch.used_zero_copy,
                })
            } else {
                Ok(SyncPlayerFrameOutcome::EndOfStream)
            }
        }
        RawSampleOutcome::EndOfStream => Ok(SyncPlayerFrameOutcome::EndOfStream),
    }
}

const SEEK_FRAME_TOLERANCE_SECS: f64 = 0.012;
const MAX_SEEK_SKIP_FRAMES: usize = 360;
const MAX_SEEK_WALL_TIME: Duration = Duration::from_millis(450);

#[inline]
fn seek_frame_reached_target(sample_pts: f64, target_secs: f64, decoded_count: usize) -> bool {
    target_secs <= 0.01
        || sample_pts >= target_secs - SEEK_FRAME_TOLERANCE_SECS
        || decoded_count >= MAX_SEEK_SKIP_FRAMES
}

/// Performs frame-accurate seeking after `IMFSourceReader::SetCurrentPosition` (which jumps to the
/// nearest preceding keyframe): decodes and drops intermediate raw `IMFSample`s WITHOUT running
/// GPU/CPU pixel conversion until `sample_pts >= target_secs - SEEK_FRAME_TOLERANCE_SECS` (capped
/// by `MAX_SEEK_SKIP_FRAMES` and `MAX_SEEK_WALL_TIME` so sparse-GOP clips seek accurately while
/// corrupted files can never hang), then converts ONLY the landed frame.
#[allow(clippy::too_many_arguments)]
fn read_accurate_seek_frame(
    opened: &mut OpenedReader,
    target_secs: f64,
    max_width: u32,
    zero_copy_enabled: &AtomicBool,
    frame_queue: &Arc<Mutex<VecDeque<PreviewFrame>>>,
    recycle_rx: &mpsc::Receiver<Vec<u8>>,
    recycle_tx: &mpsc::Sender<Vec<u8>>,
    stop_flag: &AtomicBool,
) -> Result<SyncPlayerFrameOutcome> {
    let mut last_sample: Option<(IMFSample, f64)> = None;
    let mut decoded_count = 0usize;
    let seek_started = Instant::now();

    while decoded_count < MAX_SEEK_SKIP_FRAMES {
        if decoded_count.is_multiple_of(16) && stop_flag.load(Ordering::Relaxed) {
            return Ok(SyncPlayerFrameOutcome::EndOfStream);
        }
        match read_next_raw_sample(opened)? {
            RawSampleOutcome::Sample { sample, pts_secs } => {
                decoded_count += 1;
                let reached = seek_frame_reached_target(pts_secs, target_secs, decoded_count)
                    || seek_started.elapsed() >= MAX_SEEK_WALL_TIME;
                last_sample = Some((sample, pts_secs));
                if reached {
                    break;
                }
            }
            RawSampleOutcome::EndOfStream => break,
        }
    }

    let Some((sample, pts_secs)) = last_sample else {
        return Ok(SyncPlayerFrameOutcome::EndOfStream);
    };

    let mut batch = decode_sample_for_player(
        opened,
        &sample,
        pts_secs,
        max_width,
        zero_copy_enabled,
        frame_queue,
        recycle_rx,
        recycle_tx,
        true,
    )?;
    if let Some(payload) = batch.frames.pop() {
        let (out_w, out_h, frame_pts) = match &payload {
            DecodedPreviewPayload::Cpu(f) => (f.width, f.height, f.pts_secs),
            DecodedPreviewPayload::ZeroCopy(sf) => (sf.width, sf.height, sf.pts_secs),
        };
        Ok(SyncPlayerFrameOutcome::Frame {
            payload,
            pts_secs: frame_pts,
            out_w,
            out_h,
            used_gpu_convert: batch.used_gpu_convert,
            used_zero_copy: batch.used_zero_copy,
        })
    } else {
        Ok(SyncPlayerFrameOutcome::EndOfStream)
    }
}

struct PlaybackClock {
    base_pos: f64,
    start_instant: Instant,
    speed: f32,
    /// Subtle A/V drift rate trim (`0.985..=1.015`, default `1.0`) — smoothly eliminates
    /// 30–110 ms drift without ever jumping `base_pos` or visually speeding up video.
    drift_rate_scale: f64,
    last_sync_check: Instant,
}

impl PlaybackClock {
    fn new() -> Self {
        let now = Instant::now();
        Self {
            base_pos: 0.0,
            start_instant: now,
            speed: 1.0,
            drift_rate_scale: 1.0,
            last_sync_check: now,
        }
    }

    #[inline]
    fn current_pos(&self, playing: bool) -> f64 {
        if playing {
            self.base_pos
                + self.start_instant.elapsed().as_secs_f64()
                    * (self.speed as f64)
                    * self.drift_rate_scale
        } else {
            self.base_pos
        }
    }

    fn reset_at(&mut self, pos: f64) {
        let now = Instant::now();
        self.base_pos = pos.max(0.0);
        self.start_instant = now;
        self.drift_rate_scale = 1.0;
        self.last_sync_check = now;
    }

    fn set_speed(&mut self, new_speed: f32, playing: bool) -> f64 {
        let now_pos = self.current_pos(playing);
        self.base_pos = now_pos;
        self.start_instant = Instant::now();
        self.speed = new_speed.clamp(0.25, 2.0);
        self.drift_rate_scale = 1.0;
        now_pos
    }

    fn set_drift_rate_scale(&mut self, new_scale: f64, playing: bool) -> bool {
        if (self.drift_rate_scale - new_scale).abs() < 0.0005 {
            return false;
        }
        let now_pos = self.current_pos(playing);
        self.base_pos = now_pos;
        self.start_instant = Instant::now();
        self.drift_rate_scale = new_scale;
        true
    }

    fn sync_to_shared(&self, shared: &Arc<Mutex<SharedPreviewState>>, playing: bool, finished: bool) {
        let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
        g.base_pos = self.base_pos;
        g.start_instant = self.start_instant;
        g.playback_speed = self.speed;
        g.drift_rate_scale = self.drift_rate_scale;
        g.playing = playing;
        g.finished = finished;
        if !playing || finished || !speed_allows_audio(self.speed) {
            g.audio_clock_active = false;
        }
    }

    /// Keeps video smoothly locked to the EMA-filtered WASAPI audio clock at `1.0x`:
    /// - `|drift| <= 28 ms` (deadband): untouched (`1.0x`), zero micro-speedup/jitter.
    /// - `28..=110 ms`: imperceptible `±1.5%` rate slope (`0.985` / `1.015`), zero clock jumps.
    /// - `> 110 ms`: hard resync to recover from genuine desync.
    fn sync_with_audio_master(
        &mut self,
        shared: &Arc<Mutex<SharedPreviewState>>,
        perf: &Arc<Mutex<PerfSamples>>,
        playing: bool,
        finished: bool,
    ) {
        if !playing || finished || !speed_allows_audio(self.speed) {
            return;
        }
        if self.last_sync_check.elapsed() < Duration::from_millis(40) {
            return;
        }
        self.last_sync_check = Instant::now();

        let audio_pos_opt = {
            let g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.live_audio_pos()
        };
        let Some(audio_pos) = audio_pos_opt else {
            if self.set_drift_rate_scale(1.0, true) {
                self.sync_to_shared(shared, true, false);
            }
            return;
        };

        let video_pos = self.current_pos(true);
        let drift_secs = video_pos - audio_pos;
        let drift_ms = drift_secs * 1000.0;
        {
            let mut pf = perf.lock().unwrap_or_else(|e| e.into_inner());
            PerfSamples::push_capped(&mut pf.av_drift_ms, drift_ms as f32);
        }

        if drift_secs.abs() > 0.110 {
            // Hard resync only on genuine large desync (> 110 ms).
            self.reset_at(audio_pos);
            self.sync_to_shared(shared, true, false);
        } else if drift_secs.abs() > 0.028 {
            // Gentle ±1.5% speed slope for 28..110 ms drift (smooth, invisible convergence).
            let target_scale = if drift_secs > 0.0 { 0.985 } else { 1.015 };
            if self.set_drift_rate_scale(target_scale, true) {
                self.sync_to_shared(shared, true, false);
            }
        } else if self.set_drift_rate_scale(1.0, true) {
            // Inside ±28 ms deadband: lock cleanly at exact 1.000x.
            self.sync_to_shared(shared, true, false);
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_preview_thread(
    path: PathBuf,
    cmd_rx: mpsc::Receiver<PreviewCmd>,
    audio_tx: mpsc::Sender<PreviewAudioCmd>,
    frame_queue: Arc<Mutex<VecDeque<PreviewFrame>>>,
    recycle_rx: mpsc::Receiver<Vec<u8>>,
    recycle_tx: mpsc::Sender<Vec<u8>>,
    stop_flag: Arc<AtomicBool>,
    zero_copy_enabled: Arc<AtomicBool>,
    max_width_override: Option<u32>,
    shared: Arc<Mutex<SharedPreviewState>>,
    perf: Arc<Mutex<PerfSamples>>,
    on_state: Arc<dyn Fn() + Send + Sync>,
) {
    let _mf = match MfWorkerGuard::init() {
        Ok(g) => g,
        Err(err) => {
            shared.lock().unwrap_or_else(|e| e.into_inner()).error =
                Some(format!("Ошибка Media Foundation: {err:#}"));
            let _ = audio_tx.send(PreviewAudioCmd::Stop);
            on_state();
            return;
        }
    };

    let mut opened = match open_video_reader_hw(&path) {
        Ok(r) => r,
        Err(err) => {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.error = Some(format!("Не удалось открыть видео: {err:#}"));
            g.playing = false;
            drop(g);
            let _ = audio_tx.send(PreviewAudioCmd::Stop);
            on_state();
            return;
        }
    };

    {
        shared.lock().unwrap_or_else(|e| e.into_inner()).duration_secs = opened.duration_secs;
        let mut pf = perf.lock().unwrap_or_else(|e| e.into_inner());
        pf.hw_decode_active = opened.hw_decode_active;
        pf.src_width = opened.width;
        pf.src_height = opened.height;
    }

    let take_buf = |rx: &mpsc::Receiver<Vec<u8>>| -> Vec<u8> { rx.try_recv().unwrap_or_default() };

    let mut playing = true;
    let mut finished = false;
    let mut is_scrubbing = false;
    let mut clock = PlaybackClock::new();
    let mut last_queued_pts: f64 = -1.0;
    let mut last_notified_seq: u64 = 0;
    let mut was_zero_copy = zero_copy_enabled.load(Ordering::Relaxed);

    // Wake `egui` strictly once per video frame when the head of `frame_queue` reaches its PTS,
    // avoiding 165/240 Hz idle OpenGL repaints on high-refresh monitors.
    let notify_due_ui_frame = |frame_queue: &Arc<Mutex<VecDeque<PreviewFrame>>>,
                               logical_pos: f64,
                               last_notified_seq: &mut u64,
                               on_state: &Arc<dyn Fn() + Send + Sync>|
     -> Option<f64> {
        let front_info = {
            let q = frame_queue.lock().unwrap_or_else(|e| e.into_inner());
            q.front().map(|f| (f.seq, f.pts_secs))
        };
        if let Some((seq, pts)) = front_info {
            if pts <= logical_pos + 0.003 {
                if seq != *last_notified_seq {
                    *last_notified_seq = seq;
                    on_state();
                }
                return Some(0.0);
            }
            return Some(pts - logical_pos);
        }
        None
    };

    let current_max_width = || -> u32 {
        if let Some(w) = max_width_override {
            return w;
        }
        preview_max_width_for_mode(zero_copy_enabled.load(Ordering::Relaxed))
    };

    // Decode first frame immediately so UI paints right away, then start WASAPI audio from
    // the exact same `frame.pts_secs` so video and audio launch in lockstep.
    match read_next_sync_player_frame(
        &mut opened,
        current_max_width(),
        &zero_copy_enabled,
        &frame_queue,
        &recycle_rx,
        &recycle_tx,
    ) {
        Ok(SyncPlayerFrameOutcome::Frame {
            payload,
            pts_secs,
            out_w,
            out_h,
            used_gpu_convert,
            used_zero_copy,
        }) => {
            {
                let mut pf = perf.lock().unwrap_or_else(|e| e.into_inner());
                pf.gpu_convert_active = used_gpu_convert;
                pf.zero_copy_active = used_zero_copy;
                pf.out_width = out_w;
                pf.out_height = out_h;
            }
            was_zero_copy = used_zero_copy;
            last_queued_pts = pts_secs;
            clock.reset_at(pts_secs);
            clock.sync_to_shared(&shared, playing, false);
            let _ = audio_tx.send(PreviewAudioCmd::Seek {
                secs: pts_secs,
                playing: true,
                speed: clock.speed,
            });
            enqueue_preview_payload(
                &shared,
                &frame_queue,
                &recycle_tx,
                payload,
                playing,
                false,
                Some(&on_state),
            );
        }
        Ok(SyncPlayerFrameOutcome::EndOfStream) => {
            playing = false;
            finished = true;
            clock.sync_to_shared(&shared, false, true);
            let _ = audio_tx.send(PreviewAudioCmd::Pause);
            on_state();
        }
        Err(err) => {
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.playing = false;
            g.error = Some(format!("Ошибка декодирования: {err:#}"));
            drop(g);
            let _ = audio_tx.send(PreviewAudioCmd::Stop);
            on_state();
            return;
        }
    }

    while !stop_flag.load(Ordering::SeqCst) {
        let mut pending_seek: Option<(f64, bool)> = None;
        let mut stop_now = false;
        let mut speed_changed = false;
        let prev_playing = playing;

        let handle_cmd = |cmd: PreviewCmd,
                          playing: &mut bool,
                          finished: &mut bool,
                          is_scrubbing: &mut bool,
                          pending_seek: &mut Option<(f64, bool)>,
                          stop_now: &mut bool,
                          speed_changed: &mut bool,
                          clock: &mut PlaybackClock| {
            match cmd {
                PreviewCmd::Stop => *stop_now = true,
                PreviewCmd::Play => {
                    *is_scrubbing = false;
                    if *finished {
                        *pending_seek = Some((0.0, false));
                        *finished = false;
                    }
                    if !*playing {
                        let pos = clock.current_pos(false);
                        clock.reset_at(pos);
                        *playing = true;
                    }
                }
                PreviewCmd::Pause => {
                    if *playing {
                        let pos = clock.current_pos(!*is_scrubbing);
                        clock.reset_at(pos);
                        *playing = false;
                    }
                }
                PreviewCmd::TogglePlay => {
                    if *playing {
                        let pos = clock.current_pos(!*is_scrubbing);
                        clock.reset_at(pos);
                        *playing = false;
                    } else {
                        *is_scrubbing = false;
                        if *finished {
                            *pending_seek = Some((0.0, false));
                            *finished = false;
                        }
                        let pos = clock.current_pos(false);
                        clock.reset_at(pos);
                        *playing = true;
                    }
                }
                PreviewCmd::Seek(secs) => {
                    *is_scrubbing = false;
                    *pending_seek = Some((secs, false));
                    *finished = false;
                }
                PreviewCmd::Scrub(secs) => {
                    *is_scrubbing = true;
                    *pending_seek = Some((secs, true));
                    *finished = false;
                }
                PreviewCmd::SetSpeed(new_speed) => {
                    clock.set_speed(new_speed, *playing && !*is_scrubbing);
                    *speed_changed = true;
                }
            }
        };

        // Seamlessly clean up queued shared VRAM leases if UI triggered a runtime fallback
        // from WGL zero-copy to the 3-slot staging_ring.
        let cur_zero_copy = zero_copy_enabled.load(Ordering::Relaxed);
        if was_zero_copy && !cur_zero_copy {
            was_zero_copy = false;
            clear_frame_queue(&frame_queue, &recycle_tx);
            if let Some(ref mut gpu) = opened.gpu {
                gpu.reset_shared_in_flight();
            }
            perf.lock()
                .unwrap_or_else(|e| e.into_inner())
                .zero_copy_active = false;
            if !playing || is_scrubbing {
                // Re-decode current paused/scrubbed frame synchronously through staging_ring so UI repaints immediately.
                pending_seek = Some((clock.current_pos(false), is_scrubbing));
            }
        }

        if (!playing || is_scrubbing) && pending_seek.is_none() {
            match cmd_rx.recv_timeout(Duration::from_millis(35)) {
                Ok(cmd) => handle_cmd(
                    cmd,
                    &mut playing,
                    &mut finished,
                    &mut is_scrubbing,
                    &mut pending_seek,
                    &mut stop_now,
                    &mut speed_changed,
                    &mut clock,
                ),
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }

        while let Ok(cmd) = cmd_rx.try_recv() {
            handle_cmd(
                cmd,
                &mut playing,
                &mut finished,
                &mut is_scrubbing,
                &mut pending_seek,
                &mut stop_now,
                &mut speed_changed,
                &mut clock,
            );
        }

        if stop_now || stop_flag.load(Ordering::SeqCst) {
            break;
        }

        if let Some((target_secs, scrub_only)) = pending_seek {
            clear_frame_queue(&frame_queue, &recycle_tx);
            if let Some(ref mut gpu) = opened.gpu {
                gpu.reset_all_rings();
            }
            last_notified_seq = 0;
            let clamped = if opened.duration_secs > 0.0 {
                target_secs.clamp(0.0, (opened.duration_secs - 0.05).max(0.0))
            } else {
                target_secs.max(0.0)
            };
            // Always silence audio immediately before seeking so stale/intermediate audio never leaks.
            let _ = audio_tx.send(PreviewAudioCmd::Pause);
            let audio_play = !scrub_only && playing && speed_allows_audio(clock.speed);

            if let Err(err) = seek_reader_secs(&opened.reader, clamped) {
                warn!(error = %err, target_secs = clamped, "Preview seek failed");
                if audio_play {
                    let _ = audio_tx.send(PreviewAudioCmd::Seek {
                        secs: clamped,
                        playing: true,
                        speed: clock.speed,
                    });
                }
            } else if let Ok(SyncPlayerFrameOutcome::Frame {
                payload,
                pts_secs,
                out_w,
                out_h,
                used_gpu_convert,
                used_zero_copy,
            }) = read_accurate_seek_frame(
                &mut opened,
                clamped,
                current_max_width(),
                &zero_copy_enabled,
                &frame_queue,
                &recycle_rx,
                &recycle_tx,
                &stop_flag,
            ) {
                {
                    let mut pf = perf.lock().unwrap_or_else(|e| e.into_inner());
                    pf.gpu_convert_active = used_gpu_convert;
                    pf.zero_copy_active = used_zero_copy;
                    pf.out_width = out_w;
                    pf.out_height = out_h;
                }
                last_queued_pts = pts_secs;
                clock.reset_at(pts_secs);
                clock.sync_to_shared(&shared, playing, false);
                if audio_play {
                    // Launch audio strictly AFTER video landed on the exact target frame.
                    let _ = audio_tx.send(PreviewAudioCmd::Seek {
                        secs: pts_secs,
                        playing: true,
                        speed: clock.speed,
                    });
                }
                enqueue_preview_payload(
                    &shared,
                    &frame_queue,
                    &recycle_tx,
                    payload,
                    playing,
                    false,
                    Some(&on_state),
                );
            } else if audio_play {
                let _ = audio_tx.send(PreviewAudioCmd::Seek {
                    secs: clamped,
                    playing: true,
                    speed: clock.speed,
                });
            }
            continue;
        }

        if playing != prev_playing || speed_changed {
            if !playing {
                clear_frame_queue(&frame_queue, &recycle_tx);
                if let Some(ref mut gpu) = opened.gpu {
                    gpu.reset_all_rings();
                }
                last_notified_seq = 0;
            }
            clock.sync_to_shared(&shared, playing, finished);
            if !playing || is_scrubbing || !speed_allows_audio(clock.speed) {
                let _ = audio_tx.send(PreviewAudioCmd::Pause);
            } else {
                // Seek audio cleanly to exact current video clock on Resume or Speed change.
                let _ = audio_tx.send(PreviewAudioCmd::Seek {
                    secs: clock.current_pos(true),
                    playing: true,
                    speed: clock.speed,
                });
            }
            on_state();
        }

        if !playing || is_scrubbing {
            continue;
        }

        // Phase-lock video clock to live WASAPI audio master clock (when playing at 1.0x).
        clock.sync_with_audio_master(&shared, &perf, playing, finished);

        // Promote any GPU-finished zero-copy `GpuInFlight` frames into `frame_queue` BEFORE
        // checking queue/slot backpressure so completed VRAM textures become visible immediately
        // and we never over-submit when all 3 shared slots are already occupied.
        if zero_copy_enabled.load(Ordering::Relaxed) {
            if let Some(ref mut gpu) = opened.gpu {
                if let Ok(completed) = gpu.collect_completed_shared_frames(false) {
                    for sf in completed {
                        enqueue_preview_payload(
                            &shared,
                            &frame_queue,
                            &recycle_tx,
                            DecodedPreviewPayload::ZeroCopy(sf),
                            playing,
                            false,
                            None,
                        );
                    }
                }
            }
        }

        // Before checking whether the 3-frame lookahead queue is full:
        // 1) Evict any genuinely expired head frame (`pts < logical_pos - 35 ms`) so a brief UI
        //    hitch can never stall the decoder with stale frames.
        // 2) Wake `egui` strictly at the PTS of the front frame (60 Hz instead of 165 Hz).
        let now_pos = clock.current_pos(true);
        let q_len = {
            let mut q = frame_queue.lock().unwrap_or_else(|e| e.into_inner());
            let mut evicted = 0u64;
            while q.len() > 1
                && q.front()
                    .is_some_and(|f| f.pts_secs < now_pos - 0.035)
            {
                if let Some(stale) = q.pop_front() {
                    retire_preview_frame(stale, &recycle_tx);
                    evicted += 1;
                }
            }
            if evicted > 0 {
                perf.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .dropped_queue += evicted;
            }
            q.len()
        };
        let due_delta = notify_due_ui_frame(&frame_queue, now_pos, &mut last_notified_seq, &on_state);
        let zero_copy_slots_busy = zero_copy_enabled.load(Ordering::Relaxed)
            && opened
                .gpu
                .as_ref()
                .is_some_and(|g| !g.has_free_shared_slot());

        if q_len >= PREVIEW_QUEUE_CAP || zero_copy_slots_busy {
            let sleep_ms = match due_delta {
                Some(d) if d <= 0.002 => 2u64,
                Some(d) => ((d / clock.speed as f64) * 1000.0).clamp(1.0, 5.0) as u64,
                None => 3u64,
            };
            match cmd_rx.recv_timeout(Duration::from_millis(sleep_ms)) {
                Ok(cmd) => {
                    let prev_p = playing;
                    let mut sc = false;
                    handle_cmd(
                        cmd,
                        &mut playing,
                        &mut finished,
                        &mut is_scrubbing,
                        &mut pending_seek,
                        &mut stop_now,
                        &mut sc,
                        &mut clock,
                    );
                    // Coalesce any additional commands queued while sleeping so rapid drags only decode once.
                    while let Ok(next_cmd) = cmd_rx.try_recv() {
                        handle_cmd(
                            next_cmd,
                            &mut playing,
                            &mut finished,
                            &mut is_scrubbing,
                            &mut pending_seek,
                            &mut stop_now,
                            &mut sc,
                            &mut clock,
                        );
                    }
                    if stop_now || stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    if let Some((target_secs, scrub_only)) = pending_seek {
                        clear_frame_queue(&frame_queue, &recycle_tx);
                        if let Some(ref mut gpu) = opened.gpu {
                            gpu.reset_all_rings();
                        }
                        last_notified_seq = 0;
                        let clamped = if opened.duration_secs > 0.0 {
                            target_secs.clamp(0.0, (opened.duration_secs - 0.05).max(0.0))
                        } else {
                            target_secs.max(0.0)
                        };
                        let _ = audio_tx.send(PreviewAudioCmd::Pause);
                        let audio_play = !scrub_only && playing && speed_allows_audio(clock.speed);
                        let _ = seek_reader_secs(&opened.reader, clamped);
                        if let Ok(SyncPlayerFrameOutcome::Frame {
                            payload,
                            pts_secs,
                            out_w,
                            out_h,
                            used_gpu_convert,
                            used_zero_copy,
                        }) = read_accurate_seek_frame(
                            &mut opened,
                            clamped,
                            current_max_width(),
                            &zero_copy_enabled,
                            &frame_queue,
                            &recycle_rx,
                            &recycle_tx,
                            &stop_flag,
                        ) {
                            {
                                let mut pf = perf.lock().unwrap_or_else(|e| e.into_inner());
                                pf.gpu_convert_active = used_gpu_convert;
                                pf.zero_copy_active = used_zero_copy;
                                pf.out_width = out_w;
                                pf.out_height = out_h;
                            }
                            last_queued_pts = pts_secs;
                            clock.reset_at(pts_secs);
                            clock.sync_to_shared(&shared, playing, false);
                            if audio_play {
                                let _ = audio_tx.send(PreviewAudioCmd::Seek {
                                    secs: pts_secs,
                                    playing: true,
                                    speed: clock.speed,
                                });
                            }
                            enqueue_preview_payload(
                                &shared,
                                &frame_queue,
                                &recycle_tx,
                                payload,
                                playing,
                                false,
                                Some(&on_state),
                            );
                        } else if audio_play {
                            let _ = audio_tx.send(PreviewAudioCmd::Seek {
                                secs: clamped,
                                playing: true,
                                speed: clock.speed,
                            });
                        }
                    } else if playing != prev_p || sc {
                        if !playing {
                            clear_frame_queue(&frame_queue, &recycle_tx);
                            if let Some(ref mut gpu) = opened.gpu {
                                gpu.reset_all_rings();
                            }
                            last_notified_seq = 0;
                        }
                        clock.sync_to_shared(&shared, playing, finished);
                        if !playing || is_scrubbing || !speed_allows_audio(clock.speed) {
                            let _ = audio_tx.send(PreviewAudioCmd::Pause);
                        } else {
                            let _ = audio_tx.send(PreviewAudioCmd::Seek {
                                secs: clock.current_pos(true),
                                playing: true,
                                speed: clock.speed,
                            });
                        }
                        on_state();
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {
                    let wake_pos = clock.current_pos(true);
                    let _ = notify_due_ui_frame(
                        &frame_queue,
                        wake_pos,
                        &mut last_notified_seq,
                        &on_state,
                    );
                }
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            continue;
        }

        // Two-stage read: read raw IMFSample first, then apply gentle drop-to-clock BEFORE
        // pixel conversion! Never seeks on lag and keeps a smooth ~60 Hz display cadence.
        let t_read = Instant::now();
        let raw_res = read_next_raw_sample(&mut opened);
        let read_ms = t_read.elapsed().as_secs_f32() * 1000.0;
        match raw_res {
            Ok(RawSampleOutcome::Sample { sample, pts_secs }) => {
                {
                    let mut pf = perf.lock().unwrap_or_else(|e| e.into_inner());
                    PerfSamples::push_capped(&mut pf.read_sample_ms, read_ms);
                    pf.src_width = opened.width;
                    pf.src_height = opened.height;
                }
                let mut logical_pos = clock.current_pos(true);

                // Re-anchor cleanly if source timestamps jump backwards unexpectedly.
                if pts_secs + 0.5 < logical_pos && pts_secs < 0.1 {
                    clock.reset_at(pts_secs);
                    clock.sync_to_shared(&shared, playing, false);
                    logical_pos = pts_secs;
                    last_queued_pts = -1.0;
                }

                // Gentle drop-to-clock: drop genuinely expired frames (> 35 ms behind master clock)
                // without converting pixels or seeking.
                if pts_secs < logical_pos - 0.035 {
                    perf.lock().unwrap_or_else(|e| e.into_inner()).dropped_late += 1;
                    continue;
                }

                // Pace converted output to ~60 Hz wall cadence (`14 ms * speed` in media time) so
                // 90/120 FPS clips and 2.0x speed never waste GPU/CPU on redundant frames.
                let min_pts_step = 0.014 * (clock.speed as f64);
                if last_queued_pts >= 0.0
                    && pts_secs > last_queued_pts
                    && (pts_secs - last_queued_pts) < min_pts_step
                    && (opened.duration_secs <= 0.0 || pts_secs < opened.duration_secs - 0.05)
                {
                    perf.lock().unwrap_or_else(|e| e.into_inner()).dropped_paced += 1;
                    continue;
                }

                let t_conv = Instant::now();
                let conv_res = decode_sample_for_player(
                    &mut opened,
                    &sample,
                    pts_secs,
                    current_max_width(),
                    &zero_copy_enabled,
                    &frame_queue,
                    &recycle_rx,
                    &recycle_tx,
                    false,
                );
                let conv_ms = t_conv.elapsed().as_secs_f32() * 1000.0;
                match conv_res {
                    Ok(batch) => {
                        was_zero_copy = batch.used_zero_copy;
                        last_queued_pts = pts_secs;
                        if !batch.frames.is_empty() {
                            let (out_w, out_h) = match &batch.frames[0] {
                                DecodedPreviewPayload::Cpu(f) => (f.width, f.height),
                                DecodedPreviewPayload::ZeroCopy(sf) => (sf.width, sf.height),
                            };
                            {
                                let mut pf = perf.lock().unwrap_or_else(|e| e.into_inner());
                                pf.gpu_convert_active = batch.used_gpu_convert;
                                pf.zero_copy_active = batch.used_zero_copy;
                                PerfSamples::push_capped(&mut pf.convert_rgba_ms, conv_ms);
                                pf.out_width = out_w;
                                pf.out_height = out_h;
                            }
                            for payload in batch.frames {
                                enqueue_preview_payload(
                                    &shared,
                                    &frame_queue,
                                    &recycle_tx,
                                    payload,
                                    playing,
                                    false,
                                    None,
                                );
                            }
                            let _ = notify_due_ui_frame(
                                &frame_queue,
                                clock.current_pos(true),
                                &mut last_notified_seq,
                                &on_state,
                            );
                        } else {
                            // Priming (first 1-2 async frames): record submission time too.
                            let mut pf = perf.lock().unwrap_or_else(|e| e.into_inner());
                            pf.gpu_convert_active = batch.used_gpu_convert;
                            pf.zero_copy_active = batch.used_zero_copy;
                            PerfSamples::push_capped(&mut pf.convert_rgba_ms, conv_ms);
                        }
                    }
                    Err(err) => {
                        warn!(error = %err, "Skipped malformed preview frame");
                    }
                }
            }
            Ok(RawSampleOutcome::EndOfStream) => {
                // Flush remaining frames from either the zero-copy shared VRAM pool or the
                // 3-slot async staging ring before EOF.
                if let Some(ref mut gpu) = opened.gpu {
                    if let Ok(shared_tail) = gpu.collect_completed_shared_frames(true) {
                        for sf in shared_tail {
                            last_queued_pts = last_queued_pts.max(sf.pts_secs);
                            enqueue_preview_payload(
                                &shared,
                                &frame_queue,
                                &recycle_tx,
                                DecodedPreviewPayload::ZeroCopy(sf),
                                playing,
                                false,
                                None,
                            );
                        }
                    }
                    let tail_frames = gpu.drain_staging_ring(|| take_buf(&recycle_rx));
                    for frame in tail_frames {
                        last_queued_pts = last_queued_pts.max(frame.pts_secs);
                        enqueue_preview_payload(
                            &shared,
                            &frame_queue,
                            &recycle_tx,
                            DecodedPreviewPayload::Cpu(frame),
                            playing,
                            false,
                            None,
                        );
                    }
                }

                // Wait until the last buffered lookahead frames finish presenting on the UI clock
                // before marking EOF so the final ~50 ms of the clip is never cut off early!
                let end_pts = opened.duration_secs.max(last_queued_pts.max(0.0));
                while !stop_flag.load(Ordering::SeqCst) {
                    let cur = clock.current_pos(true);
                    let _ = notify_due_ui_frame(&frame_queue, cur, &mut last_notified_seq, &on_state);
                    let remaining_pts = end_pts - cur;
                    let q_empty = frame_queue
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .is_empty();
                    if q_empty && remaining_pts <= 0.015 {
                        break;
                    }
                    let wait_ms = ((remaining_pts.max(0.004) / clock.speed as f64) * 1000.0)
                        .clamp(2.0, 6.0) as u64;
                    match cmd_rx.recv_timeout(Duration::from_millis(wait_ms)) {
                        Ok(PreviewCmd::Stop) => {
                            stop_now = true;
                            break;
                        }
                        Ok(PreviewCmd::Seek(secs)) => {
                            is_scrubbing = false;
                            pending_seek = Some((secs, false));
                            break;
                        }
                        Ok(PreviewCmd::Scrub(secs)) => {
                            is_scrubbing = true;
                            pending_seek = Some((secs, true));
                            break;
                        }
                        Ok(PreviewCmd::Pause | PreviewCmd::TogglePlay) => {
                            let pos = clock.current_pos(true);
                            clock.reset_at(pos);
                            playing = false;
                            clear_frame_queue(&frame_queue, &recycle_tx);
                            if let Some(ref mut gpu) = opened.gpu {
                                gpu.reset_all_rings();
                            }
                            last_notified_seq = 0;
                            clock.sync_to_shared(&shared, false, false);
                            let _ = audio_tx.send(PreviewAudioCmd::Pause);
                            on_state();
                            break;
                        }
                        Ok(PreviewCmd::SetSpeed(s)) => {
                            clock.set_speed(s, true);
                            clock.sync_to_shared(&shared, true, false);
                            if !speed_allows_audio(clock.speed) {
                                let _ = audio_tx.send(PreviewAudioCmd::Pause);
                            } else {
                                let _ = audio_tx.send(PreviewAudioCmd::Seek {
                                    secs: clock.current_pos(true),
                                    playing: true,
                                    speed: clock.speed,
                                });
                            }
                            on_state();
                        }
                        Ok(PreviewCmd::Play) | Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            stop_now = true;
                            break;
                        }
                    }
                }

                if stop_now || stop_flag.load(Ordering::SeqCst) {
                    break;
                }
                if let Some((target_secs, scrub_only)) = pending_seek {
                    clear_frame_queue(&frame_queue, &recycle_tx);
                    if let Some(ref mut gpu) = opened.gpu {
                        gpu.reset_all_rings();
                    }
                    last_notified_seq = 0;
                    let clamped = if opened.duration_secs > 0.0 {
                        target_secs.clamp(0.0, (opened.duration_secs - 0.05).max(0.0))
                    } else {
                        target_secs.max(0.0)
                    };
                    let _ = audio_tx.send(PreviewAudioCmd::Pause);
                    let audio_play = !scrub_only && playing && speed_allows_audio(clock.speed);
                    let _ = seek_reader_secs(&opened.reader, clamped);
                    if let Ok(SyncPlayerFrameOutcome::Frame {
                        payload,
                        pts_secs,
                        out_w,
                        out_h,
                        used_gpu_convert,
                        used_zero_copy,
                    }) = read_accurate_seek_frame(
                        &mut opened,
                        clamped,
                        current_max_width(),
                        &zero_copy_enabled,
                        &frame_queue,
                        &recycle_rx,
                        &recycle_tx,
                        &stop_flag,
                    ) {
                        {
                            let mut pf = perf.lock().unwrap_or_else(|e| e.into_inner());
                            pf.gpu_convert_active = used_gpu_convert;
                            pf.zero_copy_active = used_zero_copy;
                            pf.out_width = out_w;
                            pf.out_height = out_h;
                        }
                        last_queued_pts = pts_secs;
                        clock.reset_at(pts_secs);
                        clock.sync_to_shared(&shared, playing, false);
                        if audio_play {
                            let _ = audio_tx.send(PreviewAudioCmd::Seek {
                                secs: pts_secs,
                                playing: true,
                                speed: clock.speed,
                            });
                        }
                        enqueue_preview_payload(
                            &shared,
                            &frame_queue,
                            &recycle_tx,
                            payload,
                            playing,
                            false,
                            Some(&on_state),
                        );
                    } else if audio_play {
                        let _ = audio_tx.send(PreviewAudioCmd::Seek {
                            secs: clamped,
                            playing: true,
                            speed: clock.speed,
                        });
                    }
                    continue;
                }
                if !playing {
                    continue;
                }

                playing = false;
                finished = true;
                clock.reset_at(end_pts);
                clock.sync_to_shared(&shared, false, true);
                let _ = audio_tx.send(PreviewAudioCmd::Pause);
                on_state();
            }
            Err(err) => {
                let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
                g.playing = false;
                g.error = Some(format!("Ошибка декодирования кадра: {err:#}"));
                drop(g);
                let _ = audio_tx.send(PreviewAudioCmd::Pause);
                on_state();
                break;
            }
        }
    }

    clear_frame_queue(&frame_queue, &recycle_tx);
    let _ = audio_tx.send(PreviewAudioCmd::Stop);
    // Explicitly drop IMFSourceReader BEFORE MfWorkerGuard calls MFShutdown/CoUninitialize.
    drop(opened);
}

// ---------------------------------------------------------------------------
// Preview Audio Thread (`MF_SOURCE_READER_FIRST_AUDIO_STREAM` -> WASAPI)
// ---------------------------------------------------------------------------

fn open_audio_reader(path: &Path) -> Result<IMFSourceReader> {
    let url = HSTRING::from(path.as_os_str());
    let reader = unsafe {
        MFCreateSourceReaderFromURL(&url, None)
            .with_context(|| format!("Audio MFCreateSourceReaderFromURL failed for {}", path.display()))?
    };

    unsafe {
        let _ = reader.SetStreamSelection(MF_SOURCE_READER_ALL_STREAMS.0 as u32, false);
        reader
            .SetStreamSelection(MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32, true)
            .context("No audio stream in clip")?;

        let out_type = MFCreateMediaType().context("MFCreateMediaType(Audio) failed")?;
        out_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)?;
        out_type.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_Float)?;
        out_type.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, PREVIEW_AUDIO_RATE)?;
        out_type.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, PREVIEW_AUDIO_CHANNELS as u32)?;
        out_type.SetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE, 32)?;
        let block_align = (PREVIEW_AUDIO_CHANNELS as u32) * 4;
        out_type.SetUINT32(&MF_MT_AUDIO_BLOCK_ALIGNMENT, block_align)?;
        out_type.SetUINT32(
            &MF_MT_AUDIO_AVG_BYTES_PER_SECOND,
            PREVIEW_AUDIO_RATE * block_align,
        )?;

        reader
            .SetCurrentMediaType(
                MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                None,
                &out_type,
            )
            .context("Failed to configure Float32 48kHz stereo on audio IMFSourceReader")?;
    }

    Ok(reader)
}

fn open_wasapi_render_client() -> Result<(IAudioClient, IAudioRenderClient, u32)> {
    let enumerator: IMMDeviceEnumerator = unsafe {
        CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL)
            .context("CoCreateInstance(MMDeviceEnumerator) failed")?
    };
    let device = unsafe {
        enumerator
            .GetDefaultAudioEndpoint(eRender, eConsole)
            .context("GetDefaultAudioEndpoint(eRender, eConsole) failed")?
    };
    let audio_client: IAudioClient = unsafe {
        device
            .Activate(CLSCTX_ALL, None)
            .context("IMMDevice::Activate(IAudioClient) failed")?
    };

    let block_align = PREVIEW_AUDIO_CHANNELS * 4;
    let wfx = WAVEFORMATEX {
        wFormatTag: WAVE_FORMAT_IEEE_FLOAT_TAG,
        nChannels: PREVIEW_AUDIO_CHANNELS,
        nSamplesPerSec: PREVIEW_AUDIO_RATE,
        nAvgBytesPerSec: PREVIEW_AUDIO_RATE * (block_align as u32),
        nBlockAlign: block_align,
        wBitsPerSample: 32,
        cbSize: 0,
    };

    // 150 ms shared-mode render buffer prevents underruns/crackling (including Bluetooth headsets)
    // while `audio_heard_pts = last_submitted_end_pts - padding_secs` keeps A/V sync exact.
    let buffer_duration_hns = 1_500_000i64;
    let flags = AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY;
    unsafe {
        audio_client
            .Initialize(
                AUDCLNT_SHAREMODE_SHARED,
                flags,
                buffer_duration_hns,
                0,
                &wfx,
                None,
            )
            .context("IAudioClient::Initialize(shared render) failed")?;
    }

    let buffer_frames = unsafe {
        audio_client
            .GetBufferSize()
            .context("IAudioClient::GetBufferSize failed")?
    };
    let render_client: IAudioRenderClient = unsafe {
        audio_client
            .GetService()
            .context("IAudioClient::GetService(IAudioRenderClient) failed")?
    };

    Ok((audio_client, render_client, buffer_frames))
}

enum AudioReadOutcome {
    Samples { pts_secs: f64, frames: usize },
    Empty,
    EndOfStream,
}

fn read_audio_samples_f32(
    reader: &IMFSourceReader,
    dst: &mut VecDeque<f32>,
) -> Result<AudioReadOutcome> {
    let mut flags = 0u32;
    let mut timestamp_hns = 0i64;
    let mut sample_opt = None;
    unsafe {
        reader
            .ReadSample(
                MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                0,
                None,
                Some(&mut flags),
                Some(&mut timestamp_hns),
                Some(&mut sample_opt),
            )
            .context("Audio IMFSourceReader::ReadSample failed")?;
    }
    if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
        return Ok(AudioReadOutcome::EndOfStream);
    }
    let Some(sample) = sample_opt else {
        return Ok(AudioReadOutcome::Empty);
    };
    let buffer: IMFMediaBuffer = unsafe {
        sample
            .ConvertToContiguousBuffer()
            .context("Audio ConvertToContiguousBuffer failed")?
    };
    let mut data_ptr = std::ptr::null_mut();
    let mut cur_len = 0u32;
    unsafe {
        buffer
            .Lock(&mut data_ptr, None, Some(&mut cur_len))
            .context("Audio IMFMediaBuffer::Lock failed")?;
    }
    let mut pushed_samples = 0usize;
    if !data_ptr.is_null() && cur_len >= 4 {
        let bytes = unsafe { std::slice::from_raw_parts(data_ptr as *const u8, cur_len as usize) };
        for chunk in bytes.chunks_exact(4) {
            dst.push_back(f32::from_le_bytes([chunk[0], chunk[1], chunk[2], chunk[3]]));
            pushed_samples += 1;
        }
    }
    unsafe {
        let _ = buffer.Unlock();
    }
    let frames = pushed_samples / (PREVIEW_AUDIO_CHANNELS as usize);
    Ok(AudioReadOutcome::Samples {
        pts_secs: (timestamp_hns.max(0) as f64) / 10_000_000.0,
        frames,
    })
}

fn stop_and_reset_wasapi(
    audio_client: &IAudioClient,
    started: &mut bool,
    queue: &mut VecDeque<f32>,
    shared: &Arc<Mutex<SharedPreviewState>>,
) {
    if *started {
        unsafe {
            let _ = audio_client.Stop();
        }
        *started = false;
    }
    unsafe {
        let _ = audio_client.Reset();
    }
    queue.clear();
    shared
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .audio_clock_active = false;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AudioSeekTrimAction {
    DropAll,
    TrimPrefix(usize),
    Aligned,
}

/// Computes how many leading frames to drop from an audio buffer after `SetCurrentPosition`
/// so no pre-target samples (`pts < target_pts`) ever play upon resuming after a seek.
fn compute_audio_trim_action(
    head_pts: f64,
    queued_frames: usize,
    target_pts: f64,
    sample_rate: f64,
) -> AudioSeekTrimAction {
    if queued_frames == 0 || sample_rate <= 0.0 {
        return AudioSeekTrimAction::DropAll;
    }
    let end_pts = head_pts + (queued_frames as f64) / sample_rate;
    if end_pts <= target_pts + 0.001 {
        return AudioSeekTrimAction::DropAll;
    }
    if head_pts < target_pts - 0.001 {
        let skip = ((target_pts - head_pts) * sample_rate).round() as usize;
        return AudioSeekTrimAction::TrimPrefix(skip.min(queued_frames));
    }
    AudioSeekTrimAction::Aligned
}

const AUDIO_SEEK_FADE_IN_FRAMES: usize = 192; // 4 ms @ 48 kHz prevents pop/click after seek

// ---------------------------------------------------------------------------
// Pitch-preserving Stereo WSOLA Time-Stretcher (48 kHz, 50% COLA Hann OLA)
// ---------------------------------------------------------------------------

const WSOLA_WIN_FRAMES: usize = 1920; // 40 ms @ 48 kHz
const WSOLA_HOP_FRAMES: usize = WSOLA_WIN_FRAMES / 2; // 20 ms synthesis hop (exact 50% COLA)
const WSOLA_SEARCH_FRAMES: usize = 480; // ±10 ms pitch-period search tolerance (down to 50 Hz)
const WSOLA_COARSE_STEP: usize = 4;

struct WsolaStage {
    tempo: f64,
    channels: usize,
    hann: Vec<f32>,
    in_buf: Vec<f32>,
    overlap: Vec<f32>,
    natural_ref: Vec<f32>,
    in_pos: f64,
    primed: bool,
}

impl WsolaStage {
    fn new(tempo: f64, channels: usize) -> Self {
        let mut hann = Vec::with_capacity(WSOLA_WIN_FRAMES);
        let inv_n = (2.0 * std::f64::consts::PI) / (WSOLA_WIN_FRAMES as f64);
        for i in 0..WSOLA_WIN_FRAMES {
            // Periodic Hann: w[i] + w[i + N/2] == 1.0 exactly (0 dB COLA ripple).
            let w = 0.5 * (1.0 - (inv_n * (i as f64)).cos());
            hann.push(w as f32);
        }
        Self {
            tempo: tempo.clamp(0.5, 2.0),
            channels,
            hann,
            in_buf: Vec::with_capacity((WSOLA_WIN_FRAMES + WSOLA_SEARCH_FRAMES * 2) * channels * 2),
            overlap: vec![0.0; WSOLA_HOP_FRAMES * channels],
            natural_ref: vec![0.0; WSOLA_HOP_FRAMES * channels],
            in_pos: 0.0,
            primed: false,
        }
    }

    fn reset(&mut self, tempo: f64) {
        self.tempo = tempo.clamp(0.5, 2.0);
        self.in_buf.clear();
        self.overlap.fill(0.0);
        self.natural_ref.fill(0.0);
        self.in_pos = 0.0;
        self.primed = false;
    }

    fn push_and_process(&mut self, input: &[f32], out: &mut Vec<f32>) {
        self.in_buf.extend_from_slice(input);
        let ch = self.channels;
        let win = WSOLA_WIN_FRAMES;
        let hop = WSOLA_HOP_FRAMES;
        let search = WSOLA_SEARCH_FRAMES;

        loop {
            let avail_frames = self.in_buf.len() / ch;
            if !self.primed {
                if avail_frames < win {
                    break;
                }
                // Prime first half-window directly without pitch-search distortion.
                out.reserve(hop * ch);
                for i in 0..hop {
                    for c in 0..ch {
                        out.push(self.in_buf[i * ch + c]);
                    }
                }
                for i in 0..hop {
                    let w_tail = self.hann[hop + i];
                    for c in 0..ch {
                        let s = self.in_buf[(hop + i) * ch + c];
                        self.overlap[i * ch + c] = s * w_tail;
                        self.natural_ref[i * ch + c] = s;
                    }
                }
                self.in_pos = (hop as f64) * self.tempo;
                self.primed = true;
                continue;
            }

            let nom = self.in_pos.round() as isize;
            let max_cand = (nom + search as isize).max(0) as usize;
            if max_cand + win > avail_frames {
                break;
            }

            let min_cand = (nom - search as isize).max(0) as usize;
            let cand_start = self.find_best_alignment(min_cand, max_cand);

            out.reserve(hop * ch);
            for i in 0..hop {
                let w_head = self.hann[i];
                let w_tail = self.hann[hop + i];
                let src_head = (cand_start + i) * ch;
                let src_tail = (cand_start + hop + i) * ch;
                let ov_idx = i * ch;
                for c in 0..ch {
                    let blended = self.overlap[ov_idx + c] + self.in_buf[src_head + c] * w_head;
                    out.push(blended);
                    let tail_s = self.in_buf[src_tail + c];
                    self.overlap[ov_idx + c] = tail_s * w_tail;
                    self.natural_ref[ov_idx + c] = tail_s;
                }
            }

            self.in_pos += (hop as f64) * self.tempo;

            // Trim consumed prefix cleanly while keeping `search` frames of lookbehind.
            let keep_from = (self.in_pos.floor() as isize - search as isize).max(0) as usize;
            if keep_from >= hop {
                self.in_buf.drain(0..keep_from * ch);
                self.in_pos -= keep_from as f64;
            }
        }
    }

    fn flush(&mut self, out: &mut Vec<f32>) {
        let ch = self.channels;
        let hop = WSOLA_HOP_FRAMES;
        if self.primed {
            out.extend_from_slice(&self.overlap);
            self.overlap.fill(0.0);
        } else if !self.in_buf.is_empty() {
            // Very short clip shorter than one 40 ms window: emit remaining samples cleanly.
            let rem_frames = (self.in_buf.len() / ch).min(hop);
            out.extend_from_slice(&self.in_buf[..rem_frames * ch]);
        }
        self.in_buf.clear();
        self.natural_ref.fill(0.0);
        self.in_pos = 0.0;
        self.primed = false;
    }

    fn find_best_alignment(&self, min_cand: usize, max_cand: usize) -> usize {
        if min_cand >= max_cand {
            return min_cand;
        }
        let ch = self.channels;
        let hop = WSOLA_HOP_FRAMES;

        let mut ref_energy = 0.0f32;
        let mut i = 0usize;
        while i < hop {
            let r = self.mono_ref(i, ch);
            ref_energy += r * r;
            i += 2;
        }
        if ref_energy < 1e-8 {
            return (min_cand + max_cand) / 2;
        }

        let score = |cand: usize, stride: usize| -> f32 {
            let mut dot = 0.0f32;
            let mut cand_e = 0.0f32;
            let mut j = 0usize;
            while j < hop {
                let r = self.mono_ref(j, ch);
                let x = self.mono_in(cand + j, ch);
                dot += r * x;
                cand_e += x * x;
                j += stride;
            }
            dot / (cand_e * ref_energy + 1e-12).sqrt()
        };

        // Coarse scan (step 4) followed by fine scan (±4) around the coarse peak.
        let mut best_pos = min_cand;
        let mut best_score = f32::NEG_INFINITY;
        let mut pos = min_cand;
        while pos <= max_cand {
            let s = score(pos, 4);
            if s > best_score {
                best_score = s;
                best_pos = pos;
            }
            pos = pos.saturating_add(WSOLA_COARSE_STEP);
        }

        let fine_lo = best_pos.saturating_sub(WSOLA_COARSE_STEP).max(min_cand);
        let fine_hi = best_pos.saturating_add(WSOLA_COARSE_STEP).min(max_cand);
        let mut fine_best = best_pos;
        let mut fine_score = f32::NEG_INFINITY;
        for cand in fine_lo..=fine_hi {
            let s = score(cand, 2);
            if s > fine_score {
                fine_score = s;
                fine_best = cand;
            }
        }
        fine_best
    }

    #[inline]
    fn mono_ref(&self, frame: usize, ch: usize) -> f32 {
        let base = frame * ch;
        if ch >= 2 {
            self.natural_ref[base] + self.natural_ref[base + 1]
        } else {
            self.natural_ref[base]
        }
    }

    #[inline]
    fn mono_in(&self, frame: usize, ch: usize) -> f32 {
        let base = frame * ch;
        if ch >= 2 {
            self.in_buf[base] + self.in_buf[base + 1]
        } else {
            self.in_buf[base]
        }
    }
}

/// Pitch-preserving stereo time-stretcher with bit-exact bypass at `1.0x` and automatic 2-stage
/// chaining (`sqrt(speed)` per stage) for extreme speeds (`< 0.5x` such as `0.25x`, or `> 2.0x`)
/// so voices stay natural without echo/metallic artifacts.
struct WsolaTimeStretcher {
    speed: f32,
    channels: usize,
    stages: Vec<WsolaStage>,
    scratch_a: Vec<f32>,
    scratch_b: Vec<f32>,
}

impl WsolaTimeStretcher {
    fn new(speed: f32, channels: usize) -> Self {
        let mut this = Self {
            speed: 1.0,
            channels,
            stages: Vec::new(),
            scratch_a: Vec::with_capacity(WSOLA_WIN_FRAMES * channels * 2),
            scratch_b: Vec::with_capacity(WSOLA_WIN_FRAMES * channels * 2),
        };
        this.reset_speed(speed);
        this
    }

    #[inline]
    fn is_bypass(&self) -> bool {
        (self.speed - 1.0).abs() < 0.005
    }

    fn reset_speed(&mut self, speed: f32) {
        let clamped = speed.clamp(0.25, 4.0);
        self.speed = clamped;
        self.scratch_a.clear();
        self.scratch_b.clear();
        if self.is_bypass() {
            self.stages.clear();
            return;
        }
        let s64 = clamped as f64;
        if !(0.5..=2.0).contains(&s64) {
            // Two cascaded stages (`sqrt(speed)` each, e.g. 0.5x -> 0.5x for 0.25x or 1.73x -> 1.73x for 3.0x).
            let per_stage = s64.sqrt();
            if self.stages.len() == 2 {
                self.stages[0].reset(per_stage);
                self.stages[1].reset(per_stage);
            } else {
                self.stages = vec![
                    WsolaStage::new(per_stage, self.channels),
                    WsolaStage::new(per_stage, self.channels),
                ];
            }
        } else if self.stages.len() == 1 {
            self.stages[0].reset(s64);
        } else {
            self.stages = vec![WsolaStage::new(s64, self.channels)];
        }
    }

    fn process_deque(&mut self, raw_in: &mut VecDeque<f32>, out_queue: &mut VecDeque<f32>) {
        if raw_in.is_empty() {
            return;
        }
        if self.is_bypass() {
            out_queue.extend(raw_in.drain(..));
            return;
        }
        self.scratch_a.clear();
        self.scratch_a.extend(raw_in.drain(..));
        match self.stages.len() {
            1 => {
                self.scratch_b.clear();
                self.stages[0].push_and_process(&self.scratch_a, &mut self.scratch_b);
                out_queue.extend(self.scratch_b.drain(..));
            }
            2 => {
                self.scratch_b.clear();
                self.stages[0].push_and_process(&self.scratch_a, &mut self.scratch_b);
                self.scratch_a.clear();
                self.stages[1].push_and_process(&self.scratch_b, &mut self.scratch_a);
                out_queue.extend(self.scratch_a.drain(..));
            }
            _ => {
                out_queue.extend(self.scratch_a.drain(..));
            }
        }
    }

    fn flush_to_deque(&mut self, out_queue: &mut VecDeque<f32>) {
        if self.is_bypass() {
            return;
        }
        match self.stages.len() {
            1 => {
                self.scratch_b.clear();
                self.stages[0].flush(&mut self.scratch_b);
                out_queue.extend(self.scratch_b.drain(..));
            }
            2 => {
                self.scratch_b.clear();
                self.stages[0].flush(&mut self.scratch_b);
                self.scratch_a.clear();
                self.stages[1].push_and_process(&self.scratch_b, &mut self.scratch_a);
                self.stages[1].flush(&mut self.scratch_a);
                out_queue.extend(self.scratch_a.drain(..));
            }
            _ => {}
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_preview_audio_thread(
    path: PathBuf,
    cmd_rx: mpsc::Receiver<PreviewAudioCmd>,
    stop_flag: Arc<AtomicBool>,
    scrubbing: Arc<AtomicBool>,
    shared: Arc<Mutex<SharedPreviewState>>,
    volume_bits: Arc<AtomicU32>,
    muted: Arc<AtomicBool>,
    on_state: Arc<dyn Fn() + Send + Sync>,
) {
    let _mf = match MfWorkerGuard::init() {
        Ok(g) => g,
        Err(_) => return,
    };

    let reader = match open_audio_reader(&path) {
        Ok(r) => r,
        Err(err) => {
            debug!(path = %path.display(), error = %err, "Clip has no decodable audio track for preview");
            return;
        }
    };

    let (audio_client, render_client, buffer_frames) = match open_wasapi_render_client() {
        Ok(v) => v,
        Err(err) => {
            warn!(error = %err, "Failed to initialize WASAPI render client for preview");
            drop(reader);
            return;
        }
    };

    {
        shared.lock().unwrap_or_else(|e| e.into_inner()).has_audio = true;
    }
    on_state();

    // Start paused until the video thread decodes frame 0 and sends `Seek { secs: frame0.pts, playing: true, speed }`
    // so both tracks launch from the exact same timestamp with zero initial A/V offset!
    let mut playing = false;
    let mut eof = false;
    let mut stretcher_flushed = false;
    let mut wasapi_started = false;
    let mut audio_speed: f32 = 1.0;
    let channels = PREVIEW_AUDIO_CHANNELS as usize;
    let sample_rate_f64 = PREVIEW_AUDIO_RATE as f64;
    let mut raw_pcm_queue: VecDeque<f32> =
        VecDeque::with_capacity((PREVIEW_AUDIO_RATE as usize) * channels / 2);
    let mut pcm_queue: VecDeque<f32> =
        VecDeque::with_capacity((PREVIEW_AUDIO_RATE as usize) * channels);
    let mut stretcher = WsolaTimeStretcher::new(1.0, channels);
    let mut queue_head_pts: Option<f64> = None;
    let mut last_submitted_end_pts: f64 = 0.0;
    let mut seek_trim_target: Option<f64> = None;
    let mut fade_in_remaining: usize = 0;
    // Monotonic EMA-smoothed WASAPI heard position to filter 10-15 ms GetCurrentPadding steps.
    // Used ONLY for video clock estimation — never alters the continuous PCM stream.
    let mut smoothed_heard_pts: Option<(f64, Instant)> = None;
    let mut last_underrun_warn: Option<Instant> = None;

    while !stop_flag.load(Ordering::SeqCst) {
        let mut stop_now = false;
        let handle = |cmd: PreviewAudioCmd,
                      stop_now: &mut bool,
                      playing: &mut bool,
                      eof: &mut bool,
                      stretcher_flushed: &mut bool,
                      wasapi_started: &mut bool,
                      audio_speed: &mut f32,
                      raw_pcm_queue: &mut VecDeque<f32>,
                      pcm_queue: &mut VecDeque<f32>,
                      stretcher: &mut WsolaTimeStretcher,
                      queue_head_pts: &mut Option<f64>,
                      last_submitted_end_pts: &mut f64,
                      seek_trim_target: &mut Option<f64>,
                      fade_in_remaining: &mut usize,
                      smoothed_heard_pts: &mut Option<(f64, Instant)>| match cmd {
            PreviewAudioCmd::Stop => *stop_now = true,
            PreviewAudioCmd::Pause => {
                *playing = false;
                *queue_head_pts = None;
                *seek_trim_target = None;
                *fade_in_remaining = 0;
                *smoothed_heard_pts = None;
                *stretcher_flushed = false;
                raw_pcm_queue.clear();
                stretcher.reset_speed(*audio_speed);
                stop_and_reset_wasapi(&audio_client, wasapi_started, pcm_queue, &shared);
            }
            PreviewAudioCmd::Seek {
                secs,
                playing: want_play,
                speed,
            } => {
                stop_and_reset_wasapi(&audio_client, wasapi_started, pcm_queue, &shared);
                raw_pcm_queue.clear();
                let clamped_speed = speed.clamp(0.25, 4.0);
                *audio_speed = clamped_speed;
                stretcher.reset_speed(clamped_speed);
                let _ = seek_reader_secs(&reader, secs);
                *queue_head_pts = None;
                *last_submitted_end_pts = secs.max(0.0);
                *seek_trim_target = Some(secs.max(0.0));
                *fade_in_remaining = AUDIO_SEEK_FADE_IN_FRAMES;
                *smoothed_heard_pts = None;
                *eof = false;
                *stretcher_flushed = false;
                *playing = want_play && !scrubbing.load(Ordering::SeqCst);
            }
        };

        // Hard scrub guard: while user is dragging the timeline, keep WASAPI stopped & flushed.
        if scrubbing.load(Ordering::SeqCst) {
            if wasapi_started || !pcm_queue.is_empty() || !raw_pcm_queue.is_empty() || playing {
                playing = false;
                queue_head_pts = None;
                seek_trim_target = None;
                fade_in_remaining = 0;
                smoothed_heard_pts = None;
                stretcher_flushed = false;
                raw_pcm_queue.clear();
                stretcher.reset_speed(audio_speed);
                stop_and_reset_wasapi(&audio_client, &mut wasapi_started, &mut pcm_queue, &shared);
            }
            match cmd_rx.recv_timeout(Duration::from_millis(8)) {
                Ok(cmd) => handle(
                    cmd,
                    &mut stop_now,
                    &mut playing,
                    &mut eof,
                    &mut stretcher_flushed,
                    &mut wasapi_started,
                    &mut audio_speed,
                    &mut raw_pcm_queue,
                    &mut pcm_queue,
                    &mut stretcher,
                    &mut queue_head_pts,
                    &mut last_submitted_end_pts,
                    &mut seek_trim_target,
                    &mut fade_in_remaining,
                    &mut smoothed_heard_pts,
                ),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if stop_now || stop_flag.load(Ordering::SeqCst) {
                break;
            }
            continue;
        }

        if !playing || (eof && pcm_queue.is_empty()) {
            match cmd_rx.recv_timeout(Duration::from_millis(12)) {
                Ok(cmd) => handle(
                    cmd,
                    &mut stop_now,
                    &mut playing,
                    &mut eof,
                    &mut stretcher_flushed,
                    &mut wasapi_started,
                    &mut audio_speed,
                    &mut raw_pcm_queue,
                    &mut pcm_queue,
                    &mut stretcher,
                    &mut queue_head_pts,
                    &mut last_submitted_end_pts,
                    &mut seek_trim_target,
                    &mut fade_in_remaining,
                    &mut smoothed_heard_pts,
                ),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        while let Ok(cmd) = cmd_rx.try_recv() {
            handle(
                cmd,
                &mut stop_now,
                &mut playing,
                &mut eof,
                &mut stretcher_flushed,
                &mut wasapi_started,
                &mut audio_speed,
                &mut raw_pcm_queue,
                &mut pcm_queue,
                &mut stretcher,
                &mut queue_head_pts,
                &mut last_submitted_end_pts,
                &mut seek_trim_target,
                &mut fade_in_remaining,
                &mut smoothed_heard_pts,
            );
        }
        if stop_now || stop_flag.load(Ordering::SeqCst) {
            break;
        }
        if !playing || (eof && pcm_queue.is_empty()) || scrubbing.load(Ordering::SeqCst) {
            continue;
        }

        let padding = unsafe { audio_client.GetCurrentPadding().unwrap_or(buffer_frames) };
        if wasapi_started && padding == 0 {
            if last_underrun_warn.is_none_or(|t| t.elapsed() >= Duration::from_secs(1)) {
                last_underrun_warn = Some(Instant::now());
                warn!(
                    buffer_frames,
                    pcm_queue_frames = pcm_queue.len() / channels,
                    audio_speed,
                    "Preview WASAPI audio buffer underrun detected (padding == 0)"
                );
            }
        }
        let avail_frames = buffer_frames.saturating_sub(padding);
        let needed_samples = (avail_frames as usize) * channels;

        while !eof && pcm_queue.len() < needed_samples {
            match read_audio_samples_f32(&reader, &mut raw_pcm_queue) {
                Ok(AudioReadOutcome::Samples { pts_secs, frames }) => {
                    if frames == 0 {
                        continue;
                    }
                    if queue_head_pts.is_none() {
                        queue_head_pts = Some(pts_secs);
                    }
                    // Drop all pre-target AAC samples (`pts < target_pts`) strictly once right after
                    // Start/Seek BEFORE time-stretching so audio resumes cleanly aligned at any speed.
                    if !wasapi_started {
                        if let Some(target) = seek_trim_target {
                            let head = queue_head_pts.unwrap_or(pts_secs);
                            let queued_frames = raw_pcm_queue.len() / channels;
                            match compute_audio_trim_action(
                                head,
                                queued_frames,
                                target,
                                sample_rate_f64,
                            ) {
                                AudioSeekTrimAction::DropAll => {
                                    raw_pcm_queue.clear();
                                    queue_head_pts = None;
                                    continue;
                                }
                                AudioSeekTrimAction::TrimPrefix(drop_f) => {
                                    raw_pcm_queue.drain(0..drop_f * channels);
                                    queue_head_pts = Some(head + drop_f as f64 / sample_rate_f64);
                                    seek_trim_target = None;
                                }
                                AudioSeekTrimAction::Aligned => {
                                    seek_trim_target = None;
                                }
                            }
                        }
                    }
                    if seek_trim_target.is_none() {
                        stretcher.process_deque(&mut raw_pcm_queue, &mut pcm_queue);
                    }
                }
                Ok(AudioReadOutcome::Empty) => {}
                Ok(AudioReadOutcome::EndOfStream) => {
                    eof = true;
                    break;
                }
                Err(_) => {
                    eof = true;
                    break;
                }
            }
        }
        if eof && !stretcher_flushed {
            if seek_trim_target.is_none() {
                stretcher.process_deque(&mut raw_pcm_queue, &mut pcm_queue);
                stretcher.flush_to_deque(&mut pcm_queue);
            }
            stretcher_flushed = true;
        }

        let speed_f64 = audio_speed as f64;

        // Wait for initial audio-start gap (e.g. a lossless-trimmed clip whose video keyframe
        // begins earlier than the first audio sample) STRICTLY ONCE before starting WASAPI!
        // Once `wasapi_started == true`, NEVER stop, pause, or reset WASAPI mid-stream.
        if !wasapi_started {
            if let Some(head_pts) = queue_head_pts {
                let cur_video_pos = {
                    let g = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if g.playing && !g.finished {
                        g.base_pos
                            + g.start_instant.elapsed().as_secs_f64()
                                * (g.playback_speed as f64)
                                * g.drift_rate_scale
                    } else {
                        g.base_pos
                    }
                };
                if head_pts > cur_video_pos + 0.045 * speed_f64 {
                    let wait_ms = (((head_pts - cur_video_pos - 0.010 * speed_f64) / speed_f64)
                        * 1000.0)
                        .clamp(2.0, 10.0) as u64;
                    match cmd_rx.recv_timeout(Duration::from_millis(wait_ms)) {
                        Ok(cmd) => handle(
                            cmd,
                            &mut stop_now,
                            &mut playing,
                            &mut eof,
                            &mut stretcher_flushed,
                            &mut wasapi_started,
                            &mut audio_speed,
                            &mut raw_pcm_queue,
                            &mut pcm_queue,
                            &mut stretcher,
                            &mut queue_head_pts,
                            &mut last_submitted_end_pts,
                            &mut seek_trim_target,
                            &mut fade_in_remaining,
                            &mut smoothed_heard_pts,
                        ),
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                        Err(mpsc::RecvTimeoutError::Disconnected) => break,
                    }
                    if stop_now || stop_flag.load(Ordering::SeqCst) {
                        break;
                    }
                    continue;
                }
            }
        }

        let ready_frames = (pcm_queue.len() / channels) as u32;
        let to_write = avail_frames.min(ready_frames);
        if to_write > 0 {
            let gain = if muted.load(Ordering::Relaxed) {
                0.0f32
            } else {
                f32::from_bits(volume_bits.load(Ordering::Relaxed)).clamp(0.0, 1.0)
            };
            if let Ok(dst_ptr) = unsafe { render_client.GetBuffer(to_write) } {
                let sample_count = (to_write as usize) * channels;
                if dst_ptr.is_null()
                    || !(dst_ptr as usize).is_multiple_of(std::mem::align_of::<f32>())
                {
                    unsafe {
                        let _ = render_client.ReleaseBuffer(0, 0);
                    }
                    continue;
                }
                let dst_slice =
                    unsafe { std::slice::from_raw_parts_mut(dst_ptr as *mut f32, sample_count) };
                for frame_out in dst_slice.chunks_exact_mut(channels) {
                    let ramp = if fade_in_remaining > 0 {
                        let done = AUDIO_SEEK_FADE_IN_FRAMES - fade_in_remaining;
                        fade_in_remaining -= 1;
                        (done as f32) / (AUDIO_SEEK_FADE_IN_FRAMES as f32)
                    } else {
                        1.0
                    };
                    let eff_gain = gain * ramp;
                    for slot in frame_out.iter_mut() {
                        let s = pcm_queue.pop_front().unwrap_or(0.0);
                        *slot = if s.is_finite() {
                            (s * eff_gain).clamp(-1.0, 1.0)
                        } else {
                            0.0
                        };
                    }
                }
                unsafe {
                    let _ = render_client.ReleaseBuffer(to_write, 0);
                }
                let dur_media = (to_write as f64 / sample_rate_f64) * speed_f64;
                let head = queue_head_pts.unwrap_or(last_submitted_end_pts);
                let new_head = head + dur_media;
                queue_head_pts = Some(new_head);
                last_submitted_end_pts = new_head;

                if !wasapi_started {
                    if unsafe { audio_client.Start() }.is_ok() {
                        wasapi_started = true;
                    }
                }
            }
        }

        // Reset EMA audio clock whenever WASAPI stops/resets on Pause or Seek.
        if !wasapi_started {
            smoothed_heard_pts = None;
        }

        // Publish EMA-smoothed live WASAPI playback position (filtering 10–15 ms hardware
        // `GetCurrentPadding()` staircase steps against monotonic `Instant`, scaled by `speed`).
        if wasapi_started {
            let cur_padding = unsafe { audio_client.GetCurrentPadding().unwrap_or(0) };
            let raw_heard = (last_submitted_end_pts
                - (cur_padding as f64 / sample_rate_f64) * speed_f64)
                .max(0.0);
            let now = Instant::now();
            let filtered_heard = match smoothed_heard_pts {
                Some((prev_pts, prev_t)) => {
                    let dt = now.duration_since(prev_t).as_secs_f64().clamp(0.0, 0.25);
                    let predicted = prev_pts + dt * speed_f64;
                    let err = raw_heard - predicted;
                    if err.abs() > 0.120 * speed_f64.max(1.0) {
                        raw_heard
                    } else {
                        (predicted + err * 0.08).max(prev_pts)
                    }
                }
                None => raw_heard,
            };
            smoothed_heard_pts = Some((filtered_heard, now));
            let mut g = shared.lock().unwrap_or_else(|e| e.into_inner());
            g.audio_clock_active = true;
            g.audio_heard_pts = filtered_heard;
            g.audio_heard_at = now;
        }

        match cmd_rx.recv_timeout(Duration::from_millis(5)) {
            Ok(cmd) => handle(
                cmd,
                &mut stop_now,
                &mut playing,
                &mut eof,
                &mut stretcher_flushed,
                &mut wasapi_started,
                &mut audio_speed,
                &mut raw_pcm_queue,
                &mut pcm_queue,
                &mut stretcher,
                &mut queue_head_pts,
                &mut last_submitted_end_pts,
                &mut seek_trim_target,
                &mut fade_in_remaining,
                &mut smoothed_heard_pts,
            ),
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }

    stop_and_reset_wasapi(&audio_client, &mut wasapi_started, &mut pcm_queue, &shared);
    drop(render_client);
    drop(audio_client);
    drop(reader);
}

// ---------------------------------------------------------------------------
// Background Audio Waveform Extractor & Full-Resolution PNG Frame Exporter
// ---------------------------------------------------------------------------

/// Extracts a lightweight normalized audio amplitude waveform (`bins` values in `0.0..=1.0`,
/// typically 180–240 bins = < 2 KB RAM) from the clip's audio stream for timeline rendering.
/// Returns an empty `Vec` if the clip has no audio stream or if `cancel` is triggered.
pub fn extract_clip_waveform(
    path: &Path,
    bins: usize,
    cancel: &AtomicBool,
) -> Result<Vec<f32>> {
    let bins = bins.clamp(32, 512);
    if cancel.load(Ordering::Relaxed) {
        return Ok(Vec::new());
    }
    let _mf = MfWorkerGuard::init()?;
    let reader = match open_audio_reader(path) {
        Ok(r) => r,
        Err(_) => return Ok(Vec::new()),
    };

    let duration_secs = query_reader_duration_secs(&reader);
    let mut bucket_peaks = vec![0.0f32; bins];
    let mut chunk_peaks: Vec<f32> = Vec::with_capacity(if duration_secs > 0.05 { 0 } else { 1024 });
    let mut any_samples = false;

    let sample_rate_f64 = PREVIEW_AUDIO_RATE as f64;
    let channels = PREVIEW_AUDIO_CHANNELS as usize;

    loop {
        if cancel.load(Ordering::Relaxed) {
            drop(reader);
            return Ok(Vec::new());
        }

        let mut flags = 0u32;
        let mut timestamp_hns = 0i64;
        let mut sample_opt = None;
        unsafe {
            reader
                .ReadSample(
                    MF_SOURCE_READER_FIRST_AUDIO_STREAM.0 as u32,
                    0,
                    None,
                    Some(&mut flags),
                    Some(&mut timestamp_hns),
                    Some(&mut sample_opt),
                )
                .context("Waveform Audio ReadSample failed")?;
        }

        if (flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
            break;
        }
        let Some(sample) = sample_opt else {
            continue;
        };

        let buffer: IMFMediaBuffer = unsafe {
            sample
                .ConvertToContiguousBuffer()
                .context("Waveform ConvertToContiguousBuffer failed")?
        };
        let mut data_ptr = std::ptr::null_mut();
        let mut cur_len = 0u32;
        unsafe {
            buffer
                .Lock(&mut data_ptr, None, Some(&mut cur_len))
                .context("Waveform IMFMediaBuffer::Lock failed")?;
        }

        if !data_ptr.is_null() && cur_len >= (channels * 4) as u32 {
            let bytes =
                unsafe { std::slice::from_raw_parts(data_ptr as *const u8, cur_len as usize) };
            let frame_bytes = channels * 4;
            let frame_count = bytes.len() / frame_bytes;
            if frame_count > 0 {
                any_samples = true;
                if duration_secs > 0.05 {
                    let base_pts = (timestamp_hns.max(0) as f64) / 10_000_000.0;
                    // Stride by 8 frames (~0.16 ms @ 48 kHz) — 8x faster with identical visual peaks.
                    let step = 8usize;
                    let mut fi = 0usize;
                    while fi < frame_count {
                        let off = fi * frame_bytes;
                        let l = f32::from_le_bytes([
                            bytes[off],
                            bytes[off + 1],
                            bytes[off + 2],
                            bytes[off + 3],
                        ]);
                        let r = f32::from_le_bytes([
                            bytes[off + 4],
                            bytes[off + 5],
                            bytes[off + 6],
                            bytes[off + 7],
                        ]);
                        let amp = l.abs().max(r.abs());
                        if amp.is_finite() {
                            let t = base_pts + (fi as f64 / sample_rate_f64);
                            let idx = (((t / duration_secs) * bins as f64).floor() as isize)
                                .clamp(0, (bins - 1) as isize) as usize;
                            if amp > bucket_peaks[idx] {
                                bucket_peaks[idx] = amp;
                            }
                        }
                        fi += step;
                    }
                } else {
                    let mut peak = 0.0f32;
                    let step = 8usize;
                    let mut fi = 0usize;
                    while fi < frame_count {
                        let off = fi * frame_bytes;
                        let l = f32::from_le_bytes([
                            bytes[off],
                            bytes[off + 1],
                            bytes[off + 2],
                            bytes[off + 3],
                        ]);
                        let r = f32::from_le_bytes([
                            bytes[off + 4],
                            bytes[off + 5],
                            bytes[off + 6],
                            bytes[off + 7],
                        ]);
                        let amp = l.abs().max(r.abs());
                        if amp.is_finite() && amp > peak {
                            peak = amp;
                        }
                        fi += step;
                    }
                    chunk_peaks.push(peak);
                }
            }
        }

        unsafe {
            let _ = buffer.Unlock();
        }
    }

    drop(reader);

    if !any_samples || cancel.load(Ordering::Relaxed) {
        return Ok(Vec::new());
    }

    if duration_secs <= 0.05 && !chunk_peaks.is_empty() {
        let total = chunk_peaks.len();
        for (i, &p) in chunk_peaks.iter().enumerate() {
            let idx = (i * bins / total).min(bins - 1);
            if p > bucket_peaks[idx] {
                bucket_peaks[idx] = p;
            }
        }
    }

    normalize_waveform_peaks(&mut bucket_peaks);
    Ok(bucket_peaks)
}

fn normalize_waveform_peaks(peaks: &mut [f32]) {
    let max_peak = peaks
        .iter()
        .copied()
        .fold(0.0f32, |acc, v| if v.is_finite() { acc.max(v) } else { acc });
    // Keep a gentle floor (0.04) so silent clips don't amplify dithering noise to 100%.
    let norm = max_peak.max(0.04);
    for v in peaks.iter_mut() {
        let lin = (*v / norm).clamp(0.0, 1.0);
        // Gentle perceptual curve (sqrt) makes voice + game gunfire both clearly readable.
        *v = lin.sqrt().clamp(0.0, 1.0);
    }
}

/// Extracts a single video frame at `position_secs` in **full native clip resolution**
/// (no 1280px preview downscale) and writes it atomically as PNG to `dst_path`.
pub fn save_clip_frame_png(
    clip_path: &Path,
    position_secs: f64,
    dst_path: &Path,
) -> Result<(u32, u32)> {
    let _mf = MfWorkerGuard::init()?;
    let mut opened = open_video_reader_hw(clip_path)?;
    let safe_pos = if position_secs.is_finite() {
        position_secs.max(0.0)
    } else {
        0.0
    };
    let target = if opened.duration_secs > 0.05 {
        safe_pos.clamp(0.0, (opened.duration_secs - 0.02).max(0.0))
    } else {
        safe_pos
    };
    let _ = seek_reader_secs(&opened.reader, target);

    // Walk forward up to a short GOP window to land on the exact frame closest to `target`
    // (or grab the first decoded frame if `target == 0.0` or EOF is reached).
    let mut best_frame: Option<DecodedRgbaFrame> = None;
    let mut best_dist = f64::MAX;
    for _ in 0..180 {
        match read_next_rgba_frame(&mut opened, 0)? {
            ReadFrameOutcome::Frame(frame) => {
                let dist = (frame.pts_secs - target).abs();
                let passed_target = frame.pts_secs >= target - 0.008;
                if dist <= best_dist || best_frame.is_none() {
                    best_dist = dist;
                    best_frame = Some(frame);
                }
                if passed_target {
                    break;
                }
            }
            ReadFrameOutcome::EndOfStream => break,
        }
    }
    drop(opened);

    let frame = best_frame.context("Не удалось декодировать кадр для сохранения PNG")?;
    let (w, h) = (frame.width, frame.height);
    let img: RgbaImage = ImageBuffer::from_raw(w, h, frame.rgba)
        .context("Некорректные размеры RGBA-буфера при сохранении PNG")?;

    save_png_atomic(&img, dst_path)?;
    Ok((w, h))
}

fn save_png_atomic(img: &RgbaImage, dst_path: &Path) -> Result<()> {
    if let Some(parent) = dst_path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let tmp_path = dst_path.with_extension("png.tmp");
    if let Err(err) = img.save_with_format(&tmp_path, image::ImageFormat::Png) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("Не удалось записать {}", dst_path.display()));
    }
    if let Err(err) = std::fs::rename(&tmp_path, dst_path) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err).with_context(|| format!("Не удалось переименовать в {}", dst_path.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waveform_normalization_preserves_silence_and_scales_peaks() {
        let mut silent = vec![0.0f32; 8];
        normalize_waveform_peaks(&mut silent);
        assert!(silent.iter().all(|&v| v == 0.0));

        let mut peaks = vec![0.0f32, 0.25, 0.5, 1.0];
        normalize_waveform_peaks(&mut peaks);
        assert!((peaks[0] - 0.0).abs() < 1e-6);
        assert!((peaks[1] - 0.5).abs() < 1e-5);
        assert!((peaks[3] - 1.0).abs() < 1e-6);
    }

    #[test]
    fn save_png_atomic_writes_valid_png_and_cleans_tmp() {
        let dir = std::env::temp_dir().join(format!("rust_replay_png_test_{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let dst = dir.join("clip_00-12.png");
        let img = RgbaImage::from_pixel(16, 16, Rgba([255, 77, 46, 255]));
        save_png_atomic(&img, &dst).expect("save_png_atomic should succeed with ImageFormat::Png");
        assert!(dst.exists());
        assert!(!dst.with_extension("png.tmp").exists());
        let decoded = image::open(&dst).expect("saved PNG must decode cleanly").to_rgba8();
        assert_eq!(decoded.dimensions(), (16, 16));
        assert_eq!(decoded.get_pixel(0, 0).0, [255, 77, 46, 255]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn shared_vram_pool_state_machine_and_raii_lease() {
        let pool = SharedVramPoolState::new();
        let gen1 = pool.generation();

        // Acquire and submit all 3 slots in order 0 -> 1 -> 2.
        for expected_idx in 0..SHARED_VRAM_SLOTS {
            let (idx, g) = pool.find_free_slot().expect("expected free slot");
            assert_eq!(idx, expected_idx);
            assert_eq!(g, gen1);
            assert!(pool.mark_in_flight(idx, g, expected_idx as f64 * 0.016));
        }
        // Pool is now full (`GpuInFlight` on all 3 slots) — never overwrites busy slots!
        assert!(pool.find_free_slot().is_none());

        // FIFO submission order check.
        let ordered = pool.in_flight_ordered(gen1);
        assert_eq!(ordered.len(), 3);
        assert_eq!((ordered[0].0, ordered[1].0, ordered[2].0), (0, 1, 2));

        // Promote slot 1 -> QueuedForUi -> lease -> UiPresenting -> Drop -> Free!
        assert_eq!(pool.promote_to_queued(1, gen1), Some(0.016));
        let lease1 = SharedSlotLease {
            pool: Arc::clone(&pool),
            slot_idx: 1,
            generation: gen1,
            shared_handle: 0x1111,
            all_slot_handles: [0x1000, 0x1111, 0x2222],
            adapter_luid: SharedAdapterLuid::default(),
            width: 1280,
            height: 720,
        };
        assert!(lease1.begin_presenting());
        assert_eq!(pool.slot_state(1), SlotState::UiPresenting);
        // Still no Free slot while slot 1 is presenting!
        assert!(pool.find_free_slot().is_none());

        // Dropping the RAII lease deterministically returns slot 1 (and ONLY slot 1) to Free.
        drop(lease1);
        assert_eq!(pool.slot_state(1), SlotState::Free);
        assert_eq!(pool.find_free_slot(), Some((1, gen1)));
    }

    #[test]
    fn shared_vram_stale_generation_lease_drop_is_ignored() {
        let pool = SharedVramPoolState::new();
        let gen1 = pool.generation();
        assert!(pool.mark_in_flight(0, gen1, 0.5));
        assert_eq!(pool.promote_to_queued(0, gen1), Some(0.5));

        let stale_lease = SharedSlotLease {
            pool: Arc::clone(&pool),
            slot_idx: 0,
            generation: gen1,
            shared_handle: 0xAAAA,
            all_slot_handles: [0xAAAA, 0xBBBB, 0xCCCC],
            adapter_luid: SharedAdapterLuid::default(),
            width: 1280,
            height: 720,
        };

        // Simulate processor rebuild / resolution change bumping generation.
        let gen2 = pool.bump_generation_and_reset();
        assert_ne!(gen1, gen2);
        assert!(!stale_lease.begin_presenting());

        // New generation occupies slot 0; dropping stale_lease must NOT corrupt gen2's slot 0!
        assert!(pool.mark_in_flight(0, gen2, 1.0));
        drop(stale_lease);
        assert!(matches!(
            pool.slot_state(0),
            SlotState::GpuInFlight { pts_secs, .. } if (pts_secs - 1.0).abs() < 1e-6
        ));
    }

    #[test]
    fn accurate_seek_tolerance_skips_pre_target_keyframes_and_caps_runaway() {
        // Target = 10.80s, keyframe starts at 10.00s -> skip intermediate frames until >= 10.788s.
        assert!(!seek_frame_reached_target(10.000, 10.800, 1));
        assert!(!seek_frame_reached_target(10.750, 10.800, 45));
        assert!(seek_frame_reached_target(10.790, 10.800, 48));
        assert!(seek_frame_reached_target(10.800, 10.800, 49));
        // Seeking to start (0.0s) lands immediately on frame 1.
        assert!(seek_frame_reached_target(0.000, 0.000, 1));
        // Safety cap prevents infinite decode loops on malformed files.
        assert!(seek_frame_reached_target(2.000, 10.800, MAX_SEEK_SKIP_FRAMES));
    }

    #[test]
    fn audio_seek_trim_drops_pre_target_samples_accurately() {
        let rate = 48_000.0;
        // Entire packet (10.00s .. 10.0213s) is before target 10.80s -> drop all.
        assert_eq!(
            compute_audio_trim_action(10.0, 1024, 10.8, rate),
            AudioSeekTrimAction::DropAll
        );
        // Packet straddles target (10.79s .. 10.8113s, target = 10.80s -> trim 480 frames).
        assert_eq!(
            compute_audio_trim_action(10.79, 1024, 10.80, rate),
            AudioSeekTrimAction::TrimPrefix(480)
        );
        // Packet starts at/after target -> already aligned, trim 0.
        assert_eq!(
            compute_audio_trim_action(10.80, 1024, 10.80, rate),
            AudioSeekTrimAction::Aligned
        );
    }

    #[test]
    fn wsola_bypass_at_1x_is_bit_exact() {
        let mut stretcher = WsolaTimeStretcher::new(1.0, 2);
        assert!(stretcher.is_bypass());
        let mut raw_in: VecDeque<f32> = (0..4096).map(|i| (i as f32 * 0.01).sin()).collect();
        let expected: Vec<f32> = raw_in.iter().copied().collect();
        let mut out = VecDeque::new();
        stretcher.process_deque(&mut raw_in, &mut out);
        stretcher.flush_to_deque(&mut out);
        assert_eq!(out.into_iter().collect::<Vec<f32>>(), expected);
    }

    #[test]
    fn wsola_time_stretch_preserves_pitch_and_duration_across_speeds() {
        let sr = 48_000.0f64;
        let freq = 440.0f64;
        let in_frames = 48_000usize; // 1.0 second of 440 Hz stereo sine wave
        let mut source_samples = Vec::with_capacity(in_frames * 2);
        for i in 0..in_frames {
            let v = (2.0 * std::f64::consts::PI * freq * (i as f64) / sr).sin() as f32 * 0.6;
            source_samples.push(v);
            source_samples.push(v);
        }

        for &speed in &[0.25f32, 0.5, 0.75, 1.5, 2.0, 3.0] {
            let mut stretcher = WsolaTimeStretcher::new(speed, 2);
            assert!(speed_allows_audio(speed));
            let mut raw = VecDeque::new();
            let mut out = VecDeque::new();
            // Feed in realistic 1024-frame AAC chunks to exercise streaming overlap-add.
            for chunk in source_samples.chunks(1024 * 2) {
                raw.extend(chunk.iter().copied());
                stretcher.process_deque(&mut raw, &mut out);
            }
            stretcher.flush_to_deque(&mut out);

            let out_frames = out.len() / 2;
            let expected_frames = (in_frames as f64) / (speed as f64);
            let rel_err = ((out_frames as f64) - expected_frames).abs() / expected_frames;
            assert!(
                rel_err < 0.08,
                "speed={speed}: out_frames={out_frames} vs expected={expected_frames:.0} (rel_err={rel_err:.3})"
            );

            // Samples must remain finite and well-bounded (no NaN / clipping explosion).
            let max_abs = out.iter().fold(0.0f32, |m, &x| {
                assert!(x.is_finite(), "non-finite sample at speed={speed}");
                m.max(x.abs())
            });
            assert!(
                max_abs > 0.25 && max_abs <= 1.05,
                "speed={speed}: unexpected peak amplitude {max_abs}"
            );

            // Verify pitch preservation in the middle 50% of the output via positive zero-crossings:
            // a 440 Hz tone must stay near 440 Hz regardless of playback speed!
            let left: Vec<f32> = out.iter().step_by(2).copied().collect();
            let start = left.len() / 4;
            let end = (left.len() * 3) / 4;
            let mut crossings = 0usize;
            for w in left[start..end].windows(2) {
                if w[0] <= 0.0 && w[1] > 0.0 {
                    crossings += 1;
                }
            }
            let measured_hz = (crossings as f64) * sr / ((end - start) as f64);
            assert!(
                (measured_hz - freq).abs() < 35.0,
                "speed={speed}: pitch drifted! measured={measured_hz:.1} Hz vs expected={freq} Hz"
            );
        }
    }

    #[test]
    fn preview_mode_uses_native_resolution_for_zero_copy_and_caps_cpu_fallback() {
        // GPU zero-copy: `0` means strictly native clip resolution (no downscaling).
        let zc_limit = preview_max_width_for_mode(true);
        assert_eq!(zc_limit, 0);
        assert_eq!(compute_downscale_size(2560, 1440, zc_limit), (2560, 1440));
        assert_eq!(compute_downscale_size(3840, 2160, zc_limit), (3840, 2160));
        assert_eq!(compute_downscale_size(1920, 1080, zc_limit), (1920, 1080));

        // CPU staging_ring fallback: caps at 1920 for 1440p/4K, preserves native for <= 1080p.
        let cpu_limit = preview_max_width_for_mode(false);
        assert_eq!(cpu_limit, 1920);
        assert_eq!(compute_downscale_size(2560, 1440, cpu_limit), (1920, 1080));
        assert_eq!(compute_downscale_size(1920, 1080, cpu_limit), (1920, 1080));
        assert_eq!(compute_downscale_size(1280, 960, cpu_limit), (1280, 960));
    }
}
