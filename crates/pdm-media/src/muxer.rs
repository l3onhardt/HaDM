//! Sandboxed lossless `ffmpeg -c copy` remuxer bounded by a Win32 Job Object.
//!
//! Never invokes a shell (`cmd.exe`), restricts FFmpeg to local files via
//! `-protocol_whitelist file`, drains stdout/stderr concurrently to avoid pipe
//! deadlocks, enforces timeout & graceful cancellation, and verifies non-empty
//! output before atomically moving it to the target path.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use pdm_core::{Fault, Host, Intent};
use tokio::io::AsyncReadExt;
use tokio::process::Command;

use crate::fmp4_mux::{is_fmp4_file, mux_fmp4_files};
use crate::model::{ContainerFormat, SegmentContainer, TrackRole};

/// Default timeout for a single lossless remux invocation (10 minutes).
pub const DEFAULT_MUX_TIMEOUT: Duration = Duration::from_secs(600);

/// Which lossless remux backend executed for a media download.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MuxBackend {
    /// Tier 1: Zero-dependency pure-Rust ISO-BMFF fMP4/CMAF fast-path remuxer.
    RustFmp4,
    /// Tier 2: Sandboxed Win32 Job-Object `ffmpeg -c copy` universal fallback.
    FfmpegCopy,
    /// Single-track `ContainerFormat::Original` direct copy.
    DirectCopy,
}

impl MuxBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RustFmp4 => "rust_fmp4",
            Self::FfmpegCopy => "ffmpeg_copy",
            Self::DirectCopy => "direct_copy",
        }
    }
}

/// Single local track input fed to the lossless remuxer.
#[derive(Clone, Debug)]
pub struct MuxInput {
    pub path: PathBuf,
    pub role: TrackRole,
    pub container: SegmentContainer,
    pub codec: Option<String>,
    pub language: Option<String>,
}

/// Configuration for a lossless remux job.
#[derive(Clone, Debug)]
pub struct MuxRequest {
    pub inputs: Vec<MuxInput>,
    pub output_path: PathBuf,
    pub container: ContainerFormat,
    pub faststart: bool,
    pub ffmpeg_override: Option<PathBuf>,
    pub timeout: Duration,
}

/// Successful remux outcome.
#[derive(Clone, Debug)]
pub struct MuxResult {
    pub output_path: PathBuf,
    pub output_bytes: u64,
    pub backend: MuxBackend,
    pub ffmpeg_path: Option<PathBuf>,
}

/// Locates `ffmpeg` executable from an optional configured override or host `PATH`.
///
/// When `override_path` is `Some`, it is honored strictly without falling back to `PATH`.
/// Never spawns a shell or searches relative working directories.
pub fn locate_ffmpeg(override_path: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = override_path {
        return p.is_file().then(|| p.to_path_buf());
    }

    let binary_name = if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    };

    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        if dir.as_os_str().is_empty() {
            continue;
        }
        let candidate = dir.join(binary_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    None
}

/// Returns `true` when all inputs are fMP4/CMAF tracks targeting an `.mp4`/`.m4a` container
/// eligible for the Tier-1 pure-Rust zero-`ffmpeg` remuxer.
pub fn can_use_rust_fmp4_fast_path(req: &MuxRequest) -> bool {
    if !matches!(req.container, ContainerFormat::Mp4 | ContainerFormat::M4a) {
        return false;
    }
    if req.inputs.is_empty() {
        return false;
    }
    req.inputs.iter().all(|inp| {
        inp.role != TrackRole::Subtitle
            && inp.container != SegmentContainer::MpegTs
            && inp.container != SegmentContainer::Webm
            && inp.container != SegmentContainer::WebVtt
            && (inp.container == SegmentContainer::Fmp4 || is_fmp4_file(&inp.path))
            && is_fmp4_file(&inp.path)
    })
}

/// Builds the exact argument vector passed directly to `ffmpeg` (no shell interpolation).
pub fn build_ffmpeg_args(req: &MuxRequest, temp_output: &Path) -> Result<Vec<OsString>, Fault> {
    build_ffmpeg_args_inner(req, temp_output, true)
}

