use std::f32::consts::PI;
use std::path::Path;
use std::sync::Mutex;

use anyhow::{Context, Result, bail};
use global_hotkey::hotkey::{Code, HotKey, Modifiers};
use replay_core::SaveSoundPreset;
use tracing::{info, warn};
use windows::Win32::Media::Audio::{
    PlaySoundW, SND_ASYNC, SND_FILENAME, SND_FLAGS, SND_MEMORY, SND_NODEFAULT,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_SET_VALUE, REG_OPTION_NON_VOLATILE, REG_SZ, RegCloseKey,
    RegCreateKeyExW, RegDeleteValueW, RegSetValueExW,
};
use windows::core::{HSTRING, PCWSTR};

const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const AUTOSTART_VALUE_NAME: &str = "RustReplay";

/// Keeps the active in-memory WAV buffer alive across async `PlaySoundW(SND_MEMORY | SND_ASYNC)`
/// playback so WinMM never reads freed memory.
static ACTIVE_SOUND_BUF: Mutex<Option<Vec<u8>>> = Mutex::new(None);

/// Plays a pleasant, non-blocking save confirmation sound via Win32 `PlaySoundW`.
/// Built-in presets (`Chime`, `Pop`, `Shutter`) are synthesized directly into a 16-bit 44.1 kHz
/// mono PCM WAV in memory with smooth attack/decay envelopes (zero clicks, zero external files).
pub fn play_save_sound(preset: SaveSoundPreset, volume: f32, custom_path: Option<&Path>) {
    let vol = volume.clamp(0.1, 1.0);

    if preset == SaveSoundPreset::Custom {
        if let Some(path) = custom_path {
            if !path.as_os_str().is_empty() && path.exists() {
                if let Ok(mut wav_bytes) = std::fs::read(path) {
                    if scale_pcm16_wav_in_place(&mut wav_bytes, vol) {
                        play_wav_memory_async(wav_bytes);
                        return;
                    }
                }
                // Non-PCM16 WAV: let WinMM play directly by filename asynchronously.
                let wide = HSTRING::from(path.as_os_str());
                unsafe {
                    let _ = PlaySoundW(
                        PCWSTR(wide.as_ptr()),
                        None,
                        SND_FILENAME | SND_ASYNC | SND_NODEFAULT,
                    );
                }
                return;
            }
            warn!(
                path = %path.display(),
                "Custom save sound .wav not found; falling back to Chime preset"
            );
        }
    }

    let effective_preset = match preset {
        SaveSoundPreset::Custom => SaveSoundPreset::Chime,
        other => other,
    };
    let wav = synthesize_preset_wav(effective_preset, vol);
    play_wav_memory_async(wav);
}

fn play_wav_memory_async(wav_bytes: Vec<u8>) {
    let Ok(mut guard) = ACTIVE_SOUND_BUF.lock() else {
        return;
    };
    // Stop any previous async playback first so WinMM releases the prior buffer before replacement.
    unsafe {
        let _ = PlaySoundW(PCWSTR::null(), None, SND_FLAGS(0));
    }
    *guard = Some(wav_bytes);
    if let Some(ref buf) = *guard {
        let ptr = buf.as_ptr() as *const u16;
        unsafe {
            let _ = PlaySoundW(
                PCWSTR(ptr),
                None,
                SND_MEMORY | SND_ASYNC | SND_NODEFAULT,
            );
        }
    }
}

