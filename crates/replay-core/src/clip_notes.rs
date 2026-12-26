use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use tracing::warn;

const MAX_NOTE_CHARS: usize = 240;

const WINDOWS_RESERVED_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Validates a user-entered clip name and returns a clean `<stem>.mp4` filename.
/// Preserves `.mp4` extension, rejects empty names, Windows forbidden characters
/// (`\ / : * ? " < > |` and control chars), reserved DOS device names, and trailing dots.
pub fn validate_clip_rename(raw: &str) -> Result<String, String> {
    let mut stem = raw.trim();
    // Handle any mixed-case `.mp4` suffix safely (ASCII `.mp4` is always 4 bytes).
    if stem.len() >= 4 && stem.as_bytes()[stem.len() - 4..].eq_ignore_ascii_case(b".mp4") {
        stem = stem[..stem.len() - 4].trim();
    }

    if stem.is_empty() {
        return Err("Имя файла не может быть пустым".to_string());
    }
    if stem.chars().count() > 180 {
        return Err("Имя файла слишком длинное (макс. 180 символов)".to_string());
    }
    if stem.ends_with('.') || stem.chars().all(|c| c == '.') {
        return Err("Имя файла не может заканчиваться точкой".to_string());
    }
    for ch in stem.chars() {
        if matches!(ch, '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|') || (ch as u32) < 0x20
        {
            return Err(format!("Запрещённый символ в имени файла: '{ch}'"));
        }
    }
    let upper = stem.to_ascii_uppercase();
    if WINDOWS_RESERVED_NAMES.contains(&upper.as_str()) {
        return Err(format!("Зарезервированное системное имя Windows: {stem}"));
    }

    Ok(format!("{stem}.mp4"))
}

/// Compact persistent clip-notes store saved as UTF-8 JSON in
/// `%LOCALAPPDATA%\rust-replay\clip_notes.json` (keyed by lowercase clip filename).
#[derive(Debug, Clone, Default)]
pub struct ClipNotesStore {
    path: PathBuf,
    notes: BTreeMap<String, String>,
}

impl ClipNotesStore {
    pub fn default_path() -> PathBuf {
        if let Ok(local_app_data) = std::env::var("LOCALAPPDATA") {
            return PathBuf::from(local_app_data)
                .join("rust-replay")
                .join("clip_notes.json");
        }
        PathBuf::from("clip_notes.json")
    }

    pub fn load_default() -> Self {
        Self::load_from(Self::default_path())
    }

    pub fn load_from(path: PathBuf) -> Self {
        let mut store = Self {
            path,
            notes: BTreeMap::new(),
        };
        if let Ok(raw) = std::fs::read_to_string(&store.path) {
            match parse_json_string_map(&raw) {
                Ok(map) => store.notes = map,
                Err(err) => {
                    warn!(
                        path = %store.path.display(),
                        error = %err,
                        "Could not parse clip_notes.json; starting with empty notes map"
                    );
                }
            }
        }
        store
    }

    fn key_for_path(clip_path: &Path) -> Option<String> {
        let fname = clip_path.file_name()?.to_string_lossy();
        let trimmed = fname.trim();
        if trimmed.is_empty() {
            None
        } else {
            Some(trimmed.to_lowercase())
        }
    }

    pub fn get(&self, clip_path: &Path) -> Option<&str> {
        let key = Self::key_for_path(clip_path)?;
        self.notes.get(&key).map(String::as_str)
    }

    pub fn set(&mut self, clip_path: &Path, note: &str) {
        let Some(key) = Self::key_for_path(clip_path) else {
            return;
        };
        let cleaned: String = note
            .trim()
            .replace(['\r', '\n'], " ")
            .chars()
            .take(MAX_NOTE_CHARS)
            .collect();
        let cleaned = cleaned.trim().to_string();
        if cleaned.is_empty() {
            self.notes.remove(&key);
        } else {
            self.notes.insert(key, cleaned);
        }
        self.save();
    }

