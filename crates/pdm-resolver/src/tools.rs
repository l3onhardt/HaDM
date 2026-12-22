use crate::{Result, error, failed, process};
use pdm_ipc::{ToolPaths, ToolStatus, ToolsStatus};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    env,
    io::{Cursor, Read},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::{fs, process::Command};
use tokio_util::sync::CancellationToken;

pub fn root() -> PathBuf {
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(env::temp_dir)
        .join("PDM")
}
fn valid_version(v: &str) -> bool {
    !v.is_empty()
        && v.len() < 128
        && !v.starts_with('.')
        && v.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
}
fn pointer(dir: &Path) -> Value {
    std::fs::read(dir.join("current.json"))
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default()
}
fn candidates(name: &str, custom: Option<&String>) -> Vec<PathBuf> {
    let exe = format!("{name}{}", env::consts::EXE_SUFFIX);
    let bin = root().join("bin");
    let dir = bin.join(name);
    let mut files: Vec<_> = custom.map(PathBuf::from).into_iter().collect();
    if let Some(ver) = pointer(&dir)["current"]
        .as_str()
        .filter(|v| valid_version(v))
    {
        files.push(dir.join(ver).join(&exe));
    }
    if name == "ffprobe" {
        let bundle = bin.join("ffmpeg");
        if let Some(ver) = pointer(&bundle)["current"]
            .as_str()
            .filter(|v| valid_version(v))
        {
            files.push(bundle.join(ver).join(&exe));
        }
    }
    files.extend([dir.join(&exe), bin.join(&exe)]);
    if let Ok(mut path) = env::current_exe() {
        path.set_file_name(&exe);
        files.push(path);
    }
    files.extend(env::split_paths(&env::var_os("PATH").unwrap_or_default()).map(|d| d.join(&exe)));
    files
}
async fn version(name: &str, path: &Path) -> Option<String> {
    if !path.is_absolute() || !path.is_file() {
        return None;
    }
    let mut cmd = Command::new(path);
    if name == "yt-dlp" {
        cmd.args(["--ignore-config", "--no-plugin-dirs"]);
    }
    let out = process::run(
        cmd.arg(if name.starts_with("ff") {
            "-version"
        } else {
            "--version"
        }),
        &CancellationToken::new(),
        Duration::from_secs(12),
        None,
    )
    .await
    .ok()?;
    let line = String::from_utf8_lossy(&out.stdout)
        .lines()
        .next()?
        .trim()
        .to_owned();
    let valid = match name {
        "yt-dlp" => line.chars().next()?.is_ascii_digit(),
        "node" => line
            .strip_prefix('v')
            .and_then(|s| s.split('.').next()?.parse::<u32>().ok())
            .is_some_and(|major| major >= 22),
        "deno" => line
            .strip_prefix("deno ")
            .and_then(|s| {
                let mut v = s.split('.');
                Some((
                    v.next()?.parse::<u32>().ok()?,
                    v.next()?.parse::<u32>().ok()?,
                ))
            })
            .is_some_and(|v| v >= (2, 3)),
        _ => line.starts_with(name),
    };
    (out.ok && valid).then_some(line)
}
async fn detect(name: &str, custom: Option<&String>) -> ToolStatus {
    for path in candidates(name, custom) {
        if let Some(ver) = version(name, &path).await {
            return ToolStatus {
                name: name.into(),
                available: true,
                path: Some(path.to_string_lossy().into()),
                version: Some(ver),
            };
        }
    }
    ToolStatus {
        name: name.into(),
        ..Default::default()
    }
}
pub async fn ffmpeg_path(paths: &ToolPaths) -> Option<String> {
    detect("ffmpeg", paths.ffmpeg_path.as_ref()).await.path
}
struct StatusEntry {
    versions: [Value; 5],
    checked: std::time::Instant,
    status: ToolsStatus,
}
static STATUS: std::sync::LazyLock<
    tokio::sync::Mutex<std::collections::HashMap<ToolPaths, StatusEntry>>,
> = std::sync::LazyLock::new(Default::default);