fn synthesize_preset_wav(preset: SaveSoundPreset, volume: f32) -> Vec<u8> {
    const SAMPLE_RATE: u32 = 44_100;
    let sr = SAMPLE_RATE as f32;
    let gain = volume.clamp(0.1, 1.0) * 0.72;

    let samples: Vec<i16> = match preset {
        SaveSoundPreset::Chime | SaveSoundPreset::Custom => {
            // Two soft ascending sine tones with gentle 2nd harmonic: C6 (1046.5 Hz) -> G6 (1568 Hz), ~230 ms.
            let total_secs = 0.235f32;
            let count = (sr * total_secs) as usize;
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                let t = i as f32 / sr;
                let mut sig = 0.0f32;

                // Tone 1: C6
                if t < 0.175 {
                    let attack = raised_cosine_attack(t, 0.006);
                    let env = attack * (-t * 16.5).exp();
                    let w1 = 2.0 * PI * 1046.50 * t;
                    sig += env * (0.84 * w1.sin() + 0.16 * (2.0 * w1).sin());
                }

                // Tone 2: G6 (starts at 68 ms for warm overlapping interval)
                let t2 = t - 0.068;
                if t2 >= 0.0 {
                    let attack = raised_cosine_attack(t2, 0.006);
                    let env = attack * (-t2 * 14.5).exp();
                    let w2 = 2.0 * PI * 1567.98 * t2;
                    sig += env * (0.86 * w2.sin() + 0.14 * (2.0 * w2).sin());
                }

                let tail = raised_cosine_release(t, total_secs, 0.020);
                out.push(sample_to_i16(sig * tail * gain));
            }
            out
        }
        SaveSoundPreset::Pop => {
            // Soft upward pitch sweep 420 -> 760 Hz over 80 ms using exact integrated phase.
            let total_secs = 0.080f32;
            let count = (sr * total_secs) as usize;
            let f0 = 420.0f32;
            let f1 = 760.0f32;
            let slope = (f1 - f0) / total_secs;
            let mut out = Vec::with_capacity(count);
            for i in 0..count {
                let t = i as f32 / sr;
                let phase = 2.0 * PI * (f0 * t + 0.5 * slope * t * t);
                let attack = raised_cosine_attack(t, 0.004);
                let env = attack * (-t * 36.0).exp();
                let tail = raised_cosine_release(t, total_secs, 0.010);
                let sig = 0.88 * phase.sin() + 0.12 * (2.0 * phase).sin();
                out.push(sample_to_i16(sig * env * tail * gain * 1.15));
            }
            out
        }
        SaveSoundPreset::Shutter => {
            // Crisp mechanical camera shutter double micro-click (~60 ms).
            let total_secs = 0.060f32;
            let count = (sr * total_secs) as usize;
            let mut out = Vec::with_capacity(count);
            let mut lcg: u32 = 0x1234_5678;
            let mut lp_noise = 0.0f32;
            for i in 0..count {
                let t = i as f32 / sr;
                lcg = lcg.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                let white = ((lcg >> 16) as f32 / 32768.0) - 1.0;
                lp_noise = lp_noise * 0.65 + white * 0.35;
                let hp_click = white - lp_noise;

                let mut sig = 0.0f32;
                if t < 0.020 {
                    let a = raised_cosine_attack(t, 0.0012);
                    let e = a * (-t * 210.0).exp();
                    let body = (2.0 * PI * 920.0 * t).sin() * 0.55;
                    sig += e * (body + hp_click * 0.85);
                }
                let t2 = t - 0.025;
                if t2 >= 0.0 && t2 < 0.028 {
                    let a = raised_cosine_attack(t2, 0.0012);
                    let e = a * (-t2 * 185.0).exp();
                    let body = (2.0 * PI * 1380.0 * t2).sin() * 0.45;
                    sig += e * (body + hp_click * 0.65) * 0.78;
                }

                let tail = raised_cosine_release(t, total_secs, 0.006);
                out.push(sample_to_i16(sig * tail * gain * 1.2));
            }
            out
        }
    };

    encode_pcm16_mono_wav(SAMPLE_RATE, &samples)
}

#[inline]
fn raised_cosine_attack(t: f32, attack_secs: f32) -> f32 {
    if t <= 0.0 {
        0.0
    } else if t < attack_secs {
        0.5 * (1.0 - (PI * t / attack_secs).cos())
    } else {
        1.0
    }
}

#[inline]
fn raised_cosine_release(t: f32, total_secs: f32, release_secs: f32) -> f32 {
    let start = total_secs - release_secs;
    if t <= start {
        1.0
    } else if t >= total_secs {
        0.0
    } else {
        let u = (t - start) / release_secs;
        0.5 * (1.0 + (PI * u).cos())
    }
}

#[inline]
fn sample_to_i16(v: f32) -> i16 {
    let soft = v.tanh().clamp(-1.0, 1.0);
    (soft * 32767.0).round() as i16
}

