use crate::state::{ApiError, DaemonApp, now_ms};
use pdm_ipc::{
    AppUpdateStatus as Status, BatchRequest, UpdateState as State, WireError, WsEventPayload,
};
use pdm_resolver::{
    error,
    updater::{self, Release},
};
use std::{
    path::PathBuf,
    sync::{Arc, Mutex},
    time::Duration,
};
use tokio::time::sleep;

const VERSION: &str = env!("CARGO_PKG_VERSION");

fn initial(auto_check: bool) -> Status {
    Status {
        current_version: VERSION.into(),
        state: State::Idle,
        install_mode: updater::detect_install_mode(),
        auto_check,
        latest_version: None,
        release_name: None,
        release_notes: None,
        release_url: None,
        published_at: None,
        asset_name: None,
        asset_size: None,
        downloaded_bytes: 0,
        total_bytes: None,
        sha256: None,
        checked_at_ms: None,
        error: None,
    }
}

struct Update {
    status: Status,
    release: Option<Release>,
    staged: Option<PathBuf>,
}
pub(crate) struct UpdateManager {
    flight: Arc<tokio::sync::Mutex<()>>,
    inner: Mutex<Update>,
    pub(crate) base: PathBuf,
}

impl Default for UpdateManager {
    fn default() -> Self {
        Self {
            flight: Default::default(),
            inner: Mutex::new(Update {
                status: initial(true),
                release: None,
                staged: None,
            }),
            base: pdm_ipc::default_runtime_dir().join("updates"),
        }
    }
}

#[derive(Clone, Copy)]
pub(crate) enum Action {
    Check,
    Download,
    Install,
}

fn unavailable() -> ApiError {
    ApiError::new(
        409,
        "UPDATE_NOT_AVAILABLE",
        "No update available for this action",
        false,
    )
}
fn apply_error<T>(_: T) -> WireError {
    error("UPDATE_APPLY_FAILED")
}

impl DaemonApp {
    pub fn update_status(&self) -> Status {
        let mut status = self.updates.inner.lock().unwrap().status.clone();
        status.auto_check = self.get_settings().value.auto_check_updates;
        status
    }

    fn publish_update(&self, change: impl FnOnce(&mut Update)) -> Status {
        let mut update = self.updates.inner.lock().unwrap();
        change(&mut update);
        let status = update.status.clone();
        // Like tools.updated, progress has no SQLite revision and must pass WS snapshot barriers.
        self.emit_media(None, WsEventPayload::UpdateStatus(status.clone()));
        status
    }

    pub(crate) fn update_preference(&self, auto: bool) {
        self.publish_update(|u| u.status.auto_check = auto);
    }

    fn update_failed(&self, err: WireError) -> Status {
        self.publish_update(|u| {
            u.status.state = State::Error;
            u.status.error = Some(err);
            u.staged = None;
        })
    }

    pub async fn check_on_startup(self: &Arc<Self>) {
        if self.get_settings().value.auto_check_updates && self.update_status().state == State::Idle
        {
            let _ = self.run_update(Action::Check).await;
        }
    }

    pub(crate) async fn run_update(self: &Arc<Self>, action: Action) -> Result<Status, ApiError> {
        let flight = self
            .updates
            .flight
            .clone()
            .try_lock_owned()
            .map_err(|_| unavailable())?;
        let current = self.update_status();
        if current.state == State::Installing {
            return Ok(current);
        }
        let settings = self.get_settings().value;
        match action {
            Action::Check => {
                let mut status = initial(settings.auto_check_updates);
                let mode = status.install_mode;
                status.state = State::Checking;
                self.publish_update(|u| {
                    *u = Update {
                        status,
                        release: None,
                        staged: None,
                    }
                });
                let result = updater::check_latest(VERSION, mode, settings.proxy.as_ref()).await;
                Ok(self.publish_update(|u| {
                    let s = &mut u.status;
                    s.checked_at_ms = Some(now_ms());
                    match result {
                        Ok(r) => {
                            s.latest_version = Some(r.version.clone());
                            s.release_name = r.name.clone();
                            s.release_notes = r.notes.clone();
                            s.release_url = Some(r.url.clone());
                            s.published_at = r.published_at.clone();
                            if let Some(a) = &r.asset {
                                s.install_mode = a.mode;
                                s.asset_name = Some(a.name.clone());
                                s.asset_size = a.size;
                                s.total_bytes = a.size;
                                s.sha256 = Some(a.sha256.clone());
                                s.state = State::Available;
                                u.release = Some(r);
                            } else {
                                s.state = State::UpToDate;
                            }
                        }
                        Err(e) => {
                            s.state = State::Error;
                            s.error = Some(e);
                        }
                    }
                }))
            }
            Action::Download if matches!(current.state, State::Available | State::Ready) => {
                let release = self
                    .updates
                    .inner
                    .lock()
                    .unwrap()
                    .release
                    .clone()
                    .ok_or_else(unavailable)?;
                let status = self.publish_update(|u| {
                    u.status.state = State::Downloading;
                    u.status.downloaded_bytes = 0;
                    u.staged = None;
                });
                let app = self.clone();
                tokio::spawn(async move {
                    let _flight = flight;
                    let result = updater::download_release(
                        &release,
                        &app.updates.base,
                        settings.proxy.as_ref(),
                        |done, total| {
                            app.publish_update(|u| {
                                u.status.downloaded_bytes = done;
                                u.status.total_bytes = total;
                            });
                        },
                    )
                    .await;
                    match result {
                        Ok(path) => app.publish_update(|u| {
                            u.staged = Some(path);
                            u.status.state = State::Ready;
                        }),
                        Err(e) => app.update_failed(e),
                    };
                });
                Ok(status)
            }
            Action::Install if current.state == State::Ready => {
                let (path, asset) = {
                    let u = self.updates.inner.lock().unwrap();
                    (
                        u.staged.clone().ok_or_else(unavailable)?,
                        u.release
                            .as_ref()
                            .and_then(|r| r.asset.clone())
                            .ok_or_else(unavailable)?,
                    )
                };
                let result: Result<(), WireError> = async {
                    let prepared =
                        tokio::task::spawn_blocking(move || updater::prepare_update(path, &asset))
                            .await
                            .map_err(apply_error)??;
                    loop {
                        let paused = self.batch(BatchRequest::PauseAll).map_err(apply_error)?;
                        if !paused.failures.is_empty() {
                            return Err(apply_error(()));
                        }
                        if paused.matched < 500 {
                            break;
                        }
                    }
                    sleep(Duration::from_millis(300)).await;
                    tokio::task::spawn_blocking(move || updater::launch_staged_update(prepared))
                        .await
                        .map_err(apply_error)?
                }
                .await;
                if let Err(e) = result {
                    return Ok(self.update_failed(e));
                }
                let status = self.publish_update(|u| u.status.state = State::Installing);
                let app = self.clone();
                tokio::spawn(async move {
                    sleep(Duration::from_millis(150)).await;
                    app.trigger_shutdown();
                });
                Ok(status)
            }
            _ => Err(unavailable()),
        }
    }
}