pub async fn status(paths: &ToolPaths) -> ToolsStatus {
    let mut cache = STATUS.lock().await;
    let bin = root().join("bin");
    let versions =
        ["yt-dlp", "ffmpeg", "ffprobe", "deno", "node"].map(|name| pointer(&bin.join(name)));
    cache.retain(|_, entry| {
        entry.checked.elapsed() < Duration::from_secs(60) && entry.versions == versions
    });
    if let Some(entry) = cache.get(paths) {
        return entry.status.clone();
    }
    let status = detect_status(paths).await;
    cache.insert(
        paths.clone(),
        StatusEntry {
            versions,
            checked: std::time::Instant::now(),
            status: status.clone(),
        },
    );
    status
}
async fn detect_status(paths: &ToolPaths) -> ToolsStatus {
    let sibling = paths.ffmpeg_path.as_ref().map(|p| {
        Path::new(p)
            .with_file_name("ffprobe.exe")
            .to_string_lossy()
            .into_owned()
    });
    let (yt_dlp, ffmpeg, ffprobe, mut js_runtime) = tokio::join!(
        detect("yt-dlp", paths.yt_dlp_path.as_ref()),
        detect("ffmpeg", paths.ffmpeg_path.as_ref()),
        detect("ffprobe", paths.ffprobe_path.as_ref().or(sibling.as_ref())),
        detect("deno", paths.deno_path.as_ref())
    );
    if !js_runtime.available {
        js_runtime = detect("node", paths.node_path.as_ref()).await;
    }
    let mut ejs_available = false;
    if let Some(path) = &yt_dlp.path {
        let cmd = &mut Command::new(path);
        cmd.args([
            "--ignore-config",
            "--no-plugin-dirs",
            "--no-js-runtimes",
            "--verbose",
            "--simulate",
            "--",
            "pdm-invalid-input",
        ]);
        if let Ok(out) = process::run(
            cmd,
            &CancellationToken::new(),
            Duration::from_secs(12),
            None,
        )
        .await
        {
            ejs_available = out.stderr.lines().any(|line| {
                line.starts_with("[debug] Optional libraries:") && line.contains("yt_dlp_ejs")
                    || line.starts_with("[debug] yt-dlp version") && line.contains("(win")
            });
        }
    }
    ToolsStatus {
        youtube_ready: yt_dlp.available
            && js_runtime.available
            && ffmpeg.available
            && ffprobe.available
            && ejs_available,
        yt_dlp,
        ffmpeg,
        ffprobe,
        js_runtime,
        ejs_available,
    }
}
async fn download(
    url: &str,
    limit: usize,
    config: Option<&pdm_ipc::ProxyConfig>,
) -> Result<Vec<u8>> {
    let mut resp = crate::proxy::client(config)
        .https_only(true)
        .user_agent("PDM/1.0")
        .timeout(Duration::from_secs(240))
        .build()
        .map_err(failed)?
        .get(url)
        .send()
        .await
        .map_err(failed)?
        .error_for_status()
        .map_err(failed)?;
    let mut data = Vec::new();
    while let Some(chunk) = resp.chunk().await.map_err(failed)? {
        if data.len() + chunk.len() > limit {
            return Err(error("TOOL_TOO_LARGE"));
        }
        data.extend(chunk);
    }
    Ok(data)
}
fn extract(data: &[u8], exe: &str) -> Result<Vec<u8>> {
    let mut zip = zip::ZipArchive::new(Cursor::new(data)).map_err(failed)?;
    for i in 0..zip.len() {
        let file = zip.by_index(i).map_err(failed)?;
        if file
            .enclosed_name()
            .and_then(|p| p.file_name().map(|n| n == exe))
            == Some(true)
            && file.size() <= 300 << 20
        {
            let mut buf = vec![];
            file.take(300 << 20).read_to_end(&mut buf).map_err(failed)?;
            return Ok(buf);
        }
    }
    Err(error("TOOL_INVALID_ARCHIVE"))
}
async fn activate(dir: &Path, version: &str, old: Option<&str>) -> Result<()> {
    let tmp = dir.join(format!("{}.tmp", uuid::Uuid::new_v4()));
    fs::write(&tmp, json!({"current":version,"previous":old}).to_string())
        .await
        .map_err(failed)?;
    fs::rename(tmp, dir.join("current.json"))
        .await
        .map_err(failed)
}
static INSTALL: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
struct Release {
    tag: String,
    url: String,
    digest: String,
    zip: bool,
}
async fn node_release(config: Option<&pdm_ipc::ProxyConfig>) -> Result<Release> {
    let index: Value = serde_json::from_slice(
        &download("https://nodejs.org/dist/index.json", 4 << 20, config).await?,
    )
    .map_err(failed)?;
    let tag = index
        .as_array()
        .and_then(|versions| versions.iter().find(|v| v["lts"].is_string()))
        .and_then(|v| v["version"].as_str())
        .filter(|s| valid_version(s))
        .ok_or_else(|| error("TOOL_INVALID_VERSION"))?;
    let base = format!("https://nodejs.org/dist/{tag}");
    let filename = format!("node-{tag}-win-x64.zip");
    let sums = download(&format!("{base}/SHASUMS256.txt"), 1 << 20, config).await?;
    let digest = std::str::from_utf8(&sums)
        .map_err(failed)?
        .lines()
        .find_map(|line| {
            let mut parts = line.split_whitespace();
            let hash = parts.next()?;
            (parts.next()? == filename).then(|| hash.to_owned())
        })
        .ok_or_else(|| error("TOOL_DIGEST_MISSING"))?;
    Ok(Release {
        tag: tag.to_owned(),
        url: format!("{base}/{filename}"),
        digest,
        zip: true,
    })
}
fn matches_asset(name: &str, asset: &str) -> bool {
    name == asset
        || (asset == "ffmpeg-master-latest-win64-gpl.zip"
            && name.starts_with("ffmpeg-N-")
            && name.ends_with("-win64-gpl.zip"))
}

