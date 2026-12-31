//! App settings (plain JSON) and secrets such as streaming tokens. Secrets are
//! encrypted with Windows DPAPI so only the current Windows user can read them,
//! or kept in the login Keychain on a Mac.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};

use crate::engine::PlayOptions;

/// Where the app keeps its files: %LOCALAPPDATA%\hifiplayer on Windows,
/// ~/Library/Application Support/hifiplayer on a Mac. Setting LOCALAPPDATA
/// overrides it everywhere (used by the tests and examples).
pub fn data_dir() -> Result<PathBuf> {
    let base = match std::env::var_os("LOCALAPPDATA") {
        Some(dir) => PathBuf::from(dir),
        None if cfg!(windows) => anyhow::bail!("LOCALAPPDATA is not set"),
        None => {
            let home = std::env::home_dir().context("cannot find the home folder")?;
            home.join(if cfg!(target_os = "macos") { "Library/Application Support" } else { ".local/share" })
        }
    };
    let dir = base.join("hifiplayer");
    std::fs::create_dir_all(&dir)?;
    Ok(dir)
}

/// This computer's name, as other devices on the network should see it.
pub fn computer_name() -> Option<String> {
    #[cfg(target_os = "macos")]
    let name = std::process::Command::new("/usr/sbin/scutil")
        .args(["--get", "ComputerName"])
        .output()
        .ok()
        .and_then(|o| String::from_utf8(o.stdout).ok());
    #[cfg(not(target_os = "macos"))]
    let name = std::env::var("COMPUTERNAME").ok();
    name.map(|n| n.trim().to_string()).filter(|n| !n.is_empty())
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Settings {
    pub output: PlayOptions,
    /// Preferred streaming quality: "max" (up to 24/192), "cd" (16/44.1) or "lossy".
    pub stream_quality: StreamQuality,
    pub remote: RemoteSettings,
    pub desktop: DesktopSettings,
    /// Remembered DSD mode and buffer size per output device ("asio:Name" / "wasapi:Name" / "coreaudio:Name").
    pub devices: BTreeMap<String, DeviceProfile>,
    /// Played on instead when the chosen device is unplugged or busy.
    pub fallback: Option<PlayOptions>,
    pub appearance: Appearance,
    pub online: OnlineSettings,
    /// Favourite internet radio stations.
    pub radio_favorites: Vec<crate::online::radio::Station>,
}

/// Optional network features (accounts live in the encrypted secrets store).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct OnlineSettings {
    /// Fetch missing covers and artist biographies from MusicBrainz / Wikipedia.
    pub lookup_info: bool,
    /// Find lyrics on LRCLIB when a song has none of its own.
    pub lyrics: bool,
    pub discord: bool,
    /// Own application ID from discord.com/developers; empty = HiFi Player's.
    pub discord_app_id: String,
    /// Other apps on the network can send music to HiFi Player.
    pub dlna_renderer: bool,
    /// Other devices on the network can browse and play the library.
    pub dlna_server: bool,
    /// iPhones, iPads and Macs can play through HiFi Player (AirPlay).
    pub airplay: bool,
    /// Name shown on the network.
    pub dlna_name: String,
    pub dlna_port: u16,
}

impl Default for OnlineSettings {
    fn default() -> Self {
        let host = computer_name().unwrap_or_else(|| if cfg!(target_os = "macos") { "Mac" } else { "PC" }.into());
        Self {
            lookup_info: true,
            lyrics: true,
            discord: false,
            discord_app_id: String::new(),
            dlna_renderer: false,
            dlna_server: false,
            airplay: false,
            dlna_name: format!("HiFi Player ({host})"),
            dlna_port: 8897,
        }
    }
}

/// Look of the app (it never affects the sound).
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct Appearance {
    /// "dark", "light", "system", "oled" or "midnight".
    pub theme: String,
    /// Accent colour as "#rrggbb".
    pub accent: String,
    /// Tint album and now-playing pages with the cover's colours.
    pub cover_colors: bool,
    /// The accent colour follows the playing album's cover.
    pub accent_from_cover: bool,
}

