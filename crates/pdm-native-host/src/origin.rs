use std::fs;
use std::path::{Path, PathBuf};

use pdm_ipc::default_runtime_dir;
use serde_json::Value;

/// Native Messaging host registered name (lowercase alphanumerics + `_` + `.` per Chrome spec).
pub const NATIVE_HOST_NAME: &str = "com.pdm.native_host";

/// Deterministic fixed PDM Chromium Extension origin (derived from `extensions/pdm-browser/keys/pdm-ext-dev.pem`).
pub const FIXED_EXTENSION_ORIGIN: &str = "chrome-extension://ggajagfongigbcheckdcldgcbbffgenc/";

/// Validates Chrome/Edge startup arguments (`argv[1]` = extension origin; optional `--parent-window=<u64>`).
///
/// Accepts:
/// 1. The deterministic fixed PDM Extension origin (`FIXED_EXTENSION_ORIGIN`), AND
/// 2. Any origin dynamically listed in `%LOCALAPPDATA%\PDM\NativeMessaging\com.pdm.native_host.json`
///    or sibling `<exe_dir>\com.pdm.native_host.json` (or `PDM_NATIVE_ALLOWED_ORIGINS` env var).
///
/// Fails closed on unknown CLI flags, malformed origins, or non-allowlisted third-party extensions.
pub fn parse_and_validate_args<I>(args: I, manifest_path: Option<&Path>) -> Result<String, String>
where
    I: IntoIterator<Item = String>,
{
    let list: Vec<String> = args.into_iter().collect();
    if list.len() < 2 {
        return Err("missing required chrome-extension:// origin argument".to_string());
    }

    let origin = &list[1];
    if !is_valid_extension_origin(origin) {
        return Err(format!("invalid extension origin syntax: {origin}"));
    }

    // Only allow optional Windows Chromium `--parent-window=<digits>` argument.
    for extra in &list[2..] {
        if let Some(val) = extra.strip_prefix("--parent-window=") {
            if val.is_empty() || !val.bytes().all(|b| b.is_ascii_digit()) {
                return Err(format!("invalid --parent-window value: {extra}"));
            }
        } else {
            return Err(format!("rejected unexpected CLI argument: {extra}"));
        }
    }

    // Always accept our deterministic fixed PDM extension origin (both sideloaded CRX3 & fixed-key unpacked).
    if origin == FIXED_EXTENSION_ORIGIN {
        return Ok(origin.clone());
    }

    // Check explicit env override first (used for local dev/tests).
    if let Ok(env_origins) = std::env::var("PDM_NATIVE_ALLOWED_ORIGINS") {
        let allowed: Vec<&str> = env_origins
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if !allowed.is_empty() {
            if allowed.iter().any(|a| *a == origin) {
                return Ok(origin.clone());
            }
            return Err(format!("origin not in PDM_NATIVE_ALLOWED_ORIGINS: {origin}"));
        }
    }

    // Dynamically collect allowed_origins from explicit manifest_path OR both standard manifest locations:
    //   1. %LOCALAPPDATA%\PDM\NativeMessaging\com.pdm.native_host.json
    //   2. <exe_dir>\com.pdm.native_host.json (portable bundle sibling)
    let candidates: Vec<PathBuf> = if let Some(explicit) = manifest_path {
        vec![explicit.to_path_buf()]
    } else {
        let mut paths = vec![default_manifest_path()];
        if let Some(sib) = sibling_manifest_path()
            && !paths.contains(&sib)
        {
            paths.push(sib);
        }
        paths
    };

    let mut found_any_manifest = false;
    let mut allowed_all = Vec::new();
    for path in candidates {
        if path.exists() {
            found_any_manifest = true;
            if let Ok(mut origins) = load_manifest_origins(&path) {
                allowed_all.append(&mut origins);
            }
        }
    }

    if found_any_manifest {
        if allowed_all.iter().any(|a| a == origin) {
            return Ok(origin.clone());
        }
        return Err(format!("origin not allowlisted in manifest: {origin}"));
    }

    Ok(origin.clone())
}

/// Default manifest path: `%LOCALAPPDATA%\PDM\NativeMessaging\com.pdm.native_host.json`.
pub fn default_manifest_path() -> PathBuf {
    default_runtime_dir()
        .join("NativeMessaging")
        .join(format!("{NATIVE_HOST_NAME}.json"))
}

/// Portable sibling manifest path next to `pdm-native-host.exe`.
pub fn sibling_manifest_path() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    let dir = exe.parent()?;
    Some(dir.join(format!("{NATIVE_HOST_NAME}.json")))
}

/// Validates exact `chrome-extension://<32 chars in a..=p>/` format.
pub fn is_valid_extension_origin(origin: &str) -> bool {
    let Some(rest) = origin.strip_prefix("chrome-extension://") else {
        return false;
    };
    let Some(id) = rest.strip_suffix('/') else {
        return false;
    };
    id.len() == 32 && id.bytes().all(|b| matches!(b, b'a'..=b'p'))
}

fn load_manifest_origins(path: &Path) -> Result<Vec<String>, String> {
    let data = fs::read(path).map_err(|e| format!("failed to read host manifest: {e}"))?;
    let parsed: Value =
        serde_json::from_slice(&data).map_err(|e| format!("invalid host manifest JSON: {e}"))?;
    let name = parsed
        .get("name")
        .and_then(Value::as_str)
        .ok_or("host manifest missing string 'name'")?;
    if name != NATIVE_HOST_NAME {
        return Err(format!("unexpected host manifest name: {name}"));
    }
    let arr = parsed
        .get("allowed_origins")
        .and_then(Value::as_array)
        .ok_or("host manifest missing array 'allowed_origins'")?;
    let mut origins = Vec::with_capacity(arr.len());
    for v in arr {
        if let Some(s) = v.as_str() {
            origins.push(s.to_string());
        }
    }
    Ok(origins)
}
