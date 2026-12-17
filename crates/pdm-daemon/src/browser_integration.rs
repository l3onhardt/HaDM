//! IDM-style automatic zero-friction HKCU browser integration (zero UAC).
//!
//! Automatically registers on daemon startup and on `POST /api/v1/browser/repair`:
//! - `%LOCALAPPDATA%\PDM\NativeMessaging\com.pdm.native_host.json` with deterministic fixed
//!   Extension ID + any unpacked PDM extension IDs discovered via low-RAM streaming scan of
//!   Chromium `Preferences` / `Secure Preferences`.
//! - HKCU `NativeMessagingHosts\com.pdm.native_host` for Chrome, Edge, Brave, Vivaldi, Opera,
//!   and Chromium.
//! - HKCU `Software\Classes\pdm` custom URI protocol (`pdm://launch`,
//!   `pdm://repair-browser-integration`, `pdm://add?...`).
//! - HKCU `Software\Microsoft\Windows\CurrentVersion\Run\PDM` synced with `launch_at_startup`.
//!
//! Users load the extension in their browser. Only retire this installation's legacy CRX entries.

use std::collections::BTreeSet;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, BufReader, Read, Write};
use std::path::{Path, PathBuf};

use pdm_ipc::{BrowserEntry, BrowserIntegrationStatus};
use serde::de::{self, DeserializeSeed, IgnoredAny, MapAccess, Visitor};

/// Deterministic PDM MV3 Chrome/Edge Extension ID (derived from embedded SPKI public key).
pub const FIXED_EXTENSION_ID: &str = "ggajagfongigbcheckdcldgcbbffgenc";
/// Native messaging host identifier matching `com.pdm.native_host`.
pub const NATIVE_HOST_NAME: &str = "com.pdm.native_host";

const MAX_PREFERENCES_BYTES: u64 = 4 * 1024 * 1024;
const MAX_PROFILES_PER_BROWSER: usize = 32;
const MAX_URI_LEN: usize = 8192;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PdmUriAction {
    Launch,
    RepairBrowserIntegration,
    AddDownload { uri: String },
}

/// Validates and parses an incoming `pdm://...` custom protocol URI.
pub fn parse_pdm_uri(raw: &str) -> Result<PdmUriAction, &'static str> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > MAX_URI_LEN {
        return Err("invalid pdm URI length");
    }
    let parsed = url::Url::parse(trimmed).map_err(|_| "malformed pdm URI")?;
    if !parsed.scheme().eq_ignore_ascii_case("pdm") {
        return Err("unsupported URI scheme");
    }
    let host = parsed.host_str().unwrap_or("").to_ascii_lowercase();
    match host.as_str() {
        "" | "launch" | "open" => Ok(PdmUriAction::Launch),
        "repair-browser-integration" | "repair" => Ok(PdmUriAction::RepairBrowserIntegration),
        "add" => {
            for (k, v) in parsed.query_pairs() {
                if (k == "url" || k == "uri" || k == "magnet") && !v.trim().is_empty() {
                    let target = v.trim().to_string();
                    let lower = target.to_ascii_lowercase();
                    if lower.starts_with("http://")
                        || lower.starts_with("https://")
                        || lower.starts_with("magnet:?")
                    {
                        return Ok(PdmUriAction::AddDownload { uri: target });
                    }
                    return Err("unsupported target scheme in pdm://add");
                }
            }
            Err("missing url parameter in pdm://add")
        }
        _ => Err("unknown pdm:// action"),
    }
}

struct BrowserSpec {
    id: &'static str,
    name: &'static str,
    native_host_subkey: &'static str,
    extension_subkey: &'static str,
    profile_env: &'static str,
    profile_rel: &'static str,
    check_root_preferences: bool,
}

