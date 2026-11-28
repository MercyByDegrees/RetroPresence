use base64::{Engine as _, engine::general_purpose::STANDARD};
use serde::{Deserialize, Serialize};
use std::{
    fs, io,
    os::windows::ffi::OsStrExt,
    path::{Path, PathBuf},
    ptr, slice,
};
use windows_sys::Win32::{
    Foundation::LocalFree,
    Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
    },
    Storage::FileSystem::{MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW},
};

pub const NAME: &str = "RetroPresence";
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
pub const MIN_POLL_INTERVAL_SECONDS: u64 = 15;
pub const MAX_POLL_INTERVAL_SECONDS: u64 = 120;
// Legacy public Discord application ID. It keeps official Discord working until
// RetroPresence has its own registered application ID.
pub const COMPATIBILITY_RPC_ID: &str = "1485964205713788958";

pub fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain([0]).collect()
}

pub fn wide_path(path: &Path) -> Vec<u16> {
    path.as_os_str().encode_wide().chain([0]).collect()
}

pub fn data_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
        .join("portable-data")
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub username: String,
    #[serde(skip_serializing)]
    pub apikey: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    apikey_protected: String,
    pub interval: u64,
    pub timeout: u64,
    pub show_profile_button: bool,
    pub show_gamepage_button: bool,
    pub show_achievement_progress: bool,
    pub show_total_playtime: bool,
    pub show_console_name_in_title: bool,
    pub strip_game_type_from_title: bool,
    pub use_retroachievements_developer_titles: bool,
    pub show_developer_sets_button: bool,
    pub discord_application_id: String,
    pub auto_connect: bool,
    pub local_emulator_activity: bool,
    pub duckstation_log: PathBuf,
    pub pcsx2_log: PathBuf,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            username: String::new(),
            apikey: String::new(),
            apikey_protected: String::new(),
            interval: MIN_POLL_INTERVAL_SECONDS,
            timeout: 130,
            show_profile_button: true,
            show_gamepage_button: true,
            show_achievement_progress: true,
            show_total_playtime: true,
            show_console_name_in_title: false,
            strip_game_type_from_title: true,
            use_retroachievements_developer_titles: true,
            show_developer_sets_button: true,
            discord_application_id: COMPATIBILITY_RPC_ID.into(),
            auto_connect: true,
            local_emulator_activity: false,
            duckstation_log: PathBuf::new(),
            pcsx2_log: PathBuf::new(),
        }
    }
}

impl Settings {
    pub fn normalize(&mut self) {
        self.username = self.username.trim().to_string();
        self.apikey = self.apikey.trim().to_string();
        self.interval = self
            .interval
            .clamp(MIN_POLL_INTERVAL_SECONDS, MAX_POLL_INTERVAL_SECONDS);
        self.timeout = if self.timeout == 0 {
            0
        } else {
            self.timeout.clamp(130, 3600)
        };
        if self
            .discord_application_id
            .parse::<u64>()
            .ok()
            .filter(|id| *id > 0)
            .is_none()
        {
            self.discord_application_id = COMPATIBILITY_RPC_ID.into();
        }
    }

    pub fn configured(&self) -> bool {
        !self.username.is_empty() && !self.apikey.is_empty()
    }

    pub fn load(path: &Path) -> io::Result<Self> {
        let raw = match fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(err) => return Err(err),
        };
        let mut config: Self = serde_json::from_slice(&raw).map_err(io::Error::other)?;
        if config.apikey.is_empty() && !config.apikey_protected.is_empty() {
            let blob = STANDARD
                .decode(&config.apikey_protected)
                .map_err(io::Error::other)?;
            config.apikey = String::from_utf8(dpapi(&blob, false)?).map_err(io::Error::other)?;
        }
        config.normalize();
        Ok(config)
    }

    pub fn save(&self, path: &Path) -> io::Result<()> {
        let mut stored = self.clone();
        stored.apikey_protected = if self.apikey.is_empty() {
            String::new()
        } else {
            STANDARD.encode(dpapi(self.apikey.as_bytes(), true)?)
        };
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let staging = path.with_extension("tmp");
        let bytes = serde_json::to_vec_pretty(&stored).map_err(io::Error::other)?;
        fs::write(&staging, bytes)?;
        let success = unsafe {
            MoveFileExW(
                wide_path(&staging).as_ptr(),
                wide_path(path).as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if success == 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(())
        }
    }
}

fn dpapi(data: &[u8], protect: bool) -> io::Result<Vec<u8>> {
    let input = CRYPT_INTEGER_BLOB {
        cbData: data.len() as u32,
        pbData: data.as_ptr().cast_mut(),
    };
    let mut output = CRYPT_INTEGER_BLOB {
        cbData: 0,
        pbData: ptr::null_mut(),
    };
    let success = unsafe {
        if protect {
            CryptProtectData(
                &input,
                wide(NAME).as_ptr(),
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        } else {
            CryptUnprotectData(
                &input,
                ptr::null_mut(),
                ptr::null(),
                ptr::null(),
                ptr::null_mut(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &mut output,
            )
        }
    };
    if success == 0 {
        return Err(io::Error::last_os_error());
    }
    let bytes = unsafe { slice::from_raw_parts(output.pbData, output.cbData as usize).to_vec() };
    unsafe {
        LocalFree(output.pbData.cast());
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_to_fifteen_seconds_and_keeps_valid_saved_intervals() {
        assert_eq!(Settings::default().interval, 15);
        for (saved, expected) in [(14, 15), (15, 15), (45, 45), (121, 120)] {
            let mut settings = Settings {
                interval: saved,
                ..Settings::default()
            };
            settings.normalize();
            assert_eq!(settings.interval, expected);
        }
    }

    #[test]
    fn config_round_trip_protects_credentials_and_uses_legacy_field_names() {
        let dir =
            std::env::temp_dir().join(format!("retropresence-config-test-{}", std::process::id()));
        let path = dir.join("config.json");
        let config = Settings {
            username: "Test Player".into(),
            apikey: "synthetic-credential".into(),
            ..Settings::default()
        };
        config.save(&path).unwrap();
        let disk = fs::read_to_string(&path).unwrap();
        assert!(!disk.contains(&config.apikey));
        assert!(disk.contains("apikey_protected"));
        let loaded = Settings::load(&path).unwrap();
        assert_eq!(loaded.apikey, config.apikey);
        assert_eq!(loaded.username, config.username);
        fs::remove_file(path).unwrap();
        fs::remove_dir(dir).unwrap();
    }
}
