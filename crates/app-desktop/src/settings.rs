//! Launcher settings: `%APPDATA%\Fenestra\settings.json`.
//!
//! The host token is stored DPAPI-protected (CryptProtectData, current user),
//! hex-encoded. Everything else is plain JSON.

use std::path::PathBuf;

use fenestra_ipc::PresetId;
use serde::{Deserialize, Serialize};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::*;

pub const DEFAULT_SIGNALING_URL: &str = "wss://fenestra-signaling.projectgloria.workers.dev/room/";
pub const DEFAULT_VIEWER_URL: &str = "https://fenestra-viewer.projectgloria.workers.dev/#";

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub signaling_url: String,
    pub viewer_url: String,
    pub preset: PresetId,
    /// Stable host identity (generated once).
    pub peer_id: String,
    /// The room this install hosts, kept so a new session re-joins it.
    pub room_code: Option<String>,
    pub host_token_dpapi: Option<String>,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            signaling_url: DEFAULT_SIGNALING_URL.into(),
            viewer_url: DEFAULT_VIEWER_URL.into(),
            preset: PresetId::Lan,
            peer_id: String::new(),
            room_code: None,
            host_token_dpapi: None,
        }
    }
}

impl Settings {
    pub fn default_path() -> PathBuf {
        let base = std::env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("."));
        base.join("Fenestra").join("settings.json")
    }

    pub fn load(path: &PathBuf) -> Self {
        let mut s: Settings = std::fs::read(path).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default();
        if s.peer_id.is_empty() {
            s.peer_id = format!("h-{}", random_hex(8));
        }
        s
    }

    pub fn save(&self, path: &PathBuf) {
        if let Some(dir) = path.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        if let Ok(b) = serde_json::to_vec_pretty(self) {
            let tmp = path.with_extension("json.tmp");
            if std::fs::write(&tmp, b).is_ok() {
                let _ = std::fs::rename(&tmp, path);
            }
        }
    }

    pub fn host_token(&self) -> Option<String> {
        let blob = from_hex(self.host_token_dpapi.as_deref()?)?;
        String::from_utf8(dpapi(&blob, false)?).ok()
    }

    pub fn set_room(&mut self, room_code: &str, host_token: &str) {
        self.room_code = Some(room_code.to_string());
        self.host_token_dpapi = dpapi(host_token.as_bytes(), true).map(|b| to_hex(&b));
    }
}

pub fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    unsafe {
        let _ = windows::Win32::Security::Cryptography::BCryptGenRandom(None, &mut buf, BCRYPT_USE_SYSTEM_PREFERRED_RNG);
    }
    to_hex(&buf)
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn from_hex(s: &str) -> Option<Vec<u8>> {
    (0..s.len()).step_by(2).map(|i| s.get(i..i + 2).and_then(|h| u8::from_str_radix(h, 16).ok())).collect()
}

fn dpapi(data: &[u8], protect: bool) -> Option<Vec<u8>> {
    unsafe {
        let input = CRYPT_INTEGER_BLOB { cbData: data.len() as u32, pbData: data.as_ptr() as *mut u8 };
        let mut out = CRYPT_INTEGER_BLOB::default();
        let ok = if protect {
            CryptProtectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        } else {
            CryptUnprotectData(&input, None, None, None, None, CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        ok.ok()?;
        let v = std::slice::from_raw_parts(out.pbData, out.cbData as usize).to_vec();
        let _ = LocalFree(Some(HLOCAL(out.pbData as _)));
        Some(v)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_roundtrip_is_protected() {
        let mut s = Settings::default();
        s.set_room("x7k9p2", "secret-token");
        assert!(!s.host_token_dpapi.as_ref().unwrap().contains(&to_hex(b"secret-token")));
        assert_eq!(s.host_token().as_deref(), Some("secret-token"));
    }
}