const BROWSERS: &[BrowserSpec] = &[
    BrowserSpec {
        id: "chrome",
        name: "Google Chrome",
        native_host_subkey: r"Software\Google\Chrome\NativeMessagingHosts\com.pdm.native_host",
        extension_subkey: r"Software\Google\Chrome\Extensions\ggajagfongigbcheckdcldgcbbffgenc",
        profile_env: "LOCALAPPDATA",
        profile_rel: r"Google\Chrome\User Data",
        check_root_preferences: false,
    },
    BrowserSpec {
        id: "edge",
        name: "Microsoft Edge",
        native_host_subkey: r"Software\Microsoft\Edge\NativeMessagingHosts\com.pdm.native_host",
        extension_subkey: r"Software\Microsoft\Edge\Extensions\ggajagfongigbcheckdcldgcbbffgenc",
        profile_env: "LOCALAPPDATA",
        profile_rel: r"Microsoft\Edge\User Data",
        check_root_preferences: false,
    },
    BrowserSpec {
        id: "brave",
        name: "Brave",
        native_host_subkey: r"Software\BraveSoftware\Brave-Browser\NativeMessagingHosts\com.pdm.native_host",
        extension_subkey: r"Software\BraveSoftware\Brave-Browser\Extensions\ggajagfongigbcheckdcldgcbbffgenc",
        profile_env: "LOCALAPPDATA",
        profile_rel: r"BraveSoftware\Brave-Browser\User Data",
        check_root_preferences: false,
    },
    BrowserSpec {
        id: "vivaldi",
        name: "Vivaldi",
        native_host_subkey: r"Software\Vivaldi\NativeMessagingHosts\com.pdm.native_host",
        extension_subkey: r"Software\Vivaldi\Extensions\ggajagfongigbcheckdcldgcbbffgenc",
        profile_env: "LOCALAPPDATA",
        profile_rel: r"Vivaldi\User Data",
        check_root_preferences: false,
    },
    BrowserSpec {
        id: "opera",
        name: "Opera",
        native_host_subkey: r"Software\Opera Software\Opera Stable\NativeMessagingHosts\com.pdm.native_host",
        extension_subkey: r"Software\Opera Software\Opera Stable\Extensions\ggajagfongigbcheckdcldgcbbffgenc",
        profile_env: "APPDATA",
        profile_rel: r"Opera Software\Opera Stable",
        check_root_preferences: true,
    },
    BrowserSpec {
        id: "chromium",
        name: "Chromium",
        native_host_subkey: r"Software\Chromium\NativeMessagingHosts\com.pdm.native_host",
        extension_subkey: r"Software\Chromium\Extensions\ggajagfongigbcheckdcldgcbbffgenc",
        profile_env: "LOCALAPPDATA",
        profile_rel: r"Chromium\User Data",
        check_root_preferences: false,
    },
];

fn locate_sibling_file(env_override: &str, filename: &str) -> Option<PathBuf> {
    if let Ok(p) = std::env::var(env_override) {
        let path = PathBuf::from(p);
        if path.is_file() {
            return Some(path);
        }
    }
    let cur = std::env::current_exe().ok()?;
    let dir = cur.parent()?;
    let sibling = dir.join(filename);
    if sibling.is_file() {
        return Some(sibling);
    }
    None
}

pub fn locate_native_host_exe() -> Option<PathBuf> {
    locate_sibling_file("PDM_NATIVE_HOST_EXE", "pdm-native-host.exe")
}

pub fn locate_crx_file() -> Option<PathBuf> {
    locate_sibling_file("PDM_CRX_PATH", "pdm-browser.crx")
}

pub fn native_manifest_path() -> PathBuf {
    let base = std::env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    base.join("PDM")
        .join("NativeMessaging")
        .join("com.pdm.native_host.json")
}

fn is_valid_extension_id(id: &str) -> bool {
    id.len() == 32 && id.bytes().all(|b| (b'a'..=b'p').contains(&b))
}

/// Builds the UTF-8 JSON payload for `com.pdm.native_host.json`.
pub fn build_native_host_manifest_json(
    native_host_exe: &Path,
    extra_extension_ids: &BTreeSet<String>,
) -> String {
    let mut origins = BTreeSet::new();
    origins.insert(format!("chrome-extension://{FIXED_EXTENSION_ID}/"));
    for id in extra_extension_ids {
        if is_valid_extension_id(id) {
            origins.insert(format!("chrome-extension://{id}/"));
        }
    }
    let obj = serde_json::json!({
        "name": NATIVE_HOST_NAME,
        "description": "哈DM (哈基米 Download Manager) Native Messaging Host",
        "path": native_host_exe.to_string_lossy(),
        "type": "stdio",
        "allowed_origins": origins.into_iter().collect::<Vec<_>>(),
    });
    serde_json::to_string_pretty(&obj).unwrap_or_else(|_| "{}".to_string())
}

fn write_atomic_utf8(path: &Path, content: &str) -> io::Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    let res = (|| -> io::Result<()> {
        let mut f = File::create(&tmp)?;
        f.write_all(content.as_bytes())?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        fs::rename(&tmp, path)
    })();
    if res.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    res
}

// --- Low-RAM Streaming Chromium Preferences Parser (zero full-file Value DOM) ---

