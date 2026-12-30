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
    AudioCaptureWorker, AudioDeviceInfo, AudioMode, AudioSessionAppInfo, ExtraAppLoopbackWorker,
    ExtraAppsMixer, MicMixerWorker, MicRuntimeControls, SharedMicPcm, SystemAudioRuntimeControls,
    current_foreground_game_process, current_foreground_pid, default_device_is_hands_free,
    enumerate_audio_session_apps, enumerate_microphones, enumerate_output_devices,
    find_audio_session_pid_for_exe, is_process_alive, process_exe_name_for_pid,
    resolve_best_audio_pid_for_window, spawn_extra_app_loopback_worker, spawn_game_audio_worker,
    spawn_mic_mixer_worker, spawn_mic_separate_worker, spawn_process_loopback_idle_worker,
    spawn_process_loopback_worker,
};
#[cfg(target_os = "windows")]
pub use capture::{
    CaptureOutcome, CursorOverlay, DesktopCapturer, WindowInfo, enumerate_windows,
    extract_exe_from_window_query, find_matching_window, resolve_window_target_pid,
};
#[cfg(target_os = "windows")]
pub use converter::{GpuConverter, SendTexture2D};
#[cfg(target_os = "windows")]
pub use d3d::{GraphicsContext, RuntimeGuard, SendDxgiManager};
