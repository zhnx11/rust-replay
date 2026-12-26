use std::ffi::{CStr, CString, c_void};
use std::num::NonZeroU32;

use anyhow::{Context, Result, bail};
use eframe::egui;
use eframe::glow::{self, HasContext};
use tracing::{info, warn};
use windows::Win32::Foundation::{HANDLE, HINSTANCE, HMODULE, HWND};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0,
    D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIAdapter, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{GetDC, HDC, ReleaseDC};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, WS_EX_TOOLWINDOW, WS_POPUP,
};
use windows::core::{HSTRING, Interface, PCSTR};

use replay_media::{SHARED_VRAM_SLOTS, SharedAdapterLuid, SharedSlotLease};

const WGL_ACCESS_READ_ONLY_NV: u32 = 0x0000;

type FnWglGetProcAddress = unsafe extern "system" fn(*const i8) -> *const c_void;
type FnWglGetCurrentContext = unsafe extern "system" fn() -> *mut c_void;
type FnWglCreateContext = unsafe extern "system" fn(HDC) -> *mut c_void;
type FnWglMakeCurrent = unsafe extern "system" fn(HDC, *mut c_void) -> i32;
type FnWglDeleteContext = unsafe extern "system" fn(*mut c_void) -> i32;

type FnWglDxSetResourceShareHandleNV = unsafe extern "system" fn(*mut c_void, HANDLE) -> i32;
type FnWglDxOpenDeviceNV = unsafe extern "system" fn(*mut c_void) -> HANDLE;
type FnWglDxCloseDeviceNV = unsafe extern "system" fn(HANDLE) -> i32;
type FnWglDxRegisterObjectNV =
    unsafe extern "system" fn(HANDLE, *mut c_void, u32, u32, u32) -> HANDLE;
type FnWglDxUnregisterObjectNV = unsafe extern "system" fn(HANDLE, HANDLE) -> i32;
type FnWglDxLockObjectsNV = unsafe extern "system" fn(HANDLE, i32, *mut HANDLE) -> i32;
type FnWglDxUnlockObjectsNV = unsafe extern "system" fn(HANDLE, i32, *mut HANDLE) -> i32;

#[derive(Clone, Copy)]
struct WglDxInteropFns {
    set_resource_share_handle: FnWglDxSetResourceShareHandleNV,
    open_device: FnWglDxOpenDeviceNV,
    close_device: FnWglDxCloseDeviceNV,
    register_object: FnWglDxRegisterObjectNV,
    unregister_object: FnWglDxUnregisterObjectNV,
    lock_objects: FnWglDxLockObjectsNV,
    unlock_objects: FnWglDxUnlockObjectsNV,
}

#[inline]
fn is_valid_wgl_proc(ptr: *const c_void) -> bool {
    let addr = ptr as usize;
    addr > 3 && addr != usize::MAX
}

fn load_module(name: &str) -> Result<HMODULE> {
    let wide = HSTRING::from(name);
    if let Ok(m) = unsafe { GetModuleHandleW(&wide) } {
        if !m.is_invalid() {
            return Ok(m);
        }
    }
    unsafe { LoadLibraryW(&wide).with_context(|| format!("LoadLibraryW({name}) failed")) }
}

unsafe fn get_dll_proc(module: HMODULE, symbol: &[u8]) -> Result<*const c_void> {
    let fp = unsafe { GetProcAddress(module, PCSTR(symbol.as_ptr())) }
        .with_context(|| format!("Missing symbol {:?}", String::from_utf8_lossy(symbol)))?;
    Ok(fp as *const c_void)
}

impl WglDxInteropFns {
    fn load_for_current_gl_context() -> Result<Self> {
        let ogl = load_module("opengl32.dll")?;
        let wgl_get_current_ctx: FnWglGetCurrentContext = unsafe {
            std::mem::transmute(get_dll_proc(ogl, b"wglGetCurrentContext\0")?)
        };
        let cur_ctx = unsafe { wgl_get_current_ctx() };
        if cur_ctx.is_null() {
            bail!("No current WGL OpenGL context on calling thread");
        }
        let wgl_get_proc: FnWglGetProcAddress = unsafe {
            std::mem::transmute(get_dll_proc(ogl, b"wglGetProcAddress\0")?)
        };

        let load_ext = |name: &'static [u8]| -> Result<*const c_void> {
            let ptr = unsafe { wgl_get_proc(name.as_ptr().cast()) };
            if !is_valid_wgl_proc(ptr) {
                let label = CStr::from_bytes_with_nul(name)
                    .map(|c| c.to_string_lossy().into_owned())
                    .unwrap_or_else(|_| "unknown".to_string());
                bail!("WGL extension function {label} is not supported by this OpenGL driver");
            }
            Ok(ptr)
        };