async fn github_release(tool: &str, config: Option<&pdm_ipc::ProxyConfig>) -> Result<Release> {
    let (repo, asset) = match tool {
        "yt-dlp" => ("yt-dlp/yt-dlp", "yt-dlp.exe"),
        "deno" => ("denoland/deno", "deno-x86_64-pc-windows-msvc.zip"),
        "ffmpeg" | "ffprobe" => ("BtbN/FFmpeg-Builds", "ffmpeg-master-latest-win64-gpl.zip"),
        _ => return Err(error("UNSUPPORTED_TOOL")),
    };
    let release = download(
        &format!("https://api.github.com/repos/{repo}/releases/latest"),
        4 << 20,
        config,
    )
    .await?;
    let release: Value = serde_json::from_slice(&release).map_err(failed)?;
    let item = release["assets"]
        .as_array()
        .and_then(|a| {
            a.iter()
                .find(|v| v["name"].as_str().is_some_and(|n| matches_asset(n, asset)))
        })
        .ok_or_else(|| error("TOOL_ASSET_MISSING"))?;
    let digest = item["digest"]
        .as_str()
        .and_then(|s| s.strip_prefix("sha256:"))
        .ok_or_else(|| error("TOOL_DIGEST_MISSING"))?;
    let url = item["browser_download_url"]
        .as_str()
        .filter(|s| s.starts_with(&format!("https://github.com/{repo}/releases/download/")))
        .ok_or_else(|| error("TOOL_INVALID_URL"))?;
    let tag = release["tag_name"]
        .as_str()
        .filter(|s| valid_version(s))
        .ok_or_else(|| error("TOOL_INVALID_VERSION"))?;
    Ok(Release {
        tag: tag.into(),
        url: url.into(),
        digest: digest.into(),
        zip: asset.ends_with(".zip"),
    })
}
pub async fn install_tool(tool: &str, config: Option<&pdm_ipc::ProxyConfig>) -> Result<()> {
    let _lock = INSTALL.lock().await;
    let Release {
        tag,
        url,
        digest,
        zip,
    } = if tool == "node" {
        node_release(config).await?
    } else {
        github_release(tool, config).await?
    };
    let data = download(&url, 350 << 20, config).await?;
    if hex::encode(Sha256::digest(&data)) != digest {
        return Err(error("TOOL_DIGEST_MISMATCH"));
    }
    let ver = format!("{tag}-{}", &digest[..12]);
    let dir = root().join("bin").join(tool);
    fs::create_dir_all(dir.join(&ver)).await.map_err(failed)?;
    if zip {
        // FFmpeg and FFprobe share a release archive and one atomic version pointer.
        let archive = std::sync::Arc::new(data);
        let probe = (tool == "ffmpeg").then_some("ffprobe");
        for name in std::iter::once(tool).chain(probe) {
            let exe = format!("{name}.exe");
            let archive = archive.clone();
            let bytes = tokio::task::spawn_blocking(move || extract(&archive, &exe))
                .await
                .map_err(failed)??;
            stage_executable(&dir, &ver, name, bytes).await?;
        }
    } else {
        stage_executable(&dir, &ver, tool, data).await?;
    }
    STATUS.lock().await.clear();
    let old = pointer(&dir);
    if old["current"] == ver {
        return Ok(());
    }
    activate(&dir, &ver, old["current"].as_str()).await
}

