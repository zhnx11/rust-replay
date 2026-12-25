use anyhow::{Context, Result};
use tracing::{info, warn};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_FEATURE_LEVEL, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_SDK_VERSION, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread,
};
use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIDevice, IDXGIDevice1};
use windows::Win32::Media::MediaFoundation::{
    IMFDXGIDeviceManager, MF_VERSION, MFCreateDXGIDeviceManager, MFSTARTUP_FULL, MFShutdown,
    MFStartup,
};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::WinRT::{RO_INIT_MULTITHREADED, RoInitialize, RoUninitialize};
use windows::core::Interface;

/// RAII guard for WinRT/COM MTA + Media Foundation initialization.
/// Must be dropped *after* all WinRT / COM / MF objects have been released.
pub struct RuntimeGuard {
    winrt_initialized: bool,
    com_initialized: bool,
    mf_initialized: bool,
}

impl RuntimeGuard {
    pub fn init() -> Result<Self> {
        // Prefer RoInitialize(RO_INIT_MULTITHREADED) which initializes both WinRT (for WGC)
        // and the COM MTA apartment; fall back cleanly to CoInitializeEx if needed.
        let (winrt_initialized, com_initialized) = match unsafe { RoInitialize(RO_INIT_MULTITHREADED) }
        {
            Ok(()) => (true, false),
            Err(_) => {
                unsafe {
                    let hr = CoInitializeEx(None, COINIT_MULTITHREADED);
                    if hr.is_err() {
                        return Err(windows::core::Error::from(hr))
                            .context("CoInitializeEx(COINIT_MULTITHREADED) failed");
                    }
                }
                (false, true)
            }
        };

        let mut guard = Self {
            winrt_initialized,
            com_initialized,
            mf_initialized: false,
        };

        unsafe {
            MFStartup(MF_VERSION, MFSTARTUP_FULL).context("MFStartup failed")?;
        }
        guard.mf_initialized = true;

        Ok(guard)
    }
}

impl Drop for RuntimeGuard {
    fn drop(&mut self) {
        if self.mf_initialized {
            unsafe {
                let _ = MFShutdown();
            }
        }
        if self.winrt_initialized {
            unsafe {
                RoUninitialize();
            }
        }
        if self.com_initialized {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Thread-safe wrapper for passing a cloned `IMFDXGIDeviceManager` to the dedicated hardware
/// encoder thread (safe because both threads initialize COM MTA and D3D11 multithread protection).
pub struct SendDxgiManager(pub IMFDXGIDeviceManager);

// SAFETY: `IMFDXGIDeviceManager` is explicitly designed by Media Foundation to be shared across
// MTA threads (`LockDevice`/`UnlockDevice`), and the bound `ID3D11Device` has multithread
// protection enabled.
unsafe impl Send for SendDxgiManager {}

/// Shared D3D11 + Media Foundation DXGI Device Manager context.
/// Designed to be shared across capture, GPU conversion, and hardware encoding stages.
pub struct GraphicsContext {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub dxgi_manager: IMFDXGIDeviceManager,
    #[allow(dead_code)]
    pub reset_token: u32,
    pub adapter_name: String,
    pub vendor_id: u32,
}

impl GraphicsContext {
    pub fn new() -> Result<Self> {
        let feature_levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut selected_level = D3D_FEATURE_LEVEL::default();

        // Request both BGRA and VIDEO support for DXGI Desktop Duplication + D3D11 VideoProcessor + MF hardware MFTs.
        let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;

        let create_result = unsafe {
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                windows::Win32::Foundation::HMODULE::default(),
                flags,
                Some(&feature_levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut selected_level),
                Some(&mut context),
            )
        };

        if let Err(err) = create_result {
            tracing::warn!(
                ?err,
                "D3D11CreateDevice with VIDEO_SUPPORT failed, retrying with BGRA_SUPPORT only"
            );
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_HARDWARE,
                    windows::Win32::Foundation::HMODULE::default(),
                    D3D11_CREATE_DEVICE_FLAG(D3D11_CREATE_DEVICE_BGRA_SUPPORT.0),
                    Some(&feature_levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    Some(&mut selected_level),
                    Some(&mut context),
                )
                .context("D3D11CreateDevice failed")?;
            }
        }

        let device = device.context("D3D11CreateDevice returned null device")?;
        let context = context.context("D3D11CreateDevice returned null context")?;

        // Enable multithread protection because Media Foundation hardware MFTs access the device concurrently.
        let multithread: ID3D11Multithread = device
            .cast()
            .context("Failed to query ID3D11Multithread from ID3D11Device")?;
        unsafe {
            let _ = multithread.SetMultithreadProtected(true);
        }

        // Keep default Windows GPU scheduling priority (0) so the recorder never preempts
        // game render queues or causes frametime spikes, while keeping frame latency minimal.
        Self::configure_dxgi_latency(&device);

        // Query GPU adapter description and PCI VendorId for diagnostics & adaptive encoder tuning.
        let (adapter_name, vendor_id) =
            Self::query_adapter_info(&device).unwrap_or_else(|_| ("Unknown GPU".into(), 0));
        info!(
            adapter = %adapter_name,
            vendor_id = format_args!("0x{:04x}", vendor_id),
            feature_level = format_args!("0x{:x}", selected_level.0),
            gpu_priority = 0,
            "D3D11 device initialized with multithread protection (default GPU priority)"
        );

        // Create IMFDXGIDeviceManager and bind our D3D11 device for zero-copy hardware encoding.
        let mut reset_token: u32 = 0;
        let mut dxgi_manager: Option<IMFDXGIDeviceManager> = None;
        unsafe {
            MFCreateDXGIDeviceManager(&mut reset_token, &mut dxgi_manager)
                .context("MFCreateDXGIDeviceManager failed")?;
        }
        let dxgi_manager =
            dxgi_manager.context("MFCreateDXGIDeviceManager returned null manager")?;

        unsafe {
            dxgi_manager
                .ResetDevice(&device, reset_token)
                .context("IMFDXGIDeviceManager::ResetDevice failed")?;
        }

        Ok(Self {
            device,
            context,
            dxgi_manager,
            reset_token,
            adapter_name,
            vendor_id,
        })
    }

    fn configure_dxgi_latency(device: &ID3D11Device) {
        if let Ok(dxgi_device1) = device.cast::<IDXGIDevice1>() {
            match unsafe { dxgi_device1.SetMaximumFrameLatency(1) } {
                Ok(()) => info!("Set IDXGIDevice1::SetMaximumFrameLatency(1) for minimal queue latency"),
                Err(err) => warn!(?err, "IDXGIDevice1::SetMaximumFrameLatency(1) failed"),
            }
        }
    }

    fn query_adapter_info(device: &ID3D11Device) -> Result<(String, u32)> {
        let dxgi_device: IDXGIDevice = device.cast()?;
        let adapter: IDXGIAdapter = unsafe { dxgi_device.GetAdapter()? };
        let desc = unsafe { adapter.GetDesc()? };
        let len = desc
            .Description
            .iter()
            .position(|&c| c == 0)
            .unwrap_or(desc.Description.len());
        Ok((
            String::from_utf16_lossy(&desc.Description[..len]),
            desc.VendorId,
        ))
    }
}