        unsafe {
            Ok(Self {
                set_resource_share_handle: std::mem::transmute(load_ext(
                    b"wglDXSetResourceShareHandleNV\0",
                )?),
                open_device: std::mem::transmute(load_ext(b"wglDXOpenDeviceNV\0")?),
                close_device: std::mem::transmute(load_ext(b"wglDXCloseDeviceNV\0")?),
                register_object: std::mem::transmute(load_ext(b"wglDXRegisterObjectNV\0")?),
                unregister_object: std::mem::transmute(load_ext(b"wglDXUnregisterObjectNV\0")?),
                lock_objects: std::mem::transmute(load_ext(b"wglDXLockObjectsNV\0")?),
                unlock_objects: std::mem::transmute(load_ext(b"wglDXUnlockObjectsNV\0")?),
            })
        }
    }
}

struct RegisteredInteropSlot {
    #[allow(dead_code)]
    d3d_tex: ID3D11Texture2D,
    gl_tex: glow::Texture,
    interop_obj: HANDLE,
    shared_handle: usize,
}

fn find_adapter_by_luid(luid: SharedAdapterLuid) -> Option<IDXGIAdapter> {
    if luid.low_part == 0 && luid.high_part == 0 {
        return None;
    }
    let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1().ok()? };
    let mut idx = 0u32;
    while let Ok(adapter) = unsafe { factory.EnumAdapters(idx) } {
        idx += 1;
        if let Ok(desc) = unsafe { adapter.GetDesc() } {
            if desc.AdapterLuid.LowPart == luid.low_part
                && desc.AdapterLuid.HighPart == luid.high_part
            {
                return Some(adapter);
            }
        }
    }
    None
}

fn create_ui_interop_d3d11_device(luid: SharedAdapterLuid) -> Result<(ID3D11Device, ID3D11DeviceContext)> {
    let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
    let adapter_opt = find_adapter_by_luid(luid);
    let driver_type = if adapter_opt.is_some() {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_HARDWARE
    };

    let mut dev_opt: Option<ID3D11Device> = None;
    let mut ctx_opt: Option<ID3D11DeviceContext> = None;
    let mut selected = D3D_FEATURE_LEVEL::default();

    unsafe {
        D3D11CreateDevice(
            adapter_opt.as_ref(),
            driver_type,
            HMODULE::default(),
            D3D11_CREATE_DEVICE_BGRA_SUPPORT,
            Some(&levels),
            D3D11_SDK_VERSION,
            Some(&mut dev_opt),
            Some(&mut selected),
            Some(&mut ctx_opt),
        )
        .context("D3D11CreateDevice(WGL interop UI device) failed")?;
    }

    let device = dev_opt.context("D3D11CreateDevice(WGL interop) returned None")?;
    let context = ctx_opt.context("D3D11CreateDevice(WGL interop context) returned None")?;
    if let Ok(mt) = device.cast::<ID3D11Multithread>() {
        unsafe {
            let _ = mt.SetMultithreadProtected(true);
        }
    }
    Ok((device, context))
}

/// Zero-copy D3D11 -> OpenGL (`glow`) video frame presenter backed by `WGL_NV_DX_interop2`.
///
/// Color & gamma contract:
/// - `PreviewGpuPipeline` writes BT.709 gamma-encoded `0..255` texels into shared
///   `DXGI_FORMAT_B8G8R8A8_UNORM` VRAM textures.
/// - `WGL_NV_DX_interop2` wraps `B8G8R8A8_UNORM` as a linear-unaware `GL_RGBA8` texture with
///   driver-level `BGRA -> RGBA` swizzling.
/// - `egui_glow` uses `srgb_textures = false` (`GL_RGBA8`) and samples gamma texels directly.
/// - `glBlitFramebuffer` copies into a persistent `GL_RGBA8` `display_tex` with
///   `GL_FRAMEBUFFER_SRGB` explicitly disabled and all GL bindings saved & restored, yielding
///   bit-exact colors with zero CPU readback and zero `ColorImage` upload.
pub struct WglDxInteropPresenter {
    fns: Option<WglDxInteropFns>,
    permanently_unsupported: bool,
    fallback_logged: bool,
    d3d_device: Option<ID3D11Device>,
    #[allow(dead_code)]
    d3d_context: Option<ID3D11DeviceContext>,
    adapter_luid: SharedAdapterLuid,
    dx_interop_handle: HANDLE,
    read_fbo: Option<glow::Framebuffer>,
    draw_fbo: Option<glow::Framebuffer>,
    display_tex: Option<glow::Texture>,
    display_tex_registered_in_eframe: bool,
    egui_tex_id: Option<egui::TextureId>,
    display_w: u32,
    display_h: u32,
    bound_generation: u64,
    slots_stale: bool,
    slots: Vec<RegisteredInteropSlot>,
    /// Verified Y-axis blit direction (`false` = `0..h -> 0..h`, `true` = `0..h -> h..0`).
    flip_y: bool,
}