fn encode_pcm16_mono_wav(sample_rate: u32, samples: &[i16]) -> Vec<u8> {
    let data_bytes = (samples.len() * 2) as u32;
    let riff_size = 36u32.saturating_add(data_bytes);
    let byte_rate = sample_rate * 2;
    let mut wav = Vec::with_capacity(44 + data_bytes as usize);

    wav.extend_from_slice(b"RIFF");
    wav.extend_from_slice(&riff_size.to_le_bytes());
    wav.extend_from_slice(b"WAVE");

    wav.extend_from_slice(b"fmt ");
    wav.extend_from_slice(&16u32.to_le_bytes()); // PCM chunk size
    wav.extend_from_slice(&1u16.to_le_bytes()); // PCM format
    wav.extend_from_slice(&1u16.to_le_bytes()); // Mono
    wav.extend_from_slice(&sample_rate.to_le_bytes());
    wav.extend_from_slice(&byte_rate.to_le_bytes());
    wav.extend_from_slice(&2u16.to_le_bytes()); // Block align
    wav.extend_from_slice(&16u16.to_le_bytes()); // Bits per sample

    wav.extend_from_slice(b"data");
    wav.extend_from_slice(&data_bytes.to_le_bytes());
    for &s in samples {
        wav.extend_from_slice(&s.to_le_bytes());
    }
    wav
}

/// Scales a standard uncompressed 16-bit PCM WAV buffer in-place by `volume` (`0.1..=1.0`).
/// Returns `true` if recognized as PCM-16 WAV and scaled safely.
fn scale_pcm16_wav_in_place(wav: &mut [u8], volume: f32) -> bool {
    if wav.len() < 44 || &wav[0..4] != b"RIFF" || &wav[8..12] != b"WAVE" {
        return false;
    }
    let mut pos = 12usize;
    let mut is_pcm16 = false;
    while pos + 8 <= wav.len() {
        let id = [wav[pos], wav[pos + 1], wav[pos + 2], wav[pos + 3]];
        let size = u32::from_le_bytes([wav[pos + 4], wav[pos + 5], wav[pos + 6], wav[pos + 7]])
            as usize;
        let data_start = pos + 8;
        let data_end = data_start.saturating_add(size).min(wav.len());

        if &id == b"fmt " && size >= 16 && data_end >= data_start + 16 {
            let audio_fmt = u16::from_le_bytes([wav[data_start], wav[data_start + 1]]);
            let bits = u16::from_le_bytes([wav[data_start + 14], wav[data_start + 15]]);
            is_pcm16 = audio_fmt == 1 && bits == 16;
        } else if &id == b"data" && is_pcm16 {
            if (volume - 1.0).abs() > 0.01 {
                for chunk in wav[data_start..data_end].chunks_exact_mut(2) {
                    let s = i16::from_le_bytes([chunk[0], chunk[1]]);
                    let scaled = ((s as f32) * volume).round().clamp(-32768.0, 32767.0) as i16;
                    let bytes = scaled.to_le_bytes();
                    chunk[0] = bytes[0];
                    chunk[1] = bytes[1];
                }
            }
            return true;
        }

        // RIFF chunks are word-aligned (padded to even byte boundary).
        pos = data_start.saturating_add(size + (size & 1));
    }
    false
}

pub fn apply_autostart(enabled: bool) -> Result<()> {
    let subkey = HSTRING::from(RUN_KEY_PATH);
    let value_name = HSTRING::from(AUTOSTART_VALUE_NAME);
    let mut hkey = HKEY::default();

    let status = unsafe {
        RegCreateKeyExW(
            HKEY_CURRENT_USER,
            &subkey,
            None,
            None,
            REG_OPTION_NON_VOLATILE,
            KEY_SET_VALUE,
            None,
            &mut hkey,
            None,
        )
    };
    if status.is_err() {
        bail!("RegCreateKeyExW(HKCU\\...\\Run) failed: {status:?}");
    }

    let op_res = if enabled {
        let exe_path = std::env::current_exe().context("Failed to determine current exe path")?;
        let quoted = format!("\"{}\"", exe_path.display());
        let wide: Vec<u16> = quoted.encode_utf16().chain(std::iter::once(0)).collect();
        let bytes = unsafe {
            std::slice::from_raw_parts(
                wide.as_ptr() as *const u8,
                wide.len() * std::mem::size_of::<u16>(),
            )
        };
        let err = unsafe { RegSetValueExW(hkey, &value_name, None, REG_SZ, Some(bytes)) };
        if err.is_err() {
            Err(anyhow::anyhow!("RegSetValueExW failed: {err:?}"))
        } else {
            info!(exe = %quoted, "Enabled Windows autostart in HKCU\\...\\Run");
            Ok(())
        }
    } else {
        let err = unsafe { RegDeleteValueW(hkey, &value_name) };
        if err.is_err() && err.0 != 2 {
            Err(anyhow::anyhow!("RegDeleteValueW failed: {err:?}"))
        } else {
            info!("Disabled Windows autostart in HKCU\\...\\Run");
            Ok(())
        }
    };

    unsafe {
        let _ = RegCloseKey(hkey);
    }

    op_res
}