#[derive(Default)]
struct ExtEntrySnippet {
    path: Option<String>,
    location: Option<i64>,
    manifest_name: Option<String>,
}

impl ExtEntrySnippet {
    fn is_pdm_candidate(&self, id: &str) -> bool {
        if !is_valid_extension_id(id) {
            return false;
        }
        if id == FIXED_EXTENSION_ID {
            return true;
        }
        // Only auto-trust unpacked extensions (location == 4 or explicit local path) whose
        // path or manifest name unmistakably refers to PDM.
        let unpacked = self.location == Some(4) || self.path.is_some();
        if !unpacked {
            return false;
        }
        let path_matches = self.path.as_deref().is_some_and(|p| {
            let lower = p.to_ascii_lowercase();
            lower.contains("pdm-browser")
                || lower.contains("pdm\\browser-extension")
                || lower.contains("pdm/browser-extension")
                || lower.contains("\\pdm-")
                || lower.contains("hadm-v")
                || lower.contains("hadm\\browser-extension")
                || lower.contains("hadm/browser-extension")
        });
        let name_matches = self.manifest_name.as_deref().is_some_and(|n| {
            let lower = n.to_ascii_lowercase();
            (lower.contains("pdm") && lower.contains("download"))
                || lower.contains("哈dm")
                || lower.contains("哈基米")
                || lower.contains("hadm")
                || lower.contains("hakimi")
        });
        path_matches || name_matches
    }
}

struct ManifestNameSeed;
impl<'de> DeserializeSeed<'de> for ManifestNameSeed {
    type Value = Option<String>;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = Option<String>;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("extension manifest object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut name = None;
                while let Some(key) = map.next_key::<String>()? {
                    if key == "name" {
                        name = map.next_value::<Option<String>>().ok().flatten();
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(name)
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct ExtEntrySeed;
impl<'de> DeserializeSeed<'de> for ExtEntrySeed {
    type Value = ExtEntrySnippet;

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<Self::Value, D::Error> {
        struct V;
        impl<'de> Visitor<'de> for V {
            type Value = ExtEntrySnippet;
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("extension entry object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Self::Value, A::Error> {
                let mut out = ExtEntrySnippet::default();
                while let Some(key) = map.next_key::<String>()? {
                    match key.as_str() {
                        "path" => out.path = map.next_value::<Option<String>>().ok().flatten(),
                        "location" => out.location = map.next_value::<Option<i64>>().ok().flatten(),
                        "manifest" => {
                            out.manifest_name = map
                                .next_value_seed(ManifestNameSeed)
                                .ok()
                                .flatten();
                        }
                        _ => {
                            let _ = map.next_value::<IgnoredAny>()?;
                        }
                    }
                }
                Ok(out)
            }
        }
        deserializer.deserialize_any(V)
    }
}

struct ExtSettingsSeed<'a>(&'a mut BTreeSet<String>);
impl<'de> DeserializeSeed<'de> for ExtSettingsSeed<'_> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct V<'a>(&'a mut BTreeSet<String>);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("extensions.settings map")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                while let Some(id) = map.next_key::<String>()? {
                    if is_valid_extension_id(&id) {
                        if let Ok(entry) = map.next_value_seed(ExtEntrySeed)
                            && entry.is_pdm_candidate(&id)
                        {
                            self.0.insert(id);
                        }
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(V(self.0))
    }
}

struct ExtensionsSectionSeed<'a>(&'a mut BTreeSet<String>);
impl<'de> DeserializeSeed<'de> for ExtensionsSectionSeed<'_> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct V<'a>(&'a mut BTreeSet<String>);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("extensions object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                while let Some(key) = map.next_key::<String>()? {
                    if key == "settings" {
                        let _ = map.next_value_seed(ExtSettingsSeed(self.0));
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(V(self.0))
    }
}

struct PreferencesRootSeed<'a>(&'a mut BTreeSet<String>);
impl<'de> DeserializeSeed<'de> for PreferencesRootSeed<'_> {
    type Value = ();

    fn deserialize<D: de::Deserializer<'de>>(self, deserializer: D) -> Result<(), D::Error> {
        struct V<'a>(&'a mut BTreeSet<String>);
        impl<'de> Visitor<'de> for V<'_> {
            type Value = ();
            fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str("Preferences root JSON object")
            }
            fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
                while let Some(key) = map.next_key::<String>()? {
                    if key == "extensions" {
                        let _ = map.next_value_seed(ExtensionsSectionSeed(self.0));
                    } else {
                        let _ = map.next_value::<IgnoredAny>()?;
                    }
                }
                Ok(())
            }
        }
        deserializer.deserialize_any(V(self.0))
    }
}