impl Default for WglDxInteropPresenter {
    fn default() -> Self {
        Self::new()
    }
}

impl WglDxInteropPresenter {
    pub fn new() -> Self {
        Self {
            fns: None,
            permanently_unsupported: false,
            fallback_logged: false,
            d3d_device: None,
            d3d_context: None,
            adapter_luid: SharedAdapterLuid::default(),
            dx_interop_handle: HANDLE::default(),
            read_fbo: None,
            draw_fbo: None,
            display_tex: None,
            display_tex_registered_in_eframe: false,
            egui_tex_id: None,
            display_w: 0,
            display_h: 0,
            bound_generation: 0,
            slots_stale: false,
            slots: Vec::new(),
            flip_y: false,
        }
    }

    pub fn is_permanently_unsupported(&self) -> bool {
        self.permanently_unsupported
    }

    pub fn mark_slots_stale(&mut self) {
        self.slots_stale = true;
    }

    pub fn release_clip_slots_if_stale(&mut self, gl: &glow::Context) {
        if self.slots_stale {
            self.unregister_slots(gl);
            self.slots_stale = false;
        }
    }

    fn unregister_slots(&mut self, gl: &glow::Context) {
        if let Some(fns) = self.fns {
            if !self.dx_interop_handle.is_invalid() && !self.dx_interop_handle.0.is_null() {
                for slot in self.slots.drain(..) {
                    unsafe {
                        if !slot.interop_obj.is_invalid() && !slot.interop_obj.0.is_null() {
                            let _ = (fns.unregister_object)(self.dx_interop_handle, slot.interop_obj);
                        }
                        gl.delete_texture(slot.gl_tex);
                    }
                }
            }
        }
        self.slots.clear();
        self.bound_generation = 0;
    }

    fn teardown_device(&mut self, gl: &glow::Context) {
        self.unregister_slots(gl);
        if let Some(fns) = self.fns {
            if !self.dx_interop_handle.is_invalid() && !self.dx_interop_handle.0.is_null() {
                unsafe {
                    let _ = (fns.close_device)(self.dx_interop_handle);
                }
            }
        }
        self.dx_interop_handle = HANDLE::default();
        self.d3d_context = None;
        self.d3d_device = None;
    }

    /// Cleanly releases all WGL interop objects, FBOs, and D3D11 handles while `gl` is still live.
    pub fn destroy(&mut self, gl: Option<&glow::Context>) {
        if let Some(gl) = gl {
            self.teardown_device(gl);
            unsafe {
                if let Some(fbo) = self.read_fbo.take() {
                    gl.delete_framebuffer(fbo);
                }
                if let Some(fbo) = self.draw_fbo.take() {
                    gl.delete_framebuffer(fbo);
                }
                if !self.display_tex_registered_in_eframe {
                    if let Some(tex) = self.display_tex.take() {
                        gl.delete_texture(tex);
                    }
                }
            }
        } else {
            self.slots.clear();
            self.dx_interop_handle = HANDLE::default();
            self.d3d_context = None;
            self.d3d_device = None;
        }
    }

    fn ensure_interop_device(&mut self, gl: &glow::Context, luid: SharedAdapterLuid) -> Result<()> {
        if self.permanently_unsupported {
            bail!("WGL_NV_DX_interop2 previously marked unsupported");
        }
        if self.fns.is_none() {
            match WglDxInteropFns::load_for_current_gl_context() {
                Ok(fns) => {
                    info!("Loaded WGL_NV_DX_interop2 functions for zero-copy preview rendering");
                    self.fns = Some(fns);
                }
                Err(err) => {
                    self.permanently_unsupported = true;
                    return Err(err);
                }
            }
        }

        if let Some(ref dev) = self.d3d_device {
            if unsafe { dev.GetDeviceRemovedReason() }.is_err() || self.adapter_luid != luid {
                self.teardown_device(gl);
            }
        }

        if self.d3d_device.is_none()
            || self.dx_interop_handle.is_invalid()
            || self.dx_interop_handle.0.is_null()
        {
            let (dev, ctx) = create_ui_interop_d3d11_device(luid)?;
            let fns = self.fns.context("Missing WglDxInteropFns")?;
            let h_dev = unsafe { (fns.open_device)(dev.as_raw()) };
            if h_dev.is_invalid() || h_dev.0.is_null() {
                self.permanently_unsupported = true;
                bail!("wglDXOpenDeviceNV returned NULL for D3D11 device");
            }
            self.dx_interop_handle = h_dev;
            self.d3d_device = Some(dev);
            self.d3d_context = Some(ctx);
            self.adapter_luid = luid;
        }

        if self.read_fbo.is_none() {
            let fbo = unsafe {
                gl.create_framebuffer()
                    .map_err(|e| anyhow::anyhow!("glCreateFramebuffer(read) failed: {e}"))?
            };
            self.read_fbo = Some(fbo);
        }
        if self.draw_fbo.is_none() {
            let fbo = unsafe {
                gl.create_framebuffer()
                    .map_err(|e| anyhow::anyhow!("glCreateFramebuffer(draw) failed: {e}"))?
            };
            self.draw_fbo = Some(fbo);
        }

        Ok(())
    }

