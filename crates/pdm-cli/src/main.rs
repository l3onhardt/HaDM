use anyhow::{Context, Result};
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD as BASE64_STD;
use clap::{Parser, Subcommand};
use pdm_ipc::client::IpcClient;
use pdm_ipc::{
    BatchRequest, BrowserIntegrationStatus, CreateTaskRequest, EmptyObject, ProbeMode,
    ProbeRequest, WireSource,
};
use uuid::Uuid;

#[derive(Parser)]
#[command(name = "pdm", version, about = "哈DM — 哈基米 Download Manager CLI")]
struct Cli {
    /// Emit raw JSON responses for scripting.
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand)]
enum Commands {
    /// Check daemon health and capabilities.
    Health,
    /// Show global download statistics.
    Stats,
    /// Probe a URL without creating a download task.
    Probe {
        url: String,
        #[arg(long)]
        media: bool,
    },
    /// Add a new download URL.
    Add {
        url: String,
        #[arg(long)]
        filename: Option<String>,
        #[arg(long)]
        dir: Option<String>,
        #[arg(long)]
        paused: bool,
        #[arg(long)]
        max_connections: Option<u8>,
        #[arg(long)]
        speed_limit: Option<u64>,
    },
    /// List downloads.
    List {
        #[arg(long)]
        status: Option<String>,
        #[arg(long)]
        query: Option<String>,
        #[arg(long, default_value_t = 50)]
        limit: usize,
    },
    /// Show detailed info for one task.
    Get { id: String },
    /// Pause a task.
    Pause { id: String, rev: u64 },
    /// Resume a task.
    Resume { id: String, rev: u64 },
    /// Cancel a task.
    Cancel { id: String, rev: u64 },
    /// Retry a failed task.
    Retry { id: String, rev: u64 },
    /// Delete a task from history.
    Delete {
        id: String,
        rev: u64,
        #[arg(long)]
        delete_file: bool,
    },
    /// Pause all active/queued downloads.
    PauseAll,
    /// Resume all paused downloads.
    ResumeAll,
    /// Inspect or repair zero-friction browser integration (HKCU).
    Browser {
        #[command(subcommand)]
        action: BrowserCommand,
    },
    /// Gracefully shut down pdm-daemon.
    Shutdown,
}

