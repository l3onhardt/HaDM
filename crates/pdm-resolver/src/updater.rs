//! GitHub release metadata is the trust anchor. Only locally constructed filenames
//! are used for staging, and a digest is required before any artifact is accepted.
use crate::{Result, error};
use pdm_ipc::{ProxyConfig, ProxyScheme, UpdateInstallMode as Mode, WireError};
use reqwest::{Client, Url};
use serde::Deserialize;
use sha2::{Digest, Sha256};
use std::{
    env, fs,
    io::{Read, Seek},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use tokio::io::AsyncWriteExt;

const MAX_ASSET: u64 = 256 * 1024 * 1024;
const REPO: &str = "l3onhardt/HaDM";
fn check_error<T>(_: T) -> WireError {
    error("UPDATE_CHECK_FAILED")
}
fn download_error<T>(_: T) -> WireError {
    error("UPDATE_DOWNLOAD_FAILED")
}
fn apply_error<T>(_: T) -> WireError {
    error("UPDATE_APPLY_FAILED")
}

pub fn parse_semver(s: &str) -> Option<(u64, u64, u64)> {
    let mut parts = s.strip_prefix('v').unwrap_or(s).split('.');
    let mut number = || {
        let p = parts.next()?;
        if !p.bytes().all(|b| b.is_ascii_digit()) || (p.starts_with('0') && p.len() > 1) {
            return None;
        }
        p.parse().ok()
    };
    let version = (number()?, number()?, number()?);
    parts.next().is_none().then_some(version)
}
pub fn is_newer(current: &str, candidate: &str) -> bool {
    matches!((parse_semver(current),parse_semver(candidate)),(Some(a),Some(b)) if b>a)
}
fn mode_at(dir: &Path, local: Option<PathBuf>) -> Mode {
    if dir.join("unins000.exe").is_file()
        || local.is_some_and(|base| {
            Path::new(&dir.to_string_lossy().to_lowercase())
                .starts_with(base.join("Programs/HaDM").to_string_lossy().to_lowercase())
        })
    {
        Mode::Installer
    } else {
        Mode::Portable
    }
}
pub fn detect_install_mode() -> Mode {
    env::current_exe()
        .ok()
        .as_deref()
        .and_then(Path::parent)
        .map(|p| mode_at(p, env::var_os("LOCALAPPDATA").map(PathBuf::from)))
        .unwrap_or(Mode::Portable)
}

#[derive(Deserialize)]
struct GithubRelease {
    tag_name: String,
    name: Option<String>,
    body: Option<String>,
    published_at: Option<String>,
    #[serde(default)]
    prerelease: bool,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    assets: Vec<GithubAsset>,
}
#[derive(Deserialize)]
struct GithubAsset {
    name: String,
    size: Option<u64>,
    digest: Option<String>,
    browser_download_url: String,
}
#[derive(Clone, Debug)]
pub struct Asset {
    pub mode: Mode,
    pub name: String,
    pub size: Option<u64>,
    pub sha256: String,
    url: String,
    local: bool,
}
#[derive(Clone, Debug)]
pub struct Release {
    pub version: String,
    pub name: Option<String>,
    pub notes: Option<String>,
    pub url: String,
    pub published_at: Option<String>,
    pub asset: Option<Asset>,
}
struct Source {
    repo: String,
    api: Url,
    local: bool,
}

fn valid_repo(repo: &str) -> bool {
    let Some((owner, name)) = repo.split_once('/') else {
        return false;
    };
    !owner.is_empty()
        && owner.len() <= 39
        && !owner.starts_with('-')
        && !owner.ends_with('-')
        && owner
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || c == b'-')
        && !matches!(name, "" | "." | "..")
        && name.len() <= 100
        && name
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || b"._-".contains(&c))
}
impl Source {
    fn new(repo: String, base: Option<String>) -> Result<Self> {
        let local = base.is_some();
        let api =
            Url::parse(base.as_deref().unwrap_or("https://api.github.com")).map_err(check_error)?;
        if local
            && (!matches!(api.scheme(), "http" | "https")
                || !matches!(api.host_str(), Some("127.0.0.1" | "localhost" | "[::1]"))
                || api.query().is_some()
                || api.fragment().is_some()
                || !api.username().is_empty()
                || api.password().is_some())
        {
            return Err(check_error(()));
        }
        Ok(Self { repo, api, local })
    }
    fn validate(&self, url: &str) -> Result<()> {
        let parsed = Url::parse(url).map_err(check_error)?;
        let prefix = format!("https://github.com/{}/releases/download/", self.repo);
        let ok = if self.local {
            parsed.origin() == self.api.origin()
        } else {
            url.starts_with(&prefix) && parsed.as_str().starts_with(&prefix)
        };
        if !ok {
            return Err(check_error(()));
        }
        Ok(())
    }
}

