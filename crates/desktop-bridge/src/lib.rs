//! Local desktop views with host-enforced exclusive input leases.
#[cfg(target_os = "macos")]
pub mod installed_services;
mod pending_create;
#[cfg(test)]
mod w1_terminal_tests {
    include!("w1_terminal_tests.rs");

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn w3_history_ipc() {
        use remote_sessions_host::{
            history_fixture_restore_v3,
            model::{HistoryObservation, HistoryOrigin},
            serve_history_upgrade_fixture,
        };
        let host = AgentFixture::new();
        let client = AgentFixture::new();
        let generation = Uuid::new_v4();
        let provider = native_pty_system()
            .openpty(pty_size(TerminalSize {
                cols: 100,
                rows: 30,
            }))
            .unwrap();
        let tty = provider.master.tty_name().unwrap();
        let (server, workspace) = start_catalog_terminal_fixture(&host, generation, &tty).await;
        let tmux = host.0.join("tmux");
        let client_tmux = attachment_tmux(&client, generation, "ignore-size");
        let script = STATUS_HOST_TMUX.replacen(
            "set -eu\n",
            &format!(
                "set -eu\ncase \"$4\" in attach-session|list-clients) exec '{}' \"$@\";; esac\n",
                client_tmux.display()
            ),
            1,
        );
        fs::write(&tmux, script).unwrap();
        let installed = DesktopBridge::new(Some(host.0.clone()), tmux.clone());
        assert_eq!(
            installed
                .local_session_product(DesktopSessionRequest::History { cursor: None })
                .await,
            DesktopSessionResponse::History {
                rows: vec![],
                next_cursor: None
            },
        );
        let runtime = launch_catalog_terminal(&host, workspace).await;
        fs::write(host.0.join("active"), &runtime.tmux_name).unwrap();
        let starts = fs::read(host.0.join("names")).unwrap();
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
        until(|| !host.0.join("agent.sock").exists()).await;
        history_fixture_restore_v3(&host.0.join("catalog")).unwrap();
        let server = tokio::spawn(serve_history_upgrade_fixture(host.0.clone(), tmux.clone()));
        until(|| server.is_finished() || host.0.join("agent.sock").exists()).await;
        assert!(
            !server.is_finished(),
            "upgraded agent stopped before history"
        );

        let runtime_id = runtime.runtime_id.to_string();
        let mut previous = None;
        for _ in 0..2 {
            let bridge = DesktopBridge::new(Some(host.0.clone()), tmux.clone());
            let DesktopSessionResponse::History {
                rows,
                next_cursor: None,
            } = bridge
                .local_session_product(DesktopSessionRequest::History { cursor: None })
                .await
            else {
                panic!("expected persisted history from the private agent");
            };
            assert_eq!(rows.len(), 1);
            let row = &rows[0];
            assert_eq!(
                (row.session_id, row.runtime_id),
                (runtime.session_id, Some(runtime.runtime_id))
            );
            assert_eq!(row.origin, HistoryOrigin::Managed);
            assert_eq!(row.observation, HistoryObservation::Running);
            assert_eq!(row.operation_id, runtime.operation_id);
            assert_eq!(row.workspace_id, runtime.workspace_id);
            let inventory = bridge.inventory().await.unwrap();
            assert!(
                inventory
                    .runtimes
                    .iter()
                    .any(|entry| entry.session_id == row.session_id
                        && Some(entry.runtime_id) == row.runtime_id
                        && entry.operation_id == row.operation_id)
            );
            let attachment = bridge.attach_observer(&runtime_id).await.unwrap();
            assert_eq!(
                attachment.status.terminal.target.runtime_id,
                runtime.runtime_id
            );
            assert_eq!(attachment.status.terminal.target.generation, generation);
            assert_ne!(
                previous.replace(attachment.view_id.clone()).as_deref(),
                Some(attachment.view_id.as_str())
            );
            assert!(
                bridge
                    .view(&attachment.view_id)
                    .unwrap()
                    .control
                    .lock()
                    .await
                    .lease
                    .is_none()
            );
            bridge.detach(&attachment.view_id);
            until(|| allocation_counts(&bridge) == (0, 0)).await;
        }

        #[cfg(target_os = "macos")]
        {
            history_fixture_restore_v3(&host.0.join("catalog")).unwrap();
            let w3 = AgentFixture::new();
            let bridge = DesktopBridge::new(Some(w3.0.clone()), "/unused/tmux".into());
            let view = bridge
                .attach_view_from(&runtime_id, AttachmentMode::Observer, async |id, view| {
                    assert_eq!(id, runtime.runtime_id);
                    remote_sessions_host::w1_history::open_history_fixture(
                        &host.0, &tmux, &runtime, view,
                    )
                    .await
                })
                .await
                .unwrap();
            let original = bridge.view(&view.view_id).unwrap();
            assert_eq!(original.directory, host.0);
            assert_eq!(original.tmux, tmux);
            assert_eq!(original.terminal.target.runtime_id, runtime.runtime_id);
            assert!(original.control.lock().await.lease.is_none());
            assert_eq!(
                bridge.status(&view.view_id).await.unwrap().terminal,
                view.status.terminal
            );
            assert_eq!(
                read_until_bytes(&bridge, &view.view_id, b"buffered attachment output").await,
                b"buffered attachment output"
            );
            drop(original);
            bridge.detach(&view.view_id);
            until(|| allocation_counts(&bridge) == (0, 0)).await;

            let fresh_bridge = DesktopBridge::new(Some(w3.0.clone()), "/unused/tmux".into());
            let next = fresh_bridge
                .attach_view_from(&runtime_id, AttachmentMode::Observer, async |_, view| {
                    remote_sessions_host::w1_history::open_history_fixture(
                        &host.0, &tmux, &runtime, view,
                    )
                    .await
                })
                .await
                .unwrap();
            assert_ne!(next.view_id, view.view_id);
            assert_eq!(next.status.terminal.target, view.status.terminal.target);
            assert_eq!(
                next.status.terminal.agent_epoch,
                view.status.terminal.agent_epoch
            );
            fresh_bridge.detach(&next.view_id);
            until(|| allocation_counts(&fresh_bridge) == (0, 0)).await;

            let client_before = fs::read(client.0.join("client")).unwrap();
            let stale = Runtime {
                operation_id: Some(Uuid::new_v4()),
                ..runtime.clone()
            };
            assert!(
                fresh_bridge
                    .attach_view_from(&runtime_id, AttachmentMode::Observer, async |_, view| {
                        remote_sessions_host::w1_history::open_history_fixture(
                            &host.0, &tmux, &stale, view,
                        )
                        .await
                    })
                    .await
                    .is_err()
            );
            assert_eq!(allocation_counts(&fresh_bridge), (0, 0));
            assert_eq!(fs::read(client.0.join("client")).unwrap(), client_before);
        }

        assert_eq!(fs::read(host.0.join("names")).unwrap(), starts);
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}

use anyhow::{Context, Result, bail, ensure};
pub use pending_create::{
    CreateDisposition, CreateSubmission, LocalCreate, LocalCreateStatus, ProviderReadiness,
};
use portable_pty::{Child, CommandBuilder, MasterPty, PtySize, native_pty_system};
pub use remote_sessions_host::encode_local_observation;
pub use remote_sessions_host::model::{
    DesktopSessionRequest, DesktopSessionResponse, HistoryTarget, PasteResult, ProductIssue,
    ProviderProfile, WorkspaceDisplay,
};
pub use remote_sessions_host::model::{
    ResizeEpoch, ResizeResult, TerminalSize, TerminalStatus, TerminalView,
};
#[cfg(target_os = "macos")]
pub use remote_sessions_host::{WifiAddress, WifiListenerIssue, WifiOwnerReply, WifiOwnerRequest};
use remote_sessions_host::{
    engine::set_local_pty_nonblocking,
    model::{
        CommittedGeometry, INPUT_CHUNK_LIMIT, INPUT_LEASE_TTL, PasteAdmission, PasteBinding,
        ProductRequest, ProductResponse, Request, Response, Runtime, RuntimeOrigin,
    },
    product_launch::workspace_locator,
    product_request, request,
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{HashMap, HashSet, VecDeque},
    io::{ErrorKind, Read},
    os::fd::BorrowedFd,
    path::{Path, PathBuf},
    process::Stdio,
    sync::{
        Arc, Mutex, Weak,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};
use tokio::sync::{mpsc, watch};
use uuid::Uuid;

#[cfg(test)]
use remote_sessions_host::model::ObservationState;

#[derive(Serialize)]
pub struct Inventory {
    pub agent_pid: u32,
    pub runtimes: Vec<Runtime>,
}
#[derive(Serialize)]
pub struct Attachment {
    pub view_id: String,
    pub cols: u16,
    pub rows: u16,
    pub status: TerminalStatus,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalRestoration {
    previous: TerminalView,
    agent_pid: u32,
    session_id: Uuid,
    operation_id: Option<Uuid>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalObserverUpgrade {
    restoration: TerminalRestoration,
    owner: TerminalObserverOwner,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum TerminalObserverOwner {
    Local,
    History {
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        source_id: Uuid,
    },
}

#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TerminalInventoryBinding {
    agent_pid: u32,
    session_id: Uuid,
    operation_id: Option<Uuid>,
    workspace_id: Option<Uuid>,
}

impl TerminalInventoryBinding {
    fn current(terminal: &TerminalView, inventory: &Inventory) -> Result<Self> {
        let mut rows = inventory
            .runtimes
            .iter()
            .filter(|runtime| runtime.runtime_id == terminal.target.runtime_id);
        let runtime = rows
            .next()
            .context("Terminal inventory binding unavailable")?;
        ensure!(
            rows.next().is_none()
                && inventory.agent_pid != 0
                && !runtime.session_id.is_nil()
                && runtime.pane_id == terminal.target.pane
                && runtime.pane_pid == Some(terminal.target.pid)
                && !runtime.exited
                && match (runtime.origin, runtime.operation_id, runtime.workspace_id) {
                    (RuntimeOrigin::Legacy, None, None) => true,
                    (RuntimeOrigin::Managed, Some(operation), Some(workspace)) =>
                        !operation.is_nil() && !workspace.is_nil(),
                    _ => false,
                },
            "Terminal inventory binding changed"
        );
        Ok(Self {
            agent_pid: inventory.agent_pid,
            session_id: runtime.session_id,
            operation_id: runtime.operation_id,
            workspace_id: runtime.workspace_id,
        })
    }
}

impl TerminalRestoration {
    fn check_target(&self, terminal: &TerminalView) -> Result<()> {
        ensure!(
            self.previous.agent_epoch == terminal.agent_epoch
                && self.previous.target == terminal.target
                && !self.previous.view_id.is_nil()
                && self.previous.view_id != terminal.view_id,
            "Terminal attachment identity changed"
        );
        Ok(())
    }

    fn check_inventory(&self, binding: TerminalInventoryBinding) -> Result<()> {
        ensure!(
            binding.agent_pid == self.agent_pid
                && binding.session_id == self.session_id
                && binding.operation_id == self.operation_id,
            "Terminal restoration is not corroborated by inventory"
        );
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum NativeRejection {
    ViewDetached {
        view_id: Uuid,
        rejection_id: Uuid,
        event_time_us: u64,
        command: TerminalCommand,
        stage: TerminalStage,
    },
    StaleInput {
        view_id: Uuid,
        rejection_id: Uuid,
        event_time_us: u64,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalCommand {
    TerminalInput,
    TerminalRead,
    TerminalAcknowledgeGrid,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TerminalStage {
    Input,
    Read,
    Acknowledge,
}

#[derive(Debug)]
struct Detached(NativeRejection);

impl std::fmt::Display for Detached {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("View detached")
    }
}

impl std::error::Error for Detached {}

impl TerminalCommand {
    fn stage(self) -> TerminalStage {
        match self {
            Self::TerminalInput => TerminalStage::Input,
            Self::TerminalRead => TerminalStage::Read,
            Self::TerminalAcknowledgeGrid => TerminalStage::Acknowledge,
        }
    }
}

fn detached(view_id: Uuid, command: TerminalCommand) -> anyhow::Error {
    match sample_clock() {
        Ok(event_time_us) if event_time_us > 0 && !view_id.is_nil() => {
            Detached(NativeRejection::ViewDetached {
                view_id,
                rejection_id: Uuid::new_v4(),
                event_time_us,
                command,
                stage: command.stage(),
            })
            .into()
        }
        _ => anyhow::anyhow!("View detached"),
    }
}

pub fn terminal_rejection(
    error: anyhow::Error,
    diagnostic: Option<bool>,
    trace: bool,
) -> (TerminalInputError, Option<String>) {
    if diagnostic == Some(true)
        && trace
        && let Some(cause) = error.downcast_ref::<Detached>()
        && let NativeRejection::ViewDetached {
            view_id,
            rejection_id,
            event_time_us,
            command,
            stage,
        } = &cause.0
        && !view_id.is_nil()
        && !rejection_id.is_nil()
        && *event_time_us > 0
        && command.stage() == *stage
        && let Ok(observation) = encode_local_observation(&cause.0)
    {
        return (
            TerminalInputError::Rejected(cause.0.clone()),
            Some(observation),
        );
    }
    (TerminalInputError::from(error), None)
}

#[derive(Debug)]
struct StaleInput(NativeRejection);

impl std::fmt::Display for StaleInput {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Керування змінилося")
    }
}

impl std::error::Error for StaleInput {}

fn stale_input(view_id: Uuid) -> anyhow::Error {
    match sample_clock() {
        Ok(event_time_us) if (1..=(1 << 53) - 1).contains(&event_time_us) && !view_id.is_nil() => {
            StaleInput(NativeRejection::StaleInput {
                view_id,
                rejection_id: Uuid::new_v4(),
                event_time_us,
            })
            .into()
        }
        _ => anyhow::anyhow!("Керування змінилося"),
    }
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum TerminalInputError {
    Rejected(NativeRejection),
    Message(String),
}

impl From<&str> for TerminalInputError {
    fn from(message: &str) -> Self {
        Self::Message(message.into())
    }
}

impl From<anyhow::Error> for TerminalInputError {
    fn from(error: anyhow::Error) -> Self {
        match error.downcast_ref::<StaleInput>() {
            Some(cause) => Self::Rejected(cause.0.clone()),
            None => Self::Message(error.to_string()),
        }
    }
}
#[derive(Serialize)]
pub struct Chunk {
    pub writable: bool,
    pub observer_ready: bool,
    pub data: Vec<u8>,
    pub closed: bool,
    pub status: Option<TerminalStatus>,
    pub geometry: Option<GeometryEvent>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paste_incarnation: Option<Uuid>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paste_completion: Option<PasteCompletion>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub paste_admission: Option<PasteAdmission>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub closure: Option<TerminalClosure>,
}

impl Chunk {
    fn empty() -> Self {
        Self {
            writable: false,
            observer_ready: false,
            data: Vec::new(),
            closed: false,
            status: None,
            geometry: None,
            paste_incarnation: None,
            paste_completion: None,
            paste_admission: None,
            closure: None,
        }
    }

    fn closed(closure: TerminalClosure) -> Self {
        Self {
            closed: true,
            closure: Some(closure),
            ..Self::empty()
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum TerminalClosure {
    Overflow { high_water: usize },
    Eof,
    Detached,
    GeometryTimeout,
}

#[derive(Clone, Copy)]
enum Retirement {
    Typed(TerminalClosure),
    Eof,
    FinalOutput(TerminalClosure),
    ReceiverClosed,
    Failed,
}

impl Retirement {
    fn drain_closure(self) -> Option<TerminalClosure> {
        match self {
            Self::Eof => Some(TerminalClosure::Eof),
            Self::FinalOutput(closure) => Some(closure),
            _ => None,
        }
    }
}

const VIEW_LIMIT: usize = 8;
const OUTPUT_SLOTS: usize = 16;
const NOTICE_TTL: Duration = Duration::from_secs(120);
const EOF_TTL: Duration = Duration::from_secs(10);
const ATTACH_PROOF_TIMEOUT: Duration = Duration::from_secs(2);
const WRITER_CANDIDATE_TTL: Duration = Duration::from_secs(10);
const STATUS_REFRESH_INTERVAL: Duration = Duration::from_millis(150);
const CLEANUP_BUDGET: Duration = Duration::from_secs(2);
const CLEANUP_POLL: Duration = Duration::from_millis(5);

#[derive(Default)]
struct Views {
    live: HashMap<Uuid, Arc<View>>,
    writer_candidates: HashMap<Uuid, WriterCandidate>,
    observers: HashMap<Uuid, Arc<ObserverSource>>,
    latest_inventory: Option<Inventory>,
    history_bindings: HashMap<Uuid, TerminalInventoryBinding>,
    output_drains: HashMap<Uuid, Instant>,
    pending_grid_deadlines: HashMap<Uuid, Instant>,
    issued_observer_acks: HashSet<Uuid>,
    control_releases: HashMap<Uuid, Weak<()>>,
    restored_writers: HashMap<Uuid, RestoredWriter>,
    drains: HashMap<Uuid, EofDrain>,
    notices: VecDeque<ClosureNotice>,
    allocated: Arc<AtomicUsize>,
    paste_holds: HashMap<Uuid, PasteAdmission>,
    paste_receipts: HashMap<Uuid, CommittedPaste>,
    control_samples: HashMap<Uuid, ControlSample>,
    #[cfg(target_os = "macos")]
    installed: Option<Arc<installed_services::InstalledServices>>,
    #[cfg(target_os = "macos")]
    confirmed_services: HashMap<Uuid, installed_services::FreshAction>,
    #[cfg(debug_assertions)]
    attachment_probes: HashMap<Uuid, Weak<AttachmentProbeState>>,
    #[cfg(test)]
    paste_fixture: Option<mpsc::UnboundedSender<PasteFixtureFrame>>,
    #[cfg(test)]
    client_grid_fixture: Option<(Uuid, String)>,
    #[cfg(all(test, target_os = "macos", debug_assertions))]
    writer_requests: Option<mpsc::UnboundedSender<String>>,
}

#[cfg(debug_assertions)]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AttachmentProbeScope {
    pub view_id: Uuid,
    pub pid: u32,
    pub generation: u64,
}

#[cfg(debug_assertions)]
#[derive(Clone, Copy, Debug)]
pub struct AttachmentProbeFull {
    pub high_water: usize,
    pub at: Instant,
    pub at_us: u64,
}

#[cfg(debug_assertions)]
#[derive(Clone, Copy, Debug)]
pub struct AttachmentProbeSnapshot {
    pub scope: AttachmentProbeScope,
    pub retired_at: Option<Instant>,
    pub full: Option<AttachmentProbeFull>,
    pub reader_exit: Option<Instant>,
    pub child_reaped: Option<Instant>,
}

#[cfg(debug_assertions)]
impl AttachmentProbeSnapshot {
    pub fn confirmed_cleanup(&self, expected: AttachmentProbeScope) -> bool {
        self.scope == expected
            && self.retired_at.is_some_and(|retired| {
                let deadline = retired + CLEANUP_BUDGET;
                [self.reader_exit, self.child_reaped]
                    .into_iter()
                    .all(|at| at.is_some_and(|at| retired <= at && at <= deadline))
            })
    }
}

#[cfg(debug_assertions)]
struct AttachmentProbeState {
    reader: Weak<AtomicU64>,
    snapshot: Mutex<AttachmentProbeSnapshot>,
}

#[cfg(debug_assertions)]
pub struct AttachmentProbe(Arc<AttachmentProbeState>);

#[cfg(debug_assertions)]
impl AttachmentProbe {
    pub fn snapshot(&self) -> AttachmentProbeSnapshot {
        *self.0.snapshot.lock().unwrap()
    }
}

struct WriterCandidate {
    view_id: Uuid,
    allocation: Weak<Allocation>,
    proof: Option<(TerminalInventoryBinding, Instant)>,
}

struct PendingUpgrade<'a> {
    views: &'a Mutex<Views>,
    runtime_id: Uuid,
    view_id: Uuid,
    admitted: bool,
}

impl Drop for PendingUpgrade<'_> {
    fn drop(&mut self) {
        if self.admitted {
            return;
        }
        let mut views = self.views.lock().unwrap();
        if let Some(view) = views.readable_view(&self.view_id).cloned() {
            view.retire_locked(&mut views, Retirement::Failed);
        } else {
            views.remove_writer_candidate(self.runtime_id, self.view_id);
        }
    }
}

#[cfg(test)]
struct PasteFixtureFrame {
    request: String,
    reply: tokio::sync::oneshot::Sender<String>,
}

async fn agent_request(
    _views: &Weak<Mutex<Views>>,
    directory: &Path,
    message: &Request,
) -> Result<Response> {
    #[cfg(all(test, target_os = "macos", debug_assertions))]
    if matches!(
        message,
        Request::AcquireTerminal { .. } | Request::Release { .. }
    ) && let Some(registry) = _views.upgrade()
        && let Some(trace) = &registry.lock().unwrap().writer_requests
    {
        let _ = trace.send(encode_local_observation(message)?);
    }
    #[cfg(test)]
    if let Some(reply) = fixture_exchange(_views, message).await? {
        return Ok(reply);
    }
    request(directory, message).await
}

#[cfg(test)]
async fn fixture_exchange<R: serde::de::DeserializeOwned>(
    views: &Weak<Mutex<Views>>,
    message: &impl Serialize,
) -> Result<Option<R>> {
    let Some(fixture) = views
        .upgrade()
        .and_then(|views| views.lock().unwrap().paste_fixture.clone())
    else {
        return Ok(None);
    };
    let (reply, receive) = tokio::sync::oneshot::channel();
    fixture
        .send(PasteFixtureFrame {
            request: encode_local_observation(message)? + "\n",
            reply,
        })
        .map_err(|_| anyhow::anyhow!("Fixture disconnected"))?;
    let frame = tokio::time::timeout(Duration::from_secs(5), receive).await??;
    remote_sessions_host::decode_local_fixture(frame.as_bytes()).map(Some)
}

struct ClosureNotice {
    view: Uuid,
    closure: TerminalClosure,
    expires: Instant,
}

struct EofDrain {
    view: Arc<View>,
    allocation: Arc<Allocation>,
    expires: Instant,
}

impl EofDrain {
    fn discard(self) {
        if let Ok(mut output) = self.view.output.try_lock() {
            output.discard();
            return;
        }
        let Self {
            view, allocation, ..
        } = self;
        let handle = view.handle.clone();
        handle.spawn(async move {
            view.output.lock().await.discard();
            drop(allocation);
        });
    }
}

impl Views {
    fn can_drain_observer(&self, id: &Uuid) -> bool {
        self.observers.contains_key(id)
            || self
                .restored_writers
                .get(id)
                .is_some_and(|writer| writer.confirmed)
    }

    fn record_committed_grid(&mut self, status: &TerminalStatus) {
        if let Some(writer) = self.restored_writers.get_mut(&status.terminal.view_id)
            && status.committed.revision > writer.committed_grid.revision
        {
            writer.committed_grid = status.committed;
        }
    }

    #[cfg(debug_assertions)]
    fn attachment_probe(&self, view: &View) -> Option<Arc<AttachmentProbeState>> {
        self.attachment_probes
            .get(&view.terminal.view_id)
            .and_then(Weak::upgrade)
            .filter(|probe| probe.reader.as_ptr() == Arc::as_ptr(&view.reader_state))
    }

    fn forget_writer_candidate(&mut self, terminal: &TerminalView) {
        self.remove_writer_candidate(terminal.target.runtime_id, terminal.view_id);
    }

    fn remove_writer_candidate(&mut self, runtime: Uuid, view_id: Uuid) {
        if self
            .writer_candidates
            .get(&runtime)
            .is_some_and(|candidate| candidate.view_id == view_id)
        {
            self.writer_candidates.remove(&runtime);
        }
    }

    fn writer_candidate(
        &self,
        terminal: &TerminalView,
        expected: TerminalInventoryBinding,
    ) -> Result<(&Arc<View>, Instant)> {
        let view = self
            .live
            .get(&terminal.view_id)
            .filter(|view| view.terminal == *terminal && !view.closed() && !view.output_only())
            .context("Terminal candidate is no longer current")?;
        let (_, expires) = self
            .writer_candidates
            .get(&terminal.target.runtime_id)
            .filter(|candidate| candidate.view_id == terminal.view_id)
            .and_then(|candidate| candidate.proof)
            .filter(|(binding, expires)| *binding == expected && *expires > Instant::now())
            .context("Terminal candidate cannot confirm writer control")?;
        Ok((view, expires))
    }

    fn readable_view(&self, id: &Uuid) -> Option<&Arc<View>> {
        self.live
            .get(id)
            .or_else(|| self.drains.get(id).map(|drain| &drain.view))
    }

    fn prune(&mut self, now: Instant) {
        self.notices.retain(|notice| notice.expires > now);
    }

    fn remember(&mut self, view: Uuid, closure: TerminalClosure) {
        let now = Instant::now();
        self.prune(now);
        if self.notices.len() == VIEW_LIMIT {
            self.notices.pop_front();
        }
        self.notices.push_back(ClosureNotice {
            view,
            closure,
            expires: now + NOTICE_TTL,
        });
    }

    fn expire_eof(&mut self, id: Uuid, now: Instant) {
        if let Some(drain) = self.drains.get(&id)
            && drain.expires <= now
        {
            let view = drain.view.clone();
            view.retire_locked(self, Retirement::ReceiverClosed);
        }
    }

    fn reclaim_eof_slot(&mut self) {
        if let Some(drain) = self
            .drains
            .values()
            .filter(|drain| {
                Arc::strong_count(&drain.allocation) == 1
                    && !drain.view.reading.load(Ordering::Relaxed)
            })
            .min_by_key(|drain| drain.expires)
        {
            let view = drain.view.clone();
            view.retire_locked(self, Retirement::ReceiverClosed);
        }
    }

    fn publish_control(&mut self, view: Uuid, control: &Control) {
        let paste_admission = self.paste_holds.get(&view).copied();
        let sample = if paste_admission.is_some() {
            ControlSample {
                lease: None,
                paste_admission,
            }
        } else {
            ControlSample::from_control(control, None)
        };
        self.control_samples.insert(view, sample);
    }

    fn publish_lease(&mut self, view: Uuid, lease: &NativeLease) {
        let paste_admission = self.paste_holds.get(&view).copied();
        let sample = if paste_admission.is_some() {
            ControlSample {
                lease: None,
                paste_admission,
            }
        } else {
            ControlSample {
                lease: Some(LeaseSample::from_lease(lease)),
                paste_admission: None,
            }
        };
        self.control_samples.insert(view, sample);
    }
}

#[derive(Clone, Default)]
struct ControlSample {
    lease: Option<LeaseSample>,
    paste_admission: Option<PasteAdmission>,
}

#[derive(Clone)]
struct LeaseSample {
    epoch: ResizeEpoch,
    deadline: Instant,
    incarnation: Uuid,
    pending_paste: Option<PasteCompletion>,
}

struct Allocation(Arc<AtomicUsize>);

impl Drop for Allocation {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

struct AttachmentChild {
    owned: Option<(Box<dyn Child + Send + Sync>, Arc<Allocation>)>,
    handle: tokio::runtime::Handle,
}

impl AttachmentChild {
    fn new(child: Box<dyn Child + Send + Sync>, allocation: Arc<Allocation>) -> Self {
        Self {
            owned: Some((child, allocation)),
            handle: tokio::runtime::Handle::current(),
        }
    }
}

impl Drop for AttachmentChild {
    fn drop(&mut self) {
        if let Some((mut child, allocation)) = self.owned.take() {
            self.handle.spawn_blocking(move || {
                let mut signalled = false;
                while !poll_child(child.as_mut(), &mut signalled) {
                    std::thread::sleep(CLEANUP_POLL);
                }
                drop(allocation);
            });
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct GridSample {
    pub size: TerminalSize,
    pub sampled_at_us: u64,
}

#[derive(Debug, Clone, Serialize)]
pub struct GeometryEvent {
    pub status: TerminalStatus,
    pub bridge_pty: GridSample,
    pub client: GridSample,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct GridAcknowledgement {
    pub renderer_id: Uuid,
    pub epoch: Option<ResizeEpoch>,
    pub revision: u64,
    pub size: TerminalSize,
    pub focused: bool,
}

pub fn encode_renderer_observation(
    event: &GeometryEvent,
    renderer: GridAcknowledgement,
) -> Result<String> {
    #[derive(Serialize)]
    struct Observation<'a> {
        event: &'a GeometryEvent,
        renderer: GridAcknowledgement,
    }
    encode_local_observation(&Observation { event, renderer })
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum WorkspaceSelection {
    Cancelled {},
    Selected { workspace: WorkspaceDisplay },
    Blocked { issue: ProductIssue },
}

#[derive(Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum WorkspaceReadiness {
    Ready {},
    Blocked { issue: ProductIssue },
}

struct Control {
    lease: Option<NativeLease>,
}
struct NativeLease {
    token: Uuid,
    epoch: ResizeEpoch,
    input_sequence: u64,
    resize_sequence: u64,
    deadline: Instant,
    incarnation: Uuid,
    paste_wire_incarnation: Uuid,
    paste_high_water: u64,
    staged_paste: Option<PasteCompletion>,
    pending_paste: Option<NativePaste>,
}

struct NativePaste {
    gesture: PasteCompletion,
    binding: PasteBinding,
    receipt: Option<Uuid>,
}

struct CommittedPaste {
    gesture: PasteCompletion,
    binding: PasteBinding,
    receipt: Uuid,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PasteCompletion {
    incarnation: Uuid,
    operation: u64,
}

pub enum PasteAction {
    Stage { offset: usize, data: Vec<u8> },
    Commit { bytes: usize },
    Ack { receipt: String },
}

impl NativeLease {
    fn fresh(token: Uuid, epoch: ResizeEpoch, deadline: Instant) -> Self {
        Self {
            token,
            epoch,
            deadline,
            input_sequence: 0,
            resize_sequence: 0,
            incarnation: Uuid::new_v4(),
            paste_wire_incarnation: Uuid::new_v4(),
            paste_high_water: 0,
            staged_paste: None,
            pending_paste: None,
        }
    }

    fn writable(&self, now: Instant) -> bool {
        self.pending_paste.is_none() && self.deadline > now
    }

    fn extend(&mut self, applied_at: Instant, deadline: Instant) {
        if self.deadline <= applied_at {
            self.incarnation = Uuid::new_v4();
            self.staged_paste = None;
        }
        self.deadline = deadline;
    }
}

impl ControlSample {
    fn from_control(control: &Control, paste_admission: Option<PasteAdmission>) -> Self {
        let lease = control.lease.as_ref().map(LeaseSample::from_lease);
        Self {
            lease,
            paste_admission,
        }
    }
}

impl LeaseSample {
    fn from_lease(lease: &NativeLease) -> Self {
        Self {
            epoch: lease.epoch,
            deadline: lease.deadline,
            incarnation: lease.incarnation,
            pending_paste: lease.pending_paste.as_ref().map(|pending| pending.gesture),
        }
    }
}
enum PtyEvent {
    Bytes(Arc<Mutex<Vec<u8>>>),
    Boundary,
}
enum PtyRead<'a> {
    Bytes(&'a [u8]),
    Boundary,
    CheckDeadline,
}
const RESUME: u64 = 0;
const DRAIN: u64 = 1;
const PAUSE: u64 = 2;
const CLOSE: u64 = 3;
const PAUSE_EOF: u64 = 4;
const CHECK_EXIT: u64 = 5;
const EXIT_DRAIN: u64 = 6;
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
const DRAIN_TIMEOUT_ERROR: &str = "Terminal output did not reach a geometry boundary";
const OUTPUT_CHUNK_SIZE: usize = 8192;

#[derive(Clone, Copy, PartialEq, Eq)]
enum VtState {
    Ground,
    Escape,
    EscapeIntermediate,
    CsiEntry,
    CsiParam,
    CsiIntermediate,
    CsiIgnore,
    Osc,
    DcsEntry,
    DcsParam,
    DcsIntermediate,
    DcsIgnore,
    DcsPassthrough,
    SosPmApc,
}

impl VtState {
    fn next(self, code: u32) -> Self {
        use VtState::*;
        // @contract: Follow the xterm 6.0.0 VT500 transition table and string end handlers.
        match code {
            0x1b => return Escape,
            0x90 => return DcsEntry,
            0x98 | 0x9e | 0x9f => return SosPmApc,
            0x9b => return CsiEntry,
            0x9d => return Osc,
            0x18 | 0x1a | 0x80..=0x9f => return Ground,
            0x07 if self == Osc => return Ground,
            0..=0x1f | 0x7f => return self,
            _ => {}
        }
        match (self, code) {
            (Escape, 0x50) => DcsEntry,
            (Escape, 0x58 | 0x5e | 0x5f) => SosPmApc,
            (Escape, 0x5b) => CsiEntry,
            (Escape, 0x5d) => Osc,
            (Escape | EscapeIntermediate, 0x20..=0x2f) => EscapeIntermediate,
            (CsiEntry | CsiParam | CsiIntermediate, 0x20..=0x2f) => CsiIntermediate,
            (CsiEntry, 0x30..=0x3f) | (CsiParam, 0x30..=0x3b) => CsiParam,
            (CsiParam, 0x3c..=0x3f) | (CsiIntermediate, 0x30..=0x3f) => CsiIgnore,
            (CsiIgnore, 0x20..=0x3f | 0xa0..) => CsiIgnore,
            (DcsEntry | DcsParam | DcsIntermediate, 0x20..=0x2f) => DcsIntermediate,
            (DcsEntry, 0x30..=0x3f) | (DcsParam, 0x30..=0x3b) => DcsParam,
            (DcsParam, 0x3c..=0x3f) | (DcsIntermediate, 0x30..=0x3f) => DcsIgnore,
            (DcsEntry | DcsParam | DcsIntermediate, 0x40..=0x7e) => DcsPassthrough,
            (Osc | DcsIgnore | DcsPassthrough, _) | (SosPmApc, 0x20..=0x7e) => self,
            _ => Ground,
        }
    }
}

fn scan_output(vt: &mut VtState, bytes: &[u8]) -> usize {
    // @contract: Keep the structurally incomplete tail, including malformed xterm starters.
    let mut offset = 0;
    'decode: while let Some(&lead) = bytes.get(offset) {
        let start = offset;
        offset += 1;
        let (more, mask, minimum) = match lead {
            0..=0x7f => {
                *vt = vt.next(u32::from(lead));
                continue;
            }
            0xc0..=0xdf => (1, 0x1f, 0x80),
            0xe0..=0xef => (2, 0x0f, 0x800),
            0xf0..=0xf7 => (3, 0x07, 0x10000),
            _ => continue,
        };
        let mut code = u32::from(lead & mask);
        for _ in 0..more {
            match bytes.get(offset).copied() {
                Some(byte @ 0x80..=0xbf) => {
                    code = (code << 6) | u32::from(byte & 0x3f);
                    offset += 1;
                }
                Some(_) => continue 'decode,
                None => return start,
            }
        }
        if code >= minimum && code != 0xfeff && char::from_u32(code).is_some() {
            *vt = vt.next(code);
        }
    }
    offset
}

enum GridBarrier {
    Issued(GeometryEvent),
    Successor(TerminalStatus),
    PublishAuthority(TerminalStatus),
    HistoricalDrain,
}

struct Output {
    receiver: mpsc::Receiver<PtyEvent>,
    status: TerminalStatus,
    refresh_at: Instant,
    applied_revision: u64,
    pending: Option<GridBarrier>,
    renderer_id: Option<Uuid>,
    drain_started: Option<Instant>,
    writable: bool,
}

impl Output {
    fn discard(&mut self) {
        self.receiver.close();
        while self.receiver.try_recv().is_ok() {}
        self.pending = None;
        self.drain_started = None;
        self.writable = false;
    }

    fn drain_final_output(&mut self, closure: TerminalClosure) -> Result<Chunk> {
        ensure!(
            !matches!(
                &self.pending,
                Some(GridBarrier::Issued(_) | GridBarrier::Successor(_))
            ) && (matches!(&self.pending, Some(GridBarrier::HistoricalDrain))
                || self.status.committed.revision == self.applied_revision),
            DRAIN_TIMEOUT_ERROR
        );
        loop {
            match self.receiver.try_recv() {
                Ok(PtyEvent::Bytes(data)) => {
                    return Ok(Chunk {
                        data: std::mem::take(&mut *data.lock().unwrap()),
                        ..Chunk::empty()
                    });
                }
                Ok(PtyEvent::Boundary)
                    if matches!(&self.pending, Some(GridBarrier::HistoricalDrain)) => {}
                Ok(PtyEvent::Boundary) => bail!(DRAIN_TIMEOUT_ERROR),
                Err(_) => return Ok(Chunk::closed(closure)),
            }
        }
    }

    fn retain_acknowledged_output(&mut self) -> GeometryEvent {
        let Some(GridBarrier::Issued(event)) = self.pending.replace(GridBarrier::HistoricalDrain)
        else {
            unreachable!("Observer acknowledgement owns its issued grid");
        };
        self.writable = false;
        event
    }
}

struct View {
    terminal: TerminalView,
    directory: PathBuf,
    tmux: PathBuf,
    client_pid: u32,
    tty: PathBuf,
    control: Arc<tokio::sync::Mutex<Control>>,
    resize: tokio::sync::Mutex<()>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    output: tokio::sync::Mutex<Output>,
    drain_revision: AtomicU64,
    reader_state: Arc<AtomicU64>,
    views: Weak<Mutex<Views>>,
    allocation: Weak<Allocation>,
    retirement: watch::Sender<Option<Retirement>>,
    reading: AtomicBool,
    handle: tokio::runtime::Handle,
    #[cfg(test)]
    cleanup_confirmations: AtomicU64,
}
impl View {
    #[cfg(target_os = "macos")]
    async fn writer_service_proof(
        &self,
        agent_pid: Option<u32>,
    ) -> Result<Option<installed_services::FreshAction>> {
        let registry = self.views.upgrade().context("View detached")?;
        let (installed, history) = {
            let views = registry.lock().unwrap();
            (
                views.installed.clone(),
                views
                    .restored_writers
                    .get(&self.terminal.view_id)
                    .map(|writer| writer.source.clone()),
            )
        };
        let Some(installed) = installed else {
            return Ok(None);
        };
        let proof = if let Some(ObserverSource::History(route)) = history.as_deref() {
            let action = installed
                .fresh_action()
                .await
                .map_err(|issue| anyhow::anyhow!("Installed W1 History unavailable ({issue:?})"))?;
            installed
                .check_history_open(
                    &action,
                    &route.pin,
                    route.binding.session_id,
                    self.terminal.target.runtime_id,
                    || {
                        ensure!(!self.closed() && !self.output_only(), "View detached");
                        Ok(())
                    },
                )
                .await?;
            action
        } else {
            installed
                .check_local_writer_admission(self, agent_pid)
                .await?
        };
        ensure!(
            registry
                .lock()
                .unwrap()
                .confirmed_services
                .get(&self.terminal.view_id)
                .is_none_or(|confirmed| *confirmed == proof),
            "Installed writer admission changed"
        );
        Ok(Some(proof))
    }

    fn output_only(&self) -> bool {
        matches!(
            self.reader_state.load(Ordering::Acquire),
            PAUSE_EOF | CHECK_EXIT | EXIT_DRAIN
        )
    }

    fn release_pending(&self, views: &Views) -> bool {
        views
            .control_releases
            .get(&self.terminal.view_id)
            .and_then(Weak::upgrade)
            .is_some()
    }

    fn observer_ready(&self, views: &Views) -> bool {
        self.reader_state.load(Ordering::Acquire) == RESUME && !self.release_pending(views)
    }

    fn acknowledged_grid_is_current(&self, views: &Views, expected: CommittedGeometry) -> bool {
        let id = self.terminal.view_id;
        self.reader_state.load(Ordering::Acquire) == RESUME
            && views
                .live
                .get(&id)
                .is_some_and(|view| std::ptr::eq(view.as_ref(), self))
            && views
                .restored_writers
                .get(&id)
                .is_some_and(|writer| writer.acknowledges(expected))
    }

    fn publish_control_loss(
        &self,
        control: &mut Control,
        revoke: bool,
        retain_observer: bool,
        release: Option<&Arc<()>>,
        paste_hold: Option<PasteAdmission>,
    ) -> Option<Uuid> {
        let registry = self.views.upgrade();
        let mut views = registry.as_ref().map(|registry| registry.lock().unwrap());
        let previous = if revoke {
            control.lease.take().map(|lease| lease.token)
        } else {
            None
        };
        let id = self.terminal.view_id;
        if let Some(views) = views.as_mut()
            && !self.closed()
            && !self.output_only()
            && views
                .live
                .get(&id)
                .is_some_and(|view| std::ptr::eq(view.as_ref(), self))
        {
            if let Some(release) = release {
                views.control_releases.insert(id, Arc::downgrade(release));
            }
            if let Some(hold) = paste_hold {
                views.paste_holds.insert(id, hold);
            }
            views.publish_control(id, control);
            if retain_observer && let Some(writer) = views.restored_writers.get(&id) {
                let source = writer.source.clone();
                views.observers.insert(id, source);
            }
        }
        previous
    }

    fn mutation_grid_ready(&self) -> bool {
        self.views.upgrade().is_some_and(|registry| {
            let views = registry.lock().unwrap();
            let id = self.terminal.view_id;
            let reader = self.reader_state.load(Ordering::Acquire);
            !self.closed()
                && !self.output_only()
                && !self.release_pending(&views)
                && !(reader == PAUSE && views.pending_grid_deadlines.contains_key(&id))
                && views
                    .live
                    .get(&id)
                    .is_some_and(|registered| std::ptr::eq(registered.as_ref(), self))
                && views.restored_writers.get(&id).is_none_or(|writer| {
                    reader == RESUME && writer.acknowledges(writer.committed_grid)
                })
        })
    }

    async fn agent_request(&self, message: &Request) -> Result<Response> {
        agent_request(&self.views, &self.directory, message).await
    }

    fn hold_paste(&self, hold: PasteAdmission) {
        if let Some(views) = self.views.upgrade() {
            let mut views = views.lock().unwrap();
            if !self.output_only() && views.live.contains_key(&self.terminal.view_id) {
                views.paste_holds.insert(self.terminal.view_id, hold);
                views.control_samples.insert(
                    self.terminal.view_id,
                    ControlSample {
                        lease: None,
                        paste_admission: Some(hold),
                    },
                );
            }
        }
    }

    fn publish_control(&self, control: &Control) {
        if let Some(views) = self.views.upgrade() {
            let mut views = views.lock().unwrap();
            if !self.output_only() && views.live.contains_key(&self.terminal.view_id) {
                views.publish_control(self.terminal.view_id, control);
            }
        }
    }

    fn publish_lease(&self, lease: &NativeLease) {
        if let Some(views) = self.views.upgrade() {
            let mut views = views.lock().unwrap();
            if !self.output_only() && views.live.contains_key(&self.terminal.view_id) {
                views.publish_lease(self.terminal.view_id, lease);
            }
        }
    }

    fn closed(&self) -> bool {
        self.reader_state.load(Ordering::Acquire) == CLOSE
    }

    #[cfg(test)]
    fn eof_draining(&self) -> bool {
        matches!(*self.retirement.borrow(), Some(Retirement::Eof))
    }

    fn drain_closure(&self) -> Option<TerminalClosure> {
        self.retirement.borrow().and_then(Retirement::drain_closure)
    }

    fn output_drain_expired(&self, views: &Views) -> bool {
        views
            .output_drains
            .get(&self.terminal.view_id)
            .is_some_and(|deadline| Instant::now() >= *deadline)
    }

    fn bound_observer_drain(&self, views: &mut Views, deadline: Instant) {
        let id = self.terminal.view_id;
        views.output_drains.insert(id, deadline);
        views.control_samples.remove(&id);
        views.paste_holds.remove(&id);
        if views
            .restored_writers
            .get(&id)
            .is_some_and(|writer| writer.confirmed)
            && let Some(view) = views.live.get(&id).cloned()
        {
            self.handle.spawn(async move {
                let token = view
                    .control
                    .lock()
                    .await
                    .lease
                    .take()
                    .map(|lease| lease.token);
                if let Some(token) = token {
                    view.release(token).await;
                }
            });
        }

        let registry = self.views.clone();
        self.handle.spawn(async move {
            tokio::time::sleep_until(deadline.into()).await;
            if let Some(registry) = registry.upgrade() {
                let mut views = registry.lock().unwrap();
                if views.output_drains.get(&id) == Some(&deadline)
                    && let Some(view) = views.live.get(&id).cloned()
                {
                    view.retire_locked(
                        &mut views,
                        Retirement::Typed(TerminalClosure::GeometryTimeout),
                    );
                }
            }
        });
    }

    fn publish(&self, publisher: &mut PtyPublisher, event: PtyRead<'_>) -> bool {
        let Some(registry) = self.views.upgrade() else {
            return false;
        };
        let mut views = registry.lock().unwrap();
        if self.closed() {
            return false;
        }
        if self.output_drain_expired(&views) {
            self.retire_locked(
                &mut views,
                Retirement::Typed(TerminalClosure::GeometryTimeout),
            );
            return false;
        }
        if matches!(event, PtyRead::Boundary)
            && self.reader_state.load(Ordering::Acquire) == EXIT_DRAIN
        {
            return true;
        }
        let Some(reason) = publisher.publish(event) else {
            return true;
        };
        let at = self.retire_locked(&mut views, reason);
        #[cfg(debug_assertions)]
        if let Retirement::Typed(TerminalClosure::Overflow { high_water }) = reason
            && let Some((probe, at_us)) = views.attachment_probe(self).zip(at)
        {
            let mut snapshot = probe.snapshot.lock().unwrap();
            if let Some(at) = snapshot.retired_at {
                snapshot.full = Some(AttachmentProbeFull {
                    high_water,
                    at,
                    at_us,
                });
            }
        }
        drop(views);
        if let Retirement::Typed(TerminalClosure::Overflow { high_water }) = reason {
            self.trace_pressure_at("full", Some(high_water), at);
        }
        false
    }

    fn retire(&self, reason: Retirement) {
        let Some(registry) = self.views.upgrade() else {
            return;
        };
        let mut views = registry.lock().unwrap();
        let at = self.retire_locked(&mut views, reason);
        drop(views);
        if matches!(reason, Retirement::Typed(TerminalClosure::Detached)) {
            self.trace_pressure_at("detached", None, at);
        }
    }

    fn retire_locked(&self, views: &mut Views, reason: Retirement) -> Option<u64> {
        let id = self.terminal.view_id;
        if !views
            .readable_view(&id)
            .is_some_and(|registered| std::ptr::eq(registered.as_ref(), self))
        {
            return None;
        }
        let reason = if matches!(reason, Retirement::Eof) {
            if !views.live.contains_key(&id) {
                return None;
            }
            if self.output_drain_expired(views) {
                Retirement::Typed(TerminalClosure::GeometryTimeout)
            } else {
                let reader = self.reader_state.load(Ordering::Acquire);
                let observer_deadline = views
                    .pending_grid_deadlines
                    .get(&id)
                    .filter(|_| views.can_drain_observer(&id));
                if reader == DRAIN
                    && let Some(deadline) = observer_deadline
                {
                    // @invariant: EOF before grid issuance drains the admitted observer bytes.
                    self.reader_state.store(EXIT_DRAIN, Ordering::Release);
                    if Instant::now() >= *deadline {
                        Retirement::Typed(TerminalClosure::GeometryTimeout)
                    } else {
                        Retirement::Eof
                    }
                } else {
                    match reader {
                        PAUSE_EOF => return None,
                        PAUSE | CHECK_EXIT
                            if observer_deadline.map_or_else(
                                || {
                                    views.history_bindings.contains_key(&id)
                                        || (views.can_drain_observer(&id)
                                            && self.drain_revision.load(Ordering::Relaxed) != 0)
                                },
                                |deadline| Instant::now() < *deadline,
                            ) =>
                        {
                            self.reader_state.store(PAUSE_EOF, Ordering::Release);
                            return None;
                        }
                        _ => match self.reader_state.swap(CLOSE, Ordering::AcqRel) {
                            DRAIN | PAUSE | CHECK_EXIT => {
                                Retirement::Typed(TerminalClosure::GeometryTimeout)
                            }
                            _ => reason,
                        },
                    }
                }
            }
        } else {
            reason
        };
        let reason = if matches!(reason, Retirement::Typed(TerminalClosure::GeometryTimeout))
            && self.reader_state.load(Ordering::Acquire) == PAUSE_EOF
            && views.can_drain_observer(&id)
            && (views.pending_grid_deadlines.contains_key(&id)
                || views.issued_observer_acks.contains(&id))
        {
            // The producer recorded EOF while this unissued grid still had time left.
            Retirement::Eof
        } else {
            reason
        };
        // @invariant: At a read-only drain limit, stop the producer and retain admitted bytes.
        let allocation = self.allocation.upgrade();
        let reason = match reason {
            Retirement::Typed(
                closure @ (TerminalClosure::GeometryTimeout | TerminalClosure::Overflow { .. }),
            ) if (self.reader_state.load(Ordering::Acquire) == EXIT_DRAIN
                || views.issued_observer_acks.contains(&id))
                && allocation.is_some() =>
            {
                Retirement::FinalOutput(closure)
            }
            _ => reason,
        };
        if reason.drain_closure().is_some() {
            let allocation = allocation?;
            let view = views.live.remove(&id)?;
            self.drain_revision.store(0, Ordering::Relaxed);
            let expires = Instant::now() + EOF_TTL;
            views.drains.insert(
                id,
                EofDrain {
                    view: view.clone(),
                    allocation,
                    expires,
                },
            );
            self.handle.spawn(async move {
                tokio::select! {
                    _ = view.discarded() => {},
                    _ = tokio::time::sleep_until(expires.into()) => {
                        if let Some(views) = view.views.upgrade() {
                            views.lock().unwrap().expire_eof(id, Instant::now());
                        }
                    }
                }
            });
        } else if let Some(drain) = views.drains.remove(&id) {
            drain.discard();
        } else {
            views.live.remove(&id)?;
        }
        if reason.drain_closure().is_none() {
            views.paste_receipts.remove(&id);
        }
        views.paste_holds.remove(&id);
        views.control_samples.remove(&id);
        views.observers.remove(&id);
        views.history_bindings.remove(&id);
        views.output_drains.remove(&id);
        views.pending_grid_deadlines.remove(&id);
        views.issued_observer_acks.remove(&id);
        views.control_releases.remove(&id);
        views.restored_writers.remove(&id);
        #[cfg(target_os = "macos")]
        views.confirmed_services.remove(&id);
        views.forget_writer_candidate(&self.terminal);
        self.reader_state.store(CLOSE, Ordering::Release);
        if !self.reading.load(Ordering::Relaxed)
            && let Retirement::Typed(closure) = reason
            && closure != TerminalClosure::Detached
        {
            views.remember(id, closure);
        }
        let at = sample_clock().ok();
        #[cfg(debug_assertions)]
        if let Some(probe) = views.attachment_probe(self) {
            probe
                .snapshot
                .lock()
                .unwrap()
                .retired_at
                .get_or_insert_with(Instant::now);
        }
        self.retirement.send_replace(Some(reason));
        at
    }

    async fn retired(&self) {
        let mut retirement = self.retirement.subscribe();
        let _ = retirement.wait_for(Option::is_some).await;
    }

    async fn discarded(&self) {
        let mut retirement = self.retirement.subscribe();
        let _ = retirement
            .wait_for(|reason| reason.is_some_and(|reason| reason.drain_closure().is_none()))
            .await;
    }

    fn trace_pressure(&self, event: &str) {
        self.trace_pressure_at(event, None, sample_clock().ok());
    }

    fn trace_pressure_at(&self, event: &str, high_water: Option<usize>, at: Option<u64>) {
        if cfg!(debug_assertions) && std::env::var("RS_W1_RESIZE_TRACE").as_deref() == Ok("1") {
            use std::io::Write;
            let view = self.terminal.view_id;
            let pid = self.client_pid;
            if let Some(at_us) = at {
                let depth =
                    high_water.map_or(String::new(), |depth| format!(",\"high_water\":{depth}"));
                let _ = writeln!(
                    std::io::stderr().lock(),
                    "RS_W1_RESIZE_PRESSURE {{\"event\":\"{event}\",\"view_id\":\"{view}\",\"pid\":{pid},\"at_us\":{at_us}{depth}}}"
                );
            }
        }
    }

    async fn release(&self, token: Uuid) {
        let _ = tokio::time::timeout(
            Duration::from_secs(1),
            self.agent_request(&Request::Release {
                runtime_id: self.terminal.target.runtime_id,
                token,
            }),
        )
        .await;
    }
}

struct PendingRead<'a> {
    view: &'a View,
    views: &'a Mutex<Views>,
    finished: bool,
}

impl PendingRead<'_> {
    fn finish(mut self, result: Result<Chunk>) -> Result<Chunk> {
        let mut views = self.views.lock().unwrap();
        self.view.reading.store(false, Ordering::Relaxed);
        self.finished = true;
        let retirement = *self.view.retirement.borrow();
        match retirement {
            Some(Retirement::Typed(closure)) => Ok(Chunk::closed(closure)),
            Some(reason) if reason.drain_closure().is_some() => {
                let chunk = result?;
                if chunk.closure == reason.drain_closure() {
                    self.view
                        .retire_locked(&mut views, Retirement::ReceiverClosed);
                    return Ok(chunk);
                }
                Ok(Chunk {
                    data: chunk.data,
                    ..Chunk::empty()
                })
            }
            Some(_) if result.is_ok() => Err(detached(
                self.view.terminal.view_id,
                TerminalCommand::TerminalRead,
            )),
            None => result.map(|mut chunk| {
                let reader = self.view.reader_state.load(Ordering::Acquire);
                if reader == EXIT_DRAIN {
                    return Chunk {
                        data: chunk.data,
                        ..Chunk::empty()
                    };
                }
                let id = self.view.terminal.view_id;
                chunk.observer_ready = !chunk.closed
                    && !chunk.writable
                    && self.view.observer_ready(&views)
                    && views.observers.contains_key(&id)
                    && views
                        .live
                        .get(&id)
                        .is_some_and(|registered| std::ptr::eq(registered.as_ref(), self.view));
                chunk
            }),
            _ => result,
        }
    }
}

impl Drop for PendingRead<'_> {
    fn drop(&mut self) {
        if !self.finished {
            let mut views = self.views.lock().unwrap();
            self.view.reading.store(false, Ordering::Relaxed);
            if let Some(Retirement::Typed(closure)) = *self.view.retirement.borrow()
                && closure != TerminalClosure::Detached
            {
                views.remember(self.view.terminal.view_id, closure);
            }
        }
    }
}

fn supervise(
    view: Arc<View>,
    mut child: AttachmentChild,
    reader: Option<std::thread::JoinHandle<()>>,
) {
    let (mut child, allocation) = child.owned.take().unwrap();
    view.handle.block_on(view.retired());
    #[cfg(debug_assertions)]
    let probe = view.views.upgrade().and_then(|views| {
        let mut views = views.lock().unwrap();
        let probe = views.attachment_probe(&view);
        views.attachment_probes.remove(&view.terminal.view_id);
        probe
    });
    let deadline = Instant::now() + CLEANUP_BUDGET;
    view.master.lock().unwrap().take();
    let output_cleanup = view.drain_closure().is_none().then(|| {
        let cleanup = view.clone();
        view.handle.spawn(async move {
            cleanup.output.lock().await.discard();
        })
    });

    let cleanup = view.clone();
    view.handle.spawn(async move {
        let token = cleanup
            .control
            .lock()
            .await
            .lease
            .take()
            .map(|lease| lease.token);
        if let Some(token) = token {
            cleanup.release(token).await;
        }
    });
    let mut signalled = false;
    let mut reap = false;
    let mut reader = reader;
    let mut reported_timeout = false;
    loop {
        if reader.as_ref().is_some_and(|reader| reader.is_finished()) {
            let _ = reader.take().unwrap().join();
            #[cfg(test)]
            view.cleanup_confirmations.fetch_or(1, Ordering::Release);
            #[cfg(debug_assertions)]
            if let Some(probe) = &probe {
                probe.snapshot.lock().unwrap().reader_exit = Some(Instant::now());
            }
            view.trace_pressure("reader_exit");
        }
        if !reap && poll_child(child.as_mut(), &mut signalled) {
            reap = true;
            #[cfg(test)]
            view.cleanup_confirmations.fetch_or(2, Ordering::Release);
            #[cfg(debug_assertions)]
            if let Some(probe) = &probe {
                probe.snapshot.lock().unwrap().child_reaped = Some(Instant::now());
            }
            view.trace_pressure("child_reaped");
        }
        if reap && reader.is_none() && output_cleanup.as_ref().is_none_or(|job| job.is_finished()) {
            drop(allocation);
            view.trace_pressure("cleanup_complete");
            return;
        }
        if !reported_timeout && Instant::now() >= deadline {
            reported_timeout = true;
            view.trace_pressure("cleanup_timeout");
        }
        std::thread::sleep(CLEANUP_POLL);
    }
}

fn poll_child(child: &mut dyn Child, signalled: &mut bool) -> bool {
    match child.try_wait() {
        Ok(Some(_)) => return true,
        Ok(None) if !*signalled => {
            *signalled = true;
            let _ = child.kill();
        }
        _ => {}
    }
    false
}

fn pty_size(size: TerminalSize) -> PtySize {
    PtySize {
        cols: size.cols,
        rows: size.rows,
        pixel_width: 0,
        pixel_height: 0,
    }
}

fn sample_clock() -> Result<u64> {
    Ok(u64::try_from(
        SystemTime::now().duration_since(UNIX_EPOCH)?.as_micros(),
    )?)
}

fn sample_master(master: &dyn MasterPty) -> Result<GridSample> {
    let actual = master.get_size()?;
    Ok(GridSample {
        size: TerminalSize {
            cols: actual.cols,
            rows: actual.rows,
        },
        sampled_at_us: sample_clock()?,
    })
}

struct PtyPublisher {
    sender: mpsc::Sender<PtyEvent>,
    tail: Weak<Mutex<Vec<u8>>>,
}

impl PtyPublisher {
    fn new(sender: mpsc::Sender<PtyEvent>) -> Self {
        Self {
            sender,
            tail: Weak::new(),
        }
    }

    fn publish(&mut self, read: PtyRead<'_>) -> Option<Retirement> {
        let event = match read {
            PtyRead::Bytes(bytes) => {
                if self.sender.is_closed() {
                    return Some(Retirement::ReceiverClosed);
                }
                // @invariant: The consumer empties a claimed chunk under the same lock.
                if let Some(tail) = self.tail.upgrade()
                    && let Ok(mut queued) = tail.try_lock()
                    && !queued.is_empty()
                    && queued.len() + bytes.len() <= OUTPUT_CHUNK_SIZE
                {
                    queued.reserve_exact(bytes.len());
                    queued.extend_from_slice(bytes);
                    return None;
                }
                let queued = Arc::new(Mutex::new(bytes.to_vec()));
                self.tail = Arc::downgrade(&queued);
                PtyEvent::Bytes(queued)
            }
            PtyRead::Boundary => {
                self.tail = Weak::new();
                PtyEvent::Boundary
            }
            PtyRead::CheckDeadline => return None,
        };
        match self.sender.try_send(event) {
            Ok(()) => None,
            Err(mpsc::error::TrySendError::Full(_)) => {
                Some(Retirement::Typed(TerminalClosure::Overflow {
                    high_water: self.sender.max_capacity(),
                }))
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Some(Retirement::ReceiverClosed),
        }
    }
}

fn read_pty(
    mut reader: Box<dyn Read + Send>,
    state: &AtomicU64,
    mut publish: impl FnMut(PtyRead<'_>) -> bool,
    retire: impl FnOnce(Retirement),
) {
    let mut bytes = [0_u8; OUTPUT_CHUNK_SIZE];
    let mut carry = 0;
    let mut vt = VtState::Ground;
    loop {
        let current = state.load(Ordering::Acquire);
        if current == EXIT_DRAIN && !publish(PtyRead::CheckDeadline) {
            return;
        }
        match current {
            CLOSE | PAUSE_EOF => return,
            PAUSE | CHECK_EXIT => std::thread::sleep(CLEANUP_POLL),
            _ => match reader.read(&mut bytes[carry..]) {
                Ok(0) => {
                    if carry != 0
                        && state.load(Ordering::Acquire) == EXIT_DRAIN
                        && !publish(PtyRead::Bytes(&bytes[..carry]))
                    {
                        return;
                    }
                    break;
                }
                Ok(count) => {
                    let state = state.load(Ordering::Acquire);
                    if state == CLOSE {
                        return;
                    }
                    let end = carry + count;
                    // @invariant: A read-only drain has no successor grid to synchronize.
                    let complete = if state == EXIT_DRAIN {
                        end
                    } else {
                        scan_output(&mut vt, &bytes[..end])
                    };
                    if complete != 0 && !publish(PtyRead::Bytes(&bytes[..complete])) {
                        return;
                    }
                    bytes.copy_within(complete..end, 0);
                    carry = end - complete;
                }
                Err(error) if error.kind() == ErrorKind::Interrupted => {}
                Err(error) if error.kind() == ErrorKind::WouldBlock => {
                    if carry == 0
                        && vt == VtState::Ground
                        && state
                            .compare_exchange(DRAIN, PAUSE, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok()
                        && !publish(PtyRead::Boundary)
                    {
                        return;
                    }
                    std::thread::sleep(CLEANUP_POLL);
                }
                Err(_) => return retire(Retirement::Failed),
            },
        }
    }
    retire(Retirement::Eof);
}

async fn refresh_control(view: &View) {
    refresh_control_with_clock(view, Instant::now).await;
}

async fn refresh_control_with_clock(view: &View, now: impl Fn() -> Instant) {
    refresh_control_attempt(view, false, now).await;
}

async fn refresh_control_attempt(view: &View, renew_only: bool, now: impl Fn() -> Instant) -> bool {
    refresh_control_for_grid(view, renew_only, None, now).await
}

async fn refresh_control_for_grid(
    view: &View,
    renew_only: bool,
    confirmation: Option<(CommittedGeometry, Instant)>,
    now: impl Fn() -> Instant,
) -> bool {
    let mut control = if let Some((_, expires)) = confirmation {
        let Ok(control) = tokio::time::timeout_at(expires.into(), view.control.lock()).await else {
            return false;
        };
        control
    } else {
        view.control.lock().await
    };
    if view.closed()
        || view.output_only()
        || view
            .views
            .upgrade()
            .is_some_and(|registry| view.release_pending(&registry.lock().unwrap()))
    {
        return false;
    }
    let requested_at = now();
    let renewal_deadline = control
        .lease
        .as_ref()
        .filter(|_| renew_only)
        .map(|lease| lease.deadline);
    let message = match &control.lease {
        Some(lease) if lease.pending_paste.is_some() => {
            if renew_only && lease.deadline <= requested_at {
                view.publish_control(&control);
                return false;
            }
            return true;
        }
        Some(lease) => Request::Renew {
            runtime_id: view.terminal.target.runtime_id,
            token: lease.token,
        },
        None if renew_only => {
            view.publish_control_loss(&mut control, true, true, None, None);
            return false;
        }
        None => Request::AcquireTerminal {
            terminal: view.terminal.clone(),
        },
    };
    let deadline = requested_at + INPUT_LEASE_TTL;
    let expires = confirmation.map_or(deadline, |(_, expires)| expires.min(deadline));
    #[cfg(target_os = "macos")]
    let admission = if matches!(&message, Request::AcquireTerminal { .. }) {
        match tokio::time::timeout_at(expires.into(), view.writer_service_proof(None)).await {
            Ok(Ok(proof)) if !view.closed() && !view.output_only() && now() < expires => proof,
            _ => return false,
        }
    } else {
        None
    };
    let grid_current = |registry: Option<&Views>| {
        confirmation.is_none_or(|(grid, _)| {
            registry.is_some_and(|views| view.acknowledged_grid_is_current(views, grid))
        })
    };
    if confirmation.is_some()
        && (now() >= expires
            || !view
                .views
                .upgrade()
                .is_some_and(|registry| grid_current(Some(&registry.lock().unwrap()))))
    {
        return false;
    }
    let result = match renewal_deadline {
        Some(expires) if expires <= requested_at => Err(anyhow::anyhow!("Writer lease expired")),
        Some(expires) => {
            match tokio::time::timeout_at(expires.into(), view.agent_request(&message)).await {
                Ok(reply) => reply,
                Err(error) => Err(error.into()),
            }
        }
        None if confirmation.is_some() => {
            match tokio::time::timeout_at(expires.into(), view.agent_request(&message)).await {
                Ok(reply) => reply,
                Err(error) => Err(error.into()),
            }
        }
        None => view.agent_request(&message).await,
    };
    #[cfg(target_os = "macos")]
    let service_current =
        if let (Some(proof), Ok(Response::TerminalControl { .. })) = (&admission, &result) {
            tokio::time::timeout_at(expires.into(), view.writer_service_proof(None))
                .await
                .is_ok_and(|current| current.is_ok_and(|current| current.as_ref() == Some(proof)))
        } else {
            true
        };
    #[cfg(not(target_os = "macos"))]
    let service_current = true;
    {
        let views = view.views.upgrade();
        let mut registry = views.as_ref().map(|views| views.lock().unwrap());
        let applied_at = now();
        if service_current
            && grid_current(registry.as_deref())
            && !view.closed()
            && !view.output_only()
            && applied_at < expires
            && renewal_deadline.is_none_or(|expires| applied_at < expires)
        {
            match &result {
                Ok(Response::TerminalControl { token, epoch })
                    if !renew_only && epoch.agent == view.terminal.agent_epoch =>
                {
                    if let Some(lease) = control
                        .lease
                        .as_mut()
                        .filter(|lease| lease.token == *token && lease.epoch == *epoch)
                    {
                        lease.extend(applied_at, deadline);
                    } else {
                        control.lease = Some(NativeLease::fresh(*token, *epoch, deadline));
                    }
                    if let Some(registry) = registry.as_mut() {
                        let id = view.terminal.view_id;
                        if confirmation.is_some()
                            && let Some(writer) = registry.restored_writers.get_mut(&id)
                        {
                            writer.confirmed = true;
                        }
                        registry.paste_holds.remove(&id);
                        registry.publish_control(id, &control);
                    }
                    return true;
                }
                Ok(Response::Accepted {}) if let Some(lease) = control.lease.as_mut() => {
                    lease.extend(applied_at, deadline);
                    if let Some(registry) = registry.as_mut() {
                        registry.publish_control(view.terminal.view_id, &control);
                    }
                    return true;
                }
                _ => {}
            }
        }
    }
    let (returned_token, paste_hold) = match result {
        Ok(Response::TerminalControl { token, .. }) => (Some(token), None),
        Ok(Response::ControlRecovering { paste_admission }) => (None, Some(paste_admission)),
        _ => (None, None),
    };
    let revoke = renew_only || returned_token.is_none();
    // @security: The weak registration fences admissions during Release.
    let releasing = (returned_token.is_some() || control.lease.is_some()).then(|| Arc::new(()));
    let previous = view.publish_control_loss(
        &mut control,
        revoke,
        renew_only,
        releasing.as_ref(),
        paste_hold,
    );
    drop(control);
    if let Some(token) = returned_token {
        view.release(token).await;
    }
    if let Some(token) = previous.filter(|token| Some(*token) != returned_token) {
        view.release(token).await;
    }
    false
}

fn start_control(view: &Arc<View>) {
    start_control_loop(view, false);
}

fn start_control_loop(view: &Arc<View>, renew_only: bool) -> tokio::task::JoinHandle<()> {
    let active = Arc::downgrade(view);
    tokio::spawn(async move {
        while let Some(view) = active.upgrade() {
            if view.closed() || view.output_only() {
                break;
            }
            if !renew_only {
                refresh_control(&view).await;
            }
            tokio::select! {
                _ = view.retired() => break,
                _ = tokio::time::sleep(Duration::from_secs(1)) => {}
            }
            if renew_only && !refresh_control_attempt(&view, true, Instant::now).await {
                break;
            }
        }
    })
}

async fn inventory(views: &Weak<Mutex<Views>>, directory: &Path) -> Result<Inventory> {
    let Response::Health { agent_pid, .. } =
        agent_request(views, directory, &Request::Health {}).await?
    else {
        bail!("Agent health unavailable");
    };
    match agent_request(views, directory, &Request::List {}).await? {
        Response::Runtimes { runtimes } => Ok(Inventory {
            agent_pid,
            runtimes,
        }),
        Response::Error { message } => bail!("{message}"),
        _ => bail!("Unexpected inventory response"),
    }
}

enum ObserverSource {
    Local,
    #[cfg(target_os = "macos")]
    History(HistoryRoute),
}

#[derive(Clone)]
struct UpgradeSource {
    observer: Weak<View>,
    owner: Arc<ObserverSource>,
    #[cfg(target_os = "macos")]
    admission: Option<Arc<installed_services::FreshAction>>,
}

impl UpgradeSource {
    fn current(&self, views: &Views) -> Result<Arc<View>> {
        let observer = self
            .observer
            .upgrade()
            .filter(|view| view.observer_ready(views))
            .context("Terminal observer is no longer current")?;
        let id = observer.terminal.view_id;
        ensure!(
            views
                .live
                .get(&id)
                .is_some_and(|view| Arc::ptr_eq(view, &observer))
                && views
                    .observers
                    .get(&id)
                    .is_some_and(|owner| Arc::ptr_eq(owner, &self.owner)),
            "Terminal observer is no longer current"
        );
        Ok(observer)
    }

    fn current_for_candidate(
        &self,
        views: &Views,
        runtime_id: Uuid,
        view_id: Uuid,
    ) -> Result<Arc<View>> {
        let observer = self.current(views)?;
        ensure!(
            views
                .writer_candidates
                .get(&runtime_id)
                .is_some_and(|candidate| candidate.view_id == view_id),
            "Terminal candidate is no longer current"
        );
        Ok(observer)
    }
}

enum AttachmentSource {
    Observer(Arc<ObserverSource>),
    Upgrade(UpgradeSource),
}

impl AttachmentSource {
    fn owner(&self) -> &Arc<ObserverSource> {
        match self {
            Self::Observer(owner) => owner,
            Self::Upgrade(source) => &source.owner,
        }
    }

    fn upgrade(&self) -> Option<&UpgradeSource> {
        match self {
            Self::Observer(_) => None,
            Self::Upgrade(source) => Some(source),
        }
    }
}

#[derive(Clone)]
struct RestoredWriter {
    source: Arc<ObserverSource>,
    upgrade: Option<UpgradeSource>,
    committed_grid: CommittedGeometry,
    acknowledged_grid: Option<CommittedGeometry>,
    confirming: bool,
    confirmed: bool,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Serialize)]
struct InstalledViewWitness<'a> {
    schema: u32,
    app_pid: u32,
    client_pid: u32,
    terminal: &'a TerminalView,
    owner_directory: &'a Path,
    control: Option<InstalledControlWitness>,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Serialize)]
struct InstalledControlWitness {
    epoch: Option<ResizeEpoch>,
    committed: CommittedGeometry,
    acknowledged_grid: Option<CommittedGeometry>,
    writable: Option<bool>,
    restored_writer: bool,
    lease: Option<InstalledLeaseWitness>,
}

#[cfg(any(target_os = "macos", test))]
#[derive(Serialize)]
struct InstalledLeaseWitness {
    epoch: ResizeEpoch,
    incarnation: Uuid,
    remaining_us: u64,
}

#[cfg(target_os = "macos")]
#[inline(never)]
#[unsafe(no_mangle)]
extern "C" fn w3_installed_view_witness(snapshot_json: *const u8) {
    std::hint::black_box(snapshot_json);
}

impl RestoredWriter {
    fn acknowledges(&self, grid: CommittedGeometry) -> bool {
        self.committed_grid == grid && self.acknowledged_grid == Some(grid)
    }

    fn check_grid(&self, current: CommittedGeometry, client_size: TerminalSize) -> Result<()> {
        let acknowledged = self
            .acknowledged_grid
            .context("Terminal grid acknowledgement required")?;
        ensure!(
            self.acknowledges(current) && acknowledged.size == client_size,
            "Terminal grid changed"
        );
        Ok(())
    }
}

impl Views {
    #[cfg(any(target_os = "macos", test))]
    fn installed_view_witness<'a>(
        &'a self,
        reading: &View,
        terminal: &TerminalView,
        output: &Output,
        chunk: &Chunk,
        publishing_authority: bool,
        now: Instant,
    ) -> Option<InstalledViewWitness<'a>> {
        let view = self.live.get(&terminal.view_id)?;
        if !std::ptr::eq(view.as_ref(), reading)
            || view.closed()
            || view.terminal != *terminal
            || output.status.terminal != view.terminal
        {
            return None;
        }
        let control = (view.reader_state.load(Ordering::Acquire) == RESUME
            && !publishing_authority
            && !chunk.closed
            && chunk.geometry.is_none()
            && chunk.paste_admission.is_none()
            && chunk.paste_completion.is_none()
            && output.pending.is_none()
            && output.drain_started.is_none()
            && output.applied_revision == output.status.committed.revision)
            .then(|| {
                let committed = output.status.committed;
                let restored = self.restored_writers.get(&terminal.view_id);
                let acknowledged_grid = (output.renderer_id.is_some()
                    && restored.is_none_or(|writer| writer.acknowledges(committed)))
                .then_some(committed);
                let current = self.control_samples.get(&terminal.view_id);
                let live_lease = current
                    .and_then(|sample| sample.lease.as_ref())
                    .filter(|lease| lease.deadline > now);
                let eligible = current.is_none_or(|sample| sample.paste_admission.is_none())
                    && restored.is_none_or(|writer| {
                        writer.upgrade.is_none()
                            && self
                                .writer_candidates
                                .get(&terminal.target.runtime_id)
                                .is_none_or(|candidate| candidate.view_id != terminal.view_id)
                    });
                let lease = live_lease.and_then(|lease| {
                    if !eligible
                        || lease.pending_paste.is_some()
                        || lease.epoch.agent != terminal.agent_epoch
                        || lease.epoch.owner.is_nil()
                        || Some(lease.epoch) != output.status.epoch
                        || !chunk.writable
                        || chunk.paste_incarnation != Some(lease.incarnation)
                        || lease.incarnation.is_nil()
                        || acknowledged_grid.is_none()
                    {
                        return None;
                    }
                    let remaining_us =
                        u64::try_from(lease.deadline.checked_duration_since(now)?.as_micros())
                            .ok()?;
                    (remaining_us > 0).then_some(InstalledLeaseWitness {
                        epoch: lease.epoch,
                        incarnation: lease.incarnation,
                        remaining_us,
                    })
                });
                InstalledControlWitness {
                    epoch: output.status.epoch,
                    committed,
                    acknowledged_grid,
                    restored_writer: restored.is_some(),
                    writable: if lease.is_some() {
                        Some(true)
                    } else if eligible && live_lease.is_none() && !chunk.writable {
                        Some(false)
                    } else {
                        None
                    },
                    lease,
                }
            });
        Some(InstalledViewWitness {
            schema: 1,
            app_pid: std::process::id(),
            client_pid: view.client_pid,
            terminal: &view.terminal,
            owner_directory: &view.directory,
            control,
        })
    }

    fn check_upgrade_writer(
        &mut self,
        view: &View,
        expected: TerminalInventoryBinding,
        snapshot: &RestoredWriter,
    ) -> Result<Arc<View>> {
        let id = view.terminal.view_id;
        self.restored_writers
            .get(&id)
            .filter(|writer| writer.upgrade.is_some())
            .context("Terminal candidate cannot confirm writer control")?;
        let current = self
            .live
            .get(&id)
            .is_some_and(|view_ref| std::ptr::eq(view_ref.as_ref(), view) && !view.closed());
        let observer = snapshot
            .upgrade
            .as_ref()
            .context("Terminal observer upgrade required")?
            .current(self);
        if observer.is_err()
            || !current
            || !self
                .writer_candidates
                .get(&view.terminal.target.runtime_id)
                .is_some_and(|candidate| {
                    candidate.view_id == id
                        && candidate
                            .proof
                            .is_some_and(|(_, expires)| expires > Instant::now())
                })
        {
            if current {
                view.retire_locked(self, Retirement::Failed);
            }
            bail!("Terminal observer or candidate is no longer current");
        }
        self.writer_candidate(&view.terminal, expected)?;
        ensure!(
            snapshot
                .acknowledged_grid
                .is_some_and(|grid| view.acknowledged_grid_is_current(self, grid)),
            "Terminal grid acknowledgement changed"
        );
        observer
    }
}

#[cfg(target_os = "macos")]
struct HistoryRoute {
    source_id: Uuid,
    binding: TerminalInventoryBinding,
    pin: Box<remote_sessions_host::w1_history::Route>,
}

#[cfg(target_os = "macos")]
#[derive(Deserialize)]
struct HistoryPinIdentity {
    proof: HistoryPinProof,
}

#[cfg(target_os = "macos")]
#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum HistoryPinProof {
    W1 {
        source_id: Uuid,
        source: HistoryPinOwner,
        attempt: HistoryPinAttempt,
    },
}

#[cfg(target_os = "macos")]
#[derive(Deserialize)]
struct HistoryPinOwner {
    agent_pid: u32,
}

#[cfg(target_os = "macos")]
#[derive(Deserialize)]
struct HistoryPinAttempt {
    session_id: Uuid,
    operation_id: Uuid,
    workspace_id: Uuid,
}

#[cfg(target_os = "macos")]
impl HistoryRoute {
    fn new(session_id: Uuid, pin: Box<remote_sessions_host::w1_history::Route>) -> Result<Self> {
        // @contract: Read observer ownership from the native catalog route.
        let wire = encode_local_observation(pin.as_ref())?;
        let identity: HistoryPinIdentity =
            remote_sessions_host::decode_local_fixture(wire.as_bytes())?;
        let HistoryPinProof::W1 {
            source_id,
            source,
            attempt,
        } = identity.proof;
        ensure!(
            !source_id.is_nil() && attempt.session_id == session_id,
            "Original W1 source unavailable"
        );
        Ok(Self {
            source_id,
            pin,
            binding: TerminalInventoryBinding {
                agent_pid: source.agent_pid,
                session_id: attempt.session_id,
                operation_id: Some(attempt.operation_id),
                workspace_id: Some(attempt.workspace_id),
            },
        })
    }

    async fn open_current(
        &self,
        installed: &installed_services::InstalledServices,
        runtime_id: Uuid,
        view_id: Uuid,
        check_current: impl Fn() -> Result<()>,
    ) -> Result<(PathBuf, PathBuf, TerminalStatus)> {
        check_current()?;
        let action = installed
            .fresh_action()
            .await
            .map_err(|issue| anyhow::anyhow!("Installed W1 History unavailable ({issue:?})"))?;
        self.open_admitted(installed, &action, runtime_id, view_id, check_current)
            .await
    }

    async fn open_admitted(
        &self,
        installed: &installed_services::InstalledServices,
        action: &installed_services::FreshAction,
        runtime_id: Uuid,
        view_id: Uuid,
        check_current: impl Fn() -> Result<()>,
    ) -> Result<(PathBuf, PathBuf, TerminalStatus)> {
        check_current()?;
        self.pin
            .open_checked(view_id, async || {
                installed
                    .check_history_open(
                        action,
                        &self.pin,
                        self.binding.session_id,
                        runtime_id,
                        check_current,
                    )
                    .await
            })
            .await
    }
}

enum AttachmentMode {
    Ordinary,
    Observer,
    Candidate,
    Restore(TerminalRestoration),
}

impl AttachmentMode {
    fn is_candidate(&self) -> bool {
        matches!(self, Self::Candidate | Self::Restore(_))
    }

    fn check_opened(&self, opened: &TerminalView) -> Result<()> {
        if let Self::Restore(expected) = self {
            expected.check_target(opened)?;
        }
        Ok(())
    }

    async fn prepare_control(
        &self,
        view: &View,
        proof: &TerminalStatus,
    ) -> Result<Option<TerminalInventoryBinding>> {
        if !self.is_candidate() {
            return Ok(None);
        }
        self.check_opened(&proof.terminal)?;
        ensure!(
            view.terminal == proof.terminal,
            "Terminal attachment identity changed"
        );
        let current = inventory(&view.views, &view.directory).await?;
        let binding = TerminalInventoryBinding::current(&proof.terminal, &current)?;
        if let Self::Restore(expected) = self {
            expected.check_inventory(binding)?;
        }
        Ok(Some(binding))
    }
}

enum StatusFailure {
    Changed,
    Unavailable(anyhow::Error),
}

enum IssuedGridDrain<'a> {
    History(
        TerminalInventoryBinding,
        tokio::sync::MutexGuard<'a, Control>,
    ),
    Observer,
}

impl StatusFailure {
    fn into_error(self) -> anyhow::Error {
        match self {
            Self::Changed => anyhow::anyhow!("Terminal attachment identity changed"),
            Self::Unavailable(error) => error,
        }
    }
}

async fn status_reply(view: &View) -> Result<TerminalStatus, StatusFailure> {
    match view
        .agent_request(&Request::TerminalStatus {
            terminal: view.terminal.clone(),
        })
        .await
        .map_err(StatusFailure::Unavailable)?
    {
        Response::TerminalStatus { status } if status.terminal == view.terminal => {
            if let Some(registry) = view.views.upgrade() {
                registry.lock().unwrap().record_committed_grid(&status);
            }
            Ok(status)
        }
        Response::TerminalStatus { .. } | Response::TerminalChanged {} => {
            Err(StatusFailure::Changed)
        }
        _ => Err(StatusFailure::Unavailable(anyhow::anyhow!(
            "Розмір термінала недоступний"
        ))),
    }
}

async fn preissuance_status(
    view: &View,
    remaining: Option<Duration>,
) -> Result<Result<TerminalStatus, StatusFailure>> {
    let observer = view.views.upgrade().is_some_and(|registry| {
        let views = registry.lock().unwrap();
        let id = view.terminal.view_id;
        views.can_drain_observer(&id)
            && views
                .live
                .get(&id)
                .is_some_and(|registered| std::ptr::eq(registered.as_ref(), view))
    });
    let wait = match (observer, remaining) {
        (true, Some(time)) => time.min(STATUS_REFRESH_INTERVAL),
        (true, None) => return Ok(status_reply(view).await),
        (false, Some(time)) => time,
        (false, None) => return Ok(status_reply(view).await),
    };
    match tokio::time::timeout(wait, status_reply(view)).await {
        Ok(reply) => Ok(reply),
        Err(error) if observer => Ok(Err(StatusFailure::Unavailable(error.into()))),
        Err(_) => bail!(DRAIN_TIMEOUT_ERROR),
    }
}

fn arbitrate_status(
    views: &mut Views,
    view: &View,
    reply: &Result<TerminalStatus, StatusFailure>,
) -> Result<Option<TerminalClosure>> {
    let id = view.terminal.view_id;
    ensure!(
        views
            .readable_view(&id)
            .is_some_and(|registered| std::ptr::eq(registered.as_ref(), view)),
        "View detached"
    );
    views.expire_eof(id, Instant::now());
    let closure = view.drain_closure();
    ensure!(!view.closed() || closure.is_some(), "View detached");
    let changed = matches!(reply, Err(StatusFailure::Changed));
    let reader = view.reader_state.load(Ordering::Acquire);
    if changed {
        view.retire_locked(views, Retirement::Failed);
    } else if closure.is_none() && reader != EXIT_DRAIN && (reply.is_err() || reader == PAUSE_EOF) {
        let deadline = match reader {
            RESUME => Some(Instant::now() + DRAIN_TIMEOUT),
            DRAIN | PAUSE | PAUSE_EOF => views.pending_grid_deadlines.get(&id).copied(),
            _ => None,
        }
        .filter(|_| views.can_drain_observer(&id));
        if let Some(deadline) = deadline {
            if reader == PAUSE_EOF {
                // EOF already stopped the producer within the original grid budget.
                view.reader_state.store(EXIT_DRAIN, Ordering::Release);
                view.retire_locked(views, Retirement::Eof);
                return Ok(view.drain_closure());
            }
            // @invariant: A racing PTY boundary shares the drain deadline.
            view.reader_state.store(EXIT_DRAIN, Ordering::Release);
            view.bound_observer_drain(views, deadline);
        } else if matches!(reader, PAUSE | PAUSE_EOF | CHECK_EXIT)
            && view.drain_revision.load(Ordering::Relaxed) != 0
            && views.can_drain_observer(&id)
        {
            // An issued grid still needs its exact renderer acknowledgement.
            // Keep the boundary and fence mutations if status vanishes first.
            if reader == PAUSE {
                view.reader_state.store(CHECK_EXIT, Ordering::Release);
            }
        } else if !(matches!(reader, PAUSE | PAUSE_EOF | CHECK_EXIT)
            && views.history_bindings.contains_key(&id))
        {
            view.retire_locked(views, Retirement::Failed);
        }
    }
    Ok(closure.filter(|_| !changed))
}

async fn observable_status(view: &View) -> Result<TerminalStatus> {
    ensure!(!view.closed() && !view.output_only(), "View detached");
    let reply = status_reply(view).await;
    let registry = view.views.upgrade().context("View detached")?;
    let mut views = registry.lock().unwrap();
    let closure = arbitrate_status(&mut views, view, &reply)?;
    let status = reply.map_err(StatusFailure::into_error)?;
    ensure!(closure.is_none() && !view.output_only(), "View detached");
    Ok(status)
}

async fn corroborate_observer_grid(view: &View) -> Result<()> {
    observable_status(view).await?;
    if let Err(error) = client_grid(view).await {
        let reply = if error.is::<AttachmentIdentityChanged>() {
            Err(StatusFailure::Changed)
        } else {
            Err(StatusFailure::Unavailable(error))
        };
        let registry = view.views.upgrade().context("View detached")?;
        arbitrate_status(&mut registry.lock().unwrap(), view, &reply)?;
        return reply.map(|_| ()).map_err(StatusFailure::into_error);
    }
    Ok(())
}

async fn terminal_status(view: &View) -> Result<TerminalStatus> {
    let reply = status_reply(view).await;
    if matches!(reply, Err(StatusFailure::Changed)) {
        view.retire(Retirement::Failed);
    }
    reply.map_err(StatusFailure::into_error)
}

fn drain_budget(started: Option<Instant>, now: Instant) -> Result<Option<Duration>> {
    let remaining = started.map(|start| (start + DRAIN_TIMEOUT).saturating_duration_since(now));
    ensure!(
        remaining.is_none_or(|time| !time.is_zero()),
        DRAIN_TIMEOUT_ERROR
    );
    Ok(remaining)
}

async fn confirm_issued_grid_exit(
    view: &View,
    binding: TerminalInventoryBinding,
    budget: Duration,
) -> Result<(), StatusFailure> {
    let (Some(operation_id), Some(workspace_id)) = (binding.operation_id, binding.workspace_id)
    else {
        return Err(StatusFailure::Unavailable(anyhow::anyhow!(
            "Missing exact History identity"
        )));
    };
    let budget_ms = budget.as_millis() as u64;
    if budget_ms == 0 {
        return Err(StatusFailure::Unavailable(anyhow::anyhow!(
            DRAIN_TIMEOUT_ERROR
        )));
    }
    let session_id = binding.session_id;
    let request = Request::ExactHistoryExit {
        terminal: view.terminal.clone(),
        session_id,
        operation_id,
        workspace_id,
        budget_ms,
    };
    let reply = tokio::time::timeout(budget, view.agent_request(&request))
        .await
        .map_err(|error| StatusFailure::Unavailable(error.into()))?;
    classify_history_exit(view, session_id, operation_id, workspace_id, reply)
}

fn classify_history_exit(
    view: &View,
    session_id: Uuid,
    operation_id: Uuid,
    workspace_id: Uuid,
    reply: Result<Response>,
) -> Result<(), StatusFailure> {
    match reply.map_err(StatusFailure::Unavailable)? {
        Response::ExactHistoryExit {
            terminal,
            session_id: session,
            operation_id: operation,
            workspace_id: workspace,
            stop_operation,
        } if terminal == view.terminal
            && session == session_id
            && operation == operation_id
            && workspace == workspace_id
            && stop_operation.is_none_or(|stop| {
                stop.operation.session_id == session_id
                    && stop.operation.runtime_id == terminal.target.runtime_id
                    && !stop.operation.mutation_id.is_nil()
            }) =>
        {
            Ok(())
        }
        Response::TerminalChanged {} | Response::ExactHistoryExit { .. } => {
            Err(StatusFailure::Changed)
        }
        _ => Err(StatusFailure::Unavailable(anyhow::anyhow!(
            "Exact terminal History exit unavailable"
        ))),
    }
}

async fn prepare_unissued_drain(
    view: &View,
    output: &mut Output,
    now: &impl Fn() -> Instant,
) -> Result<()> {
    if !matches!(&output.pending, None | Some(GridBarrier::Successor(_)))
        || output.drain_started.is_none()
        || !(view.reader_state.load(Ordering::Acquire) == EXIT_DRAIN
            || view.drain_closure().is_some())
    {
        return Ok(());
    }

    output.pending = Some(GridBarrier::HistoricalDrain);
    let registry = view.views.upgrade().context("View detached")?;
    let binding = registry
        .lock()
        .unwrap()
        .history_bindings
        .get(&view.terminal.view_id)
        .copied();
    if let Some(binding) = binding
        && let (Some(operation_id), Some(workspace_id)) =
            (binding.operation_id, binding.workspace_id)
    {
        let probe_budget =
            (output.drain_started.unwrap() + DRAIN_TIMEOUT).saturating_duration_since(now()) / 4;
        let budget_ms = probe_budget.as_millis() as u64;
        if budget_ms != 0 {
            let request = Request::ExactHistoryExit {
                terminal: view.terminal.clone(),
                session_id: binding.session_id,
                operation_id,
                workspace_id,
                budget_ms,
            };
            // @invariant: The PTY owns closure when status proof is absent.
            if let Ok(reply) =
                tokio::time::timeout(probe_budget, view.agent_request(&request)).await
                && matches!(
                    classify_history_exit(
                        view,
                        binding.session_id,
                        operation_id,
                        workspace_id,
                        reply
                    ),
                    Err(StatusFailure::Changed)
                )
            {
                let mut views = registry.lock().unwrap();
                arbitrate_status(&mut views, view, &Err(StatusFailure::Changed))?;
                return Err(StatusFailure::Changed.into_error());
            }
        }
    }
    Ok(())
}

#[derive(Debug)]
struct AttachmentDisappeared;

impl std::fmt::Display for AttachmentDisappeared {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Exact tmux attachment client unavailable")
    }
}

impl std::error::Error for AttachmentDisappeared {}

#[derive(Debug)]
struct AttachmentIdentityChanged;

impl std::fmt::Display for AttachmentIdentityChanged {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Terminal attachment identity changed")
    }
}

impl std::error::Error for AttachmentIdentityChanged {}

async fn view_command(view: &View, args: &[&str]) -> Result<String> {
    let socket = view.directory.join("tmux.sock");
    let output = tokio::time::timeout(
        Duration::from_millis(400),
        tokio::process::Command::new(&view.tmux)
            .args(["-N", "-S"])
            .arg(&socket)
            .args(args)
            .env_remove("TMUX")
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .output(),
    )
    .await??;
    if output.status.code() == Some(1) && output.stdout.is_empty() {
        let diagnostic = String::from_utf8_lossy(&output.stderr);
        let missing_target = match args {
            ["list-clients", "-t", session, ..] => format!("can't find session: {session}"),
            ["refresh-client", "-t", tty] => format!("can't find client: {tty}"),
            _ => bail!("Attachment client unavailable"),
        };
        if diagnostic.trim_end() == missing_target
            || diagnostic.trim_end() == format!("no server running on {}", socket.display())
        {
            return Err(AttachmentDisappeared.into());
        }
    }
    ensure!(
        output.status.success() && output.stdout.len() <= 65_536,
        "Attachment client unavailable"
    );
    Ok(String::from_utf8(output.stdout)?)
}

async fn client_grid(view: &View) -> Result<GridSample> {
    let target = &view.terminal.target;
    #[cfg(test)]
    let fixture_rows = view.views.upgrade().and_then(|registry| {
        let views = registry.lock().unwrap();
        let (id, rows) = views.client_grid_fixture.as_ref()?;
        (*id == view.terminal.view_id).then(|| rows.clone())
    });
    #[cfg(not(test))]
    let fixture_rows = None;
    let rows = match fixture_rows {
        Some(rows) => rows,
        None => view_command(view, &[
            "list-clients", "-t", &target.session, "-F",
            "#{client_pid}|#{client_tty}|#{session_id}|#{window_id}|#{pane_id}|#{@rs_create_generation}|#{client_flags}|#{client_width}|#{client_height}",
        ]).await?,
    };
    let pid = view.client_pid.to_string();
    let generation = target.generation.to_string();
    let mut grid = None;
    for line in rows.lines() {
        let fields: Vec<_> = line.split('|').collect();
        let [
            candidate,
            tty,
            session,
            window,
            pane,
            server,
            flags,
            cols,
            rows,
        ] = fields.as_slice()
        else {
            bail!("Invalid attachment client observation");
        };
        let same_pid = *candidate == pid.as_str();
        let same_tty = Path::new(*tty) == view.tty.as_path();
        if !same_pid && !same_tty {
            continue;
        }
        ensure!(
            same_pid
                && same_tty
                && *session == target.session.as_str()
                && *window == target.window.as_str()
                && *pane == target.pane.as_str()
                && *server == generation.as_str()
                && flags.split(',').any(|flag| flag == "ignore-size"),
            AttachmentIdentityChanged
        );
        ensure!(grid.is_none(), "Ambiguous attachment client");
        grid = Some((*cols, *rows));
    }
    let (cols, rows) = grid.ok_or(AttachmentDisappeared)?;
    let size = TerminalSize {
        cols: cols.parse()?,
        rows: rows.parse()?,
    };
    ensure!(size.supported(), "Invalid tmux client grid");
    Ok(GridSample {
        size,
        sampled_at_us: sample_clock()?,
    })
}

async fn prove_attachment(view: &View, opened: &TerminalStatus) -> Result<TerminalStatus> {
    ensure!(
        view.client_pid != 0,
        "Attachment client identity unavailable"
    );
    tokio::time::timeout(ATTACH_PROOF_TIMEOUT, async {
        loop {
            if let Ok(grid) = client_grid(view).await
                && grid.size == opened.committed.size
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        let status = terminal_status(view).await?;
        ensure!(
            status.committed == opened.committed,
            "Terminal geometry changed during attachment proof"
        );
        ensure!(
            client_grid(view).await?.size == status.committed.size,
            "Attachment client grid changed during proof"
        );
        Ok(status)
    })
    .await
    .context("Terminal attachment proof timed out")?
}

async fn prepare_grid(
    view: &View,
    status: TerminalStatus,
    drain_observer: bool,
) -> Result<GeometryEvent> {
    let size = status.committed.size;
    let bridge_pty = {
        let registry = view.views.upgrade().context("View detached")?;
        let views = registry.lock().unwrap();
        ensure!(
            !view.closed()
                && !view.output_only()
                && views
                    .live
                    .get(&view.terminal.view_id)
                    .is_some_and(|registered| std::ptr::eq(registered.as_ref(), view)),
            "View detached"
        );
        let master = view
            .master
            .lock()
            .map_err(|_| anyhow::anyhow!("Native PTY unavailable"))?;
        let master = master.as_ref().context("View detached")?;
        master.resize(pty_size(size))?;
        sample_master(master.as_ref())?
    };
    ensure!(
        bridge_pty.size == size,
        "Native PTY resize was not observed"
    );
    let client = tokio::time::timeout(Duration::from_millis(800), async {
        loop {
            match client_grid(view).await {
                Ok(sample) if sample.size == size => return Ok(sample),
                Err(error)
                    if error.is::<AttachmentIdentityChanged>()
                        || (drain_observer && error.is::<AttachmentDisappeared>()) =>
                {
                    return Err(error);
                }
                _ => {}
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .context("Tmux client resize was not observed")??;
    Ok(GeometryEvent {
        status,
        bridge_pty,
        client,
    })
}

fn newer_geometry(issued: &TerminalStatus, current: &TerminalStatus) -> Result<bool> {
    ensure!(
        current.terminal == issued.terminal,
        "Terminal attachment identity changed"
    );
    if current.committed.revision > issued.committed.revision {
        return Ok(true);
    }
    ensure!(
        current.committed == issued.committed,
        "Terminal geometry boundary was superseded"
    );
    Ok(false)
}

async fn redraw_view(
    view: &View,
    boundary: &GeometryEvent,
    current: TerminalStatus,
) -> Result<(GeometryEvent, Option<GridBarrier>)> {
    let superseded = newer_geometry(&boundary.status, &current)?;
    ensure!(
        boundary.status.committed.size.supported() && current.committed.size.supported(),
        "Attachment grid changed"
    );
    let (status, pending) = if superseded {
        (
            boundary.status.clone(),
            Some(GridBarrier::Successor(current)),
        )
    } else if boundary.status.epoch != current.epoch {
        (
            boundary.status.clone(),
            Some(GridBarrier::PublishAuthority(current)),
        )
    } else {
        (current, None)
    };
    let (bridge_pty, _tty_guard) = {
        let master = view
            .master
            .lock()
            .map_err(|_| anyhow::anyhow!("Native PTY unavailable"))?;
        let master = master.as_ref().context("View detached")?;
        let fd = master
            .as_raw_fd()
            .context("Attachment PTY descriptor unavailable")?;
        let pinned = unsafe { BorrowedFd::borrow_raw(fd) }.try_clone_to_owned()?;
        (sample_master(master.as_ref())?, pinned)
    };
    let size = status.committed.size;
    ensure!(bridge_pty.size == size, "Attachment grid changed");
    let client = client_grid(view).await?;
    ensure!(
        !view.closed() && client.size == size,
        "Attachment grid changed"
    );
    if !superseded {
        view_command(
            view,
            &[
                "refresh-client",
                "-t",
                view.tty.to_str().context("Invalid attachment TTY")?,
            ],
        )
        .await?;
    }
    Ok((
        GeometryEvent {
            status,
            bridge_pty,
            client,
        },
        pending,
    ))
}

fn expire_drain(registry: &Mutex<Views>, id: Uuid, revision: u64) {
    let mut views = registry.lock().unwrap();
    if let Some(view) = views.readable_view(&id).cloned()
        && view.drain_revision.load(Ordering::Relaxed) == revision
    {
        view.retire_locked(
            &mut views,
            Retirement::Typed(TerminalClosure::GeometryTimeout),
        );
    }
}

fn arm_drain_timeout(view: &View, deadline: Instant, revision: u64) {
    let active = view.views.clone();
    let id = view.terminal.view_id;
    view.handle.spawn(async move {
        tokio::time::sleep_until(deadline.into()).await;
        if let Some(views) = active.upgrade() {
            expire_drain(&views, id, revision);
        }
    });
}

async fn issue_grid(
    view: &View,
    output: &mut Output,
    status: TerminalStatus,
    remaining: Duration,
    now: &impl Fn() -> Instant,
) -> Result<Option<GeometryEvent>> {
    let output_drain = || {
        view.reader_state.load(Ordering::Acquire) == EXIT_DRAIN || view.drain_closure().is_some()
    };
    let registry = view.views.upgrade().context("View detached")?;
    let eof_at_boundary = |views: &mut Views| -> Result<bool> {
        if view.reader_state.load(Ordering::Acquire) == PAUSE_EOF {
            arbitrate_status(views, view, &Ok(status.clone()))?;
        }
        Ok(output_drain())
    };
    let drain_observer = {
        let mut views = registry.lock().unwrap();
        if eof_at_boundary(&mut views)? {
            return Ok(None);
        }
        ensure!(!view.closed() && !view.output_only(), "View detached");
        views.can_drain_observer(&view.terminal.view_id)
    };
    let prepared = tokio::time::timeout(
        remaining,
        prepare_grid(view, status.clone(), drain_observer),
    )
    .await;
    let mut views = registry.lock().unwrap();
    if matches!(&prepared, Ok(Err(error)) if error.is::<AttachmentIdentityChanged>()) {
        arbitrate_status(&mut views, view, &Err(StatusFailure::Changed))?;
        return Err(AttachmentIdentityChanged.into());
    }
    if eof_at_boundary(&mut views)? {
        return Ok(None);
    }
    drain_budget(output.drain_started, now())?;
    ensure!(!view.closed() && !view.output_only(), "View detached");
    let event = match prepared.context(DRAIN_TIMEOUT_ERROR)? {
        Err(error) if error.is::<AttachmentDisappeared>() => {
            arbitrate_status(&mut views, view, &Err(StatusFailure::Unavailable(error)))?;
            ensure!(output_drain(), "View detached");
            return Ok(None);
        }
        prepared => prepared?,
    };
    views.pending_grid_deadlines.remove(&view.terminal.view_id);
    output.status = event.status.clone();
    output.pending = Some(GridBarrier::Issued(event.clone()));
    Ok(Some(event))
}

async fn poll_output(
    view: &View,
    output: &mut Output,
    now: &impl Fn() -> Instant,
) -> Result<Chunk> {
    let mut chunk = Chunk::empty();
    let reading_at = now();
    if matches!(&output.pending, Some(GridBarrier::HistoricalDrain))
        && output
            .drain_started
            .is_some_and(|start| reading_at >= start + DRAIN_TIMEOUT)
    {
        let registry = view.views.upgrade().context("View detached")?;
        let mut views = registry.lock().unwrap();
        if view.drain_closure().is_none() {
            view.retire_locked(
                &mut views,
                Retirement::Typed(TerminalClosure::GeometryTimeout),
            );
        }
        return output.drain_final_output(view.drain_closure().context(DRAIN_TIMEOUT_ERROR)?);
    }
    let remaining = drain_budget(output.drain_started, reading_at)?;
    let historical = matches!(&output.pending, Some(GridBarrier::HistoricalDrain));
    let refresh = if !historical && !view.output_only() && reading_at >= output.refresh_at {
        Some(preissuance_status(view, remaining).await?)
    } else {
        None
    };
    let draining_at = {
        let registry = view.views.upgrade().context("View detached")?;
        let mut views = registry.lock().unwrap();
        if let Some(status) = refresh {
            let closure = arbitrate_status(&mut views, view, &status)?;
            if closure.is_none() {
                drain_budget(output.drain_started, now())?;
            }
            if view.closed() && closure.is_none() {
                status.map_err(StatusFailure::into_error)?;
                bail!("View detached");
            }
            if closure.is_none() && !view.output_only() {
                let status = status.map_err(StatusFailure::into_error)?;
                ensure!(
                    status.committed.revision >= output.status.committed.revision,
                    "Terminal geometry revision went backwards"
                );
                output.status = status;
                output.refresh_at = now() + STATUS_REFRESH_INTERVAL;
                chunk.status = Some(output.status.clone());
            }
        }
        let draining_at = now();
        if view.drain_closure().is_none()
            && output.status.committed.revision > output.applied_revision
        {
            match view.reader_state.compare_exchange(
                RESUME,
                DRAIN,
                Ordering::AcqRel,
                Ordering::Acquire,
            ) {
                Ok(_) => {
                    output.drain_started = Some(draining_at);
                    views
                        .pending_grid_deadlines
                        .insert(view.terminal.view_id, draining_at + DRAIN_TIMEOUT);
                    let revision = output.status.committed.revision;
                    view.drain_revision.store(revision, Ordering::Relaxed);
                    arm_drain_timeout(view, draining_at + DRAIN_TIMEOUT, revision);
                }
                Err(CLOSE) => bail!(DRAIN_TIMEOUT_ERROR),
                Err(_) => {}
            }
        }
        draining_at
    };
    prepare_unissued_drain(view, output, now).await?;
    if let Some(closure) = view.drain_closure() {
        return output.drain_final_output(closure);
    }
    let poll = Duration::from_millis(150);
    let wait = drain_budget(output.drain_started, draining_at)?
        .unwrap_or(poll)
        .min(poll);
    let event = tokio::select! {
        biased;
        _ = view.retired() => {
            prepare_unissued_drain(view, output, now).await?;
            return output.drain_final_output(view.drain_closure().context("View detached")?);
        }
        event = tokio::time::timeout(wait, output.receiver.recv()) => event,
    };
    prepare_unissued_drain(view, output, now).await?;
    if let Ok(Some(PtyEvent::Bytes(data))) = event {
        if !matches!(&output.pending, Some(GridBarrier::HistoricalDrain))
            && let Err(error) = drain_budget(output.drain_started, now())
        {
            let registry = view.views.upgrade().context("View detached")?;
            let mut views = registry.lock().unwrap();
            if view.drain_closure().is_none() {
                view.retire_locked(
                    &mut views,
                    Retirement::Typed(TerminalClosure::GeometryTimeout),
                );
            }
            if view.drain_closure().is_none() {
                return Err(error);
            }
        }
        // A retired observer still owns bytes dequeued before the deadline check.
        chunk.data = std::mem::take(&mut *data.lock().unwrap());
        return Ok(chunk);
    }
    if let Some(closure) = view.drain_closure() {
        return output.drain_final_output(closure);
    }
    let remaining = drain_budget(output.drain_started, now())?;
    match event {
        Ok(Some(PtyEvent::Bytes(_))) => unreachable!(),
        Ok(Some(PtyEvent::Boundary)) => {
            if view.reader_state.load(Ordering::Acquire) == EXIT_DRAIN
                || view.drain_closure().is_some()
            {
                return Ok(chunk);
            }
            let remaining = remaining.context(DRAIN_TIMEOUT_ERROR)?;
            let status = preissuance_status(view, Some(remaining)).await?;
            let remaining =
                drain_budget(output.drain_started, now())?.context(DRAIN_TIMEOUT_ERROR)?;
            {
                let registry = view.views.upgrade().context("View detached")?;
                arbitrate_status(&mut registry.lock().unwrap(), view, &status)?;
            }
            prepare_unissued_drain(view, output, now).await?;
            if matches!(&output.pending, Some(GridBarrier::HistoricalDrain)) {
                return Ok(chunk);
            }
            let status = status.map_err(StatusFailure::into_error)?;
            ensure!(
                status.committed.revision >= output.status.committed.revision,
                "Terminal geometry revision went backwards"
            );
            chunk.geometry = issue_grid(view, output, status, remaining, now).await?;
            if chunk.geometry.is_none() {
                prepare_unissued_drain(view, output, now).await?;
            }
            chunk.status = None;
        }
        Ok(None) | Err(_) if let Some(closure) = view.drain_closure() => {
            return output.drain_final_output(closure);
        }
        Ok(None) => {
            view.retire(Retirement::ReceiverClosed);
        }
        Err(_) => {}
    }
    Ok(chunk)
}

async fn read_chunk(view: &View, output: &mut Output, now: impl Fn() -> Instant) -> Result<Chunk> {
    prepare_unissued_drain(view, output, &now).await?;
    if let Some(closure) = view.drain_closure() {
        return output.drain_final_output(closure);
    }
    let previous_epoch = output.status.epoch;
    let publishing_authority = matches!(&output.pending, Some(GridBarrier::PublishAuthority(_)));
    let mut chunk = match &output.pending {
        Some(GridBarrier::Successor(successor)) => {
            let successor = successor.clone();
            let remaining =
                drain_budget(output.drain_started, now())?.context(DRAIN_TIMEOUT_ERROR)?;
            let reply = preissuance_status(view, Some(remaining)).await?;
            let remaining =
                drain_budget(output.drain_started, now())?.context(DRAIN_TIMEOUT_ERROR)?;
            {
                let registry = view.views.upgrade().context("View detached")?;
                arbitrate_status(&mut registry.lock().unwrap(), view, &reply)?;
            }
            prepare_unissued_drain(view, output, &now).await?;
            if matches!(&output.pending, Some(GridBarrier::HistoricalDrain)) {
                poll_output(view, output, &now).await?
            } else {
                let current = reply.map_err(StatusFailure::into_error)?;
                newer_geometry(&successor, &current)?;
                if let Some(geometry) = issue_grid(view, output, current, remaining, &now).await? {
                    Chunk {
                        geometry: Some(geometry),
                        ..Chunk::empty()
                    }
                } else {
                    prepare_unissued_drain(view, output, &now).await?;
                    poll_output(view, output, &now).await?
                }
            }
        }
        Some(GridBarrier::Issued(_)) => bail!("Terminal grid acknowledgement required"),
        Some(GridBarrier::PublishAuthority(status)) => {
            output.status = status.clone();
            output.pending = None;
            Chunk {
                status: Some(output.status.clone()),
                ..Chunk::empty()
            }
        }
        Some(GridBarrier::HistoricalDrain) | None => poll_output(view, output, &now).await?,
    };
    let control_sample = view.views.upgrade().and_then(|views| {
        let views = views.lock().unwrap();
        let id = view.terminal.view_id;
        let grid_current = views.restored_writers.get(&id).is_none_or(|writer| {
            output.renderer_id.is_some()
                && output.pending.is_none()
                && output.applied_revision == output.status.committed.revision
                && writer.acknowledges(output.status.committed)
        });
        (!view.closed() && !view.output_only())
            .then(|| {
                views
                    .control_samples
                    .get(&id)
                    .cloned()
                    .map(|sample| (sample, grid_current))
            })
            .flatten()
    });
    if let Some((sample, grid_current)) = control_sample {
        chunk.paste_admission = sample.paste_admission;
        if chunk.paste_admission.is_none()
            && let Some(lease) = sample.lease
        {
            if let Some(gesture) = lease.pending_paste {
                chunk.paste_completion = Some(gesture);
            } else if output.status.terminal == view.terminal
                && Some(lease.epoch) == output.status.epoch
                && lease.deadline > now()
                && !publishing_authority
                && grid_current
                && (chunk.geometry.is_none() || output.status.epoch == previous_epoch)
            {
                chunk.paste_incarnation = Some(lease.incarnation);
            }
        }
    }
    output.writable = chunk.paste_incarnation.is_some();
    chunk.writable = output.writable;
    #[cfg(target_os = "macos")]
    if option_env!("RS_INSTALLED_VIEW_WITNESS") == Some("1")
        && let Some(registry) = view.views.upgrade()
    {
        let views = registry.lock().unwrap();
        let sampled = SystemTime::now();
        if let Some(snapshot) = views.installed_view_witness(
            view,
            &view.terminal,
            output,
            &chunk,
            publishing_authority,
            now(),
        ) && let Ok(timestamp) = sampled.duration_since(UNIX_EPOCH)
            && let Ok(sampled_ns) = u64::try_from(timestamp.as_nanos())
            && let Ok(payload) = encode_local_observation(&(sampled_ns, snapshot))
            && payload.len() < 8191
        {
            let mut payload = payload.into_bytes();
            payload.push(0);
            w3_installed_view_witness(payload.as_ptr());
        }
    }
    Ok(chunk)
}

pub struct DesktopBridge {
    generation: AtomicU64,
    directory: Option<PathBuf>,
    tmux: PathBuf,
    views: Arc<Mutex<Views>>,
    creates: tokio::sync::Mutex<()>,
    #[cfg(target_os = "macos")]
    installed: Option<Arc<installed_services::InstalledServices>>,
    #[cfg(test)]
    startup_gate: Mutex<Option<w1_terminal_tests::ViewGate>>,
    #[cfg(test)]
    grid_completion_gate: Mutex<Option<w1_terminal_tests::ViewGate>>,
}
impl DesktopBridge {
    pub fn new(directory: Option<PathBuf>, tmux: PathBuf) -> Self {
        Self {
            generation: AtomicU64::new(0),
            directory,
            tmux,
            views: Arc::new(Mutex::new(Views::default())),
            creates: tokio::sync::Mutex::new(()),
            #[cfg(target_os = "macos")]
            installed: None,
            #[cfg(test)]
            startup_gate: Mutex::new(None),
            #[cfg(test)]
            grid_completion_gate: Mutex::new(None),
        }
    }
    #[cfg(target_os = "macos")]
    pub fn installed(resources: Option<PathBuf>) -> Self {
        let mut bridge = Self::new(None, PathBuf::new());
        bridge.installed = Some(Arc::new(installed_services::InstalledServices::new(
            resources,
        )));
        bridge
    }

    #[cfg(target_os = "macos")]
    pub async fn service_status(&self) -> installed_services::ServiceStatus {
        match &self.installed {
            Some(installed) => installed.status().await,
            None => installed_services::ServiceStatus::lab(),
        }
    }

    #[cfg(target_os = "macos")]
    pub async fn wifi_owner_listener(&self, request: WifiOwnerRequest) -> Result<WifiOwnerReply> {
        let installed = self
            .installed
            .as_ref()
            .context("Installed Mac agent required")?;
        remote_sessions_host::wifi_owner_request(&installed.paths()?.run, &request).await
    }

    #[cfg(target_os = "macos")]
    pub async fn setup_services(&self) -> installed_services::ServiceStatus {
        match &self.installed {
            Some(installed) => installed.setup().await,
            None => installed_services::ServiceStatus::lab(),
        }
    }

    #[cfg(target_os = "macos")]
    pub async fn repair_agent(&self) -> installed_services::ServiceStatus {
        let _create = self.creates.lock().await;
        match &self.installed {
            Some(installed) => installed.repair().await,
            None => installed_services::ServiceStatus::lab(),
        }
    }

    #[cfg(target_os = "macos")]
    pub async fn require_local_services(&self) -> Result<()> {
        if let Some(installed) = &self.installed {
            ensure!(
                installed.status().await.ready(),
                "Перевірте стан локальних служб і повторіть дію."
            );
        }
        Ok(())
    }

    fn directory(&self) -> Result<&PathBuf> {
        #[cfg(target_os = "macos")]
        if let Some(installed) = &self.installed {
            return Ok(&installed.paths()?.run);
        }
        self.directory
            .as_ref()
            .context("Локальний агент не налаштований. Запустіть desktop lab.")
    }

    fn tmux_path(&self) -> Result<&PathBuf> {
        #[cfg(target_os = "macos")]
        if let Some(installed) = &self.installed {
            return installed.paths()?.tmux();
        }
        Ok(&self.tmux)
    }
    pub async fn pick_workspace(&self, picked: Option<PathBuf>) -> Result<WorkspaceSelection> {
        let Some(path) = picked else {
            return Ok(WorkspaceSelection::Cancelled {});
        };
        let locator = match workspace_locator(&path) {
            Ok(locator) => locator.to_owned(),
            Err(issue) => return Ok(WorkspaceSelection::Blocked { issue }),
        };
        match product_request(
            self.directory()?,
            &ProductRequest::RegisterWorkspace { locator },
        )
        .await?
        {
            ProductResponse::WorkspaceRegistered { workspace } => {
                ensure!(
                    !workspace.workspace_id.is_nil()
                        && !workspace.label.is_empty()
                        && workspace.label.len() <= 4096
                        && !workspace.label.chars().any(char::is_control),
                    "Invalid workspace display metadata"
                );
                Ok(WorkspaceSelection::Selected { workspace })
            }
            ProductResponse::Blocked { issue } => Ok(WorkspaceSelection::Blocked { issue }),
            _ => bail!("Unexpected workspace selection response"),
        }
    }

    pub async fn workspace_readiness(
        &self,
        workspace_id: &str,
        profile: ProviderProfile,
    ) -> Result<WorkspaceReadiness> {
        let Ok(workspace_id) = Uuid::parse_str(workspace_id) else {
            return Ok(WorkspaceReadiness::Blocked {
                issue: ProductIssue::InvalidRequest,
            });
        };
        let request = ProductRequest::WorkspaceReadiness {
            workspace_id,
            profile,
        };
        match product_request(self.directory()?, &request).await? {
            ProductResponse::Ready {} => Ok(WorkspaceReadiness::Ready {}),
            ProductResponse::Blocked { issue } => Ok(WorkspaceReadiness::Blocked { issue }),
            _ => bail!("Unexpected readiness response"),
        }
    }
    pub async fn local_session_product(
        &self,
        request: DesktopSessionRequest,
    ) -> DesktopSessionResponse {
        if matches!(&request, DesktopSessionRequest::History { cursor: Some(value) } if value.len() != 32)
        {
            return DesktopSessionResponse::Blocked {
                issue: ProductIssue::InvalidRequest,
            };
        }
        #[cfg(target_os = "macos")]
        if let Some(installed) = &self.installed
            && matches!(
                &request,
                DesktopSessionRequest::Rename { .. } | DesktopSessionRequest::Stop { .. }
            )
        {
            return installed.fresh_desktop_session(request).await;
        }
        let Ok(directory) = self.directory() else {
            return DesktopSessionResponse::Blocked {
                issue: ProductIssue::CatalogUnconfigured,
            };
        };
        match tokio::time::timeout(
            Duration::from_secs(5),
            product_request(directory, &ProductRequest::DesktopSession { request }),
        )
        .await
        {
            Ok(Ok(ProductResponse::DesktopSession { response })) => response,
            Ok(Ok(ProductResponse::Blocked { issue })) => DesktopSessionResponse::Blocked { issue },
            _ => DesktopSessionResponse::Blocked {
                issue: ProductIssue::CatalogUnavailable,
            },
        }
    }

    #[cfg(target_os = "macos")]
    pub fn supports_w1_history(&self, status: &installed_services::ServiceStatus) -> bool {
        self.installed.is_some() && status.ready()
    }

    #[cfg(target_os = "macos")]
    pub async fn enroll_w1_source(&self, manifest: PathBuf) -> Result<usize> {
        ensure!(
            self.installed.is_some(),
            "W1 enrollment requires installed services"
        );
        self.require_local_services().await?;
        remote_sessions_host::w1_history::enroll_source(self.directory()?, manifest).await
    }

    #[cfg(target_os = "macos")]
    pub async fn attach_history_observer(
        &self,
        runtime_id: &str,
        target: HistoryTarget,
    ) -> Result<Attachment> {
        let installed = self
            .installed
            .as_ref()
            .context("W1 history requires installed services")?;
        let generation = self.generation.load(Ordering::SeqCst);
        let runtime = Uuid::parse_str(runtime_id)?;
        let check_generation = || self.check_generation(generation);
        let action = installed
            .fresh_action()
            .await
            .map_err(|issue| anyhow::anyhow!("Installed W1 History unavailable ({issue:?})"))?;
        check_generation()?;
        let pin = installed
            .resolve_history(&action, target.session_id, runtime, check_generation)
            .await?;
        check_generation()?;
        let route = HistoryRoute::new(target.session_id, pin)?;
        self.attach_view_with_source(
            runtime_id,
            AttachmentMode::Observer,
            Some(AttachmentSource::Observer(Arc::new(
                ObserverSource::History(route),
            ))),
            async |_, view_id, _, source| {
                let Some(ObserverSource::History(route)) =
                    source.map(|source| source.owner().as_ref())
                else {
                    bail!("Original W1 route unavailable");
                };
                route
                    .open_admitted(installed, &action, runtime, view_id, check_generation)
                    .await
            },
        )
        .await
    }

    #[cfg(target_os = "macos")]
    fn check_generation(&self, generation: u64) -> Result<()> {
        ensure!(
            generation == self.generation.load(Ordering::SeqCst),
            "View context changed"
        );
        Ok(())
    }

    pub async fn inventory(&self) -> Result<Inventory> {
        let generation = self.generation.load(Ordering::SeqCst);
        let current = inventory(&Arc::downgrade(&self.views), self.directory()?).await?;
        let mut views = self.views.lock().unwrap();
        if generation == self.generation.load(Ordering::SeqCst) {
            views.latest_inventory = Some(Inventory {
                agent_pid: current.agent_pid,
                runtimes: current.runtimes.clone(),
            });
        }
        Ok(current)
    }
    pub async fn attach(&self, runtime_id: &str) -> Result<Attachment> {
        self.attach_view(runtime_id, AttachmentMode::Ordinary, None)
            .await
    }

    pub async fn attach_observer(&self, runtime_id: &str) -> Result<Attachment> {
        self.attach_view(runtime_id, AttachmentMode::Observer, None)
            .await
    }

    pub async fn prepare_attachment(&self, runtime_id: &str) -> Result<Attachment> {
        self.attach_view(runtime_id, AttachmentMode::Candidate, None)
            .await
    }

    pub async fn restore_attachment(
        &self,
        runtime_id: &str,
        restoration: TerminalRestoration,
    ) -> Result<Attachment> {
        let source = {
            let views = self.views.lock().unwrap();
            match views.observers.get(&restoration.previous.view_id) {
                Some(source) => {
                    ensure!(
                        views
                            .live
                            .get(&restoration.previous.view_id)
                            .is_some_and(|view| {
                                !view.closed()
                                    && !view.output_only()
                                    && !view.release_pending(&views)
                                    && view.terminal == restoration.previous
                            }),
                        "Terminal observer is no longer current"
                    );
                    #[cfg(target_os = "macos")]
                    if let ObserverSource::History(route) = source.as_ref() {
                        ensure!(
                            route.binding.session_id == restoration.session_id,
                            "Original W1 session changed"
                        );
                    }
                    Some(AttachmentSource::Observer(source.clone()))
                }
                None => None,
            }
        };
        self.attach_view(runtime_id, AttachmentMode::Restore(restoration), source)
            .await
    }

    fn admit_observer_upgrade(
        &self,
        runtime_id: &str,
        upgrade: TerminalObserverUpgrade,
    ) -> Result<(TerminalRestoration, UpgradeSource)> {
        let TerminalObserverUpgrade { restoration, owner } = upgrade;
        let previous = &restoration.previous;
        ensure!(
            Uuid::parse_str(runtime_id)? == previous.target.runtime_id,
            "Terminal runtime changed"
        );
        let views = self.views.lock().unwrap();
        let observer = views
            .live
            .get(&previous.view_id)
            .filter(|view| view.observer_ready(&views) && view.terminal == *previous)
            .context("Terminal observer is no longer current")?;
        let registered = views
            .observers
            .get(&previous.view_id)
            .context("Terminal observer is no longer current")?;
        match (registered.as_ref(), owner) {
            (ObserverSource::Local, TerminalObserverOwner::Local) => {}
            #[cfg(target_os = "macos")]
            (ObserverSource::History(route), TerminalObserverOwner::History { source_id })
                if route.source_id == source_id =>
            {
                restoration.check_inventory(route.binding)?
            }
            _ => bail!("Terminal observer owner changed"),
        }
        Ok((
            restoration,
            UpgradeSource {
                observer: Arc::downgrade(observer),
                owner: registered.clone(),
                #[cfg(target_os = "macos")]
                admission: None,
            },
        ))
    }

    pub async fn upgrade_observer(
        &self,
        runtime_id: &str,
        upgrade: TerminalObserverUpgrade,
    ) -> Result<Attachment> {
        let (restoration, source) = self.admit_observer_upgrade(runtime_id, upgrade)?;
        #[cfg(target_os = "macos")]
        let mut source = source;
        if matches!(source.owner.as_ref(), ObserverSource::Local) {
            let observer = source.current(&self.views.lock().unwrap())?;
            let corroborate = async {
                #[cfg(target_os = "macos")]
                let admission = if let Some(installed) = &self.installed {
                    Some(Arc::new(
                        installed
                            .check_local_writer_admission(&observer, Some(restoration.agent_pid))
                            .await?,
                    ))
                } else {
                    None
                };
                ensure!(
                    self.directory()? == &observer.directory && self.tmux_path()? == &observer.tmux,
                    "Terminal observer owner changed"
                );
                source.current(&self.views.lock().unwrap())?;
                let current = inventory(&observer.views, &observer.directory).await?;
                restoration.check_inventory(TerminalInventoryBinding::current(
                    &observer.terminal,
                    &current,
                )?)?;
                source.current(&self.views.lock().unwrap())?;
                observable_status(&observer).await?;
                #[cfg(target_os = "macos")]
                return Ok(admission);
                #[cfg(not(target_os = "macos"))]
                Ok(())
            };
            #[cfg(target_os = "macos")]
            {
                let admission = tokio::select! {
                    biased;
                    _ = observer.retired() => bail!("Terminal observer is no longer current"),
                    result = corroborate => result?,
                };
                source.admission = admission;
            }
            #[cfg(not(target_os = "macos"))]
            tokio::select! {
                biased;
                _ = observer.retired() => bail!("Terminal observer is no longer current"),
                result = corroborate => result?,
            };
        }
        self.attach_view(
            runtime_id,
            AttachmentMode::Restore(restoration),
            Some(AttachmentSource::Upgrade(source)),
        )
        .await
    }

    pub async fn confirm_writer(
        &self,
        terminal: TerminalView,
        expected: TerminalInventoryBinding,
    ) -> Result<()> {
        #[cfg(target_os = "macos")]
        let generation = self.generation.load(Ordering::SeqCst);
        self.confirm_writer_with(
            terminal,
            expected,
            async |view, restored| {
                #[cfg(target_os = "macos")]
                let services = view.writer_service_proof(Some(expected.agent_pid)).await?;
                let check_upgrade = || {
                    restored
                        .filter(|writer| writer.upgrade.is_some())
                        .map(|writer| {
                            self.views
                                .lock()
                                .unwrap()
                                .check_upgrade_writer(view, expected, writer)
                        })
                        .transpose()
                };
                match restored.map(|writer| writer.source.as_ref()) {
                    #[cfg(target_os = "macos")]
                    Some(ObserverSource::History(route)) => {
                        let installed = self
                            .installed
                            .as_ref()
                            .context("W1 history requires installed services")?;
                        let (directory, tmux, status) = route
                            .open_current(
                                installed,
                                view.terminal.target.runtime_id,
                                view.terminal.view_id,
                                || {
                                    self.check_generation(generation)?;
                                    check_upgrade().map(|_| ())
                                },
                            )
                            .await?;
                        ensure!(
                            directory == view.directory
                                && tmux == view.tmux
                                && status.terminal == view.terminal,
                            "Original W1 terminal changed"
                        );
                        check_upgrade()?;
                    }
                    Some(ObserverSource::Local) | None => {}
                }
                let current = inventory(&view.views, &view.directory).await?;
                ensure!(
                    TerminalInventoryBinding::current(&view.terminal, &current)? == expected,
                    "Terminal inventory binding changed"
                );
                check_upgrade()?;
                let grid = client_grid(view).await?;
                let status = terminal_status(view).await?;
                if let Some(writer) = restored {
                    writer.check_grid(status.committed, grid.size)?;
                }
                if let Some(observer) = check_upgrade()? {
                    corroborate_observer_grid(&observer).await?;
                }
                #[cfg(target_os = "macos")]
                {
                    let current = view.writer_service_proof(Some(expected.agent_pid)).await?;
                    ensure!(services == current, "Installed writer admission changed");
                    self.check_generation(generation)?;
                    check_upgrade()?;
                    if let Some(current) = current {
                        let mut views = self.views.lock().unwrap();
                        views.writer_candidate(&view.terminal, expected)?;
                        views
                            .confirmed_services
                            .insert(view.terminal.view_id, current);
                    }
                }
                Ok(())
            },
            async |view, observer, writer, epoch| {
                let grid = client_grid(view).await?;
                let status = terminal_status(view).await?;
                ensure!(
                    status.epoch == Some(epoch),
                    "Fresh terminal control unavailable"
                );
                writer.check_grid(status.committed, grid.size)?;
                corroborate_observer_grid(observer).await?;
                Ok(())
            },
        )
        .await
    }

    async fn confirm_writer_with(
        &self,
        terminal: TerminalView,
        expected: TerminalInventoryBinding,
        corroborate: impl AsyncFnOnce(&View, Option<&RestoredWriter>) -> Result<()>,
        corroborate_grant: impl AsyncFnOnce(&View, &View, &RestoredWriter, ResizeEpoch) -> Result<()>,
    ) -> Result<()> {
        let generation = self.generation.load(Ordering::SeqCst);
        let mut pending_upgrade;
        let (view, expires, restored, observer) = {
            let mut views = self.views.lock().unwrap();
            let view = views
                .live
                .get(&terminal.view_id)
                .filter(|view| view.terminal == terminal)
                .cloned()
                .context("Terminal candidate is no longer current")?;
            let restored = views.restored_writers.get_mut(&terminal.view_id);
            pending_upgrade =
                if let Some(writer) = restored.filter(|writer| writer.upgrade.is_some()) {
                    ensure!(
                        !writer.confirming,
                        "Terminal writer confirmation already in progress"
                    );
                    writer.confirming = true;
                    Some(PendingUpgrade {
                        views: &self.views,
                        runtime_id: terminal.target.runtime_id,
                        view_id: terminal.view_id,
                        admitted: false,
                    })
                } else {
                    None
                };
            let restored = views.restored_writers.get(&terminal.view_id).cloned();
            let observer = restored
                .as_ref()
                .filter(|writer| writer.upgrade.is_some())
                .map(|writer| views.check_upgrade_writer(&view, expected, writer))
                .transpose()?;
            let (_, expires) = views.writer_candidate(&terminal, expected)?;
            (view, expires, restored, observer)
        };
        let proof = tokio::select! {
            biased;
            _ = view.retired() => Err(anyhow::anyhow!("Terminal candidate is no longer current")),
            _ = async {
                if let Some(observer) = &observer {
                    observer.retired().await;
                } else {
                    std::future::pending().await
                }
            } => Err(anyhow::anyhow!("Terminal observer is no longer current")),
            proof = tokio::time::timeout_at(expires.into(), corroborate(&view, restored.as_ref())) => {
                proof.context("Terminal candidate expired").and_then(|result| result)
            }
        };
        if let Some(writer) = restored.as_ref().filter(|writer| writer.upgrade.is_some()) {
            self.views
                .lock()
                .unwrap()
                .check_upgrade_writer(&view, expected, writer)?;
            proof?;
            self.confirm_upgrade_control(&view, expected, writer, expires, corroborate_grant)
                .await?;
            pending_upgrade.as_mut().unwrap().admitted = true;
            start_control_loop(&view, true);
            return Ok(());
        }
        proof?;
        {
            let mut views = self.views.lock().unwrap();
            let (current, _) = views.writer_candidate(&terminal, expected)?;
            ensure!(
                generation == self.generation.load(Ordering::SeqCst) && Arc::ptr_eq(current, &view),
                "Terminal candidate is no longer current"
            );
            if let Some(writer) = &restored {
                ensure!(
                    writer
                        .acknowledged_grid
                        .is_some_and(|grid| { view.acknowledged_grid_is_current(&views, grid) }),
                    "Terminal grid acknowledgement required"
                );
            }
            views.forget_writer_candidate(&terminal);
        }
        if let Some(grid) = restored
            .as_ref()
            .and_then(|writer| writer.acknowledged_grid)
        {
            let granted =
                refresh_control_for_grid(&view, false, Some((grid, expires)), Instant::now).await;
            ensure!(
                granted && !view.closed(),
                "Fresh terminal control unavailable"
            );
        }
        start_control_loop(&view, restored.is_some());
        Ok(())
    }

    async fn confirm_upgrade_control(
        &self,
        view: &View,
        expected: TerminalInventoryBinding,
        writer: &RestoredWriter,
        expires: Instant,
        corroborate_grant: impl AsyncFnOnce(&View, &View, &RestoredWriter, ResizeEpoch) -> Result<()>,
    ) -> Result<()> {
        let mut control = tokio::time::timeout_at(expires.into(), view.control.lock())
            .await
            .context("Terminal candidate expired")?;
        self.views
            .lock()
            .unwrap()
            .check_upgrade_writer(view, expected, writer)?;
        ensure!(
            control.lease.is_none(),
            "Terminal candidate already controls the terminal"
        );
        #[cfg(target_os = "macos")]
        let services = tokio::time::timeout_at(
            expires.into(),
            view.writer_service_proof(Some(expected.agent_pid)),
        )
        .await
        .context("Terminal candidate expired")??;
        self.views
            .lock()
            .unwrap()
            .check_upgrade_writer(view, expected, writer)?;
        let requested_at = Instant::now();
        ensure!(requested_at < expires, "Terminal candidate expired");
        let lease_deadline = requested_at + INPUT_LEASE_TTL;
        let deadline = expires.min(lease_deadline);
        let grant = tokio::time::timeout_at(
            deadline.into(),
            view.agent_request(&Request::AcquireTerminal {
                terminal: view.terminal.clone(),
            }),
        )
        .await;
        let grant = match grant {
            Ok(Ok(Response::TerminalControl { token, epoch })) => Some((token, epoch)),
            Ok(Ok(Response::ControlRecovering { paste_admission })) => {
                view.hold_paste(paste_admission);
                None
            }
            _ => None,
        };
        let current = self
            .views
            .lock()
            .unwrap()
            .check_upgrade_writer(view, expected, writer);
        let proof = match (&current, grant) {
            (Ok(observer), Some((token, epoch)))
                if !token.is_nil()
                    && !epoch.owner.is_nil()
                    && epoch.agent == view.terminal.agent_epoch =>
            {
                tokio::select! {
                    biased;
                    _ = view.retired() => Err(anyhow::anyhow!("Terminal candidate is no longer current")),
                    _ = observer.retired() => Err(anyhow::anyhow!("Terminal observer is no longer current")),
                    proof = tokio::time::timeout_at(deadline.into(), async {
                        corroborate_grant(view, observer, writer, epoch).await?;
                        #[cfg(target_os = "macos")]
                        ensure!(
                            services == view.writer_service_proof(Some(expected.agent_pid)).await?,
                            "Installed writer admission changed"
                        );
                        Ok::<_, anyhow::Error>(())
                    }) => {
                        proof.context("Terminal candidate expired").and_then(|result| result)
                    }
                }
            }
            _ => Err(anyhow::anyhow!("Fresh terminal control unavailable")),
        };
        let admitted = current.and_then(|_| {
            let mut views = self.views.lock().unwrap();
            views
                .check_upgrade_writer(view, expected, writer)
                .and_then(|_| {
                    let id = view.terminal.view_id;
                    proof?;
                    ensure!(
                        Instant::now() < deadline,
                        "Terminal grid or control changed"
                    );
                    let (token, epoch) = grant.context("Fresh terminal control unavailable")?;
                    views.forget_writer_candidate(&view.terminal);
                    let restored = views.restored_writers.get_mut(&id).unwrap();
                    restored.upgrade = None;
                    restored.confirming = false;
                    restored.confirmed = true;
                    control.lease = Some(NativeLease::fresh(token, epoch, lease_deadline));
                    views.paste_holds.remove(&id);
                    views.publish_control(id, &control);
                    Ok(())
                })
        });
        drop(control);
        if admitted.is_err()
            && let Some((token, _)) = grant
        {
            view.release(token).await;
        }
        admitted
    }

    async fn attach_view(
        &self,
        runtime_id: &str,
        mode: AttachmentMode,
        source: Option<AttachmentSource>,
    ) -> Result<Attachment> {
        #[cfg(target_os = "macos")]
        let generation = self.generation.load(Ordering::SeqCst);
        self.attach_view_with_source(
            runtime_id,
            mode,
            source,
            async |runtime_id, view_id, _mode, source| {
                let upgrade = source.and_then(AttachmentSource::upgrade);
                #[cfg(target_os = "macos")]
                if let Some(ObserverSource::History(route)) =
                    source.map(|source| source.owner().as_ref())
                {
                    let installed = self
                        .installed
                        .as_ref()
                        .context("W1 history requires installed services")?;
                    return route
                        .open_current(installed, runtime_id, view_id, || {
                            self.check_generation(generation)?;
                            if let Some(source) = upgrade {
                                source.current_for_candidate(
                                    &self.views.lock().unwrap(),
                                    runtime_id,
                                    view_id,
                                )?;
                            }
                            Ok(())
                        })
                        .await;
                }
                if let Some(source) = upgrade {
                    let observer = source.current_for_candidate(
                        &self.views.lock().unwrap(),
                        runtime_id,
                        view_id,
                    )?;
                    #[cfg(target_os = "macos")]
                    let installed_reply = if let Some(installed) = &self.installed {
                        let admission = source
                            .admission
                            .as_deref()
                            .context("Missing installed observer admission")?;
                        Some(
                            installed
                                .open_local_terminal(admission, runtime_id, view_id, || {
                                    self.check_generation(generation)?;
                                    source.current_for_candidate(
                                        &self.views.lock().unwrap(),
                                        runtime_id,
                                        view_id,
                                    )?;
                                    Ok(())
                                })
                                .await?,
                        )
                    } else {
                        None
                    };
                    #[cfg(not(target_os = "macos"))]
                    let installed_reply: Option<Response> = None;
                    let reply = match installed_reply {
                        Some(reply) => reply,
                        None => {
                            observer
                                .agent_request(&Request::OpenTerminal {
                                    runtime_id,
                                    view_id,
                                })
                                .await?
                        }
                    };
                    let Response::TerminalOpened { status } = reply else {
                        bail!("Attachment not authorized");
                    };
                    return Ok((observer.directory.clone(), observer.tmux.clone(), status));
                }
                #[cfg(target_os = "macos")]
                self.require_local_services().await?;
                let directory = self.directory()?;
                let Response::TerminalOpened { status } = agent_request(
                    &Arc::downgrade(&self.views),
                    directory,
                    &Request::OpenTerminal {
                        runtime_id,
                        view_id,
                    },
                )
                .await?
                else {
                    bail!("Attachment not authorized");
                };
                Ok((directory.clone(), self.tmux_path()?.clone(), status))
            },
        )
        .await
    }

    #[cfg(all(test, target_os = "macos"))]
    async fn attach_view_from(
        &self,
        runtime_id: &str,
        mode: AttachmentMode,
        open: impl AsyncFnOnce(Uuid, Uuid) -> Result<(PathBuf, PathBuf, TerminalStatus)>,
    ) -> Result<Attachment> {
        self.attach_view_with_source(runtime_id, mode, None, async |runtime, view, _, _| {
            open(runtime, view).await
        })
        .await
    }

    async fn attach_view_with_source(
        &self,
        runtime_id: &str,
        mode: AttachmentMode,
        source: Option<AttachmentSource>,
        open: impl AsyncFnOnce(
            Uuid,
            Uuid,
            &AttachmentMode,
            Option<&AttachmentSource>,
        ) -> Result<(PathBuf, PathBuf, TerminalStatus)>,
    ) -> Result<Attachment> {
        let generation = self.generation.load(Ordering::SeqCst);
        let runtime_id = Uuid::parse_str(runtime_id)?;
        let view_id = Uuid::new_v4();
        let upgrade = source.as_ref().and_then(AttachmentSource::upgrade);
        let writer = mode.is_candidate().then_some((runtime_id, view_id));
        let (allocation, observer) = self.reserve_attachment(generation, writer, upgrade)?;
        let mut pending_upgrade = upgrade.map(|_| PendingUpgrade {
            views: &self.views,
            runtime_id,
            view_id,
            admitted: false,
        });
        let opening = open(runtime_id, view_id, &mode, source.as_ref());
        let (directory, tmux, status) = if let Some((source, observer)) =
            upgrade.zip(observer.as_ref())
        {
            let opened = tokio::select! {
                biased;
                _ = observer.retired() => Err(anyhow::anyhow!("Terminal observer is no longer current")),
                result = opening => result,
            }?;
            source.current_for_candidate(&self.views.lock().unwrap(), runtime_id, view_id)?;
            ensure!(
                opened.0 == observer.directory && opened.1 == observer.tmux,
                "Terminal observer owner changed"
            );
            opened
        } else {
            opening.await?
        };
        ensure!(
            status.terminal.target.runtime_id == runtime_id
                && status.terminal.view_id == view_id
                && status.committed.size.supported(),
            "Unexpected terminal attachment"
        );
        mode.check_opened(&status.terminal)?;
        let size = status.committed.size;
        let pair = native_pty_system().openpty(pty_size(size))?;
        ensure!(
            sample_master(pair.master.as_ref())?.size == size,
            "Unexpected attachment PTY grid"
        );
        let tty = pair
            .master
            .tty_name()
            .context("Attachment TTY unavailable")?;
        let fd = pair
            .master
            .as_raw_fd()
            .context("Attachment PTY descriptor unavailable")?;
        set_local_pty_nonblocking(unsafe { BorrowedFd::borrow_raw(fd) })?;
        let mut command = CommandBuilder::new(&tmux);
        command.args(["-N", "-S"]);
        command.arg(directory.join("tmux.sock"));
        command.args([
            "attach-session",
            "-f",
            "ignore-size",
            "-E",
            "-t",
            &status.terminal.target.session,
        ]);
        command.env("TERM", "xterm-256color");
        command.env_remove("TMUX");
        let reader = pair.master.try_clone_reader()?;
        let slot = Arc::downgrade(&allocation);
        let child = AttachmentChild::new(pair.slave.spawn_command(command)?, allocation);
        let client_pid = child.owned.as_ref().unwrap().0.process_id().unwrap_or(0);
        drop(pair.slave);
        let (sender, receiver) = mpsc::channel(OUTPUT_SLOTS);
        let mut view = View {
            terminal: status.terminal.clone(),
            directory: directory.clone(),
            tmux: tmux.clone(),
            client_pid,
            tty,
            control: Arc::new(tokio::sync::Mutex::new(Control { lease: None })),
            resize: tokio::sync::Mutex::new(()),
            master: Mutex::new(Some(pair.master)),
            output: tokio::sync::Mutex::new(Output {
                receiver,
                refresh_at: Instant::now(),
                status: status.clone(),
                applied_revision: status.committed.revision,
                pending: None,
                renderer_id: None,
                drain_started: None,
                writable: false,
            }),
            drain_revision: AtomicU64::new(0),
            reader_state: Arc::new(AtomicU64::new(RESUME)),
            views: Arc::downgrade(&self.views),
            allocation: slot,
            retirement: watch::channel(None).0,
            reading: AtomicBool::new(false),
            handle: tokio::runtime::Handle::current(),
            #[cfg(test)]
            cleanup_confirmations: AtomicU64::new(0),
        };
        let prove = async {
            let status = prove_attachment(&view, &status).await?;
            if let Some(upgrade) = upgrade {
                upgrade.current_for_candidate(&self.views.lock().unwrap(), runtime_id, view_id)?;
            }
            let binding = mode.prepare_control(&view, &status).await?;
            Ok::<_, anyhow::Error>((status, binding))
        };
        let (status, binding) = if let Some(observer) = &observer {
            tokio::select! {
                biased;
                _ = observer.retired() => bail!("Terminal observer is no longer current"),
                result = prove => result?,
            }
        } else {
            prove.await?
        };
        let output = view.output.get_mut();
        output.status = status.clone();
        output.refresh_at = Instant::now() + STATUS_REFRESH_INTERVAL;
        let view = Arc::new(view);
        self.start_attachment(generation, view.clone(), child, reader, sender)?;
        view.trace_pressure("attached");
        #[cfg(test)]
        {
            let gate = self.startup_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.park(view_id).await;
            }
        }
        {
            let mut views = self.views.lock().unwrap();
            let local = source
                .as_ref()
                .is_none_or(|source| matches!(source.owner().as_ref(), ObserverSource::Local));
            if local
                && views.live.contains_key(&view_id)
                && let Some(identity) = binding
                    .or_else(|| {
                        TerminalInventoryBinding::current(
                            &view.terminal,
                            views.latest_inventory.as_ref()?,
                        )
                        .ok()
                    })
                    .filter(|identity| identity.operation_id.is_some())
            {
                views.history_bindings.insert(view_id, identity);
            }
        }
        if let Some(binding) = binding {
            let mut views = self.views.lock().unwrap();
            if let Some(upgrade) = upgrade
                && (view.closed()
                    || upgrade
                        .current_for_candidate(&views, runtime_id, view_id)
                        .is_err())
            {
                bail!("Terminal observer or candidate is no longer current");
            }
            if let (AttachmentMode::Restore(expected), Some(AttachmentSource::Observer(_))) =
                (&mode, &source)
                && !views
                    .live
                    .get(&expected.previous.view_id)
                    .is_some_and(|observer| {
                        !observer.closed() && observer.terminal == expected.previous
                    })
            {
                views.forget_writer_candidate(&view.terminal);
            } else if let Some(candidate) = views.writer_candidates.get_mut(&runtime_id)
                && candidate.view_id == view_id
            {
                candidate.proof = Some((binding, Instant::now() + WRITER_CANDIDATE_TTL));
                if let Some(source) = &source {
                    views.restored_writers.insert(
                        view_id,
                        RestoredWriter {
                            source: source.owner().clone(),
                            upgrade: upgrade.cloned(),
                            committed_grid: status.committed,
                            acknowledged_grid: None,
                            confirming: false,
                            confirmed: false,
                        },
                    );
                }
            }
        } else if matches!(mode, AttachmentMode::Ordinary) {
            start_control(&view);
        } else {
            let mut views = self.views.lock().unwrap();
            if views.live.contains_key(&view_id) {
                views.observers.insert(
                    view_id,
                    source
                        .map(|source| source.owner().clone())
                        .unwrap_or_else(|| Arc::new(ObserverSource::Local)),
                );
            }
        }
        if let Some(pending) = &mut pending_upgrade {
            pending.admitted = true;
        }
        Ok(Attachment {
            view_id: view_id.to_string(),
            cols: size.cols,
            rows: size.rows,
            status,
        })
    }

    fn reserve_attachment(
        &self,
        generation: u64,
        writer: Option<(Uuid, Uuid)>,
        upgrade: Option<&UpgradeSource>,
    ) -> Result<(Arc<Allocation>, Option<Arc<View>>)> {
        let mut views = self.views.lock().unwrap();
        ensure!(
            generation == self.generation.load(Ordering::SeqCst),
            "View context changed"
        );
        let observer = upgrade.map(|source| source.current(&views)).transpose()?;
        if views.allocated.load(Ordering::Relaxed) == VIEW_LIMIT {
            views.reclaim_eof_slot();
        }
        ensure!(
            views.allocated.load(Ordering::Relaxed) < VIEW_LIMIT,
            "At most 8 local views may be attached"
        );
        views.allocated.fetch_add(1, Ordering::Relaxed);
        let allocation = Arc::new(Allocation(views.allocated.clone()));
        if let Some((runtime, view_id)) = writer {
            views
                .writer_candidates
                .retain(|_, candidate| candidate.allocation.strong_count() != 0);
            views.writer_candidates.insert(
                runtime,
                WriterCandidate {
                    view_id,
                    allocation: Arc::downgrade(&allocation),
                    proof: None,
                },
            );
        }
        Ok((allocation, observer))
    }

    #[cfg(test)]
    fn reserve(&self, generation: u64, writer: Option<(Uuid, Uuid)>) -> Result<Arc<Allocation>> {
        self.reserve_attachment(generation, writer, None)
            .map(|(allocation, _)| allocation)
    }

    fn start_attachment(
        &self,
        generation: u64,
        view: Arc<View>,
        child: AttachmentChild,
        reader: Box<dyn Read + Send>,
        sender: mpsc::Sender<PtyEvent>,
    ) -> Result<()> {
        let mut views = self.views.lock().unwrap();
        ensure!(
            generation == self.generation.load(Ordering::SeqCst),
            "View context changed"
        );
        #[cfg(target_os = "macos")]
        if let Some(installed) = &self.installed {
            views.installed.get_or_insert_with(|| installed.clone());
        }
        let producer = view.clone();
        let (start, begin) = std::sync::mpsc::channel();
        let reader = std::thread::Builder::new()
            .spawn(move || {
                if begin.recv().is_ok() {
                    let mut publisher = PtyPublisher::new(sender);
                    read_pty(
                        reader,
                        &producer.reader_state,
                        |event| producer.publish(&mut publisher, event),
                        |reason| producer.retire(reason),
                    );
                }
            })
            .context("Start attachment reader")?;
        views.live.insert(view.terminal.view_id, view.clone());
        let owner = view.clone();
        tokio::task::spawn_blocking(move || supervise(owner, child, Some(reader)));
        let _ = start.send(());
        Ok(())
    }

    fn view(&self, view_id: &str) -> Result<Arc<View>> {
        let view_id = Uuid::parse_str(view_id).context("View detached")?;
        self.views
            .lock()
            .unwrap()
            .live
            .get(&view_id)
            .cloned()
            .context("View detached")
    }

    fn command_view(&self, view_id: &str, command: TerminalCommand) -> Result<Arc<View>> {
        let id = Uuid::parse_str(view_id).context("View detached")?;
        self.views
            .lock()
            .unwrap()
            .live
            .get(&id)
            .cloned()
            .ok_or_else(|| detached(id, command))
    }

    pub fn attachment_pid(&self, view_id: &str) -> Result<u32> {
        Ok(self.view(view_id)?.client_pid)
    }

    #[cfg(debug_assertions)]
    pub fn probe_attachment(&self, view_id: &str) -> Result<AttachmentProbe> {
        let id = Uuid::parse_str(view_id).context("View detached")?;
        let mut views = self.views.lock().unwrap();
        let view = views
            .live
            .get(&id)
            .filter(|view| !view.closed() && view.client_pid != 0)
            .context("Live attachment probe unavailable")?;
        if let Some(probe) = views.attachment_probe(view) {
            return Ok(AttachmentProbe(probe));
        }
        let probe = Arc::new(AttachmentProbeState {
            reader: Arc::downgrade(&view.reader_state),
            snapshot: Mutex::new(AttachmentProbeSnapshot {
                scope: AttachmentProbeScope {
                    view_id: id,
                    pid: view.client_pid,
                    generation: self.generation.load(Ordering::SeqCst),
                },
                retired_at: None,
                full: None,
                reader_exit: None,
                child_reaped: None,
            }),
        });
        views
            .attachment_probes
            .retain(|_, probe| probe.strong_count() != 0);
        views.attachment_probes.insert(id, Arc::downgrade(&probe));
        Ok(AttachmentProbe(probe))
    }

    pub async fn status(&self, view_id: &str) -> Result<TerminalStatus> {
        let view = self.view(view_id)?;
        observable_status(&view).await
    }

    pub async fn read(&self, view_id: &str) -> Result<Chunk> {
        self.read_with_clock(view_id, Instant::now).await
    }

    async fn read_with_clock(&self, view_id: &str, now: impl Fn() -> Instant) -> Result<Chunk> {
        let id = Uuid::parse_str(view_id).context("View detached")?;
        let view = {
            let mut views = self.views.lock().unwrap();
            let at = Instant::now();
            views.prune(at);
            views.expire_eof(id, at);
            let Some(view) = views.readable_view(&id) else {
                let index = views
                    .notices
                    .iter()
                    .position(|notice| notice.view == id)
                    .ok_or_else(|| detached(id, TerminalCommand::TerminalRead))?;
                return Ok(Chunk::closed(views.notices.remove(index).unwrap().closure));
            };
            ensure!(
                !view.reading.swap(true, Ordering::Relaxed),
                "Terminal read already in progress"
            );
            view.clone()
        };
        let pending = PendingRead {
            view: &view,
            views: &self.views,
            finished: false,
        };
        let result = {
            let Ok(mut output) = view.output.try_lock() else {
                return pending.finish(Err(anyhow::anyhow!(
                    "Terminal boundary already in progress"
                )));
            };
            if matches!(output.pending, Some(GridBarrier::Issued(_)))
                && self.views.lock().unwrap().can_drain_observer(&id)
            {
                return pending.finish(Err(anyhow::anyhow!(
                    "Terminal grid acknowledgement required"
                )));
            }
            let mut result = tokio::select! {
                biased;
                _ = view.discarded() => Err(detached(id, TerminalCommand::TerminalRead)),
                result = read_chunk(&view, &mut output, &now) => result,
            };
            if let Err(error) = &result {
                let closure = {
                    let mut views = self.views.lock().unwrap();
                    if view.drain_closure().is_none() {
                        let reason = if error.to_string() == DRAIN_TIMEOUT_ERROR {
                            Retirement::Typed(TerminalClosure::GeometryTimeout)
                        } else {
                            Retirement::Failed
                        };
                        view.retire_locked(&mut views, reason);
                    }
                    view.drain_closure()
                };
                if let Some(closure) = closure {
                    result = prepare_unissued_drain(&view, &mut output, &now)
                        .await
                        .and_then(|()| output.drain_final_output(closure));
                }
            }
            result
        };
        pending.finish(result)
    }

    pub async fn resize(
        &self,
        view_id: &str,
        size: TerminalSize,
        epoch: ResizeEpoch,
        incarnation: Uuid,
    ) -> Result<ResizeResult> {
        ensure!(
            size.supported(),
            "Terminal proposal outside supported range"
        );
        let view = self.view(view_id)?;
        let busy = || ResizeResult::Busy {
            terminal: view.terminal.clone(),
            size,
        };
        let Ok(_pending) = view.resize.try_lock() else {
            return Ok(busy());
        };
        let (token, sequence) = {
            let control = view.control.lock().await;
            ensure!(!view.closed(), "View detached");
            ensure!(
                view.mutation_grid_ready(),
                "Terminal grid acknowledgement required"
            );
            let lease = control.lease.as_ref().context("Керування ще не отримано")?;
            ensure!(
                lease.incarnation == incarnation
                    && lease.epoch == epoch
                    && lease.deadline > Instant::now(),
                "Resize authority changed"
            );
            if lease.pending_paste.is_some() {
                return Ok(busy());
            }
            (lease.token, lease.resize_sequence)
        };
        let reply = view
            .agent_request(&Request::ResizeTerminal {
                terminal: view.terminal.clone(),
                token,
                sequence,
                size,
            })
            .await;
        let committed = {
            let mut views = self.views.lock().unwrap();
            ensure!(
                !view.closed()
                    && !view.output_only()
                    && views
                        .live
                        .get(&view.terminal.view_id)
                        .is_some_and(|live| Arc::ptr_eq(live, &view)),
                "View detached"
            );
            match &reply {
                Ok(Response::Resize {
                    resize: ResizeResult::Committed { admission, status },
                }) if status.terminal == view.terminal
                    && status.epoch == Some(epoch)
                    && status.committed.intent == Some(*admission)
                    && admission.epoch == epoch
                    && !admission.id.is_nil()
                    && status.committed.revision > 0
                    && status.committed.size == size =>
                {
                    // The renderer still has the preceding grid when this reply arrives.
                    views.record_committed_grid(status);
                    Some((*admission, status))
                }
                Ok(Response::Resize {
                    resize:
                        ResizeResult::Busy {
                            terminal,
                            size: refused,
                        },
                }) if *terminal == view.terminal && *refused == size => return Ok(busy()),
                _ => None,
            }
        };
        let mut control = view.control.lock().await;
        ensure!(!view.closed() && !view.output_only(), "View detached");
        let same_lease = |lease: &NativeLease| lease.token == token && lease.epoch == epoch;
        if let Some((admission, status)) = committed {
            if let Some(lease) = control.lease.as_mut().filter(|lease| same_lease(lease)) {
                lease.resize_sequence = sequence
                    .checked_add(1)
                    .context("Resize sequence exhausted")?;
            }
            return Ok(ResizeResult::Committed {
                admission,
                status: status.clone(),
            });
        }
        let pending_paste = control
            .lease
            .as_ref()
            .filter(|lease| same_lease(lease))
            .context("Resize authority changed")?
            .pending_paste
            .is_some();
        match reply {
            Ok(Response::Resize {
                resize: ResizeResult::Uncertain { terminal, intent },
            }) if terminal == view.terminal && intent.epoch == epoch => {
                if pending_paste {
                    control.lease.as_mut().unwrap().deadline = Instant::now();
                } else {
                    control.lease = None;
                }
                view.publish_control(&control);
                Ok(ResizeResult::Uncertain { terminal, intent })
            }
            Ok(Response::Resize {
                resize: ResizeResult::Rejected { terminal, intent },
            }) if terminal == view.terminal && intent.epoch == epoch => {
                if pending_paste {
                    control.lease.as_mut().unwrap().deadline = Instant::now();
                } else {
                    control.lease = None;
                }
                view.publish_control(&control);
                Ok(ResizeResult::Rejected { terminal, intent })
            }
            Ok(Response::Error { message }) => bail!("{message}"),
            _ => {
                if pending_paste {
                    control.lease.as_mut().unwrap().deadline = Instant::now();
                    view.publish_control(&control);
                    bail!("Результат зміни розміру невідомий");
                }
                control.lease = None;
                view.publish_control(&control);
                drop(control);
                view.release(token).await;
                bail!("Результат зміни розміру невідомий");
            }
        }
    }

    pub async fn acknowledge_grid(
        &self,
        view_id: &str,
        acknowledgement: GridAcknowledgement,
    ) -> Result<GeometryEvent> {
        self.acknowledge_grid_with_clock(view_id, acknowledgement, Instant::now)
            .await
    }

    async fn acknowledge_grid_with_clock(
        &self,
        view_id: &str,
        acknowledgement: GridAcknowledgement,
        now: impl Fn() -> Instant,
    ) -> Result<GeometryEvent> {
        let command = TerminalCommand::TerminalAcknowledgeGrid;
        let view = self.command_view(view_id, command)?;
        let detached = || detached(view.terminal.view_id, command);
        let boundary_unavailable = || {
            if view.closed() {
                detached()
            } else {
                anyhow::anyhow!("View detached")
            }
        };
        let mut output = view
            .output
            .try_lock()
            .context("Terminal boundary already in progress")?;
        let Some(GridBarrier::Issued(event)) = &output.pending else {
            ensure!(!view.output_only(), "View detached");
            return self
                .acknowledge_initial_grid(&view, &mut output, acknowledgement)
                .await;
        };
        ensure!(
            !view.closed()
                && event.status.terminal == view.terminal
                && !acknowledgement.renderer_id.is_nil()
                && output
                    .renderer_id
                    .is_none_or(|id| id == acknowledgement.renderer_id)
                && event.status.epoch == acknowledgement.epoch
                && event.status.committed.revision == acknowledgement.revision
                && acknowledgement.size == event.status.committed.size,
            "Terminal renderer acknowledgement is stale or mismatched"
        );
        let retirement_generation = view.drain_revision.load(Ordering::Relaxed);
        let id = view.terminal.view_id;
        let drain_observer = {
            let mut views = self.views.lock().unwrap();
            let admitted =
                views.can_drain_observer(&id) && drain_budget(output.drain_started, now()).is_ok();
            if admitted {
                views.issued_observer_acks.insert(id);
            }
            admitted
        };
        let redraw = async {
            let remaining =
                drain_budget(output.drain_started, now())?.context(DRAIN_TIMEOUT_ERROR)?;
            tokio::time::timeout(remaining, async {
                let unavailable = match preissuance_status(&view, Some(remaining)).await? {
                    Ok(current) if !view.output_only() => {
                        match redraw_view(&view, event, current).await {
                            Ok((event, pending)) => return Ok((event, pending, None)),
                            Err(error) if error.is::<AttachmentDisappeared>() => error,
                            Err(error) => return Err(error),
                        }
                    }
                    Ok(_) if drain_observer => anyhow::anyhow!("Issued grid is in read-only drain"),
                    Ok(_) => bail!("Terminal status conflicts with attachment EOF"),
                    Err(StatusFailure::Changed) => return Err(StatusFailure::Changed.into_error()),
                    Err(StatusFailure::Unavailable(error)) => error,
                };
                let binding = {
                    let views = self.views.lock().unwrap();
                    let Some(binding) = views.history_bindings.get(&id) else {
                        return if drain_observer {
                            Ok((event.clone(), None, Some(IssuedGridDrain::Observer)))
                        } else {
                            Err(unavailable)
                        };
                    };
                    match view.reader_state.load(Ordering::Acquire) {
                        PAUSE => view.reader_state.store(CHECK_EXIT, Ordering::Release),
                        PAUSE_EOF | CHECK_EXIT => {}
                        _ => return Err(boundary_unavailable()),
                    }
                    *binding
                };
                let remaining =
                    drain_budget(output.drain_started, now())?.context(DRAIN_TIMEOUT_ERROR)?;
                let budget = if drain_observer {
                    remaining / 4
                } else {
                    remaining
                };
                let drain = match confirm_issued_grid_exit(&view, binding, budget).await {
                    Ok(()) => IssuedGridDrain::History(binding, view.control.lock().await),
                    Err(StatusFailure::Unavailable(_)) if drain_observer => {
                        IssuedGridDrain::Observer
                    }
                    Err(error) => return Err(error.into_error()),
                };
                Ok((event.clone(), None, Some(drain)))
            })
            .await
            .context(DRAIN_TIMEOUT_ERROR)?
        };
        let result = tokio::select! {
            biased;
            _ = view.retired() => None,
            result = redraw => Some(result),
        };
        let (event, pending, historical) = match result {
            None if drain_observer && view.drain_closure().is_some() => {
                return Ok(output.retain_acknowledged_output());
            }
            None => return Err(detached()),
            Some(Ok(completed)) => completed,
            Some(Err(error)) => {
                let reason = if error.to_string() == DRAIN_TIMEOUT_ERROR {
                    Retirement::Typed(TerminalClosure::GeometryTimeout)
                } else {
                    Retirement::Failed
                };
                view.retire(reason);
                if drain_observer && view.drain_closure().is_some() {
                    return Ok(output.retain_acknowledged_output());
                }
                return Err(error);
            }
        };
        #[cfg(test)]
        {
            let gate = self.grid_completion_gate.lock().unwrap().take();
            if let Some(gate) = gate {
                gate.park(view.terminal.view_id).await;
            }
        }
        let mut views = self.views.lock().unwrap();
        if drain_observer && view.drain_closure().is_some() {
            return Ok(output.retain_acknowledged_output());
        }
        let reader = view.reader_state.load(Ordering::Acquire);
        let boundary_current = match &historical {
            Some(IssuedGridDrain::History(binding, _)) => {
                matches!(reader, CHECK_EXIT | PAUSE_EOF)
                    && views.history_bindings.get(&id) == Some(binding)
            }
            Some(IssuedGridDrain::Observer) => {
                matches!(reader, PAUSE | CHECK_EXIT | PAUSE_EOF) && views.can_drain_observer(&id)
            }
            None => reader == PAUSE,
        };
        if !views
            .live
            .get(&view.terminal.view_id)
            .is_some_and(|live| Arc::ptr_eq(live, &view))
            || !boundary_current
            || view.drain_revision.load(Ordering::Relaxed) != retirement_generation
        {
            view.retire_locked(&mut views, Retirement::Failed);
            return Err(boundary_unavailable());
        }
        if let Err(error) = drain_budget(output.drain_started, now()) {
            view.retire_locked(
                &mut views,
                Retirement::Typed(TerminalClosure::GeometryTimeout),
            );
            if drain_observer && view.drain_closure().is_some() {
                return Ok(output.retain_acknowledged_output());
            }
            return Err(error);
        }
        views.issued_observer_acks.remove(&id);
        if matches!(&pending, Some(GridBarrier::Successor(_))) {
            let deadline = output.drain_started.context(DRAIN_TIMEOUT_ERROR)? + DRAIN_TIMEOUT;
            views
                .pending_grid_deadlines
                .insert(view.terminal.view_id, deadline);
        } else if historical.is_none() {
            view.reader_state.store(RESUME, Ordering::Release);
            output.drain_started = None;
            view.drain_revision.store(0, Ordering::Relaxed);
        }
        output.pending = if historical.is_some() {
            Some(GridBarrier::HistoricalDrain)
        } else {
            pending
        };
        output.applied_revision = acknowledgement.revision;
        output.renderer_id = Some(acknowledgement.renderer_id);
        let terminal = &view.terminal;
        if let Some(drain) = historical {
            let deadline = output.drain_started.context(DRAIN_TIMEOUT_ERROR)? + DRAIN_TIMEOUT;
            view.reader_state.store(EXIT_DRAIN, Ordering::Release);
            match drain {
                IssuedGridDrain::History(_, mut control) => {
                    control.lease = None;
                    views.output_drains.insert(id, deadline);
                }
                IssuedGridDrain::Observer => view.bound_observer_drain(&mut views, deadline),
            }
            output.writable = false;
            views.history_bindings.remove(&terminal.view_id);
            views.paste_holds.remove(&terminal.view_id);
            views.control_samples.remove(&terminal.view_id);
            views.observers.remove(&terminal.view_id);
            views.restored_writers.remove(&terminal.view_id);
            views.forget_writer_candidate(terminal);
            if reader == PAUSE_EOF {
                view.retire_locked(&mut views, Retirement::Eof);
            }
            return Ok(event);
        }
        if let Some(writer) = views.restored_writers.get_mut(&terminal.view_id) {
            writer.acknowledged_grid = Some(event.status.committed);
        }
        Ok(event)
    }

    async fn acknowledge_initial_grid(
        &self,
        view: &View,
        output: &mut Output,
        acknowledgement: GridAcknowledgement,
    ) -> Result<GeometryEvent> {
        let id = view.terminal.view_id;
        ensure!(
            output.pending.is_none()
                && output.drain_started.is_none()
                && output.renderer_id.is_none()
                && self
                    .views
                    .lock()
                    .unwrap()
                    .restored_writers
                    .contains_key(&id),
            "No pending geometry boundary"
        );
        let status = &output.status;
        ensure!(
            !view.closed()
                && !acknowledgement.renderer_id.is_nil()
                && status.terminal == view.terminal
                && acknowledgement.epoch == status.epoch
                && acknowledgement.revision == status.committed.revision
                && acknowledgement.size == status.committed.size,
            "Terminal renderer acknowledgement is stale or mismatched"
        );
        let sample = async {
            let current = terminal_status(view).await?;
            let client = client_grid(view).await?;
            let bridge_pty = {
                let master = view.master.lock().unwrap();
                sample_master(master.as_ref().context("View detached")?.as_ref())?
            };
            ensure!(
                current.committed == status.committed
                    && client.size == acknowledgement.size
                    && bridge_pty.size == acknowledgement.size,
                "Attachment grid changed"
            );
            Ok::<_, anyhow::Error>(GeometryEvent {
                status: status.clone(),
                bridge_pty,
                client,
            })
        };
        let event = tokio::select! {
            biased;
            _ = view.retired() => return Err(detached(id, TerminalCommand::TerminalAcknowledgeGrid)),
            event = sample => event?,
        };
        let mut views = self.views.lock().unwrap();
        let writer = views
            .restored_writers
            .get_mut(&id)
            .context("Terminal candidate is no longer current")?;
        ensure!(!view.closed(), "View detached");
        writer.acknowledged_grid = Some(status.committed);
        output.renderer_id = Some(acknowledgement.renderer_id);
        Ok(event)
    }

    pub async fn input(
        &self,
        view_id: &str,
        data: Vec<u8>,
        incarnation: &str,
        paste: bool,
    ) -> Result<()> {
        ensure!(!paste, "PasteUnavailable");
        ensure!(
            (1..=INPUT_CHUNK_LIMIT).contains(&data.len()),
            "Input must contain 1..4096 bytes"
        );
        let incarnation = Uuid::parse_str(incarnation).context("Некоректна прив’язка вводу")?;
        let command = TerminalCommand::TerminalInput;
        let view = self.command_view(view_id, command)?;
        let mut control = view.control.lock().await;
        if view.closed() {
            return Err(detached(view.terminal.view_id, command));
        }
        if !view.mutation_grid_ready() {
            return Err(stale_input(view.terminal.view_id));
        }
        let lease = control
            .lease
            .as_mut()
            .filter(|lease| lease.deadline > Instant::now() && lease.incarnation == incarnation)
            .ok_or_else(|| stale_input(view.terminal.view_id))?;
        ensure!(lease.pending_paste.is_none(), "Керування втрачено");
        let token = lease.token;
        let sequence = lease.input_sequence;
        lease.input_sequence = sequence
            .checked_add(1)
            .context("Input sequence exhausted")?;
        lease.staged_paste = None;
        let runtime_id = view.terminal.target.runtime_id;
        let result = view
            .agent_request(&Request::Input {
                runtime_id,
                token,
                sequence,
                data,
                paste: false,
            })
            .await;
        if matches!(result, Ok(Response::Accepted {})) {
            return Ok(());
        }
        let paste_hold = match &result {
            Ok(Response::ControlRecovering { paste_admission }) => Some(*paste_admission),
            _ => None,
        };
        let releasing = Arc::new(());
        let previous =
            view.publish_control_loss(&mut control, true, true, Some(&releasing), paste_hold);
        debug_assert_eq!(previous, Some(token));
        drop(control);
        view.release(token).await;
        drop(releasing);
        match result {
            Ok(Response::Error { message }) => bail!("{message}"),
            Err(error) => Err(error.context("Input outcome unknown; input was not retried")),
            _ => bail!("Unexpected input response; input was not retried"),
        }
    }

    pub async fn paste(
        &self,
        view_id: &str,
        incarnation: &str,
        operation: u64,
        action: PasteAction,
    ) -> PasteResult {
        if let PasteAction::Ack { receipt } = action {
            return self
                .acknowledge_paste(view_id, incarnation, operation, &receipt)
                .await;
        }
        let Ok(incarnation) = Uuid::parse_str(incarnation) else {
            return PasteResult::Invalid {};
        };
        if incarnation.is_nil() || !(1..=(1 << 53) - 1).contains(&operation) {
            return PasteResult::Invalid {};
        }
        let Ok(view) = self.view(view_id) else {
            return PasteResult::Stale {};
        };
        let mut control = view.control.lock().await;
        if self
            .views
            .lock()
            .unwrap()
            .paste_receipts
            .contains_key(&view.terminal.view_id)
        {
            return PasteResult::Stale {};
        }
        let Some(lease) = control.lease.as_mut().filter(|lease| {
            lease.incarnation == incarnation && !view.closed() && !view.output_only()
        }) else {
            return PasteResult::Stale {};
        };
        let gesture = PasteCompletion {
            incarnation,
            operation,
        };
        if !lease.writable(Instant::now()) || !view.mutation_grid_ready() {
            return PasteResult::Stale {};
        }
        let binding = PasteBinding {
            terminal: view.terminal.clone(),
            token: lease.token,
            epoch: lease.epoch,
            incarnation: lease.paste_wire_incarnation,
            operation,
            sequence: lease.input_sequence,
        };
        let request_message = match action {
            PasteAction::Stage { offset, data } => {
                if operation > lease.paste_high_water {
                    lease.paste_high_water = operation;
                    lease.staged_paste = None;
                    if offset != 0 {
                        return PasteResult::Invalid {};
                    }
                } else if lease.staged_paste != Some(gesture) {
                    return PasteResult::Stale {};
                }
                Request::PasteStage {
                    binding,
                    offset,
                    data,
                }
            }
            PasteAction::Commit { bytes } => {
                if lease.staged_paste != Some(gesture) {
                    return PasteResult::Stale {};
                }
                lease.staged_paste = None;
                if lease.input_sequence == u64::MAX {
                    return Self::hold_unknown_paste(&view, &mut control);
                }
                lease.pending_paste = Some(NativePaste {
                    gesture,
                    binding: binding.clone(),
                    receipt: None,
                });
                view.publish_lease(lease);
                Request::PasteCommit { binding, bytes }
            }
            PasteAction::Ack { .. } => unreachable!("handled receipt above"),
        };
        let committing = matches!(&request_message, Request::PasteCommit { .. });
        match view.agent_request(&request_message).await {
            Ok(Response::Paste {
                paste: PasteResult::Committed { receipt },
            }) if committing && !receipt.is_nil() => {
                lease.input_sequence += 1;
                let pending = lease.pending_paste.as_mut().unwrap();
                pending.receipt = Some(receipt);
                let binding = pending.binding.clone();
                view.publish_lease(lease);
                let mut views = self.views.lock().unwrap();
                let id = view.terminal.view_id;
                if views
                    .readable_view(&id)
                    .is_some_and(|current| Arc::ptr_eq(current, &view))
                {
                    views.paste_receipts.insert(
                        id,
                        CommittedPaste {
                            gesture,
                            binding,
                            receipt,
                        },
                    );
                }
                PasteResult::Committed { receipt }
            }
            Ok(Response::Paste {
                paste: PasteResult::Staged {},
            }) if !committing => {
                lease.staged_paste = Some(gesture);
                PasteResult::Staged {}
            }
            Ok(Response::Paste {
                paste:
                    paste @ (PasteResult::Stale {}
                    | PasteResult::Invalid {}
                    | PasteResult::Unavailable {}),
            }) => {
                lease.staged_paste = None;
                lease.pending_paste = None;
                view.publish_lease(lease);
                paste
            }
            Ok(Response::Paste {
                paste: PasteResult::Unknown {},
            }) => Self::hold_unknown_paste(&view, &mut control),
            _ if committing => Self::hold_unknown_paste(&view, &mut control),
            _ => {
                let token = control.lease.take().map(|lease| lease.token);
                view.publish_control(&control);
                drop(control);
                if let Some(token) = token {
                    view.release(token).await;
                }
                PasteResult::Unavailable {}
            }
        }
    }

    pub async fn acknowledge_paste(
        &self,
        view_id: &str,
        incarnation: &str,
        operation: u64,
        receipt: &str,
    ) -> PasteResult {
        let Ok(incarnation) = Uuid::parse_str(incarnation) else {
            return PasteResult::Invalid {};
        };
        if incarnation.is_nil() || !(1..=(1 << 53) - 1).contains(&operation) {
            return PasteResult::Invalid {};
        }
        self.settle_paste_receipt(
            view_id,
            PasteCompletion {
                incarnation,
                operation,
            },
            receipt,
        )
        .await
    }

    async fn settle_paste_receipt(
        &self,
        view_id: &str,
        gesture: PasteCompletion,
        receipt: &str,
    ) -> PasteResult {
        let Ok(receipt) = Uuid::parse_str(receipt) else {
            return PasteResult::Invalid {};
        };
        let Ok(id) = Uuid::parse_str(view_id) else {
            return PasteResult::Stale {};
        };
        let Some(view) = self.views.lock().unwrap().readable_view(&id).cloned() else {
            return PasteResult::Stale {};
        };
        let mut control = view.control.lock().await;
        let current_view = |views: &mut Views| {
            views.expire_eof(id, Instant::now());
            views
                .readable_view(&id)
                .is_some_and(|current| Arc::ptr_eq(current, &view))
        };
        let binding = {
            let mut views = self.views.lock().unwrap();
            if !current_view(&mut views)
                || !views.paste_receipts.get(&id).is_some_and(|pending| {
                    pending.gesture == gesture
                        && pending.binding.terminal == view.terminal
                        && pending.receipt == receipt
                })
            {
                return PasteResult::Stale {};
            }
            // Consume custody before dispatch. An ambiguous acknowledgement is never replayed.
            views.paste_receipts.remove(&id).unwrap().binding
        };
        let same_lease = control.lease.as_ref().is_some_and(|lease| {
            lease
                .pending_paste
                .as_ref()
                .is_some_and(|pending| pending.binding == binding)
        });
        let current_view = || current_view(&mut self.views.lock().unwrap());
        let result = view
            .agent_request(&Request::PasteAck { binding, receipt })
            .await;
        let Ok(Response::Paste {
            paste:
                PasteResult::Acknowledged {
                    writable: host_writable,
                },
        }) = result
        else {
            return if same_lease && current_view() {
                Self::hold_unknown_paste(&view, &mut control)
            } else {
                PasteResult::Unknown {}
            };
        };
        if !same_lease || !current_view() {
            return PasteResult::Acknowledged { writable: false };
        }
        let lease = control.lease.as_mut().unwrap();
        lease.pending_paste = None;
        let writable = host_writable
            && lease.incarnation == gesture.incarnation
            && lease.deadline > Instant::now()
            && !view.closed()
            && !view.output_only();
        if writable {
            view.publish_control(&control);
        } else {
            let releasing = host_writable.then(|| Arc::new(()));
            let token =
                view.publish_control_loss(&mut control, true, true, releasing.as_ref(), None);
            drop(control);
            if host_writable && let Some(token) = token {
                view.release(token).await;
            }
            drop(releasing);
        }
        PasteResult::Acknowledged {
            writable: writable && view.mutation_grid_ready(),
        }
    }

    fn hold_unknown_paste(view: &Arc<View>, control: &mut Control) -> PasteResult {
        view.hold_paste(PasteAdmission::PriorSendUnknown);
        if let Some(lease) = control.lease.take() {
            view.publish_control(control);
            let view = view.clone();
            tokio::spawn(async move { view.release(lease.token).await });
        } else {
            view.publish_control(control);
        }
        PasteResult::Unknown {}
    }
    pub fn detach(&self, view_id: &str) {
        let Ok(id) = Uuid::parse_str(view_id) else {
            return;
        };
        let mut views = self.views.lock().unwrap();
        if let Some(view) = views.readable_view(&id).cloned() {
            let at = view.retire_locked(&mut views, Retirement::Typed(TerminalClosure::Detached));
            drop(views);
            view.trace_pressure_at("detached", None, at);
        }
    }

    pub fn detach_all(&self) {
        let mut views = self.views.lock().unwrap();
        self.generation.fetch_add(1, Ordering::SeqCst);
        views.writer_candidates.clear();
        views.latest_inventory = None;
        let live = views
            .live
            .values()
            .chain(views.drains.values().map(|drain| &drain.view))
            .cloned()
            .collect::<Vec<_>>();
        for view in live {
            let _ = view.retire_locked(&mut views, Retirement::Typed(TerminalClosure::Detached));
        }
    }
}
impl Drop for DesktopBridge {
    fn drop(&mut self) {
        self.detach_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        ffi::OsString,
        fs::{self, DirBuilder},
        os::unix::{ffi::OsStringExt, fs::DirBuilderExt},
        path::Path,
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
    };

    struct Fixture(PathBuf);

    impl Drop for Fixture {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct PasteIpc {
        bridge: Arc<DesktopBridge>,
        frames: tokio::sync::Mutex<mpsc::UnboundedReceiver<PasteFixtureFrame>>,
        target: remote_sessions_host::model::TerminalTarget,
        agent: Uuid,
    }

    impl PasteIpc {
        fn new() -> Self {
            let (sender, frames) = mpsc::unbounded_channel();
            let bridge = Arc::new(DesktopBridge::new(
                Some("/fixture".into()),
                "/unused/tmux".into(),
            ));
            bridge.views.lock().unwrap().paste_fixture = Some(sender);
            Self {
                bridge,
                frames: tokio::sync::Mutex::new(frames),
                agent: Uuid::new_v4(),
                target: remote_sessions_host::model::TerminalTarget {
                    runtime_id: Uuid::new_v4(),
                    generation: Uuid::new_v4(),
                    session: "$0".into(),
                    window: "@0".into(),
                    pane: "%0".into(),
                    pid: 42,
                    process_start: 120,
                },
            }
        }

        fn attach(&self) -> (Arc<View>, mpsc::Sender<PtyEvent>) {
            self.attach_with_allocation(Weak::new())
        }

        fn attach_with_allocation(
            &self,
            allocation: Weak<Allocation>,
        ) -> (Arc<View>, mpsc::Sender<PtyEvent>) {
            self.attach_with_slots(allocation, 1)
        }

        fn attach_with_slots(
            &self,
            allocation: Weak<Allocation>,
            slots: usize,
        ) -> (Arc<View>, mpsc::Sender<PtyEvent>) {
            self.attach_with_tmux(allocation, slots, Path::new("/unused/tmux"), Path::new(""))
        }

        fn attach_with_tmux(
            &self,
            allocation: Weak<Allocation>,
            slots: usize,
            tmux: &Path,
            tty: &Path,
        ) -> (Arc<View>, mpsc::Sender<PtyEvent>) {
            use remote_sessions_host::model::CommittedGeometry;
            let terminal = TerminalView {
                target: self.target.clone(),
                agent_epoch: self.agent,
                view_id: Uuid::new_v4(),
            };
            let status = TerminalStatus {
                terminal: terminal.clone(),
                epoch: None,
                provider: None,
                observation: ObservationState::Unavailable,
                committed: CommittedGeometry {
                    size: TerminalSize {
                        cols: 100,
                        rows: 30,
                    },
                    revision: 0,
                    intent: None,
                },
            };
            let (sender, receiver) = mpsc::channel(slots);
            let view = Arc::new(View {
                terminal,
                directory: "/fixture".into(),
                tmux: tmux.into(),
                client_pid: 12,
                tty: tty.into(),
                control: Arc::new(tokio::sync::Mutex::new(Control { lease: None })),
                resize: tokio::sync::Mutex::new(()),
                master: Mutex::new(None),
                output: tokio::sync::Mutex::new(Output {
                    status,
                    receiver,
                    refresh_at: Instant::now() + Duration::from_secs(60),
                    applied_revision: 0,
                    pending: None,
                    renderer_id: None,
                    drain_started: None,
                    writable: false,
                }),
                drain_revision: AtomicU64::new(0),
                reader_state: Arc::new(AtomicU64::new(RESUME)),
                views: Arc::downgrade(&self.bridge.views),
                allocation,
                retirement: watch::channel(None).0,
                reading: AtomicBool::new(false),
                handle: tokio::runtime::Handle::current(),
                cleanup_confirmations: AtomicU64::new(0),
            });
            self.bridge
                .views
                .lock()
                .unwrap()
                .live
                .insert(view.terminal.view_id, view.clone());
            (view, sender)
        }

        async fn receive_frame(&self) -> PasteFixtureFrame {
            let mut frames = self.frames.lock().await;
            tokio::time::timeout(Duration::from_secs(2), frames.recv())
                .await
                .unwrap()
                .unwrap()
        }

        async fn receive(&self) -> (tokio::sync::oneshot::Sender<String>, Request) {
            let frame = self.receive_frame().await;
            let request =
                remote_sessions_host::decode_local_fixture(frame.request.as_bytes()).unwrap();
            (frame.reply, request)
        }

        fn reply(peer: tokio::sync::oneshot::Sender<String>, response: Response) {
            peer.send(encode_local_observation(&response).unwrap() + "\n")
                .unwrap();
        }

        fn refresh(view: &Arc<View>) -> tokio::task::JoinHandle<()> {
            let view = view.clone();
            tokio::spawn(async move { refresh_control(&view).await })
        }

        async fn grant(&self, view: &Arc<View>) -> (Uuid, ResizeEpoch, Uuid) {
            let task = Self::refresh(view);
            let (peer, request) = self.receive().await;
            assert!(
                matches!(request, Request::AcquireTerminal { terminal } if terminal == view.terminal)
            );
            let token = Uuid::new_v4();
            let epoch = ResizeEpoch {
                agent: self.agent,
                owner: Uuid::new_v4(),
            };
            Self::reply(peer, Response::TerminalControl { token, epoch });
            task.await.unwrap();
            view.output.lock().await.status.epoch = Some(epoch);
            let snapshot = self
                .bridge
                .read(&view.terminal.view_id.to_string())
                .await
                .unwrap();
            assert!(snapshot.writable);
            (token, epoch, snapshot.paste_incarnation.unwrap())
        }

        async fn lose(&self, view: &Arc<View>, token: Uuid) {
            let task = Self::refresh(view);
            let (peer, request) = self.receive().await;
            assert!(matches!(request, Request::Renew { token: actual, .. } if actual == token));
            Self::reply(
                peer,
                Response::Error {
                    message: "expired".into(),
                },
            );
            self.release(token).await;
            task.await.unwrap();
        }

        async fn release(&self, token: Uuid) {
            let (peer, request) = self.receive().await;
            assert!(matches!(request, Request::Release { token: actual, .. } if actual == token));
            Self::reply(peer, Response::Accepted {});
        }

        fn invoke(
            &self,
            view: &View,
            incarnation: Uuid,
            operation: u64,
            action: PasteAction,
        ) -> tokio::task::JoinHandle<PasteResult> {
            let bridge = self.bridge.clone();
            let view = view.terminal.view_id.to_string();
            tokio::spawn(async move {
                bridge
                    .paste(&view, &incarnation.to_string(), operation, action)
                    .await
            })
        }

        async fn stage(&self, view: &View, incarnation: Uuid, operation: u64) -> PasteBinding {
            self.stage_payload(view, incarnation, operation).await.0
        }

        async fn stage_payload(
            &self,
            view: &View,
            incarnation: Uuid,
            operation: u64,
        ) -> (PasteBinding, Vec<u8>) {
            let task = self.invoke(
                view,
                incarnation,
                operation,
                PasteAction::Stage {
                    offset: 0,
                    data: vec![b'x'],
                },
            );
            let (peer, request) = self.receive().await;
            let Request::PasteStage {
                binding,
                offset: 0,
                data,
            } = request
            else {
                panic!("expected scoped stage request");
            };
            assert_eq!(binding.terminal, view.terminal);
            assert_ne!(binding.incarnation, incarnation);
            assert!(!binding.incarnation.is_nil());
            assert_eq!(binding.operation, operation);
            assert_eq!(data, b"x");
            Self::reply(
                peer,
                Response::Paste {
                    paste: PasteResult::Staged {},
                },
            );
            assert_eq!(task.await.unwrap(), PasteResult::Staged {});
            (binding, data)
        }

        async fn no_request(&self) {
            assert!(
                tokio::time::timeout(Duration::from_millis(45), async {
                    self.frames.lock().await.recv().await
                })
                .await
                .is_err()
            );
        }

        fn input(
            &self,
            view: &View,
            incarnation: Uuid,
            byte: u8,
        ) -> tokio::task::JoinHandle<Result<()>> {
            let bridge = self.bridge.clone();
            let id = view.terminal.view_id.to_string();
            tokio::spawn(async move {
                bridge
                    .input(&id, vec![byte], &incarnation.to_string(), false)
                    .await
            })
        }

        async fn reply_inventory(&self, agent_pid: u32, runtimes: Vec<Runtime>) {
            let (peer, request) = self.receive().await;
            assert!(matches!(request, Request::Health {}));
            Self::reply(
                peer,
                Response::Health {
                    agent_pid,
                    remote_execution_enabled: false,
                },
            );
            let (peer, request) = self.receive().await;
            assert!(matches!(request, Request::List {}));
            Self::reply(peer, Response::Runtimes { runtimes });
        }

        async fn local_upgrade_open(
            &self,
            observer: &View,
            agent_pid: u32,
            runtime: Runtime,
        ) -> (tokio::sync::oneshot::Sender<String>, TerminalStatus) {
            self.reply_inventory(agent_pid, vec![runtime]).await;
            let (peer, request) = self.receive().await;
            assert!(
                matches!(request, Request::TerminalStatus { terminal } if terminal == observer.terminal)
            );
            let mut status = observer.output.lock().await.status.clone();
            Self::reply(
                peer,
                Response::TerminalStatus {
                    status: status.clone(),
                },
            );
            let (peer, request) = self.receive().await;
            let Request::OpenTerminal {
                runtime_id,
                view_id,
            } = request
            else {
                panic!("Expected upgrade to reach its recorded host");
            };
            assert_eq!(runtime_id, observer.terminal.target.runtime_id);
            assert_ne!(view_id, observer.terminal.view_id);
            status.terminal.view_id = view_id;
            (peer, status)
        }

        async fn probe_local_upgrade(&self, observer: &View, agent_pid: u32, runtime: Runtime) {
            let (peer, _) = self.local_upgrade_open(observer, agent_pid, runtime).await;
            Self::reply(
                peer,
                Response::Error {
                    message: "Probe only".into(),
                },
            );
        }
    }

    #[cfg(debug_assertions)]
    #[derive(Debug)]
    struct ProbeChild {
        can_reap: Weak<AtomicBool>,
        first_inconclusive_wait: Option<tokio::sync::oneshot::Sender<()>>,
    }

    #[cfg(debug_assertions)]
    impl portable_pty::ChildKiller for ProbeChild {
        fn kill(&mut self) -> std::io::Result<()> {
            panic!("The controlled wait returns either an error or the reaped child")
        }

        fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
            Box::new(Self {
                can_reap: self.can_reap.clone(),
                first_inconclusive_wait: None,
            })
        }
    }

    #[cfg(debug_assertions)]
    impl Child for ProbeChild {
        fn try_wait(&mut self) -> std::io::Result<Option<portable_pty::ExitStatus>> {
            if self
                .can_reap
                .upgrade()
                .is_some_and(|ready| !ready.load(Ordering::Acquire))
            {
                if let Some(attempted) = self.first_inconclusive_wait.take() {
                    let _ = attempted.send(());
                }
                return Err(std::io::Error::other("Controlled wait inconclusive"));
            }
            Ok(Some(portable_pty::ExitStatus::with_exit_code(0)))
        }

        fn wait(&mut self) -> std::io::Result<portable_pty::ExitStatus> {
            panic!("Cleanup polls the owned child")
        }

        fn process_id(&self) -> Option<u32> {
            Some(12)
        }
    }

    #[cfg(debug_assertions)]
    #[tokio::test]
    async fn w1_terminal_pressure_probe_observes_scoped_supervisor_cleanup() {
        let harness = PasteIpc::new();
        let bridge = &harness.bridge;
        let (view, _) = harness.attach();
        let (sender, receiver) = mpsc::channel(OUTPUT_SLOTS);
        {
            view.output.lock().await.receiver = receiver;
        }
        let (other, _) = harness.attach();
        let id = view.terminal.view_id.to_string();
        let witness = bridge.probe_attachment(&id).unwrap();
        let unrelated = bridge
            .probe_attachment(&other.terminal.view_id.to_string())
            .unwrap();
        let scope = witness.snapshot().scope;
        assert_eq!(scope.view_id, view.terminal.view_id);
        assert_eq!(scope.pid, view.client_pid);
        assert!(witness.snapshot().full.is_none());
        let allocation = bridge.reserve(scope.generation, None).unwrap();
        let can_reap = Arc::new(AtomicBool::new(false));
        let (attempted, inconclusive) = tokio::sync::oneshot::channel();
        let child = AttachmentChild::new(
            Box::new(ProbeChild {
                can_reap: Arc::downgrade(&can_reap),
                first_inconclusive_wait: Some(attempted),
            }),
            allocation,
        );

        let (filled, full) = tokio::sync::oneshot::channel();
        let (resume, parked) = std::sync::mpsc::channel();
        let producer = view.clone();
        let reader = std::thread::spawn(move || {
            let mut publish = PtyPublisher::new(sender);
            let frame = [b'a'; OUTPUT_CHUNK_SIZE];
            for _ in 0..OUTPUT_SLOTS {
                assert!(producer.publish(&mut publish, PtyRead::Bytes(&frame)));
            }
            assert!(!producer.publish(&mut publish, PtyRead::Bytes(&frame)));
            filled.send(()).unwrap();
            let _ = parked.recv_timeout(Duration::from_secs(5));
        });
        let supervisor = tokio::task::spawn_blocking(move || supervise(view, child, Some(reader)));
        tokio::time::timeout(Duration::from_secs(2), full)
            .await
            .unwrap()
            .unwrap();
        let overflow = witness.snapshot();
        let at = overflow.full.unwrap();
        assert_eq!(at.high_water, OUTPUT_SLOTS);
        assert_eq!(overflow.retired_at, Some(at.at));
        assert!(at.at_us > 0);
        assert!(overflow.reader_exit.is_none() && overflow.child_reaped.is_none());
        assert!(!overflow.confirmed_cleanup(scope));
        assert!(unrelated.snapshot().full.is_none());
        assert!(bridge.probe_attachment(&id).is_err());

        resume.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(2), async {
            inconclusive.await.unwrap();
            while witness.snapshot().reader_exit.is_none() {
                tokio::time::sleep(CLEANUP_POLL).await;
            }
        })
        .await
        .unwrap();
        let reader_only = witness.snapshot();
        assert!(reader_only.child_reaped.is_none());
        assert!(!reader_only.confirmed_cleanup(scope));
        can_reap.store(true, Ordering::Release);
        tokio::time::timeout(Duration::from_secs(2), supervisor)
            .await
            .unwrap()
            .unwrap();
        let completed = witness.snapshot();
        assert!(completed.confirmed_cleanup(scope));
        assert!(!completed.confirmed_cleanup(unrelated.snapshot().scope));
        assert!(!completed.confirmed_cleanup(AttachmentProbeScope { pid: 99, ..scope }));
        assert!(!completed.confirmed_cleanup(AttachmentProbeScope {
            generation: scope.generation + 1,
            ..scope
        }));
        assert_eq!(
            bridge
                .views
                .lock()
                .unwrap()
                .allocated
                .load(Ordering::Relaxed),
            0
        );
    }

    #[tokio::test]
    async fn w1_terminal_native_detached_trace_identity() {
        let ipc = PasteIpc::new();
        let (view, _output) = ipc.attach();
        let view_id = view.terminal.view_id;
        let id = view_id.to_string();
        ipc.bridge.detach(&id);
        let acknowledgement = GridAcknowledgement {
            renderer_id: Uuid::new_v4(),
            epoch: None,
            revision: 0,
            size: TerminalSize {
                cols: 100,
                rows: 30,
            },
            focused: false,
        };
        let mut identities = std::collections::HashSet::new();
        for (diagnostic, trace) in [
            (None, true),
            (Some(false), true),
            (Some(true), false),
            (Some(true), true),
        ] {
            let before = sample_clock().unwrap();
            let errors = [
                (
                    ipc.bridge
                        .input(&id, vec![b'x'], &Uuid::new_v4().to_string(), false)
                        .await
                        .err()
                        .unwrap(),
                    "terminal_input",
                    "input",
                ),
                (
                    ipc.bridge.read(&id).await.err().unwrap(),
                    "terminal_read",
                    "read",
                ),
                (
                    ipc.bridge
                        .acknowledge_grid(&id, acknowledgement)
                        .await
                        .err()
                        .unwrap(),
                    "terminal_acknowledge_grid",
                    "acknowledge",
                ),
            ];
            let after = sample_clock().unwrap();
            for (error, command, stage) in errors {
                assert_eq!(error.to_string(), "View detached");
                let (value, observation) = terminal_rejection(error, diagnostic, trace);
                let frame = encode_local_observation(&value).unwrap();
                if diagnostic == Some(true) && trace {
                    let TerminalInputError::Rejected(NativeRejection::ViewDetached {
                        view_id: observed_view,
                        rejection_id,
                        event_time_us,
                        ..
                    }) = value
                    else {
                        panic!("expected detached rejection");
                    };
                    assert_eq!(observed_view, view_id);
                    assert!(!rejection_id.is_nil() && identities.insert(rejection_id));
                    assert!((before..=after).contains(&event_time_us));
                    assert_eq!(observation.as_deref(), Some(frame.as_str()));
                    assert_eq!(
                        frame,
                        format!(
                            r#"{{"reason":"view_detached","view_id":"{view_id}","rejection_id":"{rejection_id}","event_time_us":{event_time_us},"command":"{command}","stage":"{stage}"}}"#
                        )
                    );
                } else {
                    assert_eq!(frame, r#""View detached""#);
                    assert_eq!(observation, None);
                }
            }
        }
        for error in [
            anyhow::anyhow!("View detached"),
            anyhow::anyhow!("Unrelated error"),
            Detached(NativeRejection::ViewDetached {
                view_id,
                rejection_id: Uuid::nil(),
                event_time_us: 0,
                command: TerminalCommand::TerminalRead,
                stage: TerminalStage::Read,
            })
            .into(),
            ipc.bridge.read("invalid view").await.err().unwrap(),
        ] {
            let (value, observation) = terminal_rejection(error, Some(true), true);
            assert!(matches!(value, TerminalInputError::Message(_)));
            assert_eq!(observation, None);
        }
    }

    #[tokio::test]
    async fn w1_terminal_native_rejection_metadata() {
        let ipc = PasteIpc::new();
        let (view, _output) = ipc.attach();
        let (token, _, predecessor) = ipc.grant(&view).await;
        ipc.lose(&view, token).await;
        let (token, _, successor) = ipc.grant(&view).await;
        let before = sample_clock().unwrap();
        let stale = ipc
            .input(&view, predecessor, b'a')
            .await
            .unwrap()
            .unwrap_err();
        let after = sample_clock().unwrap();
        assert_eq!(stale.to_string(), "Керування змінилося");
        let rejection = stale.downcast_ref::<StaleInput>().unwrap().0.clone();
        let rejection_frame = encode_local_observation(&rejection).unwrap();
        let NativeRejection::StaleInput {
            view_id,
            rejection_id,
            event_time_us,
        } = rejection
        else {
            panic!("expected stale input rejection");
        };
        assert_eq!(view_id, view.terminal.view_id);
        assert!(!rejection_id.is_nil());
        assert!((before..=after).contains(&event_time_us));
        let (value, observation) = terminal_rejection(stale, None, true);
        assert_eq!(encode_local_observation(&value).unwrap(), rejection_frame);
        assert_eq!(observation, None);
        assert_eq!(
            rejection_frame,
            format!(
                r#"{{"reason":"stale_input","view_id":"{view_id}","rejection_id":"{rejection_id}","event_time_us":{event_time_us}}}"#
            )
        );
        let control = view.control.lock().await;
        let lease = control.lease.as_ref().unwrap();
        assert_eq!(
            (lease.token, lease.incarnation, lease.input_sequence),
            (token, successor, 0)
        );
        drop(control);
        ipc.no_request().await;

        let send = ipc.input(&view, successor, b'b');
        let (peer, request) = ipc.receive().await;
        assert!(
            matches!(request, Request::Input { token: current, sequence: 0, data, paste: false, .. }
            if current == token && data == b"b")
        );
        PasteIpc::reply(peer, Response::Accepted {});
        send.await.unwrap().unwrap();
        ipc.no_request().await;

        for lost in [false, true] {
            let (token, _, incarnation) = if lost {
                ipc.grant(&view).await
            } else {
                (
                    token,
                    view.control.lock().await.lease.as_ref().unwrap().epoch,
                    successor,
                )
            };
            let send = ipc.input(&view, incarnation, b'c');
            let (peer, request) = ipc.receive().await;
            assert!(matches!(request, Request::Input { .. }));
            if lost {
                drop(peer);
            } else {
                PasteIpc::reply(
                    peer,
                    Response::Error {
                        message: "Керування змінилося".into(),
                    },
                );
            }
            ipc.release(token).await;
            let failure = TerminalInputError::from(send.await.unwrap().unwrap_err());
            assert!(matches!(failure, TerminalInputError::Message(message) if
                message == if lost { "Input outcome unknown; input was not retried" } else { "Керування змінилося" }
            ));
        }
        ipc.no_request().await;
    }

    #[tokio::test]
    async fn w1_terminal_observer_restore_control() {
        let ipc = PasteIpc::new();
        let (observer, _output) = ipc.attach();
        let status = observer.output.lock().await.status.clone();
        assert!(
            AttachmentMode::Observer
                .prepare_control(&observer, &status)
                .await
                .unwrap()
                .is_none()
        );
        let observer_id = observer.terminal.view_id.to_string();
        let before = ipc.bridge.read(&observer_id).await.unwrap();
        assert!(!before.closed && !before.writable && !before.observer_ready);
        ipc.bridge
            .views
            .lock()
            .unwrap()
            .observers
            .insert(observer.terminal.view_id, Arc::new(ObserverSource::Local));
        let registered = ipc.bridge.read(&observer_id).await.unwrap();
        assert!(!registered.closed && !registered.writable && registered.observer_ready);
        let operation_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let agent_pid = 12;
        let mode = AttachmentMode::Restore(TerminalRestoration {
            previous: observer.terminal.clone(),
            agent_pid,
            session_id,
            operation_id: Some(operation_id),
        });
        let runtime = Runtime {
            session_id,
            runtime_id: ipc.target.runtime_id,
            tmux_name: "fixture".into(),
            pane_id: ipc.target.pane.clone(),
            command: "fixture".into(),
            pane_pid: Some(ipc.target.pid),
            exited: false,
            width: 100,
            height: 30,
            origin: RuntimeOrigin::Managed,
            workspace_id: Some(Uuid::new_v4()),
            operation_id: Some(operation_id),
        };
        let previous_incarnation = Uuid::new_v4();
        let epoch = ResizeEpoch {
            agent: ipc.agent,
            owner: Uuid::new_v4(),
        };
        assert!(
            ipc.input(&observer, previous_incarnation, b'x')
                .await
                .unwrap()
                .is_err()
        );
        assert!(
            ipc.bridge
                .resize(
                    &observer_id,
                    status.committed.size,
                    epoch,
                    previous_incarnation
                )
                .await
                .is_err()
        );
        ipc.no_request().await;
        observer.retire(Retirement::Typed(TerminalClosure::GeometryTimeout));
        let closed = ipc.bridge.read(&observer_id).await.unwrap();
        assert!(closed.closed && !closed.writable && !closed.observer_ready);

        let (view, _output) = ipc.attach();
        let id = view.terminal.view_id.to_string();
        let proof = view.output.lock().await.status.clone();
        mode.check_opened(&proof.terminal).unwrap();
        for replacement in [
            TerminalView {
                agent_epoch: Uuid::new_v4(),
                ..proof.terminal.clone()
            },
            TerminalView {
                target: remote_sessions_host::model::TerminalTarget {
                    process_start: ipc.target.process_start + 1,
                    ..ipc.target.clone()
                },
                ..proof.terminal.clone()
            },
        ] {
            assert!(mode.check_opened(&replacement).is_err());
            assert!(
                mode.prepare_control(
                    &view,
                    &TerminalStatus {
                        terminal: replacement,
                        ..proof.clone()
                    }
                )
                .await
                .is_err()
            );
        }
        for (pid, rows) in [
            (agent_pid, vec![]),
            (
                agent_pid,
                vec![Runtime {
                    workspace_id: None,
                    operation_id: None,
                    ..runtime.clone()
                }],
            ),
            (agent_pid + 1, vec![runtime.clone()]),
            (
                agent_pid,
                vec![Runtime {
                    pane_id: "%1".into(),
                    ..runtime.clone()
                }],
            ),
        ] {
            let (admission, ()) = tokio::join!(
                mode.prepare_control(&view, &proof),
                ipc.reply_inventory(pid, rows)
            );
            assert!(admission.is_err());
            assert!(
                ipc.input(&view, previous_incarnation, b'x')
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(
                ipc.bridge
                    .resize(&id, proof.committed.size, epoch, previous_incarnation)
                    .await
                    .is_err()
            );
            ipc.no_request().await;
        }

        let (admission, ()) = tokio::join!(
            mode.prepare_control(&view, &proof),
            ipc.reply_inventory(agent_pid, vec![runtime])
        );
        assert!(admission.unwrap().is_some());
        // @invariant: Drive each refresh so a background renewal cannot race the input assertion.
        let denied = PasteIpc::refresh(&view);
        let (peer, request) = ipc.receive().await;
        assert!(
            matches!(request, Request::AcquireTerminal { terminal } if terminal == view.terminal)
        );
        PasteIpc::reply(
            peer,
            Response::Error {
                message: "catalog unavailable".into(),
            },
        );
        denied.await.unwrap();
        assert!(
            ipc.input(&view, previous_incarnation, b'x')
                .await
                .unwrap()
                .is_err()
        );
        assert!(
            ipc.bridge
                .resize(&id, proof.committed.size, epoch, previous_incarnation)
                .await
                .is_err()
        );
        assert!(!ipc.bridge.read(&id).await.unwrap().writable);
        let (token, _, current) = ipc.grant(&view).await;
        assert_ne!(current, previous_incarnation);
        assert!(
            ipc.input(&view, previous_incarnation, b'x')
                .await
                .unwrap()
                .is_err()
        );
        let send = ipc.input(&view, current, b'n');
        let (peer, request) = ipc.receive().await;
        assert!(
            matches!(request, Request::Input { token: current, sequence: 0, data, paste: false, .. }
            if current == token && data == b"n")
        );
        PasteIpc::reply(peer, Response::Accepted {});
        send.await.unwrap().unwrap();
        ipc.bridge.detach(&id);
        ipc.no_request().await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w1_terminal_observer_restore_control_requires_original_registration() {
        let ipc = PasteIpc::new();
        let (observer, _output) = ipc.attach();
        let (other, _other_output) = ipc.attach();
        let observer_id = observer.terminal.view_id.to_string();
        let before = ipc.bridge.read(&observer_id).await.unwrap();
        assert!(!before.closed && !before.writable && !before.observer_ready);
        let runtime_id = ipc.target.runtime_id.to_string();
        let id = Uuid::new_v4();
        let source_id = Uuid::new_v4();
        let target = encode_local_observation(&ipc.target).unwrap();
        let wire = format!(
            r#"{{"proof":{{"kind":"w1","source_id":"{source_id}",
                "source":{{"id":"fixture","state":[0,0],"catalog":[[0,0],[0,0],[0,0]],
                    "provision":"{id}","helper":[0,0],"tmux":"/original/tmux","tmux_binary":[0,0],
                    "tmux_socket":[0,0],"agent_socket":[0,0],"agent_pid":62,"agent_birth":1,"tmux_birth":1}},
                "attempt":{{"key":"{id}","operation_id":"{id}","session_id":"{id}","runtime_id":"{runtime_id}",
                    "workspace_id":"{id}","profile":"codex","nonce":"{id}",
                    "generation":{{"pid":23,"start":1,"token":"{id}"}},
                    "pane":{{"session":"$0","window":"@0","pane":"%0","pid":42}}}},
                "terminal":{target}}}}}"#,
        );
        let pin = remote_sessions_host::decode_local_fixture(wire.as_bytes()).unwrap();
        let route = HistoryRoute::new(id, pin).unwrap();
        let owner = Arc::new(ObserverSource::History(route));
        ipc.bridge
            .views
            .lock()
            .unwrap()
            .observers
            .insert(observer.terminal.view_id, owner.clone());
        let registered = ipc.bridge.read(&observer_id).await.unwrap();
        assert!(!registered.closed && !registered.writable && registered.observer_ready);
        let unrelated = ipc
            .bridge
            .read(&other.terminal.view_id.to_string())
            .await
            .unwrap();
        assert!(!unrelated.closed && !unrelated.writable && !unrelated.observer_ready);
        let upgrade = |source_id| TerminalObserverUpgrade {
            restoration: TerminalRestoration {
                previous: observer.terminal.clone(),
                agent_pid: 62,
                session_id: id,
                operation_id: Some(id),
            },
            owner: TerminalObserverOwner::History { source_id },
        };
        let wrong = ipc
            .bridge
            .upgrade_observer(&runtime_id, upgrade(Uuid::new_v4()))
            .await;
        assert!(wrong.err().unwrap().to_string().contains("owner changed"));
        let mut local_claim = upgrade(source_id);
        local_claim.owner = TerminalObserverOwner::Local;
        let wrong = ipc.bridge.upgrade_observer(&runtime_id, local_claim).await;
        assert!(wrong.err().unwrap().to_string().contains("owner changed"));
        let mut wrong_session = upgrade(source_id);
        wrong_session.restoration.session_id = Uuid::new_v4();
        assert!(
            ipc.bridge
                .upgrade_observer(&runtime_id, wrong_session)
                .await
                .is_err()
        );
        assert!(
            ipc.bridge
                .views
                .lock()
                .unwrap()
                .writer_candidates
                .is_empty()
        );

        let (restoration, source) = ipc
            .bridge
            .admit_observer_upgrade(&runtime_id, upgrade(source_id))
            .unwrap();
        let opened = ipc
            .bridge
            .attach_view_with_source(
                &runtime_id,
                AttachmentMode::Restore(restoration),
                Some(AttachmentSource::Upgrade(source)),
                async |runtime, view, _, source| {
                    let source = source.unwrap().upgrade().unwrap();
                    assert!(Arc::ptr_eq(&source.owner, &owner));
                    let ObserverSource::History(route) = source.owner.as_ref() else {
                        panic!("Expected original enrolled W1 owner");
                    };
                    assert_eq!(route.binding.session_id, id);
                    assert_eq!(route.source_id, source_id);
                    assert_eq!(runtime, ipc.target.runtime_id);
                    assert_ne!(view, observer.terminal.view_id);
                    let mut status = observer.output.lock().await.status.clone();
                    status.terminal.view_id = view;
                    Ok(("/replacement".into(), "/replacement/tmux".into(), status))
                },
            )
            .await;
        assert!(opened.err().unwrap().to_string().contains("owner changed"));
        assert!(
            ipc.bridge
                .views
                .lock()
                .unwrap()
                .writer_candidates
                .is_empty()
        );

        let (restoration, source) = ipc
            .bridge
            .admit_observer_upgrade(&runtime_id, upgrade(source_id))
            .unwrap();
        ipc.bridge.detach(&observer_id);
        assert!(ipc.bridge.read(&observer_id).await.is_err());
        ipc.bridge.detach(&other.terminal.view_id.to_string());
        assert!(
            ipc.bridge
                .upgrade_observer(&runtime_id, upgrade(source_id))
                .await
                .is_err()
        );
        assert!(
            ipc.bridge
                .attach_view_with_source(
                    &runtime_id,
                    AttachmentMode::Restore(restoration),
                    Some(AttachmentSource::Upgrade(source)),
                    async |_, _, _, _| panic!("Stale W1 upgrade reached host dispatch"),
                )
                .await
                .is_err()
        );
        assert!(
            ipc.bridge
                .views
                .lock()
                .unwrap()
                .writer_candidates
                .is_empty()
        );
        ipc.no_request().await;
    }

    #[tokio::test]
    async fn w3_installed_native_registry_witness() {
        installed_native_registry_snapshot().await;
        ordered_independent_grids(GridScenario::RestoredWriter).await;
        ordered_independent_grids(GridScenario::WriterCandidate).await;
    }

    async fn installed_native_registry_snapshot() {
        let fixture = PasteIpc::new();
        let (view, _producer) = fixture.attach();
        let mut output = view.output.lock().await;
        let mut views = fixture.bridge.views.lock().unwrap();
        let terminal = &view.terminal;
        let sampled = Instant::now();
        let epoch = ResizeEpoch {
            agent: terminal.agent_epoch,
            owner: Uuid::new_v4(),
        };
        let lease = NativeLease::fresh(Uuid::new_v4(), epoch, sampled + INPUT_LEASE_TTL);
        views.publish_lease(terminal.view_id, &lease);
        output.status.epoch = Some(epoch);
        output.status.committed.revision = 2;
        views.restored_writers.insert(
            terminal.view_id,
            RestoredWriter {
                source: Arc::new(ObserverSource::Local),
                upgrade: None,
                committed_grid: output.status.committed,
                acknowledged_grid: None,
                confirming: false,
                confirmed: false,
            },
        );
        output.applied_revision = 2;
        output.renderer_id = Some(Uuid::new_v4());
        let chunk = Chunk {
            writable: true,
            paste_incarnation: Some(lease.incarnation),
            ..Chunk::empty()
        };
        let mut unregistered = terminal.clone();
        unregistered.view_id = Uuid::new_v4();
        assert!(
            views
                .installed_view_witness(&view, &unregistered, &output, &chunk, false, sampled)
                .is_none()
        );
        let grid = output.status.committed;
        for acknowledgement in [
            None,
            Some(CommittedGeometry {
                revision: 1,
                ..grid
            }),
            Some(grid),
        ] {
            views
                .restored_writers
                .get_mut(&terminal.view_id)
                .unwrap()
                .acknowledged_grid = acknowledgement;
            let observed = views
                .installed_view_witness(&view, terminal, &output, &chunk, false, sampled)
                .unwrap();
            assert_eq!(observed.terminal, terminal);
            assert_eq!(observed.app_pid, std::process::id());
            assert_eq!(observed.client_pid, view.client_pid);
            assert_eq!(observed.owner_directory, view.directory.as_path());
            let control = observed.control.unwrap();
            if acknowledgement == Some(grid) {
                assert_eq!(control.acknowledged_grid, Some(grid));
                assert_eq!(control.writable, Some(true));
                assert!(control.restored_writer);
                let observed_lease = control.lease.unwrap();
                assert_eq!(observed_lease.epoch, epoch);
                assert_eq!(observed_lease.incarnation, lease.incarnation);
                assert_eq!(
                    u128::from(observed_lease.remaining_us),
                    INPUT_LEASE_TTL.as_micros()
                );
            } else {
                assert_eq!(control.writable, None);
                assert!(control.acknowledged_grid.is_none() && control.lease.is_none());
            }
        }
        views.writer_candidates.insert(
            terminal.target.runtime_id,
            WriterCandidate {
                view_id: terminal.view_id,
                allocation: Weak::new(),
                proof: None,
            },
        );
        assert!(
            views
                .installed_view_witness(&view, terminal, &output, &chunk, false, sampled)
                .unwrap()
                .control
                .unwrap()
                .lease
                .is_none()
        );
        views.forget_writer_candidate(terminal);
        assert!(
            views
                .installed_view_witness(&view, terminal, &output, &chunk, true, sampled)
                .unwrap()
                .control
                .is_none()
        );
        assert!(
            views
                .installed_view_witness(&view, terminal, &output, &chunk, false, lease.deadline)
                .unwrap()
                .control
                .unwrap()
                .lease
                .is_none()
        );
    }

    #[tokio::test]
    async fn w3_restored_view_authority() {
        let ipc = PasteIpc::new();
        let (observer, _observer_output) = ipc.attach();
        let status = observer.output.lock().await.status.clone();
        let observer_id = observer.terminal.view_id.to_string();
        let old_incarnation = Uuid::new_v4();
        let epoch = ResizeEpoch {
            agent: ipc.agent,
            owner: Uuid::new_v4(),
        };
        let size = status.committed.size;
        let expected = TerminalInventoryBinding {
            agent_pid: 12,
            session_id: Uuid::new_v4(),
            operation_id: Some(Uuid::new_v4()),
            workspace_id: Some(Uuid::new_v4()),
        };
        let acknowledgement = GridAcknowledgement {
            renderer_id: Uuid::new_v4(),
            epoch: status.epoch,
            revision: status.committed.revision,
            size,
            focused: false,
        };
        let runtime = Runtime {
            session_id: expected.session_id,
            runtime_id: ipc.target.runtime_id,
            tmux_name: "fixture".into(),
            pane_id: ipc.target.pane.clone(),
            command: "codex".into(),
            pane_pid: Some(ipc.target.pid),
            exited: false,
            width: size.cols,
            height: size.rows,
            origin: RuntimeOrigin::Managed,
            workspace_id: expected.workspace_id,
            operation_id: expected.operation_id,
        };
        assert!(
            AttachmentMode::Observer
                .prepare_control(&observer, &status)
                .await
                .unwrap()
                .is_none()
        );
        assert!(
            ipc.bridge
                .confirm_writer(observer.terminal.clone(), expected)
                .await
                .is_err()
        );
        assert!(
            ipc.bridge
                .acknowledge_grid(&observer_id, acknowledgement)
                .await
                .is_err()
        );
        assert!(!ipc.bridge.read(&observer_id).await.unwrap().writable);
        assert!(
            ipc.input(&observer, old_incarnation, b'x')
                .await
                .unwrap()
                .is_err()
        );
        assert!(
            ipc.bridge
                .resize(&observer_id, size, epoch, old_incarnation)
                .await
                .is_err()
        );
        ipc.no_request().await;

        let upgrade_from = |view: &View| TerminalObserverUpgrade {
            restoration: TerminalRestoration {
                previous: view.terminal.clone(),
                agent_pid: expected.agent_pid,
                session_id: expected.session_id,
                operation_id: expected.operation_id,
            },
            owner: TerminalObserverOwner::Local,
        };
        let runtime_id = ipc.target.runtime_id.to_string();
        let (unregistered, _unregistered_output) = ipc.attach();
        let (retired, _output) = ipc.attach();
        {
            let mut views = ipc.bridge.views.lock().unwrap();
            for view in [&observer, &retired] {
                views
                    .observers
                    .insert(view.terminal.view_id, Arc::new(ObserverSource::Local));
            }
        }
        ipc.bridge.detach(&retired.terminal.view_id.to_string());
        let mut wrong_owner = upgrade_from(&observer);
        wrong_owner.owner = TerminalObserverOwner::History {
            source_id: Uuid::new_v4(),
        };
        let mut wrong_scope = upgrade_from(&observer);
        wrong_scope.restoration.previous.agent_epoch = Uuid::new_v4();
        for upgrade in [
            upgrade_from(&unregistered),
            upgrade_from(&retired),
            wrong_owner,
            wrong_scope,
        ] {
            assert!(
                ipc.bridge
                    .upgrade_observer(&runtime_id, upgrade)
                    .await
                    .is_err()
            );
            assert!(
                ipc.bridge
                    .views
                    .lock()
                    .unwrap()
                    .writer_candidates
                    .is_empty()
            );
        }
        ipc.bridge
            .detach(&unregistered.terminal.view_id.to_string());
        ipc.no_request().await;

        let (other_candidate, _output) = ipc.attach();
        let other_id = other_candidate.terminal.view_id;
        let reservation = ipc
            .bridge
            .reserve(0, Some((ipc.target.runtime_id, other_id)))
            .unwrap();
        ipc.bridge
            .views
            .lock()
            .unwrap()
            .writer_candidates
            .get_mut(&ipc.target.runtime_id)
            .unwrap()
            .proof = Some((expected, Instant::now() + WRITER_CANDIDATE_TTL));
        let mut wrong_session = upgrade_from(&observer);
        wrong_session.restoration.session_id = Uuid::new_v4();
        let (result, ()) = tokio::join!(
            ipc.bridge.upgrade_observer(&runtime_id, wrong_session),
            ipc.reply_inventory(expected.agent_pid, vec![runtime.clone()])
        );
        assert!(
            result
                .err()
                .unwrap()
                .to_string()
                .contains("not corroborated")
        );
        let (stale, ()) = tokio::join!(
            ipc.bridge
                .upgrade_observer(&runtime_id, upgrade_from(&observer)),
            async {
                let (peer, request) = ipc.receive().await;
                assert!(matches!(request, Request::Health {}));
                PasteIpc::reply(
                    peer,
                    Response::Health {
                        agent_pid: expected.agent_pid,
                        remote_execution_enabled: false,
                    },
                );
                let (peer, request) = ipc.receive().await;
                assert!(matches!(request, Request::List {}));
                ipc.bridge
                    .views
                    .lock()
                    .unwrap()
                    .observers
                    .insert(observer.terminal.view_id, Arc::new(ObserverSource::Local));
                PasteIpc::reply(
                    peer,
                    Response::Runtimes {
                        runtimes: vec![runtime.clone()],
                    },
                );
            }
        );
        assert!(
            stale
                .err()
                .unwrap()
                .to_string()
                .contains("observer is no longer current")
        );
        ipc.no_request().await;
        {
            let views = ipc.bridge.views.lock().unwrap();
            assert!(
                views
                    .writer_candidate(&other_candidate.terminal, expected)
                    .is_ok()
            );
            assert!(views.restored_writers.is_empty());
        }
        ipc.bridge.detach(&other_id.to_string());
        drop(reservation);
        ipc.no_request().await;

        let (current, ()) = tokio::join!(
            ipc.bridge
                .upgrade_observer(&runtime_id, upgrade_from(&observer)),
            ipc.probe_local_upgrade(&observer, expected.agent_pid, runtime.clone())
        );
        assert!(current.is_err());
        assert!(
            ipc.bridge
                .views
                .lock()
                .unwrap()
                .writer_candidates
                .is_empty()
        );

        let (changed, ()) = tokio::join!(
            ipc.bridge
                .upgrade_observer(&runtime_id, upgrade_from(&observer)),
            async {
                let (peer, mut status) = ipc
                    .local_upgrade_open(&observer, expected.agent_pid, runtime.clone())
                    .await;
                status.terminal.target.generation = Uuid::new_v4();
                PasteIpc::reply(peer, Response::TerminalOpened { status });
            }
        );
        assert_eq!(
            changed.err().unwrap().to_string(),
            "Terminal attachment identity changed"
        );
        assert!(
            ipc.bridge
                .views
                .lock()
                .unwrap()
                .writer_candidates
                .is_empty()
        );

        let (replacement, _output) = ipc.attach();
        let runtime_uuid = ipc.target.runtime_id;
        let (superseded, reservation) = tokio::join!(
            ipc.bridge
                .upgrade_observer(&runtime_id, upgrade_from(&observer)),
            async {
                let (peer, status) = ipc
                    .local_upgrade_open(&observer, expected.agent_pid, runtime.clone())
                    .await;
                let reservation = ipc
                    .bridge
                    .reserve(0, Some((runtime_uuid, replacement.terminal.view_id)))
                    .unwrap();
                PasteIpc::reply(peer, Response::TerminalOpened { status });
                reservation
            }
        );
        assert_eq!(
            superseded.err().unwrap().to_string(),
            "Terminal candidate is no longer current"
        );
        {
            let views = ipc.bridge.views.lock().unwrap();
            let current = &views.writer_candidates[&ipc.target.runtime_id];
            assert_eq!(current.view_id, replacement.terminal.view_id);
            assert!(current.proof.is_none());
            assert!(views.restored_writers.is_empty());
        }
        ipc.bridge.detach(&replacement.terminal.view_id.to_string());
        drop(reservation);
        ipc.no_request().await;

        let (reconnect, ()) = tokio::join!(
            ipc.bridge
                .restore_attachment(&runtime_id, upgrade_from(&retired).restoration),
            async {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::OpenTerminal { runtime_id, .. } if runtime_id == ipc.target.runtime_id)
                );
                PasteIpc::reply(
                    peer,
                    Response::Error {
                        message: "Probe only".into(),
                    },
                );
            }
        );
        assert!(reconnect.is_err());

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Confirmation {
            UnacknowledgedGrid,
            ChangedGrid,
            Competing,
            ReplacedDuringProof,
            ReplacedDuringGrant,
            ReplacedDuringGrantProof,
            Current,
            PasteExpiry,
            ReleaseStatusGap,
            ReleaseChanged,
            InputRefused,
            InputRecovering,
            InputStatusGap,
            InputChanged,
            StatusBeforeRenewalLoss,
        }
        let mut paste_observer: Option<(Arc<View>, PtyPublisher, Arc<Allocation>, Uuid)> = None;
        for scenario in [
            Confirmation::UnacknowledgedGrid,
            Confirmation::ChangedGrid,
            Confirmation::Competing,
            Confirmation::ReplacedDuringProof,
            Confirmation::ReplacedDuringGrant,
            Confirmation::ReplacedDuringGrantProof,
            Confirmation::ReleaseStatusGap,
            Confirmation::ReleaseChanged,
            Confirmation::InputRefused,
            Confirmation::InputRecovering,
            Confirmation::InputStatusGap,
            Confirmation::InputChanged,
            Confirmation::StatusBeforeRenewalLoss,
            Confirmation::PasteExpiry,
            Confirmation::Current,
        ] {
            let observer = paste_observer.as_ref().map_or(&observer, |(view, ..)| view);
            let epoch = ResizeEpoch {
                agent: ipc.agent,
                owner: Uuid::new_v4(),
            };
            let (restoration, source) = ipc
                .bridge
                .admit_observer_upgrade(&runtime_id, upgrade_from(observer))
                .unwrap();
            let mode = AttachmentMode::Restore(restoration);
            let allocation = ipc.bridge.reserve(0, None).unwrap();
            let (candidate, output) = ipc.attach_with_slots(Arc::downgrade(&allocation), 2);
            let id = candidate.terminal.view_id;
            let wire_id = id.to_string();
            let proof = candidate.output.lock().await.status.clone();
            assert_ne!(observer.terminal.view_id, id);
            assert!(
                mode.check_opened(&TerminalView {
                    target: remote_sessions_host::model::TerminalTarget {
                        generation: Uuid::new_v4(),
                        ..proof.terminal.target.clone()
                    },
                    ..proof.terminal.clone()
                })
                .is_err()
            );
            let (binding, ()) = tokio::join!(
                mode.prepare_control(&candidate, &proof),
                ipc.reply_inventory(expected.agent_pid, vec![runtime.clone()])
            );
            assert_eq!(binding.unwrap(), Some(expected));
            {
                let mut views = ipc.bridge.views.lock().unwrap();
                views.writer_candidates.insert(
                    ipc.target.runtime_id,
                    WriterCandidate {
                        view_id: id,
                        allocation: Weak::new(),
                        proof: Some((expected, Instant::now() + WRITER_CANDIDATE_TTL)),
                    },
                );
                views.restored_writers.insert(
                    id,
                    RestoredWriter {
                        source: source.owner.clone(),
                        upgrade: Some(source),
                        committed_grid: proof.committed,
                        acknowledged_grid: None,
                        confirming: false,
                        confirmed: false,
                    },
                );
            }
            assert!(
                ipc.input(&candidate, old_incarnation, b'x')
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(
                ipc.bridge
                    .resize(&wire_id, size, epoch, old_incarnation)
                    .await
                    .is_err()
            );
            let mismatched = GridAcknowledgement {
                revision: acknowledgement.revision + 1,
                ..acknowledgement
            };
            assert!(
                ipc.bridge
                    .acknowledge_grid(&wire_id, mismatched)
                    .await
                    .unwrap_err()
                    .to_string()
                    .contains("stale or mismatched")
            );
            let registry = &ipc.bridge.views;
            let observer_view = observer.terminal.view_id;
            let confirm = |current, replace| {
                ipc.bridge.confirm_writer_with(
                    proof.terminal.clone(),
                    expected,
                    async move |view, restored| {
                        assert_eq!(view.terminal.target.runtime_id, runtime.runtime_id);
                        let writer = restored.unwrap();
                        assert!(matches!(writer.source.as_ref(), ObserverSource::Local));
                        if replace {
                            tokio::task::yield_now().await;
                            registry
                                .lock()
                                .unwrap()
                                .observers
                                .insert(observer_view, Arc::new(ObserverSource::Local));
                        }
                        writer.check_grid(current, size)
                    },
                    async |_, _, writer, granted_epoch| {
                        assert!(
                            scenario != Confirmation::ReplacedDuringGrant,
                            "Stale upgrade reached grid proof"
                        );
                        assert_eq!(granted_epoch, epoch);
                        if scenario == Confirmation::ReplacedDuringGrantProof {
                            tokio::task::yield_now().await;
                            registry
                                .lock()
                                .unwrap()
                                .observers
                                .insert(observer_view, Arc::new(ObserverSource::Local));
                        }
                        writer.check_grid(proof.committed, size)
                    },
                )
            };
            if scenario == Confirmation::UnacknowledgedGrid {
                assert!(
                    confirm(proof.committed, false)
                        .await
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("grid acknowledgement")
                );
                assert!(candidate.closed());
                ipc.no_request().await;
                continue;
            }

            {
                let mut output = candidate.output.lock().await;
                output.renderer_id = Some(Uuid::new_v4());
                ipc.bridge
                    .views
                    .lock()
                    .unwrap()
                    .restored_writers
                    .get_mut(&id)
                    .unwrap()
                    .acknowledged_grid = Some(proof.committed);
            }
            let changed_grid = CommittedGeometry {
                revision: proof.committed.revision + 1,
                intent: Some(remote_sessions_host::model::ResizeIntent {
                    epoch,
                    id: Uuid::new_v4(),
                }),
                ..proof.committed
            };
            if scenario == Confirmation::ChangedGrid {
                assert!(
                    confirm(changed_grid, false)
                        .await
                        .err()
                        .unwrap()
                        .to_string()
                        .contains("Terminal grid changed")
                );
                assert!(candidate.closed());
                ipc.no_request().await;
                continue;
            }
            if scenario == Confirmation::ReplacedDuringProof {
                assert!(confirm(proof.committed, true).await.is_err());
                assert!(candidate.closed());
                assert!(candidate.control.lock().await.lease.is_none());
                assert!(
                    ipc.bridge
                        .views
                        .lock()
                        .unwrap()
                        .writer_candidates
                        .is_empty()
                );
                ipc.no_request().await;
                continue;
            }
            let token = Uuid::new_v4();
            let competing = scenario == Confirmation::Competing;
            let replace_during_grant = scenario == Confirmation::ReplacedDuringGrant;
            let stale_grant =
                replace_during_grant || scenario == Confirmation::ReplacedDuringGrantProof;
            let (result, ()) = tokio::join!(confirm(proof.committed, false), async {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::AcquireTerminal { terminal } if terminal == candidate.terminal)
                );
                let response = if competing {
                    Response::Error {
                        message: "Another owner".into(),
                    }
                } else {
                    Response::TerminalControl { token, epoch }
                };
                if replace_during_grant {
                    ipc.bridge
                        .views
                        .lock()
                        .unwrap()
                        .observers
                        .insert(observer.terminal.view_id, Arc::new(ObserverSource::Local));
                }
                PasteIpc::reply(peer, response);
                if stale_grant {
                    ipc.release(token).await;
                }
            });
            assert_eq!(result.is_err(), competing || stale_grant);
            assert!(confirm(proof.committed, false).await.is_err());
            if stale_grant {
                assert!(candidate.closed());
                assert!(candidate.control.lock().await.lease.is_none());
                assert!(
                    ipc.bridge
                        .views
                        .lock()
                        .unwrap()
                        .writer_candidates
                        .is_empty()
                );
                ipc.no_request().await;
                continue;
            }
            if competing {
                assert!(candidate.closed());
                assert!(ipc.bridge.read(&observer_id).await.unwrap().observer_ready);
                assert!(
                    ipc.input(&candidate, old_incarnation, b'x')
                        .await
                        .unwrap()
                        .is_err()
                );
                assert!(
                    ipc.bridge
                        .resize(&wire_id, size, epoch, old_incarnation)
                        .await
                        .is_err()
                );
                continue;
            }
            candidate.output.lock().await.status.epoch = Some(epoch);
            let writable = ipc.bridge.read(&wire_id).await.unwrap();
            assert!(writable.writable && !writable.observer_ready);
            let fresh = writable.paste_incarnation.unwrap();
            assert_ne!(fresh, old_incarnation);
            if let Some((_, _, _, expired)) = &paste_observer {
                assert_ne!(fresh, *expired);
                assert!(
                    ipc.input(&candidate, *expired, b'x')
                        .await
                        .unwrap()
                        .is_err()
                );
            }
            assert!(
                ipc.input(&candidate, old_incarnation, b'x')
                    .await
                    .unwrap()
                    .is_err()
            );
            assert!(
                ipc.bridge
                    .resize(&wire_id, size, epoch, old_incarnation)
                    .await
                    .is_err()
            );
            let send = ipc.input(&candidate, fresh, b'n');
            let (peer, request) = ipc.receive().await;
            assert!(
                matches!(request, Request::Input { token: current, sequence: 0, data, paste: false, .. }
                if current == token && data == b"n")
            );
            PasteIpc::reply(peer, Response::Accepted {});
            send.await.unwrap().unwrap();
            let (resized, ()) =
                tokio::join!(ipc.bridge.resize(&wire_id, size, epoch, fresh), async {
                    let (peer, request) = ipc.receive().await;
                    assert!(matches!(request, Request::ResizeTerminal {
                    terminal, token: current, sequence: 0, size: proposed
                } if terminal == candidate.terminal && current == token && proposed == size));
                    PasteIpc::reply(
                        peer,
                        Response::Resize {
                            resize: ResizeResult::Busy {
                                terminal: candidate.terminal.clone(),
                                size,
                            },
                        },
                    );
                });
            assert!(matches!(resized.unwrap(), ResizeResult::Busy { .. }));
            result.unwrap();
            if scenario == Confirmation::StatusBeforeRenewalLoss {
                let (renew, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::Renew { token: current, .. } if current == token)
                );
                assert!(!ipc.bridge.views.lock().unwrap().observers.contains_key(&id));
                let mut publisher = PtyPublisher::new(output);
                let first = vec![b'x'; OUTPUT_CHUNK_SIZE];
                assert!(candidate.publish(&mut publisher, PtyRead::Bytes(&first)));
                candidate.output.lock().await.refresh_at = Instant::now();
                let (head, ()) = tokio::join!(ipc.bridge.read(&wire_id), async {
                    let (peer, request) = ipc.receive().await;
                    assert!(
                        matches!(request, Request::TerminalStatus { terminal } if terminal == candidate.terminal)
                    );
                    PasteIpc::reply(
                        peer,
                        Response::Error {
                            message: "Status unavailable".into(),
                        },
                    );
                });
                let head = head.unwrap();
                assert_eq!(head.data, first);
                assert!(!head.writable && !head.observer_ready && !head.closed);
                assert!(candidate.output_only() && !candidate.mutation_grid_ready());
                {
                    let views = ipc.bridge.views.lock().unwrap();
                    assert!(Arc::ptr_eq(&views.live[&id], &candidate));
                    assert!(views.output_drains[&id] <= Instant::now() + DRAIN_TIMEOUT);
                    assert!(!views.control_samples.contains_key(&id));
                }
                PasteIpc::reply(
                    renew,
                    Response::Error {
                        message: "Renewal refused".into(),
                    },
                );
                ipc.release(token).await;
                assert!(ipc.input(&candidate, fresh, b'x').await.unwrap().is_err());
                assert!(candidate.publish(&mut publisher, PtyRead::Bytes(b"delayed EOF tail")));
                candidate.retire(Retirement::Eof);
                let tail = ipc.bridge.read(&wire_id).await.unwrap();
                assert_eq!(tail.data, b"delayed EOF tail");
                assert!(!tail.writable && !tail.closed);
                assert_eq!(
                    ipc.bridge.read(&wire_id).await.unwrap().closure,
                    Some(TerminalClosure::Eof)
                );
                assert!(ipc.bridge.read(&wire_id).await.is_err());
                ipc.no_request().await;
                continue;
            }
            let paste_ack = if scenario == Confirmation::PasteExpiry {
                let staged = ipc.stage(&candidate, fresh, 1).await;
                let commit = ipc.invoke(&candidate, fresh, 1, PasteAction::Commit { bytes: 1 });
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::PasteCommit { binding, bytes: 1 } if binding == staged)
                );
                let receipt = Uuid::new_v4();
                PasteIpc::reply(
                    peer,
                    Response::Paste {
                        paste: PasteResult::Committed { receipt },
                    },
                );
                assert_eq!(commit.await.unwrap(), PasteResult::Committed { receipt });
                {
                    let mut control = candidate.control.lock().await;
                    control.lease.as_mut().unwrap().deadline = Instant::now();
                    candidate.publish_control(&control);
                }
                assert!(!refresh_control_attempt(&candidate, true, Instant::now).await);
                assert!(ipc.input(&candidate, fresh, b'x').await.unwrap().is_err());
                let pending = ipc.bridge.read(&wire_id).await.unwrap();
                assert!(!pending.writable && !pending.observer_ready);
                assert_eq!(
                    pending.paste_completion,
                    Some(PasteCompletion {
                        incarnation: fresh,
                        operation: 1
                    })
                );
                assert_eq!(
                    ipc.invoke(
                        &candidate,
                        fresh,
                        1,
                        PasteAction::Ack {
                            receipt: Uuid::nil().to_string()
                        },
                    )
                    .await
                    .unwrap(),
                    PasteResult::Stale {}
                );
                let ack = ipc.invoke(
                    &candidate,
                    fresh,
                    1,
                    PasteAction::Ack {
                        receipt: receipt.to_string(),
                    },
                );
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::PasteAck { binding, receipt: key } if binding == staged && key == receipt)
                );
                PasteIpc::reply(
                    peer,
                    Response::Paste {
                        paste: PasteResult::Acknowledged { writable: true },
                    },
                );
                Some(ack)
            } else {
                None
            };
            let failed_input = if matches!(
                scenario,
                Confirmation::InputRefused
                    | Confirmation::InputRecovering
                    | Confirmation::InputStatusGap
                    | Confirmation::InputChanged
            ) {
                let send = ipc.input(&candidate, fresh, b'f');
                let (peer, request) = ipc.receive().await;
                assert!(matches!(
                    request,
                    Request::Input { runtime_id, token: current, sequence: 1, data, paste: false }
                        if runtime_id == candidate.terminal.target.runtime_id
                            && current == token && data == b"f"
                ));
                match scenario {
                    Confirmation::InputRefused => PasteIpc::reply(
                        peer,
                        Response::Error {
                            message: "Input refused".into(),
                        },
                    ),
                    Confirmation::InputRecovering => PasteIpc::reply(
                        peer,
                        Response::ControlRecovering {
                            paste_admission: PasteAdmission::PriorSendUnknown,
                        },
                    ),
                    _ => drop(peer),
                }
                Some(send)
            } else {
                if paste_ack.is_none() {
                    let (peer, request) = ipc.receive().await;
                    assert!(
                        matches!(request, Request::Renew { token: current, .. } if current == token)
                    );
                    PasteIpc::reply(
                        peer,
                        Response::Error {
                            message: "Refused".into(),
                        },
                    );
                }
                None
            };
            let (release, request) = ipc.receive().await;
            assert!(matches!(request, Request::Release { token: current, .. } if current == token));
            {
                let views = ipc.bridge.views.lock().unwrap();
                assert!(Arc::ptr_eq(&views.live[&id], &candidate));
                assert!(Arc::ptr_eq(
                    &views.observers[&id],
                    &views.restored_writers[&id].source
                ));
                assert!(candidate.release_pending(&views));
                let sample = &views.control_samples[&id];
                assert!(sample.lease.is_none());
                assert_eq!(
                    sample.paste_admission,
                    (scenario == Confirmation::InputRecovering)
                        .then_some(PasteAdmission::PriorSendUnknown)
                );
            }
            assert!(!refresh_control_attempt(&candidate, true, Instant::now).await);
            assert!(!refresh_control_attempt(&candidate, false, Instant::now).await);
            assert_eq!(
                ipc.bridge
                    .upgrade_observer(&runtime_id, upgrade_from(&candidate))
                    .await
                    .err()
                    .unwrap()
                    .to_string(),
                "Terminal observer is no longer current"
            );
            assert!(ipc.input(&candidate, fresh, b'x').await.unwrap().is_err());
            assert!(
                ipc.bridge
                    .resize(&wire_id, size, epoch, fresh)
                    .await
                    .is_err()
            );
            let mut publisher = PtyPublisher::new(output);
            let terminal_outcome = matches!(
                scenario,
                Confirmation::ReleaseStatusGap
                    | Confirmation::ReleaseChanged
                    | Confirmation::InputStatusGap
                    | Confirmation::InputChanged
            );
            if terminal_outcome {
                let first = vec![b'x'; OUTPUT_CHUNK_SIZE];
                assert!(candidate.publish(&mut publisher, PtyRead::Bytes(&first)));
                assert!(candidate.publish(&mut publisher, PtyRead::Bytes(b"second")));
                candidate.output.lock().await.refresh_at = Instant::now();
                let (read, ()) = tokio::join!(ipc.bridge.read(&wire_id), async {
                    let (peer, request) = ipc.receive().await;
                    assert!(
                        matches!(request, Request::TerminalStatus { terminal } if terminal == candidate.terminal)
                    );
                    let reply = match scenario {
                        Confirmation::ReleaseChanged => Response::TerminalChanged {},
                        Confirmation::InputChanged => {
                            let mut status = proof.clone();
                            status.terminal.target.generation = Uuid::new_v4();
                            Response::TerminalStatus { status }
                        }
                        _ => Response::Error {
                            message: "Status unavailable".into(),
                        },
                    };
                    PasteIpc::reply(peer, reply);
                });
                if matches!(
                    scenario,
                    Confirmation::ReleaseChanged | Confirmation::InputChanged
                ) {
                    assert!(read.err().unwrap().to_string().contains("identity changed"));
                    assert!(candidate.closed());
                    assert!(!ipc.bridge.views.lock().unwrap().observers.contains_key(&id));
                } else {
                    let read = read.unwrap();
                    assert_eq!(read.data, first);
                    assert!(!read.closed && !read.writable && !read.observer_ready);
                    assert!(Arc::ptr_eq(
                        &ipc.bridge.views.lock().unwrap().live[&id],
                        &candidate
                    ));
                    candidate.retire(Retirement::Eof);
                    let second = ipc.bridge.read(&wire_id).await.unwrap();
                    assert_eq!(second.data, b"second");
                    assert!(!second.closed && !second.writable);
                    assert_eq!(
                        ipc.bridge.read(&wire_id).await.unwrap().closure,
                        Some(TerminalClosure::Eof)
                    );
                }
            } else {
                assert!(candidate.publish(&mut publisher, PtyRead::Bytes(b"registering")));
                let gap = ipc.bridge.read(&wire_id).await.unwrap();
                assert_eq!(gap.data, b"registering");
                assert!(!gap.closed && !gap.writable && !gap.observer_ready);
                assert!(gap.paste_completion.is_none());
                if scenario == Confirmation::InputRecovering {
                    assert_eq!(gap.paste_admission, Some(PasteAdmission::PriorSendUnknown));
                }
            }
            if let Some(send) = &failed_input {
                assert!(!send.is_finished());
            }
            PasteIpc::reply(release, Response::Accepted {});
            if let Some(ack) = paste_ack {
                assert_eq!(
                    ack.await.unwrap(),
                    PasteResult::Acknowledged { writable: false }
                );
                assert_eq!(
                    ipc.invoke(&candidate, fresh, 1, PasteAction::Commit { bytes: 1 })
                        .await
                        .unwrap(),
                    PasteResult::Stale {}
                );
            }
            if let Some(send) = failed_input {
                let error = send.await.unwrap().unwrap_err();
                let expected = match scenario {
                    Confirmation::InputRefused => "Input refused",
                    Confirmation::InputRecovering => {
                        "Unexpected input response; input was not retried"
                    }
                    _ => "Input outcome unknown; input was not retried",
                };
                assert_eq!(error.to_string(), expected);
            }
            if terminal_outcome {
                ipc.no_request().await;
                assert!(ipc.bridge.read(&wire_id).await.is_err());
                assert!(!ipc.bridge.views.lock().unwrap().observers.contains_key(&id));
                continue;
            }
            tokio::time::timeout(Duration::from_secs(1), async {
                loop {
                    {
                        let views = ipc.bridge.views.lock().unwrap();
                        if views.observers.contains_key(&id) && candidate.observer_ready(&views) {
                            break;
                        }
                    }
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
            })
            .await
            .expect("Retained observer was not registered");
            ipc.no_request().await;
            assert!(candidate.control.lock().await.lease.is_none());
            assert!(confirm(proof.committed, false).await.is_err());
            assert!(ipc.input(&candidate, fresh, b'x').await.unwrap().is_err());
            assert!(
                ipc.bridge
                    .resize(&wire_id, size, epoch, fresh)
                    .await
                    .is_err()
            );
            assert!(candidate.publish(&mut publisher, PtyRead::Bytes(b"still live")));
            let live = ipc.bridge.read(&wire_id).await.unwrap();
            assert_eq!(live.data, b"still live");
            assert!(
                !live.closed
                    && !live.writable
                    && live.observer_ready
                    && live.paste_incarnation.is_none()
            );
            assert!(Arc::ptr_eq(&ipc.bridge.view(&wire_id).unwrap(), &candidate));
            let (recovered, ()) = tokio::join!(
                ipc.bridge
                    .upgrade_observer(&runtime_id, upgrade_from(&candidate)),
                ipc.probe_local_upgrade(&candidate, expected.agent_pid, runtime.clone())
            );
            assert_eq!(
                recovered.err().unwrap().to_string(),
                "Attachment not authorized"
            );

            if scenario == Confirmation::PasteExpiry {
                paste_observer = Some((candidate, publisher, allocation, fresh));
                continue;
            }

            candidate.output.lock().await.refresh_at = Instant::now();
            let (read, ()) = tokio::join!(ipc.bridge.read(&wire_id), async {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::TerminalStatus { terminal } if terminal == candidate.terminal)
                );
                let mut status = proof.clone();
                status.terminal.target.generation = Uuid::new_v4();
                PasteIpc::reply(peer, Response::TerminalStatus { status });
            });
            assert!(read.err().unwrap().to_string().contains("identity changed"));
            assert!(ipc.bridge.read(&wire_id).await.is_err());
        }
        if let Some((observer, ..)) = paste_observer {
            ipc.bridge.detach(&observer.terminal.view_id.to_string());
        }
        ipc.bridge.detach(&observer_id);
        ipc.no_request().await;
    }

    #[tokio::test]
    async fn w3_restored_view_authority_preserves_in_flight_eof() {
        let ipc = PasteIpc::new();
        let allocation = ipc.bridge.reserve(0, None).unwrap();
        let (view, output) = ipc.attach_with_allocation(Arc::downgrade(&allocation));
        let id = view.terminal.view_id;
        let wire_id = id.to_string();
        let (token, _, _) = ipc.grant(&view).await;
        let renewal = start_control_loop(&view, true);
        let (peer, request) = ipc.receive().await;
        assert!(matches!(request, Request::Renew { token: current, .. } if current == token));

        let mut publisher = PtyPublisher::new(output);
        let tail = b"final output";
        assert!(view.publish(&mut publisher, PtyRead::Bytes(tail)));
        let eof_at = Instant::now();
        view.retire(Retirement::Eof);
        let expires = ipc.bridge.views.lock().unwrap().drains[&id].expires;
        assert!(expires >= eof_at + EOF_TTL);
        drop(publisher);
        drop(allocation);

        PasteIpc::reply(
            peer,
            Response::Error {
                message: "Refused".into(),
            },
        );
        ipc.release(token).await;
        renewal.await.unwrap();
        {
            let views = ipc.bridge.views.lock().unwrap();
            let drain = &views.drains[&id];
            assert!(Arc::ptr_eq(&drain.view, &view));
            assert_eq!(drain.expires, expires);
            assert!(!views.control_samples.contains_key(&id));
        }
        assert!(view.control.lock().await.lease.is_none());
        let buffered = ipc.bridge.read(&wire_id).await.unwrap();
        assert_eq!(buffered.data, tail);
        assert!(!buffered.closed && !buffered.writable);
        let eof = ipc.bridge.read(&wire_id).await.unwrap();
        assert_eq!(eof.closure, Some(TerminalClosure::Eof));
        assert!(eof.closed && !eof.writable && eof.data.is_empty());
        assert!(Instant::now() < expires);
        assert!(ipc.bridge.read(&wire_id).await.is_err());
        ipc.no_request().await;
    }

    #[tokio::test]
    async fn w3_restored_view_authority_expires_without_reacquiring() {
        let ipc = PasteIpc::new();
        for already_expired in [true, false] {
            let (view, output) = ipc.attach();
            let id = view.terminal.view_id;
            let wire_id = id.to_string();
            let (token, epoch, incarnation) = ipc.grant(&view).await;
            {
                let mut control = view.control.lock().await;
                control.lease.as_mut().unwrap().deadline = Instant::now()
                    + if already_expired {
                        Duration::ZERO
                    } else {
                        Duration::from_secs(2)
                    };
                view.publish_control(&control);
            }
            let renewal = start_control_loop(&view, true);
            let pending = if already_expired {
                None
            } else {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::Renew { token: current, .. } if current == token)
                );
                Some(peer)
            };
            ipc.release(token).await;
            if let Some(peer) = pending {
                assert!(
                    peer.send(encode_local_observation(&Response::Accepted {}).unwrap() + "\n")
                        .is_err()
                );
            }
            renewal.await.unwrap();
            assert!(view.control.lock().await.lease.is_none());
            assert!(
                ipc.bridge.views.lock().unwrap().control_samples[&id]
                    .lease
                    .is_none()
            );
            assert!(ipc.input(&view, incarnation, b'x').await.unwrap().is_err());
            let size = view.output.lock().await.status.committed.size;
            assert!(
                ipc.bridge
                    .resize(&wire_id, size, epoch, incarnation)
                    .await
                    .is_err()
            );
            let mut publisher = PtyPublisher::new(output);
            assert!(view.publish(&mut publisher, PtyRead::Bytes(b"after deadline")));
            let live = ipc.bridge.read(&wire_id).await.unwrap();
            assert_eq!(live.data, b"after deadline");
            assert!(!live.closed && !live.writable && live.paste_incarnation.is_none());
            ipc.bridge.detach(&wire_id);
            ipc.no_request().await;
        }
    }

    #[tokio::test]
    async fn w1_terminal_paste_lease_incarnation() {
        let ipc = PasteIpc::new();
        let (view, _output) = ipc.attach();
        let id = view.terminal.view_id.to_string();
        let (first, _, old) = ipc.grant(&view).await;
        let task = PasteIpc::refresh(&view);
        let (peer, request) = ipc.receive().await;
        assert!(matches!(request, Request::Renew { token, .. } if token == first));
        PasteIpc::reply(peer, Response::Accepted {});
        task.await.unwrap();
        assert_eq!(
            ipc.bridge.read(&id).await.unwrap().paste_incarnation,
            Some(old)
        );

        ipc.lose(&view, first).await;
        let (second, _, successor) = ipc.grant(&view).await;
        assert_ne!(old, successor);
        for action in [
            PasteAction::Stage {
                offset: 0,
                data: vec![1],
            },
            PasteAction::Commit { bytes: 1 },
            PasteAction::Ack {
                receipt: Uuid::new_v4().to_string(),
            },
        ] {
            assert_eq!(
                ipc.invoke(&view, old, 1, action).await.unwrap(),
                PasteResult::Stale {}
            );
        }
        ipc.no_request().await;

        let staged = ipc.stage(&view, successor, 2).await;
        assert_eq!(staged.token, second);
        ipc.lose(&view, second).await;
        let (third, epoch, current) = ipc.grant(&view).await;
        assert_ne!(successor, current);
        assert_eq!(
            ipc.invoke(
                &view,
                successor,
                2,
                PasteAction::Stage {
                    offset: 1,
                    data: vec![2]
                }
            )
            .await
            .unwrap(),
            PasteResult::Stale {}
        );
        assert_eq!(
            ipc.invoke(&view, successor, 2, PasteAction::Commit { bytes: 1 })
                .await
                .unwrap(),
            PasteResult::Stale {}
        );
        ipc.no_request().await;

        let staged = ipc.stage(&view, current, 3).await;
        assert_eq!((staged.token, staged.epoch), (third, epoch));
        let task = ipc.invoke(&view, current, 3, PasteAction::Commit { bytes: 1 });
        let (peer, request) = ipc.receive().await;
        assert!(matches!(request, Request::PasteCommit { binding, bytes: 1 } if binding == staged));
        let receipt = Uuid::new_v4();
        PasteIpc::reply(
            peer,
            Response::Paste {
                paste: PasteResult::Committed { receipt },
            },
        );
        assert_eq!(task.await.unwrap(), PasteResult::Committed { receipt });
        let mut control = view.control.lock().await;
        control.lease.as_mut().unwrap().deadline = Instant::now();
        view.publish_control(&control);
        drop(control);
        let completion = ipc.bridge.read(&id).await.unwrap();
        assert!(!completion.writable && completion.paste_incarnation.is_none());
        let completion = completion.paste_completion.unwrap();
        assert_eq!((completion.incarnation, completion.operation), (current, 3));
        assert!(
            ipc.bridge
                .input(&id, vec![b'x'], &current.to_string(), false)
                .await
                .is_err()
        );
        for (incarnation, operation, key) in [
            (old, 3, receipt),
            (current, 2, receipt),
            (current, 3, Uuid::new_v4()),
        ] {
            assert_eq!(
                ipc.invoke(
                    &view,
                    incarnation,
                    operation,
                    PasteAction::Ack {
                        receipt: key.to_string()
                    }
                )
                .await
                .unwrap(),
                PasteResult::Stale {}
            );
        }
        ipc.no_request().await;
        let task = ipc.invoke(
            &view,
            current,
            3,
            PasteAction::Ack {
                receipt: receipt.to_string(),
            },
        );
        let (peer, request) = ipc.receive().await;
        assert!(
            matches!(request, Request::PasteAck { binding, receipt: key } if binding == staged && key == receipt)
        );
        PasteIpc::reply(
            peer,
            Response::Paste {
                paste: PasteResult::Acknowledged { writable: false },
            },
        );
        assert_eq!(
            task.await.unwrap(),
            PasteResult::Acknowledged { writable: false }
        );
        assert!(view.control.lock().await.lease.is_none());
    }

    #[tokio::test]
    async fn w1_terminal_resize_reply_advances_sequence_while_paste_receipt_is_pending() {
        use remote_sessions_host::model::{CommittedGeometry, ResizeIntent};

        let ipc = PasteIpc::new();
        let (view, output) = ipc.attach();
        let id = view.terminal.view_id.to_string();
        let (token, epoch, incarnation) = ipc.grant(&view).await;
        let first_size = TerminalSize {
            cols: 111,
            rows: 34,
        };
        let bridge = ipc.bridge.clone();
        let resize_view = id.clone();
        let first_resize = tokio::spawn(async move {
            bridge
                .resize(&resize_view, first_size, epoch, incarnation)
                .await
        });
        let (resize_reply, request) = ipc.receive().await;
        let Request::ResizeTerminal {
            terminal,
            token: actual_token,
            sequence,
            size,
        } = request
        else {
            panic!("expected the first resize request");
        };
        assert_eq!(terminal, view.terminal);
        assert_eq!((actual_token, sequence, size), (token, 0, first_size));

        let staged = ipc.stage(&view, incarnation, 1).await;
        let commit = ipc.invoke(&view, incarnation, 1, PasteAction::Commit { bytes: 1 });
        let (commit_reply, request) = ipc.receive().await;
        assert!(matches!(request, Request::PasteCommit { binding, bytes: 1 } if binding == staged));
        output
            .send(PtyEvent::Bytes(Arc::new(Mutex::new(
                b"pending commit".to_vec(),
            ))))
            .await
            .unwrap();
        let pending = ipc.bridge.read(&id).await.unwrap();
        assert!(!pending.writable);
        assert!(pending.paste_incarnation.is_none());
        assert_eq!(
            pending.paste_completion,
            Some(PasteCompletion {
                incarnation,
                operation: 1
            })
        );
        let receipt = Uuid::new_v4();
        PasteIpc::reply(
            commit_reply,
            Response::Paste {
                paste: PasteResult::Committed { receipt },
            },
        );
        assert_eq!(commit.await.unwrap(), PasteResult::Committed { receipt });
        output
            .send(PtyEvent::Bytes(Arc::new(Mutex::new(b"committed".to_vec()))))
            .await
            .unwrap();
        let committed = ipc.bridge.read(&id).await.unwrap();
        assert!(!committed.writable);
        assert!(committed.paste_incarnation.is_none());
        let completion = committed.paste_completion.unwrap();
        assert_eq!(
            (completion.incarnation, completion.operation),
            (incarnation, 1)
        );

        let first_intent = ResizeIntent {
            id: Uuid::new_v4(),
            epoch,
        };
        let first_status = {
            let mut status = view.output.lock().await.status.clone();
            status.committed = CommittedGeometry {
                size: first_size,
                revision: 1,
                intent: Some(first_intent),
            };
            status
        };
        PasteIpc::reply(
            resize_reply,
            Response::Resize {
                resize: ResizeResult::Committed {
                    admission: first_intent,
                    status: first_status,
                },
            },
        );
        assert!(matches!(
            first_resize.await.unwrap().unwrap(),
            ResizeResult::Committed { admission, .. } if admission == first_intent
        ));
        {
            let control = view.control.lock().await;
            let lease = control.lease.as_ref().unwrap();
            assert_eq!(lease.resize_sequence, 1);
            assert_eq!(lease.pending_paste.as_ref().unwrap().receipt, Some(receipt));
        }

        let acknowledge = ipc.invoke(
            &view,
            incarnation,
            1,
            PasteAction::Ack {
                receipt: receipt.to_string(),
            },
        );
        let (ack_reply, request) = ipc.receive().await;
        assert!(
            matches!(request, Request::PasteAck { binding, receipt: actual } if binding == staged && actual == receipt)
        );
        PasteIpc::reply(
            ack_reply,
            Response::Paste {
                paste: PasteResult::Acknowledged { writable: true },
            },
        );
        assert_eq!(
            acknowledge.await.unwrap(),
            PasteResult::Acknowledged { writable: true }
        );

        let second_size = TerminalSize {
            cols: 119,
            rows: 38,
        };
        let bridge = ipc.bridge.clone();
        let resize_view = id;
        let second_resize = tokio::spawn(async move {
            bridge
                .resize(&resize_view, second_size, epoch, incarnation)
                .await
        });
        let (second_reply, request) = ipc.receive().await;
        let Request::ResizeTerminal { sequence, size, .. } = request else {
            panic!("expected the follow-up resize request");
        };
        assert_eq!((sequence, size), (1, second_size));
        let second_intent = ResizeIntent {
            id: Uuid::new_v4(),
            epoch,
        };
        let second_status = {
            let mut status = view.output.lock().await.status.clone();
            status.committed = CommittedGeometry {
                size: second_size,
                revision: 2,
                intent: Some(second_intent),
            };
            status
        };
        PasteIpc::reply(
            second_reply,
            Response::Resize {
                resize: ResizeResult::Committed {
                    admission: second_intent,
                    status: second_status,
                },
            },
        );
        assert!(matches!(
            second_resize.await.unwrap().unwrap(),
            ResizeResult::Committed { admission, .. } if admission == second_intent
        ));
    }

    #[tokio::test]
    async fn w1_terminal_resize_uncertainty_preserves_pending_paste_receipt() {
        let ipc = PasteIpc::new();
        let (view, _output) = ipc.attach();
        let id = view.terminal.view_id.to_string();
        let (token, epoch, incarnation) = ipc.grant(&view).await;
        let bridge = ipc.bridge.clone();
        let resize_view = id.clone();
        let size = TerminalSize {
            cols: 113,
            rows: 35,
        };
        let resize =
            tokio::spawn(
                async move { bridge.resize(&resize_view, size, epoch, incarnation).await },
            );
        let (resize_reply, request) = ipc.receive().await;
        assert!(
            matches!(request, Request::ResizeTerminal { token: actual, sequence: 0, .. } if actual == token)
        );

        let staged = ipc.stage(&view, incarnation, 1).await;
        let commit = ipc.invoke(&view, incarnation, 1, PasteAction::Commit { bytes: 1 });
        let (commit_reply, request) = ipc.receive().await;
        assert!(matches!(request, Request::PasteCommit { binding, bytes: 1 } if binding == staged));
        let receipt = Uuid::new_v4();
        PasteIpc::reply(
            commit_reply,
            Response::Paste {
                paste: PasteResult::Committed { receipt },
            },
        );
        assert_eq!(commit.await.unwrap(), PasteResult::Committed { receipt });

        let intent = remote_sessions_host::model::ResizeIntent {
            id: Uuid::new_v4(),
            epoch,
        };
        PasteIpc::reply(
            resize_reply,
            Response::Resize {
                resize: ResizeResult::Uncertain {
                    terminal: view.terminal.clone(),
                    intent,
                },
            },
        );
        assert!(matches!(
            resize.await.unwrap().unwrap(),
            ResizeResult::Uncertain { terminal, intent: actual }
                if terminal == view.terminal && actual == intent
        ));
        {
            let control = view.control.lock().await;
            let lease = control.lease.as_ref().unwrap();
            assert!(lease.deadline <= Instant::now());
            assert_eq!(lease.pending_paste.as_ref().unwrap().receipt, Some(receipt));
        }
        let completion = tokio::time::timeout(Duration::from_secs(1), ipc.bridge.read(&id))
            .await
            .unwrap()
            .unwrap();
        let completion = completion.paste_completion.unwrap();
        assert_eq!(
            (completion.incarnation, completion.operation),
            (incarnation, 1)
        );

        let acknowledge = ipc.invoke(
            &view,
            incarnation,
            1,
            PasteAction::Ack {
                receipt: receipt.to_string(),
            },
        );
        let (ack_reply, request) = ipc.receive().await;
        assert!(
            matches!(request, Request::PasteAck { binding, receipt: actual } if binding == staged && actual == receipt)
        );
        PasteIpc::reply(
            ack_reply,
            Response::Paste {
                paste: PasteResult::Acknowledged { writable: false },
            },
        );
        assert_eq!(
            acknowledge.await.unwrap(),
            PasteResult::Acknowledged { writable: false }
        );
        assert!(view.control.lock().await.lease.is_none());
    }

    #[tokio::test]
    async fn w1_terminal_output_progresses_while_control_ipc_is_pending() {
        let ipc = PasteIpc::new();
        let (view, output) = ipc.attach();
        let id = view.terminal.view_id.to_string();
        let (_, _, incarnation) = ipc.grant(&view).await;
        let stage = ipc.invoke(
            &view,
            incarnation,
            1,
            PasteAction::Stage {
                offset: 0,
                data: vec![b'x'],
            },
        );
        let (stage_reply, request) = ipc.receive().await;
        assert!(matches!(request, Request::PasteStage { .. }));
        output
            .send(PtyEvent::Bytes(Arc::new(Mutex::new(
                b"live output".to_vec(),
            ))))
            .await
            .unwrap();

        let chunk = tokio::time::timeout(Duration::from_millis(100), ipc.bridge.read(&id))
            .await
            .expect("terminal read must not wait on control IPC")
            .unwrap();
        assert_eq!(chunk.data, b"live output");
        assert!(chunk.writable);
        assert_eq!(chunk.paste_incarnation, Some(incarnation));
        assert!(chunk.paste_completion.is_none());

        PasteIpc::reply(
            stage_reply,
            Response::Paste {
                paste: PasteResult::Staged {},
            },
        );
        assert_eq!(stage.await.unwrap(), PasteResult::Staged {});
        let ready = tokio::time::timeout(Duration::from_secs(1), ipc.bridge.read(&id))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(ready.paste_incarnation, Some(incarnation));
    }

    #[tokio::test]
    async fn w1_terminal_paste_hold_suppresses_published_lease_authority() {
        let ipc = PasteIpc::new();
        let (view, output) = ipc.attach();
        let id = view.terminal.view_id.to_string();
        let (_, _, incarnation) = ipc.grant(&view).await;
        view.hold_paste(PasteAdmission::PriorSendUnknown);
        output
            .send(PtyEvent::Bytes(Arc::new(Mutex::new(b"held".to_vec()))))
            .await
            .unwrap();

        let chunk = ipc.bridge.read(&id).await.unwrap();
        assert!(!chunk.writable);
        assert!(chunk.paste_incarnation.is_none());
        assert!(chunk.paste_completion.is_none());
        assert_eq!(
            chunk.paste_admission,
            Some(PasteAdmission::PriorSendUnknown)
        );
        assert_eq!(
            view.control
                .lock()
                .await
                .lease
                .as_ref()
                .unwrap()
                .incarnation,
            incarnation
        );
    }

    #[tokio::test]
    async fn w1_terminal_paste_lost_reply() {
        let mut observed_effects = Vec::new();
        for apply in [false, true] {
            let ipc = PasteIpc::new();
            let (view, _output) = ipc.attach();
            let id = view.terminal.view_id.to_string();
            let (token, _, incarnation) = ipc.grant(&view).await;
            assert_eq!(
                ipc.bridge
                    .input(&id, vec![1], &incarnation.to_string(), true)
                    .await
                    .unwrap_err()
                    .to_string(),
                "PasteUnavailable"
            );
            let (staged, payload) = ipc.stage_payload(&view, incarnation, 1).await;
            assert_eq!(staged.sequence, 0);
            let task = ipc.invoke(&view, incarnation, 1, PasteAction::Commit { bytes: 1 });
            let (peer, request) = ipc.receive().await;
            assert!(
                matches!(request, Request::PasteCommit { binding, bytes: 1 } if binding == staged)
            );
            let mut delivered_bytes = Vec::new();
            let receipt = apply.then(|| {
                delivered_bytes.push(payload);
                Uuid::new_v4()
            });
            drop(peer);
            assert_eq!(task.await.unwrap(), PasteResult::Unknown {});
            ipc.release(token).await;
            let chunk = ipc.bridge.read(&id).await.unwrap();
            assert_eq!(
                chunk.paste_admission,
                Some(PasteAdmission::PriorSendUnknown)
            );
            assert!(
                !chunk.writable
                    && chunk.paste_incarnation.is_none()
                    && chunk.paste_completion.is_none()
            );
            assert!(
                ipc.bridge
                    .input(&id, vec![1], &incarnation.to_string(), false)
                    .await
                    .is_err()
            );
            assert_eq!(
                ipc.invoke(&view, incarnation, 1, PasteAction::Commit { bytes: 1 })
                    .await
                    .unwrap(),
                PasteResult::Stale {}
            );
            let unobserved_receipt = receipt.unwrap_or_else(Uuid::new_v4);
            assert_eq!(
                ipc.invoke(
                    &view,
                    incarnation,
                    1,
                    PasteAction::Ack {
                        receipt: unobserved_receipt.to_string()
                    }
                )
                .await
                .unwrap(),
                PasteResult::Stale {}
            );
            ipc.no_request().await;

            ipc.bridge.detach(&id);
            let (fresh, _fresh_output) = ipc.attach();
            let refresh = PasteIpc::refresh(&fresh);
            let (peer, request) = ipc.receive().await;
            assert!(
                matches!(request, Request::AcquireTerminal { terminal } if terminal == fresh.terminal)
            );
            PasteIpc::reply(
                peer,
                Response::ControlRecovering {
                    paste_admission: PasteAdmission::PriorSendUnknown,
                },
            );
            refresh.await.unwrap();
            let fresh_id = fresh.terminal.view_id.to_string();
            assert!(!ipc.bridge.read(&fresh_id).await.unwrap().writable);
            assert_eq!(
                ipc.invoke(
                    &fresh,
                    incarnation,
                    1,
                    PasteAction::Stage {
                        offset: 1,
                        data: vec![3]
                    }
                )
                .await
                .unwrap(),
                PasteResult::Stale {}
            );
            ipc.no_request().await;
            observed_effects.push(delivered_bytes);
        }
        assert!(observed_effects[0].is_empty());
        assert_eq!(observed_effects[1], [b"x".to_vec()]);

        let ipc = PasteIpc::new();
        let (view, _output) = ipc.attach();
        let (_, _, incarnation) = ipc.grant(&view).await;
        let staged = ipc.stage(&view, incarnation, 1).await;
        let sent = ipc.invoke(&view, incarnation, 1, PasteAction::Commit { bytes: 1 });
        let (peer, request) = ipc.receive().await;
        assert!(matches!(request, Request::PasteCommit { binding, bytes: 1 } if binding == staged));
        let receipt = Uuid::new_v4();
        PasteIpc::reply(
            peer,
            Response::Paste {
                paste: PasteResult::Committed { receipt },
            },
        );
        assert_eq!(sent.await.unwrap(), PasteResult::Committed { receipt });
        let acknowledged = ipc.invoke(
            &view,
            incarnation,
            1,
            PasteAction::Ack {
                receipt: receipt.to_string(),
            },
        );
        let (peer, request) = ipc.receive().await;
        assert!(matches!(
            request, Request::PasteAck { binding, receipt: prior } if binding == staged && prior == receipt
        ));
        PasteIpc::reply(
            peer,
            Response::Paste {
                paste: PasteResult::Acknowledged { writable: true },
            },
        );
        assert_eq!(
            acknowledged.await.unwrap(),
            PasteResult::Acknowledged { writable: true }
        );
        ipc.no_request().await;
    }

    #[tokio::test]
    async fn w1_readiness_cancel_and_non_utf8_never_contact_agent() {
        let bridge = DesktopBridge::new(None, "/unused/tmux".into());
        assert_eq!(
            bridge.pick_workspace(None).await.unwrap(),
            WorkspaceSelection::Cancelled {}
        );
        let non_utf8 = Path::new("/tmp").join(OsString::from_vec(vec![0xff]));
        assert_eq!(
            bridge.pick_workspace(Some(non_utf8)).await.unwrap(),
            WorkspaceSelection::Blocked {
                issue: ProductIssue::UnsupportedPath
            }
        );
    }

    #[tokio::test]
    async fn w1_terminal_paste_receipt_survives_lease_change_and_observer_drain() {
        let ipc = PasteIpc::new();
        let allocation = ipc.bridge.reserve(0, None).unwrap();
        let (view, sender) = ipc.attach_with_slots(Arc::downgrade(&allocation), 4);
        let (_, epoch, incarnation) = ipc.grant(&view).await;
        let binding = ipc.stage(&view, incarnation, 1).await;
        let committing = ipc.invoke(&view, incarnation, 1, PasteAction::Commit { bytes: 1 });
        let (peer, request) = ipc.receive().await;
        assert!(
            matches!(request, Request::PasteCommit { binding: actual, bytes: 1 } if actual == binding)
        );
        let receipt = Uuid::new_v4();
        PasteIpc::reply(
            peer,
            Response::Paste {
                paste: PasteResult::Committed { receipt },
            },
        );
        assert_eq!(
            committing.await.unwrap(),
            PasteResult::Committed { receipt }
        );

        let replacement = Uuid::new_v4();
        view.control.lock().await.lease = Some(NativeLease::fresh(
            replacement,
            epoch,
            Instant::now() + INPUT_LEASE_TTL,
        ));
        let id = view.terminal.view_id.to_string();
        let (other, _output) = ipc.attach();
        let receipt = receipt.to_string();
        let incarnation = incarnation.to_string();
        assert_eq!(
            ipc.bridge
                .acknowledge_paste(
                    &other.terminal.view_id.to_string(),
                    &incarnation,
                    1,
                    &receipt,
                )
                .await,
            PasteResult::Stale {},
        );
        assert_eq!(
            ipc.bridge
                .acknowledge_paste(&id, &incarnation, 2, &receipt)
                .await,
            PasteResult::Stale {},
        );

        view.reader_state.store(EXIT_DRAIN, Ordering::Release);
        let deadline = Instant::now() + DRAIN_TIMEOUT;
        view.bound_observer_drain(&mut ipc.bridge.views.lock().unwrap(), deadline);
        assert!(view.publish(&mut PtyPublisher::new(sender), PtyRead::Bytes(b"tail")));
        let (ack, ()) = tokio::join!(
            ipc.bridge.acknowledge_paste(&id, &incarnation, 1, &receipt),
            async {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::PasteAck { binding: actual, receipt: token }
                    if actual == binding && token.to_string() == receipt)
                );
                // EOF may arrive during the IPC, preserving the original View's custody.
                view.retire(Retirement::Eof);
                PasteIpc::reply(
                    peer,
                    Response::Paste {
                        paste: PasteResult::Acknowledged { writable: true },
                    },
                );
            },
        );
        assert_eq!(ack, PasteResult::Acknowledged { writable: false });
        assert_eq!(
            view.control.lock().await.lease.as_ref().unwrap().token,
            replacement
        );
        assert_eq!(
            ipc.bridge
                .acknowledge_paste(&id, &incarnation, 1, &receipt)
                .await,
            PasteResult::Stale {},
        );
        assert_eq!(ipc.bridge.read(&id).await.unwrap().data, b"tail");
        assert_eq!(
            ipc.bridge.read(&id).await.unwrap().closure,
            Some(TerminalClosure::Eof)
        );
        ipc.no_request().await;
    }

    #[tokio::test]
    async fn w1_readiness_bridge_uses_typed_ipc_and_omits_locator_from_reply() {
        let root = Path::new("/tmp")
            .canonicalize()
            .unwrap()
            .join(format!("rs-{}", Uuid::new_v4().simple()));
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        let fixture = Fixture(root);
        let locator = fixture.0.join("Проєкт з пробілами");
        fs::create_dir(&locator).unwrap();
        let listener = UnixListener::bind(fixture.0.join("agent.sock")).unwrap();
        let id = Uuid::new_v4();
        let expected = format!(
            "{{\"product\":{{\"op\":\"register_workspace\",\"locator\":\"{}\"}}}}\n",
            locator.display()
        );
        let readiness = format!(
            "{{\"product\":{{\"op\":\"workspace_readiness\",\"workspace_id\":\"{id}\",\"profile\":\"claude_code\"}}}}\n"
        );
        let registered = format!(
            "{{\"product\":{{\"result\":\"workspace_registered\",\"workspace\":{{\"workspace_id\":\"{id}\",\"label\":\"Проєкт з пробілами\"}}}}}}\n"
        );
        let server = async move {
            for (expected, response) in [
                (expected, registered),
                (readiness, "{\"product\":{\"result\":\"blocked\",\"issue\":\"interpreter_unavailable\"}}\n".into()),
            ] {
                let (mut client, _) = listener.accept().await.unwrap();
                let mut line = String::new();
                BufReader::new(&mut client).read_line(&mut line).await.unwrap();
                assert_eq!(line, expected);
                client.write_all(response.as_bytes()).await.unwrap();
            }
        };
        let browser = async {
            let bridge = DesktopBridge::new(Some(fixture.0.clone()), "/unused/tmux".into());
            let WorkspaceSelection::Selected { workspace } =
                bridge.pick_workspace(Some(locator)).await.unwrap()
            else {
                panic!("expected selected project")
            };
            assert_eq!(workspace.workspace_id, id);
            assert_eq!(workspace.label, "Проєкт з пробілами");
            assert_eq!(
                bridge
                    .workspace_readiness(
                        &workspace.workspace_id.to_string(),
                        ProviderProfile::ClaudeCode
                    )
                    .await
                    .unwrap(),
                WorkspaceReadiness::Blocked {
                    issue: ProductIssue::InterpreterUnavailable
                }
            );
        };
        tokio::time::timeout(Duration::from_secs(3), async {
            tokio::join!(server, browser);
        })
        .await
        .unwrap();
    }
    #[tokio::test]
    async fn w1_resize_w1_terminal_private_ipc_admission_and_ordered_independent_grids() {
        ordered_independent_grids(GridScenario::Ordinary).await;
    }

    #[tokio::test]
    async fn w1_resize_w1_terminal_eof_during_pending_geometry() {
        ordered_independent_grids(GridScenario::Eof).await;
    }

    #[tokio::test]
    async fn w3_issued_grid_history_exit_eof() {
        for proof in [
            GridExitProof::History,
            GridExitProof::WrongView,
            GridExitProof::Live,
            GridExitProof::WrongOperation,
            GridExitProof::Missing,
            GridExitProof::Blocked,
            GridExitProof::Changed,
            GridExitProof::Expired,
            GridExitProof::ExpiredDuringHistory,
            GridExitProof::RedrawClientGone,
            GridExitProof::RedrawRefreshGone,
            GridExitProof::RedrawExpiredDuringHistory,
            GridExitProof::RedrawWrongOperation,
            GridExitProof::RedrawMissing,
            GridExitProof::RedrawInvalidGrid,
            GridExitProof::RedrawChangedClient,
            GridExitProof::RedrawLive,
            GridExitProof::Deadline,
        ] {
            issued_grid_exit(proof).await;
        }
    }

    #[tokio::test]
    async fn w3_issued_grid_stop_exit_eof() {
        for proof in [
            GridExitProof::Stop,
            GridExitProof::LateChangedStatus,
            GridExitProof::WrongStop,
            GridExitProof::IndependentExit,
        ] {
            issued_grid_exit(proof).await;
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum GridExitProof {
        History,
        WrongView,
        Live,
        WrongOperation,
        Missing,
        Blocked,
        Changed,
        Expired,
        ExpiredDuringHistory,
        RedrawClientGone,
        RedrawRefreshGone,
        RedrawExpiredDuringHistory,
        RedrawWrongOperation,
        RedrawMissing,
        RedrawInvalidGrid,
        RedrawChangedClient,
        RedrawLive,
        Stop,
        LateChangedStatus,
        WrongStop,
        IndependentExit,
        Deadline,
        Successor(SuccessorProof),
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum SuccessorProof {
        Unavailable,
        EofDuringStatus,
        Silent,
        Changed,
        WrongView,
        Deadline,
        LiveAtDeadline,
        Live,
        NewerLive,
    }

    #[tokio::test]
    async fn w3_issued_grid_historical_drain_retires_at_original_deadline() {
        issued_grid_exit(GridExitProof::Deadline).await;
    }

    #[tokio::test]
    async fn w3_issued_grid_observer_drains_delayed_eof() {
        observer_drains_delayed_eof(ObserverGap::NoBoundary).await;
    }

    #[tokio::test]
    async fn w3_issued_grid_observer_ack_drains_without_redraw_or_history_proof() {
        use std::{io::Write, os::unix::net::UnixStream as StdUnixStream};

        for (history, conflict, expire) in [
            (false, false, false),
            (true, false, false),
            (true, false, true),
            (true, true, false),
        ] {
            let ipc = PasteIpc::new();
            let allocation = ipc.bridge.reserve(0, None).unwrap();
            let (view, sender) = ipc.attach_with_slots(Arc::downgrade(&allocation), 4);
            let id = view.terminal.view_id;
            let key = id.to_string();
            let binding = TerminalInventoryBinding {
                agent_pid: 12,
                session_id: Uuid::new_v4(),
                operation_id: Some(Uuid::new_v4()),
                workspace_id: Some(Uuid::new_v4()),
            };
            {
                let mut views = ipc.bridge.views.lock().unwrap();
                views.observers.insert(id, Arc::new(ObserverSource::Local));
                if history {
                    views.history_bindings.insert(id, binding);
                }
            }
            let started = Instant::now();
            let deadline = started + DRAIN_TIMEOUT;
            let renderer_id = Uuid::new_v4();
            let event = {
                let mut output = view.output.lock().await;
                output.status.committed.revision = 1;
                let sample = GridSample {
                    size: output.status.committed.size,
                    sampled_at_us: 1,
                };
                let event = GeometryEvent {
                    status: output.status.clone(),
                    bridge_pty: sample,
                    client: sample,
                };
                output.renderer_id = Some(renderer_id);
                output.drain_started = Some(started);
                output.pending = Some(GridBarrier::Issued(event.clone()));
                view.drain_revision.store(1, Ordering::Relaxed);
                view.reader_state.store(PAUSE, Ordering::Release);
                event
            };
            arm_drain_timeout(&view, deadline, 1);
            let ack = GridAcknowledgement {
                renderer_id,
                epoch: event.status.epoch,
                revision: 1,
                size: event.status.committed.size,
                focused: true,
            };
            assert!(
                ipc.bridge
                    .acknowledge_grid(
                        &key,
                        GridAcknowledgement {
                            renderer_id: Uuid::new_v4(),
                            ..ack
                        }
                    )
                    .await
                    .is_err()
            );
            assert_eq!(view.reader_state.load(Ordering::Acquire), PAUSE);
            if !history {
                let (status, ()) = tokio::join!(ipc.bridge.status(&key), async {
                    let (peer, request) = ipc.receive().await;
                    assert!(
                        matches!(request, Request::TerminalStatus { terminal } if terminal == view.terminal)
                    );
                    drop(peer);
                });
                assert!(status.is_err());
                assert_eq!(view.reader_state.load(Ordering::Acquire), CHECK_EXIT);
                assert!(ipc.bridge.read(&key).await.is_err());
                assert!(!view.closed());
            }

            let mut publisher = PtyPublisher::new(sender);
            assert!(view.publish(&mut publisher, PtyRead::Bytes(b"admitted")));
            let (reader, mut writer) = StdUnixStream::pair().unwrap();
            reader.set_nonblocking(true).unwrap();
            let active = view.clone();
            let worker = std::thread::spawn(move || {
                read_pty(
                    Box::new(reader),
                    &active.reader_state,
                    |event| active.publish(&mut publisher, event),
                    |reason| active.retire(reason),
                );
            });
            let (result, ()) = tokio::join!(ipc.bridge.acknowledge_grid(&key, ack), async {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::TerminalStatus { terminal } if terminal == view.terminal)
                );
                if history {
                    drop(peer);
                } else {
                    PasteIpc::reply(
                        peer,
                        Response::TerminalStatus {
                            status: event.status.clone(),
                        },
                    );
                }
                if history {
                    let (mut peer, request) = ipc.receive().await;
                    assert!(matches!(request, Request::ExactHistoryExit {
                        terminal, session_id, operation_id, workspace_id, ..
                    } if terminal == view.terminal && session_id == binding.session_id
                        && Some(operation_id) == binding.operation_id && Some(workspace_id) == binding.workspace_id));
                    if conflict {
                        PasteIpc::reply(peer, Response::TerminalChanged {});
                    } else if expire {
                        // A silent History probe may use only part of the drain budget.
                        peer.closed().await;
                    }
                }
            });
            if conflict {
                assert!(result.unwrap_err().to_string().contains("identity changed"));
                assert!(ipc.bridge.read(&key).await.is_err());
            } else {
                assert_eq!(result.unwrap().status, event.status);
                assert!(!view.mutation_grid_ready());
                assert_eq!(
                    ipc.bridge.views.lock().unwrap().output_drains[&id],
                    deadline
                );
                assert!(ipc.bridge.acknowledge_grid(&key, ack).await.is_err());
                let chunk = if expire {
                    ipc.bridge.read_with_clock(&key, || deadline).await.unwrap()
                } else {
                    ipc.bridge.read(&key).await.unwrap()
                };
                assert_eq!(chunk.data, b"admitted");
                assert!(!chunk.closed && !chunk.writable && chunk.geometry.is_none());
                if !expire {
                    writer.write_all(b" delayed tail").unwrap();
                    drop(writer);
                    let tail = ipc.bridge.read(&key).await.unwrap();
                    assert_eq!(tail.data, b" delayed tail");
                    assert!(!tail.writable && tail.geometry.is_none());
                }
                let closed = ipc.bridge.read(&key).await.unwrap();
                assert_eq!(
                    closed.closure,
                    Some(if expire {
                        TerminalClosure::GeometryTimeout
                    } else {
                        TerminalClosure::Eof
                    })
                );
                assert!(ipc.bridge.read(&key).await.is_err());
            }
            worker.join().unwrap();
            ipc.no_request().await;
        }
    }

    #[tokio::test]
    async fn w3_issued_grid_observer_drain_delayed_eof() {
        for (watchdog_first, read_before_deadline) in [(true, false), (false, false), (false, true)]
        {
            let ipc = PasteIpc::new();
            let allocation = ipc.bridge.reserve(0, None).unwrap();
            let (view, sender) = ipc.attach_with_slots(Arc::downgrade(&allocation), 4);
            let id = view.terminal.view_id;
            let key = id.to_string();
            let started = Instant::now();
            let deadline = started + DRAIN_TIMEOUT;
            let revision = {
                let mut output = view.output.lock().await;
                output.status.committed.revision += 1;
                output.drain_started = Some(started);
                output.status.committed.revision
            };
            {
                let mut views = ipc.bridge.views.lock().unwrap();
                views.observers.insert(id, Arc::new(ObserverSource::Local));
                views.pending_grid_deadlines.insert(id, deadline);
                view.drain_revision.store(revision, Ordering::Relaxed);
                view.reader_state.store(PAUSE, Ordering::Release);
            }
            let mut publisher = PtyPublisher::new(sender);
            assert!(view.publish(&mut publisher, PtyRead::Bytes(b"before boundary")));
            assert!(view.publish(&mut publisher, PtyRead::Boundary));
            assert!(view.publish(&mut publisher, PtyRead::Bytes(b"before EOF")));
            view.retire(Retirement::Eof);
            assert_eq!(view.reader_state.load(Ordering::Acquire), PAUSE_EOF);

            if watchdog_first {
                expire_drain(&ipc.bridge.views, id, revision);
            }
            let clock_reads = std::cell::Cell::new(0);
            let now = || {
                let sampled = clock_reads.get();
                clock_reads.set(sampled + 1);
                if read_before_deadline && sampled < 2 {
                    started
                } else {
                    deadline
                }
            };
            for expected in [b"before boundary".as_slice(), b"before EOF"] {
                let read = ipc.bridge.read_with_clock(&key, now).await.unwrap();
                assert_eq!(read.data, expected);
                assert!(!read.writable && !read.observer_ready && !read.closed);
                assert!(read.geometry.is_none());
            }
            let eof = ipc.bridge.read(&key).await.unwrap();
            assert_eq!(eof.closure, Some(TerminalClosure::Eof));
            assert!(eof.closed && eof.data.is_empty());
            assert!(ipc.bridge.read(&key).await.is_err());
            ipc.no_request().await;
        }
    }

    #[tokio::test]
    async fn w3_issued_grid_observer_eof_before_first_grid() {
        for at_boundary in [false, true] {
            let ipc = PasteIpc::new();
            let allocation = ipc.bridge.reserve(0, None).unwrap();
            let (view, sender) = ipc.attach_with_slots(Arc::downgrade(&allocation), 4);
            let id = view.terminal.view_id.to_string();
            ipc.bridge
                .views
                .lock()
                .unwrap()
                .observers
                .insert(view.terminal.view_id, Arc::new(ObserverSource::Local));
            let mut status = {
                let mut output = view.output.lock().await;
                output.refresh_at = Instant::now();
                output.status.clone()
            };
            status.committed.revision += 1;
            let (first, ()) = tokio::join!(ipc.bridge.read(&id), async {
                let (peer, request) = ipc.receive().await;
                assert!(matches!(request, Request::TerminalStatus { .. }));
                PasteIpc::reply(
                    peer,
                    Response::TerminalStatus {
                        status: status.clone(),
                    },
                );
            });
            assert!(first.unwrap().geometry.is_none());
            assert_eq!(view.reader_state.load(Ordering::Acquire), DRAIN);

            let mut publisher = PtyPublisher::new(sender);
            if at_boundary {
                view.output.lock().await.refresh_at = Instant::now() + DRAIN_TIMEOUT;
                view.reader_state.store(PAUSE, Ordering::Release);
                assert!(view.publish(&mut publisher, PtyRead::Boundary));
                let (read, ()) = tokio::join!(ipc.bridge.read(&id), async {
                    let (peer, request) = ipc.receive().await;
                    assert!(matches!(request, Request::TerminalStatus { .. }));
                    assert!(view.publish(&mut publisher, PtyRead::Bytes(b"first")));
                    assert!(view.publish(&mut publisher, PtyRead::Bytes(b" second")));
                    view.retire(Retirement::Eof);
                    assert_eq!(view.reader_state.load(Ordering::Acquire), PAUSE_EOF);
                    PasteIpc::reply(peer, Response::TerminalStatus { status });
                });
                let boundary = read.unwrap();
                assert!(
                    boundary.geometry.is_none() && boundary.data.is_empty() && !boundary.writable
                );
            } else {
                assert!(view.publish(&mut publisher, PtyRead::Bytes(b"first")));
                assert!(view.publish(&mut publisher, PtyRead::Bytes(b" second")));
                view.retire(Retirement::Eof);
            }
            let mut bytes = Vec::new();
            loop {
                let chunk = ipc.bridge.read(&id).await.unwrap();
                assert!(!chunk.writable && !chunk.observer_ready && chunk.geometry.is_none());
                if chunk.closed {
                    assert_eq!(chunk.closure, Some(TerminalClosure::Eof));
                    break;
                }
                assert!(!chunk.data.is_empty());
                bytes.extend(chunk.data);
            }
            assert_eq!(bytes, b"first second");
            ipc.no_request().await;
        }
    }

    #[tokio::test]
    async fn w3_issued_grid_observer_eof_during_status_refresh() {
        for conflict in [false, true] {
            let ipc = PasteIpc::new();
            let allocation = ipc.bridge.reserve(0, None).unwrap();
            let (view, sender) = ipc.attach_with_slots(Arc::downgrade(&allocation), 4);
            let id = view.terminal.view_id.to_string();
            ipc.bridge
                .views
                .lock()
                .unwrap()
                .observers
                .insert(view.terminal.view_id, Arc::new(ObserverSource::Local));
            let mut status = {
                let mut output = view.output.lock().await;
                output.refresh_at = Instant::now();
                output.status.clone()
            };
            status.committed.revision += 1;
            let (initial, ()) = tokio::join!(ipc.bridge.read(&id), async {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::TerminalStatus { terminal } if terminal == view.terminal)
                );
                PasteIpc::reply(
                    peer,
                    Response::TerminalStatus {
                        status: status.clone(),
                    },
                );
            });
            assert!(initial.unwrap().geometry.is_none());
            let deadline = {
                let mut output = view.output.lock().await;
                output.refresh_at = Instant::now();
                output.drain_started.unwrap() + DRAIN_TIMEOUT
            };
            let first_bytes = vec![b'x'; OUTPUT_CHUNK_SIZE];
            let mut publisher = PtyPublisher::new(sender);
            tokio::time::timeout_at(deadline.into(), async {
                let (first, ()) = tokio::join!(ipc.bridge.read(&id), async {
                    let (peer, request) = ipc.receive().await;
                    assert!(matches!(request, Request::TerminalStatus { terminal } if terminal == view.terminal));
                    assert_eq!(view.reader_state.load(Ordering::Acquire), DRAIN);
                    assert!(view.publish(&mut publisher, PtyRead::Bytes(&first_bytes)));
                    assert!(view.publish(&mut publisher, PtyRead::Bytes(b"second")));
                    view.retire(Retirement::Eof);
                    assert!(view.eof_draining());
                    let reply = if conflict {
                        Response::TerminalChanged {}
                    } else {
                        Response::TerminalStatus { status }
                    };
                    PasteIpc::reply(peer, reply);
                });
                if conflict {
                    assert!(first.err().unwrap().to_string().contains("identity changed"));
                    assert!(ipc.bridge.read(&id).await.is_err());
                } else {
                    for (chunk, expected) in [
                        (first.unwrap(), first_bytes.as_slice()),
                        (ipc.bridge.read(&id).await.unwrap(), b"second".as_slice()),
                    ] {
                        assert_eq!(chunk.data, expected);
                        assert!(!chunk.closed && !chunk.writable && !chunk.observer_ready);
                        assert!(chunk.status.is_none() && chunk.geometry.is_none());
                    }
                    let eof = ipc.bridge.read(&id).await.unwrap();
                    assert!(eof.closed && eof.data.is_empty());
                    assert_eq!(eof.closure, Some(TerminalClosure::Eof));
                }
            })
            .await
            .expect("Observer drain exceeded its original deadline");
            ipc.no_request().await;
        }
    }

    #[tokio::test]
    async fn w3_issued_grid_observer_client_loss_resumes_the_paused_reader() {
        use std::{io::Write, os::unix::net::UnixStream as StdUnixStream};

        for conflict in [false, true] {
            let ipc = PasteIpc::new();
            let allocation = ipc.bridge.reserve(0, None).unwrap();
            let (view, sender) = ipc.attach_with_slots(Arc::downgrade(&allocation), 4);
            let id = view.terminal.view_id;
            let key = id.to_string();
            let rows = if conflict {
                format!(
                    "{}|{}|$0|@0|%1|{}|ignore-size|100|30",
                    view.client_pid,
                    view.tty.display(),
                    ipc.target.generation,
                )
            } else {
                String::new()
            };
            {
                let mut views = ipc.bridge.views.lock().unwrap();
                views.client_grid_fixture = Some((id, rows));
                views.observers.insert(id, Arc::new(ObserverSource::Local));
            }
            let mut status = {
                let mut output = view.output.lock().await;
                output.refresh_at = Instant::now();
                output.status.clone()
            };
            let pair = native_pty_system()
                .openpty(pty_size(status.committed.size))
                .unwrap();
            *view.master.lock().unwrap() = Some(pair.master);
            status.committed.revision += 1;
            let (read, ()) = tokio::join!(ipc.bridge.read(&key), async {
                let (peer, request) = ipc.receive().await;
                assert!(matches!(request, Request::TerminalStatus { .. }));
                PasteIpc::reply(
                    peer,
                    Response::TerminalStatus {
                        status: status.clone(),
                    },
                );
            });
            assert!(read.unwrap().geometry.is_none());
            let started = {
                let mut output = view.output.lock().await;
                output.refresh_at = Instant::now() + DRAIN_TIMEOUT;
                output.drain_started.unwrap()
            };
            assert_eq!(view.reader_state.load(Ordering::Acquire), DRAIN);

            let (reader, mut writer) = StdUnixStream::pair().unwrap();
            reader.set_nonblocking(true).unwrap();
            writer.write_all(b"first").unwrap();
            let active = view.clone();
            let (paused, boundary) = tokio::sync::oneshot::channel();
            let worker = std::thread::spawn(move || {
                let mut publisher = PtyPublisher::new(sender);
                let mut paused = Some(paused);
                read_pty(
                    Box::new(reader),
                    &active.reader_state,
                    |event| {
                        let at_boundary = matches!(&event, PtyRead::Boundary);
                        let published = active.publish(&mut publisher, event);
                        if at_boundary {
                            let _ = paused.take().unwrap().send(());
                        }
                        published
                    },
                    |reason| active.retire(reason),
                );
            });
            tokio::time::timeout(Duration::from_secs(2), boundary)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(view.reader_state.load(Ordering::Acquire), PAUSE);
            assert!(!worker.is_finished());
            assert_eq!(ipc.bridge.read(&key).await.unwrap().data, b"first");
            writer.write_all(b" second").unwrap();
            let (read, ()) = tokio::join!(ipc.bridge.read(&key), async {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::TerminalStatus { terminal } if terminal == view.terminal)
                );
                assert_eq!(view.reader_state.load(Ordering::Acquire), PAUSE);
                PasteIpc::reply(peer, Response::TerminalStatus { status });
            });
            if conflict {
                let error = read.err().expect("Conflicting attachment was admitted");
                assert!(error.is::<AttachmentIdentityChanged>(), "{error:#}");
                assert!(view.closed());
                drop(writer);
                assert!(ipc.bridge.read(&key).await.is_err());
            } else {
                let chunk = read.unwrap();
                assert!(chunk.data.is_empty() && chunk.geometry.is_none() && !chunk.writable);
                assert_eq!(view.output.lock().await.drain_started, Some(started));
                assert_eq!(
                    ipc.bridge.views.lock().unwrap().output_drains[&id],
                    started + DRAIN_TIMEOUT
                );
                drop(writer);
                let tail = ipc.bridge.read(&key).await.unwrap();
                assert_eq!(tail.data, b" second");
                assert!(!tail.writable && !tail.observer_ready && !tail.closed);
                assert_eq!(
                    ipc.bridge.read(&key).await.unwrap().closure,
                    Some(TerminalClosure::Eof)
                );
                assert!(ipc.bridge.read(&key).await.is_err());
            }
            worker.join().unwrap();
            ipc.no_request().await;
        }
    }

    #[tokio::test]
    async fn w3_issued_grid_acknowledged_successor_fences_a_returned_writer_grant() {
        use std::os::unix::fs::PermissionsExt;

        let ipc = PasteIpc::new();
        let allocation = ipc.bridge.reserve(0, None).unwrap();
        let (observer, sender) = ipc.attach_with_allocation(Arc::downgrade(&allocation));
        let root = std::env::temp_dir().join(format!("rs-grid-{}", Uuid::new_v4().simple()));
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        let fixture = Fixture(root);
        let tmux = fixture.0.join("tmux");
        fs::write(&tmux, format!(
            "#!/bin/sh\ncase \"$4\" in\nlist-clients) read -r cols < \"${{0%/*}}/cols\"; printf '%s%s%s\\n' '12|/fixture/tty|$0|@0|%0|{}|ignore-size|' \"$cols\" '|30' ;;\nrefresh-client) : ;;\n*) exit 2 ;;\nesac\n",
            ipc.target.generation,
        )).unwrap();
        fs::set_permissions(&tmux, fs::Permissions::from_mode(0o700)).unwrap();
        let (candidate, _sender) = ipc.attach_with_tmux(
            Arc::downgrade(&allocation),
            2,
            &tmux,
            Path::new("/fixture/tty"),
        );
        let terminal = &candidate.terminal;
        let id = terminal.view_id;
        let key = id.to_string();
        let renderer_id = Uuid::new_v4();
        let mut initial = candidate.output.lock().await.status.clone();
        initial.committed.revision += 1;
        let pair = native_pty_system()
            .openpty(pty_size(initial.committed.size))
            .unwrap();
        *candidate.master.lock().unwrap() = Some(pair.master);
        let expected = TerminalInventoryBinding {
            agent_pid: 12,
            session_id: Uuid::new_v4(),
            operation_id: None,
            workspace_id: None,
        };
        {
            let mut views = ipc.bridge.views.lock().unwrap();
            let owner = Arc::new(ObserverSource::Local);
            views
                .observers
                .insert(observer.terminal.view_id, owner.clone());
            views.writer_candidates.insert(
                terminal.target.runtime_id,
                WriterCandidate {
                    view_id: id,
                    allocation: Weak::new(),
                    proof: Some((expected, Instant::now() + WRITER_CANDIDATE_TTL)),
                },
            );
            views.restored_writers.insert(
                id,
                RestoredWriter {
                    source: owner.clone(),
                    upgrade: Some(UpgradeSource {
                        observer: Arc::downgrade(&observer),
                        owner,
                        #[cfg(target_os = "macos")]
                        admission: None,
                    }),
                    committed_grid: initial.committed,
                    acknowledged_grid: None,
                    confirming: false,
                    confirmed: false,
                },
            );
        }
        let settle = async |status: &TerminalStatus| {
            fs::write(
                fixture.0.join("cols"),
                format!("{}\n", status.committed.size.cols),
            )
            .unwrap();
            let started = Instant::now();
            {
                let mut output = candidate.output.lock().await;
                let mut views = ipc.bridge.views.lock().unwrap();
                output.pending = Some(GridBarrier::Successor(status.clone()));
                output.drain_started = Some(started);
                candidate.reader_state.store(PAUSE, Ordering::Release);
                views
                    .pending_grid_deadlines
                    .insert(id, started + DRAIN_TIMEOUT);
            }
            let reply_status = async || {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::TerminalStatus { terminal: view } if view == *terminal)
                );
                PasteIpc::reply(
                    peer,
                    Response::TerminalStatus {
                        status: status.clone(),
                    },
                );
            };
            let (issued, ()) = tokio::join!(ipc.bridge.read(&key), reply_status());
            assert_eq!(issued.unwrap().geometry.unwrap().status, *status);
            let (ack, ()) = tokio::join!(
                ipc.bridge.acknowledge_grid(
                    &key,
                    GridAcknowledgement {
                        renderer_id,
                        epoch: status.epoch,
                        revision: status.committed.revision,
                        size: status.committed.size,
                        focused: false,
                    }
                ),
                reply_status(),
            );
            assert_eq!(ack.unwrap().status, *status);
            assert_eq!(candidate.reader_state.load(Ordering::Acquire), RESUME);
        };
        settle(&initial).await;
        let epoch = ResizeEpoch {
            agent: ipc.agent,
            owner: Uuid::new_v4(),
        };
        let token = Uuid::new_v4();
        let (corroborated, parked) = tokio::sync::oneshot::channel();
        let (finish, resume) = tokio::sync::oneshot::channel();
        let confirmation = ipc.bridge.confirm_writer_with(
            terminal.clone(),
            expected,
            async |_, writer| {
                writer
                    .unwrap()
                    .check_grid(initial.committed, initial.committed.size)
            },
            async |_, _, writer, granted_epoch| {
                assert_eq!(granted_epoch, epoch);
                writer.check_grid(initial.committed, initial.committed.size)?;
                corroborated.send(()).unwrap();
                resume.await?;
                Ok(())
            },
        );
        let (result, ()) = tokio::join!(confirmation, async {
            let (peer, request) = ipc.receive().await;
            assert!(
                matches!(request, Request::AcquireTerminal { terminal: view } if view == *terminal)
            );
            PasteIpc::reply(peer, Response::TerminalControl { token, epoch });
            parked.await.unwrap();

            let mut successor = initial.clone();
            successor.committed.revision += 1;
            successor.committed.size.cols += 1;
            successor.epoch = Some(epoch);
            settle(&successor).await;
            finish.send(()).unwrap();
            ipc.release(token).await;
        });
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("grid acknowledgement changed")
        );
        assert!(candidate.closed());
        assert!(candidate.control.lock().await.lease.is_none());
        assert!(
            !ipc.bridge
                .views
                .lock()
                .unwrap()
                .control_samples
                .contains_key(&id)
        );
        let mut publisher = PtyPublisher::new(sender);
        assert!(observer.publish(&mut publisher, PtyRead::Bytes(b"original observer")));
        let read = ipc
            .bridge
            .read(&observer.terminal.view_id.to_string())
            .await
            .unwrap();
        assert_eq!(read.data, b"original observer");
        assert!(read.observer_ready && !read.writable && !read.closed);
        ipc.no_request().await;
    }

    #[tokio::test]
    async fn w3_restored_writer_fences_mutation_on_resize_commit_before_refresh() {
        use remote_sessions_host::model::ResizeIntent;

        let ipc = PasteIpc::new();
        let (view, _sender) = ipc.attach();
        let id = view.terminal.view_id;
        let key = id.to_string();
        let (token, epoch, incarnation) = ipc.grant(&view).await;
        let mut status = {
            let mut output = view.output.lock().await;
            output.renderer_id = Some(Uuid::new_v4());
            output.status.clone()
        };
        let initial_grid = status.committed;
        ipc.bridge.views.lock().unwrap().restored_writers.insert(
            id,
            RestoredWriter {
                source: Arc::new(ObserverSource::Local),
                upgrade: None,
                committed_grid: initial_grid,
                acknowledged_grid: Some(initial_grid),
                confirming: false,
                confirmed: true,
            },
        );
        assert!(view.mutation_grid_ready());
        let admission = ResizeIntent {
            epoch,
            id: Uuid::new_v4(),
        };
        status.committed.revision += 1;
        status.committed.size.cols += 1;
        status.committed.intent = Some(admission);
        let size = status.committed.size;
        let (resized, ()) =
            tokio::join!(ipc.bridge.resize(&key, size, epoch, incarnation), async {
                let (peer, request) = ipc.receive().await;
                assert!(matches!(request, Request::ResizeTerminal {
                    terminal, token: actual, sequence: 0, size: proposed,
                } if terminal == view.terminal && actual == token && proposed == size));
                PasteIpc::reply(
                    peer,
                    Response::Resize {
                        resize: ResizeResult::Committed {
                            admission,
                            status: status.clone(),
                        },
                    },
                );
            });
        assert!(
            matches!(resized.unwrap(), ResizeResult::Committed { status: actual, .. } if actual == status)
        );
        assert_eq!(view.reader_state.load(Ordering::Acquire), RESUME);
        assert_eq!(view.output.lock().await.status.committed, initial_grid);
        let incarnation_text = incarnation.to_string();
        let (input, resize, read, ()) = tokio::join!(
            ipc.bridge
                .input(&key, b"x".to_vec(), &incarnation_text, false),
            ipc.bridge.resize(&key, size, epoch, incarnation),
            ipc.bridge.read(&key),
            ipc.no_request(),
        );
        assert!(input.is_err() && resize.is_err());
        let read = read.unwrap();
        assert!(!read.writable && read.paste_incarnation.is_none());
        assert!(read.status.is_none() && read.geometry.is_none());
        assert_eq!(
            view.control.lock().await.lease.as_ref().unwrap().token,
            token
        );
    }

    #[tokio::test]
    async fn w3_writer_confirmation_retires_conflicting_observers() {
        for (after_grant, conflict) in [(false, true), (true, true), (false, false), (true, false)]
        {
            let ipc = PasteIpc::new();
            let allocation = ipc.bridge.reserve(0, None).unwrap();
            let (observer, sender) = ipc.attach_with_allocation(Arc::downgrade(&allocation));
            let (candidate, _sender) = ipc.attach();
            let observer_id = observer.terminal.view_id;
            let candidate_id = candidate.terminal.view_id;
            let observer_status = observer.output.lock().await.status.clone();
            let status = candidate.output.lock().await.status.clone();
            let size = status.committed.size;
            let expected = TerminalInventoryBinding {
                agent_pid: 12,
                session_id: Uuid::new_v4(),
                operation_id: Some(Uuid::new_v4()),
                workspace_id: Some(Uuid::new_v4()),
            };
            let runtime = Runtime {
                session_id: expected.session_id,
                runtime_id: ipc.target.runtime_id,
                tmux_name: "fixture".into(),
                pane_id: ipc.target.pane.clone(),
                command: "codex".into(),
                pane_pid: Some(ipc.target.pid),
                exited: false,
                width: size.cols,
                height: size.rows,
                origin: RuntimeOrigin::Managed,
                workspace_id: expected.workspace_id,
                operation_id: expected.operation_id,
            };
            let client_rows = |pane| {
                format!(
                    "12||$0|@0|{pane}|{}|ignore-size|100|30",
                    ipc.target.generation
                )
            };
            {
                let mut views = ipc.bridge.views.lock().unwrap();
                let owner = Arc::new(ObserverSource::Local);
                views.observers.insert(observer_id, owner.clone());
                views.writer_candidates.insert(
                    ipc.target.runtime_id,
                    WriterCandidate {
                        view_id: candidate_id,
                        proof: Some((expected, Instant::now() + WRITER_CANDIDATE_TTL)),
                        allocation: Weak::new(),
                    },
                );
                views.restored_writers.insert(
                    candidate_id,
                    RestoredWriter {
                        source: owner.clone(),
                        upgrade: Some(UpgradeSource {
                            observer: Arc::downgrade(&observer),
                            owner,
                            #[cfg(target_os = "macos")]
                            admission: None,
                        }),
                        committed_grid: status.committed,
                        acknowledged_grid: Some(status.committed),
                        confirming: false,
                        confirmed: false,
                    },
                );
                views.client_grid_fixture = Some((candidate_id, client_rows("%0")));
            }
            let token = Uuid::new_v4();
            let epoch = ResizeEpoch {
                agent: ipc.agent,
                owner: Uuid::new_v4(),
            };
            let reply_status = async |status: TerminalStatus, rows| {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::TerminalStatus { terminal } if terminal == status.terminal)
                );
                if let Some(rows) = rows {
                    ipc.bridge.views.lock().unwrap().client_grid_fixture =
                        Some((observer_id, rows));
                }
                PasteIpc::reply(peer, Response::TerminalStatus { status });
            };
            let bad_rows = if conflict {
                client_rows("%1")
            } else {
                String::new()
            };
            let (confirmed, ()) = tokio::join!(
                ipc.bridge
                    .confirm_writer(candidate.terminal.clone(), expected),
                async {
                    ipc.reply_inventory(expected.agent_pid, vec![runtime]).await;
                    reply_status(status.clone(), None).await;
                    if after_grant {
                        reply_status(observer_status.clone(), Some(client_rows("%0"))).await;
                        let (peer, request) = ipc.receive().await;
                        assert!(
                            matches!(request, Request::AcquireTerminal { terminal } if terminal == candidate.terminal)
                        );
                        ipc.bridge.views.lock().unwrap().client_grid_fixture =
                            Some((candidate_id, client_rows("%0")));
                        PasteIpc::reply(peer, Response::TerminalControl { token, epoch });
                        reply_status(
                            TerminalStatus {
                                epoch: Some(epoch),
                                ..status
                            },
                            None,
                        )
                        .await;
                    }
                    reply_status(observer_status, Some(bad_rows)).await;
                    if after_grant {
                        ipc.release(token).await;
                    }
                }
            );
            assert!(confirmed.is_err() && candidate.closed());
            assert!(candidate.control.lock().await.lease.is_none());
            {
                let views = ipc.bridge.views.lock().unwrap();
                assert!(views.writer_candidates.is_empty());
                assert!(!views.restored_writers.contains_key(&candidate_id));
                if conflict {
                    assert!(!views.observers.contains_key(&observer_id));
                    assert!(views.readable_view(&observer_id).is_none());
                } else {
                    assert!(views.output_drains[&observer_id] <= Instant::now() + DRAIN_TIMEOUT);
                }
            }
            let key = observer_id.to_string();
            if conflict {
                assert!(observer.closed() && ipc.bridge.read(&key).await.is_err());
            } else {
                assert!(observer.output_only() && !observer.mutation_grid_ready());
                let mut publisher = PtyPublisher::new(sender);
                assert!(observer.publish(&mut publisher, PtyRead::Bytes(b"tail")));
                observer.retire(Retirement::Eof);
                let tail = ipc.bridge.read(&key).await.unwrap();
                assert_eq!(tail.data, b"tail");
                assert!(!tail.writable && !tail.observer_ready);
                assert_eq!(
                    ipc.bridge.read(&key).await.unwrap().closure,
                    Some(TerminalClosure::Eof)
                );
            }
            ipc.no_request().await;
        }
    }

    #[tokio::test]
    async fn w3_issued_grid_history_exit_eof_pre_issuance_status_gap() {
        for gap in [
            ObserverGap::BeforeBoundary,
            ObserverGap::AtBoundary,
            ObserverGap::SilentBeforeBoundary,
            ObserverGap::SilentAtBoundary,
            ObserverGap::Changed,
            ObserverGap::HistoryChanged,
            ObserverGap::Deadline,
        ] {
            observer_drains_delayed_eof(gap).await;
        }
        for proof in [
            SuccessorProof::Unavailable,
            SuccessorProof::EofDuringStatus,
            SuccessorProof::Silent,
            SuccessorProof::Changed,
            SuccessorProof::WrongView,
            SuccessorProof::Deadline,
            SuccessorProof::LiveAtDeadline,
            SuccessorProof::Live,
            SuccessorProof::NewerLive,
        ] {
            issued_grid_exit(GridExitProof::Successor(proof)).await;
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ObserverGap {
        NoBoundary,
        BeforeBoundary,
        AtBoundary,
        SilentBeforeBoundary,
        SilentAtBoundary,
        Changed,
        HistoryChanged,
        Deadline,
    }

    async fn observer_drains_delayed_eof(gap: ObserverGap) {
        let ipc = PasteIpc::new();
        let allocation = ipc.bridge.reserve(0, None).unwrap();
        let (observer, sender) = ipc.attach_with_slots(Arc::downgrade(&allocation), 3);
        let (candidate, _candidate_output) = ipc.attach();
        let terminal = &observer.terminal;
        let id = terminal.view_id.to_string();
        let expected = TerminalInventoryBinding {
            agent_pid: 12,
            session_id: Uuid::new_v4(),
            operation_id: Some(Uuid::new_v4()),
            workspace_id: Some(Uuid::new_v4()),
        };
        let grid = candidate.output.lock().await.status.committed;
        {
            let mut views = ipc.bridge.views.lock().unwrap();
            let owner = Arc::new(ObserverSource::Local);
            views.observers.insert(terminal.view_id, owner.clone());
            views.writer_candidates.insert(
                terminal.target.runtime_id,
                WriterCandidate {
                    view_id: candidate.terminal.view_id,
                    proof: Some((expected, Instant::now() + WRITER_CANDIDATE_TTL)),
                    allocation: Weak::new(),
                },
            );
            views.restored_writers.insert(
                candidate.terminal.view_id,
                RestoredWriter {
                    source: owner.clone(),
                    upgrade: Some(UpgradeSource {
                        observer: Arc::downgrade(&observer),
                        owner,
                        #[cfg(target_os = "macos")]
                        admission: None,
                    }),
                    committed_grid: grid,
                    acknowledged_grid: Some(grid),
                    confirming: false,
                    confirmed: false,
                },
            );
        }

        let mut publisher = PtyPublisher::new(sender);
        let queued = vec![b'x'; OUTPUT_CHUNK_SIZE];
        let pending_grid = gap != ObserverGap::NoBoundary;
        let mut original_start = None;
        let mut proposed = observer.output.lock().await.status.clone();
        if pending_grid {
            proposed.committed.revision += 1;
            observer.output.lock().await.refresh_at = Instant::now();
            let (read, ()) = tokio::join!(ipc.bridge.read(&id), async {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::TerminalStatus { terminal: actual } if actual == *terminal)
                );
                PasteIpc::reply(
                    peer,
                    Response::TerminalStatus {
                        status: proposed.clone(),
                    },
                );
            });
            assert!(read.unwrap().geometry.is_none());
            assert_eq!(observer.reader_state.load(Ordering::Acquire), DRAIN);
            original_start = observer.output.lock().await.drain_started;
            ipc.bridge
                .views
                .lock()
                .unwrap()
                .history_bindings
                .insert(terminal.view_id, expected);
        }
        let boundary_first = matches!(
            gap,
            ObserverGap::AtBoundary
                | ObserverGap::SilentAtBoundary
                | ObserverGap::Changed
                | ObserverGap::HistoryChanged
        );
        if boundary_first {
            observer.output.lock().await.refresh_at = Instant::now() + DRAIN_TIMEOUT;
            assert!(
                observer
                    .reader_state
                    .compare_exchange(DRAIN, PAUSE, Ordering::AcqRel, Ordering::Acquire)
                    .is_ok()
            );
            assert!(observer.publish(&mut publisher, PtyRead::Boundary));
        } else {
            observer.output.lock().await.refresh_at = Instant::now();
        }
        assert!(observer.publish(&mut publisher, PtyRead::Bytes(&queued)));
        assert!(observer.publish(&mut publisher, PtyRead::Bytes(b"second")));
        let silent = matches!(
            gap,
            ObserverGap::SilentBeforeBoundary | ObserverGap::SilentAtBoundary
        );
        let lost_status = async {
            let (peer, request) = ipc.receive().await;
            assert!(
                matches!(request, Request::TerminalStatus { terminal: actual } if actual == *terminal)
            );
            if gap == ObserverGap::Changed {
                PasteIpc::reply(peer, Response::TerminalChanged {});
                return None;
            }
            let parked_status = if silent {
                Some(peer)
            } else {
                PasteIpc::reply(
                    peer,
                    Response::Error {
                        message: "Status unavailable".into(),
                    },
                );
                None
            };
            if pending_grid {
                let (peer, request) = ipc.receive().await;
                assert!(matches!(request, Request::ExactHistoryExit {
                    terminal: actual, session_id, operation_id, workspace_id, budget_ms
                } if actual == *terminal && session_id == expected.session_id
                    && Some(operation_id) == expected.operation_id
                    && Some(workspace_id) == expected.workspace_id
                    && (1..=(DRAIN_TIMEOUT / 4).as_millis() as u64).contains(&budget_ms)));
                if let Some(parked_status) = parked_status {
                    assert!(parked_status.is_closed());
                    return Some(peer);
                }
                let reply = if gap == ObserverGap::HistoryChanged {
                    Response::TerminalChanged {}
                } else if boundary_first {
                    Response::ExactHistoryExit {
                        terminal: terminal.clone(),
                        session_id: expected.session_id,
                        operation_id: expected.operation_id.unwrap(),
                        workspace_id: expected.workspace_id.unwrap(),
                        stop_operation: None,
                    }
                } else {
                    Response::Error {
                        message: "History unavailable".into(),
                    }
                };
                PasteIpc::reply(peer, reply);
            }
            None
        };
        let (first, parked_history) = tokio::join!(ipc.bridge.read(&id), lost_status);
        if silent {
            assert!(parked_history.unwrap().is_closed());
        }
        if matches!(gap, ObserverGap::Changed | ObserverGap::HistoryChanged) {
            assert!(
                first
                    .err()
                    .unwrap()
                    .to_string()
                    .contains("identity changed")
            );
            assert!(ipc.bridge.read(&id).await.is_err());
            ipc.no_request().await;
            return;
        }
        let mut first = first.unwrap();
        if boundary_first {
            assert!(first.data.is_empty() && first.geometry.is_none());
            first = ipc.bridge.read(&id).await.unwrap();
        }
        assert_eq!(first.data, queued);
        assert!(!first.closed && !first.writable && !first.observer_ready);
        assert!(first.status.is_none() && first.geometry.is_none());
        let expires = {
            let views = ipc.bridge.views.lock().unwrap();
            assert!(Arc::ptr_eq(&views.live[&terminal.view_id], &observer));
            views.output_drains[&terminal.view_id]
        };
        if let Some(started) = original_start {
            assert_eq!(expires, started + DRAIN_TIMEOUT);
            assert_eq!(observer.output.lock().await.drain_started, Some(started));
            assert!(
                ipc.bridge
                    .acknowledge_grid(
                        &id,
                        GridAcknowledgement {
                            renderer_id: Uuid::new_v4(),
                            epoch: proposed.epoch,
                            revision: proposed.committed.revision,
                            size: proposed.committed.size,
                            focused: false,
                        }
                    )
                    .await
                    .is_err()
            );
            assert!(!refresh_control_attempt(&observer, false, Instant::now).await);
        }
        assert!(expires > Instant::now() && expires <= Instant::now() + DRAIN_TIMEOUT);

        assert!(
            ipc.bridge
                .confirm_writer(candidate.terminal.clone(), expected)
                .await
                .is_err()
        );
        assert!(candidate.closed());
        assert!(!observer.closed() && observer.output_only());
        let incarnation = Uuid::new_v4();
        assert!(
            ipc.input(&observer, incarnation, b'x')
                .await
                .unwrap()
                .is_err()
        );
        assert!(
            ipc.bridge
                .resize(
                    &id,
                    grid.size,
                    ResizeEpoch {
                        agent: terminal.agent_epoch,
                        owner: Uuid::new_v4(),
                    },
                    incarnation,
                )
                .await
                .is_err()
        );
        if matches!(
            gap,
            ObserverGap::BeforeBoundary | ObserverGap::SilentBeforeBoundary
        ) {
            // @invariant: The late boundary cannot interrupt output-only reads.
            assert!(observer.publish(&mut publisher, PtyRead::Boundary));
        }
        let second = ipc.bridge.read(&id).await.unwrap();
        assert_eq!(second.data, b"second");
        assert!(!second.closed && !second.writable && !second.observer_ready);
        let idle = ipc.bridge.read(&id).await.unwrap();
        assert!(idle.data.is_empty() && idle.closure.is_none() && !idle.closed);
        assert_eq!(
            ipc.bridge.views.lock().unwrap().output_drains[&terminal.view_id],
            expires
        );

        if gap == ObserverGap::Deadline {
            assert_eq!(
                ipc.bridge
                    .read_with_clock(&id, || expires)
                    .await
                    .unwrap()
                    .closure,
                Some(TerminalClosure::GeometryTimeout)
            );
            assert!(ipc.bridge.read(&id).await.is_err());
            ipc.no_request().await;
            return;
        }

        assert!(observer.publish(&mut publisher, PtyRead::Bytes(b"last")));
        observer.retire(Retirement::Eof);
        let last = ipc.bridge.read(&id).await.unwrap();
        assert_eq!(last.data, b"last");
        assert!(!last.closed && !last.writable && !last.observer_ready);
        let eof = ipc.bridge.read(&id).await.unwrap();
        assert_eq!(eof.closure, Some(TerminalClosure::Eof));
        assert!(eof.closed && eof.data.is_empty());
        assert!(ipc.bridge.read(&id).await.is_err());
        ipc.no_request().await;
    }

    #[tokio::test]
    async fn w3_issued_grid_observer_drain_expires_without_reader_progress() {
        let ipc = PasteIpc::new();
        let allocation = ipc.bridge.reserve(0, None).unwrap();
        let (observer, sender) = ipc.attach_with_allocation(Arc::downgrade(&allocation));
        let mut publisher = PtyPublisher::new(sender);
        assert!(observer.publish(&mut publisher, PtyRead::Bytes(b"queued")));
        {
            let mut views = ipc.bridge.views.lock().unwrap();
            views
                .observers
                .insert(observer.terminal.view_id, Arc::new(ObserverSource::Local));
            let unavailable = Err(StatusFailure::Unavailable(anyhow::anyhow!(
                "Status unavailable"
            )));
            assert!(
                arbitrate_status(&mut views, &observer, &unavailable)
                    .unwrap()
                    .is_none()
            );
        }
        assert!(observer.output_only());
        tokio::time::timeout(DRAIN_TIMEOUT + Duration::from_secs(1), observer.retired())
            .await
            .expect("Observer drain outlived its deadline");

        let id = observer.terminal.view_id.to_string();
        let queued = ipc.bridge.read(&id).await.unwrap();
        assert_eq!(queued.data, b"queued");
        assert!(!queued.closed && !queued.writable && !queued.observer_ready);
        let closed = ipc.bridge.read(&id).await.unwrap();
        assert_eq!(closed.closure, Some(TerminalClosure::GeometryTimeout));
        assert!(closed.closed && closed.data.is_empty());
        assert!(ipc.bridge.read(&id).await.is_err());
    }

    #[tokio::test]
    async fn w3_issued_grid_observer_drain_retires_on_identity_conflict() {
        let ipc = PasteIpc::new();
        let (observer, sender) = ipc.attach();
        let id = observer.terminal.view_id.to_string();
        let mut publisher = PtyPublisher::new(sender);
        assert!(observer.publish(&mut publisher, PtyRead::Bytes(b"queued")));
        {
            let mut views = ipc.bridge.views.lock().unwrap();
            views
                .observers
                .insert(observer.terminal.view_id, Arc::new(ObserverSource::Local));
            let unavailable = Err(StatusFailure::Unavailable(anyhow::anyhow!(
                "Status unavailable"
            )));
            assert!(
                arbitrate_status(&mut views, &observer, &unavailable)
                    .unwrap()
                    .is_none()
            );
            assert!(observer.output_only());
            assert!(
                arbitrate_status(&mut views, &observer, &Err(StatusFailure::Changed))
                    .unwrap()
                    .is_none()
            );
        }
        assert!(observer.closed());
        assert!(ipc.bridge.read(&id).await.is_err());
    }

    #[tokio::test]
    async fn historical_idle_reader_retires_without_watchdog_poll() {
        let ipc = PasteIpc::new();
        let allocation = ipc.bridge.reserve(0, None).unwrap();
        let (view, sender) = ipc.attach_with_slots(Arc::downgrade(&allocation), 2);
        let size = view.output.lock().await.status.committed.size;
        let pair = native_pty_system().openpty(pty_size(size)).unwrap();
        let fd = pair.master.as_raw_fd().unwrap();
        set_local_pty_nonblocking(unsafe { BorrowedFd::borrow_raw(fd) }).unwrap();
        let reader = pair.master.try_clone_reader().unwrap();
        let mut publisher = PtyPublisher::new(sender);
        let first = vec![b'x'; OUTPUT_CHUNK_SIZE];
        assert!(view.publish(&mut publisher, PtyRead::Bytes(&first)));
        assert!(view.publish(&mut publisher, PtyRead::Bytes(b"final")));
        let deadline = Instant::now() + Duration::from_millis(30);
        ipc.bridge
            .views
            .lock()
            .unwrap()
            .output_drains
            .insert(view.terminal.view_id, deadline);
        view.reader_state.store(EXIT_DRAIN, Ordering::Release);

        let active = view.clone();
        let (done, retired) = tokio::sync::oneshot::channel();
        let worker = std::thread::spawn(move || {
            read_pty(
                reader,
                &active.reader_state,
                |event| active.publish(&mut publisher, event),
                |reason| active.retire(reason),
            );
            let _ = done.send(());
        });
        let result =
            tokio::time::timeout_at((deadline + Duration::from_secs(1)).into(), retired).await;
        if result.is_err() {
            view.retire(Retirement::Failed);
        }
        drop(pair.slave);
        worker.join().unwrap();
        result
            .expect("idle historical reader outlived its deadline")
            .unwrap();
        assert!(view.closed());
        let key = view.terminal.view_id.to_string();
        assert!(ipc.bridge.view(&key).is_err());
        for expected in [first.as_slice(), b"final"] {
            let chunk = ipc.bridge.read(&key).await.unwrap();
            assert_eq!(chunk.data, expected);
            assert!(!chunk.closed && !chunk.writable);
        }
        assert_eq!(
            ipc.bridge.read(&key).await.unwrap().closure,
            Some(TerminalClosure::GeometryTimeout)
        );
        assert!(ipc.bridge.read(&key).await.is_err());
    }

    #[tokio::test]
    async fn historical_reader_keeps_admitted_output_on_overflow() {
        let ipc = PasteIpc::new();
        let allocation = ipc.bridge.reserve(0, None).unwrap();
        let (view, sender) = ipc.attach_with_allocation(Arc::downgrade(&allocation));
        view.reader_state.store(EXIT_DRAIN, Ordering::Release);
        let mut publisher = PtyPublisher::new(sender);
        let admitted = vec![b'x'; OUTPUT_CHUNK_SIZE];
        assert!(view.publish(&mut publisher, PtyRead::Bytes(&admitted)));
        assert!(!view.publish(&mut publisher, PtyRead::Bytes(b"overflow")));
        assert!(view.closed());
        let key = view.terminal.view_id.to_string();
        assert!(ipc.bridge.view(&key).is_err());
        let chunk = ipc.bridge.read(&key).await.unwrap();
        assert_eq!(chunk.data, admitted);
        assert!(!chunk.closed && !chunk.writable);
        assert_eq!(
            ipc.bridge.read(&key).await.unwrap().closure,
            Some(TerminalClosure::Overflow { high_water: 1 })
        );
    }

    #[tokio::test]
    async fn historical_read_preserves_admitted_output_at_the_deadline() {
        let ipc = PasteIpc::new();
        let allocation = ipc.bridge.reserve(0, None).unwrap();
        let (view, sender) = ipc.attach_with_allocation(Arc::downgrade(&allocation));
        let started = Instant::now();
        {
            let mut output = view.output.lock().await;
            output.drain_started = Some(started);
            output.pending = Some(GridBarrier::HistoricalDrain);
        }
        view.reader_state.store(EXIT_DRAIN, Ordering::Release);
        let mut publisher = PtyPublisher::new(sender);
        assert!(view.publish(&mut publisher, PtyRead::Bytes(b"final")));

        let key = view.terminal.view_id.to_string();
        let chunk = ipc
            .bridge
            .read_with_clock(&key, || started + DRAIN_TIMEOUT)
            .await
            .unwrap();
        assert!(view.closed());
        assert_eq!(chunk.data, b"final");
        assert!(!chunk.closed && !chunk.writable);
        assert_eq!(
            ipc.bridge.read(&key).await.unwrap().closure,
            Some(TerminalClosure::GeometryTimeout)
        );
    }

    #[tokio::test]
    async fn historical_read_preserves_eof_recorded_before_deadline() {
        let ipc = PasteIpc::new();
        let allocation = ipc.bridge.reserve(0, None).unwrap();
        let (view, sender) = ipc.attach_with_allocation(Arc::downgrade(&allocation));
        let started = Instant::now();
        {
            let mut output = view.output.lock().await;
            output.drain_started = Some(started);
            output.pending = Some(GridBarrier::HistoricalDrain);
        }
        view.reader_state.store(EXIT_DRAIN, Ordering::Release);
        let mut publisher = PtyPublisher::new(sender);
        assert!(view.publish(&mut publisher, PtyRead::Bytes(b"final")));

        let key = view.terminal.view_id.to_string();
        let chunk = ipc
            .bridge
            .read_with_clock(&key, || {
                view.retire(Retirement::Eof);
                started + DRAIN_TIMEOUT
            })
            .await
            .unwrap();
        assert_eq!(chunk.data, b"final");
        assert!(!chunk.closed && !chunk.writable);
        assert_eq!(
            ipc.bridge.read(&key).await.unwrap().closure,
            Some(TerminalClosure::Eof)
        );
        assert!(ipc.bridge.read(&key).await.is_err());
    }

    async fn issued_grid_exit(proof: GridExitProof) {
        use remote_sessions_host::model::{HistoryStop, HistoryStopStatus, StopIdentity};
        use std::os::unix::fs::PermissionsExt;

        let ipc = PasteIpc::new();
        let allocation = ipc.bridge.reserve(0, None).unwrap();
        let redraw = matches!(
            proof,
            GridExitProof::RedrawClientGone
                | GridExitProof::RedrawRefreshGone
                | GridExitProof::RedrawExpiredDuringHistory
                | GridExitProof::RedrawWrongOperation
                | GridExitProof::RedrawMissing
                | GridExitProof::RedrawInvalidGrid
                | GridExitProof::RedrawChangedClient
                | GridExitProof::RedrawLive
                | GridExitProof::Deadline
        );
        let fixture = redraw.then(|| {
            let root = std::env::temp_dir().join(format!("rs-grid-{}", Uuid::new_v4().simple()));
            DirBuilder::new().mode(0o700).create(&root).unwrap();
            let fixture = Fixture(root);
            let generation = ipc.target.generation;
            let grid = match proof {
                GridExitProof::RedrawInvalidGrid => Some(("%0", 0)),
                GridExitProof::RedrawChangedClient => Some(("%1", 100)),
                GridExitProof::RedrawRefreshGone
                | GridExitProof::RedrawExpiredDuringHistory
                | GridExitProof::RedrawLive => Some(("%0", 100)),
                _ => None,
            };
            let list = match grid {
                Some((pane, cols)) => format!(
                    "printf '%s\\n' '12|/fixture/tty|$0|@0|{pane}|{generation}|ignore-size|{cols}|30'"
                ),
                None => ":".into(),
            };
            let refresh = if proof == GridExitProof::RedrawLive {
                r#": > "${0%/*}/refreshed""#
            } else {
                r#"echo "can't find client: /fixture/tty" >&2; exit 1"#
            };
            let tmux = fixture.0.join("tmux");
            fs::write(
                &tmux,
                format!(
                    "#!/bin/sh\ncase \"$4\" in\nlist-clients) {list} ;;\nrefresh-client) {refresh} ;;\n*) exit 2 ;;\nesac\n"
                ),
            )
            .unwrap();
            fs::set_permissions(tmux, fs::Permissions::from_mode(0o700)).unwrap();
            fixture
        });
        let tmux = if matches!(proof, GridExitProof::Successor(_)) {
            Some(PathBuf::from("/usr/bin/true"))
        } else {
            fixture.as_ref().map(|fixture| fixture.0.join("tmux"))
        };
        let (view, sender, _pty_slave) = if let Some(tmux) = &tmux {
            let (view, sender) = ipc.attach_with_tmux(
                Arc::downgrade(&allocation),
                2,
                tmux,
                Path::new("/fixture/tty"),
            );
            let pair = native_pty_system()
                .openpty(pty_size(TerminalSize {
                    cols: 100,
                    rows: 30,
                }))
                .unwrap();
            *view.master.lock().unwrap() = Some(pair.master);
            (view, sender, Some(pair.slave))
        } else {
            let (view, sender) = ipc.attach_with_slots(Arc::downgrade(&allocation), 2);
            (view, sender, None)
        };
        let (_, epoch, incarnation) = ipc.grant(&view).await;
        let key = view.terminal.view_id.to_string();
        let identity = TerminalInventoryBinding {
            agent_pid: 12,
            session_id: Uuid::new_v4(),
            operation_id: Some(Uuid::new_v4()),
            workspace_id: Some(Uuid::new_v4()),
        };
        ipc.bridge
            .views
            .lock()
            .unwrap()
            .history_bindings
            .insert(view.terminal.view_id, identity);
        let renderer_id = Uuid::new_v4();
        let started = Instant::now();
        let event = {
            let mut output = view.output.lock().await;
            output.status.committed.revision = 1;
            output.status.epoch = Some(epoch);
            let grid = GridSample {
                size: output.status.committed.size,
                sampled_at_us: 1,
            };
            let event = GeometryEvent {
                status: output.status.clone(),
                bridge_pty: grid,
                client: grid,
            };
            output.renderer_id = Some(renderer_id);
            output.drain_started = Some(started);
            output.pending = Some(GridBarrier::Issued(event.clone()));
            view.drain_revision.store(1, Ordering::Relaxed);
            view.reader_state.store(PAUSE, Ordering::Release);
            event
        };
        if matches!(proof, GridExitProof::Deadline | GridExitProof::Successor(_)) {
            arm_drain_timeout(&view, started + DRAIN_TIMEOUT, 1);
        }
        let acknowledgement = GridAcknowledgement {
            renderer_id,
            epoch: Some(epoch),
            revision: 1,
            size: event.status.committed.size,
            focused: true,
        };
        for wrong in [
            GridAcknowledgement {
                renderer_id: Uuid::new_v4(),
                ..acknowledgement
            },
            GridAcknowledgement {
                revision: 2,
                ..acknowledgement
            },
            GridAcknowledgement {
                epoch: None,
                ..acknowledgement
            },
            GridAcknowledgement {
                size: TerminalSize { cols: 99, rows: 30 },
                ..acknowledgement
            },
        ] {
            assert!(ipc.bridge.acknowledge_grid(&key, wrong).await.is_err());
        }

        let mut publisher = PtyPublisher::new(sender);
        assert!(view.publish(&mut publisher, PtyRead::Bytes(b"final ")));
        if let GridExitProof::Successor(proof) = proof {
            {
                let mut views = ipc.bridge.views.lock().unwrap();
                let id = view.terminal.view_id;
                views.observers.insert(id, Arc::new(ObserverSource::Local));
                views.client_grid_fixture = Some((
                    id,
                    format!(
                        "12|/fixture/tty|$0|@0|%0|{}|ignore-size|100|30",
                        ipc.target.generation
                    ),
                ));
            }
            let mut successor = event.status.clone();
            successor.committed.revision += 1;
            let (ack, ()) = tokio::join!(
                ipc.bridge.acknowledge_grid(&key, acknowledgement),
                async {
                    let (peer, request) = ipc.receive().await;
                    assert!(
                        matches!(request, Request::TerminalStatus { terminal } if terminal == view.terminal)
                    );
                    PasteIpc::reply(
                        peer,
                        Response::TerminalStatus {
                            status: successor.clone(),
                        },
                    );
                }
            );
            assert_eq!(
                ack.unwrap_or_else(|error| panic!("Initial grid for {proof:?}: {error:#}"))
                    .status,
                event.status
            );
            assert_eq!(view.reader_state.load(Ordering::Acquire), PAUSE);
            let expires = started + DRAIN_TIMEOUT;
            {
                let output = view.output.lock().await;
                assert_eq!(output.drain_started, Some(started));
                assert!(matches!(
                    &output.pending,
                    Some(GridBarrier::Successor(status)) if status == &successor
                ));
            }
            assert_eq!(
                ipc.bridge.views.lock().unwrap().pending_grid_deadlines[&view.terminal.view_id],
                expires
            );
            assert!(!view.mutation_grid_ready());
            assert!(
                ipc.bridge
                    .input(&key, b"x".to_vec(), &incarnation.to_string(), false)
                    .await
                    .is_err()
            );
            assert!(
                ipc.bridge
                    .resize(&key, acknowledgement.size, epoch, incarnation)
                    .await
                    .is_err()
            );
            let mut live_status = successor.clone();
            if proof == SuccessorProof::NewerLive {
                live_status.committed.revision += 1;
            }
            let expired = std::cell::Cell::new(false);
            let queued_at_eof = vec![b'x'; OUTPUT_CHUNK_SIZE];
            let read = async {
                if proof == SuccessorProof::LiveAtDeadline {
                    ipc.bridge
                        .read_with_clock(&key, || {
                            if expired.get() {
                                expires
                            } else {
                                Instant::now()
                            }
                        })
                        .await
                } else {
                    ipc.bridge.read(&key).await
                }
            };
            let (read, ()) = tokio::join!(read, async {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::TerminalStatus { terminal } if terminal == view.terminal)
                );
                match proof {
                    SuccessorProof::Changed => PasteIpc::reply(peer, Response::TerminalChanged {}),
                    SuccessorProof::WrongView => {
                        let mut status = successor.clone();
                        status.terminal.view_id = Uuid::new_v4();
                        PasteIpc::reply(peer, Response::TerminalStatus { status });
                    }
                    SuccessorProof::Live
                    | SuccessorProof::NewerLive
                    | SuccessorProof::LiveAtDeadline => {
                        expired.set(proof == SuccessorProof::LiveAtDeadline);
                        PasteIpc::reply(
                            peer,
                            Response::TerminalStatus {
                                status: live_status.clone(),
                            },
                        );
                    }
                    SuccessorProof::Unavailable
                    | SuccessorProof::EofDuringStatus
                    | SuccessorProof::Silent
                    | SuccessorProof::Deadline => {
                        if proof == SuccessorProof::EofDuringStatus {
                            assert!(view.publish(&mut publisher, PtyRead::Bytes(&queued_at_eof)));
                            view.retire(Retirement::Eof);
                            assert_eq!(view.reader_state.load(Ordering::Acquire), PAUSE_EOF);
                            drop(peer);
                            return;
                        }
                        let silent_peer = if proof == SuccessorProof::Silent {
                            Some(peer)
                        } else {
                            drop(peer);
                            None
                        };
                        let (peer, request) = ipc.receive().await;
                        if let Some(silent_peer) = silent_peer {
                            assert!(silent_peer.is_closed());
                        }
                        assert!(matches!(
                            request,
                            Request::ExactHistoryExit {
                                terminal, session_id, operation_id, workspace_id, budget_ms
                            } if terminal == view.terminal && session_id == identity.session_id
                                && Some(operation_id) == identity.operation_id
                                && Some(workspace_id) == identity.workspace_id
                                && (1..=DRAIN_TIMEOUT.as_millis() as u64).contains(&budget_ms)
                        ));
                        PasteIpc::reply(
                            peer,
                            Response::Error {
                                message: "History unavailable".into(),
                            },
                        );
                    }
                }
            });
            match proof {
                SuccessorProof::Changed | SuccessorProof::WrongView => {
                    assert!(read.err().unwrap().to_string().contains("identity changed"));
                    assert!(ipc.bridge.read(&key).await.is_err());
                }
                SuccessorProof::LiveAtDeadline => {
                    let chunk = read.unwrap();
                    assert!(chunk.closed && chunk.data.is_empty());
                    assert!(chunk.geometry.is_none() && !chunk.writable);
                    assert_eq!(chunk.closure, Some(TerminalClosure::GeometryTimeout));
                    assert!(ipc.bridge.read(&key).await.is_err());
                }
                SuccessorProof::Live | SuccessorProof::NewerLive => {
                    assert_eq!(read.unwrap().geometry.unwrap().status, live_status);
                    assert!(
                        !ipc.bridge
                            .views
                            .lock()
                            .unwrap()
                            .pending_grid_deadlines
                            .contains_key(&view.terminal.view_id)
                    );
                    let (ack, ()) = tokio::join!(
                        ipc.bridge.acknowledge_grid(
                            &key,
                            GridAcknowledgement {
                                revision: live_status.committed.revision,
                                ..acknowledgement
                            },
                        ),
                        async {
                            let (peer, request) = ipc.receive().await;
                            assert!(
                                matches!(request, Request::TerminalStatus { terminal } if terminal == view.terminal)
                            );
                            PasteIpc::reply(
                                peer,
                                Response::TerminalStatus {
                                    status: live_status.clone(),
                                },
                            );
                        }
                    );
                    assert_eq!(ack.unwrap().status, live_status);
                    let chunk = ipc.bridge.read(&key).await.unwrap();
                    assert_eq!(chunk.data, b"final ");
                    assert!(chunk.geometry.is_none());
                }
                SuccessorProof::Unavailable
                | SuccessorProof::EofDuringStatus
                | SuccessorProof::Silent
                | SuccessorProof::Deadline => {
                    let chunk = read.unwrap();
                    assert_eq!(chunk.data, b"final ");
                    assert!(!chunk.closed && !chunk.writable && !chunk.observer_ready);
                    assert!(chunk.status.is_none() && chunk.geometry.is_none());
                    if proof == SuccessorProof::EofDuringStatus {
                        assert_eq!(view.drain_closure(), Some(TerminalClosure::Eof));
                    } else {
                        assert_eq!(
                            ipc.bridge.views.lock().unwrap().output_drains[&view.terminal.view_id],
                            expires
                        );
                        assert!(view.output_only());
                    }
                    assert!(
                        ipc.bridge
                            .acknowledge_grid(
                                &key,
                                GridAcknowledgement {
                                    revision: successor.committed.revision,
                                    ..acknowledgement
                                }
                            )
                            .await
                            .is_err()
                    );
                    assert!(
                        ipc.bridge
                            .input(&key, b"x".to_vec(), &incarnation.to_string(), false)
                            .await
                            .is_err()
                    );
                    assert!(
                        ipc.bridge
                            .resize(&key, acknowledgement.size, epoch, incarnation)
                            .await
                            .is_err()
                    );
                    assert!(!refresh_control_attempt(&view, false, Instant::now).await);
                    let closure = if proof == SuccessorProof::Deadline {
                        assert!(view.publish(&mut publisher, PtyRead::Bytes(b"before expiry")));
                        let last = ipc.bridge.read_with_clock(&key, || expires).await.unwrap();
                        assert_eq!(last.data, b"before expiry");
                        assert!(!last.closed && !last.writable && last.geometry.is_none());
                        ipc.bridge.read(&key).await.unwrap()
                    } else {
                        if proof != SuccessorProof::EofDuringStatus {
                            assert!(view.publish(&mut publisher, PtyRead::Bytes(b"bytes")));
                            view.retire(Retirement::Eof);
                        }
                        let last = ipc.bridge.read(&key).await.unwrap();
                        if proof == SuccessorProof::EofDuringStatus {
                            assert_eq!(last.data, queued_at_eof);
                        } else {
                            assert_eq!(last.data, b"bytes");
                        }
                        assert!(!last.writable && last.geometry.is_none());
                        ipc.bridge.read(&key).await.unwrap()
                    };
                    assert!(closure.closed && closure.data.is_empty());
                    assert_eq!(
                        closure.closure,
                        Some(if proof == SuccessorProof::Deadline {
                            TerminalClosure::GeometryTimeout
                        } else {
                            TerminalClosure::Eof
                        })
                    );
                    assert!(ipc.bridge.read(&key).await.is_err());
                }
            }
            ipc.no_request().await;
            return;
        }
        if proof == GridExitProof::History {
            assert!(view.publish(&mut publisher, PtyRead::Bytes(b"bytes")));
            view.retire(Retirement::Eof);
            assert_eq!(view.reader_state.load(Ordering::Acquire), PAUSE_EOF);
        }

        if proof == GridExitProof::Expired {
            assert!(
                ipc.bridge
                    .acknowledge_grid_with_clock(&key, acknowledgement, || started + DRAIN_TIMEOUT)
                    .await
                    .is_err()
            );
            assert_eq!(
                ipc.bridge.read(&key).await.unwrap().closure,
                Some(TerminalClosure::GeometryTimeout)
            );
            ipc.no_request().await;
            return;
        }

        let history_expired = AtomicBool::new(false);
        let (settled, ()) = tokio::join!(
            ipc.bridge
                .acknowledge_grid_with_clock(&key, acknowledgement, || {
                    if history_expired.load(Ordering::Relaxed) {
                        started + DRAIN_TIMEOUT
                    } else {
                        Instant::now()
                    }
                }),
            async {
                let (peer, request) = ipc.receive().await;
                assert!(
                    matches!(request, Request::TerminalStatus { terminal } if terminal == view.terminal)
                );
                if proof == GridExitProof::Changed {
                    PasteIpc::reply(peer, Response::TerminalChanged {});
                    return;
                }
                if proof == GridExitProof::Live {
                    // @invariant: EOF cannot be settled by a later live reply.
                    view.retire(Retirement::Eof);
                    PasteIpc::reply(
                        peer,
                        Response::TerminalStatus {
                            status: event.status.clone(),
                        },
                    );
                    return;
                }
                if redraw {
                    let mut status = event.status.clone();
                    if proof == GridExitProof::RedrawClientGone {
                        status.committed.revision += 1;
                    }
                    PasteIpc::reply(peer, Response::TerminalStatus { status });
                    if matches!(
                        proof,
                        GridExitProof::RedrawInvalidGrid
                            | GridExitProof::RedrawChangedClient
                            | GridExitProof::RedrawLive
                    ) {
                        return;
                    }
                } else {
                    PasteIpc::reply(
                        peer,
                        Response::Error {
                            message: "Terminal pane has exited".into(),
                        },
                    );
                }
                let (peer, request) = ipc.receive().await;
                let Request::ExactHistoryExit {
                    mut terminal,
                    session_id,
                    mut operation_id,
                    workspace_id,
                    budget_ms,
                } = request
                else {
                    panic!("Expected an exact History exit request");
                };
                assert_eq!(terminal, view.terminal);
                assert_eq!(session_id, identity.session_id);
                assert_eq!(Some(operation_id), identity.operation_id);
                assert_eq!(Some(workspace_id), identity.workspace_id);
                assert!((1..=DRAIN_TIMEOUT.as_millis() as u64).contains(&budget_ms));
                if matches!(proof, GridExitProof::Stop | GridExitProof::Deadline) {
                    assert_eq!(view.reader_state.load(Ordering::Acquire), CHECK_EXIT);
                    assert!(
                        ipc.bridge
                            .input(&key, b"x".to_vec(), &incarnation.to_string(), false)
                            .await
                            .is_err()
                    );
                    assert!(
                        ipc.bridge
                            .resize(&key, event.client.size, epoch, incarnation)
                            .await
                            .is_err()
                    );
                    assert!(!refresh_control_attempt(&view, false, Instant::now).await);
                }
                if matches!(
                    proof,
                    GridExitProof::WrongOperation | GridExitProof::RedrawWrongOperation
                ) {
                    operation_id = Uuid::new_v4();
                }
                if proof == GridExitProof::WrongView {
                    terminal.view_id = Uuid::new_v4();
                }
                let stop_operation = matches!(
                    proof,
                    GridExitProof::Stop
                        | GridExitProof::LateChangedStatus
                        | GridExitProof::WrongStop
                        | GridExitProof::IndependentExit
                )
                .then(|| HistoryStop {
                    operation: StopIdentity {
                        session_id,
                        runtime_id: if proof == GridExitProof::WrongStop {
                            Uuid::new_v4()
                        } else {
                            terminal.target.runtime_id
                        },
                        mutation_id: Uuid::new_v4(),
                    },
                    status: if proof == GridExitProof::IndependentExit {
                        HistoryStopStatus::Unconfirmed
                    } else {
                        HistoryStopStatus::Stopped
                    },
                });
                let reply = match proof {
                    GridExitProof::Blocked
                    | GridExitProof::Missing
                    | GridExitProof::RedrawMissing => Response::Error {
                        message: "Exact History unavailable".into(),
                    },
                    _ => Response::ExactHistoryExit {
                        terminal,
                        session_id,
                        operation_id,
                        workspace_id,
                        stop_operation,
                    },
                };
                if matches!(
                    proof,
                    GridExitProof::ExpiredDuringHistory | GridExitProof::RedrawExpiredDuringHistory
                ) {
                    history_expired.store(true, Ordering::Relaxed);
                }
                PasteIpc::reply(peer, reply);
            }
        );

        if proof == GridExitProof::RedrawLive {
            let settled = settled.unwrap();
            assert_eq!(settled.status, event.status);
            assert_eq!(settled.client.size, event.client.size);
            assert!(fixture.as_ref().unwrap().0.join("refreshed").exists());
            assert!(view.output.lock().await.pending.is_none());
            assert_eq!(view.reader_state.load(Ordering::Acquire), RESUME);
        } else if proof == GridExitProof::LateChangedStatus {
            assert!(settled.is_ok());
            let mut views = ipc.bridge.views.lock().unwrap();
            assert!(views.live.contains_key(&view.terminal.view_id));
            assert!(
                arbitrate_status(&mut views, &view, &Err(StatusFailure::Changed))
                    .unwrap()
                    .is_none()
            );
            assert!(views.readable_view(&view.terminal.view_id).is_none());
        } else if matches!(
            proof,
            GridExitProof::History
                | GridExitProof::RedrawClientGone
                | GridExitProof::RedrawRefreshGone
                | GridExitProof::Stop
                | GridExitProof::IndependentExit
                | GridExitProof::Deadline
        ) {
            let settled = settled.unwrap();
            assert_eq!(settled.status, event.status);
            assert_eq!(settled.client.size, event.client.size);
            assert_eq!(settled.bridge_pty.size, event.bridge_pty.size);
            assert!(
                ipc.bridge
                    .input(&key, b"x".to_vec(), &incarnation.to_string(), false)
                    .await
                    .is_err()
            );
            assert!(
                ipc.bridge
                    .resize(&key, event.client.size, epoch, incarnation)
                    .await
                    .is_err()
            );
            assert!(ipc.bridge.status(&key).await.is_err());
            assert!(
                ipc.bridge
                    .acknowledge_grid(&key, acknowledgement)
                    .await
                    .is_err()
            );
            assert!(!refresh_control_attempt(&view, false, Instant::now).await);
            assert!(view.control.lock().await.lease.is_none());
            let mut tail = Vec::new();
            if proof != GridExitProof::History {
                assert_eq!(view.output.lock().await.drain_started, Some(started));
                assert_eq!(view.drain_revision.load(Ordering::Relaxed), 1);
                let chunk = ipc.bridge.read(&key).await.unwrap();
                assert!(
                    !chunk.writable
                        && !chunk.closed
                        && chunk.geometry.is_none()
                        && chunk.status.is_none()
                );
                tail.extend(chunk.data);
                if proof == GridExitProof::Deadline {
                    assert_eq!(tail, b"final ");
                    assert!(view.publish(&mut publisher, PtyRead::Bytes(b"bytes")));
                    let pair = native_pty_system()
                        .openpty(pty_size(acknowledgement.size))
                        .unwrap();
                    let fd = pair.master.as_raw_fd().unwrap();
                    set_local_pty_nonblocking(unsafe { BorrowedFd::borrow_raw(fd) }).unwrap();
                    let reader = pair.master.try_clone_reader().unwrap();
                    let active = view.clone();
                    let (done, retired) = tokio::sync::oneshot::channel();
                    let reader = std::thread::spawn(move || {
                        read_pty(
                            reader,
                            &active.reader_state,
                            |event| active.publish(&mut publisher, event),
                            |reason| active.retire(reason),
                        );
                        let _ = done.send(());
                    });
                    tokio::time::timeout_at(
                        (started + DRAIN_TIMEOUT + Duration::from_secs(1)).into(),
                        retired,
                    )
                    .await
                    .unwrap()
                    .unwrap();
                    reader.join().unwrap();
                    assert!(view.closed());
                    assert!(ipc.bridge.view(&key).is_err());
                    let chunk = ipc.bridge.read(&key).await.unwrap();
                    assert_eq!(chunk.data, b"bytes");
                    assert!(!chunk.writable && !chunk.closed);
                    assert_eq!(
                        ipc.bridge.read(&key).await.unwrap().closure,
                        Some(TerminalClosure::GeometryTimeout)
                    );
                    ipc.no_request().await;
                    return;
                }
                read_pty(
                    Box::new(std::io::Cursor::new(b"bytes\xe2\x82")),
                    &view.reader_state,
                    |event| view.publish(&mut publisher, event),
                    |reason| view.retire(reason),
                );
            }
            loop {
                let chunk = ipc.bridge.read(&key).await.unwrap();
                assert!(!chunk.writable && chunk.geometry.is_none() && chunk.status.is_none());
                tail.extend(chunk.data);
                if chunk.closed {
                    assert_eq!(chunk.closure, Some(TerminalClosure::Eof));
                    break;
                }
            }
            let expected: &[u8] = if proof == GridExitProof::History {
                b"final bytes"
            } else {
                b"final bytes\xe2\x82"
            };
            assert_eq!(tail, expected);
        } else if matches!(
            proof,
            GridExitProof::RedrawInvalidGrid | GridExitProof::RedrawChangedClient
        ) {
            let expected = if proof == GridExitProof::RedrawInvalidGrid {
                "Invalid tmux client grid"
            } else {
                "Terminal attachment identity changed"
            };
            assert_eq!(settled.unwrap_err().to_string(), expected);
            assert!(ipc.bridge.read(&key).await.is_err());
        } else if matches!(
            proof,
            GridExitProof::ExpiredDuringHistory | GridExitProof::RedrawExpiredDuringHistory
        ) {
            assert_eq!(settled.unwrap_err().to_string(), DRAIN_TIMEOUT_ERROR);
            assert_eq!(
                ipc.bridge.read(&key).await.unwrap().closure,
                Some(TerminalClosure::GeometryTimeout)
            );
        } else {
            assert!(settled.is_err(), "{proof:?}");
            assert!(ipc.bridge.read(&key).await.is_err(), "{proof:?}");
        }
        ipc.no_request().await;
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum GridScenario {
        Ordinary,
        Eof,
        RestoredWriter,
        WriterCandidate,
    }

    async fn ordered_independent_grids(scenario: GridScenario) {
        use remote_sessions_host::{
            decode_local_fixture, encode_local_observation,
            model::{CommittedGeometry, ProviderSample, ResizeIntent, TerminalTarget},
        };
        use std::os::unix::fs::PermissionsExt;

        let root = Path::new("/tmp")
            .canonicalize()
            .unwrap()
            .join(format!("rs-{}", Uuid::new_v4().simple()));
        DirBuilder::new().mode(0o700).create(&root).unwrap();
        let fixture = Fixture(root);
        let tmux = fixture.0.join("tmux");
        let epoch = ResizeEpoch {
            agent: Uuid::new_v4(),
            owner: Uuid::new_v4(),
        };
        let generation = Uuid::new_v4();
        let initial_size = TerminalSize {
            cols: 100,
            rows: 30,
        };
        let desired = TerminalSize {
            cols: 117,
            rows: 39,
        };
        let runtime_id = Uuid::new_v4();
        let token = Uuid::new_v4();
        let intent = ResizeIntent {
            id: Uuid::new_v4(),
            epoch,
        };
        let listener = UnixListener::bind(fixture.0.join("agent.sock")).unwrap();
        let program = r#"#!/bin/sh
set -eu
root=$(dirname "$0")
case "$4" in
  attach-session)
    printf '%s\n%s\n' "$$" "$(tty)" > "$root/client"
    printf 'initial stream\033['
    while [ ! -f "$root/suffix" ]; do /bin/sleep 0.01; done
    printf '2H'
    while [ ! -f "$root/redraw" ]; do
      if [ -f "$root/end-while-paused" ]; then
        printf 'unacknowledged grid output'
        : > "$root/final-written"
        exit 0
      fi
      /bin/sleep 0.01
    done
    printf 'redraw stream'
    exec /bin/sleep 30
    ;;
  list-clients)
    { read -r pid; read -r tty; } < "$root/client"
    set -- $(stty size < "$tty")
    printf '%s|%s|$0|@0|%%0|GENERATION|ignore-size|%s|%s\n' "$pid" "$tty" "$2" "$1"
    ;;
  refresh-client)
    { read -r pid; read -r tty; } < "$root/client"
    test "$6" = "$tty"
    printf '%s' redraw > "$root/redraw"
    ;;
  *) exit 1 ;;
esac
"#;
        fs::write(
            &tmux,
            program.replace("GENERATION", &generation.to_string()),
        )
        .unwrap();
        fs::set_permissions(&tmux, fs::Permissions::from_mode(0o700)).unwrap();

        let admission_count = Arc::new(AtomicU64::new(0));
        let dispatched = admission_count.clone();
        let provider_reached = Arc::new(AtomicU64::new(0));
        let provider = provider_reached.clone();
        let successor = Arc::new(AtomicBool::new(false));
        let successor_committed = successor.clone();
        let server = tokio::spawn(async move {
            let mut status = None;
            loop {
                let (mut peer, _) = listener.accept().await.unwrap();
                let mut line = String::new();
                BufReader::new(&mut peer)
                    .read_line(&mut line)
                    .await
                    .unwrap();
                let reply = match decode_local_fixture::<Request>(line.as_bytes()).unwrap() {
                    Request::OpenTerminal {
                        runtime_id: actual,
                        view_id,
                    } => {
                        assert_eq!(actual, runtime_id);
                        let current = TerminalStatus {
                            terminal: TerminalView {
                                target: TerminalTarget {
                                    runtime_id,
                                    generation,
                                    session: "$0".into(),
                                    window: "@0".into(),
                                    pane: "%0".into(),
                                    pid: 123,
                                    process_start: 456,
                                },
                                view_id,
                                agent_epoch: epoch.agent,
                            },
                            epoch: Some(epoch),
                            committed: CommittedGeometry {
                                size: initial_size,
                                revision: 0,
                                intent: None,
                            },
                            provider: Some(ProviderSample {
                                size: initial_size,
                                sampled_at_us: 1,
                            }),
                            observation: ObservationState::Observed,
                        };
                        status = Some(current.clone());
                        Response::TerminalOpened { status: current }
                    }
                    Request::AcquireTerminal { terminal } => {
                        assert_eq!(status.as_ref().unwrap().terminal, terminal);
                        Response::TerminalControl { token, epoch }
                    }
                    Request::ResizeTerminal {
                        terminal,
                        token: actual,
                        sequence,
                        size,
                    } => {
                        let current = status.as_mut().unwrap();
                        assert_eq!(terminal, current.terminal);
                        assert_eq!(actual, token);
                        assert_eq!(sequence, 0);
                        assert_eq!(size, desired);
                        dispatched.fetch_add(1, Ordering::Relaxed);
                        current.committed = CommittedGeometry {
                            size,
                            revision: 1,
                            intent: Some(intent),
                        };
                        current.observation = ObservationState::Pending;
                        Response::Resize {
                            resize: ResizeResult::Committed {
                                admission: intent,
                                status: current.clone(),
                            },
                        }
                    }
                    Request::TerminalStatus { terminal } => {
                        let current = status.as_mut().unwrap();
                        assert_eq!(terminal, current.terminal);
                        if successor_committed.load(Ordering::Relaxed) {
                            current.committed.revision = 2;
                            current.committed.size.cols = desired.cols + 1;
                        }
                        if provider.load(Ordering::Relaxed) == 1 {
                            current.provider = Some(ProviderSample {
                                size: current.committed.size,
                                sampled_at_us: 2,
                            });
                            current.observation = ObservationState::Observed;
                        }
                        Response::TerminalStatus {
                            status: current.clone(),
                        }
                    }
                    Request::Renew { token: actual, .. }
                    | Request::Release { token: actual, .. } => {
                        assert_eq!(token, actual);
                        Response::Accepted {}
                    }
                    other => panic!("Unexpected request: {other:?}"),
                };
                let line = encode_local_observation(&reply).unwrap() + "\n";
                peer.write_all(line.as_bytes()).await.unwrap();
            }
        });

        let bridge = DesktopBridge::new(Some(fixture.0.clone()), tmux);
        let view = bridge.attach(&runtime_id.to_string()).await.unwrap();
        let key = &view.view_id;
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut output = Vec::new();
            let incarnation = loop {
                let chunk = bridge.read(key).await.unwrap();
                assert!(!chunk.closed);
                output.extend(chunk.data);
                if chunk.writable && output == b"initial stream\x1b[" {
                    break chunk.paste_incarnation.unwrap();
                }
            };
            assert!(
                bridge
                    .resize(
                        key,
                        TerminalSize {
                            rows: 201,
                            ..desired
                        },
                        epoch,
                        incarnation
                    )
                    .await
                    .is_err()
            );
            assert_eq!(admission_count.load(Ordering::Relaxed), 0);
            let live = bridge.view(key).unwrap();
            let renderer_id = Uuid::new_v4();
            let restored = matches!(
                scenario,
                GridScenario::RestoredWriter | GridScenario::WriterCandidate
            );
            let initial_grid = view.status.committed;
            if restored {
                bridge.views.lock().unwrap().restored_writers.insert(
                    live.terminal.view_id,
                    RestoredWriter {
                        source: Arc::new(ObserverSource::Local),
                        upgrade: None,
                        committed_grid: initial_grid,
                        acknowledged_grid: None,
                        confirming: false,
                        confirmed: false,
                    },
                );
                bridge
                    .acknowledge_grid(
                        key,
                        GridAcknowledgement {
                            renderer_id,
                            epoch: Some(epoch),
                            revision: initial_grid.revision,
                            size: initial_grid.size,
                            focused: true,
                        },
                    )
                    .await
                    .unwrap();
                assert!(live.mutation_grid_ready());
            }
            let ResizeResult::Committed { status, .. } = bridge
                .resize(key, desired, epoch, incarnation)
                .await
                .unwrap()
            else {
                panic!("Expected a committed request");
            };
            assert_eq!(status.committed.revision, 1);
            assert_eq!(status.provider.unwrap().size, initial_size);
            assert_eq!(admission_count.load(Ordering::Relaxed), 1);
            live.output.lock().await.refresh_at = Instant::now();
            let draining = bridge.read(key).await.unwrap();
            assert_eq!(draining.status.unwrap().committed.revision, 1);
            assert!(draining.geometry.is_none() && draining.data.is_empty());
            assert_eq!(live.reader_state.load(Ordering::Acquire), DRAIN);
            let started = live.output.lock().await.drain_started.unwrap();
            live.output.lock().await.refresh_at = Instant::now();
            let still_draining = bridge.read(key).await.unwrap();
            assert!(still_draining.status.is_some());
            assert!(still_draining.geometry.is_none() && still_draining.data.is_empty());
            assert_eq!(live.output.lock().await.drain_started, Some(started));
            assert_eq!(
                sample_master(live.master.lock().unwrap().as_deref().unwrap())
                    .unwrap()
                    .size,
                initial_size
            );
            let acknowledgement = GridAcknowledgement {
                renderer_id,
                epoch: Some(epoch),
                revision: 1,
                size: desired,
                focused: true,
            };
            assert!(bridge.acknowledge_grid(key, acknowledgement).await.is_err());
            assert!(!fixture.0.join("redraw").exists());
            fs::write(fixture.0.join("suffix"), b"").unwrap();
            let event = loop {
                let chunk = bridge.read(key).await.unwrap();
                assert!(!chunk.closed);
                output.extend(chunk.data);
                if let Some(event) = chunk.geometry {
                    break event;
                }
            };
            assert_eq!(output, b"initial stream\x1b[2H");
            assert_eq!(event.status.terminal, view.status.terminal);
            assert_eq!(event.client.size, desired);
            assert_eq!(event.bridge_pty.size, desired);
            assert_eq!(live.reader_state.load(Ordering::Acquire), PAUSE);
            assert!(!fixture.0.join("redraw").exists());
            for wrong in [
                GridAcknowledgement {
                    revision: 0,
                    ..acknowledgement
                },
                GridAcknowledgement {
                    epoch: None,
                    ..acknowledgement
                },
                GridAcknowledgement {
                    size: initial_size,
                    ..acknowledgement
                },
            ] {
                assert!(bridge.acknowledge_grid(key, wrong).await.is_err());
                assert_eq!(live.reader_state.load(Ordering::Acquire), PAUSE);
            }
            assert!(!fixture.0.join("redraw").exists());
            if scenario == GridScenario::Eof {
                fs::write(fixture.0.join("end-while-paused"), b"").unwrap();
                while !fixture.0.join("final-written").exists() {
                    tokio::time::sleep(CLEANUP_POLL).await;
                }
                {
                    let output = live.output.lock().await;
                    let Some(GridBarrier::Issued(pending)) = &output.pending else {
                        panic!("Expected the issued geometry");
                    };
                    assert_eq!(pending.status, event.status);
                    assert!(output.receiver.is_empty());
                    assert_eq!(output.applied_revision, 0);
                    assert_eq!(live.reader_state.load(Ordering::Acquire), PAUSE);
                }
                live.retire(Retirement::Eof);
                assert!(bridge.acknowledge_grid(key, acknowledgement).await.is_err());
                let closed = bridge.read(key).await.unwrap();
                assert_eq!(closed.closure, Some(TerminalClosure::GeometryTimeout));
                assert!(closed.closed && !closed.writable && closed.data.is_empty());
                assert!(closed.geometry.is_none() && closed.status.is_none());
                assert!(bridge.read(key).await.is_err());
                assert!(
                    bridge
                        .input(
                            key,
                            b"after close".to_vec(),
                            &incarnation.to_string(),
                            false
                        )
                        .await
                        .is_err()
                );
                assert!(!fixture.0.join("redraw").exists());
                return;
            }
            provider_reached.store(1, Ordering::Relaxed);
            if scenario == GridScenario::WriterCandidate {
                let mut control = live.control.lock().await;
                control.lease = None;
                live.publish_control(&control);
                bridge.views.lock().unwrap().writer_candidates.insert(
                    runtime_id,
                    WriterCandidate {
                        view_id: live.terminal.view_id,
                        allocation: live.allocation.clone(),
                        proof: None,
                    },
                );
            }
            if scenario == GridScenario::RestoredWriter {
                successor.store(true, Ordering::Relaxed);
            }
            let observed = bridge.acknowledge_grid(key, acknowledgement).await.unwrap();
            let acknowledged_grid = || {
                bridge.views.lock().unwrap().restored_writers[&live.terminal.view_id]
                    .acknowledged_grid
            };
            if scenario == GridScenario::WriterCandidate {
                assert_eq!(acknowledged_grid(), Some(event.status.committed));
                assert!(
                    bridge
                        .resize(key, desired, epoch, incarnation)
                        .await
                        .is_err()
                );
                assert_eq!(admission_count.load(Ordering::Relaxed), 1);
            }
            if scenario == GridScenario::RestoredWriter {
                assert_eq!(observed.status.committed, event.status.committed);
                assert_eq!(acknowledged_grid(), Some(event.status.committed));
                assert!(!live.mutation_grid_ready());
                let next = bridge.read(key).await.unwrap();
                assert!(!next.writable);
                let next = next.geometry.unwrap();
                assert_eq!(next.status.committed.revision, 2);
                assert_eq!(next.status.committed.size.cols, desired.cols + 1);
                assert!(!live.mutation_grid_ready());
                let settled = bridge
                    .acknowledge_grid(
                        key,
                        GridAcknowledgement {
                            revision: next.status.committed.revision,
                            size: next.status.committed.size,
                            ..acknowledgement
                        },
                    )
                    .await
                    .unwrap();
                assert_eq!(settled.status.committed, next.status.committed);
                assert_eq!(acknowledged_grid(), Some(next.status.committed));
                assert!(live.mutation_grid_ready());
                assert!(bridge.read(key).await.unwrap().writable);
                bridge.detach(key);
                return;
            }
            assert_eq!(observed.status.provider.unwrap().size, desired);
            assert_eq!(observed.bridge_pty.size, desired);
            assert_eq!(observed.client.size, desired);
            assert_eq!(
                fs::read_to_string(fixture.0.join("redraw")).unwrap(),
                "redraw"
            );
            assert_eq!(live.reader_state.load(Ordering::Acquire), RESUME);
            let mut resumed = Vec::new();
            while resumed.len() < b"redraw stream".len() {
                let chunk = bridge.read(key).await.unwrap();
                assert!(!chunk.closed && chunk.geometry.is_none());
                if scenario == GridScenario::WriterCandidate {
                    assert!(!chunk.writable);
                }
                resumed.extend(chunk.data);
            }
            assert_eq!(resumed, b"redraw stream");
            bridge.detach(key);
            assert!(
                bridge
                    .resize(key, desired, epoch, incarnation)
                    .await
                    .is_err()
            );
        })
        .await
        .unwrap();
        server.abort();
    }
}