/// Streams a Chromium `Preferences` or `Secure Preferences` reader (capped at 4 MiB) and extracts
/// any PDM extension IDs without materializing the full JSON tree in RAM.
pub fn scan_preferences_reader<R: Read>(reader: R, out: &mut BTreeSet<String>) {
    let limited = reader.take(MAX_PREFERENCES_BYTES + 1);
    let mut de = serde_json::Deserializer::from_reader(BufReader::with_capacity(16 * 1024, limited));
    let _ = PreferencesRootSeed(out).deserialize(&mut de);
}

fn is_reparse_point(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_REPARSE_POINT: u32 = 0x0400;
        (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        let _ = meta;
        false
    }
}

fn scan_preferences_file(path: &Path, out: &mut BTreeSet<String>) {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return;
    };
    if !meta.is_file() || is_reparse_point(&meta) || meta.len() > MAX_PREFERENCES_BYTES {
        return;
    }
    if let Ok(f) = File::open(path) {
        scan_preferences_reader(f, out);
    }
}

fn scan_browser_profiles(spec: &BrowserSpec) -> (bool, BTreeSet<String>) {
    let mut found = BTreeSet::new();
    let Some(base) = std::env::var_os(spec.profile_env) else {
        return (false, found);
    };
    let root = PathBuf::from(base).join(spec.profile_rel);
    let Ok(root_meta) = fs::symlink_metadata(&root) else {
        return (false, found);
    };
    if !root_meta.is_dir() || is_reparse_point(&root_meta) {
        return (false, found);
    }

    if spec.check_root_preferences {
        scan_preferences_file(&root.join("Preferences"), &mut found);
        scan_preferences_file(&root.join("Secure Preferences"), &mut found);
    }

    let Ok(entries) = fs::read_dir(&root) else {
        return (true, found);
    };
    let mut scanned = 0usize;
    for entry in entries.flatten() {
        if scanned >= MAX_PROFILES_PER_BROWSER {
            break;
        }
        let name = entry.file_name();
        let Some(name_str) = name.to_str() else {
            continue;
        };
        let is_profile_dir = name_str == "Default"
            || name_str
                .strip_prefix("Profile ")
                .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()));
        if !is_profile_dir {
            continue;
        }
        let p = entry.path();
        if let Ok(m) = fs::symlink_metadata(&p)
            && m.is_dir()
            && !is_reparse_point(&m)
        {
            scanned += 1;
            scan_preferences_file(&p.join("Preferences"), &mut found);
            scan_preferences_file(&p.join("Secure Preferences"), &mut found);
        }
    }

    (true, found)
}

// --- Native Win32 HKCU Registry Helpers (zero UAC, zero PowerShell) ---

#[cfg(all(windows, not(test)))]
mod win_reg {
    use std::ffi::OsStr;
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_PATH_NOT_FOUND};
    use windows_sys::Win32::System::Registry::{
        HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW, RegSetKeyValueW,
    };

    fn wide_nul(s: &str) -> io::Result<Vec<u16>> {
        let mut wide: Vec<u16> = OsStr::new(s).encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "interior NUL in registry string",
            ));
        }
        wide.push(0);
        Ok(wide)
    }

    pub fn set_hkcu_sz(subkey: &str, value_name: Option<&str>, data: &str) -> io::Result<()> {
        let subkey_w = wide_nul(subkey)?;
        let val_w = match value_name {
            Some(v) => Some(wide_nul(v)?),
            None => None,
        };
        let data_w = wide_nul(data)?;
        let byte_len = data_w
            .len()
            .checked_mul(std::mem::size_of::<u16>())
            .and_then(|n| u32::try_from(n).ok())
            .ok_or_else(|| io::Error::other("REG_SZ payload too large"))?;

        let status = unsafe {
            RegSetKeyValueW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                val_w.as_ref().map_or(null(), |v| v.as_ptr()),
                REG_SZ,
                data_w.as_ptr().cast(),
                byte_len,
            )
        };
        if status != 0 {
            return Err(io::Error::from_raw_os_error(status as i32));
        }
        Ok(())
    }

    pub fn get_hkcu_sz(subkey: &str, value_name: Option<&str>) -> Option<String> {
        let subkey_w = wide_nul(subkey).ok()?;
        let val_w = match value_name {
            Some(v) => Some(wide_nul(v).ok()?),
            None => None,
        };
        let mut cb_data: u32 = 0;
        let rc = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                val_w.as_ref().map_or(null(), |v| v.as_ptr()),
                RRF_RT_REG_SZ,
                null_mut(),
                null_mut(),
                &mut cb_data,
            )
        };
        if rc != 0 || cb_data == 0 || cb_data > 64 * 1024 {
            return None;
        }
        let mut buf = vec![0u16; (cb_data as usize).div_ceil(2)];
        let rc2 = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                subkey_w.as_ptr(),
                val_w.as_ref().map_or(null(), |v| v.as_ptr()),
                RRF_RT_REG_SZ,
                null_mut(),
                buf.as_mut_ptr().cast(),
                &mut cb_data,
            )
        };
        if rc2 != 0 {
            return None;
        }
        let units = (cb_data as usize / 2).min(buf.len());
        let slice = &buf[..units];
        let trimmed = slice.strip_suffix(&[0]).unwrap_or(slice);
        String::from_utf16(trimmed).ok()
    }

    pub fn delete_hkcu_value(subkey: &str, value_name: &str) -> io::Result<()> {
        let subkey_w = wide_nul(subkey)?;
        let val_w = wide_nul(value_name)?;
        let status = unsafe {
            RegDeleteKeyValueW(HKEY_CURRENT_USER, subkey_w.as_ptr(), val_w.as_ptr())
        };
        if status == 0 || status == ERROR_FILE_NOT_FOUND || status == ERROR_PATH_NOT_FOUND {
            Ok(())
        } else {
            Err(io::Error::from_raw_os_error(status as i32))
        }
    }
}

