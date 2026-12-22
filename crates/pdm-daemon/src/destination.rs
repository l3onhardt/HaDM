use crate::rules_engine::{resolve_category, sanitize_filename, site_matches};
use crate::state::ApiError;
use pdm_ipc::{CategoryDirectory, RulesConfig, SettingsConfig, WireCategory, WireCategory::*};
use std::path::{Path, PathBuf};

pub const EXTENSIONS: &[(WireCategory, &str)] = &[
    (
        Video,
        "mp4 mkv webm mov avi m3u8 mpd ts flv m4v mpg mpeg wmv 3gp m2ts",
    ),
    (Audio, "mp3 m4a flac wav ogg opus aac wma alac aiff"),
    (Archives, "zip rar 7z tar gz xz zst bz2 tgz cab"),
    (
        Software,
        "exe msi msix dmg deb rpm apk iso appx appxbundle msixbundle pkg",
    ),
    (
        Documents,
        "pdf doc docx xls xlsx ppt pptx txt md epub csv rtf odt ods mobi",
    ),
    (
        Images,
        "png jpg jpeg gif webp avif svg bmp psd tif tiff heic ico",
    ),
    (Other, ""),
];

pub fn downloads_dir() -> PathBuf {
    #[cfg(windows)]
    unsafe {
        use std::os::windows::ffi::OsStringExt;
        use windows_sys::Win32::{
            System::Com::CoTaskMemFree,
            UI::Shell::{FOLDERID_Downloads, SHGetKnownFolderPath},
        };
        let mut ptr = std::ptr::null_mut();
        let hr = SHGetKnownFolderPath(&FOLDERID_Downloads, 0, std::ptr::null_mut(), &mut ptr);
        if !ptr.is_null() {
            if hr >= 0 {
                let mut len = 0;
                while *ptr.add(len) != 0 {
                    len += 1;
                }
                let path = PathBuf::from(std::ffi::OsString::from_wide(
                    std::slice::from_raw_parts(ptr, len),
                ));
                CoTaskMemFree(ptr.cast());
                if path.is_absolute() {
                    return path;
                }
            } else {
                CoTaskMemFree(ptr.cast());
            }
        }
    }
    std::env::home_dir().unwrap_or_default().join("Downloads")
}
pub fn invalid(msg: &str) -> ApiError {
    ApiError::new(422, "VALIDATION_ERROR", msg, false)
}
pub fn validate_dir(dir: &str) -> Result<(), ApiError> {
    if !Path::new(dir).is_absolute()
        || dir.chars().any(char::is_control)
        || dir.contains(['<', '>', '"', '|', '*', '?'])
        || dir.get(2..).is_some_and(|s| s.contains(':'))
        || Path::new(dir)
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
    {
        return Err(invalid("Choose a valid absolute download directory"));
    }
    Ok(())
}
pub fn validate_settings(s: &SettingsConfig) -> Result<(), ApiError> {
    validate_dir(&s.default_dir)?;
    for d in s.category_routing.directories.values() {
        match d {
            CategoryDirectory::Absolute { path } => validate_dir(path)?,
            CategoryDirectory::Subdirectory { name } if sanitize_filename(name) != *name => {
                return Err(invalid("Invalid category folder name"));
            }
            _ => {}
        }
    }
    Ok(())
}
pub fn preflight(dir: &Path) -> Result<(), ApiError> {
    let check = || -> std::io::Result<()> {
        std::fs::create_dir_all(dir)?;
        let probe = dir.join(format!(".pdm-{}.tmp", uuid::Uuid::new_v4()));
        let mut opts = std::fs::OpenOptions::new();
        opts.write(true).create_new(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            opts.custom_flags(windows_sys::Win32::Storage::FileSystem::FILE_FLAG_DELETE_ON_CLOSE);
        }
        drop(opts.open(&probe)?);
        #[cfg(not(windows))]
        std::fs::remove_file(probe)?;
        Ok(())
    };
    check().map_err(|e| ApiError::new(422, "DIRECTORY_UNAVAILABLE", e.to_string(), true))
}
pub fn free_bytes(dir: &Path) -> Option<u64> {
    let parent = dir.ancestors().find(|path| path.is_dir())?;
    pdm_storage::platform::query_volume_free_bytes(parent).ok()
}
#[derive(Default)]
pub struct Input<'a> {
    pub host: Option<&'a str>,
    pub mime: Option<&'a str>,
    pub filename: &'a str,
    pub is_media: bool,
    pub category: Option<WireCategory>,
    pub directory: Option<&'a str>,
}
#[derive(serde::Serialize)]
pub struct Destination {
    pub filename: String,
    pub category: WireCategory,
    pub directory: PathBuf,
    pub max_connections: Option<u8>,
}
pub fn host_limit(host: Option<&str>, r: &RulesConfig) -> Option<u8> {
    host.and_then(|host| r.hosts.iter().find(|rule| site_matches(&rule.site, host)))
        .map(|r| r.max_connections.clamp(1, 32))
}
pub fn resolve_destination(i: Input<'_>, s: &SettingsConfig, r: &RulesConfig) -> Destination {
    let filename = sanitize_filename(i.filename);
    let category = i.category.unwrap_or_else(|| {
        let c = resolve_category(r, i.host, i.mime, &filename);
        if c == Other
            && i.is_media
            && !r.categories.iter().any(|rule| {
                crate::rules_engine::rule_match_applies(
                    &rule.rule_match,
                    i.host,
                    i.mime,
                    Path::new(&filename).extension().and_then(|e| e.to_str()),
                )
            })
        {
            Video
        } else {
            c
        }
    });
    let mut directory = PathBuf::from(&s.default_dir);
    if let Some(custom) = i.directory {
        directory = custom.into();
    } else if s.category_routing.enabled {
        match s.category_routing.directories.get(&category) {
            Some(CategoryDirectory::Subdirectory { name }) => directory.push(name),
            Some(CategoryDirectory::Absolute { path }) => directory = path.into(),
            _ => {}
        }
    }
    let max_connections = host_limit(i.host, r);
    Destination {
        filename,
        category,
        directory,
        max_connections,
    }
}