    pub fn rename_key(&mut self, old_path: &Path, new_path: &Path) {
        let (Some(old_k), Some(new_k)) = (Self::key_for_path(old_path), Self::key_for_path(new_path))
        else {
            return;
        };
        if old_k == new_k {
            return;
        }
        if let Some(note) = self.notes.remove(&old_k) {
            self.notes.insert(new_k, note);
            self.save();
        }
    }

    pub fn remove(&mut self, clip_path: &Path) {
        if let Some(key) = Self::key_for_path(clip_path) {
            if self.notes.remove(&key).is_some() {
                self.save();
            }
        }
    }

    pub fn save(&self) {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                let _ = std::fs::create_dir_all(parent);
            }
        }
        let json = serialize_json_string_map(&self.notes);
        let tmp_path = self.path.with_extension("json.tmp");
        if let Err(err) = std::fs::write(&tmp_path, json.as_bytes()) {
            let _ = std::fs::remove_file(&tmp_path);
            warn!(path = %self.path.display(), error = %err, "Failed to write clip_notes.json.tmp");
            return;
        }
        if self.path.exists() {
            let _ = std::fs::remove_file(&self.path);
        }
        if let Err(err) = std::fs::rename(&tmp_path, &self.path) {
            let _ = std::fs::remove_file(&tmp_path);
            warn!(path = %self.path.display(), error = %err, "Failed to save clip_notes.json");
        }
    }
}

fn push_json_escaped(out: &mut String, s: &str) {
    out.push('"');
    for ch in s.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => {
                out.push_str(&format!("\\u{:04x}", c as u32));
            }
            c => out.push(c),
        }
    }
    out.push('"');
}

fn serialize_json_string_map(map: &BTreeMap<String, String>) -> String {
    if map.is_empty() {
        return "{}\n".to_string();
    }
    let mut out = String::with_capacity(map.len() * 64 + 8);
    out.push_str("{\n");
    let last_idx = map.len() - 1;
    for (idx, (k, v)) in map.iter().enumerate() {
        out.push_str("  ");
        push_json_escaped(&mut out, k);
        out.push_str(": ");
        push_json_escaped(&mut out, v);
        if idx < last_idx {
            out.push(',');
        }
        out.push('\n');
    }
    out.push_str("}\n");
    out
}

fn parse_json_string_map(input: &str) -> Result<BTreeMap<String, String>, String> {
    let bytes = input.as_bytes();
    let mut i = 0usize;
    let skip_ws = |idx: &mut usize| {
        while *idx < bytes.len() && bytes[*idx].is_ascii_whitespace() {
            *idx += 1;
        }
    };

    skip_ws(&mut i);
    if i >= bytes.len() {
        return Ok(BTreeMap::new());
    }
    if bytes[i] != b'{' {
        return Err("Expected '{' at start of JSON object".to_string());
    }
    i += 1;

    let mut map = BTreeMap::new();
    loop {
        skip_ws(&mut i);
        if i >= bytes.len() {
            return Err("Unexpected EOF in JSON object".to_string());
        }
        if bytes[i] == b'}' {
            break;
        }
        let key = parse_json_string(input, &mut i)?;
        skip_ws(&mut i);
        if i >= bytes.len() || bytes[i] != b':' {
            return Err("Expected ':' after JSON key".to_string());
        }
        i += 1;
        skip_ws(&mut i);
        let val = parse_json_string(input, &mut i)?;
        map.insert(key, val);
        skip_ws(&mut i);
        if i >= bytes.len() {
            return Err("Unexpected EOF after JSON entry".to_string());
        }
        if bytes[i] == b',' {
            i += 1;
        } else if bytes[i] == b'}' {
            break;
        } else {
            return Err("Expected ',' or '}' in JSON object".to_string());
        }
    }
    Ok(map)
}