    fn ensure_display_texture(
        &mut self,
        gl: &glow::Context,
        width: u32,
        height: u32,
        mut register_eframe: Option<&mut dyn FnMut(glow::Texture) -> egui::TextureId>,
    ) -> Result<glow::Texture> {
        let need_alloc = self.display_tex.is_none()
            || self.display_w != width
            || self.display_h != height;

        let tex = match self.display_tex {
            Some(t) => t,
            None => {
                let created = unsafe {
                    gl.create_texture()
                        .map_err(|e| anyhow::anyhow!("glCreateTexture(display) failed: {e}"))?
                };
                self.display_tex = Some(created);
                created
            }
        };

        if need_alloc {
            unsafe {
                let prev_tex = gl.get_parameter_i32(glow::TEXTURE_BINDING_2D) as u32;
                gl.bind_texture(glow::TEXTURE_2D, Some(tex));
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MIN_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_MAG_FILTER,
                    glow::LINEAR as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_S,
                    glow::CLAMP_TO_EDGE as i32,
                );
                gl.tex_parameter_i32(
                    glow::TEXTURE_2D,
                    glow::TEXTURE_WRAP_T,
                    glow::CLAMP_TO_EDGE as i32,
                );
                // Strictly GL_RGBA8 (sRGB-unaware), matching egui_glow's `srgb_textures = false`!
                gl.tex_image_2d(
                    glow::TEXTURE_2D,
                    0,
                    glow::RGBA8 as i32,
                    width as i32,
                    height as i32,
                    0,
                    glow::RGBA,
                    glow::UNSIGNED_BYTE,
                    glow::PixelUnpackData::Slice(None),
                );
                let prev_native = NonZeroU32::new(prev_tex).map(glow::NativeTexture);
                gl.bind_texture(glow::TEXTURE_2D, prev_native);
            }
            self.display_w = width;
            self.display_h = height;
        }

        if self.egui_tex_id.is_none() {
            if let Some(ref mut reg_fn) = register_eframe {
                let id = reg_fn(tex);
                self.egui_tex_id = Some(id);
                self.display_tex_registered_in_eframe = true;
            }
        }