fn build_ffmpeg_args_inner(
    req: &MuxRequest,
    temp_output: &Path,
    allow_adtstoasc: bool,
) -> Result<Vec<OsString>, Fault> {
    if req.inputs.is_empty() {
        return Err(Fault::new(
            "MUX_FAILED",
            "Cannot mux with zero input tracks",
            false,
        ));
    }

    // Validate all inputs are local paths (never URLs or option-like strings)
    for input in &req.inputs {
        let s = input.path.to_string_lossy();
        if s.starts_with("http://") || s.starts_with("https://") || s.starts_with("pipe:") {
            return Err(Fault::new(
                "MUX_FAILED",
                "FFmpeg remuxer only accepts local staging file inputs",
                false,
            ));
        }
    }

    let mut args: Vec<OsString> = vec![
        OsString::from("-nostdin"),
        OsString::from("-hide_banner"),
        OsString::from("-loglevel"),
        OsString::from("error"),
        OsString::from("-y"),
        OsString::from("-protocol_whitelist"),
        OsString::from("file"),
    ];

    for input in &req.inputs {
        args.push(OsString::from("-i"));
        args.push(input.path.as_os_str().to_os_string());
    }

    // Explicitly map media streams from every input file (skipping unknown/timed_id3 data
    // streams on MPEG-TS Muxed inputs so MP4 muxing never fails with unsupported codec tag!)
    for (idx, input) in req.inputs.iter().enumerate() {
        match input.role {
            TrackRole::Video => {
                args.push(OsString::from("-map"));
                args.push(OsString::from(format!("{idx}:v:0")));
            }
            TrackRole::Audio => {
                args.push(OsString::from("-map"));
                args.push(OsString::from(format!("{idx}:a:0")));
            }
            TrackRole::Subtitle => {
                args.push(OsString::from("-map"));
                args.push(OsString::from(format!("{idx}:s:0")));
            }
            TrackRole::Muxed => {
                args.push(OsString::from("-map"));
                args.push(OsString::from(format!("{idx}:v?")));
                args.push(OsString::from("-map"));
                args.push(OsString::from(format!("{idx}:a?")));
                if req.container == ContainerFormat::Mkv {
                    args.push(OsString::from("-map"));
                    args.push(OsString::from(format!("{idx}:s?")));
                }
            }
        }
    }

    // Strictly lossless stream copy
    args.push(OsString::from("-c"));
    args.push(OsString::from("copy"));

    // Apply AAC ADTS->ASC bitstream filter when muxing MPEG-TS AAC into MP4/M4A
    let target_is_mp4 = matches!(req.container, ContainerFormat::Mp4 | ContainerFormat::M4a);
    if target_is_mp4 {
        let needs_adtstoasc = allow_adtstoasc
            && req.inputs.iter().any(|inp| {
                inp.container == SegmentContainer::MpegTs
                    && matches!(inp.role, TrackRole::Audio | TrackRole::Muxed)
                    && inp.codec.as_deref().is_none_or(|c| {
                        let l = c.to_ascii_lowercase();
                        l.contains("mp4a") || l.contains("aac")
                    })
            });
        if needs_adtstoasc {
            args.push(OsString::from("-bsf:a"));
            args.push(OsString::from("aac_adtstoasc"));
        }
        if req.faststart {
            args.push(OsString::from("-movflags"));
            args.push(OsString::from("+faststart"));
        }
    }

    // Preserve audio/subtitle language metadata tags when available
    let mut audio_out_idx = 0usize;
    let mut sub_out_idx = 0usize;
    for input in &req.inputs {
        if let Some(ref lang) = input.language
            && is_safe_lang_tag(lang)
        {
            match input.role {
                TrackRole::Audio => {
                    args.push(OsString::from(format!("-metadata:s:a:{audio_out_idx}")));
                    args.push(OsString::from(format!("language={lang}")));
                    audio_out_idx += 1;
                }
                TrackRole::Subtitle => {
                    args.push(OsString::from(format!("-metadata:s:s:{sub_out_idx}")));
                    args.push(OsString::from(format!("language={lang}")));
                    sub_out_idx += 1;
                }
                _ => {}
            }
        } else if input.role == TrackRole::Audio {
            audio_out_idx += 1;
        } else if input.role == TrackRole::Subtitle {
            sub_out_idx += 1;
        }
    }

    // Explicit output muxer format so temp filename suffix never confuses FFmpeg
    let muxer_fmt = match req.container {
        ContainerFormat::Mp4 | ContainerFormat::M4a => Some("mp4"),
        ContainerFormat::Mkv => Some("matroska"),
        ContainerFormat::Webm => Some("webm"),
        ContainerFormat::Original => None,
    };
    if let Some(fmt) = muxer_fmt {
        args.push(OsString::from("-f"));
        args.push(OsString::from(fmt));
    }

    args.push(temp_output.as_os_str().to_os_string());
    Ok(args)
}

