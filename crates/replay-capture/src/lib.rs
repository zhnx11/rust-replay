#[cfg(target_os = "windows")]
pub mod audio_capture;
#[cfg(target_os = "windows")]
pub mod capture;
#[cfg(target_os = "windows")]
pub mod converter;
#[cfg(target_os = "windows")]
pub mod d3d;

#[cfg(target_os = "windows")]
pub use audio_capture::{
    AudioCaptureWorker, AudioDeviceInfo, AudioMode, MicMixerWorker, MicRuntimeControls,
    SharedMicPcm, SystemAudioRuntimeControls, current_foreground_game_process,
    current_foreground_pid, enumerate_microphones, enumerate_output_devices, is_process_alive,
    process_exe_name_for_pid, spawn_game_audio_worker, spawn_mic_mixer_worker,
    spawn_mic_separate_worker, spawn_process_loopback_worker,
};
#[cfg(target_os = "windows")]
pub use capture::{
    CaptureOutcome, DesktopCapturer, WindowInfo, enumerate_windows, find_matching_window,
};
#[cfg(target_os = "windows")]
pub use converter::{GpuConverter, SendTexture2D};
#[cfg(target_os = "windows")]
pub use d3d::{GraphicsContext, RuntimeGuard, SendDxgiManager};