        Ok(tex)
    }

    fn ensure_registered_slots(
        &mut self,
        gl: &glow::Context,
        generation: u64,
        handles: [usize; SHARED_VRAM_SLOTS],
    ) -> Result<()> {
        let handles_match = self.slots.len() == SHARED_VRAM_SLOTS
            && self
                .slots
                .iter()
                .zip(handles.iter())
                .all(|(s, &h)| s.shared_handle == h);
        if !self.slots_stale && self.bound_generation == generation && handles_match {
            return Ok(());
        }

        self.unregister_slots(gl);
        self.slots_stale = false;

        let fns = self.fns.context("Missing WglDxInteropFns")?;
        let d3d_dev = self
            .d3d_device
            .as_ref()
            .context("Missing WGL interop ID3D11Device")?
            .clone();
        let dx_dev_handle = self.dx_interop_handle;

        let mut registered: Vec<RegisteredInteropSlot> = Vec::with_capacity(SHARED_VRAM_SLOTS);
        for &raw_handle in &handles {
            if raw_handle == 0 {
                for s in registered {
                    unsafe {
                        let _ = (fns.unregister_object)(dx_dev_handle, s.interop_obj);
                        gl.delete_texture(s.gl_tex);
                    }
                }
                bail!("Invalid null shared VRAM handle in zero-copy slot pool");
            }
            let win_handle = HANDLE(raw_handle as *mut c_void);
            let mut opened_opt: Option<ID3D11Texture2D> = None;
            if let Err(err) = unsafe { d3d_dev.OpenSharedResource(win_handle, &mut opened_opt) } {
                for s in registered {
                    unsafe {
                        let _ = (fns.unregister_object)(dx_dev_handle, s.interop_obj);
                        gl.delete_texture(s.gl_tex);
                    }
                }
                return Err(err).context("ID3D11Device::OpenSharedResource(WGL preview) failed");
            }
            let Some(d3d_tex) = opened_opt else {
                for s in registered {
                    unsafe {
                        let _ = (fns.unregister_object)(dx_dev_handle, s.interop_obj);
                        gl.delete_texture(s.gl_tex);
                    }
                }
                bail!("OpenSharedResource returned null texture");
            };

            let gl_tex = match unsafe { gl.create_texture() } {
                Ok(t) => t,
                Err(e) => {
                    for s in registered {
                        unsafe {
                            let _ = (fns.unregister_object)(dx_dev_handle, s.interop_obj);
                            gl.delete_texture(s.gl_tex);
                        }
                    }
                    bail!("glCreateTexture(interop slot) failed: {e}");
                }
            };

            unsafe {
                let _ = (fns.set_resource_share_handle)(d3d_tex.as_raw(), win_handle);
            }
            let mut interop_obj = unsafe {
                (fns.register_object)(
                    dx_dev_handle,
                    d3d_tex.as_raw(),
                    gl_tex.0.get(),
                    glow::TEXTURE_2D,
                    WGL_ACCESS_READ_ONLY_NV,
                )
            };
            if interop_obj.is_invalid() || interop_obj.0.is_null() {
                // Retry once without prior SetResourceShareHandleNV in case a driver already
                // tracked the share handle inside OpenSharedResource.
                let mut retry_opt: Option<ID3D11Texture2D> = None;
                if unsafe { d3d_dev.OpenSharedResource(win_handle, &mut retry_opt) }.is_ok() {
                    if let Some(retry_tex) = retry_opt {
                        let retry_obj = unsafe {
                            (fns.register_object)(
                                dx_dev_handle,
                                retry_tex.as_raw(),
                                gl_tex.0.get(),
                                glow::TEXTURE_2D,
                                WGL_ACCESS_READ_ONLY_NV,
                            )
                        };
                        if !retry_obj.is_invalid() && !retry_obj.0.is_null() {
                            interop_obj = retry_obj;
                            registered.push(RegisteredInteropSlot {
                                d3d_tex: retry_tex,
                                gl_tex,
                                interop_obj,
                                shared_handle: raw_handle,
                            });
                            continue;
                        }
                    }
                }
                unsafe {
                    gl.delete_texture(gl_tex);
                    for s in registered {
                        let _ = (fns.unregister_object)(dx_dev_handle, s.interop_obj);
                        gl.delete_texture(s.gl_tex);
                    }
                }
                bail!("wglDXRegisterObjectNV returned NULL for shared D3D11 B8G8R8A8 texture");
            }

            registered.push(RegisteredInteropSlot {
                d3d_tex,
                gl_tex,
                interop_obj,
                shared_handle: raw_handle,
            });
        }

        self.slots = registered;
        self.bound_generation = generation;
        Ok(())
    }

    /// Blits a GPU-completed shared D3D11 VRAM texture directly into the persistent `GL_RGBA8`
    /// `egui` texture via `WGL_NV_DX_interop2` + `glBlitFramebuffer` (zero CPU readback).
    /// Returns `Ok(None)` if `lease` belonged to a stale generation (already superseded by a clip
    /// switch or resolution change), so the caller skips painting without disabling zero-copy.
    pub fn present_lease_in_eframe(
        &mut self,
        gl: &glow::Context,
        lease: &SharedSlotLease,
        mut register_eframe: impl FnMut(glow::Texture) -> egui::TextureId,
    ) -> Result<Option<(egui::TextureId, egui::Vec2)>> {
        if !self.blit_lease_to_display(gl, lease, Some(&mut register_eframe))? {
            return Ok(None);
        }
        let tex_id = self
            .egui_tex_id
            .context("Zero-copy glow texture was not registered with eframe")?;
        Ok(Some((
            tex_id,
            egui::Vec2::new(lease.width() as f32, lease.height() as f32),
        )))
    }

    /// Headless benchmark / pixel-verification entry point (does not require `eframe::Frame`).
    pub fn present_lease_headless(
        &mut self,
        gl: &glow::Context,
        lease: &SharedSlotLease,
    ) -> Result<(u32, u32)> {
        let _ = self.blit_lease_to_display(gl, lease, None)?;
        Ok((lease.width(), lease.height()))
    }

    pub fn log_fallback_once(&mut self, err: &anyhow::Error) {
        if !self.fallback_logged {
            self.fallback_logged = true;
            warn!(
                error = %format!("{err:#}"),
                "Zero-copy WGL_NV_DX_interop2 unavailable; falling back seamlessly to 3-slot staging_ring"
            );
        }
    }

    fn blit_lease_to_display(
        &mut self,
        gl: &glow::Context,
        lease: &SharedSlotLease,
        register_eframe: Option<&mut dyn FnMut(glow::Texture) -> egui::TextureId>,
    ) -> Result<bool> {
        if !lease.begin_presenting() {
            // Stale generation lease after clip/resolution change — ignore cleanly.
            return Ok(false);
        }

        let w = lease.width();
        let h = lease.height();
        if w < 2 || h < 2 {
            bail!("Invalid zero-copy frame dimensions {w}x{h}");
        }

        self.ensure_interop_device(gl, lease.adapter_luid())?;
        let display_tex = self.ensure_display_texture(gl, w, h, register_eframe)?;
        self.ensure_registered_slots(gl, lease.generation(), lease.all_slot_handles())?;

        let slot_idx = lease.slot_idx();
        if slot_idx >= self.slots.len() {
            bail!("Zero-copy slot index {slot_idx} out of bounds");
        }

        let fns = self.fns.context("Missing WglDxInteropFns")?;
        let dx_dev_handle = self.dx_interop_handle;
        let read_fbo = self.read_fbo.context("Missing read FBO")?;
        let draw_fbo = self.draw_fbo.context("Missing draw FBO")?;
        let src_gl_tex = self.slots[slot_idx].gl_tex;
        let mut interop_obj = self.slots[slot_idx].interop_obj;

        let locked_ok = unsafe { (fns.lock_objects)(dx_dev_handle, 1, &mut interop_obj) != 0 };
        if !locked_ok {
            // Release stale/removed interop objects immediately so VRAM handles never linger.
            let dev_removed = self
                .d3d_device
                .as_ref()
                .is_some_and(|d| unsafe { d.GetDeviceRemovedReason() }.is_err());
            if dev_removed {
                self.teardown_device(gl);
            } else {
                self.unregister_slots(gl);
            }
            bail!("wglDXLockObjectsNV failed for shared D3D11 preview slot {slot_idx}");
        }

        // RAII guard guarantees FBO bindings, GL_FRAMEBUFFER_SRGB, GL_SCISSOR_TEST, texture
        // binding, and wglDXUnlockObjectsNV are ALWAYS restored even on early exit or panic.
        struct GlBlitGuard<'a> {
            gl: &'a glow::Context,
            unlock_fn: FnWglDxUnlockObjectsNV,
            dx_dev_handle: HANDLE,
            interop_obj: HANDLE,
            read_fbo: glow::Framebuffer,
            draw_fbo: glow::Framebuffer,
            prev_read_fbo: Option<glow::Framebuffer>,
            prev_draw_fbo: Option<glow::Framebuffer>,
            prev_tex_2d: Option<glow::Texture>,
            prev_srgb: bool,
            prev_scissor: bool,
        }

        impl Drop for GlBlitGuard<'_> {
            fn drop(&mut self) {
                unsafe {
                    self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(self.read_fbo));
                    self.gl.framebuffer_texture_2d(
                        glow::READ_FRAMEBUFFER,
                        glow::COLOR_ATTACHMENT0,
                        glow::TEXTURE_2D,
                        None,
                        0,
                    );
                    self.gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(self.draw_fbo));
                    self.gl.framebuffer_texture_2d(
                        glow::DRAW_FRAMEBUFFER,
                        glow::COLOR_ATTACHMENT0,
                        glow::TEXTURE_2D,
                        None,
                        0,
                    );
                    // Flush the OpenGL blit command buffer BEFORE unlocking the shared D3D11 object
                    // so NVIDIA's OpenGL driver releases the WDDM cross-device lock promptly instead
                    // of holding it until SwapBuffers.
                    self.gl.flush();
                    let mut obj = self.interop_obj;
                    let _ = (self.unlock_fn)(self.dx_dev_handle, 1, &mut obj);

                    self.gl.bind_framebuffer(glow::READ_FRAMEBUFFER, self.prev_read_fbo);
                    self.gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, self.prev_draw_fbo);
                    self.gl.bind_texture(glow::TEXTURE_2D, self.prev_tex_2d);
                    if self.prev_srgb {
                        self.gl.enable(glow::FRAMEBUFFER_SRGB);
                    } else {
                        self.gl.disable(glow::FRAMEBUFFER_SRGB);
                    }
                    if self.prev_scissor {
                        self.gl.enable(glow::SCISSOR_TEST);
                    } else {
                        self.gl.disable(glow::SCISSOR_TEST);
                    }
                }
            }
        }

        let prev_read_fbo =
            unsafe { NonZeroU32::new(gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING) as u32) }
                .map(glow::NativeFramebuffer);
        let prev_draw_fbo =
            unsafe { NonZeroU32::new(gl.get_parameter_i32(glow::DRAW_FRAMEBUFFER_BINDING) as u32) }
                .map(glow::NativeFramebuffer);
        let prev_tex_2d =
            unsafe { NonZeroU32::new(gl.get_parameter_i32(glow::TEXTURE_BINDING_2D) as u32) }
                .map(glow::NativeTexture);
        let prev_srgb = unsafe { gl.is_enabled(glow::FRAMEBUFFER_SRGB) };
        let prev_scissor = unsafe { gl.is_enabled(glow::SCISSOR_TEST) };

        let _guard = GlBlitGuard {
            gl,
            unlock_fn: fns.unlock_objects,
            dx_dev_handle,
            interop_obj,
            read_fbo,
            draw_fbo,
            prev_read_fbo,
            prev_draw_fbo,
            prev_tex_2d,
            prev_srgb,
            prev_scissor,
        };

        unsafe {
            if prev_srgb {
                gl.disable(glow::FRAMEBUFFER_SRGB);
            }
            if prev_scissor {
                gl.disable(glow::SCISSOR_TEST);
            }

            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(read_fbo));
            gl.framebuffer_texture_2d(
                glow::READ_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(src_gl_tex),
                0,
            );

            gl.bind_framebuffer(glow::DRAW_FRAMEBUFFER, Some(draw_fbo));
            gl.framebuffer_texture_2d(
                glow::DRAW_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(display_tex),
                0,
            );

            let (dst_y0, dst_y1) = if self.flip_y {
                (h as i32, 0)
            } else {
                (0, h as i32)
            };
            gl.blit_framebuffer(
                0,
                0,
                w as i32,
                h as i32,
                0,
                dst_y0,
                w as i32,
                dst_y1,
                glow::COLOR_BUFFER_BIT,
                glow::NEAREST,
            );
        }

        Ok(true)
    }

    /// Reads back `display_tex` RGBA bytes for `--test-preview` pixel/gamma/Y-orientation verification.
    pub fn read_display_rgba_for_test(&self, gl: &glow::Context) -> Result<(u32, u32, Vec<u8>)> {
        let tex = self.display_tex.context("No display_tex allocated")?;
        let fbo = self.read_fbo.context("No read_fbo allocated")?;
        let w = self.display_w;
        let h = self.display_h;
        let mut out = vec![0u8; (w as usize) * (h as usize) * 4];
        unsafe {
            let prev_read_fbo =
                NonZeroU32::new(gl.get_parameter_i32(glow::READ_FRAMEBUFFER_BINDING) as u32)
                    .map(glow::NativeFramebuffer);
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, Some(fbo));
            gl.framebuffer_texture_2d(
                glow::READ_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                Some(tex),
                0,
            );
            gl.read_pixels(
                0,
                0,
                w as i32,
                h as i32,
                glow::RGBA,
                glow::UNSIGNED_BYTE,
                glow::PixelPackData::Slice(Some(&mut out)),
            );
            gl.framebuffer_texture_2d(
                glow::READ_FRAMEBUFFER,
                glow::COLOR_ATTACHMENT0,
                glow::TEXTURE_2D,
                None,
                0,
            );
            gl.bind_framebuffer(glow::READ_FRAMEBUFFER, prev_read_fbo);
        }
        Ok((w, h, out))
    }
}