#[cfg(test)]
mod win_reg {
    use std::{cell::RefCell, collections::HashMap, io};
    thread_local! {static VALUES:RefCell<HashMap<(String,String),String>>=RefCell::new(HashMap::new());}
    pub fn set_hkcu_sz(key: &str, name: Option<&str>, data: &str) -> io::Result<()> {
        VALUES.with_borrow_mut(|m| {
            m.insert((key.into(), name.unwrap_or_default().into()), data.into())
        });
        Ok(())
    }
    pub fn get_hkcu_sz(key: &str, name: Option<&str>) -> Option<String> {
        VALUES.with_borrow(|m| {
            m.get(&(key.into(), name.unwrap_or_default().into()))
                .cloned()
        })
    }
    pub fn delete_hkcu_value(key: &str, name: &str) -> io::Result<()> {
        VALUES.with_borrow_mut(|m| m.remove(&(key.into(), name.into())));
        Ok(())
    }
}
#[cfg(all(not(windows), not(test)))]
mod win_reg {
    use std::io;
    pub fn set_hkcu_sz(_subkey: &str, _value_name: Option<&str>, _data: &str) -> io::Result<()> {
        Ok(())
    }
    pub fn get_hkcu_sz(_subkey: &str, _value_name: Option<&str>) -> Option<String> {
        None
    }
    pub fn delete_hkcu_value(_subkey: &str, _value_name: &str) -> io::Result<()> {
        Ok(())
    }
}

const RUN_SUBKEY: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const RUN_VALUE_NAME: &str = "PDM";
const PROTOCOL_SUBKEY: &str = r"Software\Classes\pdm";
const PROTOCOL_CMD_SUBKEY: &str = r"Software\Classes\pdm\shell\open\command";

/// Syncs `HKCU\Software\Microsoft\Windows\CurrentVersion\Run\PDM` with `launch_at_startup`.
pub fn sync_launch_at_startup(enabled: bool) -> io::Result<()> {
    if !enabled {
        return win_reg::delete_hkcu_value(RUN_SUBKEY, RUN_VALUE_NAME);
    }
    let exe = std::env::current_exe()?;
    let cmd = format!("\"{}\"", exe.display());
    if cmd.encode_utf16().count() >= 260 {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "pdm-daemon.exe path exceeds Windows Run 260-char limit",
        ));
    }
    win_reg::set_hkcu_sz(RUN_SUBKEY, Some(RUN_VALUE_NAME), &cmd)
}

fn register_pdm_protocol() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    let cmd = format!("\"{}\" --handle-uri \"%1\"", exe.display());
    win_reg::set_hkcu_sz(PROTOCOL_SUBKEY, None, "URL:哈DM (哈基米 Download Manager) Protocol")?;
    win_reg::set_hkcu_sz(PROTOCOL_SUBKEY, Some("URL Protocol"), "")?;
    win_reg::set_hkcu_sz(PROTOCOL_CMD_SUBKEY, None, &cmd)?;
    Ok(())
}