fn client(local: bool, proxy: Option<&ProxyConfig>) -> Result<Client> {
    let mut builder = Client::builder()
        .user_agent(concat!("HaDM/", env!("CARGO_PKG_VERSION")))
        .https_only(!local)
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(Duration::from_secs(30))
        .no_proxy();
    if local {
        builder = builder.redirect(reqwest::redirect::Policy::none());
    }
    if let Some(p) = proxy {
        let scheme = match p.scheme {
            ProxyScheme::Http => "http",
            ProxyScheme::Socks5 => "socks5h",
        };
        let host = if p.host.parse::<std::net::Ipv6Addr>().is_ok() {
            format!("[{}]", p.host)
        } else {
            p.host.clone()
        };
        builder = builder.proxy(
            reqwest::Proxy::all(format!("{scheme}://{host}:{}", p.port)).map_err(check_error)?,
        );
    }
    builder.build().map_err(check_error)
}
async fn small_get(client: &Client, url: &str, limit: usize) -> Result<Vec<u8>> {
    let mut response = client
        .get(url)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(check_error)?;
    if !response.status().is_success()
        || response.content_length().is_some_and(|n| n > limit as u64)
    {
        return Err(check_error(()));
    }
    let mut data = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(check_error)? {
        if data.len() + chunk.len() > limit {
            return Err(check_error(()));
        }
        data.extend_from_slice(&chunk);
    }
    Ok(data)
}
fn digest(s: &str) -> Option<String> {
    (s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())).then(|| s.to_ascii_lowercase())
}

async fn resolve(
    source: &Source,
    current: &str,
    preferred: Mode,
    proxy: Option<&ProxyConfig>,
) -> Result<Release> {
    let client = client(source.local, proxy)?;
    let url = format!(
        "{}/repos/{}/releases/latest",
        source.api.as_str().trim_end_matches('/'),
        source.repo
    );
    let data = small_get(&client, &url, 2 * 1024 * 1024).await?;
    let r: GithubRelease = serde_json::from_slice(&data).map_err(check_error)?;
    if r.prerelease
        || r.draft
        || parse_semver(&r.tag_name).is_none()
        || parse_semver(current).is_none()
    {
        return Err(check_error(()));
    }
    let v = r.tag_name.strip_prefix('v').unwrap_or(&r.tag_name);
    let mut release = Release {
        version: v.to_owned(),
        name: r.name,
        notes: r.body.map(|s| s.chars().take(16384).collect()),
        url: format!(
            "https://github.com/{}/releases/tag/{}",
            source.repo, r.tag_name
        ),
        published_at: r.published_at,
        asset: None,
    };
    if !is_newer(current, v) {
        return Ok(release);
    }
    let modes = match preferred {
        Mode::Installer => [Mode::Installer, Mode::Portable],
        Mode::Portable => [Mode::Portable, Mode::Installer],
    };
    let (mode, asset) = modes
        .into_iter()
        .find_map(|mode| {
            let names = match mode {
                Mode::Installer => [
                    format!("HaDM-{v}-Setup-x64.exe"),
                    format!("HaDM-v{v}-Setup-x64.exe"),
                ],
                Mode::Portable => [
                    format!("HaDM-v{v}-win64.zip"),
                    format!("HaDM-{v}-win64.zip"),
                ],
            };
            names
                .into_iter()
                .find_map(|name| r.assets.iter().find(|a| a.name.eq_ignore_ascii_case(&name)))
                .map(|a| (mode, a))
        })
        .ok_or_else(|| error("UPDATE_NOT_AVAILABLE"))?;
    source.validate(&asset.browser_download_url)?;
    if asset.size.is_some_and(|n| n == 0 || n > MAX_ASSET) {
        return Err(download_error(()));
    }
    let missing = || error("UPDATE_DIGEST_MISSING");
    let sha256 = match asset
        .digest
        .as_deref()
        .and_then(|s| s.strip_prefix("sha256:"))
        .and_then(digest)
    {
        Some(hash) => hash,
        None => {
            let sidecar = format!("{}.sha256", asset.name);
            let a = r
                .assets
                .iter()
                .find(|a| a.name == sidecar)
                .ok_or_else(missing)?;
            source.validate(&a.browser_download_url)?;
            let data = small_get(&client, &a.browser_download_url, 65536)
                .await
                .map_err(|_| missing())?;
            std::str::from_utf8(&data)
                .ok()
                .and_then(|s| s.split_ascii_whitespace().next())
                .and_then(digest)
                .ok_or_else(missing)?
        }
    };
    release.asset = Some(Asset {
        mode,
        name: asset.name.clone(),
        size: asset.size,
        sha256,
        url: asset.browser_download_url.clone(),
        local: source.local,
    });
    Ok(release)
}