impl Default for Appearance {
    fn default() -> Self {
        Self { theme: "dark".into(), accent: "#8b5cf6".into(), cover_colors: true, accent_from_cover: false }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DeviceProfile {
    pub dsd_mode: crate::engine::DsdMode,
    pub buffer: crate::output::BufferSize,
}

impl Settings {
    pub fn device_key(opts: &PlayOptions) -> String {
        format!("{}:{}", opts.backend.as_str(), opts.device.as_deref().unwrap_or(""))
    }

    /// Switch output, restoring that device's remembered DSD mode and buffer.
    pub fn switch_output(&mut self, backend: crate::output::Backend, device: Option<String>) -> PlayOptions {
        let mut opts = PlayOptions { backend, device, ..self.output.clone() };
        if let Some(p) = self.devices.get(&Self::device_key(&opts)) {
            opts.dsd_mode = p.dsd_mode;
            opts.buffer = p.buffer;
        }
        self.set_output(opts.clone());
        opts
    }

    /// Store the output and remember its DSD mode and buffer for that device.
    pub fn set_output(&mut self, opts: PlayOptions) {
        self.devices.insert(Self::device_key(&opts), DeviceProfile { dsd_mode: opts.dsd_mode, buffer: opts.buffer });
        self.output = opts;
    }
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DesktopSettings {
    /// Closing the window hides it to the tray and keeps playing.
    pub close_to_tray: bool,
    pub start_with_windows: bool,
    /// Ctrl+Alt+Space / → / ← work while other apps have focus.
    pub global_hotkeys: bool,
}

impl Default for DesktopSettings {
    fn default() -> Self {
        Self { close_to_tray: true, start_with_windows: false, global_hotkeys: true }
    }
}

/// Browser remote control on the local network.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct RemoteSettings {
    pub enabled: bool,
    pub port: u16,
    /// Asked for by the remote page before it can control the player.
    pub pin: String,
}

impl Default for RemoteSettings {
    fn default() -> Self {
        Self { enabled: false, port: 8899, pin: new_pin() }
    }
}

/// A random 6-digit PIN.
pub fn new_pin() -> String {
    use std::hash::{BuildHasher, Hasher};
    let mut h = std::collections::hash_map::RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_nanos()).unwrap_or(0));
    format!("{:06}", h.finish() % 1_000_000)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum StreamQuality {
    #[default]
    Max,
    Cd,
    Lossy,
}

impl Settings {
    pub fn load() -> Settings {
        data_dir()
            .ok()
            .and_then(|d| std::fs::read(d.join("settings.json")).ok())
            // Tolerate a UTF-8 BOM (e.g. after editing the file in Notepad).
            .and_then(|b| serde_json::from_slice(b.strip_prefix(b"\xEF\xBB\xBF").unwrap_or(&b)).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) -> Result<()> {
        let path = data_dir()?.join("settings.json");
        std::fs::write(path, serde_json::to_vec_pretty(self)?)?;
        Ok(())
    }
}

/// Encrypted key/value store for credentials and tokens.
pub struct Secrets;

impl Secrets {
    pub fn get(key: &str) -> Option<String> {
        store::load().ok()?.remove(key)
    }

    /// Set or (with `None`) delete a secret.
    pub fn set(key: &str, value: Option<&str>) -> Result<()> {
        store::update(|all| {
            match value {
                Some(v) => all.insert(key.to_string(), v.to_string()),
                None => all.remove(key),
            };
        })
    }

    /// Delete every secret whose key starts with `prefix` (e.g. "qobuz.").
    pub fn clear_prefix(prefix: &str) -> Result<()> {
        store::update(|all| all.retain(|k, _| !k.starts_with(prefix)))
    }
}

/// All secrets in one encrypted file.
#[cfg(windows)]
mod store {
    use super::*;

    fn path() -> Result<PathBuf> {
        Ok(data_dir()?.join("secrets.bin"))
    }

    pub fn load() -> Result<BTreeMap<String, String>> {
        Ok(path()
            .ok()
            .and_then(|p| std::fs::read(p).ok())
            .and_then(|enc| dpapi::unprotect(&enc).ok())
            .and_then(|plain| serde_json::from_slice(&plain).ok())
            .unwrap_or_default())
    }

    pub fn update(change: impl FnOnce(&mut BTreeMap<String, String>)) -> Result<()> {
        let mut all = load()?;
        change(&mut all);
        std::fs::write(path()?, dpapi::protect(&serde_json::to_vec(&all)?)?)?;
        Ok(())
    }
}

/// All secrets in one Keychain item, so macOS asks for access at most once.
/// They are read once and kept in memory: `get` is called several times a second.
#[cfg(target_os = "macos")]
mod store {
    use std::sync::Mutex;

    use security_framework::passwords::{get_generic_password, set_generic_password};

    use super::*;

    const SERVICE: &str = "HiFi Player";
    const NOT_FOUND: i32 = -25300; // errSecItemNotFound

    enum Cache {
        Unread,
        Ready(BTreeMap<String, String>),
        /// The Keychain was locked or access was denied; don't keep asking.
        Denied(String),
    }