// ---------------------------------------------------------------------------
// Headless Win32 WGL + `glow::Context` harness for `--test-preview`
// ---------------------------------------------------------------------------

#[repr(C)]
struct RawPixelFormatDescriptor {
    n_size: u16,
    n_version: u16,
    dw_flags: u32,
    i_pixel_type: u8,
    c_color_bits: u8,
    c_red_bits: u8,
    c_red_shift: u8,
    c_green_bits: u8,
    c_green_shift: u8,
    c_blue_bits: u8,
    c_blue_shift: u8,
    c_alpha_bits: u8,
    c_alpha_shift: u8,
    c_accum_bits: u8,
    c_accum_red_bits: u8,
    c_accum_green_bits: u8,
    c_accum_blue_bits: u8,
    c_accum_alpha_bits: u8,
    c_depth_bits: u8,
    c_stencil_bits: u8,
    c_aux_buffers: u8,
    i_layer_type: u8,
    b_reserved: u8,
    dw_layer_mask: u32,
    dw_visible_mask: u32,
    dw_damage_mask: u32,
}

type FnChoosePixelFormat = unsafe extern "system" fn(HDC, *const RawPixelFormatDescriptor) -> i32;
type FnSetPixelFormat = unsafe extern "system" fn(HDC, i32, *const RawPixelFormatDescriptor) -> i32;