pub async fn check_latest(
    current: &str,
    mode: Mode,
    proxy: Option<&ProxyConfig>,
) -> Result<Release> {
    let repo = env::var("PDM_UPDATE_REPO")
        .ok()
        .filter(|s| valid_repo(s))
        .unwrap_or_else(|| REPO.to_owned());
    let source = Source::new(repo, env::var("PDM_UPDATE_API_BASE").ok())?;
    resolve(&source, current, mode, proxy).await
}

fn verified_file(path: &Path, expected: &str) -> Result<fs::File> {
    let mut options = fs::File::options();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.share_mode(1); // FILE_SHARE_READ, deny writes and replacement while verifying/extracting
    }
    let mut file = options.open(path).map_err(apply_error)?;
    let mut hash = Sha256::new();
    let size =
        std::io::copy(&mut (&mut file).take(MAX_ASSET + 1), &mut hash).map_err(apply_error)?;
    if size == 0 || size > MAX_ASSET || !hex::encode(hash.finalize()).eq_ignore_ascii_case(expected)
    {
        return Err(error("UPDATE_DIGEST_MISMATCH"));
    }
    file.rewind().map_err(apply_error)?;
    Ok(file)
}

pub async fn download_release(
    release: &Release,
    base: &Path,
    proxy: Option<&ProxyConfig>,
    mut progress: impl FnMut(u64, Option<u64>),
) -> Result<PathBuf> {
    let asset = release
        .asset
        .as_ref()
        .ok_or_else(|| error("UPDATE_NOT_AVAILABLE"))?;
    if parse_semver(&release.version).is_none()
        || !asset.name.starts_with("HaDM-")
        || asset.name.contains(['/', '\\', ':'])
    {
        return Err(download_error(()));
    }
    let dir = base.join(&release.version);
    tokio::fs::create_dir_all(&dir)
        .await
        .map_err(download_error)?;
    let target = dir.join(&asset.name);
    let part = dir.join(format!("{}.part", asset.name));
    let path = target.clone();
    let expected = asset.sha256.clone();
    if let Some(n) = tokio::task::spawn_blocking(move || {
        verified_file(&path, &expected)
            .ok()?
            .metadata()
            .ok()
            .map(|m| m.len())
    })
    .await
    .map_err(download_error)?
    {
        progress(n, Some(n));
        return Ok(target);
    }
    let result = async {
        let client = client(asset.local, proxy).map_err(download_error)?;
        let mut response = client
            .get(&asset.url)
            .timeout(Duration::from_secs(900))
            .send()
            .await
            .map_err(download_error)?;
        let total = asset.size.or(response.content_length());
        if !response.status().is_success()
            || total.is_some_and(|n| n > MAX_ASSET)
            || response.content_length().is_some_and(|n| n > MAX_ASSET)
        {
            return Err(download_error(()));
        }
        if tokio::fs::try_exists(&part).await.map_err(download_error)? {
            tokio::fs::remove_file(&part)
                .await
                .map_err(download_error)?;
        }
        let mut file = tokio::fs::File::create_new(&part)
            .await
            .map_err(download_error)?;
        let mut hash = Sha256::new();
        let mut done = 0;
        let mut last = Instant::now();
        progress(0, total);
        while let Some(chunk) = response.chunk().await.map_err(download_error)? {
            done += chunk.len() as u64;
            if done > MAX_ASSET {
                return Err(download_error(()));
            }
            file.write_all(&chunk).await.map_err(download_error)?;
            hash.update(&chunk);
            if last.elapsed() >= Duration::from_millis(120) {
                progress(done, total);
                last = Instant::now();
            }
        }
        file.flush().await.map_err(download_error)?;
        file.sync_all().await.map_err(download_error)?;
        drop(file);
        if !hex::encode(hash.finalize()).eq_ignore_ascii_case(&asset.sha256) {
            return Err(error("UPDATE_DIGEST_MISMATCH"));
        }
        if done == 0 || total.is_some_and(|n| n != done) {
            return Err(download_error(()));
        }
        tokio::fs::rename(&part, &target)
            .await
            .map_err(download_error)?;
        progress(done, Some(done));
        Ok(target)
    }
    .await;
    if result.is_err() {
        let _ = tokio::fs::remove_file(part).await;
    }
    result
}

