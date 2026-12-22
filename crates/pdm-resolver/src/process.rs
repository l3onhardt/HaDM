use crate::{Result, error};
use std::{
    io::{self, Seek, Write},
    path::PathBuf,
    process::Stdio,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncReadExt, BufReader},
    process::Command,
};
use tokio_util::sync::CancellationToken;

pub struct CookieFile {
    path: PathBuf,
    file: Option<std::fs::File>,
}
impl CookieFile {
    pub fn new(url: &str, cookie: &str) -> io::Result<Self> {
        let url = url::Url::parse(url).map_err(io::Error::other)?;
        let host = url
            .domain()
            .filter(|_| url.scheme() == "https")
            .ok_or_else(|| io::Error::other("invalid cookie site"))?;
        let parent = ["youtube.com", "bilibili.com"]
            .into_iter()
            .find(|domain| host == *domain || host.ends_with(&format!(".{domain}")));
        let scope = parent
            .map(|d| format!(".{d}\tTRUE"))
            .unwrap_or_else(|| format!("{host}\tFALSE"));
        let path = std::env::temp_dir().join(format!("pdm-{}.txt", uuid::Uuid::new_v4()));
        #[cfg(windows)]
        let file = {
            use pdm_ipc::win_security::*;
            use std::os::windows::io::FromRawHandle;
            use windows_sys::Win32::{
                Foundation::{GENERIC_WRITE, INVALID_HANDLE_VALUE},
                Storage::FileSystem::*,
            };
            let wide = wide_str(path.as_os_str())?;
            with_security_attributes(&file_sddl(&current_user_sid()?), |sa| unsafe {
                let h = CreateFileW(
                    wide.as_ptr(),
                    GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE,
                    sa,
                    CREATE_NEW,
                    FILE_ATTRIBUTE_TEMPORARY,
                    std::ptr::null_mut(),
                );
                if h == INVALID_HANDLE_VALUE {
                    return Err(io::Error::last_os_error());
                }
                Ok(std::fs::File::from_raw_handle(h))
            })?
        };
        #[cfg(unix)]
        let file = {
            use std::os::unix::fs::OpenOptionsExt;
            std::fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&path)?
        };
        let mut guard = Self {
            path,
            file: Some(file),
        };
        let f = guard.file.as_mut().unwrap();
        writeln!(f, "# Netscape HTTP Cookie File")?;
        for pair in cookie.split(';') {
            let Some((name, value)) = pair.trim().split_once('=') else {
                continue;
            };
            if name.is_empty() || pair.chars().any(char::is_control) {
                return Err(io::Error::other("invalid cookie"));
            }
            writeln!(f, "{scope}\t/\tTRUE\t0\t{name}\t{value}")?;
        }
        f.flush()?;
        Ok(guard)
    }
    pub fn for_page(url: &str, cookie: Option<&str>) -> io::Result<Option<Self>> {
        cookie
            .filter(|_| {
                url::Url::parse(url).is_ok_and(|u| u.scheme() == "https" && u.domain().is_some())
            })
            .map(|s| Self::new(url, s))
            .transpose()
    }
    pub fn apply(&self, cmd: &mut Command) {
        cmd.arg("--cookies").arg(&self.path);
    }
}
impl Drop for CookieFile {
    fn drop(&mut self) {
        if let Some(mut file) = self.file.take() {
            if let Ok(size) = file.metadata().map(|m| m.len()) {
                let _ = file.rewind();
                let _ = io::copy(&mut std::io::Read::take(io::repeat(0), size), &mut file);
                let _ = file.sync_all();
            }
        }
        let _ = std::fs::remove_file(&self.path);
    }
}