fn is_safe_lang_tag(lang: &str) -> bool {
    !lang.is_empty()
        && lang.len() <= 16
        && lang
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Runs two-tier lossless remuxing:
/// - **Tier 1 (Fast Path):** Pure-Rust ISO-BMFF fMP4/CMAF remuxer (zero `ffmpeg` spawn) when
///   all inputs are fMP4 tracks targeting `.mp4`/`.m4a`.
/// - **Tier 2 (Universal Fallback):** Sandboxed `ffmpeg -c copy` bounded by a Win32 Job Object
///   for MPEG-TS, MKV, WebM, subtitles, or malformed/non-fragmented MP4 inputs.
pub async fn run_lossless_mux(
    req: &MuxRequest,
    host: Option<Arc<dyn Host>>,
) -> Result<MuxResult, Fault> {
    if req.inputs.is_empty() {
        return Err(Fault::new(
            "MUX_FAILED",
            "Cannot mux with zero input tracks",
            false,
        ));
    }

    if let Some(parent) = req.output_path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await.map_err(|e| {
            Fault::storage_error(
                format!("Failed to create mux output directory: {e}"),
                false,
            )
        })?;
    }

    let temp_output = build_temp_output_path(&req.output_path, req.container);
    let _ = tokio::fs::remove_file(&temp_output).await;

    // Tier 1: Pure-Rust lossless fMP4/CMAF fast path (zero subprocess spawn)
    if can_use_rust_fmp4_fast_path(req) {
        let input_paths: Vec<PathBuf> = req.inputs.iter().map(|i| i.path.clone()).collect();
        let tmp_clone = temp_output.clone();
        let rust_mux_res =
            tokio::task::spawn_blocking(move || mux_fmp4_files(&input_paths, &tmp_clone))
                .await
                .map_err(|e| Fault::new("MUX_FAILED", format!("Rust fMP4 muxer panicked: {e}"), false))?;

        match rust_mux_res {
            Ok(output_bytes) if output_bytes > 0 => {
                atomic_replace_file(&temp_output, &req.output_path).await?;
                tracing::info!(
                    backend = MuxBackend::RustFmp4.as_str(),
                    tracks = req.inputs.len(),
                    output_bytes,
                    "Completed lossless remux via pure-Rust fMP4 fast path"
                );
                return Ok(MuxResult {
                    output_path: req.output_path.clone(),
                    output_bytes,
                    backend: MuxBackend::RustFmp4,
                    ffmpeg_path: None,
                });
            }
            Ok(_) => {
                let _ = tokio::fs::remove_file(&temp_output).await;
                tracing::warn!(
                    "Pure-Rust fMP4 fast path produced 0 bytes; falling back to sandboxed ffmpeg -c copy"
                );
            }
            Err(err) => {
                let _ = tokio::fs::remove_file(&temp_output).await;
                tracing::warn!(
                    reason = %err.message,
                    "Pure-Rust fMP4 fast path declined; falling back to sandboxed ffmpeg -c copy"
                );
            }
        }
    }

    // Tier 2: Sandboxed Win32 Job-Object `ffmpeg -c copy` fallback
    let ffmpeg_path = locate_ffmpeg(req.ffmpeg_override.as_deref()).ok_or_else(|| {
        Fault::new(
            "MUXER_UNAVAILABLE",
            "FFmpeg executable not found on host PATH or configured path",
            false,
        )
    })?;

    if req.ffmpeg_override.is_some() {
        let mut check = Command::new(&ffmpeg_path);
        check
            .arg("-version")
            .stdin(Stdio::null())
            .kill_on_drop(true);
        #[cfg(windows)]
        check.creation_flags(windows_sys::Win32::System::Threading::CREATE_NO_WINDOW);
        let version = tokio::time::timeout(Duration::from_secs(5), check.output()).await;
        if !matches!(version, Ok(Ok(output)) if output.status.success() && output.stdout.starts_with(b"ffmpeg version"))
        {
            return Err(Fault::new(
                "MUXER_UNAVAILABLE",
                "Configured FFmpeg failed its version check",
                false,
            ));
        }
    }
    let args_primary = build_ffmpeg_args_inner(req, &temp_output, true)?;
    let used_adtstoasc = args_primary
        .iter()
        .any(|a| a.to_string_lossy() == "aac_adtstoasc");

    let run_res = invoke_sandboxed_ffmpeg(&ffmpeg_path, &args_primary, req.timeout, host.as_deref()).await;
    let final_res = match run_res {
        Ok(()) => Ok(()),
        Err(first_err) if used_adtstoasc && first_err.code == "MUX_FAILED" => {
            tracing::warn!(
                reason = %first_err.message,
                "FFmpeg remux with -bsf:a aac_adtstoasc failed; retrying without AAC bitstream filter"
            );
            let _ = tokio::fs::remove_file(&temp_output).await;
            let args_retry = build_ffmpeg_args_inner(req, &temp_output, false)?;
            invoke_sandboxed_ffmpeg(&ffmpeg_path, &args_retry, req.timeout, host.as_deref()).await
        }
        Err(err) => Err(err),
    };

    if let Err(fault) = final_res {
        let _ = tokio::fs::remove_file(&temp_output).await;
        return Err(fault);
    }

    // Verify temp output exists and is non-empty before atomic move
    let meta = tokio::fs::metadata(&temp_output).await.map_err(|e| {
        Fault::new(
            "MUX_FAILED",
            format!("FFmpeg produced no output file: {e}"),
            false,
        )
    })?;
    let output_bytes = meta.len();
    if output_bytes == 0 {
        let _ = tokio::fs::remove_file(&temp_output).await;
        return Err(Fault::new(
            "MUX_FAILED",
            "FFmpeg produced an empty 0-byte output file",
            false,
        ));
    }

    atomic_replace_file(&temp_output, &req.output_path).await?;
    tracing::info!(
        backend = MuxBackend::FfmpegCopy.as_str(),
        tracks = req.inputs.len(),
        output_bytes,
        "Completed lossless remux via sandboxed ffmpeg -c copy"
    );

    Ok(MuxResult {
        output_path: req.output_path.clone(),
        output_bytes,
        backend: MuxBackend::FfmpegCopy,
        ffmpeg_path: Some(ffmpeg_path),
    })
}