const PORTABLE_FILES: &[&str] = &[
    "pdm-daemon.exe",
    "pdm-ui.exe",
    "pdm-transfer.exe",
    "pdm-cli.exe",
    "pdm-native-host.exe",
    "pdm-browser.crx",
    "Install-PDM.bat",
    "LICENSE",
    "README-使用说明.txt",
    "CHECKSUMS.txt",
];

// Accept a flat archive or the single bundle directory emitted by package-release.ps1.
// Do not unpack links, NTFS alternate streams, rooted paths or ambiguous Windows names.
fn unpack(file: fs::File, dir: &Path) -> Result<(PathBuf, String)> {
    let mut zip = zip::ZipArchive::new(file).map_err(apply_error)?;
    if zip.len() > 10000 {
        return Err(apply_error(()));
    }
    let mut entries = Vec::new();
    let mut root = None;
    let mut remaining = 1024 * 1024 * 1024u64;
    for i in 0..zip.len() {
        let f = zip.by_index(i).map_err(apply_error)?;
        let path = f.enclosed_name().ok_or_else(|| apply_error(()))?;
        let name = f.name().replace('\\', "/");
        let parts: Vec<_> = name.trim_end_matches('/').split('/').collect();
        if f.is_symlink()
            || path.is_absolute()
            || parts.iter().any(|p| {
                p.is_empty()
                    || p.ends_with([' ', '.'])
                    || p.contains([':', '*', '?', '"', '<', '>', '|'])
                    || p.chars().any(char::is_control)
                    || matches!(
                        p.split('.')
                            .next()
                            .unwrap_or("")
                            .to_ascii_uppercase()
                            .as_str(),
                        "NUL" | "CON" | "AUX" | "PRN" | "CONIN$" | "CONOUT$"
                    )
                    || (p.len() >= 4
                        && matches!(
                            p.get(..3).map(str::to_ascii_uppercase).as_deref(),
                            Some("COM" | "LPT")
                        )
                        && p.as_bytes()[3].is_ascii_digit())
            })
        {
            return Err(apply_error(()));
        }
        if f.is_dir() {
            continue;
        }
        remaining = remaining
            .checked_sub(f.size())
            .ok_or_else(|| apply_error(()))?;
        if parts.last() == Some(&"pdm-daemon.exe") {
            if parts.len() > 2 || root.is_some() {
                return Err(apply_error(()));
            }
            root = Some(name.trim_end_matches("pdm-daemon.exe").to_owned());
        }
        entries.push((i, name));
    }
    let root = root.ok_or_else(|| apply_error(()))?;
    let parent = dir.join("unpacked");
    fs::create_dir_all(&parent).map_err(apply_error)?;
    let out = parent.join(uuid::Uuid::new_v4().to_string());
    fs::create_dir(&out).map_err(apply_error)?;
    let result = (|| {
        let mut manifest = Vec::new();
        for (i, name) in entries {
            let relative = name.strip_prefix(&root).ok_or_else(|| apply_error(()))?;
            if !PORTABLE_FILES.contains(&relative) && !relative.starts_with("browser-extension/") {
                continue;
            }
            let path = out.join(relative);
            fs::create_dir_all(path.parent().unwrap()).map_err(apply_error)?;
            let mut dest = fs::File::create_new(&path).map_err(apply_error)?;
            let mut src = zip.by_index(i).map_err(apply_error)?;
            let mut hash = Sha256::new();
            let mut buf = [0; 32768];
            let mut written = 0;
            loop {
                let n = src.read(&mut buf).map_err(apply_error)?;
                if n == 0 {
                    break;
                }
                written += n as u64;
                if written > src.size() {
                    return Err(apply_error(()));
                }
                std::io::Write::write_all(&mut dest, &buf[..n]).map_err(apply_error)?;
                hash.update(&buf[..n]);
            }
            if written != src.size() || (written == 0 && relative.ends_with(".exe")) {
                return Err(apply_error(()));
            }
            manifest.push(serde_json::json!({"path":relative,"hash":hex::encode(hash.finalize())}));
        }
        if !out.join("pdm-ui.exe").is_file() || !out.join("pdm-daemon.exe").is_file() {
            return Err(apply_error(()));
        }
        let bytes = serde_json::to_vec(&manifest).map_err(apply_error)?;
        fs::write(out.join("manifest.json"), &bytes).map_err(apply_error)?;
        Ok(hex::encode(Sha256::digest(bytes)))
    })();
    if result.is_err() {
        let _ = fs::remove_dir_all(&out);
    }
    result.map(|hash| (out, hash))
}