/// Read-only inspection of browser integration status (does not modify HKCU or files).
pub fn inspect_status(launch_at_startup: bool) -> BrowserIntegrationStatus {
    let manifest_path = native_manifest_path();
    let manifest_str = manifest_path.to_string_lossy().into_owned();
    let native_host_present = locate_native_host_exe().is_some();
    let crx_present = locate_crx_file().is_some();
    let protocol_registered = win_reg::get_hkcu_sz(PROTOCOL_CMD_SUBKEY, None)
        .is_some_and(|v| v.to_ascii_lowercase().contains("--handle-uri"));

    let mut all_discovered = BTreeSet::new();
    let mut browsers = Vec::with_capacity(BROWSERS.len());

    for spec in BROWSERS {
        let (installed, ids) = scan_browser_profiles(spec);
        for id in &ids {
            all_discovered.insert(id.clone());
        }
        let native_host_registered = win_reg::get_hkcu_sz(spec.native_host_subkey, None)
            .is_some_and(|v| v.eq_ignore_ascii_case(&manifest_str) && manifest_path.is_file());
        let extension_registered = ids.contains(FIXED_EXTENSION_ID);

        browsers.push(BrowserEntry {
            id: spec.id.to_string(),
            name: spec.name.to_string(),
            installed,
            extension_present: !ids.is_empty(),
            live_connected: false,
            live_count: 0,
            profiles: vec![],
            extension_version: None,
            last_seen_ms: None,
            native_host_registered,
            extension_registered,
            detected_extension_ids: ids.into_iter().collect(),
        });
    }

    BrowserIntegrationStatus {
        fixed_extension_id: FIXED_EXTENSION_ID.to_string(),
        crx_present,
        native_host_present,
        protocol_registered,
        launch_at_startup,
        discovered_extension_ids: all_discovered.iter().cloned().collect(),
        native_host_registered: browsers.iter().any(|b| b.native_host_registered),
        extension_present: !all_discovered.is_empty(),
        live_connected: false,
        live_count: 0,
        profiles: vec![],
        browsers,
    }
}

// The portable build may have taken over registration since this copy was installed.
// Never remove values belonging to a different installation.
pub fn unregister_browsers() -> io::Result<()> {
    let exe = std::env::current_exe()?;
    unregister_installation(&exe, &native_manifest_path())
}

// Windows browsers can disable externally registered local CRXs. Match the old
// sibling path even when an upgrade no longer ships the file.
fn retire_legacy_crx(key: &str, exe: &Path) -> io::Result<()> {
    let crx = exe.with_file_name("pdm-browser.crx");
    if win_reg::get_hkcu_sz(key, Some("path"))
        .is_some_and(|path| path.eq_ignore_ascii_case(&crx.to_string_lossy()))
        && win_reg::get_hkcu_sz(key, Some("update_url")).is_none()
    {
        win_reg::delete_hkcu_value(key, "version")?;
        win_reg::delete_hkcu_value(key, "path")?;
    }
    Ok(())
}

fn unregister_installation(exe: &Path, manifest: &Path) -> io::Result<()> {
    let matches = |key: &str, name: Option<&str>, expected: &str| {
        win_reg::get_hkcu_sz(key, name).is_some_and(|v| v.eq_ignore_ascii_case(expected))
    };
    let command = format!("\"{}\"", exe.display());
    if matches(RUN_SUBKEY, Some(RUN_VALUE_NAME), &command) {
        win_reg::delete_hkcu_value(RUN_SUBKEY, RUN_VALUE_NAME)?;
    }
    if matches(PROTOCOL_CMD_SUBKEY, None, &format!("{command} --handle-uri \"%1\"")) {
        win_reg::delete_hkcu_value(PROTOCOL_CMD_SUBKEY, "")?;
        win_reg::delete_hkcu_value(PROTOCOL_SUBKEY, "URL Protocol")?;
        win_reg::delete_hkcu_value(PROTOCOL_SUBKEY, "")?;
    }
    let host = exe.with_file_name("pdm-native-host.exe");
    let owns_manifest = fs::read(manifest).ok()
        .and_then(|bytes| serde_json::from_slice::<serde_json::Value>(&bytes).ok())
        .is_some_and(|json| json["path"].as_str().is_some_and(|path| {
            path.eq_ignore_ascii_case(&host.to_string_lossy())
        }));
    for browser in BROWSERS {
        if owns_manifest && matches(browser.native_host_subkey, None, &manifest.to_string_lossy()) {
            win_reg::delete_hkcu_value(browser.native_host_subkey, "")?;
        }
        retire_legacy_crx(browser.extension_subkey, exe)?;
    }
    if owns_manifest {
        fs::remove_file(manifest)?;
    }
    Ok(())
}