pub struct HeadlessWglContext {
    pub gl: glow::Context,
    hwnd: HWND,
    hdc: HDC,
    hglrc: *mut c_void,
    wgl_make_current: FnWglMakeCurrent,
    wgl_delete_context: FnWglDeleteContext,
}

impl HeadlessWglContext {
    pub fn new() -> Result<Self> {
        let gdi = load_module("gdi32.dll")?;
        let ogl = load_module("opengl32.dll")?;

        let choose_pf: FnChoosePixelFormat =
            unsafe { std::mem::transmute(get_dll_proc(gdi, b"ChoosePixelFormat\0")?) };
        let set_pf: FnSetPixelFormat =
            unsafe { std::mem::transmute(get_dll_proc(gdi, b"SetPixelFormat\0")?) };
        let wgl_create_context: FnWglCreateContext =
            unsafe { std::mem::transmute(get_dll_proc(ogl, b"wglCreateContext\0")?) };
        let wgl_make_current: FnWglMakeCurrent =
            unsafe { std::mem::transmute(get_dll_proc(ogl, b"wglMakeCurrent\0")?) };
        let wgl_delete_context: FnWglDeleteContext =
            unsafe { std::mem::transmute(get_dll_proc(ogl, b"wglDeleteContext\0")?) };
        let wgl_get_proc: FnWglGetProcAddress =
            unsafe { std::mem::transmute(get_dll_proc(ogl, b"wglGetProcAddress\0")?) };

        let class_name = HSTRING::from("STATIC");
        let win_name = HSTRING::from("rust-replay-wgl-bench");
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                &class_name,
                &win_name,
                WS_POPUP,
                0,
                0,
                16,
                16,
                None,
                None,
                Some(HINSTANCE::default()),
                None,
            )
            .context("CreateWindowExW(headless WGL window) failed")?
        };
        let hdc = unsafe { GetDC(Some(hwnd)) };
        if hdc.is_invalid() {
            unsafe {
                let _ = DestroyWindow(hwnd);
            }
            bail!("GetDC(headless WGL window) failed");
        }

        let pfd = RawPixelFormatDescriptor {
            n_size: std::mem::size_of::<RawPixelFormatDescriptor>() as u16,
            n_version: 1,
            dw_flags: 0x0000_0004 | 0x0000_0020 | 0x0000_0001, // PFD_DRAW_TO_WINDOW | PFD_SUPPORT_OPENGL | PFD_DOUBLEBUFFER
            i_pixel_type: 0,                                   // PFD_TYPE_RGBA
            c_color_bits: 32,
            c_red_bits: 0,
            c_red_shift: 0,
            c_green_bits: 0,
            c_green_shift: 0,
            c_blue_bits: 0,
            c_blue_shift: 0,
            c_alpha_bits: 8,
            c_alpha_shift: 0,
            c_accum_bits: 0,
            c_accum_red_bits: 0,
            c_accum_green_bits: 0,
            c_accum_blue_bits: 0,
            c_accum_alpha_bits: 0,
            c_depth_bits: 0,
            c_stencil_bits: 0,
            c_aux_buffers: 0,
            i_layer_type: 0,
            b_reserved: 0,
            dw_layer_mask: 0,
            dw_visible_mask: 0,
            dw_damage_mask: 0,
        };

        let pf = unsafe { choose_pf(hdc, &pfd) };
        if pf == 0 || unsafe { set_pf(hdc, pf, &pfd) } == 0 {
            unsafe {
                let _ = ReleaseDC(Some(hwnd), hdc);
                let _ = DestroyWindow(hwnd);
            }
            bail!("ChoosePixelFormat / SetPixelFormat failed for headless WGL context");
        }

        let hglrc = unsafe { wgl_create_context(hdc) };
        if hglrc.is_null() || unsafe { wgl_make_current(hdc, hglrc) } == 0 {
            unsafe {
                if !hglrc.is_null() {
                    let _ = wgl_delete_context(hglrc);
                }
                let _ = ReleaseDC(Some(hwnd), hdc);
                let _ = DestroyWindow(hwnd);
            }
            bail!("wglCreateContext / wglMakeCurrent failed for headless WGL context");
        }

        let gl = unsafe {
            glow::Context::from_loader_function_cstr(|name: &CStr| {
                let ext_ptr = wgl_get_proc(name.as_ptr());
                if is_valid_wgl_proc(ext_ptr) {
                    return ext_ptr;
                }
                if let Ok(c_str) = CString::new(name.to_bytes()) {
                    if let Some(fp) = GetProcAddress(ogl, PCSTR(c_str.as_ptr().cast())) {
                        return fp as *const c_void;
                    }
                }
                std::ptr::null()
            })
        };

        Ok(Self {
            gl,
            hwnd,
            hdc,
            hglrc,
            wgl_make_current,
            wgl_delete_context,
        })
    }
}

impl Drop for HeadlessWglContext {
    fn drop(&mut self) {
        unsafe {
            let _ = (self.wgl_make_current)(HDC::default(), std::ptr::null_mut());
            if !self.hglrc.is_null() {
                let _ = (self.wgl_delete_context)(self.hglrc);
            }
            let _ = ReleaseDC(Some(self.hwnd), self.hdc);
            let _ = DestroyWindow(self.hwnd);
        }
    }
}