#[derive(Subcommand)]
enum BrowserCommand {
    /// Inspect HKCU NativeMessaging & browser extension status.
    Status,
    /// Repair HKCU NativeMessaging, CRX sideload, and pdm:// protocol registration.
    Repair,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<()> {
    let cli = Cli::parse();
    let client = IpcClient::connect_default()
        .await
        .context("failed to discover/connect to pdm-daemon")?;

    match cli.command {
        Commands::Health => {
            let resp = client.health().await?;
            print_output(cli.json, &resp)?;
        }
        Commands::Stats => {
            let resp = client.stats().await?;
            print_output(cli.json, &resp)?;
        }
        Commands::Probe { url, media } => {
            let source = parse_cli_source(url)?;
            let req = ProbeRequest {
                source,
                mode: Some(if media {
                    ProbeMode::Media
                } else {
                    ProbeMode::Auto
                }),
                manifest_body: None,
            };
            let resp = client.probe(&req).await?;
            print_output(cli.json, &resp)?;
        }
        Commands::Add {
            url,
            filename,
            dir,
            paused,
            max_connections,
            speed_limit,
        } => {
            let source = parse_cli_source(url)?;
            let req = CreateTaskRequest {
                chunk_sha256: vec![],
                source,
                filename,
                directory: dir,
                category: None,
                is_media: None,
                priority: None,
                max_connections,
                speed_limit_bps: speed_limit.map(Some),
                start: Some(!paused),
                conflict: None,
                sha256: None,
            };
            let key = Uuid::new_v4().hyphenated().to_string();
            let resp = client.create_task(&req, &key).await?;
            print_output(cli.json, &resp)?;
        }
        Commands::List {
            status,
            query,
            limit,
        } => {
            let mut qs = vec![format!("limit={limit}")];
            if let Some(s) = status {
                qs.push(format!("status={s}"));
            }
            if let Some(q) = query {
                qs.push(format!("q={q}"));
            }
            let path = format!("/api/v1/tasks?{}", qs.join("&"));
            let resp: pdm_ipc::TasksPage = client.get_json(&path).await?;
            print_output(cli.json, &resp)?;
        }
        Commands::Get { id } => {
            let resp = client.get_task(&id).await?;
            print_output(cli.json, &resp)?;
        }
        Commands::Pause { id, rev } => {
            let key = Uuid::new_v4().hyphenated().to_string();
            let resp: pdm_ipc::TaskRow = client
                .post_json_with_rev(&format!("/api/v1/tasks/{id}/pause"), &EmptyObject {}, &key, rev)
                .await?;
            print_output(cli.json, &resp)?;
        }
        Commands::Resume { id, rev } => {
            let key = Uuid::new_v4().hyphenated().to_string();
            let resp: pdm_ipc::TaskRow = client
                .post_json_with_rev(&format!("/api/v1/tasks/{id}/resume"), &EmptyObject {}, &key, rev)
                .await?;
            print_output(cli.json, &resp)?;
        }
        Commands::Cancel { id, rev } => {
            let key = Uuid::new_v4().hyphenated().to_string();
            let resp: pdm_ipc::TaskRow = client
                .post_json_with_rev(&format!("/api/v1/tasks/{id}/cancel"), &EmptyObject {}, &key, rev)
                .await?;
            print_output(cli.json, &resp)?;
        }
        Commands::Retry { id, rev } => {
            let key = Uuid::new_v4().hyphenated().to_string();
            let resp: pdm_ipc::TaskRow = client
                .post_json_with_rev(&format!("/api/v1/tasks/{id}/retry"), &EmptyObject {}, &key, rev)
                .await?;
            print_output(cli.json, &resp)?;
        }
        Commands::Delete {
            id,
            rev,
            delete_file,
        } => {
            let key = Uuid::new_v4().hyphenated().to_string();
            let resp = client.delete_task(&id, rev, delete_file, &key).await?;
            print_output(cli.json, &resp)?;
        }
        Commands::PauseAll => {
            let key = Uuid::new_v4().hyphenated().to_string();
            let resp = client.batch(&BatchRequest::PauseAll, &key).await?;
            print_output(cli.json, &resp)?;
        }
        Commands::ResumeAll => {
            let key = Uuid::new_v4().hyphenated().to_string();
            let resp = client.batch(&BatchRequest::ResumeAll, &key).await?;
            print_output(cli.json, &resp)?;
        }
        Commands::Browser { action } => match action {
            BrowserCommand::Status => {
                let resp: BrowserIntegrationStatus = client.get_json("/api/v1/browser/status").await?;
                print_output(cli.json, &resp)?;
            }
            BrowserCommand::Repair => {
                let resp: BrowserIntegrationStatus = client
                    .post_json("/api/v1/browser/repair", &EmptyObject {}, None)
                    .await?;
                print_output(cli.json, &resp)?;
            }
        },
        Commands::Shutdown => {
            let key = Uuid::new_v4().hyphenated().to_string();
            let resp = client.shutdown(&key).await?;
            print_output(cli.json, &resp)?;
        }
    }
    Ok(())
}

fn parse_cli_source(input: String) -> Result<WireSource> {
    let lower = input.to_ascii_lowercase();
    if lower.starts_with("magnet:?") {
        return Ok(WireSource::Magnet { uri: input });
    }
    let path = std::path::Path::new(&input);
    if path.is_file() && lower.ends_with(".torrent") {
        let raw = std::fs::read(path)
            .with_context(|| format!("failed to read .torrent file {}", path.display()))?;
        return Ok(WireSource::Torrent {
            url: input,
            torrent_base64: Some(BASE64_STD.encode(raw)),
        });
    }
    if lower.ends_with(".torrent") && (lower.starts_with("http://") || lower.starts_with("https://"))
    {
        return Ok(WireSource::Torrent {
            url: input,
            torrent_base64: None,
        });
    }
    Ok(WireSource::Http {
        url: input,
        method: None,
        headers: None,
        post_body_base64: None,
    })
}

fn print_output<T: serde::Serialize>(raw_json: bool, val: &T) -> Result<()> {
    if raw_json {
        println!("{}", serde_json::to_string(val)?);
    } else {
        println!("{}", serde_json::to_string_pretty(val)?);
    }
    Ok(())
}