/// Performs complete idempotent HKCU registration (NativeMessaging manifest + all 6 browser
/// keys + `pdm://` protocol).
pub fn repair_browsers() -> BrowserIntegrationStatus {
    repair_with_host(locate_native_host_exe())
}
fn repair_with_host(host: Option<PathBuf>) -> BrowserIntegrationStatus {
    let mut discovered = BTreeSet::new();
    for spec in BROWSERS {
        let (_, ids) = scan_browser_profiles(spec);
        discovered.extend(ids);
    }

    let manifest_path = native_manifest_path();
    let manifest_str = manifest_path.to_string_lossy().into_owned();
    let manifest_ready = if let Some(host_exe) = host {
        let json = build_native_host_manifest_json(&host_exe, &discovered);
        // Best-effort sibling manifest refresh too (ignore read-only install dirs)
        if let Some(dir) = host_exe.parent() {
            let _ = write_atomic_utf8(&dir.join("com.pdm.native_host.json"), &json);
        }
        match write_atomic_utf8(&manifest_path, &json) {
            Ok(()) => true,
            Err(e) => {
                tracing::warn!(error = %e, path = %manifest_path.display(), "failed to write native host manifest");
                false
            }
        }
    } else {
        false
    };

    let exe = std::env::current_exe().ok();

    for spec in BROWSERS {
        if manifest_ready
            && let Err(e) = win_reg::set_hkcu_sz(spec.native_host_subkey, None, &manifest_str)
        {
            tracing::debug!(browser = spec.id, error = %e, "HKCU NativeMessaging registration skipped");
        }
        if let Some(ref exe) = exe
            && let Err(e) = retire_legacy_crx(spec.extension_subkey, exe)
        {
            tracing::warn!(browser = spec.id, error = %e, "failed to retire legacy CRX registration");
        }
    }

    if let Err(e) = register_pdm_protocol() {
        tracing::warn!(error = %e, "failed to register HKCU pdm:// protocol");
    }
    inspect_status(win_reg::get_hkcu_sz(RUN_SUBKEY, Some(RUN_VALUE_NAME)).is_some())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repair_retires_only_our_legacy_crx_and_does_not_reinstall_it() {
        let own = BROWSERS[0].extension_subkey;
        let other = BROWSERS[1].extension_subkey;
        let store = BROWSERS[2].extension_subkey;
        let crx = std::env::current_exe().unwrap().with_file_name("pdm-browser.crx");
        for key in [own, store] {
            win_reg::set_hkcu_sz(key, Some("path"), &crx.to_string_lossy()).unwrap();
            win_reg::set_hkcu_sz(key, Some("version"), "1.0.0").unwrap();
        }
        win_reg::set_hkcu_sz(store, Some("update_url"), "https://example.org/update").unwrap();
        win_reg::set_hkcu_sz(other, Some("path"), "other/pdm-browser.crx").unwrap();
        for _ in 0..2 {
            repair_with_host(None);
            for key in [own, BROWSERS[3].extension_subkey] {
                assert!(win_reg::get_hkcu_sz(key, Some("path")).is_none());
                assert!(win_reg::get_hkcu_sz(key, Some("version")).is_none());
            }
            assert_eq!(win_reg::get_hkcu_sz(other, Some("path")).as_deref(), Some("other/pdm-browser.crx"));
            assert_eq!(win_reg::get_hkcu_sz(store, Some("version")).as_deref(), Some("1.0.0"));
            assert!(win_reg::get_hkcu_sz(store, Some("path")).is_some());
            assert!(win_reg::get_hkcu_sz(PROTOCOL_CMD_SUBKEY, None).is_some());
        }
    }

    #[test]
    fn uninstall_respects_other_installations() {
        let path = std::env::temp_dir().join(format!("hadm-{}.json", uuid::Uuid::new_v4()));
        let exe = Path::new("installed/pdm-daemon.exe");
        let json = build_native_host_manifest_json(&exe.with_file_name("pdm-native-host.exe"), &BTreeSet::new());
        fs::write(&path, json).unwrap();
        let key = BROWSERS[0].native_host_subkey;
        win_reg::set_hkcu_sz(key, None, &path.to_string_lossy()).unwrap();
        unregister_installation(Path::new("other/pdm-daemon.exe"), &path).unwrap();
        assert!(path.exists() && win_reg::get_hkcu_sz(key, None).is_some());
        unregister_installation(exe, &path).unwrap();
        assert!(!path.exists() && win_reg::get_hkcu_sz(key, None).is_none());
        unregister_installation(exe, &path).unwrap();
    }

    #[test]
    fn streaming_preferences_scanner_discovers_unpacked_pdm_and_ignores_unrelated() {
        let fake_prefs = r#"{
            "account_info": [{"email": "user@example.com"}],
            "extensions": {
                "settings": {
                    "ggajagfongigbcheckdcldgcbbffgenc": {
                        "location": 4,
                        "path": "E:\\PDM\\dist\\PDM-v1.0.0-win64\\browser-extension",
                        "manifest": {"name": "PDM Download Manager"}
                    },
                    "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa": {
                        "location": 4,
                        "path": "C:\\Users\\dev\\pdm-browser\\dist",
                        "manifest": {"name": "PDM Download Manager"}
                    },
                    "cccccccccccccccccccccccccccccccc": {
                        "location": 4,
                        "path": "C:\\Users\\dev\\custom-ext",
                        "manifest": {"name": "哈DM — 哈基米 Download Manager"}
                    },
                    "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb": {
                        "location": 1,
                        "manifest": {"name": "Unrelated Ad Blocker"}
                    },
                    "not-a-valid-id": {
                        "location": 4,
                        "path": "C:\\pdm-browser"
                    }
                }
            },
            "profile": {"name": "Person 1"}
        }"#;
        let mut found = BTreeSet::new();
        scan_preferences_reader(fake_prefs.as_bytes(), &mut found);
        assert!(found.contains(FIXED_EXTENSION_ID));
        assert!(found.contains("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa"));
        assert!(found.contains("cccccccccccccccccccccccccccccccc"));
        assert!(!found.contains("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb"));
        assert_eq!(found.len(), 3);
    }

    #[test]
    fn browser_repair_preserves_run_pdm() {
        win_reg::set_hkcu_sz(RUN_SUBKEY, Some(RUN_VALUE_NAME), "saved startup").unwrap();
        assert!(repair_with_host(None).launch_at_startup);
        assert_eq!(
            win_reg::get_hkcu_sz(RUN_SUBKEY, Some(RUN_VALUE_NAME)).as_deref(),
            Some("saved startup")
        );
        sync_launch_at_startup(false).unwrap();
        assert!(!repair_with_host(None).launch_at_startup);
    }
    #[test]
    fn manifest_json_includes_fixed_and_discovered_origins() {
        let mut extra = BTreeSet::new();
        extra.insert("cccccccccccccccccccccccccccccccc".to_string());
        extra.insert("invalid_id".to_string());
        let json = build_native_host_manifest_json(
            Path::new(r"E:\PDM\dist\pdm-native-host.exe"),
            &extra,
        );
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed["name"], "com.pdm.native_host");
        assert_eq!(parsed["type"], "stdio");
        let origins = parsed["allowed_origins"].as_array().unwrap();
        assert_eq!(origins.len(), 2);
        assert!(origins.iter().any(|v| v == "chrome-extension://ggajagfongigbcheckdcldgcbbffgenc/"));
        assert!(origins.iter().any(|v| v == "chrome-extension://cccccccccccccccccccccccccccccccc/"));
    }

    #[test]
    fn parse_pdm_uri_handles_launch_repair_and_add_safely() {
        assert_eq!(parse_pdm_uri("pdm://launch"), Ok(PdmUriAction::Launch));
        assert_eq!(
            parse_pdm_uri("pdm://repair-browser-integration?browser=chrome"),
            Ok(PdmUriAction::RepairBrowserIntegration)
        );
        assert_eq!(
            parse_pdm_uri("pdm://add?url=https%3A%2F%2Fexample.com%2Ffile.zip"),
            Ok(PdmUriAction::AddDownload {
                uri: "https://example.com/file.zip".to_string()
            })
        );
        assert_eq!(
            parse_pdm_uri("pdm://add?magnet=magnet%3A%3Fxt%3Durn%3Abtih%3A0123456789abcdef0123456789abcdef01234567"),
            Ok(PdmUriAction::AddDownload {
                uri: "magnet:?xt=urn:btih:0123456789abcdef0123456789abcdef01234567".to_string()
            })
        );
        assert!(parse_pdm_uri("pdm://add?url=file:///C:/Windows/win.ini").is_err());
        assert!(parse_pdm_uri("javascript:alert(1)").is_err());
    }
}