async fn stage_executable(dir: &Path, ver: &str, tool: &str, data: Vec<u8>) -> Result<()> {
    let dest = dir.join(ver).join(format!("{tool}.exe"));
    if fs::read(&dest).await.ok().as_ref() != Some(&data) {
        let tmp = dir.join(format!("{}.tmp", uuid::Uuid::new_v4()));
        fs::write(&tmp, data).await.map_err(failed)?;
        fs::rename(tmp, &dest).await.map_err(failed)?;
    }
    version(tool, &dest)
        .await
        .ok_or_else(|| error("TOOL_INVALID_VERSION"))?;
    Ok(())
}
pub async fn rollback(tool: &str) -> Result<()> {
    let _lock = INSTALL.lock().await;
    if !matches!(tool, "yt-dlp" | "deno" | "ffmpeg" | "ffprobe" | "node") {
        return Err(error("UNSUPPORTED_TOOL"));
    }
    let dir = root().join("bin").join(tool);
    let result = rollback_in(&dir, tool).await;
    STATUS.lock().await.clear();
    result
}
async fn rollback_in(dir: &Path, tool: &str) -> Result<()> {
    let old = pointer(dir);
    let prev = old["previous"]
        .as_str()
        .filter(|s| valid_version(s))
        .ok_or_else(|| error("TOOL_NO_ROLLBACK"))?;
    version(tool, &dir.join(prev).join(format!("{tool}.exe")))
        .await
        .ok_or_else(|| error("TOOL_INVALID_VERSION"))?;
    activate(dir, prev, old["current"].as_str()).await
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn matches_only_static_windows_ffmpeg_archives() {
        let asset = "ffmpeg-master-latest-win64-gpl.zip";
        assert!(matches_asset(asset, asset));
        assert!(matches_asset(
            "ffmpeg-N-130073-g2a475454f8-win64-gpl.zip",
            asset
        ));
        assert!(!matches_asset(
            "ffmpeg-N-130073-win64-gpl-shared.zip",
            asset
        ));
        assert!(!matches_asset("ffmpeg-N-130073-linux64-gpl.zip", asset));
        assert!(!matches_asset(
            "ffmpeg-N-130073-win64-gpl.zip",
            "yt-dlp.exe"
        ));
    }
    #[tokio::test]
    async fn activation_and_rollback_preserve_working_pointer() {
        let dir = env::temp_dir().join(format!("pdm-tools-{}", uuid::Uuid::new_v4()));
        fs::create_dir_all(dir.join("v1")).await.unwrap();
        activate(&dir, "v1", None).await.unwrap();
        activate(&dir, "v2", Some("v1")).await.unwrap();
        assert!(rollback_in(&dir, "node").await.is_err());
        assert_eq!(pointer(&dir)["current"], "v2");
        if let Some(node) = detect("node", None).await.path {
            fs::copy(node, dir.join("v1/node.exe")).await.unwrap();
            rollback_in(&dir, "node").await.unwrap();
            assert_eq!(pointer(&dir), json!({"current":"v1","previous":"v2"}));
        }
        fs::remove_dir_all(dir).await.unwrap();
    }
}
