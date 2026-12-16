//! Path normalization, Windows filename sanitization, collision naming, and NFKC search keys.

use std::ffi::OsString;
use std::path::{Component, Path, PathBuf};

/// Reserved Windows DOS device names (case-insensitive, invalid with or without extensions).
const RESERVED_DEVICE_NAMES: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

/// Returns `true` if `ch` is a Unicode BiDi control character that can spoof extensions.
fn is_bidi_override(ch: char) -> bool {
    matches!(
        ch,
        '\u{061C}'
            | '\u{200E}'
            | '\u{200F}'
            | '\u{202A}'..='\u{202E}'
            | '\u{2066}'..='\u{2069}'
    )
}

/// Sanitizes an untrusted filename for Windows 11 / NTFS / cross-platform safety:
/// - Strips forbidden characters `< > : " / \ | ? *`, ASCII controls, and BiDi overrides.
/// - Strips NTFS Alternate Data Stream suffixes (`:` already stripped).
/// - Strips trailing spaces and dots.
/// - Prefixes Windows reserved device names (`CON`, `PRN`, `AUX`, `NUL`, `COM1-9`, `LPT1-9`).
/// - Enforces a safe maximum filename length (leaving headroom for `.<short_id>.pdm.meta.tmp`).
pub fn sanitize_filename(raw: &str) -> String {
    let mut cleaned = String::with_capacity(raw.len());
    for ch in raw.chars() {
        if ch.is_control()
            || is_bidi_override(ch)
            || matches!(ch, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*')
        {
            cleaned.push('_');
        } else {
            cleaned.push(ch);
        }
    }

    // Trim leading/trailing whitespace and trailing dots (invalid on Windows).
    let trimmed = cleaned.trim().trim_end_matches(['.', ' ']);
    let mut result = if trimmed.is_empty() || trimmed == "." || trimmed == ".." {
        "download".to_string()
    } else {
        trimmed.to_string()
    };

    // Guard against reserved Windows device names (even with extensions like "CON.txt").
    let stem_upper = result
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    if RESERVED_DEVICE_NAMES.contains(&stem_upper.as_str()) {
        result.insert(0, '_');
    }

    // Cap length at 200 UTF-8 bytes while preserving extension when possible, leaving room for
    // `.<8hex>.pdm.meta.tmp` sidecar suffixes within the 255-UTF-16 component limit.
    const MAX_NAME_CHARS: usize = 200;
    if result.chars().count() > MAX_NAME_CHARS {
        let path = Path::new(&result);
        let ext = path
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| !e.is_empty() && e.chars().count() <= 16);
        if let Some(ext) = ext {
            let max_stem = MAX_NAME_CHARS.saturating_sub(ext.chars().count() + 1);
            let stem: String = path
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or("download")
                .chars()
                .take(max_stem)
                .collect();
            let stem = stem.trim_end_matches(['.', ' ']);
            let stem = if stem.is_empty() { "download" } else { stem };
            result = format!("{stem}.{ext}");
        } else {
            result = result.chars().take(MAX_NAME_CHARS).collect();
            result = result.trim_end_matches(['.', ' ']).to_string();
            if result.is_empty() {
                result = "download".to_string();
            }
        }
    }

    result
}

/// Ensures `candidate` resolves lexically inside `authorized_dir` (no `..` escape).
pub fn ensure_within_dir(authorized_dir: &Path, filename: &str) -> Result<PathBuf, String> {
    let safe_name = sanitize_filename(filename);
    let candidate = authorized_dir.join(&safe_name);
    let norm_dir = normalize_lexical(authorized_dir);
    let norm_cand = normalize_lexical(&candidate);
    if !norm_cand.starts_with(&norm_dir) || norm_cand == norm_dir {
        return Err(format!(
            "resolved path escapes authorized directory: {}",
            candidate.display()
        ));
    }
    Ok(candidate)
}