pub fn parse_hotkey(spec: &str) -> Result<HotKey> {
    let mut mods = Modifiers::empty();
    let mut key_code: Option<Code> = None;

    for raw_part in spec.split('+') {
        let part = raw_part.trim();
        if part.is_empty() {
            continue;
        }
        match part.to_ascii_lowercase().as_str() {
            "alt" => mods |= Modifiers::ALT,
            "ctrl" | "control" => mods |= Modifiers::CONTROL,
            "shift" => mods |= Modifiers::SHIFT,
            "win" | "super" | "meta" => mods |= Modifiers::SUPER,
            key => {
                if key_code.is_some() {
                    bail!("Hotkey '{spec}' specifies more than one primary key");
                }
                key_code = Some(parse_key_code(key)?);
            }
        }
    }

    let code = key_code.with_context(|| format!("Hotkey '{spec}' is missing a primary key"))?;
    let mods_opt = if mods.is_empty() { None } else { Some(mods) };
    Ok(HotKey::new(mods_opt, code))
}

fn parse_key_code(key: &str) -> Result<Code> {
    let code = match key {
        "f1" => Code::F1,
        "f2" => Code::F2,
        "f3" => Code::F3,
        "f4" => Code::F4,
        "f5" => Code::F5,
        "f6" => Code::F6,
        "f7" => Code::F7,
        "f8" => Code::F8,
        "f9" => Code::F9,
        "f10" => Code::F10,
        "f11" => Code::F11,
        "f12" => Code::F12,
        "a" => Code::KeyA,
        "b" => Code::KeyB,
        "c" => Code::KeyC,
        "d" => Code::KeyD,
        "e" => Code::KeyE,
        "f" => Code::KeyF,
        "g" => Code::KeyG,
        "h" => Code::KeyH,
        "i" => Code::KeyI,
        "j" => Code::KeyJ,
        "k" => Code::KeyK,
        "l" => Code::KeyL,
        "m" => Code::KeyM,
        "n" => Code::KeyN,
        "o" => Code::KeyO,
        "p" => Code::KeyP,
        "q" => Code::KeyQ,
        "r" => Code::KeyR,
        "s" => Code::KeyS,
        "t" => Code::KeyT,
        "u" => Code::KeyU,
        "v" => Code::KeyV,
        "w" => Code::KeyW,
        "x" => Code::KeyX,
        "y" => Code::KeyY,
        "z" => Code::KeyZ,
        "0" => Code::Digit0,
        "1" => Code::Digit1,
        "2" => Code::Digit2,
        "3" => Code::Digit3,
        "4" => Code::Digit4,
        "5" => Code::Digit5,
        "6" => Code::Digit6,
        "7" => Code::Digit7,
        "8" => Code::Digit8,
        "9" => Code::Digit9,
        "insert" | "ins" => Code::Insert,
        "home" => Code::Home,
        "end" => Code::End,
        "pageup" | "pgup" => Code::PageUp,
        "pagedown" | "pgdn" => Code::PageDown,
        "printscreen" | "prtsc" => Code::PrintScreen,
        "scrolllock" => Code::ScrollLock,
        "pause" => Code::Pause,
        other => bail!(
            "Неподдерживаемая клавиша '{other}' (поддерживаются F1-F12, A-Z, 0-9, Insert/Home/End)"
        ),
    };
    Ok(code)
}