pub struct Output {
    pub ok: bool,
    pub stdout: Vec<u8>,
    pub stderr: String,
}
/// Drains both pipes concurrently. Dropping this future also drops the kill-on-close job.
pub async fn run(
    cmd: &mut Command,
    cancel: &CancellationToken,
    timeout: Duration,
    mut progress: Option<&mut (dyn FnMut(&str) + Send)>,
) -> Result<Output> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(windows)]
    cmd.creation_flags(0x08000000);
    let mut child = cmd.spawn().map_err(|_| error("RESOLVER_MISSING"))?;
    #[cfg(windows)]
    let _job = {
        let job = pdm_ipc::win_job::KillOnCloseJob::new().map_err(crate::failed)?;
        job.assign_process(child.raw_handle().ok_or_else(|| error("RESOLVE_FAILED"))?)
            .map_err(|e| {
                let mut err = crate::failed(());
                err.details.reason = Some(format!(
                    "job_assignment_{}",
                    e.raw_os_error().unwrap_or_default()
                ));
                err
            })?;
        job
    };
    let mut stdout = BufReader::new(child.stdout.take().unwrap());
    let mut stderr = child.stderr.take().unwrap();
    let read_out = async {
        let mut buf = Vec::new();
        if let Some(callback) = progress.as_mut() {
            loop {
                buf.clear();
                let n = (&mut stdout)
                    .take(65537)
                    .read_until(b'\n', &mut buf)
                    .await?;
                if n == 0 {
                    break;
                }
                if n > 65536 {
                    return Err(io::Error::other("oversized progress line"));
                }
                callback(String::from_utf8_lossy(&buf).trim());
            }
        } else {
            const MAX: u64 = 32 * 1024 * 1024;
            if stdout.take(MAX + 1).read_to_end(&mut buf).await? as u64 > MAX {
                return Err(io::Error::other("oversized JSON"));
            }
        }
        Ok(buf)
    };
    let read_err = async {
        let mut buf = vec![0; 8192];
        let mut tail = Vec::new();
        loop {
            let n = stderr.read(&mut buf).await?;
            if n == 0 {
                break;
            }
            tail.extend_from_slice(&buf[..n]);
            tail.drain(..tail.len().saturating_sub(65536));
        }
        Ok(String::from_utf8_lossy(&tail).into_owned())
    };
    tokio::select! {
        biased;
        _=cancel.cancelled()=>Err(error("CANCELED")),
        _=tokio::time::sleep(timeout)=>Err(error("RESOLVE_TIMEOUT")),
        out=async {tokio::try_join!(child.wait(),read_out,read_err)}=>{
            let (status,stdout,stderr)=out.map_err(crate::failed)?;
            Ok(Output{ok:status.success(),stdout,stderr})
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn cookie_is_host_bound_and_deleted_on_drop() {
        let scoped = CookieFile::for_page("https://www.bilibili.com/video/test", Some("sid=x"))
            .unwrap()
            .unwrap();
        assert!(
            std::fs::read_to_string(&scoped.path)
                .unwrap()
                .contains(".bilibili.com\tTRUE\t/\tTRUE\t0\tsid\tx")
        );
        assert!(
            CookieFile::for_page("http://example.org", Some("sid=x"))
                .unwrap()
                .is_none()
        );
        let file = CookieFile::new("https://www.example.org/watch", "sid=test; x=1").unwrap();
        let path = file.path.clone();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains("www.example.org\tFALSE\t/\tTRUE\t0\tsid\ttest"));
        let mut cmd = Command::new("yt-dlp");
        file.apply(&mut cmd);
        assert!(!format!("{:?}", cmd.as_std()).contains("sid=test"));
        drop(file);
        assert!(!path.exists());
        assert!(CookieFile::new("https://example.org", "x=a\nother").is_err());
    }
    #[tokio::test]
    async fn cancellation_interrupts_running_child() {
        let mut cmd = Command::new(std::env::current_exe().unwrap());
        cmd.args([
            "--exact",
            "process::tests::cancellation_interrupts_running_child",
        ]);
        if std::env::var_os("PDM_TEST_SLEEP").is_some() {
            std::thread::sleep(Duration::from_secs(5));
            return;
        }
        cmd.env("PDM_TEST_SLEEP", "1");
        let token = CancellationToken::new();
        let child = token.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(100)).await;
            child.cancel();
        });
        let result = run(&mut cmd, &token, Duration::from_secs(2), None).await;
        assert_eq!(result.err().unwrap().code, "CANCELED");
    }
}