async fn invoke_sandboxed_ffmpeg(
    ffmpeg_path: &Path,
    args: &[OsString],
    timeout: Duration,
    host: Option<&dyn Host>,
) -> Result<(), Fault> {
    let mut cmd = Command::new(ffmpeg_path);
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    #[cfg(windows)]
    {
        use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }

    let mut child = cmd.spawn().map_err(|e| {
        Fault::new(
            "MUX_FAILED",
            format!("Failed to spawn FFmpeg process: {e}"),
            false,
        )
    })?;

    // Bind child process to a Windows Job Object with JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE
    #[cfg(windows)]
    let job_guard = {
        let job = WinJobObject::create()?;
        if let Some(raw_handle) = child.raw_handle()
            && let Err(err) = job.assign_process(raw_handle)
        {
            // If process already exited before assignment, allow normal status collection
            if child.try_wait().ok().flatten().is_none() {
                let _ = child.kill().await;
                return Err(err);
            }
        }
        job
    };

    // Drain stdout & stderr concurrently so OS pipe buffers never block FFmpeg
    let mut stdout_pipe = child.stdout.take();
    let mut stderr_pipe = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut out) = stdout_pipe {
            let _ = out.read_to_end(&mut buf).await;
        }
        buf
    });
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(ref mut err) = stderr_pipe {
            let _ = err.read_to_end(&mut buf).await;
        }
        buf
    });

    let wait_outcome = wait_child_with_timeout_and_cancel(
        &mut child,
        timeout,
        host,
        #[cfg(windows)]
        &job_guard,
    )
    .await;

    let stderr_bytes = stderr_task.await.unwrap_or_default();
    let _stdout_bytes = stdout_task.await.unwrap_or_default();

    let exit_status = wait_outcome?;

    #[cfg(windows)]
    drop(job_guard);

    if !exit_status.success() {
        let stderr_text = String::from_utf8_lossy(&stderr_bytes);
        let snippet: String = stderr_text.trim().chars().take(400).collect();
        return Err(Fault::new(
            "MUX_FAILED",
            format!(
                "FFmpeg remux exited with {}: {}",
                exit_status
                    .code()
                    .map_or_else(|| "signal".to_string(), |c| c.to_string()),
                if snippet.is_empty() {
                    "unknown mux error"
                } else {
                    snippet.as_str()
                }
            ),
            false,
        ));
    }

    Ok(())
}