pub struct PreparedUpdate {
    artifact: PathBuf,
    digest: String,
    portable: Option<(PathBuf, String)>,
}
pub fn prepare_update(path: PathBuf, asset: &Asset) -> Result<PreparedUpdate> {
    if path.file_name() != Some(std::ffi::OsStr::new(&asset.name)) {
        return Err(apply_error(()));
    }
    let file = verified_file(&path, &asset.sha256)?;
    let portable = if asset.mode == Mode::Portable {
        Some(unpack(file, path.parent().ok_or_else(|| apply_error(()))?)?)
    } else {
        None
    };
    Ok(PreparedUpdate {
        artifact: path,
        digest: asset.sha256.clone(),
        portable,
    })
}

#[cfg(windows)]
pub fn launch_staged_update(update: PreparedUpdate) -> Result<()> {
    use std::{
        os::windows::process::CommandExt,
        process::{Command, Stdio},
    };
    use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
    let _verified = verified_file(&update.artifact, &update.digest)?;
    let exe = env::current_exe().map_err(apply_error)?;
    let install = exe.parent().ok_or_else(|| apply_error(()))?;
    let base = update
        .artifact
        .parent()
        .and_then(Path::parent)
        .ok_or_else(|| apply_error(()))?;
    let (script, source, hash) = match update.portable {
        Some((dir, hash)) => ("apply-portable-update.ps1", dir, hash),
        None => ("apply-update.ps1", update.artifact.clone(), update.digest),
    };
    let script = base.join(script);
    let marker = base.join(format!("{}.ready", uuid::Uuid::new_v4()));
    let tmp = marker.with_extension("tmp");
    let helper = include_bytes!("apply-update.ps1");
    fs::write(&tmp, helper).map_err(apply_error)?;
    fs::rename(tmp, &script).map_err(apply_error)?;
    // Deny replacement until the child has loaded the exact embedded helper.
    let _script_lock = verified_file(&script, &hex::encode(Sha256::digest(helper)))?;
    let powershell = PathBuf::from(env::var_os("SystemRoot").ok_or_else(|| apply_error(()))?)
        .join(r"System32\WindowsPowerShell\v1.0\powershell.exe");
    let mut child = Command::new(powershell)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-WindowStyle",
            "Hidden",
            "-ExecutionPolicy",
            "Bypass",
            "-File",
        ])
        .arg(&script)
        .arg(std::process::id().to_string())
        .arg(install)
        .arg(source)
        .arg(hash)
        .arg(&marker)
        .current_dir(base)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        // DETACHED_PROCESS disables CREATE_NO_WINDOW and can make Windows
        // PowerShell 5.1 exit successfully without ever running the script.
        .creation_flags(CREATE_NO_WINDOW)
        .spawn()
        .map_err(apply_error)?;
    // Never shut down if policy prevented PowerShell from loading the helper.
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if child.try_wait().map_err(apply_error)?.is_some() {
            return Err(apply_error(()));
        }
        if marker.is_file() {
            let _ = fs::remove_file(marker);
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(40));
    }
    let _ = child.kill(); // Only the just-created, unacknowledged helper.
    let _ = child.wait();
    Err(apply_error(()))
}
#[cfg(not(windows))]
pub fn launch_staged_update(_: PreparedUpdate) -> Result<()> {
    Err(apply_error(()))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::{
        io::Write,
        net::TcpListener,
        sync::{
            Arc,
            atomic::{AtomicUsize, Ordering},
        },
    };

    fn temp() -> PathBuf {
        let dir = env::temp_dir().join(format!("hadm-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&dir).unwrap();
        dir
    }
    #[test]
    fn stable_versions_only() {
        assert!(is_newer("v1.1.2", "1.10.0"));
        assert!(!is_newer("1.1.2", "v1.1.2"));
        assert!(!is_newer("1.1.2", "1.1.1"));
        for bad in [
            "1",
            "1.1",
            "01.1.0",
            "v1.1.0-rc1",
            "2.0.0-alpha",
            "1.1.1+build",
            "1.0.1.2",
            "vv1.1.1",
            "1.+1.0",
            " 1.0.0",
        ] {
            assert_eq!(parse_semver(bad), None);
            assert!(!is_newer(bad, "2.0.0"));
        }
    }

    #[test]
    fn install_paths_and_sources_are_scoped() {
        let dir = temp();
        assert_eq!(
            mode_at(&dir.join("programs/HADM/bin"), Some(dir.clone())),
            Mode::Installer
        );
        assert_eq!(
            mode_at(&dir.join("programs/HaDM-test"), Some(dir.clone())),
            Mode::Portable
        );
        fs::write(dir.join("unins000.exe"), []).unwrap();
        assert_eq!(mode_at(&dir, None), Mode::Installer);
        fs::remove_dir_all(dir).unwrap();
        assert!(valid_repo(REPO));
        for bad in ["foo/..", "x/?", "/empty", "abc/a/b", "x#y/abc"] {
            assert!(!valid_repo(bad));
        }
        let src = Source::new(REPO.into(), None).unwrap();
        assert!(
            src.validate("https://github.com/l3onhardt/HaDM/releases/download/v2/a")
                .is_ok()
        );
        assert!(
            src.validate("https://github.com/l3onhardt/HaDM/releases/download/../../other")
                .is_err()
        );
        assert!(
            src.validate("https://github.com/other/HaDM/releases/download/v2/a")
                .is_err()
        );
        assert!(Source::new(REPO.into(), Some("http://example.com".into())).is_err());
    }

    // The mock origin has no listener. All requests must reach the loopback proxy.
    #[tokio::test]
    async fn http_proxy_and_installer_fallback() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut request = String::new();
            std::io::BufRead::read_line(&mut std::io::BufReader::new(&socket), &mut request)
                .unwrap();
            assert_eq!(
                request,
                format!("GET http://localhost:1/repos/{REPO}/releases/latest HTTP/1.1\r\n")
            );
            let body = json!({"tag_name":"v2.0.0","assets":[
                {"name":"HaDM-2.0.0-Setup-x64.exe","digest":format!("sha256:{}","a".repeat(64)),
                 "browser_download_url":"http://localhost:1/setup"}
            ]})
            .to_string();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        });
        let proxy = ProxyConfig {
            scheme: ProxyScheme::Http,
            host: "127.0.0.1".into(),
            port,
        };
        let source = Source::new(REPO.into(), Some("http://localhost:1".into())).unwrap();
        let r = resolve(&source, "1.1.2", Mode::Portable, Some(&proxy))
            .await
            .unwrap();
        assert_eq!(r.asset.unwrap().mode, Mode::Installer);
        server.join().unwrap();
    }

    #[tokio::test]
    async fn socks_proxy_uses_remote_dns() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = std::thread::spawn(move || {
            let (mut socket, _) = listener.accept().unwrap();
            let mut greeting = [0; 3];
            socket.read_exact(&mut greeting).unwrap();
            assert_eq!(greeting, [5, 1, 0]);
            socket.write_all(&[5, 0]).unwrap();
            let mut request = [0; 16];
            socket.read_exact(&mut request).unwrap();
            assert_eq!(&request[..5], &[5, 1, 0, 3, 9]);
            assert_eq!(&request[5..14], b"localhost");
            // Reject the connection. The client must not retry outside the proxy.
            socket.write_all(&[5, 2, 0, 1, 0, 0, 0, 0, 0, 0]).unwrap();
        });
        let proxy = ProxyConfig {
            scheme: ProxyScheme::Socks5,
            host: "127.0.0.1".into(),
            port,
        };
        let source = Source::new(REPO.into(), Some("http://localhost:1".into())).unwrap();
        let result = resolve(&source, "1.1.2", Mode::Installer, Some(&proxy)).await;
        assert_eq!(result.unwrap_err().code, "UPDATE_CHECK_FAILED");
        server.join().unwrap();
    }

    const BODY: &[u8] = b"verified artifact";
    fn mock(kind: &'static str, count: usize) -> (Source, Arc<AtomicUsize>) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        let src = Source::new(REPO.into(), Some(base.clone())).unwrap();
        let hits = Arc::new(AtomicUsize::new(0));
        let requests = hits.clone();
        std::thread::spawn(move || {
            let hash = hex::encode(Sha256::digest(BODY));
            let name = "HaDM-v1.2.0-win64.zip";
            let mut assets = vec![
                json!({"name":name,"size":BODY.len(),"browser_download_url":format!("{base}/zip"),
                "digest":if kind=="native"{format!("sha256:{hash}")}else{"sha256:xxx".into()}}),
            ];
            if kind == "sidecar" || kind == "oversize" {
                assets.push(json!({"name":format!("{name}.sha256"),"browser_download_url":format!("{base}/hash")}));
            }
            let metadata = json!({"tag_name":"v1.2.0","assets":assets}).to_string();
            for mut socket in listener.incoming().take(count).flatten() {
                let mut req = [0; 4096];
                let n = socket.read(&mut req).unwrap();
                let path = std::str::from_utf8(&req[..n])
                    .unwrap()
                    .split_whitespace()
                    .nth(1)
                    .unwrap();
                let body = match path {
                    "/repos/l3onhardt/HaDM/releases/latest" => metadata.as_bytes().to_vec(),
                    "/hash" if kind == "oversize" => vec![0; 65537],
                    "/hash" => format!("{}  {name}\r\n", hash.to_uppercase()).into_bytes(),
                    "/zip" => BODY.to_vec(),
                    _ => panic!("unexpected request {path}"),
                };
                requests.fetch_add(1, Ordering::SeqCst);
                write!(
                    socket,
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                )
                .unwrap();
                let _ = socket.write_all(&body);
            }
        });
        (src, hits)
    }
    #[tokio::test]
    async fn native_digest_stream_cache_and_tamper() {
        let (src, hits) = mock("native", 3);
        let mut r = resolve(&src, "1.1.2", Mode::Installer, None).await.unwrap();
        assert_eq!(r.asset.as_ref().unwrap().mode, Mode::Portable);
        let dir = temp();
        let mut ticks = Vec::new();
        let path = download_release(&r, &dir, None, |n, t| ticks.push((n, t)))
            .await
            .unwrap();
        assert_eq!(
            ticks.last(),
            Some(&(BODY.len() as u64, Some(BODY.len() as u64)))
        );
        assert_eq!(fs::read(&path).unwrap(), BODY);
        assert_eq!(
            download_release(&r, &dir, None, |_, _| {}).await.unwrap(),
            path
        );
        assert_eq!(hits.load(Ordering::SeqCst), 2);
        fs::write(&path, b"tampered").unwrap();
        assert_eq!(
            prepare_update(path.clone(), r.asset.as_ref().unwrap())
                .err()
                .unwrap()
                .code,
            "UPDATE_DIGEST_MISMATCH"
        );
        r.asset.as_mut().unwrap().sha256 = "0".repeat(64);
        assert_eq!(
            download_release(&r, &dir, None, |_, _| {})
                .await
                .unwrap_err()
                .code,
            "UPDATE_DIGEST_MISMATCH"
        );
        assert!(!path.with_extension("zip.part").exists());
        fs::remove_dir_all(dir).unwrap();
    }
    #[tokio::test]
    async fn sidecar_and_invalid_hashes() {
        let (src, _) = mock("sidecar", 2);
        let r = resolve(&src, "1.1.2", Mode::Portable, None).await.unwrap();
        assert_eq!(r.asset.unwrap().sha256, hex::encode(Sha256::digest(BODY)));
        for kind in ["missing", "oversize"] {
            let (src, _) = mock(kind, if kind == "missing" { 1 } else { 2 });
            assert_eq!(
                resolve(&src, "1.1.2", Mode::Portable, None)
                    .await
                    .unwrap_err()
                    .code,
                "UPDATE_DIGEST_MISSING"
            );
        }
        let (src, _) = mock("missing", 1);
        assert!(
            resolve(&src, "2.0.0", Mode::Installer, None)
                .await
                .unwrap()
                .asset
                .is_none()
        );
    }
    fn archive(dir: &Path, entries: &[&str]) -> fs::File {
        let path = dir.join("archive.zip");
        let mut z = zip::ZipWriter::new(fs::File::create(&path).unwrap());
        for name in entries {
            z.start_file(*name, zip::write::SimpleFileOptions::default())
                .unwrap();
            z.write_all(BODY).unwrap();
        }
        z.finish().unwrap();
        fs::File::open(path).unwrap()
    }
    #[test]
    fn portable_staging_rejects_escape_and_missing_ui() {
        let dir = temp();
        for bad in [
            "../escape",
            r"..\escape",
            "browser-extension/../../escape",
            "pdm-ui.exe:stream",
            "browser-extension/CON.txt",
        ] {
            assert!(unpack(archive(&dir, &["pdm-daemon.exe", "pdm-ui.exe", bad]), &dir).is_err());
        }
        assert!(unpack(archive(&dir, &["pdm-daemon.exe"]), &dir).is_err());
        let (stage, _) = unpack(
            archive(
                &dir,
                &[
                    "HaDM-v2-win64/pdm-daemon.exe",
                    "HaDM-v2-win64/pdm-ui.exe",
                    "HaDM-v2-win64/browser-extension/manifest.json",
                ],
            ),
            &dir,
        )
        .unwrap();
        assert_eq!(fs::read(stage.join("pdm-ui.exe")).unwrap(), BODY);
        assert!(stage.join("browser-extension/manifest.json").is_file());
        assert!(!dir.join("escape").exists());
        fs::remove_dir_all(dir).unwrap();
    }
}