fn parse_json_string(input: &str, idx: &mut usize) -> Result<String, String> {
    let bytes = input.as_bytes();
    if *idx >= bytes.len() || bytes[*idx] != b'"' {
        return Err("Expected '\"' at start of JSON string".to_string());
    }
    *idx += 1;
    let mut out = String::new();
    let mut chars = input[*idx..].char_indices();
    while let Some((rel, ch)) = chars.next() {
        if ch == '"' {
            *idx += rel + 1;
            return Ok(out);
        }
        if ch == '\\' {
            let Some((_, esc)) = chars.next() else {
                return Err("Incomplete JSON escape sequence".to_string());
            };
            match esc {
                '"' => out.push('"'),
                '\\' => out.push('\\'),
                '/' => out.push('/'),
                'n' => out.push('\n'),
                'r' => out.push('\r'),
                't' => out.push('\t'),
                'b' => out.push('\u{0008}'),
                'f' => out.push('\u{000C}'),
                'u' => {
                    let mut hex = String::with_capacity(4);
                    for _ in 0..4 {
                        let Some((_, h)) = chars.next() else {
                            return Err("Incomplete \\uXXXX escape".to_string());
                        };
                        hex.push(h);
                    }
                    let code = u32::from_str_radix(&hex, 16)
                        .map_err(|_| format!("Invalid \\uXXXX escape: {hex}"))?;
                    if let Some(decoded) = char::from_u32(code) {
                        out.push(decoded);
                    }
                }
                other => out.push(other),
            }
        } else {
            out.push(ch);
        }
    }
    Err("Unterminated JSON string".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validate_clip_rename_handles_valid_and_invalid_names() {
        assert_eq!(
            validate_clip_rename("1v4 клатч на Mirage").unwrap(),
            "1v4 клатч на Mirage.mp4"
        );
        assert_eq!(
            validate_clip_rename("aклип").unwrap(),
            "aклип.mp4"
        );
        assert_eq!(
            validate_clip_rename("  ace_dust2.MP4  ").unwrap(),
            "ace_dust2.mp4"
        );
        assert!(validate_clip_rename("").is_err());
        assert!(validate_clip_rename("   .mp4").is_err());
        assert!(validate_clip_rename("bad:name").is_err());
        assert!(validate_clip_rename(r"bad\name").is_err());
        assert!(validate_clip_rename("bad/name").is_err());
        assert!(validate_clip_rename("bad*name?").is_err());
        assert!(validate_clip_rename("bad<name>").is_err());
        assert!(validate_clip_rename("bad|name").is_err());
        assert!(validate_clip_rename("bad\"name").is_err());
        assert!(validate_clip_rename("trailing.").is_err());
        assert!(validate_clip_rename("CON").is_err());
        assert!(validate_clip_rename("nul.mp4").is_err());
    }

    #[test]
    fn clip_notes_json_roundtrip_cyrillic_escapes_and_rename() {
        let dir = std::env::temp_dir().join(format!("rust_replay_notes_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let json_path = dir.join("clip_notes.json");

        let mut store = ClipNotesStore::load_from(json_path.clone());
        let old_p = PathBuf::from(r"E:\otkaty\cs2\cs2_2026-12-26.mp4");
        let new_p = PathBuf::from(r"E:\otkaty\cs2\1v4 Мираж.mp4");

        store.set(&old_p, "1v4 клатч \"А\" на Mirage \\ AWP");
        assert_eq!(
            store.get(&old_p),
            Some("1v4 клатч \"А\" на Mirage \\ AWP")
        );

        // Reload from disk and verify exact UTF-8 + escape fidelity.
        let mut reloaded = ClipNotesStore::load_from(json_path.clone());
        assert_eq!(
            reloaded.get(&old_p),
            Some("1v4 клатч \"А\" на Mirage \\ AWP")
        );

        // Rename key transfer preserves note under new filename and removes old key.
        reloaded.rename_key(&old_p, &new_p);
        assert_eq!(reloaded.get(&old_p), None);
        assert_eq!(
            reloaded.get(&new_p),
            Some("1v4 клатч \"А\" на Mirage \\ AWP")
        );

        // Setting empty note removes entry cleanly.
        reloaded.set(&new_p, "   ");
        assert_eq!(reloaded.get(&new_p), None);
        let reloaded2 = ClipNotesStore::load_from(json_path);
        assert_eq!(reloaded2.get(&new_p), None);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
