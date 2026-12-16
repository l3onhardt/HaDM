use std::time::Duration;

use pdm_transfer::{DEFAULT_IDLE_EXIT, build_default_registry, run_ctl_session};
use tracing_subscriber::EnvFilter;

#[tokio::main(flavor = "multi_thread", worker_threads = 2)]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::from_default_env())
        .with_writer(std::io::stderr)
        .init();

    let mut ctl_pipe: Option<String> = None;
    let mut ctl_token: Option<String> = None;
    let mut idle_secs: u64 = std::env::var("PDM_TRANSFER_IDLE_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(DEFAULT_IDLE_EXIT.as_secs());

    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--ctl-pipe" => ctl_pipe = args.next(),
            "--ctl-token" => ctl_token = args.next(),
            "--idle-secs" => {
                if let Some(v) = args.next()
                    && let Ok(parsed) = v.parse::<u64>()
                {
                    idle_secs = parsed;
                }
            }
            _ => {}
        }
    }

    #[cfg(windows)]
    if let (Some(pipe_name), Some(token)) = (ctl_pipe, ctl_token) {
        use std::os::windows::io::IntoRawHandle;
        use tokio::net::windows::named_pipe::NamedPipeClient;

        let file = pdm_ipc::win_security::open_pipe_file(&pipe_name, true, 3000)?;
        let client = unsafe { NamedPipeClient::from_raw_handle(file.into_raw_handle()) }?;
        tracing::info!(pipe = %pipe_name, idle_secs, "pdm-transfer connected to daemon control pipe");
        run_ctl_session(client, token, Duration::from_secs(idle_secs)).await?;
        tracing::info!("pdm-transfer session ended cleanly");
        return Ok(());
    }

    let registry = build_default_registry();
    tracing::info!(
        engines = ?registry.ids(),
        idle_secs,
        "pdm-transfer standalone mode; exiting after idle timeout"
    );
    tokio::select! {
        _ = tokio::signal::ctrl_c() => {}
        _ = tokio::time::sleep(Duration::from_secs(idle_secs)) => {}
    }
    Ok(())
}