async fn wait_child_with_timeout_and_cancel(
    child: &mut tokio::process::Child,
    timeout: Duration,
    host: Option<&dyn Host>,
    #[cfg(windows)] job: &WinJobObject,
) -> Result<std::process::ExitStatus, Fault> {
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    let mut cancel_poll = tokio::time::interval(Duration::from_millis(100));
    cancel_poll.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);

    loop {
        tokio::select! {
            res = child.wait() => {
                return res.map_err(|e| Fault::new("MUX_FAILED", format!("Failed waiting for FFmpeg: {e}"), false));
            }
            _ = &mut deadline => {
                #[cfg(windows)]
                job.terminate(1);
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(Fault::new(
                    "MUX_FAILED",
                    format!("FFmpeg remux timed out after {}s", timeout.as_secs()),
                    true,
                ));
            }
            _ = cancel_poll.tick(), if host.is_some() => {
                if let Some(h) = host
                    && h.current().intent == Intent::Cancel
                {
                    #[cfg(windows)]
                    job.terminate(1);
                    let _ = child.kill().await;
                    let _ = child.wait().await;
                    return Err(Fault::new("CANCELED", "FFmpeg remux canceled by user", false));
                }
            }
        }
    }
}

fn build_temp_output_path(final_path: &Path, container: ContainerFormat) -> PathBuf {
    let ext = container.extension();
    let stem = final_path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| "output".to_string());
    let temp_name = format!(".{stem}.mux.tmp.{ext}");
    final_path.with_file_name(temp_name)
}