/// Lexically normalizes `.` and `..` components without touching the filesystem.
pub fn normalize_lexical(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for comp in path.components() {
        match comp {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

/// Produces a normalized unique path key for SQLite `tasks.path_key` (`UNIQUE`).
/// On Windows, paths are case-folded and slashes normalized to `\`.
pub fn normalize_path_key(path: &Path) -> String {
    let norm = normalize_lexical(path);
    let s = norm.to_string_lossy();
    #[cfg(windows)]
    {
        let stripped = s
            .strip_prefix(r"\\?\UNC\")
            .map(|rest| format!(r"\\{rest}"))
            .or_else(|| s.strip_prefix(r"\\?\").map(|rest| rest.to_string()))
            .unwrap_or_else(|| s.into_owned());
        stripped.replace('/', "\\").to_lowercase()
    }
    #[cfg(not(windows))]
    {
        s.into_owned()
    }
}

/// Builds a collision-avoiding candidate path: `stem (n).ext` (or `stem (n)` if no extension).
pub fn collision_candidate(base: &Path, index: u32) -> PathBuf {
    let parent = base.parent().unwrap_or_else(|| Path::new(""));
    let stem = base
        .file_stem()
        .map(|s| s.to_os_string())
        .unwrap_or_else(|| OsString::from("download"));
    let mut file_name = OsString::new();
    file_name.push(stem);
    file_name.push(format!(" ({index})"));
    if let Some(ext) = base.extension() {
        file_name.push(".");
        file_name.push(ext);
    }
    parent.join(file_name)
}

/// Computes the deterministic same-volume staging paths for a task:
/// - `<dir>/<filename>.<short_id>.pdm.part`
/// - `<dir>/<filename>.<short_id>.pdm.meta`
/// - `<dir>/<filename>.<short_id>.pdm.meta.tmp`
/// - `<dir>/<filename>.<short_id>.pdm.meta.bak`
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StagingPaths {
    pub part: PathBuf,
    pub meta: PathBuf,
    pub meta_tmp: PathBuf,
    pub meta_bak: PathBuf,
}

pub fn task_staging_paths(final_path: &Path, id: &pdm_core::TaskId) -> StagingPaths {
    staging_paths_for(final_path, &uuid::Uuid::from_bytes(*id).simple().to_string())
}

pub fn staging_paths_for(final_path: &Path, short_id: &str) -> StagingPaths {
    let parent = final_path.parent().unwrap_or_else(|| Path::new("."));
    let base_name = final_path
        .file_name()
        .and_then(|n| n.to_str())
        .map(sanitize_filename)
        .unwrap_or_else(|| "download".to_string());
    let short_clean: String = short_id
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .take(40)
        .collect();
    let short = if short_clean.is_empty() {
        "task"
    } else {
        &short_clean
    };

    let part = parent.join(format!("{base_name}.{short}.pdm.part"));
    let meta = parent.join(format!("{base_name}.{short}.pdm.meta"));
    let meta_tmp = parent.join(format!("{base_name}.{short}.pdm.meta.tmp"));
    let meta_bak = parent.join(format!("{base_name}.{short}.pdm.meta.bak"));

    StagingPaths {
        part,
        meta,
        meta_tmp,
        meta_bak,
    }
}

/// Computes the NFKC-normalized, case-folded `search_key` from `filename`, optional `host`,
/// and `category` (used for SQLite `tasks.search_key` search matching).
#[cfg(feature = "db")]
pub fn make_search_key(filename: &str, host: Option<&str>, category: &str) -> String {
    use unicode_normalization::UnicodeNormalization;

    let mut combined = String::with_capacity(
        filename.len() + host.map_or(0, str::len) + category.len() + 2,
    );
    combined.push_str(filename);
    if let Some(h) = host
        && !h.is_empty()
    {
        combined.push(' ');
        combined.push_str(h);
    }
    if !category.is_empty() {
        combined.push(' ');
        combined.push_str(category);
    }
    combined.nfkc().flat_map(char::to_lowercase).collect()
}

/// Normalizes a user search query with the same NFKC + case-fold pipeline as `make_search_key`.
#[cfg(feature = "db")]
pub fn normalize_search_query(query: &str) -> String {
    use unicode_normalization::UnicodeNormalization;
    query.trim().nfkc().flat_map(char::to_lowercase).collect()
}