    static CACHE: Mutex<Cache> = Mutex::new(Cache::Unread);

    /// One item per data folder, so a test library never sees the real accounts.
    fn account() -> Result<String> {
        Ok(data_dir()?.to_string_lossy().into_owned())
    }

    fn read() -> Result<BTreeMap<String, String>> {
        match get_generic_password(SERVICE, &account()?) {
            Ok(plain) => serde_json::from_slice(&plain).context("the Keychain item is damaged"),
            Err(e) if e.code() == NOT_FOUND => Ok(BTreeMap::new()),
            Err(e) => Err(e).context("cannot read the Keychain"),
        }
    }

    fn cached(cache: &mut Cache) -> Result<&mut BTreeMap<String, String>> {
        if let Cache::Unread = cache {
            *cache = match read() {
                Ok(all) => Cache::Ready(all),
                Err(e) => Cache::Denied(format!("{e:#}")),
            };
        }
        match cache {
            Cache::Ready(all) => Ok(all),
            Cache::Denied(e) => Err(anyhow::anyhow!("{e}. Restart HiFi Player and allow access to use your accounts.")),
            Cache::Unread => unreachable!("filled above"),
        }
    }

    pub fn load() -> Result<BTreeMap<String, String>> {
        cached(&mut CACHE.lock().unwrap()).cloned()
    }

    pub fn update(change: impl FnOnce(&mut BTreeMap<String, String>)) -> Result<()> {
        let mut cache = CACHE.lock().unwrap();
        // Fails when the item couldn't be read, instead of overwriting it.
        let current = cached(&mut cache)?;
        let mut all = current.clone();
        change(&mut all);
        if all != *current {
            set_generic_password(SERVICE, &account()?, &serde_json::to_vec(&all)?).context("cannot write to the Keychain")?;
            *current = all;
        }
        Ok(())
    }
}

/// No secure storage on this system: accounts are not remembered.
#[cfg(not(any(windows, target_os = "macos")))]
mod store {
    use super::*;

    pub fn load() -> Result<BTreeMap<String, String>> {
        Ok(BTreeMap::new())
    }

    pub fn update(_change: impl FnOnce(&mut BTreeMap<String, String>)) -> Result<()> {
        anyhow::bail!("storing accounts is not supported on this system")
    }
}

#[cfg(windows)]
mod dpapi {
    use std::ffi::c_void;
    use std::ptr;

    use anyhow::{Result, bail};

    #[repr(C)]
    struct Blob {
        len: u32,
        data: *mut u8,
    }

    #[link(name = "crypt32")]
    unsafe extern "system" {
        fn CryptProtectData(
            input: *const Blob,
            description: *const u16,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
        fn CryptUnprotectData(
            input: *const Blob,
            description: *mut *mut u16,
            entropy: *const Blob,
            reserved: *mut c_void,
            prompt: *mut c_void,
            flags: u32,
            output: *mut Blob,
        ) -> i32;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn LocalFree(mem: *mut c_void) -> *mut c_void;
    }

    const CRYPTPROTECT_UI_FORBIDDEN: u32 = 0x1;

    fn take(out: Blob) -> Vec<u8> {
        let v = unsafe { std::slice::from_raw_parts(out.data, out.len as usize) }.to_vec();
        unsafe { LocalFree(out.data.cast()) };
        v
    }

    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        let input = Blob { len: data.len() as u32, data: data.as_ptr() as *mut u8 };
        let mut out = Blob { len: 0, data: ptr::null_mut() };
        let ok = unsafe {
            CryptProtectData(&input, ptr::null(), ptr::null(), ptr::null_mut(), ptr::null_mut(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        if ok == 0 {
            bail!("could not encrypt secrets (DPAPI)");
        }
        Ok(take(out))
    }

    pub fn unprotect(data: &[u8]) -> Result<Vec<u8>> {
        let input = Blob { len: data.len() as u32, data: data.as_ptr() as *mut u8 };
        let mut out = Blob { len: 0, data: ptr::null_mut() };
        let ok = unsafe {
            CryptUnprotectData(&input, ptr::null_mut(), ptr::null(), ptr::null_mut(), ptr::null_mut(), CRYPTPROTECT_UI_FORBIDDEN, &mut out)
        };
        if ok == 0 {
            bail!("could not decrypt secrets (DPAPI)");
        }
        Ok(take(out))
    }

    #[cfg(test)]
    mod tests {
        #[test]
        fn round_trip() {
            let enc = super::protect(b"token-123").unwrap();
            assert_ne!(enc, b"token-123");
            assert_eq!(super::unprotect(&enc).unwrap(), b"token-123");
        }
    }
}