async fn atomic_replace_file(src: &Path, dst: &Path) -> Result<(), Fault> {
    let src_owned = src.to_path_buf();
    let dst_owned = dst.to_path_buf();

    tokio::task::spawn_blocking(move || -> Result<(), Fault> {
        #[cfg(windows)]
        {
            use std::os::windows::ffi::OsStrExt;
            use windows_sys::Win32::Storage::FileSystem::{
                MOVEFILE_REPLACE_EXISTING, MOVEFILE_WRITE_THROUGH, MoveFileExW,
            };

            let src_wide: Vec<u16> = src_owned
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            let dst_wide: Vec<u16> = dst_owned
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();

            // SAFETY: Both pointers are valid null-terminated UTF-16 buffers for the call duration.
            let ok = unsafe {
                MoveFileExW(
                    src_wide.as_ptr(),
                    dst_wide.as_ptr(),
                    MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
                )
            };
            if ok == 0 {
                let err = std::io::Error::last_os_error();
                return Err(Fault::storage_error(
                    format!("Failed to atomically move muxed output into place: {err}"),
                    false,
                ));
            }
            Ok(())
        }

        #[cfg(not(windows))]
        {
            std::fs::rename(&src_owned, &dst_owned).map_err(|e| {
                Fault::storage_error(
                    format!("Failed to atomically rename muxed output: {e}"),
                    false,
                )
            })
        }
    })
    .await
    .map_err(|e| Fault::storage_error(format!("Atomic move task panicked: {e}"), false))?
}

/// RAII wrapper around a Windows Job Object configured with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`.
///
/// Guarantees that when the guard is dropped (on completion, timeout, cancel, or panic),
/// the OS immediately terminates all processes bound to the job.
#[cfg(windows)]
struct WinJobObject {
    handle: windows_sys::Win32::Foundation::HANDLE,
}

#[cfg(windows)]
// SAFETY: A Win32 Job Object HANDLE is an opaque kernel object handle safe to pass across threads.
unsafe impl Send for WinJobObject {}
#[cfg(windows)]
unsafe impl Sync for WinJobObject {}

#[cfg(windows)]
impl WinJobObject {
    fn create() -> Result<Self, Fault> {
        use std::ptr::{null, null_mut};
        use windows_sys::Win32::Foundation::CloseHandle;
        use windows_sys::Win32::System::JobObjects::{
            CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE,
            JOBOBJECT_EXTENDED_LIMIT_INFORMATION, JobObjectExtendedLimitInformation,
            SetInformationJobObject,
        };

        // SAFETY: Creating an anonymous Job Object with default security attributes.
        let handle = unsafe { CreateJobObjectW(null(), null()) };
        if handle.is_null() {
            let err = std::io::Error::last_os_error();
            return Err(Fault::new(
                "MUX_FAILED",
                format!("CreateJobObjectW failed: {err}"),
                false,
            ));
        }

        // SAFETY: Zero-initialized POD Win32 struct with exact size passed to SetInformationJobObject.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;

        let ok = unsafe {
            SetInformationJobObject(
                handle,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast(),
                std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32,
            )
        };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            unsafe { CloseHandle(handle) };
            return Err(Fault::new(
                "MUX_FAILED",
                format!("SetInformationJobObject(KILL_ON_JOB_CLOSE) failed: {err}"),
                false,
            ));
        }
        let _ = null_mut::<std::ffi::c_void>();
        Ok(Self { handle })
    }

    fn assign_process(&self, process_handle: *mut std::ffi::c_void) -> Result<(), Fault> {
        use windows_sys::Win32::System::JobObjects::AssignProcessToJobObject;

        // SAFETY: Both handles are valid kernel handles owned by this process.
        let ok = unsafe { AssignProcessToJobObject(self.handle, process_handle) };
        if ok == 0 {
            let err = std::io::Error::last_os_error();
            return Err(Fault::new(
                "MUX_FAILED",
                format!("AssignProcessToJobObject failed: {err}"),
                false,
            ));
        }
        Ok(())
    }

    fn terminate(&self, exit_code: u32) {
        use windows_sys::Win32::System::JobObjects::TerminateJobObject;
        // SAFETY: `self.handle` is a valid Job Object handle until `Drop`.
        unsafe {
            let _ = TerminateJobObject(self.handle, exit_code);
        }
    }
}

#[cfg(windows)]
impl Drop for WinJobObject {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::CloseHandle;
        if !self.handle.is_null() {
            // SAFETY: Closes owned Job Object handle, triggering KILL_ON_JOB_CLOSE.
            unsafe {
                CloseHandle(self.handle);
            }
            self.handle = std::ptr::null_mut();
        }
    }
}
