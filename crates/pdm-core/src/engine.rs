use std::path::PathBuf;
use std::sync::Arc;

use crate::error::Op;
use crate::progress::ProgressSnapshot;
use crate::storage::Store;
use crate::task::{TaskDescriptor, TaskId, TaskSource};

/// Selectable track or torrent file option returned by `ProtocolEngine::probe`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Choice {
    pub group: String,
    pub id: String,
    pub label: String,
}

/// Protocol-agnostic probe output.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ProbeResult {
    pub engine: String,
    pub identity: Vec<u8>,
    pub outputs: Vec<(PathBuf, Option<u64>)>,
    pub choices: Vec<Choice>,
    pub resumable: bool,
    pub unit_bytes: Option<u64>,
    pub unit_count: Option<u64>,
}

/// Control intent pushed from `Host` to running sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Intent {
    Run,
    Pause,
    Cancel,
}

/// Versioned control snapshot observed by running sessions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EngineControl {
    pub rev: u64,
    pub intent: Intent,
    pub speed_limit_bps: Option<u64>,
    pub source_rev: u64,
}

/// Execution environment provided to protocol engines (decoupled from Tokio/IPC).
pub trait Host: Send + Sync {
    fn current(&self) -> EngineControl;
    fn changed(&self, after: u64) -> Op<'_, EngineControl>;
    fn source(&self, rev: u64) -> Op<'_, (TaskSource, Option<TaskId>)>;
    fn acquire(&self, bytes: u32) -> Op<'_, ()>;
    fn report(&self, progress: ProgressSnapshot);
}

/// Session creation context passed to `ProtocolEngine::probe`.
pub struct Context {
    pub epoch: u64,
    pub scratch: PathBuf,
    pub host: Arc<dyn Host>,
    pub store: Arc<dyn Store>,
}

/// Clean exit outcome from `Session::run`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Exit {
    Paused,
    Cancelled,
    Completed,
}

/// Active protocol session ready to execute after `probe`.
pub trait Session: Send {
    fn run(self: Box<Self>, selection: Vec<String>) -> Op<'static, Exit>;
}

/// Probe result bundled with its prepared `Session`.
pub struct Prepared {
    pub probe: ProbeResult,
    pub session: Box<dyn Session>,
}

/// Object-safe protocol engine trait enabling zero-refactor HTTP/Media/BitTorrent plugins.
pub trait ProtocolEngine: Send + Sync {
    fn id(&self) -> &'static str;

    /// Returns confidence score (`0` = unsupported, `1..=255` = confidence).
    fn score(&self, source: &TaskSource, mime: Option<&str>, prefix: &[u8]) -> u8;

    fn probe<'a>(&'a self, task: &'a TaskDescriptor, cx: Context) -> Op<'a, Prepared>;
}

/// Dynamic protocol registry routing tasks by explicit `engine_hint` or highest `score`.
#[derive(Default)]
pub struct EngineRegistry {
    engines: Vec<Arc<dyn ProtocolEngine>>,
}

impl EngineRegistry {
    pub fn new() -> Self {
        Self {
            engines: Vec::new(),
        }
    }

    pub fn register(&mut self, engine: Arc<dyn ProtocolEngine>) {
        self.engines.push(engine);
    }

    pub fn ids(&self) -> Vec<&'static str> {
        self.engines.iter().map(|e| e.id()).collect()
    }

    pub fn get(&self, id: &str) -> Option<&Arc<dyn ProtocolEngine>> {
        self.engines.iter().find(|e| e.id() == id)
    }

    pub fn resolve(
        &self,
        source: &TaskSource,
        mime: Option<&str>,
        prefix: &[u8],
        engine_hint: Option<&str>,
    ) -> Option<&Arc<dyn ProtocolEngine>> {
        if let Some(hint) = engine_hint
            && let Some(engine) = self.get(hint)
        {
            return Some(engine);
        }
        self.engines
            .iter()
            .map(|engine| (engine.score(source, mime, prefix), engine))
            .filter(|(score, _)| *score > 0)
            .max_by_key(|(score, _)| *score)
            .map(|(_, engine)| engine)
    }
}
