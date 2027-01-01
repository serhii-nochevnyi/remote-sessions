#[cfg(test)]
use crate::model::PasteAdmission;
use crate::{
    catalog::{CatalogLane, ServerGeneration},
    engine::{
        Engine, HISTORY_PAGE_BUDGET, TtyIdentity, WifiPublication, WifiPublicationFence,
        WifiReplyFence, tty_identity, wifi_client_start,
    },
    model::{CommittedGeometry, TerminalSize, TerminalTarget},
    terminal_attachment::{AttachmentSpec, LaunchedAttachment, pty_size},
    wifi_listener::{ListenerControl, RuntimeAdmission, RuntimeWriteProof},
};
use anyhow::{Context, Result, ensure};
use remote_sessions_protocol::wifi_wire::{
    CancelFrameBeforeWrite, Channel, FrameWriteOutcome, InventoryCursor, MAX_INVENTORY_ROWS,
    MAX_OUTPUT_BYTES, MAX_VIEW_OUTPUT_CHUNKS, ManagedSession, ManagedTarget, ObserverEvent,
    ObserverMessage, ObserverScope, ObserverStatus, TrialConnectionId, WireError,
    check_frame_write_deadline,
};
use std::{
    cell::Cell,
    fs,
    future::{pending, poll_fn},
    io::{self, ErrorKind, Read},
    path::PathBuf,
    pin::Pin,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, TryLockError,
        atomic::{AtomicBool, Ordering},
    },
    task::{Context as TaskContext, Poll, Waker},
    thread,
    time::{Duration, Instant as MonotonicInstant},
};
#[cfg(target_os = "macos")]
use std::{net::SocketAddr, os::fd::AsRawFd};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    sync::{Semaphore, SemaphorePermit, mpsc, oneshot, watch},
    task::JoinHandle,
    time::{Instant, sleep_until, timeout_at},
};
use uuid::Uuid;

#[path = "wifi_control.rs"]
mod wifi_control;
use wifi_control::{ControlAuthority, ControlPeer, Grant, PeerLifetime};

const PTY_POLL: Duration = Duration::from_millis(5);
const GRID_POLL: Duration = Duration::from_millis(500);
const SUBMISSION_RETRY: Duration = Duration::from_millis(5);
const OBSERVER_REAP_BUDGET: Duration = Duration::from_millis(500);
const OBSERVER_REAP_RECHECK: Duration = Duration::from_millis(100);
const MAX_OBSERVER_CHILDREN: usize = 8;
static OBSERVER_CLEANUP: ObserverCleanup = ObserverCleanup::new(MAX_OBSERVER_CHILDREN);

pub(super) struct InventoryPage {
    pub rows: Vec<ManagedSession>,
    pub after: Option<Uuid>,
    pub fences: Vec<WifiPublicationFence>,
}

#[derive(Clone)]
pub(super) struct ProvenObserver {
    pub terminal: TerminalTarget,
    pub server: ServerGeneration,
    pub committed: CommittedGeometry,
}

impl ProvenObserver {
    fn same_target(&self, other: &Self) -> bool {
        self.terminal == other.terminal && self.server == other.server
    }

    fn matches_attachment(&self, fresh: &Self) -> bool {
        self.same_target(fresh) && fresh.committed.size.supported()
    }
}

pub(super) struct ObserverClient {
    pub pid: u32,
    pub tty: PathBuf,
    start: u64,
    device: TtyIdentity,
    master: Mutex<Box<dyn portable_pty::MasterPty + Send>>,
}

impl ObserverClient {
    pub(super) fn verify_process(&self) -> Result<()> {
        ensure!(
            wifi_client_start(self.pid)? == self.start,
            "Observer client process changed"
        );
        Ok(())
    }

    fn verify_pty(&self, size: TerminalSize) -> Result<()> {
        ensure!(
            tty_identity(&fs::symlink_metadata(&self.tty)?)? == self.device,
            "Observer PTY identity changed"
        );
        ensure!(
            self.master.lock().unwrap().get_size()? == pty_size(size),
            "Observer PTY grid changed"
        );
        Ok(())
    }

    fn verify_writer_identity(&self, size: TerminalSize) -> Result<()> {
        self.verify_pty(size)?;
        self.verify_process()
    }
}

pub(super) struct OpenObserver {
    pub proof: ProvenObserver,
    pub reader: Box<dyn Read + Send>,
    pub client: ObserverClient,
}

pub(super) struct ObserverPty {
    reader: Box<dyn Read + Send>,
    retirement: Option<ObserverRetirement>,
}

struct SpawnedObserver<T> {
    reader: Box<dyn Read + Send>,
    child: Box<dyn portable_pty::Child + Send + Sync>,
    client: T,
}

struct ObserverCleanup {
    slots: Semaphore,
    state: Mutex<ObserverCleanupState>,
    ready: Condvar,
}

struct ObserverCleanupState {
    reaper_started: bool,
    unreaped: Vec<UnreapedObserver>,
}

impl ObserverCleanup {
    const fn new(capacity: usize) -> Self {
        Self {
            slots: Semaphore::const_new(capacity),
            state: Mutex::new(ObserverCleanupState {
                reaper_started: false,
                unreaped: Vec::new(),
            }),
            ready: Condvar::new(),
        }
    }

    fn ensure_reaper(&'static self) -> io::Result<()> {
        let mut state = self.state.lock().unwrap();
        if !state.reaper_started {
            thread::Builder::new()
                .name("observer-pty-reaper".into())
                .spawn(|| self.reap_retained())?;
            state.reaper_started = true;
        }
        Ok(())
    }

    fn retain(&self, observer: UnreapedObserver) {
        self.state.lock().unwrap().unreaped.push(observer);
        self.ready.notify_one();
    }

    fn reap_retained(&self) {
        let mut retained = Vec::new();
        loop {
            {
                let mut state = self.state.lock().unwrap();
                if retained.is_empty() {
                    state = self
                        .ready
                        .wait_while(state, |state| state.unreaped.is_empty())
                        .unwrap();
                }
                retained.append(&mut state.unreaped);
            }
            retained.retain_mut(|observer| match observer.child.try_wait() {
                Ok(Some(_)) => false,
                Ok(None) => {
                    observer.signal_if_needed();
                    true
                }
                Err(_) => true,
            });
            if !retained.is_empty() {
                thread::sleep(OBSERVER_REAP_RECHECK);
            }
        }
    }
}

struct UnreapedObserver {
    child: Box<dyn portable_pty::Child + Send + Sync>,
    signalled: bool,
    _slot: SemaphorePermit<'static>,
}

impl UnreapedObserver {
    fn signal_if_needed(&mut self) {
        if !self.signalled {
            self.signalled = self.child.kill().is_ok();
        }
    }
}

struct ObserverRetirement {
    cleanup: &'static ObserverCleanup,
    pending: Option<UnreapedObserver>,
}

impl ObserverRetirement {
    fn run(mut self) {
        let deadline = MonotonicInstant::now() + OBSERVER_REAP_BUDGET;
        let observer = self.pending.as_mut().unwrap();
        loop {
            match observer.child.try_wait() {
                Ok(Some(_)) => {
                    drop(self.pending.take());
                    return;
                }
                _ if MonotonicInstant::now() >= deadline => return,
                Ok(None) => observer.signal_if_needed(),
                Err(_) => {}
            }
            thread::sleep(
                PTY_POLL.min(deadline.saturating_duration_since(MonotonicInstant::now())),
            );
        }
    }
}

impl Drop for ObserverRetirement {
    fn drop(&mut self) {
        if let Some(child) = self.pending.take() {
            self.cleanup.retain(child);
        }
    }
}

impl ObserverPty {
    pub(super) fn launch(spec: AttachmentSpec) -> Result<(ObserverClient, Self)> {
        let (pty, (pid, master, tty)) = Self::launch_with(&OBSERVER_CLEANUP, || {
            let LaunchedAttachment {
                reader,
                child,
                master,
                tty,
            } = spec.launch()?;
            let pid = child.process_id();
            Ok(SpawnedObserver {
                reader,
                child,
                client: (pid, master, tty),
            })
        })?;
        let pid = pid
            .filter(|pid| *pid > 0)
            .context("Observer client PID unavailable")?;
        let client = ObserverClient {
            pid,
            device: tty_identity(&fs::symlink_metadata(&tty)?)?,
            tty,
            start: wifi_client_start(pid)?,
            master: Mutex::new(master),
        };
        Ok((client, pty))
    }

    fn launch_with<T>(
        cleanup: &'static ObserverCleanup,
        launch: impl FnOnce() -> Result<SpawnedObserver<T>>,
    ) -> Result<(Self, T)> {
        let slot = cleanup
            .slots
            .try_acquire()
            .context("Observer PTY child capacity reached")?;
        cleanup
            .ensure_reaper()
            .context("Start observer PTY reaper")?;
        let SpawnedObserver {
            reader,
            child,
            client,
        } = launch()?;
        let pty = Self {
            reader,
            retirement: Some(ObserverRetirement {
                cleanup,
                pending: Some(UnreapedObserver {
                    child,
                    signalled: false,
                    _slot: slot,
                }),
            }),
        };
        Ok((pty, client))
    }
}

impl Read for ObserverPty {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.reader.read(buf)
    }
}

impl Drop for ObserverPty {
    fn drop(&mut self) {
        if let Some(retirement) = self.retirement.take() {
            let _ = thread::Builder::new()
                .name("observer-pty-retirement".into())
                .spawn(move || retirement.run());
        }
    }
}

pub(super) trait ObserverAuthority: Send + Sync + 'static {
    fn inventory(&self, after: Option<Uuid>) -> impl Future<Output = Result<InventoryPage>> + Send;
    fn open(&self, target: ManagedTarget) -> impl Future<Output = Result<OpenObserver>> + Send;
    fn resolve_attachment(
        &self,
        target: ManagedTarget,
        client: &ObserverClient,
    ) -> impl Future<Output = Result<ProvenObserver>> + Send;

    fn publication_attachment(
        &self,
        target: ManagedTarget,
        client: &ObserverClient,
        _publication: WifiPublication<'_>,
    ) -> impl Future<Output = Result<(ProvenObserver, Option<WifiPublicationFence>)>> + Send {
        async move { Ok((self.resolve_attachment(target, client).await?, None)) }
    }

    fn verify_writer_binding(
        &self,
        target: ManagedTarget,
        client: &ObserverClient,
        proof: &ProvenObserver,
        deadline: Instant,
    ) -> impl Future<Output = Result<()>> + Send;

    fn verify_writer_publication(
        &self,
        client: &ObserverClient,
        proof: &ProvenObserver,
    ) -> impl Future<Output = Result<()>> + Send;

    fn revalidate_writer_binding(
        &self,
        client: &ObserverClient,
        proof: &ProvenObserver,
    ) -> Result<()>;

    fn control(&self) -> Option<ControlAuthority<'_>> {
        None
    }

    #[cfg(test)]
    fn record_control_recovery(&self, _admission: PasteAdmission) {}

    fn writer_submission(&self) -> Option<&Arc<Mutex<()>>>;

    fn peer_revocation(&self) -> Option<&tokio::sync::RwLock<()>> {
        None
    }

    fn runtime_listener(&self) -> Option<&Arc<crate::wifi_listener::ListenerControl>> {
        None
    }

    #[cfg(target_os = "macos")]
    fn attachment_listener_generation(&self) -> Option<Uuid> {
        None
    }
}

#[derive(Clone)]
pub(super) struct InstalledObserver {
    engine: Arc<Engine>,
    catalog: CatalogLane,
    listener: Option<Arc<crate::wifi_listener::ListenerControl>>,
    #[cfg(target_os = "macos")]
    attachment_listener_generation: Uuid,
    #[cfg(all(test, target_os = "macos"))]
    fixture: Option<tests::Fixture>,
}

impl InstalledObserver {
    #[cfg(target_os = "macos")]
    pub(super) fn for_listener(engine: Arc<Engine>, catalog: CatalogLane) -> Self {
        Self {
            engine,
            catalog,
            listener: None,
            attachment_listener_generation: Uuid::nil(),
            #[cfg(test)]
            fixture: None,
        }
    }

    fn listener_live(&self) -> bool {
        self.listener
            .as_ref()
            .is_some_and(|listener| listener.runtime_live())
    }

    pub(super) fn with_listener_control(
        mut self,
        listener: Arc<crate::wifi_listener::ListenerControl>,
    ) -> Self {
        self.listener = Some(listener);
        #[cfg(target_os = "macos")]
        {
            self.attachment_listener_generation = Uuid::new_v4();
        }
        self
    }
}

impl ObserverAuthority for InstalledObserver {
    async fn inventory(&self, after: Option<Uuid>) -> Result<InventoryPage> {
        ensure!(self.listener_live(), "Reviewed Wi-Fi listener unavailable");
        self.engine.wifi_inventory(&self.catalog, after).await
    }

    async fn open(&self, target: ManagedTarget) -> Result<OpenObserver> {
        ensure!(self.listener_live(), "Reviewed Wi-Fi listener unavailable");
        #[cfg(all(test, target_os = "macos"))]
        if let Some(fixture) = &self.fixture {
            return fixture.open(target).await;
        }
        self.engine.wifi_open_observer(&self.catalog, target).await
    }

    async fn resolve_attachment(
        &self,
        target: ManagedTarget,
        client: &ObserverClient,
    ) -> Result<ProvenObserver> {
        ensure!(self.listener_live(), "Reviewed Wi-Fi listener unavailable");
        self.engine
            .wifi_observer_target(&self.catalog, target, Some(client))
            .await
    }

    async fn publication_attachment(
        &self,
        target: ManagedTarget,
        client: &ObserverClient,
        publication: WifiPublication<'_>,
    ) -> Result<(ProvenObserver, Option<WifiPublicationFence>)> {
        ensure!(self.listener_live(), "Reviewed Wi-Fi listener unavailable");
        #[cfg(all(test, target_os = "macos"))]
        if let Some(fixture) = &self.fixture {
            return fixture
                .publication_attachment(target, client, publication)
                .await;
        }
        self.engine
            .wifi_observer_publication(&self.catalog, target, client, publication)
            .await
    }

    async fn verify_writer_binding(
        &self,
        target: ManagedTarget,
        client: &ObserverClient,
        proof: &ProvenObserver,
        deadline: Instant,
    ) -> Result<()> {
        let fresh = timeout_at(deadline, self.resolve_attachment(target, client)).await??;
        ensure!(
            proof.matches_attachment(&fresh) && proof.committed == fresh.committed,
            "Observer attachment changed"
        );
        Ok(())
    }

    async fn verify_writer_publication(
        &self,
        client: &ObserverClient,
        proof: &ProvenObserver,
    ) -> Result<()> {
        ensure!(
            self.engine
                .sample_wifi_client(client, &proof.terminal, proof.server, Some(proof.committed))
                .await?,
            "Observer client is no longer attached"
        );
        Ok(())
    }

    fn revalidate_writer_binding(
        &self,
        client: &ObserverClient,
        proof: &ProvenObserver,
    ) -> Result<()> {
        client.verify_writer_identity(proof.committed.size)
    }

    fn control(&self) -> Option<ControlAuthority<'_>> {
        if !self.listener_live() {
            return None;
        }
        Some(ControlAuthority::installed(
            &self.engine,
            &self.catalog,
            self.listener.as_deref()?,
        ))
    }

    fn writer_submission(&self) -> Option<&Arc<Mutex<()>>> {
        self.listener.as_ref().map(|listener| &listener.submission)
    }

    fn peer_revocation(&self) -> Option<&tokio::sync::RwLock<()>> {
        self.listener.as_ref().map(|listener| &listener.revocation)
    }

    fn runtime_listener(&self) -> Option<&Arc<crate::wifi_listener::ListenerControl>> {
        self.listener.as_ref()
    }

    #[cfg(target_os = "macos")]
    fn attachment_listener_generation(&self) -> Option<Uuid> {
        self.listener_live()
            .then_some(self.attachment_listener_generation)
    }
}

#[cfg(target_os = "macos")]
#[derive(Clone, Copy)]
pub(super) struct AttachmentSocket {
    descriptor: i32,
    endpoint: SocketAddr,
    peer_port: u16,
    generation: u64,
}

#[cfg(target_os = "macos")]
fn attachment_socket_generation(descriptor: i32) -> Option<u64> {
    use nix::libc;

    // @contract: Darwin sys/proc_info.h socket_fdinfo layout on 64-bit macOS.
    // @contract: lsof's TCP device identity is tcpsi_tp, with soi_pcb as its fallback.
    #[repr(C)]
    struct SocketFdInfo {
        _before_soi_pcb: [u8; 168],
        soi_pcb: u64,
        _before_soi_kind: [u8; 80],
        soi_kind: i32,
        _before_tcpsi_tp: [u8; 116],
        tcpsi_tp: u64,
        _reserved: [u8; 408],
    }

    const PROC_PIDFDSOCKETINFO: i32 = 3;
    const SOCKINFO_TCP: i32 = 2;
    let mut info = std::mem::MaybeUninit::<SocketFdInfo>::uninit();
    let size = std::mem::size_of::<SocketFdInfo>() as i32;
    let read = unsafe {
        libc::proc_pidfdinfo(
            libc::getpid(),
            descriptor,
            PROC_PIDFDSOCKETINFO,
            info.as_mut_ptr().cast(),
            size,
        )
    };
    if read != size {
        return None;
    }
    let info = unsafe { info.assume_init() };
    if info.soi_kind != SOCKINFO_TCP {
        return None;
    }
    let generation = if info.tcpsi_tp != 0 {
        info.tcpsi_tp
    } else {
        info.soi_pcb
    };
    (generation != 0).then_some(generation)
}

#[cfg(target_os = "macos")]
struct NativeAttachment(serde_json::Value);

#[cfg(target_os = "macos")]
impl NativeAttachment {
    fn published(
        target: ManagedTarget,
        scope: ObserverScope,
        connection: TrialConnectionId,
        listener: Uuid,
        socket: AttachmentSocket,
    ) -> Self {
        let attachment = Self(serde_json::json!({
            "session_id": Uuid::from_bytes(target.session_id).simple().to_string(),
            "runtime_id": Uuid::from_bytes(target.runtime_id).simple().to_string(),
            "view_id": Uuid::from_bytes(scope.view_id).simple().to_string(),
            "attachment_epoch": Uuid::from_bytes(scope.epoch).simple().to_string(),
            "trial_connection_id": Uuid::from_bytes(connection.bytes()).simple().to_string(),
            "native_listener_generation": listener.simple().to_string(),
            "endpoint": socket.endpoint.to_string(),
            "socket_descriptor": socket.descriptor,
            "peer_port": socket.peer_port,
            "socket_generation": format!("{:016x}", socket.generation),
        }));
        attachment.log("attached");
        #[cfg(test)]
        let _ = tests::NATIVE_ATTACHMENTS.try_with(|observed| observed.lock().unwrap().push(scope));
        attachment
    }

    fn log(&self, event: &str) {
        let message = std::ffi::CString::new(format!("Wi-Fi trial native View {event} {}", self.0))
            .expect("native View evidence contains only fixed fields");
        unsafe {
            nix::libc::syslog(nix::libc::LOG_NOTICE, c"%s".as_ptr(), message.as_ptr());
        }
    }
}

#[cfg(target_os = "macos")]
impl Drop for NativeAttachment {
    fn drop(&mut self) {
        self.log("retired");
    }
}

struct GridOutput {
    generation: Uuid,
    committed: CommittedGeometry,
    bytes: Vec<u8>,
}

enum ProducerState {
    Starting(Option<Waker>),
    Live(Option<Waker>),
    Retired,
}

impl ProducerState {
    fn mark_ready(&mut self) {
        if let Self::Starting(waiter) = self {
            let waiter = waiter.take();
            *self = Self::Live(None);
            if let Some(waiter) = waiter {
                waiter.wake();
            }
        }
    }

    fn retire(&mut self) {
        if let Self::Starting(Some(waiter)) | Self::Live(Some(waiter)) =
            std::mem::replace(self, Self::Retired)
        {
            waiter.wake();
        }
    }
}

struct GridSource {
    reader: Box<dyn Read + Send>,
    sender: mpsc::Sender<GridOutput>,
    generation: Uuid,
    committed: CommittedGeometry,
}

pub(crate) struct GridProducer {
    state: ProducerState,
    source: Option<GridSource>,
    overflowed: bool,
}

enum ProducerRead {
    Output,
    Idle,
    Interrupted,
    Retired,
}

impl GridProducer {
    fn new(source: GridSource) -> Self {
        Self {
            state: ProducerState::Starting(None),
            source: Some(source),
            overflowed: false,
        }
    }

    pub(crate) fn lock_live(producer: &Mutex<Self>) -> Result<MutexGuard<'_, Self>> {
        let producer = producer.lock().unwrap();
        ensure!(
            !matches!(producer.state, ProducerState::Retired),
            "Wi-Fi writer attachment changed"
        );
        Ok(producer)
    }

    fn read(&mut self, buffer: &mut [u8]) -> ProducerRead {
        if matches!(self.state, ProducerState::Retired) {
            return ProducerRead::Retired;
        }
        let source = self.source.as_mut().unwrap();
        match source.reader.read(buffer) {
            Ok(0) => {}
            Ok(count) => match source.sender.try_send(GridOutput {
                generation: source.generation,
                committed: source.committed,
                bytes: buffer[..count].to_vec(),
            }) {
                Ok(()) => return ProducerRead::Output,
                Err(mpsc::error::TrySendError::Full(_)) => self.overflowed = true,
                Err(mpsc::error::TrySendError::Closed(_)) => {}
            },
            Err(error) if error.kind() == ErrorKind::WouldBlock => {
                self.state.mark_ready();
                return ProducerRead::Idle;
            }
            Err(error) if error.kind() == ErrorKind::Interrupted => {
                return ProducerRead::Interrupted;
            }
            Err(_) => {}
        }
        self.state.retire();
        ProducerRead::Retired
    }

    fn poll_initial_liveness(&mut self, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        let mut buffer = [0; MAX_OUTPUT_BYTES];
        loop {
            match self.read(&mut buffer) {
                ProducerRead::Output => {}
                ProducerRead::Idle => return Poll::Ready(Ok(())),
                ProducerRead::Interrupted => {
                    cx.waker().wake_by_ref();
                    return Poll::Pending;
                }
                ProducerRead::Retired => {
                    return Poll::Ready(Err(io::Error::other(CancelFrameBeforeWrite)));
                }
            }
        }
    }
}

struct GridStream {
    generation: Uuid,
    submission: Option<Arc<Mutex<()>>>,
    producer: Arc<Mutex<GridProducer>>,
    output: mpsc::Receiver<GridOutput>,
    task: JoinHandle<()>,
    #[cfg(test)]
    before_writer_lock: Mutex<Option<Box<dyn FnOnce() + Send>>>,
}

struct View {
    target: ManagedTarget,
    proof: ProvenObserver,
    client: ObserverClient,
    scope: ObserverScope,
    sequence: u64,
    grid_due: Instant,
    grid: GridStream,
    grant: Option<Grant>,
    attachment_lost: AtomicBool,
    #[cfg(target_os = "macos")]
    _native_attachment: Option<NativeAttachment>,
}

impl View {
    fn start(
        target: ManagedTarget,
        OpenObserver {
            proof,
            reader,
            client,
        }: OpenObserver,
        retired: watch::Receiver<()>,
        submission: Option<Arc<Mutex<()>>>,
    ) -> Self {
        let scope = ObserverScope {
            view_id: *Uuid::new_v4().as_bytes(),
            epoch: *Uuid::new_v4().as_bytes(),
        };
        let grid = GridStream::start(proof.committed, reader, retired, submission);
        Self {
            target,
            proof,
            client,
            scope,
            sequence: 0,
            grid_due: Instant::now() + GRID_POLL,
            grid,
            grant: None,
            attachment_lost: AtomicBool::new(false),
            #[cfg(target_os = "macos")]
            _native_attachment: None,
        }
    }

    async fn reconcile_attachment(
        &self,
        authority: &impl ObserverAuthority,
    ) -> Option<ProvenObserver> {
        authority
            .resolve_attachment(self.target, &self.client)
            .await
            .ok()
            .filter(|fresh| self.proof.matches_attachment(fresh))
    }

    fn next_sequence(&mut self) -> Result<u64, WireError> {
        self.sequence = self.sequence.checked_add(1).ok_or(WireError::Closed)?;
        Ok(self.sequence)
    }
}

impl GridStream {
    fn start(
        committed: CommittedGeometry,
        reader: Box<dyn Read + Send>,
        retired: watch::Receiver<()>,
        submission: Option<Arc<Mutex<()>>>,
    ) -> Self {
        let (sender, output) = mpsc::channel(MAX_VIEW_OUTPUT_CHUNKS);
        let generation = Uuid::new_v4();
        let producer = Arc::new(Mutex::new(GridProducer::new(GridSource {
            reader,
            sender,
            generation,
            committed,
        })));
        let task_producer = producer.clone();
        let fence = submission.clone();
        let task = tokio::spawn(async move {
            let mut buffer = [0; MAX_OUTPUT_BYTES];
            while retired.has_changed().is_ok() {
                let read = task_producer.lock().unwrap().read(&mut buffer);
                match read {
                    ProducerRead::Output => {}
                    ProducerRead::Idle => tokio::time::sleep(PTY_POLL).await,
                    ProducerRead::Interrupted => tokio::task::yield_now().await,
                    ProducerRead::Retired => break,
                }
            }
            let reader = {
                let _submission = fence.as_ref().map(|lock| lock.lock().unwrap());
                let mut producer = task_producer.lock().unwrap();
                producer.state.retire();
                let GridSource { reader, sender, .. } = producer.source.take().unwrap();
                drop(sender);
                reader
            };
            drop(reader);
        });
        Self {
            generation,
            submission,
            producer,
            output,
            task,
            #[cfg(test)]
            before_writer_lock: Mutex::new(None),
        }
    }

    fn producer_live(&self) -> bool {
        !matches!(self.producer.lock().unwrap().state, ProducerState::Retired)
    }

    fn retire_for_replacement(&self) -> bool {
        let Ok(mut producer) = GridProducer::lock_live(&self.producer) else {
            return false;
        };
        producer.state.retire();
        true
    }

    async fn wait_ready(&self) -> Result<()> {
        poll_fn(|cx| match &mut self.producer.lock().unwrap().state {
            ProducerState::Starting(waiter) => {
                *waiter = Some(cx.waker().clone());
                Poll::Pending
            }
            ProducerState::Live(_) => Poll::Ready(Ok(())),
            ProducerState::Retired => Poll::Ready(Err(anyhow::anyhow!("Observer PTY retired"))),
        })
        .await
    }
}

impl Drop for GridStream {
    fn drop(&mut self) {
        self.producer.lock().unwrap().state.retire();
        self.task.abort();
    }
}

struct Connection {
    peer: ControlPeer,
    retired: watch::Receiver<()>,
    read_fence: Option<ReadFence>,
    continuation: Option<(InventoryCursor, Uuid)>,
    view: Option<View>,
}

struct ObserverReply {
    message: ObserverMessage,
    fences: Vec<WifiReplyFence>,
    producer: Option<Arc<Mutex<GridProducer>>>,
}

impl ObserverReply {
    fn fenced(
        message: ObserverMessage,
        fences: impl IntoIterator<Item = WifiPublicationFence>,
    ) -> Self {
        let mut fences: Vec<_> = fences
            .into_iter()
            .map(WifiPublicationFence::into_reply_fence)
            .collect();
        // @invariant: Acquire inventory retirement locks in Runtime ID order.
        fences.sort_unstable_by_key(|fence| fence.runtime_id);
        Self {
            message,
            fences,
            producer: None,
        }
    }

    fn with_producer(mut self, grid: &GridStream) -> Self {
        self.producer = Some(grid.producer.clone());
        self
    }
}

impl From<ObserverMessage> for ObserverReply {
    fn from(message: ObserverMessage) -> Self {
        Self {
            message,
            fences: Vec::new(),
            producer: None,
        }
    }
}

fn continuation() -> InventoryCursor {
    let mut token = [0; 32];
    token[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    token[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    token
}

impl Connection {
    #[cfg(test)]
    async fn dispatch(
        &mut self,
        authority: &impl ObserverAuthority,
        message: ObserverMessage,
        deadline: Instant,
    ) -> Result<ObserverMessage, WireError> {
        Ok(self
            .dispatch_reply(authority, message, deadline)
            .await?
            .message)
    }

    async fn dispatch_reply(
        &mut self,
        authority: &impl ObserverAuthority,
        message: ObserverMessage,
        deadline: Instant,
    ) -> Result<ObserverReply, WireError> {
        if let Some(view) = &mut self.view
            && view
                .grant
                .as_ref()
                .is_some_and(|grant| grant.deadline().is_none())
        {
            view.grant = None;
        }
        let reply = match message {
            ObserverMessage::ListManagedSessions { cursor } => {
                let after = match (cursor, self.continuation) {
                    (None, _) => None,
                    (Some(token), Some((expected, after))) if token == expected => Some(after),
                    _ => return Ok(status(None, ObserverStatus::InvalidCursor).into()),
                };
                if after.is_none() {
                    self.continuation = None;
                }
                let Ok(InventoryPage {
                    rows,
                    after,
                    fences,
                }) = authority.inventory(after).await
                else {
                    return Ok(status(None, ObserverStatus::Unavailable).into());
                };
                if rows.len() > MAX_INVENTORY_ROWS {
                    return Err(WireError::Length);
                }
                self.continuation = after.map(|after| (continuation(), after));
                return Ok(ObserverReply::fenced(
                    ObserverMessage::SessionInventory {
                        rows,
                        next_cursor: self.continuation.map(|(token, _)| token),
                    },
                    fences,
                ));
            }
            ObserverMessage::AttachObserver { target } => {
                if self.view.is_some() {
                    return Ok(status(None, ObserverStatus::Busy).into());
                }
                match attach_fenced(authority, target, self.retired.clone()).await {
                    Ok((view, fence)) => {
                        let scope = view.scope;
                        let TerminalSize { cols, rows } = view.proof.committed.size;
                        let reply = ObserverReply::fenced(
                            ObserverMessage::ViewAttached {
                                target,
                                scope,
                                cols,
                                rows,
                            },
                            fence,
                        )
                        .with_producer(&view.grid);
                        self.view = Some(view);
                        return Ok(reply);
                    }
                    Err(_) => status(None, ObserverStatus::Unavailable),
                }
            }
            ObserverMessage::DetachView { scope } => {
                if self.view.as_ref().is_some_and(|view| view.scope == scope) {
                    self.view = None;
                    status(Some(scope), ObserverStatus::Detached)
                } else {
                    status(Some(scope), ObserverStatus::StaleView)
                }
            }
            ObserverMessage::RequestControl { target, scope } => {
                self.request_control(authority, target, scope, deadline)
                    .await
            }
            ObserverMessage::RenewControl { grant } => {
                self.renew_control(authority, grant, deadline).await
            }
            ObserverMessage::ReleaseControl { grant } => self.release_control(grant),
            ObserverMessage::TerminalInput {
                grant,
                sequence,
                action,
            } => {
                self.terminal_input(authority, grant, sequence, action, deadline)
                    .await
            }
            _ => return Err(WireError::Message),
        };
        if let ObserverMessage::ControlGranted { grant } = &reply {
            let view = self
                .view
                .as_ref()
                .filter(|view| view.target == grant.target && view.scope == grant.scope)
                .ok_or(WireError::Closed)?;
            return Ok(ObserverReply::from(reply).with_producer(&view.grid));
        }
        Ok(reply.into())
    }

    async fn output(
        &mut self,
        authority: &impl ObserverAuthority,
        output: Option<GridOutput>,
    ) -> Result<(Option<ObserverReply>, Option<ObserverReply>), WireError> {
        if output.is_none() {
            return Ok((Some(self.retire_view()?.into()), None));
        }
        self.geometry_output(authority, output).await
    }

    fn retire_view(&mut self) -> Result<ObserverMessage, WireError> {
        self.retire_view_with_status(true)
    }

    fn retire_view_with_status(&mut self, published: bool) -> Result<ObserverMessage, WireError> {
        let submission = self
            .view
            .as_ref()
            .and_then(|view| view.grid.submission.clone());
        let _submission = submission.as_ref().map(|lock| lock.lock().unwrap());
        let view = self.view.take().ok_or(WireError::Closed)?;
        let retired = {
            let mut producer = view.grid.producer.lock().unwrap();
            producer.state.retire();
            if producer.overflowed {
                ObserverStatus::Overflow
            } else {
                ObserverStatus::Unavailable
            }
        };
        Ok(status(published.then_some(view.scope), retired))
    }

    fn retire_lost_attachment(&mut self) -> Result<Option<ObserverMessage>, WireError> {
        self.view
            .as_ref()
            .is_some_and(|view| view.attachment_lost.load(Ordering::Acquire))
            .then(|| self.retire_view())
            .transpose()
    }

    async fn reconcile_geometry(
        &mut self,
        authority: &impl ObserverAuthority,
    ) -> Result<Option<ObserverReply>, WireError> {
        Ok(self.geometry_output(authority, None).await?.0)
    }

    async fn geometry_output(
        &mut self,
        authority: &impl ObserverAuthority,
        output: Option<GridOutput>,
    ) -> Result<(Option<ObserverReply>, Option<ObserverReply>), WireError> {
        let view = self.view.as_mut().ok_or(WireError::Closed)?;
        let deadline = Instant::now() + HISTORY_PAGE_BUDGET;
        if view.grid.producer_live()
            && let Ok(Ok((fresh, fence))) = timeout_at(
                deadline,
                authority.publication_attachment(
                    view.target,
                    &view.client,
                    WifiPublication::Output,
                ),
            )
            .await
            && view.proof.matches_attachment(&fresh)
            && view.grid.producer_live()
            && view.client.verify_pty(view.proof.committed.size).is_ok()
        {
            view.grid_due = Instant::now() + GRID_POLL;
            if view.proof.committed == fresh.committed {
                let bytes = output
                    .filter(|output| {
                        output.generation == view.grid.generation
                            && output.committed == fresh.committed
                    })
                    .map(|output| {
                        Ok::<_, WireError>(
                            ObserverReply::fenced(
                                ObserverMessage::TerminalOutput {
                                    scope: view.scope,
                                    sequence: view.next_sequence()?,
                                    bytes: output.bytes,
                                },
                                fence,
                            )
                            .with_producer(&view.grid),
                        )
                    })
                    .transpose()?;
                return Ok((None, bytes));
            }
            let redraw = fence
                .as_ref()
                .map_or(WifiPublication::Output, WifiPublication::Redraw);
            if fresh.committed.revision > view.proof.committed.revision
                && let Ok(Ok((open, redraw_fence))) =
                    timeout_at(deadline, open_verified(authority, view.target, redraw)).await
                && view.proof.same_target(&open.proof)
                && (open.proof.committed == fresh.committed
                    || open.proof.committed.revision > fresh.committed.revision)
            {
                let submission = view.grid.submission.clone();
                let _submission = submission.as_ref().map(|lock| lock.lock().unwrap());
                if view.grid.retire_for_replacement() {
                    let TerminalSize { cols, rows } = open.proof.committed.size;
                    view.grid = GridStream::start(
                        open.proof.committed,
                        open.reader,
                        self.retired.clone(),
                        submission.clone(),
                    );
                    view.client = open.client;
                    view.proof = open.proof;
                    return Ok((
                        Some(
                            ObserverReply::fenced(
                                ObserverMessage::ViewGeometry {
                                    scope: view.scope,
                                    sequence: view.next_sequence()?,
                                    cols,
                                    rows,
                                },
                                redraw_fence,
                            )
                            .with_producer(&view.grid),
                        ),
                        None,
                    ));
                }
            }
        }
        Ok((Some(self.retire_view()?.into()), None))
    }
}

async fn attach_fenced(
    authority: &impl ObserverAuthority,
    target: ManagedTarget,
    retired: watch::Receiver<()>,
) -> Result<(View, Option<WifiPublicationFence>)> {
    let (open, fence) = open_verified(authority, target, WifiPublication::Attach).await?;
    let view = View::start(
        target,
        open,
        retired,
        authority.writer_submission().cloned(),
    );
    view.grid.wait_ready().await?;
    Ok((view, fence))
}

#[cfg(test)]
async fn attach(
    authority: &impl ObserverAuthority,
    target: ManagedTarget,
    retired: watch::Receiver<()>,
) -> Result<View> {
    Ok(attach_fenced(authority, target, retired).await?.0)
}

async fn open_verified(
    authority: &impl ObserverAuthority,
    target: ManagedTarget,
    publication: WifiPublication<'_>,
) -> Result<(OpenObserver, Option<WifiPublicationFence>)> {
    let mut open = authority.open(target).await?;
    let (fresh, fence) = authority
        .publication_attachment(target, &open.client, publication)
        .await?;
    ensure!(
        open.proof.terminal.runtime_id.as_bytes() == &target.runtime_id
            && open.proof.matches_attachment(&fresh)
            && open.proof.committed == fresh.committed,
        "Observer Runtime or committed grid changed"
    );
    open.client.verify_pty(fresh.committed.size)?;
    open.proof = fresh;
    Ok((open, fence))
}

fn status(scope: Option<ObserverScope>, status: ObserverStatus) -> ObserverMessage {
    ObserverMessage::Status { scope, status }
}

pub(super) struct PeerTransport<S>(Arc<Mutex<TransportRead<S>>>);

tokio::task_local! {
    static REPLY_WRITE: ReplyWrite;
}

struct ReplyWrite {
    fences: Vec<WifiReplyFence>,
    runtime: Option<Cell<RuntimeWrite>>,
    listener: Option<Arc<crate::wifi_listener::ListenerControl>>,
    producer: Option<Arc<Mutex<GridProducer>>>,
    initial: Option<InitialReplyWrite>,
    #[cfg(test)]
    kind: std::mem::Discriminant<ObserverMessage>,
}

#[derive(Clone, Copy)]
enum RuntimeWrite {
    NeedsAuthority,
    Verifying,
    WaitingForSubmission,
    Authorized(Option<RuntimeWriteProof>),
    Flushing,
}

struct InitialReplyWrite {
    remaining: Cell<Option<usize>>,
    #[cfg(target_os = "macos")]
    native: Option<NativeAttachWrite>,
}

#[cfg(target_os = "macos")]
struct NativeAttachWrite {
    target: ManagedTarget,
    scope: ObserverScope,
    connection: TrialConnectionId,
    listener: Uuid,
    witness: Cell<Option<NativeAttachment>>,
}

impl InitialReplyWrite {
    fn accept(&self, bytes: &[u8], count: usize) -> bool {
        // @contract: Channel writes the two-byte frame length before the ciphertext.
        let remaining = self
            .remaining
            .get()
            .unwrap_or_else(|| 2 + usize::from(u16::from_be_bytes([bytes[0], bytes[1]])))
            - count;
        self.remaining.set(Some(remaining));
        remaining == 0
    }
}

pub(super) trait PeerStream: AsyncRead + AsyncWrite + Unpin + Send + 'static {
    fn probe_read(&mut self, cx: &mut TaskContext<'_>) -> Poll<io::Result<Option<u8>>>;

    #[cfg(test)]
    fn report_pending_write(&self) {}

    #[cfg(test)]
    fn report_submission_wait(&self) {}

    #[cfg(test)]
    fn report_initial_admission(&self) {}

    #[cfg(target_os = "macos")]
    fn attachment_socket(&self) -> Option<AttachmentSocket> {
        None
    }
}

#[cfg(target_os = "macos")]
impl PeerStream for tokio::net::TcpStream {
    fn probe_read(&mut self, _: &mut TaskContext<'_>) -> Poll<io::Result<Option<u8>>> {
        let mut byte = [0];
        match nix::unistd::read(&*self, &mut byte) {
            Ok(count) => Poll::Ready(Ok((count != 0).then_some(byte[0]))),
            Err(nix::errno::Errno::EAGAIN) => Poll::Pending,
            Err(error) => Poll::Ready(Err(error.into())),
        }
    }

    fn attachment_socket(&self) -> Option<AttachmentSocket> {
        let descriptor = self.as_raw_fd();
        Some(AttachmentSocket {
            descriptor,
            endpoint: self.local_addr().ok()?,
            peer_port: self.peer_addr().ok()?.port(),
            generation: attachment_socket_generation(descriptor)?,
        })
    }
}

#[cfg(test)]
impl PeerStream for tokio::io::DuplexStream {
    fn probe_read(&mut self, cx: &mut TaskContext<'_>) -> Poll<io::Result<Option<u8>>> {
        let mut byte = [0];
        let mut buf = ReadBuf::new(&mut byte);
        let read = std::pin::pin!(tokio::task::coop::unconstrained(std::future::poll_fn(
            |cx| Poll::Ready(Pin::new(&mut *self).poll_read(cx, &mut buf))
        )));
        match std::future::Future::poll(read, cx) {
            Poll::Ready(result) => result.map_ok(|()| buf.filled().first().copied()),
            Poll::Pending => unreachable!("single transport poll"),
        }
    }
}

struct TransportRead<S> {
    stream: S,
    reader: Option<Waker>,
    peeked: Option<io::Result<Option<u8>>>,
    closed: bool,
}

impl<S> PeerTransport<S> {
    pub(super) fn new(stream: S) -> Self {
        Self(Arc::new(Mutex::new(TransportRead {
            stream,
            reader: None,
            peeked: None,
            closed: false,
        })))
    }

    pub(super) fn admission_probe(&self) -> impl Fn() -> ReadState + Send + Sync + 'static + use<S>
    where
        S: PeerStream,
    {
        let transport = Arc::downgrade(&self.0);
        move || {
            transport.upgrade().map_or(ReadState::Closed, |transport| {
                transport.lock().unwrap().probe()
            })
        }
    }
}

impl<S: PeerStream> TransportRead<S> {
    fn probe(&mut self) -> ReadState {
        if self.closed {
            return ReadState::Closed;
        }
        if self.peeked.is_none() {
            let Some(reader) = &self.reader else {
                return ReadState::Closed;
            };
            let mut cx = TaskContext::from_waker(reader);
            match self.stream.probe_read(&mut cx) {
                Poll::Pending => return ReadState::Idle,
                Poll::Ready(result) => {
                    self.peeked = Some(result);
                    reader.wake_by_ref();
                }
            }
        }
        match self.peeked.as_ref() {
            Some(Ok(Some(_))) => ReadState::Data,
            _ => {
                self.closed = true;
                ReadState::Closed
            }
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for PeerTransport<S> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let mut transport = self.0.lock().unwrap();
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        transport.reader = Some(cx.waker().clone());
        if let Some(peeked) = transport.peeked.take() {
            return Poll::Ready(peeked.map(|byte| {
                if let Some(byte) = byte {
                    buf.put_slice(&[byte]);
                }
            }));
        }
        let filled = buf.filled().len();
        let result = Pin::new(&mut transport.stream).poll_read(cx, buf);
        transport.closed |= match result {
            Poll::Ready(Ok(())) => buf.filled().len() == filled,
            Poll::Ready(Err(_)) => true,
            Poll::Pending => false,
        };
        result
    }
}

impl<S: PeerStream> AsyncWrite for PeerTransport<S> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut TaskContext<'_>,
        bytes: &[u8],
    ) -> Poll<io::Result<usize>> {
        match REPLY_WRITE.try_with(|reply| {
            let verified = if let Some(runtime) = &reply.runtime {
                match runtime.replace(RuntimeWrite::NeedsAuthority) {
                    RuntimeWrite::Authorized(verified) => verified,
                    RuntimeWrite::Verifying => return Poll::Pending,
                    RuntimeWrite::WaitingForSubmission => {
                        #[cfg(test)]
                        self.0.lock().unwrap().stream.report_submission_wait();
                        return Poll::Pending;
                    }
                    _ => {
                        cx.waker().wake_by_ref();
                        return Poll::Pending;
                    }
                }
            } else {
                None
            };
            let mut transport = self.0.lock().unwrap();
            let Some(_runtime) = reply
                .fences
                .iter()
                .map(WifiReplyFence::admit)
                .collect::<Option<Vec<_>>>()
            else {
                return Poll::Ready(Err(io::Error::from(ErrorKind::BrokenPipe)));
            };
            if reply.runtime.is_some() && matches!(transport.probe(), ReadState::Closed) {
                return Poll::Ready(Err(io::Error::from(ErrorKind::BrokenPipe)));
            }
            let mut producer = reply
                .producer
                .as_ref()
                .map(|producer| producer.lock().unwrap());
            if producer
                .as_ref()
                .is_some_and(|producer| matches!(producer.state, ProducerState::Retired))
            {
                return Poll::Ready(Err(io::Error::other(CancelFrameBeforeWrite)));
            }
            check_frame_write_deadline()?;
            let mut admission = match &reply.listener {
                Some(listener) => Some(
                    listener
                        .listening
                        .runtime_write_admission(verified.ok_or(ErrorKind::BrokenPipe)?)
                        .ok_or(ErrorKind::BrokenPipe)?,
                ),
                None => None,
            };
            check_frame_write_deadline()?;
            if reply.initial.is_some() {
                #[cfg(test)]
                transport.stream.report_initial_admission();
                let producer = producer.as_mut().ok_or(ErrorKind::BrokenPipe)?;
                std::task::ready!(producer.poll_initial_liveness(cx))?;
                check_frame_write_deadline()?;
            }
            if admission
                .as_mut()
                .is_some_and(|admission| !admission.current())
            {
                return Poll::Ready(Err(ErrorKind::BrokenPipe.into()));
            }
            let result = Pin::new(&mut transport.stream).poll_write(cx, bytes);
            if let Some(ProducerState::Starting(writer) | ProducerState::Live(writer)) =
                producer.as_mut().map(|producer| &mut producer.state)
            {
                *writer = result.is_pending().then(|| cx.waker().clone());
            }
            #[cfg(test)]
            if result.is_pending() {
                transport.stream.report_pending_write();
            }
            if let (Some(initial), Poll::Ready(Ok(count))) = (&reply.initial, &result)
                && initial.accept(bytes, *count)
            {
                #[cfg(target_os = "macos")]
                let native = initial
                    .native
                    .as_ref()
                    .and_then(|native| Some((native, transport.stream.attachment_socket()?)));
                if admission
                    .as_mut()
                    .is_some_and(|admission| !admission.current())
                {
                    return Poll::Ready(Err(ErrorKind::BrokenPipe.into()));
                }
                #[cfg(target_os = "macos")]
                if let Some((native, socket)) = native {
                    native.witness.set(Some(NativeAttachment::published(
                        native.target,
                        native.scope,
                        native.connection,
                        native.listener,
                        socket,
                    )));
                }
            }
            result
        }) {
            Ok(result) => result,
            Err(_) => {
                let mut transport = self.0.lock().unwrap();
                check_frame_write_deadline()?;
                Pin::new(&mut transport.stream).poll_write(cx, bytes)
            }
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        if REPLY_WRITE
            .try_with(|reply| {
                reply.runtime.as_ref().is_some_and(|runtime| {
                    !matches!(
                        runtime.replace(RuntimeWrite::Flushing),
                        RuntimeWrite::Flushing
                    )
                })
            })
            .unwrap_or(false)
        {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let mut transport = self.0.lock().unwrap();
        check_frame_write_deadline()?;
        Pin::new(&mut transport.stream).poll_flush(cx)
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.0.lock().unwrap().stream).poll_shutdown(cx)
    }
}

struct ReadFence {
    requests: mpsc::Sender<oneshot::Sender<()>>,
    probe: Box<dyn Fn() -> ReadState + Send + Sync>,
}

struct ObserverLifetime<'a> {
    lifetime: Option<PeerLifetime<'static>>,
    listener: &'a ListenerControl,
}

impl<'a> ObserverLifetime<'a> {
    fn new(listener: &'a ListenerControl) -> (Self, watch::Receiver<()>) {
        let (lifetime, retired) = PeerLifetime::new(None);
        (
            Self {
                lifetime: Some(lifetime),
                listener,
            },
            retired,
        )
    }
}

impl Drop for ObserverLifetime<'_> {
    fn drop(&mut self) {
        self.listener
            .listening
            .retire_peer(|| drop(self.lifetime.take()));
    }
}

pub(super) enum ReadState {
    Idle,
    Data,
    Closed,
}

pub(super) async fn serve<S: PeerStream>(
    mut channel: Channel<PeerTransport<S>>,
    #[cfg_attr(not(target_os = "macos"), allow(unused_variables))]
    trial_connection: TrialConnectionId,
    probe: impl Fn() -> ReadState + Send + Sync + 'static,
    authority: Option<impl ObserverAuthority>,
    listener: &ListenerControl,
    trusted: impl Fn() -> bool + Send,
) -> Result<(), WireError> {
    let authority = authority.map(Arc::new);
    let (_lifetime, retired) = ObserverLifetime::new(listener);
    let (requests, mut fence_requests) = mpsc::channel(1);
    let mut connection = Connection {
        peer: ControlPeer {
            key: *channel.peer_static(),
            epoch: channel.control_epoch(),
        },
        retired,
        read_fence: Some(ReadFence {
            requests,
            probe: Box::new(probe),
        }),
        continuation: None,
        view: None,
    };
    let mut queued = None;
    loop {
        let event = if let Some(message) = queued.take() {
            ObserverEvent::Message(message)
        } else {
            channel
                .next_observer_event(async {
                    match &mut connection.view {
                        Some(view) => {
                            let grant = view.grant.as_ref();
                            tokio::select! {
                                biased;
                                _ = async {
                                    match grant {
                                        Some(grant) => {
                                            if let Some(deadline) = grant.deadline() {
                                                tokio::time::sleep_until(deadline).await;
                                            }
                                        }
                                        None => pending().await,
                                    }
                                } => ViewEvent::ControlExpired,
                                bytes = view.grid.output.recv() => ViewEvent::Output(bytes),
                                _ = sleep_until(view.grid_due) => ViewEvent::CheckGeometry,
                            }
                        }
                        None => pending().await,
                    }
                })
                .await?
        };
        if !trusted() {
            return Err(WireError::Closed);
        }
        let authority = match listener.admission() {
            RuntimeAdmission::ReviewHold => {
                // @contract: A held peer has no View and can only receive this metadata-free response.
                if !matches!(event, ObserverEvent::Message(_)) || connection.view.is_some() {
                    return Err(WireError::Closed);
                }
                channel
                    .send_observer(ObserverMessage::RuntimeReviewHold)
                    .await?;
                continue;
            }
            RuntimeAdmission::Approved => authority.as_ref(),
            RuntimeAdmission::Closed => None,
        }
        .ok_or(WireError::Closed)?;
        let (mut preceding, mut reply) = match event {
            ObserverEvent::Message(message) => {
                let deadline = channel.observer_deadline();
                if matches!(
                    message,
                    ObserverMessage::RequestControl { .. }
                        | ObserverMessage::RenewControl { .. }
                        | ObserverMessage::TerminalInput { .. }
                ) {
                    let authority = Arc::clone(authority);
                    let mut writer = tokio::spawn(async move {
                        let reply = connection
                            .dispatch_reply(authority.as_ref(), message, deadline)
                            .await;
                        let retired = connection.retire_lost_attachment();
                        (connection, retired, reply)
                    });
                    let mut fence = None;
                    loop {
                        let ready = async {
                            if fence.is_some() {
                                tokio::task::consume_budget().await;
                                return WriterEvent::Fenced;
                            }
                            tokio::select! {
                                Some(request) = fence_requests.recv() => WriterEvent::Fence(request),
                                settled = &mut writer => WriterEvent::Settled(settled),
                            }
                        };
                        match channel.next_observer_event(ready).await? {
                            ObserverEvent::Ready(WriterEvent::Fence(request)) => {
                                fence = Some(request);
                            }
                            ObserverEvent::Ready(WriterEvent::Fenced) => {
                                let _ = fence.take().expect("pending read fence").send(());
                            }
                            ObserverEvent::Ready(WriterEvent::Settled(settled)) => {
                                let (current, retired, reply) =
                                    settled.map_err(|_| WireError::Closed)?;
                                connection = current;
                                break (retired?.map(ObserverReply::from), Some(reply?));
                            }
                            ObserverEvent::Message(message) if queued.is_none() => {
                                queued = Some(message);
                            }
                            ObserverEvent::Message(_) => return Err(WireError::Message),
                        }
                    }
                } else {
                    let reply = timeout_at(
                        deadline,
                        connection.dispatch_reply(authority.as_ref(), message, deadline),
                    )
                    .await
                    .map_err(|_| WireError::Timeout)??;
                    (None, Some(reply))
                }
            }
            ObserverEvent::Ready(ViewEvent::Output(bytes)) => {
                connection.output(authority.as_ref(), bytes).await?
            }
            ObserverEvent::Ready(ViewEvent::CheckGeometry) => (
                connection.reconcile_geometry(authority.as_ref()).await?,
                None,
            ),
            ObserverEvent::Ready(ViewEvent::ControlExpired) => {
                if let Some(view) = &mut connection.view {
                    view.grant = None;
                }
                continue;
            }
        };
        let mut retirement = None;
        loop {
            let replacing = retirement.is_some();
            let Some(ObserverReply {
                message,
                fences,
                producer,
            }) = retirement
                .take()
                .map(ObserverReply::from)
                .or_else(|| preceding.take())
                .or_else(|| reply.take())
            else {
                break;
            };
            if !trusted() || listener.admission() != RuntimeAdmission::Approved {
                return Err(WireError::Closed);
            }
            let (view_scope, cancelled_grant) = match &message {
                ObserverMessage::ViewAttached { scope, .. }
                | ObserverMessage::TerminalOutput { scope, .. }
                | ObserverMessage::ViewGeometry { scope, .. } => (Some(*scope), None),
                ObserverMessage::ControlGranted { grant } => (Some(grant.scope), Some(*grant)),
                _ => (None, None),
            };
            let initial = matches!(&message, ObserverMessage::ViewAttached { .. }).then(|| {
                InitialReplyWrite {
                    remaining: Cell::new(None),
                    #[cfg(target_os = "macos")]
                    native: match &message {
                        ObserverMessage::ViewAttached { target, scope, .. } => authority
                            .attachment_listener_generation()
                            .map(|listener| NativeAttachWrite {
                                target: *target,
                                scope: *scope,
                                connection: trial_connection,
                                listener,
                                witness: Cell::new(None),
                            }),
                        _ => None,
                    },
                }
            });
            let runtime = (replacing
                || matches!(
                    &message,
                    ObserverMessage::SessionInventory { .. }
                        | ObserverMessage::ViewAttached { .. }
                        | ObserverMessage::TerminalOutput { .. }
                        | ObserverMessage::ViewGeometry { .. }
                        | ObserverMessage::ControlGranted { .. }
                ))
            .then(|| Cell::new(RuntimeWrite::NeedsAuthority));
            let runtime_listener = authority.runtime_listener();
            if runtime.is_none()
                && let Some(runtime_listener) = runtime_listener
                && (runtime_listener
                    .listening
                    .verify_runtime_write(true)
                    .await
                    .is_none()
                    || !trusted()
                    || listener.admission() != RuntimeAdmission::Approved)
            {
                return Err(WireError::Closed);
            }
            let write = ReplyWrite {
                fences,
                listener: runtime.as_ref().and(runtime_listener).cloned(),
                runtime,
                producer,
                initial,
                #[cfg(test)]
                kind: std::mem::discriminant(&message),
            };
            retirement = REPLY_WRITE
                .scope(write, async {
                    let mut send = std::pin::pin!(channel.send_observer_cancellable(message));
                    let mut submission_retry = std::pin::pin!(sleep_until(Instant::now()));
                    let mut verification = None;
                    let outcome = poll_fn(|cx| {
                        let needs_authority = REPLY_WRITE.with(|reply| {
                            reply.runtime.as_ref().is_some_and(|runtime| {
                                !matches!(runtime.get(), RuntimeWrite::Flushing)
                            })
                        });
                        if !needs_authority {
                            return send.as_mut().poll(cx);
                        }
                        let verified = if let Some(runtime_listener) = runtime_listener {
                            let verify = verification.get_or_insert_with(|| {
                                Box::pin(runtime_listener.listening.verify_runtime_write(true))
                            });
                            match verify.as_mut().poll(cx) {
                                Poll::Ready(Some(verified)) => {
                                    verification = None;
                                    Some(verified)
                                }
                                Poll::Ready(None) => return Poll::Ready(Err(WireError::Closed)),
                                Poll::Pending => {
                                    REPLY_WRITE.with(|reply| {
                                        if let Some(runtime) = &reply.runtime {
                                            runtime.set(RuntimeWrite::Verifying);
                                        }
                                    });
                                    return send.as_mut().poll(cx);
                                }
                            }
                        } else {
                            None
                        };
                        let Ok(_revocation) = authority
                            .peer_revocation()
                            .map(tokio::sync::RwLock::try_read)
                            .transpose()
                        else {
                            return Poll::Ready(Err(WireError::Closed));
                        };
                        let _submission = match authority
                            .writer_submission()
                            .map(|lock| lock.try_lock())
                            .transpose()
                        {
                            Ok(submission) => submission,
                            Err(TryLockError::WouldBlock) => {
                                REPLY_WRITE.with(|reply| {
                                    if let Some(runtime) = &reply.runtime {
                                        runtime.set(RuntimeWrite::WaitingForSubmission);
                                    }
                                });
                                submission_retry
                                    .as_mut()
                                    .reset(Instant::now() + SUBMISSION_RETRY);
                                if submission_retry.as_mut().poll(cx).is_ready() {
                                    cx.waker().wake_by_ref();
                                }
                                return send.as_mut().poll(cx);
                            }
                            Err(TryLockError::Poisoned(_)) => {
                                return Poll::Ready(Err(WireError::Io));
                            }
                        };
                        if !trusted() || listener.admission() != RuntimeAdmission::Approved {
                            return Poll::Ready(Err(WireError::Closed));
                        }
                        #[cfg(target_os = "macos")]
                        if REPLY_WRITE.with(|reply| {
                            reply
                                .initial
                                .as_ref()
                                .and_then(|initial| initial.native.as_ref())
                                .is_some_and(|native| {
                                    authority.attachment_listener_generation()
                                        != Some(native.listener)
                                })
                        }) {
                            return Poll::Ready(Err(WireError::Closed));
                        }
                        REPLY_WRITE.with(|reply| {
                            if let Some(runtime) = &reply.runtime {
                                runtime.set(RuntimeWrite::Authorized(verified));
                            }
                        });
                        send.as_mut().poll(cx)
                    })
                    .await?;
                    if outcome == FrameWriteOutcome::Cancelled {
                        let view = connection.view.as_ref().ok_or(WireError::Closed)?;
                        let published = REPLY_WRITE.with(|reply| {
                            (view_scope == Some(view.scope)
                                && reply.producer.as_ref().is_some_and(|producer| {
                                    Arc::ptr_eq(producer, &view.grid.producer)
                                }))
                            .then_some(reply.initial.is_none())
                        });
                        let published = published.ok_or(WireError::Closed)?;
                        return Ok(Some(connection.retire_view_with_status(published)?));
                    }
                    #[cfg(target_os = "macos")]
                    if let Some(view) = &mut connection.view
                        && let Some(witness) = REPLY_WRITE
                            .with(|reply| reply.initial.as_ref()?.native.as_ref()?.witness.take())
                    {
                        view._native_attachment = Some(witness);
                    }
                    Ok::<_, WireError>(None)
                })
                .await?;
            if retirement.is_some()
                && let Some(grant) = cancelled_grant
            {
                reply = Some(
                    ObserverMessage::ControlDenied {
                        target: grant.target,
                        scope: grant.scope,
                    }
                    .into(),
                );
            }
        }
    }
}

enum ViewEvent {
    Output(Option<GridOutput>),
    ControlExpired,
    CheckGeometry,
}

enum WriterEvent<T> {
    Fence(oneshot::Sender<()>),
    Fenced,
    Settled(T),
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::{
        catalog::{StopDisposition, StopWitness, WifiPeerStore},
        engine::{WifiResizeFixture, tests::wifi_history_catalog_fixture},
        model::{
            Request, ResizeEpoch, ResizeIntent, ResizeResult, Response, StopIdentity, TerminalView,
        },
        w4_review_gate::tests::{activate, fixture_gate},
        wifi_listener::{Connections, ListenerControl},
        wifi_pairing::{Pairing, respond_observer},
    };
    use remote_sessions_core::wifi::{
        ConnectionState, PhoneCommandError, PhoneConnection, PhoneTarget, PhoneViewScope,
    };
    use remote_sessions_protocol::{
        wifi_keystore::{
            Add, KeyStore, KeyStoreError, KeyValue, Slot, StaticIdentity, load_or_create_identity,
        },
        wifi_wire::{
            CONTROL_RENEW_INTERVAL, ControlGrant, InputDisposition, ManagedProvider, ManagedState,
            Message, OrdinaryKey, PinStatus, Role, TerminalAction,
        },
    };
    use std::{
        collections::HashMap,
        io,
        pin::Pin,
        sync::{Mutex, atomic::AtomicUsize, mpsc as fixture_channel},
    };
    use tokio::{
        io::{DuplexStream, duplex},
        time::timeout,
    };

    const GRID: TerminalSize = TerminalSize {
        cols: 120,
        rows: 36,
    };
    const INITIAL_GRID: CommittedGeometry = CommittedGeometry {
        size: GRID,
        revision: 0,
        intent: None,
    };

    struct Identity(Slot, u8);

    impl KeyStore for Identity {
        fn read(&self, slot: Slot) -> Result<Option<KeyValue>, KeyStoreError> {
            Ok((slot == self.0).then(|| KeyValue::new([self.1; 32])))
        }

        fn add(&self, _: Slot, _: &KeyValue) -> Result<Add, KeyStoreError> {
            panic!("test identities are already loaded")
        }
    }

    #[derive(Default)]
    struct PhoneKeys(Mutex<Option<KeyValue>>);

    impl KeyStore for PhoneKeys {
        fn read(&self, slot: Slot) -> Result<Option<KeyValue>, KeyStoreError> {
            Ok(match slot {
                Slot::PhoneStatic => Some(KeyValue::new([2; 32])),
                Slot::PinnedHost => self.0.lock().unwrap().clone(),
                Slot::HostStatic => None,
            })
        }

        fn add(&self, slot: Slot, value: &KeyValue) -> Result<Add, KeyStoreError> {
            assert!(slot == Slot::PinnedHost);
            let mut pin = self.0.lock().unwrap();
            if pin.is_some() {
                return Ok(Add::Duplicate);
            }
            *pin = Some(value.clone());
            Ok(Add::Stored)
        }
    }

    type WriterBindingPause = Pin<Box<dyn Future<Output = ()> + Send>>;

    struct FixtureState {
        proof: ProvenObserver,
        target: ManagedTarget,
        rows: Vec<ManagedSession>,
        inventory_calls: AtomicUsize,
        resolutions: AtomicUsize,
        control_calls: AtomicUsize,
        control_recovery: Mutex<Option<PasteAdmission>>,
        server_replaced: AtomicBool,
        wrong_client_pty: AtomicBool,
        wrong_client_pane: AtomicBool,
        drift_after_open: AtomicBool,
        next_open_requires_runtime_fence: AtomicBool,
        after_redraw_proof: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        before_writer_binding: Mutex<Option<WriterBindingPause>>,
        after_writer_binding: Mutex<Option<WriterBindingPause>>,
        client_start: Arc<AtomicUsize>,
        committed_grid: Mutex<CommittedGeometry>,
        reads: Arc<AtomicUsize>,
        phone_read: Arc<Mutex<FixtureRead>>,
        views: Mutex<FixtureViews>,
        writer: Option<Arc<Engine>>,
        writer_publication: Option<InstalledObserver>,
        observer_publication: Option<(Engine, CatalogLane)>,
        listener: Arc<ListenerControl>,
        #[cfg(target_os = "macos")]
        attachment_listener: Option<Uuid>,
    }

    #[derive(Default)]
    struct FixtureViews {
        next_phone: usize,
        phone: HashMap<usize, fixture_channel::Sender<Vec<u8>>>,
        phone_cleanups: Vec<usize>,
        mac: Option<fixture_channel::Sender<Vec<u8>>>,
        mac_cleanups: usize,
    }

    #[derive(Clone)]
    pub(super) struct Fixture(Arc<FixtureState>);

    #[cfg(target_os = "macos")]
    pub(crate) fn listener_retirement_fixture(
        engine: Arc<Engine>,
        catalog: CatalogLane,
    ) -> (InstalledObserver, ManagedTarget, impl Future<Output = ()>) {
        let fixture = Fixture::new();
        let target = fixture.0.target;
        let mut observer = InstalledObserver::for_listener(engine, catalog);
        observer.fixture = Some(fixture.clone());
        let retired = async move { wait_until(|| fixture.cleanups() == [0]).await };
        (observer, target, retired)
    }

    pub(crate) struct PasteControlObserver {
        fixture: Fixture,
    }

    pub(crate) struct PasteControlConnection<'a> {
        fixture: &'a Fixture,
        connection: Connection,
    }

    impl PasteControlObserver {
        pub(crate) fn new(engine: Arc<Engine>, session: Uuid, proof: ProvenObserver) -> Self {
            let mut fixture = Fixture::new();
            let state = Arc::get_mut(&mut fixture.0).unwrap();
            state.target = ManagedTarget {
                session_id: session.into_bytes(),
                runtime_id: proof.terminal.runtime_id.into_bytes(),
            };
            *state.committed_grid.get_mut().unwrap() = proof.committed;
            state.proof = proof;
            state.writer = Some(engine);
            Self { fixture }
        }

        pub(crate) fn take_control_recovery(&self) -> Option<PasteAdmission> {
            self.fixture.0.control_recovery.lock().unwrap().take()
        }

        pub(crate) async fn attach(&self) -> (impl FnOnce() + '_, PasteControlConnection<'_>) {
            let state = &self.fixture.0;
            let (lifetime, retired) = PeerLifetime::new(Some(&state.listener.submission));
            let view = attach(&self.fixture, state.target, retired.clone())
                .await
                .unwrap();
            assert!(view.grant.is_none());
            let mut epoch = [0; 32];
            epoch[..16].copy_from_slice(Uuid::new_v4().as_bytes());
            let connection = Connection {
                peer: ControlPeer {
                    key: [0; 32],
                    epoch,
                },
                retired,
                read_fence: None,
                continuation: None,
                view: Some(view),
            };
            (
                move || drop(lifetime),
                PasteControlConnection {
                    fixture: &self.fixture,
                    connection,
                },
            )
        }
    }

    impl PasteControlConnection<'_> {
        pub(crate) async fn request_control(&mut self) -> Option<ControlGrant> {
            let target = self.fixture.0.target;
            let scope = self.connection.view.as_ref().unwrap().scope;
            let reply = self
                .connection
                .dispatch(
                    self.fixture,
                    ObserverMessage::RequestControl { target, scope },
                    Instant::now() + Duration::from_secs(8),
                )
                .await
                .unwrap();
            let view = self.connection.view.as_ref().unwrap();
            assert_eq!(view.scope, scope);
            match reply {
                ObserverMessage::ControlGranted { grant } => {
                    assert_eq!(grant.target, target);
                    assert_eq!(grant.scope, scope);
                    assert!(view.grant.is_some());
                    Some(grant)
                }
                reply => {
                    assert_eq!(reply, ObserverMessage::ControlDenied { target, scope });
                    assert!(view.grant.is_none());
                    if self.connection.retired.has_changed().is_ok() {
                        assert!(!view.attachment_lost.load(Ordering::Acquire));
                    }
                    None
                }
            }
        }
    }

    #[derive(Clone, Copy)]
    enum FixtureRead {
        Live,
        BeforeLiveRead(fn()),
        Eof,
        BufferedEof,
        Error,
    }

    pub(crate) fn writer_producer_fixture(committed: CommittedGeometry) -> Mutex<GridProducer> {
        let (sender, _) = mpsc::channel(MAX_VIEW_OUTPUT_CHUNKS);
        Mutex::new(GridProducer::new(GridSource {
            reader: Box::new(io::empty()),
            sender,
            generation: Uuid::new_v4(),
            committed,
        }))
    }

    struct FixtureReader {
        output: fixture_channel::Receiver<Vec<u8>>,
        reads: Arc<AtomicUsize>,
        state: Arc<Mutex<FixtureRead>>,
        _attachment: PhoneAttachment,
        _slave: Option<Box<dyn portable_pty::SlavePty + Send>>,
    }

    impl Read for FixtureReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let mut state = self.state.lock().unwrap();
            match *state {
                FixtureRead::Live => {}
                FixtureRead::BeforeLiveRead(before_read) => {
                    *state = FixtureRead::Live;
                    before_read();
                }
                FixtureRead::Eof => return Ok(0),
                FixtureRead::BufferedEof => {
                    *state = FixtureRead::Eof;
                    buf[0] = b'x';
                    self.reads.fetch_add(1, Ordering::SeqCst);
                    return Ok(1);
                }
                FixtureRead::Error => return Err(ErrorKind::Other.into()),
            }
            drop(state);
            match self.output.try_recv() {
                Ok(bytes) => {
                    buf[..bytes.len()].copy_from_slice(&bytes);
                    self.reads.fetch_add(1, Ordering::SeqCst);
                    Ok(bytes.len())
                }
                Err(fixture_channel::TryRecvError::Empty) => Err(ErrorKind::WouldBlock.into()),
                Err(fixture_channel::TryRecvError::Disconnected) => Ok(0),
            }
        }
    }

    struct PhoneAttachment(Fixture, usize);

    impl Drop for PhoneAttachment {
        fn drop(&mut self) {
            let mut views = self.0.0.views.lock().unwrap();
            assert!(views.phone.remove(&self.1).is_some());
            views.phone_cleanups.push(self.1);
        }
    }

    struct MacAttachment(Fixture, fixture_channel::Receiver<Vec<u8>>);

    impl Drop for MacAttachment {
        fn drop(&mut self) {
            let mut views = self.0.0.views.lock().unwrap();
            views.mac.take();
            views.mac_cleanups += 1;
        }
    }

    impl Fixture {
        fn new() -> Self {
            let rows: Vec<_> = (1..=33)
                .map(|index| ManagedSession {
                    session_id: Uuid::from_u128(index).into_bytes(),
                    runtime_id: Some(Uuid::from_u128(100 + index).into_bytes()),
                    provider: if index % 2 == 0 {
                        ManagedProvider::ClaudeCode
                    } else {
                        ManagedProvider::Codex
                    },
                    state: ManagedState::Running,
                })
                .collect();
            let last = rows[32];
            let runtime_id = Uuid::from_bytes(last.runtime_id.unwrap());
            let generation = Uuid::new_v4();
            Self(Arc::new(FixtureState {
                target: ManagedTarget {
                    session_id: last.session_id,
                    runtime_id: runtime_id.into_bytes(),
                },
                proof: ProvenObserver {
                    terminal: TerminalTarget {
                        runtime_id,
                        generation,
                        session: "$3".into(),
                        window: "@4".into(),
                        pane: "%5".into(),
                        pid: 123,
                        process_start: 456,
                    },
                    server: ServerGeneration {
                        pid: 25,
                        start: 100,
                        token: generation,
                    },
                    committed: INITIAL_GRID,
                },
                rows,
                inventory_calls: AtomicUsize::new(0),
                resolutions: AtomicUsize::new(0),
                control_calls: AtomicUsize::new(0),
                control_recovery: Mutex::new(None),
                server_replaced: AtomicBool::new(false),
                wrong_client_pty: AtomicBool::new(false),
                wrong_client_pane: AtomicBool::new(false),
                drift_after_open: AtomicBool::new(false),
                next_open_requires_runtime_fence: AtomicBool::new(false),
                after_redraw_proof: Mutex::new(None),
                before_writer_binding: Mutex::new(None),
                after_writer_binding: Mutex::new(None),
                client_start: Arc::new(AtomicUsize::new(5)),
                committed_grid: Mutex::new(INITIAL_GRID),
                reads: Arc::new(AtomicUsize::new(0)),
                phone_read: Arc::new(Mutex::new(FixtureRead::Live)),
                views: Mutex::default(),
                writer: None,
                writer_publication: None,
                observer_publication: None,
                listener: Arc::new(ListenerControl::new(None)),
                #[cfg(target_os = "macos")]
                attachment_listener: None,
            }))
        }

        fn with_writer(
            mut self,
            send: impl Fn(&[&str]) -> Result<String> + Send + Sync + 'static,
        ) -> Self {
            let state = Arc::get_mut(&mut self.0).unwrap();
            state.writer = Some(Arc::new(
                Engine::new("unused-tmux".into(), "unused-socket".into())
                    .with_wifi_writer_fixture(&state.proof, send),
            ));
            self
        }

        async fn with_observer_publication(mut self) -> (Self, tempfile::TempDir) {
            let state = Arc::get_mut(&mut self.0).unwrap();
            let (temp, catalog) = wifi_history_catalog_fixture(
                Uuid::from_bytes(state.target.session_id),
                &state.proof.terminal,
                state.proof.server,
            )
            .await;
            let engine = Engine::new("unused-tmux".into(), "unused-socket".into())
                .with_wifi_observer_fixture(&state.proof);
            state.observer_publication = Some((engine, catalog));
            let gate = fixture_gate();
            activate(&gate, Uuid::new_v4(), Instant::now());
            state.listener = Arc::new(ListenerControl::new(Some(gate)));
            #[cfg(target_os = "macos")]
            {
                state.attachment_listener = Some(Uuid::new_v4());
            }
            state.client_start.store(
                wifi_client_start(std::process::id()).unwrap() as usize,
                Ordering::SeqCst,
            );
            (self, temp)
        }

        fn mac_view(&self, target: ManagedTarget) -> MacAttachment {
            assert_eq!(target, self.0.target);
            let (send, receive) = fixture_channel::channel();
            assert!(self.0.views.lock().unwrap().mac.replace(send).is_none());
            MacAttachment(self.clone(), receive)
        }

        fn phone_reader(
            &self,
            slave: Option<Box<dyn portable_pty::SlavePty + Send>>,
        ) -> FixtureReader {
            let (send, receive) = fixture_channel::channel();
            let mut views = self.0.views.lock().unwrap();
            let id = views.next_phone;
            views.next_phone += 1;
            views.phone.insert(id, send);
            drop(views);
            FixtureReader {
                output: receive,
                reads: self.0.reads.clone(),
                state: self.0.phone_read.clone(),
                _attachment: PhoneAttachment(self.clone(), id),
                _slave: slave,
            }
        }

        fn emit(&self, target: ManagedTarget, bytes: &[u8]) {
            assert_eq!(target, self.0.target);
            let views = self.0.views.lock().unwrap();
            for send in views.phone.values().chain(views.mac.iter()) {
                send.send(bytes.to_vec()).unwrap();
            }
        }

        fn cleanups(&self) -> Vec<usize> {
            self.0.views.lock().unwrap().phone_cleanups.clone()
        }

        fn commit_grid(&self, size: TerminalSize) {
            let mut committed = self.0.committed_grid.lock().unwrap();
            *committed = CommittedGeometry {
                size,
                revision: committed.revision + 1,
                intent: Some(ResizeIntent {
                    epoch: ResizeEpoch {
                        agent: Uuid::new_v4(),
                        owner: Uuid::new_v4(),
                    },
                    id: Uuid::new_v4(),
                }),
            };
        }

        fn verify_client(&self, client: &ObserverClient, proof: &ProvenObserver) -> Result<()> {
            ensure!(
                client.start == self.0.client_start.load(Ordering::SeqCst) as u64,
                "Fixture client process changed"
            );
            let reported_tty = if self.0.wrong_client_pty.load(Ordering::SeqCst) {
                "/fixture/wrong-pty"
            } else {
                client.tty.to_str().unwrap()
            };
            let target = &proof.terminal;
            let pane = if self.0.wrong_client_pane.load(Ordering::SeqCst) {
                "%6"
            } else {
                &target.pane
            };
            let server = proof.server;
            let sample = format!(
                "{}|{reported_tty}|{}|{}|{pane}|ignore-size|{}|{}|{}",
                client.pid, target.session, target.window, server.pid, server.start, server.token
            );
            ensure!(
                crate::engine::verify_wifi_client_sample(&sample, client, target, server, None)?,
                "Fixture client unavailable"
            );
            Ok(())
        }

        async fn resolve(&self, target: ManagedTarget) -> Result<ProvenObserver> {
            ensure!(target == self.0.target, "Fixture exact Runtime changed");
            self.0.resolutions.fetch_add(1, Ordering::SeqCst);
            let mut proof = self.0.proof.clone();
            if self.0.server_replaced.load(Ordering::SeqCst) {
                proof.server.pid += 1;
            }
            proof.committed = *self.0.committed_grid.lock().unwrap();
            Ok(proof)
        }
    }

    impl ObserverAuthority for Fixture {
        async fn inventory(&self, after: Option<Uuid>) -> Result<InventoryPage> {
            if let Some((engine, catalog)) = &self.0.observer_publication {
                return engine.wifi_inventory(catalog, after).await;
            }
            self.0.inventory_calls.fetch_add(1, Ordering::SeqCst);
            let start = after.map_or(0, |id| {
                self.0
                    .rows
                    .iter()
                    .position(|row| row.session_id == id.into_bytes())
                    .unwrap()
                    + 1
            });
            let end = (start + MAX_INVENTORY_ROWS).min(self.0.rows.len());
            Ok(InventoryPage {
                rows: self.0.rows[start..end].to_vec(),
                after: (end < self.0.rows.len())
                    .then(|| Uuid::from_bytes(self.0.rows[end - 1].session_id)),
                fences: Vec::new(),
            })
        }

        async fn open(&self, target: ManagedTarget) -> Result<OpenObserver> {
            let proof = self.resolve(target).await?;
            ensure!(proof.same_target(&self.0.proof), "Fixture target changed");
            if self
                .0
                .next_open_requires_runtime_fence
                .swap(false, Ordering::SeqCst)
            {
                let (engine, _) = self.0.observer_publication.as_ref().unwrap();
                assert!(!engine.wifi_runtime_lane_available(proof.terminal.runtime_id));
            }
            let pair = portable_pty::native_pty_system().openpty(pty_size(proof.committed.size))?;
            let reader = self.phone_reader(Some(pair.slave));
            let tty = pair.master.tty_name().context("Fixture PTY unavailable")?;
            let (pid, start) =
                if self.0.writer_publication.is_some() || self.0.observer_publication.is_some() {
                    let pid = std::process::id();
                    (pid, wifi_client_start(pid)?)
                } else {
                    (44, 5)
                };
            let client = ObserverClient {
                pid,
                device: tty_identity(&fs::symlink_metadata(&tty)?)?,
                tty,
                start,
                master: Mutex::new(pair.master),
            };
            self.verify_client(&client, &proof)?;
            if self.0.drift_after_open.swap(false, Ordering::SeqCst) {
                self.0.wrong_client_pty.store(true, Ordering::SeqCst);
            }
            Ok(OpenObserver {
                proof,
                reader: Box::new(reader),
                client,
            })
        }

        async fn resolve_attachment(
            &self,
            target: ManagedTarget,
            client: &ObserverClient,
        ) -> Result<ProvenObserver> {
            let proof = self.resolve(target).await?;
            self.verify_client(client, &proof)?;
            Ok(proof)
        }

        async fn publication_attachment(
            &self,
            target: ManagedTarget,
            client: &ObserverClient,
            publication: WifiPublication<'_>,
        ) -> Result<(ProvenObserver, Option<WifiPublicationFence>)> {
            if let Some((engine, catalog)) = &self.0.observer_publication {
                let redraw = matches!(publication, WifiPublication::Redraw(_));
                let proof = engine
                    .wifi_observer_publication(catalog, target, client, publication)
                    .await?;
                if redraw && let Some(after) = self.0.after_redraw_proof.lock().unwrap().take() {
                    after();
                }
                return Ok(proof);
            }
            Ok((self.resolve_attachment(target, client).await?, None))
        }

        async fn verify_writer_binding(
            &self,
            target: ManagedTarget,
            client: &ObserverClient,
            proof: &ProvenObserver,
            _: Instant,
        ) -> Result<()> {
            let before = self.0.before_writer_binding.lock().unwrap().take();
            if let Some(before) = before {
                before.await;
            }
            ensure!(target == self.0.target, "Fixture exact Runtime changed");
            let fresh = self.resolve_attachment(target, client).await?;
            ensure!(
                proof.same_target(&fresh) && proof.committed == fresh.committed,
                "Fixture attachment changed"
            );
            let after = self.0.after_writer_binding.lock().unwrap().take();
            if let Some(after) = after {
                after.await;
            }
            Ok(())
        }

        async fn verify_writer_publication(
            &self,
            client: &ObserverClient,
            proof: &ProvenObserver,
        ) -> Result<()> {
            if let Some(installed) = &self.0.writer_publication {
                installed.verify_writer_publication(client, proof).await?;
            }
            Ok(())
        }

        fn revalidate_writer_binding(
            &self,
            client: &ObserverClient,
            proof: &ProvenObserver,
        ) -> Result<()> {
            if let Some(installed) = &self.0.writer_publication {
                return installed.revalidate_writer_binding(client, proof);
            }
            self.verify_client(client, proof)?;
            client.verify_pty(proof.committed.size)?;
            ensure!(
                proof.committed == *self.0.committed_grid.lock().unwrap()
                    && !self.0.server_replaced.load(Ordering::SeqCst),
                "Fixture proof changed"
            );
            Ok(())
        }

        fn control(&self) -> Option<ControlAuthority<'_>> {
            self.0.control_calls.fetch_add(1, Ordering::SeqCst);
            Some(ControlAuthority::fixture(
                self.0.writer.as_ref()?,
                &self.0.listener,
            ))
        }

        fn record_control_recovery(&self, admission: PasteAdmission) {
            *self.0.control_recovery.lock().unwrap() = Some(admission);
        }

        fn writer_submission(&self) -> Option<&Arc<Mutex<()>>> {
            Some(&self.0.listener.submission)
        }

        fn peer_revocation(&self) -> Option<&tokio::sync::RwLock<()>> {
            Some(&self.0.listener.revocation)
        }

        fn runtime_listener(&self) -> Option<&Arc<ListenerControl>> {
            self.0
                .observer_publication
                .as_ref()
                .map(|_| &self.0.listener)
        }

        #[cfg(target_os = "macos")]
        fn attachment_listener_generation(&self) -> Option<Uuid> {
            self.0
                .attachment_listener
                .filter(|_| self.0.listener.runtime_live())
        }
    }

    async fn connect(
        pairing: &Arc<Pairing>,
        host_identity: &Arc<StaticIdentity>,
        authority: Option<Fixture>,
        pin: PinStatus,
    ) -> (Channel<DuplexStream>, JoinHandle<Result<(), WireError>>) {
        connect_buffered(pairing, host_identity, authority, pin, 256).await
    }

    async fn connect_buffered(
        pairing: &Arc<Pairing>,
        host_identity: &Arc<StaticIdentity>,
        authority: Option<Fixture>,
        pin: PinStatus,
        capacity: usize,
    ) -> (Channel<DuplexStream>, JoinHandle<Result<(), WireError>>) {
        let gate = authority.as_ref().map(|_| {
            let gate = fixture_gate();
            activate(&gate, Uuid::new_v4(), Instant::now());
            gate
        });
        let generation = Arc::new(ListenerControl::new(gate));
        connect_in_generation(pairing, host_identity, authority, pin, capacity, generation).await
    }

    async fn connect_in_generation(
        pairing: &Arc<Pairing>,
        host_identity: &Arc<StaticIdentity>,
        authority: Option<Fixture>,
        pin: PinStatus,
        capacity: usize,
        generation: Arc<ListenerControl>,
    ) -> (Channel<DuplexStream>, JoinHandle<Result<(), WireError>>) {
        let (phone_stream, task) =
            start_in_generation(pairing, host_identity, authority, capacity, generation);
        (fixture_phone(phone_stream, pin).await, task)
    }

    fn start_in_generation(
        pairing: &Arc<Pairing>,
        host_identity: &Arc<StaticIdentity>,
        authority: Option<Fixture>,
        capacity: usize,
        generation: Arc<ListenerControl>,
    ) -> (DuplexStream, JoinHandle<Result<(), WireError>>) {
        let (phone_stream, host_stream) = duplex(capacity);
        let host_identity = host_identity.clone();
        let pairing = pairing.clone();
        let task = tokio::spawn(async move {
            respond_observer(host_stream, &host_identity, pairing, generation, authority).await
        });
        (phone_stream, task)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn fixture_host_identity() -> Arc<StaticIdentity> {
        Arc::new(load_or_create_identity(&Identity(Slot::HostStatic, 1), Slot::HostStatic).unwrap())
    }

    pub(crate) async fn fixture_phone(
        phone_stream: DuplexStream,
        pin: PinStatus,
    ) -> Channel<DuplexStream> {
        let mut phone = send_fixture_hello(phone_stream, pin).await;
        assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
        phone
    }

    async fn send_fixture_hello(
        phone_stream: DuplexStream,
        pin: PinStatus,
    ) -> Channel<DuplexStream> {
        let keys = Identity(Slot::PhoneStatic, 2);
        let phone_identity = load_or_create_identity(&keys, Slot::PhoneStatic).unwrap();
        let mut phone = Channel::handshake(phone_stream, Role::Phone, &phone_identity)
            .await
            .unwrap();
        phone.send(Message::PhoneHello(pin)).await.unwrap();
        phone
    }

    async fn approve_fixture_phone(phone: &mut Channel<DuplexStream>, pairing: &Pairing) {
        prepare_fixture_pin(phone, pairing).await;
        phone.send(Message::PinStored).await.unwrap();
        assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
    }

    #[tokio::test]
    async fn trial_connection_id_is_issued_after_approval_and_refreshed_on_reconnect() {
        let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
        let host = Arc::new(
            load_or_create_identity(&Identity(Slot::HostStatic, 1), Slot::HostStatic).unwrap(),
        );
        let (mut phone, served) = connect(&pairing, &host, None, PinStatus::NeedsHostPin).await;
        assert!(phone.trial_connection_id().is_none());
        prepare_fixture_pin(&mut phone, &pairing).await;
        assert!(phone.trial_connection_id().is_none());
        phone.send(Message::PinStored).await.unwrap();
        assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
        let first = phone.trial_connection_id().unwrap();
        drop(phone);
        assert_eq!(served.await.unwrap(), Err(WireError::Closed));

        let (mut phone, served) = connect(&pairing, &host, None, PinStatus::PinnedMatch).await;
        assert!(phone.trial_connection_id().is_none());
        assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
        assert_ne!(phone.trial_connection_id().unwrap(), first);
        drop(phone);
        assert_eq!(served.await.unwrap(), Err(WireError::Closed));
    }

    pub(crate) async fn prepare_fixture_pin(
        phone: &mut Channel<impl AsyncRead + AsyncWrite + Unpin>,
        pairing: &Pairing,
    ) {
        assert_eq!(
            phone.next_pairing_message().await,
            Ok(Message::PairingPending)
        );
        phone.send(Message::PhoneConfirmed).await.unwrap();
        assert_eq!(
            phone.next_pairing_message().await,
            Ok(Message::PairingPending)
        );
        pairing
            .decide(pairing.status().handle.unwrap(), &phone.fingerprint(), true)
            .unwrap();
        phone
            .send(Message::PhoneHello(PinStatus::NeedsHostPin))
            .await
            .unwrap();
        assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_pairing_retirement_before_activation_preserves_previous_approval() {
        use crate::{
            wifi_listener::WifiListenerIssue,
            wifi_pairing::{ActivationPoint, tests::CatalogFixture},
        };

        timeout(Duration::from_secs(8), async {
            for retire_listener in [false, true] {
                let fixture = CatalogFixture::new().await;
                let pairing = &fixture.pairing;
                let previous = fixture.previous;
                let generation = Arc::new(ListenerControl::new(None));
                let (blocked, release) =
                    pairing.block_activation_fixture(ActivationPoint::BeforeAdmission);
                let host = fixture_host_identity();
                let (mut phone, served) = connect_in_generation(
                    pairing,
                    &host,
                    None,
                    PinStatus::NeedsHostPin,
                    256,
                    generation.clone(),
                )
                .await;
                prepare_fixture_pin(&mut phone, pairing).await;
                let handle = pairing.status().handle.unwrap();
                let fingerprint = phone.fingerprint();
                phone.send(Message::PinStored).await.unwrap();
                blocked.await.unwrap();

                if retire_listener {
                    drop(Connections::<InstalledObserver>::new(
                        pairing.clone(),
                        generation.clone(),
                        None,
                    ));
                    assert_eq!(phone.next_pairing_message().await, Err(WireError::Closed));
                } else {
                    drop(phone);
                }
                assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                assert_eq!(
                    generation.admission() == RuntimeAdmission::Closed,
                    retire_listener
                );
                assert!(pairing.status().handle.is_none());
                assert!(matches!(
                    pairing.decide(handle, &fingerprint, true),
                    Err(WifiListenerIssue::PairingNotPending)
                ));
                release.send(()).unwrap();
                assert_eq!(pairing.paired_phone().await.unwrap(), Some(previous));

                let (mut fresh, served) =
                    connect(pairing, &host, None, PinStatus::NeedsHostPin).await;
                approve_fixture_phone(&mut fresh, pairing).await;
                let saved = pairing.paired_phone().await.unwrap().unwrap();
                assert_ne!(saved, previous);
                drop(fresh);
                assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                assert_eq!(pairing.paired_phone().await.unwrap(), Some(saved));
                assert!(pairing.status().handle.is_none());
                assert!(matches!(
                    pairing.decide(handle, &fingerprint, true),
                    Err(WifiListenerIssue::PairingNotPending)
                ));
                let (mut pinned, served) =
                    connect(pairing, &host, None, PinStatus::PinnedMatch).await;
                assert_eq!(pinned.next_pairing_message().await, Ok(Message::HostHello));
                assert!(pairing.status().handle.is_none());
                drop(pinned);
                assert_eq!(served.await.unwrap(), Err(WireError::Closed));
            }
        })
        .await
        .expect("pairing activation fixture timed out");
    }

    async fn exchange(
        phone: &mut Channel<DuplexStream>,
        request: ObserverMessage,
    ) -> ObserverMessage {
        phone.send_observer(request).await.unwrap();
        phone.next_observer_message().await.unwrap()
    }

    async fn attach_phone(
        phone: &mut Channel<DuplexStream>,
        target: ManagedTarget,
    ) -> ObserverScope {
        let ObserverMessage::ViewAttached {
            target: attached,
            scope,
            cols,
            rows,
        } = exchange(phone, ObserverMessage::AttachObserver { target }).await
        else {
            panic!("fixture observer did not attach");
        };
        assert_eq!(attached, target);
        assert_eq!(TerminalSize { cols, rows }, GRID);
        scope
    }

    async fn expect_output(
        phone: &mut Channel<DuplexStream>,
        scope: ObserverScope,
        sequence: u64,
        bytes: &[u8],
    ) {
        assert_eq!(
            phone.next_observer_message().await,
            Ok(ObserverMessage::TerminalOutput {
                scope,
                sequence,
                bytes: bytes.to_vec()
            }),
        );
    }

    async fn wait_until(test: impl Fn() -> bool) {
        while !test() {
            tokio::time::sleep(PTY_POLL).await;
        }
    }

    impl Connection {
        async fn output_messages(
            &mut self,
            authority: &impl ObserverAuthority,
            output: Option<GridOutput>,
        ) -> Result<(Option<ObserverMessage>, Option<ObserverMessage>), WireError> {
            let (preceding, reply) = self.output(authority, output).await?;
            Ok((
                preceding.map(|reply| reply.message),
                reply.map(|reply| reply.message),
            ))
        }

        async fn reconcile_geometry_message(
            &mut self,
            authority: &impl ObserverAuthority,
        ) -> Result<Option<ObserverMessage>, WireError> {
            Ok(self
                .reconcile_geometry(authority)
                .await?
                .map(|reply| reply.message))
        }
    }

    fn publication_connection(retired: watch::Receiver<()>) -> Connection {
        Connection {
            peer: ControlPeer {
                key: [0; 32],
                epoch: [0; 32],
            },
            retired,
            read_fence: None,
            continuation: None,
            view: None,
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum RetirementOutcome {
        NormalExit,
        SignalFailure,
        ReapFailure,
    }

    #[derive(Debug, Default)]
    struct RetirementProbe {
        signals: AtomicUsize,
        signal_ready: AtomicBool,
        signalled: AtomicBool,
        reap_errors: AtomicUsize,
        rechecked: AtomicBool,
        reap_ready: AtomicBool,
        dropped: AtomicBool,
    }

    #[derive(Clone, Debug)]
    struct RetirementChild {
        outcome: RetirementOutcome,
        probe: Arc<RetirementProbe>,
        first_poll: Option<thread::ThreadId>,
    }

    impl portable_pty::ChildKiller for RetirementChild {
        fn kill(&mut self) -> io::Result<()> {
            self.probe.signals.fetch_add(1, Ordering::SeqCst);
            if matches!(self.outcome, RetirementOutcome::SignalFailure)
                && !self.probe.signal_ready.load(Ordering::SeqCst)
            {
                return Err(ErrorKind::PermissionDenied.into());
            }
            self.probe.signalled.store(true, Ordering::SeqCst);
            Ok(())
        }

        fn clone_killer(&self) -> Box<dyn portable_pty::ChildKiller + Send + Sync> {
            Box::new(self.clone())
        }
    }

    impl portable_pty::Child for RetirementChild {
        fn try_wait(&mut self) -> io::Result<Option<portable_pty::ExitStatus>> {
            let current = thread::current().id();
            if *self.first_poll.get_or_insert(current) != current {
                self.probe.rechecked.store(true, Ordering::SeqCst);
            }
            if !self.probe.signalled.load(Ordering::SeqCst) {
                return Ok(None);
            }
            if self.probe.reap_ready.load(Ordering::SeqCst) {
                return Ok(Some(portable_pty::ExitStatus::with_exit_code(0)));
            }
            match self.outcome {
                RetirementOutcome::NormalExit => {
                    Ok(Some(portable_pty::ExitStatus::with_exit_code(0)))
                }
                RetirementOutcome::SignalFailure => Ok(None),
                RetirementOutcome::ReapFailure => {
                    self.probe.reap_errors.fetch_add(1, Ordering::SeqCst);
                    Err(io::Error::other("fixture reap failure"))
                }
            }
        }

        fn wait(&mut self) -> io::Result<portable_pty::ExitStatus> {
            panic!("Observer retirement must poll for exit");
        }

        fn process_id(&self) -> Option<u32> {
            None
        }
    }

    impl Drop for RetirementChild {
        fn drop(&mut self) {
            self.probe.dropped.store(true, Ordering::SeqCst);
        }
    }

    #[tokio::test]
    async fn w4_observer_pty_cleanup_bounded() {
        static CLEANUP: ObserverCleanup = ObserverCleanup::new(2);

        timeout(Duration::from_secs(5), async {
            let fixture = Fixture::new();
            let target = fixture.0.target;
            let runtime = fixture.resolve(target).await.unwrap();
            let mac = fixture.mac_view(target);
            let (_live, retired) = watch::channel(());
            let launch = |outcome, probe: &Arc<RetirementProbe>| {
                let (pty, ()) = ObserverPty::launch_with(&CLEANUP, || {
                    Ok(SpawnedObserver {
                        reader: Box::new(fixture.phone_reader(None)),
                        child: Box::new(RetirementChild {
                            outcome,
                            probe: probe.clone(),
                            first_poll: None,
                        }),
                        client: (),
                    })
                })?;
                Ok::<_, anyhow::Error>(GridStream::start(
                    runtime.committed,
                    Box::new(pty),
                    retired.clone(),
                    None,
                ))
            };
            let mut failures = Vec::new();
            for (index, outcome) in [
                RetirementOutcome::NormalExit,
                RetirementOutcome::SignalFailure,
                RetirementOutcome::ReapFailure,
            ]
            .into_iter()
            .enumerate()
            {
                let probe = Arc::new(RetirementProbe::default());
                let mut grid = launch(outcome, &probe)
                    .expect("retirement fixture should have an available observer slot");
                fixture.emit(target, b"Runtime redraw");
                assert_eq!(
                    grid.output.recv().await.expect("observer redraw").bytes,
                    b"Runtime redraw"
                );
                assert_eq!(mac.1.try_recv().unwrap(), b"Runtime redraw");
                drop(grid);
                wait_until(|| fixture.cleanups().len() == index + 1).await;
                if matches!(outcome, RetirementOutcome::NormalExit) {
                    wait_until(|| CLEANUP.slots.available_permits() == 2).await;
                    assert!(probe.dropped.load(Ordering::SeqCst));
                    assert_eq!(probe.signals.load(Ordering::SeqCst), 1);
                    assert!(!probe.rechecked.load(Ordering::SeqCst));
                } else {
                    failures.push(probe);
                }
            }

            let error =
                ObserverPty::launch_with::<()>(&CLEANUP, || panic!("spawn at observer cap"))
                    .err()
                    .expect("observer cap should reject launch");
            assert_eq!(error.to_string(), "Observer PTY child capacity reached");
            wait_until(|| {
                failures
                    .iter()
                    .all(|probe| probe.rechecked.load(Ordering::SeqCst))
            })
            .await;
            assert_eq!(CLEANUP.slots.available_permits(), 0);
            assert!(failures[0].signals.load(Ordering::SeqCst) > 0);
            assert!(!failures[0].signalled.load(Ordering::SeqCst));
            assert_eq!(failures[1].signals.load(Ordering::SeqCst), 1);
            assert!(failures[1].reap_errors.load(Ordering::SeqCst) > 0);
            assert!(
                failures
                    .iter()
                    .all(|probe| !probe.dropped.load(Ordering::SeqCst))
            );
            assert_eq!(fixture.cleanups(), [0, 1, 2]);
            assert!(fixture.resolve(target).await.unwrap().same_target(&runtime));
            fixture.emit(target, b"Mac View still receives Runtime output");
            assert_eq!(
                mac.1.try_recv().unwrap(),
                b"Mac View still receives Runtime output"
            );

            failures[0].signal_ready.store(true, Ordering::SeqCst);
            wait_until(|| failures[0].signalled.load(Ordering::SeqCst)).await;
            assert_eq!(CLEANUP.slots.available_permits(), 0);
            failures[0].reap_ready.store(true, Ordering::SeqCst);
            wait_until(|| CLEANUP.slots.available_permits() == 1).await;
            assert!(failures[0].dropped.load(Ordering::SeqCst));
            assert!(!failures[1].dropped.load(Ordering::SeqCst));

            failures[1].reap_ready.store(true, Ordering::SeqCst);
            wait_until(|| CLEANUP.slots.available_permits() == 2).await;
            assert!(failures[1].dropped.load(Ordering::SeqCst));
            assert_eq!(failures[1].signals.load(Ordering::SeqCst), 1);

            let recovered = Arc::new(RetirementProbe::default());
            let mut grid = launch(RetirementOutcome::NormalExit, &recovered)
                .expect("confirmed reap should restore observer capacity");
            assert_eq!(CLEANUP.slots.available_permits(), 1);
            assert!(fixture.resolve(target).await.unwrap().same_target(&runtime));
            fixture.emit(target, b"Reattached observer redraw");
            assert_eq!(
                grid.output.recv().await.expect("observer redraw").bytes,
                b"Reattached observer redraw"
            );
            assert_eq!(mac.1.try_recv().unwrap(), b"Reattached observer redraw");
            drop(grid);
            wait_until(|| fixture.cleanups() == [0, 1, 2, 3]).await;
            wait_until(|| CLEANUP.slots.available_permits() == 2).await;
            assert!(recovered.dropped.load(Ordering::SeqCst));
            assert_eq!(fixture.0.views.lock().unwrap().mac_cleanups, 0);
        })
        .await
        .expect("observer PTY retirement did not reach a bounded disposition");
    }

    #[cfg(target_os = "macos")]
    tokio::task_local! {
        pub(super) static NATIVE_ATTACHMENTS: Arc<Mutex<Vec<ObserverScope>>>;
    }

    struct PausedFrame {
        accepted: usize,
        full_length: usize,
        kind: Option<std::mem::Discriminant<ObserverMessage>>,
    }

    struct PausedReplyWrite {
        pause_after: usize,
        frame: PausedFrame,
        peer_eof: bool,
        expire_during_probe: bool,
        before_probe: Option<Box<dyn FnOnce() + Send>>,
        after_admission: Option<Box<dyn FnOnce() + Send>>,
        before_write: Option<Box<dyn FnOnce() + Send>>,
        reached: Option<oneshot::Sender<PausedFrame>>,
        resume: Option<oneshot::Receiver<()>>,
        submission_wait: Option<oneshot::Sender<()>>,
    }

    type ReplyGate = Arc<Mutex<Option<PausedReplyWrite>>>;

    fn pause_reply(
        write: &ReplyGate,
        pause_after: usize,
    ) -> (oneshot::Receiver<PausedFrame>, oneshot::Sender<()>) {
        let (reached, parked) = oneshot::channel();
        let (resume, release) = oneshot::channel();
        *write.lock().unwrap() = Some(PausedReplyWrite {
            pause_after,
            frame: PausedFrame {
                accepted: 0,
                full_length: 0,
                kind: None,
            },
            peer_eof: false,
            expire_during_probe: false,
            before_probe: None,
            after_admission: None,
            before_write: None,
            reached: Some(reached),
            resume: Some(release),
            submission_wait: None,
        });
        (parked, resume)
    }

    struct PausedReplyStream {
        stream: DuplexStream,
        write: ReplyGate,
    }

    impl AsyncRead for PausedReplyStream {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.stream).poll_read(cx, buf)
        }
    }

    impl AsyncWrite for PausedReplyStream {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            let stream = self.get_mut();
            let mut write = stream.write.lock().unwrap();
            let Some(pause) = write.as_mut() else {
                return Pin::new(&mut stream.stream).poll_write(cx, bytes);
            };
            let kind = REPLY_WRITE.try_with(|reply| reply.kind).ok();
            if pause.frame.full_length == 0 {
                assert_eq!(bytes.len(), 2);
                pause.frame.full_length = 2 + usize::from(u16::from_be_bytes([bytes[0], bytes[1]]));
                pause.frame.kind = kind;
            } else if pause.frame.accepted == pause.frame.full_length
                || (pause.frame.accepted == 0 && pause.frame.kind != kind)
            {
                return Pin::new(&mut stream.stream).poll_write(cx, bytes);
            }
            let mut limit = bytes.len();
            if let Some(release) = pause.resume.as_mut() {
                if pause.frame.accepted == pause.pause_after {
                    match Pin::new(release).poll(cx) {
                        Poll::Pending => return Poll::Pending,
                        Poll::Ready(Ok(())) => pause.resume = None,
                        Poll::Ready(Err(_)) => {
                            return Poll::Ready(Err(ErrorKind::BrokenPipe.into()));
                        }
                    }
                } else {
                    limit = limit.min(pause.pause_after - pause.frame.accepted);
                }
            }
            if let Some(before_write) = pause.before_write.take() {
                before_write();
            }
            let count =
                std::task::ready!(Pin::new(&mut stream.stream).poll_write(cx, &bytes[..limit]))?;
            pause.frame.accepted += count;
            Poll::Ready(Ok(count))
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.stream).poll_flush(cx)
        }

        fn poll_shutdown(
            mut self: Pin<&mut Self>,
            cx: &mut TaskContext<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.stream).poll_shutdown(cx)
        }
    }

    impl PeerStream for PausedReplyStream {
        fn report_pending_write(&self) {
            if let Some(pause) = self.write.lock().unwrap().as_mut()
                && pause.frame.accepted == pause.pause_after
                && let Some(reached) = pause.reached.take()
            {
                let _ = reached.send(PausedFrame {
                    accepted: pause.frame.accepted,
                    full_length: pause.frame.full_length,
                    kind: pause.frame.kind,
                });
            }
        }

        fn report_submission_wait(&self) {
            if let Some(waiting) = self
                .write
                .lock()
                .unwrap()
                .as_mut()
                .and_then(|pause| pause.submission_wait.take())
            {
                let _ = waiting.send(());
            }
        }

        fn report_initial_admission(&self) {
            let after_admission = self
                .write
                .lock()
                .unwrap()
                .as_mut()
                .and_then(|pause| pause.after_admission.take());
            if let Some(after_admission) = after_admission {
                after_admission();
            }
        }

        fn probe_read(&mut self, cx: &mut TaskContext<'_>) -> Poll<io::Result<Option<u8>>> {
            if let Some(pause) = self.write.lock().unwrap().as_mut() {
                if let Some(before_probe) = pause.before_probe.take() {
                    before_probe();
                }
                if pause.peer_eof {
                    return Poll::Ready(Ok(None));
                }
                if std::mem::take(&mut pause.expire_during_probe) {
                    assert!(check_frame_write_deadline().is_ok());
                    thread::sleep(Duration::from_secs(5));
                    assert!(check_frame_write_deadline().is_err());
                }
            }
            self.stream.probe_read(cx)
        }

        #[cfg(target_os = "macos")]
        fn attachment_socket(&self) -> Option<AttachmentSocket> {
            Some(AttachmentSocket {
                descriptor: 12,
                endpoint: "127.0.0.1:49152".parse().unwrap(),
                peer_port: 49153,
                generation: 1,
            })
        }
    }

    struct PausedObserver {
        phone: Channel<DuplexStream>,
        served: JoinHandle<Result<(), WireError>>,
        write: ReplyGate,
        pairing: Arc<Pairing>,
        #[cfg(target_os = "macos")]
        witnesses: Arc<Mutex<Vec<ObserverScope>>>,
    }

    async fn paused_observer(fixture: &Fixture) -> PausedObserver {
        let (phone_stream, host_stream) = duplex(256);
        let write = Arc::new(Mutex::new(None));
        let stream = PausedReplyStream {
            stream: host_stream,
            write: write.clone(),
        };
        let authority = fixture.clone();
        let generation = fixture.0.listener.clone();
        let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
        let paired_host = pairing.clone();
        let serve = async move {
            let identity =
                load_or_create_identity(&Identity(Slot::HostStatic, 1), Slot::HostStatic).unwrap();
            respond_observer(stream, &identity, paired_host, generation, Some(authority)).await
        };
        #[cfg(target_os = "macos")]
        let witnesses = Arc::new(Mutex::new(Vec::new()));
        #[cfg(target_os = "macos")]
        let serve = NATIVE_ATTACHMENTS.scope(witnesses.clone(), serve);
        let served = tokio::spawn(serve);
        let mut phone = fixture_phone(phone_stream, PinStatus::NeedsHostPin).await;
        approve_fixture_phone(&mut phone, &pairing).await;
        PausedObserver {
            phone,
            served,
            write,
            pairing,
            #[cfg(target_os = "macos")]
            witnesses,
        }
    }

    async fn stop_fixture_identity(fixture: &Fixture) -> (StopIdentity, StopWitness) {
        let (_, catalog) = fixture.0.observer_publication.as_ref().unwrap();
        let target = fixture.0.target;
        let runtime_id = Uuid::from_bytes(target.runtime_id);
        let session_id = Uuid::from_bytes(target.session_id);
        let attempt = catalog
            .run(move |db, _| {
                Ok(db
                    .managed_history_exact(session_id, runtime_id)?
                    .unwrap()
                    .operation
                    .unwrap()
                    .launched_identity()
                    .unwrap())
            })
            .await
            .unwrap();
        (
            StopIdentity {
                mutation_id: Uuid::new_v4(),
                session_id,
                runtime_id,
            },
            StopWitness {
                agent_epoch: Uuid::new_v4(),
                generation: fixture.0.proof.server,
                terminal: fixture.0.proof.terminal.clone(),
                attempt: Some(attempt),
            },
        )
    }

    struct MacResize {
        terminal: TerminalView,
        token: Uuid,
        sequence: u64,
    }

    impl MacResize {
        async fn acquire(fixture: &Fixture) -> Self {
            let (engine, _) = fixture.0.observer_publication.as_ref().unwrap();
            let terminal = engine.wifi_terminal_view(&fixture.0.proof.terminal, Uuid::new_v4());
            let Response::TerminalControl { token, .. } = engine
                .handle(
                    Request::AcquireTerminal {
                        terminal: terminal.clone(),
                    },
                    None,
                )
                .await
                .unwrap()
            else {
                panic!("Mac did not acquire resize authority");
            };
            Self {
                terminal,
                token,
                sequence: 0,
            }
        }

        async fn resize(
            &mut self,
            fixture: &Fixture,
            size: TerminalSize,
            outcome: WifiResizeFixture,
        ) -> ResizeResult {
            let (engine, _) = fixture.0.observer_publication.as_ref().unwrap();
            engine.set_wifi_resize_fixture(outcome);
            let Response::Resize { resize } = engine
                .handle(
                    Request::ResizeTerminal {
                        terminal: self.terminal.clone(),
                        token: self.token,
                        sequence: self.sequence,
                        size,
                    },
                    None,
                )
                .await
                .unwrap()
            else {
                panic!("Mac did not receive a resize disposition");
            };
            self.sequence += 1;
            *fixture.0.committed_grid.lock().unwrap() = engine.wifi_observer_grid_fixture();
            resize
        }
    }

    #[tokio::test]
    async fn w4_observer_grid_handoff() {
        let resized = TerminalSize { cols: 90, rows: 27 };
        let newest = TerminalSize {
            cols: 100,
            rows: 31,
        };
        for (geometry, resize) in [
            (false, Some(WifiResizeFixture::Committed)),
            (true, Some(WifiResizeFixture::Committed)),
            (false, Some(WifiResizeFixture::UncertainReadback)),
            (false, Some(WifiResizeFixture::DelayedReadback)),
            (false, Some(WifiResizeFixture::Rejected)),
            (false, None),
        ] {
            let deadline = Instant::now() + Duration::from_secs(8);
            timeout_at(deadline, async {
                let (fixture, _temp) = Fixture::new().with_observer_publication().await;
                let (engine, catalog) = fixture.0.observer_publication.as_ref().unwrap();
                let target = fixture.0.target;
                let runtime = Uuid::from_bytes(target.runtime_id);
                let mut mac = MacResize::acquire(&fixture).await;
                let PausedObserver {
                    mut phone,
                    served,
                    write,
                    ..
                } = paused_observer(&fixture).await;
                let scope = attach_phone(&mut phone, target).await;
                let (parked, resume) = pause_reply(&write, 3);
                if geometry {
                    assert!(matches!(
                        mac.resize(&fixture, resized, WifiResizeFixture::Committed)
                            .await,
                        ResizeResult::Committed { .. }
                    ));
                }
                fixture.emit(target, b"old observer grid");
                let PausedFrame {
                    accepted,
                    full_length,
                    kind,
                } = parked.await.unwrap();
                assert!(accepted > 2 && accepted < full_length);
                let expected = if geometry {
                    ObserverMessage::ViewGeometry {
                        scope,
                        sequence: 1,
                        cols: resized.cols,
                        rows: resized.rows,
                    }
                } else {
                    ObserverMessage::TerminalOutput {
                        scope,
                        sequence: 1,
                        bytes: Vec::new(),
                    }
                };
                assert_eq!(kind, Some(std::mem::discriminant(&expected)));
                assert!(engine.wifi_runtime_lane_available(runtime));
                let revision = engine.wifi_observer_grid_fixture().revision;

                if let Some(resize) = resize {
                    let result = mac.resize(&fixture, newest, resize).await;
                    match resize {
                        WifiResizeFixture::Committed => {
                            let ResizeResult::Committed { status, .. } = result else {
                                panic!("resize failed while the encrypted frame was pending");
                            };
                            assert_eq!(status.committed.revision, revision + 1);
                            assert_eq!(engine.wifi_observer_grid_fixture(), status.committed);
                        }
                        WifiResizeFixture::UncertainReadback => {
                            assert!(matches!(result, ResizeResult::Uncertain { .. }));
                            assert_eq!(engine.wifi_observer_grid_fixture().revision, revision + 1);
                        }
                        WifiResizeFixture::DelayedReadback => {
                            let ResizeResult::Uncertain { intent, .. } = result else {
                                panic!("resize claimed a commitment before readback");
                            };
                            assert_eq!(engine.wifi_observer_grid_fixture().revision, revision);
                            let (_live, retired) = watch::channel(());
                            let mut candidate = publication_connection(retired);
                            assert_eq!(
                                candidate
                                    .dispatch(
                                        &fixture,
                                        ObserverMessage::AttachObserver { target },
                                        deadline,
                                    )
                                    .await
                                    .unwrap(),
                                status(None, ObserverStatus::Unavailable)
                            );
                            assert!(candidate.view.is_none());
                            let settled = CommittedGeometry {
                                size: newest,
                                revision: revision + 1,
                                intent: Some(intent),
                            };
                            let other_intent = CommittedGeometry {
                                intent: Some(crate::model::ResizeIntent {
                                    id: Uuid::new_v4(),
                                    ..intent
                                }),
                                ..settled
                            };
                            engine.commit_wifi_observer_grid_fixture(other_intent).await;
                            *fixture.0.committed_grid.lock().unwrap() = other_intent;
                            assert_eq!(
                                candidate
                                    .dispatch(
                                        &fixture,
                                        ObserverMessage::AttachObserver { target },
                                        deadline,
                                    )
                                    .await
                                    .unwrap(),
                                status(None, ObserverStatus::Unavailable)
                            );
                            assert!(candidate.view.is_none());
                            engine.commit_wifi_observer_grid_fixture(settled).await;
                            *fixture.0.committed_grid.lock().unwrap() = settled;
                            assert!(matches!(
                                candidate.dispatch(
                                    &fixture,
                                    ObserverMessage::AttachObserver { target },
                                    deadline,
                                ).await.unwrap(),
                                ObserverMessage::ViewAttached { cols, rows, .. }
                                    if TerminalSize { cols, rows } == newest
                            ));
                        }
                        WifiResizeFixture::Rejected => {
                            assert!(matches!(result, ResizeResult::Rejected { .. }));
                            assert_eq!(engine.wifi_observer_grid_fixture().revision, revision);
                            let (_live, retired) = watch::channel(());
                            let mut candidate = publication_connection(retired);
                            assert!(matches!(
                                candidate.dispatch(
                                    &fixture,
                                    ObserverMessage::AttachObserver { target },
                                    deadline,
                                ).await.unwrap(),
                                ObserverMessage::ViewAttached { cols, rows, .. }
                                    if TerminalSize { cols, rows } == GRID
                            ));
                        }
                    }
                } else {
                    let (stop, witness) = stop_fixture_identity(&fixture).await;
                    let admission = engine.stops.admit().unwrap();
                    let armed = engine
                        .arm_wifi_observer_stop_fixture(
                            catalog, stop, witness, &admission, deadline,
                        )
                        .await
                        .unwrap()
                        .unwrap();
                    assert!(armed.abandon().await.unwrap());
                }
                assert_eq!(
                    write.lock().unwrap().as_ref().unwrap().frame.accepted,
                    accepted
                );
                resume.send(()).unwrap();
                assert_eq!(served.await.unwrap(), Err(WireError::Io));
                assert_eq!(
                    write.lock().unwrap().as_ref().unwrap().frame.accepted,
                    accepted
                );
                assert_eq!(phone.next_observer_message().await, Err(WireError::Io));
                wait_until(|| fixture.cleanups().contains(&0)).await;
            })
            .await
            .expect("observer grid fence did not reject the pending frame before its deadline");
        }

        timeout(Duration::from_secs(8), async {
            let (fixture, _temp) = Fixture::new().with_observer_publication().await;
            let target = fixture.0.target;
            let mut mac = MacResize::acquire(&fixture).await;
            let PausedObserver {
                mut phone, served, ..
            } = paused_observer(&fixture).await;
            let scope = attach_phone(&mut phone, target).await;
            assert!(matches!(
                mac.resize(&fixture, resized, WifiResizeFixture::Committed)
                    .await,
                ResizeResult::Committed { .. }
            ));
            assert_eq!(
                phone.next_observer_message().await,
                Ok(ObserverMessage::ViewGeometry {
                    scope,
                    sequence: 1,
                    cols: resized.cols,
                    rows: resized.rows,
                })
            );
            wait_until(|| fixture.cleanups() == [0]).await;
            fixture.emit(target, b"fresh redraw");
            expect_output(&mut phone, scope, 2, b"fresh redraw").await;
            drop(phone);
            assert_eq!(served.await.unwrap(), Err(WireError::Closed));
        })
        .await
        .expect("new grid did not publish geometry before its redraw");
    }

    #[tokio::test]
    async fn w4_observer_geometry_waits_for_submission_and_rechecks_publication() {
        let resized = TerminalSize { cols: 90, rows: 27 };
        let newest = TerminalSize {
            cols: 100,
            rows: 31,
        };
        for (cutoff, superseded) in [(0, false), (3, true)] {
            timeout(Duration::from_secs(8), async {
                let (fixture, _temp) = Fixture::new().with_observer_publication().await;
                let listener = &fixture.0.listener;
                let target = fixture.0.target;
                let mut mac = MacResize::acquire(&fixture).await;
                let PausedObserver {
                    mut phone,
                    served,
                    write,
                    ..
                } = paused_observer(&fixture).await;
                let scope = attach_phone(&mut phone, target).await;
                let (parked, resume) = pause_reply(&write, cutoff);
                let (waiting, submission_wait) = oneshot::channel();
                write.lock().unwrap().as_mut().unwrap().submission_wait = Some(waiting);
                assert!(matches!(
                    mac.resize(&fixture, resized, WifiResizeFixture::Committed)
                        .await,
                    ResizeResult::Committed { .. }
                ));
                let expected = ObserverMessage::ViewGeometry {
                    scope,
                    sequence: 1,
                    cols: resized.cols,
                    rows: resized.rows,
                };
                let frame = parked.await.unwrap();
                assert_eq!(frame.kind, Some(std::mem::discriminant(&expected)));
                assert_eq!(frame.accepted, cutoff);
                assert!(cutoff < frame.full_length);

                let submission = listener.submission.clone();
                let (locked, acquired) = oneshot::channel();
                let (release, unlock) = fixture_channel::channel();
                let holder = tokio::task::spawn_blocking(move || {
                    let _submission = submission.lock().unwrap();
                    locked.send(()).unwrap();
                    let _ = unlock.recv_timeout(Duration::from_secs(3));
                });
                acquired.await.unwrap();
                resume.send(()).unwrap();
                submission_wait.await.unwrap();
                assert!(listener.revocation.try_write().is_ok());
                assert_eq!(
                    write.lock().unwrap().as_ref().unwrap().frame.accepted,
                    cutoff
                );
                if superseded {
                    assert!(matches!(
                        mac.resize(&fixture, newest, WifiResizeFixture::Committed)
                            .await,
                        ResizeResult::Committed { .. }
                    ));
                }
                release.send(()).unwrap();
                holder.await.unwrap();

                if superseded {
                    assert_eq!(served.await.unwrap(), Err(WireError::Io));
                    assert_eq!(phone.next_observer_message().await, Err(WireError::Io));
                    assert_eq!(
                        write.lock().unwrap().as_ref().unwrap().frame.accepted,
                        cutoff
                    );
                } else {
                    assert_eq!(phone.next_observer_message().await, Ok(expected));
                    assert_eq!(
                        write.lock().unwrap().take().unwrap().frame.accepted,
                        frame.full_length
                    );
                    wait_until(|| fixture.cleanups() == [0]).await;
                    fixture.emit(target, b"fresh redraw");
                    expect_output(&mut phone, scope, 2, b"fresh redraw").await;
                    drop(phone);
                    assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                }
            })
            .await
            .expect("geometry reply did not settle after submission contention");
        }
    }

    #[tokio::test]
    async fn w4_observer_output_producer_handoff() {
        #[derive(Clone, Copy)]
        enum Retirement {
            Overflow,
            Producer(FixtureRead),
            Transport,
        }

        for geometry in [false, true] {
            for cutoff in [0, 1, 3] {
                for retirement in [
                    Retirement::Overflow,
                    Retirement::Producer(FixtureRead::Eof),
                    Retirement::Producer(FixtureRead::Error),
                    Retirement::Transport,
                ] {
                    timeout(Duration::from_secs(8), async {
                        let (fixture, _temp) = Fixture::new()
                            .with_writer(|_| panic!("retirement submitted input"))
                            .with_observer_publication()
                            .await;
                        let target = fixture.0.target;
                        let runtime = Uuid::from_bytes(target.runtime_id);
                        let writer = fixture.0.writer.as_ref().unwrap();
                        let mac_view = fixture.mac_view(target);
                        let PausedObserver {
                            mut phone,
                            served,
                            write,
                            ..
                        } = paused_observer(&fixture).await;
                        let scope = attach_phone(&mut phone, target).await;
                        let ObserverMessage::ControlGranted { grant } = exchange(
                            &mut phone,
                            ObserverMessage::RequestControl { target, scope },
                        )
                        .await
                        else {
                            panic!("phone writer grant missing");
                        };
                        assert!(!writer.wifi_writer_fixture_unowned(runtime));
                        let (parked, resume) = pause_reply(&write, cutoff);
                        let expected = if geometry {
                            let size = TerminalSize { cols: 90, rows: 27 };
                            let mut mac = MacResize::acquire(&fixture).await;
                            assert!(matches!(
                                mac.resize(&fixture, size, WifiResizeFixture::Committed)
                                    .await,
                                ResizeResult::Committed { .. }
                            ));
                            ObserverMessage::ViewGeometry {
                                scope,
                                sequence: 1,
                                cols: size.cols,
                                rows: size.rows,
                            }
                        } else {
                            let bytes = b"observer output".to_vec();
                            fixture.emit(target, &bytes);
                            assert_eq!(mac_view.1.try_recv().unwrap(), bytes);
                            ObserverMessage::TerminalOutput {
                                scope,
                                sequence: 1,
                                bytes,
                            }
                        };
                        let frame = parked.await.unwrap();
                        assert_eq!(frame.kind, Some(std::mem::discriminant(&expected)));
                        assert_eq!(frame.accepted, cutoff);
                        assert!(cutoff < frame.full_length);

                        let mut resume = Some(resume);
                        let reason = match retirement {
                            Retirement::Overflow => {
                                let views = fixture.0.views.lock().unwrap();
                                let producer = &views.phone[&usize::from(geometry)];
                                for _ in 0..=MAX_VIEW_OUTPUT_CHUNKS {
                                    producer.send(b"queued".to_vec()).unwrap();
                                }
                                Some(ObserverStatus::Overflow)
                            }
                            Retirement::Producer(read) => {
                                *fixture.0.phone_read.lock().unwrap() = read;
                                Some(ObserverStatus::Unavailable)
                            }
                            Retirement::Transport => {
                                drop(resume.take());
                                None
                            }
                        };
                        let cleanups = if geometry { &[0, 1][..] } else { &[0][..] };
                        if let Some(reason) = reason.filter(|_| cutoff == 0) {
                            assert_eq!(
                                phone.next_observer_message().await,
                                Ok(status(Some(scope), reason))
                            );
                            assert!(!served.is_finished());
                            assert_eq!(write.lock().unwrap().take().unwrap().frame.accepted, 0);
                            assert!(writer.wifi_writer_fixture_unowned(runtime));
                            wait_until(|| fixture.cleanups() == cleanups).await;
                            *fixture.0.phone_read.lock().unwrap() = FixtureRead::Live;
                            let ObserverMessage::ViewAttached {
                                target: attached,
                                scope: reattached,
                                cols,
                                rows,
                            } = exchange(&mut phone, ObserverMessage::AttachObserver { target })
                                .await
                            else {
                                panic!("phone could not reattach on the same connection");
                            };
                            assert_eq!(attached, target);
                            assert_ne!(reattached, scope);
                            assert_eq!(
                                TerminalSize { cols, rows },
                                fixture.0.committed_grid.lock().unwrap().size
                            );
                            assert_eq!(
                                exchange(&mut phone, ObserverMessage::RenewControl { grant }).await,
                                ObserverMessage::ControlDenied { target, scope }
                            );
                            fixture.emit(target, b"fresh redraw");
                            expect_output(&mut phone, reattached, 1, b"fresh redraw").await;
                            assert_eq!(mac_view.1.try_recv().unwrap(), b"fresh redraw");
                            drop(phone);
                            assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                        } else {
                            assert_eq!(served.await.unwrap(), Err(WireError::Io));
                            assert_eq!(
                                write.lock().unwrap().as_ref().unwrap().frame.accepted,
                                cutoff
                            );
                            let error = if cutoff == 0 {
                                WireError::Closed
                            } else {
                                WireError::Io
                            };
                            assert_eq!(phone.next_observer_message().await, Err(error));
                            assert!(writer.wifi_writer_fixture_unowned(runtime));
                            wait_until(|| fixture.cleanups() == cleanups).await;
                            fixture.emit(target, b"Mac continues");
                            assert_eq!(mac_view.1.try_recv().unwrap(), b"Mac continues");
                        }
                        drop(resume);
                    })
                    .await
                    .expect("pending observer frame did not settle");
                }
            }
        }
    }

    #[tokio::test]
    async fn w4_observer_initial_attach_handoff() {
        #[derive(Clone, Copy)]
        enum Retirement {
            Producer(FixtureRead),
            Overflow,
            PeerEof,
            Revoking,
        }

        for cutoff in [0, 3] {
            for retirement in [
                Retirement::Producer(FixtureRead::Eof),
                Retirement::Producer(FixtureRead::Error),
                Retirement::Overflow,
                Retirement::PeerEof,
                Retirement::Revoking,
            ] {
                timeout(Duration::from_secs(8), async {
                    let (fixture, _temp) = Fixture::new().with_observer_publication().await;
                    let target = fixture.0.target;
                    let mac = fixture.mac_view(target);
                    let PausedObserver {
                        mut phone,
                        served,
                        write,
                        #[cfg(target_os = "macos")]
                        witnesses,
                        ..
                    } = paused_observer(&fixture).await;
                    let (parked, resume) = pause_reply(&write, cutoff);
                    phone
                        .send_observer(ObserverMessage::AttachObserver { target })
                        .await
                        .unwrap();
                    let PausedFrame {
                        accepted,
                        full_length,
                        ..
                    } = parked.await.unwrap();
                    assert_eq!(accepted, cutoff);
                    assert!(accepted < full_length);
                    assert!(fixture.0.views.lock().unwrap().phone.contains_key(&0));
                    let _revoke = if matches!(retirement, Retirement::Revoking) {
                        Some(fixture.0.listener.revocation.write().await)
                    } else {
                        None
                    };
                    let mut resume = Some(resume);
                    match retirement {
                        Retirement::Producer(read) => {
                            *fixture.0.phone_read.lock().unwrap() = read;
                        }
                        Retirement::Overflow => {
                            let views = fixture.0.views.lock().unwrap();
                            for _ in 0..=MAX_VIEW_OUTPUT_CHUNKS {
                                views.phone[&0].send(b"queued".to_vec()).unwrap();
                            }
                        }
                        Retirement::PeerEof => {
                            write.lock().unwrap().as_mut().unwrap().peer_eof = true;
                            resume.take().unwrap().send(()).unwrap();
                        }
                        Retirement::Revoking => resume.take().unwrap().send(()).unwrap(),
                    }
                    let recovered = cutoff == 0
                        && matches!(retirement, Retirement::Producer(_) | Retirement::Overflow);
                    if recovered {
                        let reason = if matches!(retirement, Retirement::Overflow) {
                            ObserverStatus::Overflow
                        } else {
                            ObserverStatus::Unavailable
                        };
                        assert_eq!(
                            phone.next_observer_message().await,
                            Ok(status(None, reason))
                        );
                        assert!(!served.is_finished());
                    } else {
                        let send_error = if matches!(retirement, Retirement::Revoking) {
                            WireError::Closed
                        } else {
                            WireError::Io
                        };
                        assert_eq!(served.await.unwrap(), Err(send_error));
                        let expected = if cutoff == 0 {
                            WireError::Closed
                        } else {
                            WireError::Io
                        };
                        assert_eq!(phone.next_observer_message().await, Err(expected));
                    }
                    drop(resume);
                    assert_eq!(write.lock().unwrap().take().unwrap().frame.accepted, cutoff);
                    wait_until(|| fixture.cleanups() == [0]).await;
                    if matches!(retirement, Retirement::Overflow) {
                        assert_eq!(
                            fixture.0.reads.load(Ordering::SeqCst),
                            MAX_VIEW_OUTPUT_CHUNKS + 1
                        );
                    }
                    #[cfg(target_os = "macos")]
                    assert!(witnesses.lock().unwrap().is_empty());
                    assert!(fixture.0.views.lock().unwrap().phone.is_empty());
                    fixture.emit(target, b"Mac still attached");
                    assert_eq!(mac.1.try_recv().unwrap(), b"Mac still attached");
                })
                .await
                .expect("retired initial attachment did not close the pending send");
            }
        }

        timeout(Duration::from_secs(8), async {
            let (fixture, _temp) = Fixture::new().with_observer_publication().await;
            let target = fixture.0.target;
            let runtime = Uuid::from_bytes(target.runtime_id);
            let (engine, _) = fixture.0.observer_publication.as_ref().unwrap();
            let PausedObserver {
                mut phone,
                served,
                write,
                #[cfg(target_os = "macos")]
                witnesses,
                ..
            } = paused_observer(&fixture).await;
            let (parked, resume) = pause_reply(&write, 3);
            phone
                .send_observer(ObserverMessage::AttachObserver { target })
                .await
                .unwrap();
            let PausedFrame {
                accepted,
                full_length,
                ..
            } = parked.await.unwrap();
            assert!(accepted > 2 && accepted < full_length);
            #[cfg(target_os = "macos")]
            assert!(witnesses.lock().unwrap().is_empty());
            let redraw = fixture.clone();
            write.lock().unwrap().as_mut().unwrap().before_probe =
                Some(Box::new(move || redraw.emit(target, b"read-only redraw")));
            resume.send(()).unwrap();
            let ObserverMessage::ViewAttached {
                target: attached,
                scope,
                cols,
                rows,
            } = phone.next_observer_message().await.unwrap()
            else {
                panic!("live producer did not publish ViewAttached");
            };
            assert_eq!(attached, target);
            assert_eq!(TerminalSize { cols, rows }, GRID);
            assert_eq!(
                write.lock().unwrap().take().unwrap().frame.accepted,
                full_length
            );
            #[cfg(target_os = "macos")]
            assert_eq!(*witnesses.lock().unwrap(), [scope]);
            assert!(engine.wifi_writer_fixture_unowned(runtime));
            expect_output(&mut phone, scope, 1, b"read-only redraw").await;
            #[cfg(target_os = "macos")]
            assert_eq!(*witnesses.lock().unwrap(), [scope]);
            drop(phone);
            assert_eq!(served.await.unwrap(), Err(WireError::Closed));
            wait_until(|| fixture.cleanups() == [0]).await;
        })
        .await
        .expect("live initial View or its redraw did not publish");
    }

    #[tokio::test]
    async fn w4_observer_initial_attach_checks_pty_on_resumed_write() {
        for cutoff in [0, 3] {
            for read in [
                FixtureRead::Eof,
                FixtureRead::BufferedEof,
                FixtureRead::Error,
            ] {
                timeout(Duration::from_secs(8), async {
                    let (fixture, _temp) = Fixture::new().with_observer_publication().await;
                    let target = fixture.0.target;
                    let PausedObserver {
                        mut phone,
                        served,
                        write,
                        #[cfg(target_os = "macos")]
                        witnesses,
                        ..
                    } = paused_observer(&fixture).await;
                    let (parked, resume) = pause_reply(&write, cutoff);
                    phone
                        .send_observer(ObserverMessage::AttachObserver { target })
                        .await
                        .unwrap();
                    let frame = parked.await.unwrap();
                    assert_eq!(frame.accepted, cutoff);
                    assert!(cutoff < frame.full_length);

                    let pty = fixture.0.phone_read.clone();
                    write.lock().unwrap().as_mut().unwrap().before_probe =
                        Some(Box::new(move || *pty.lock().unwrap() = read));
                    resume.send(()).unwrap();
                    if cutoff == 0 {
                        assert_eq!(
                            phone.next_observer_message().await,
                            Ok(status(None, ObserverStatus::Unavailable))
                        );
                        assert!(!served.is_finished());
                        drop(phone);
                        assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                    } else {
                        assert_eq!(served.await.unwrap(), Err(WireError::Io));
                        assert_eq!(phone.next_observer_message().await, Err(WireError::Io));
                    }
                    let paused = write.lock().unwrap().take().unwrap();
                    assert!(paused.before_probe.is_none());
                    assert_eq!(paused.frame.accepted, cutoff);
                    #[cfg(target_os = "macos")]
                    assert!(witnesses.lock().unwrap().is_empty());
                    wait_until(|| fixture.cleanups() == [0]).await;
                })
                .await
                .expect("initial attach wrote after its PTY stopped");
            }
        }
    }

    #[tokio::test]
    async fn w4_observer_initial_attach_checks_pty_after_final_admission() {
        use crate::w4_review_gate::tests::assert_runtime_write_locked;

        for (cutoff, read) in [
            (3, FixtureRead::Live),
            (0, FixtureRead::Eof),
            (3, FixtureRead::BufferedEof),
        ] {
            timeout(Duration::from_secs(8), async {
                let (mut fixture, _temp) = Fixture::new().with_observer_publication().await;
                let review = fixture_gate();
                activate(&review, Uuid::new_v4(), Instant::now());
                Arc::get_mut(&mut fixture.0).unwrap().listener =
                    Arc::new(ListenerControl::new(Some(review.clone())));
                let target = fixture.0.target;
                let PausedObserver {
                    mut phone,
                    served,
                    write,
                    #[cfg(target_os = "macos")]
                    witnesses,
                    ..
                } = paused_observer(&fixture).await;
                let (parked, resume) = pause_reply(&write, cutoff);
                phone
                    .send_observer(ObserverMessage::AttachObserver { target })
                    .await
                    .unwrap();
                let frame = parked.await.unwrap();
                assert_eq!(frame.accepted, cutoff);
                assert!(cutoff < frame.full_length);
                #[cfg(target_os = "macos")]
                assert!(witnesses.lock().unwrap().is_empty());

                let source = fixture.clone();
                write.lock().unwrap().as_mut().unwrap().after_admission =
                    Some(Box::new(move || {
                        assert_runtime_write_locked(&review);
                        if matches!(read, FixtureRead::Live) {
                            source.emit(target, b"admitted redraw");
                        } else {
                            *source.0.phone_read.lock().unwrap() = read;
                        }
                    }));
                resume.send(()).unwrap();

                let accepted = if matches!(read, FixtureRead::Live) {
                    let ObserverMessage::ViewAttached {
                        target: attached,
                        scope,
                        cols,
                        rows,
                    } = phone.next_observer_message().await.unwrap()
                    else {
                        panic!("live PTY did not publish ViewAttached after final admission");
                    };
                    assert_eq!(attached, target);
                    assert_eq!(TerminalSize { cols, rows }, GRID);
                    expect_output(&mut phone, scope, 1, b"admitted redraw").await;
                    #[cfg(target_os = "macos")]
                    assert_eq!(*witnesses.lock().unwrap(), [scope]);
                    drop(phone);
                    assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                    frame.full_length
                } else {
                    if cutoff == 0 {
                        assert_eq!(
                            phone.next_observer_message().await,
                            Ok(status(None, ObserverStatus::Unavailable))
                        );
                        assert!(!served.is_finished());
                        drop(phone);
                        assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                    } else {
                        assert_eq!(served.await.unwrap(), Err(WireError::Io));
                        assert_eq!(phone.next_observer_message().await, Err(WireError::Io));
                    }
                    #[cfg(target_os = "macos")]
                    assert!(witnesses.lock().unwrap().is_empty());
                    cutoff
                };
                let paused = write.lock().unwrap().take().unwrap();
                assert!(paused.after_admission.is_none());
                assert_eq!(paused.frame.accepted, accepted);
                wait_until(|| fixture.cleanups() == [0]).await;
            })
            .await
            .expect("initial attach did not settle after the final PTY check");
        }
    }

    #[tokio::test]
    async fn w4_observer_initial_attach_rechecks_review_after_final_pty_probe() {
        use crate::w4_review_gate::tests::{assert_runtime_write_locked, fixture_gate_with_clock};

        static REVIEW_EXPIRED: AtomicBool = AtomicBool::new(false);

        for (cutoff, expire) in [(0, true), (3, true), (3, false)] {
            REVIEW_EXPIRED.store(false, Ordering::SeqCst);
            timeout(Duration::from_secs(8), async {
                let (mut fixture, _temp) = Fixture::new().with_observer_publication().await;
                let review = fixture_gate_with_clock(|sample| {
                    if REVIEW_EXPIRED.load(Ordering::SeqCst) {
                        sample + Duration::from_secs(31)
                    } else {
                        sample
                    }
                });
                activate(&review, Uuid::new_v4(), Instant::now());
                Arc::get_mut(&mut fixture.0).unwrap().listener =
                    Arc::new(ListenerControl::new(Some(review.clone())));
                let target = fixture.0.target;
                let PausedObserver {
                    mut phone,
                    served,
                    write,
                    #[cfg(target_os = "macos")]
                    witnesses,
                    ..
                } = paused_observer(&fixture).await;
                let (parked, resume) = pause_reply(&write, cutoff);
                phone
                    .send_observer(ObserverMessage::AttachObserver { target })
                    .await
                    .unwrap();
                let frame = parked.await.unwrap();
                assert_eq!(frame.accepted, cutoff);
                assert!(cutoff < frame.full_length);

                let pty = fixture.0.phone_read.clone();
                write.lock().unwrap().as_mut().unwrap().after_admission =
                    Some(Box::new(move || {
                        assert_runtime_write_locked(&review);
                        *pty.lock().unwrap() = FixtureRead::BeforeLiveRead(if expire {
                            || REVIEW_EXPIRED.store(true, Ordering::SeqCst)
                        } else {
                            || {}
                        });
                    }));
                resume.send(()).unwrap();

                let accepted = if expire {
                    assert_eq!(served.await.unwrap(), Err(WireError::Io));
                    let error = if cutoff == 0 {
                        WireError::Closed
                    } else {
                        WireError::Io
                    };
                    assert_eq!(phone.next_observer_message().await, Err(error));
                    #[cfg(target_os = "macos")]
                    assert!(witnesses.lock().unwrap().is_empty());
                    cutoff
                } else {
                    let ObserverMessage::ViewAttached {
                        target: attached,
                        #[cfg(target_os = "macos")]
                        scope,
                        cols,
                        rows,
                        ..
                    } = phone.next_observer_message().await.unwrap()
                    else {
                        panic!("current review did not publish ViewAttached after the PTY probe");
                    };
                    assert_eq!(attached, target);
                    assert_eq!(TerminalSize { cols, rows }, GRID);
                    #[cfg(target_os = "macos")]
                    assert_eq!(*witnesses.lock().unwrap(), [scope]);
                    drop(phone);
                    assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                    frame.full_length
                };
                let paused = write.lock().unwrap().take().unwrap();
                assert!(paused.after_admission.is_none());
                assert!(matches!(
                    *fixture.0.phone_read.lock().unwrap(),
                    FixtureRead::Live
                ));
                assert_eq!(paused.frame.accepted, accepted);
                wait_until(|| fixture.cleanups() == [0]).await;
            })
            .await
            .expect("initial attach did not settle after the PTY probe");
        }
    }

    #[tokio::test]
    async fn w4_observer_initial_attach_expires_during_write_admission() {
        timeout(Duration::from_secs(8), async {
            let (fixture, _temp) = Fixture::new().with_observer_publication().await;
            let target = fixture.0.target;
            let PausedObserver {
                mut phone,
                served,
                write,
                #[cfg(target_os = "macos")]
                witnesses,
                ..
            } = paused_observer(&fixture).await;
            let (parked, resume) = pause_reply(&write, 3);
            phone
                .send_observer(ObserverMessage::AttachObserver { target })
                .await
                .unwrap();
            let frame = parked.await.unwrap();
            assert_eq!(frame.accepted, 3);
            assert!(frame.accepted < frame.full_length);

            write.lock().unwrap().as_mut().unwrap().expire_during_probe = true;
            resume.send(()).unwrap();
            assert_eq!(served.await.unwrap(), Err(WireError::Timeout));
            assert_eq!(phone.next_observer_message().await, Err(WireError::Io));
            let paused = write.lock().unwrap().take().unwrap();
            assert!(!paused.expire_during_probe);
            assert_eq!(paused.frame.accepted, frame.accepted);
            #[cfg(target_os = "macos")]
            assert!(witnesses.lock().unwrap().is_empty());
        })
        .await
        .expect("initial attach did not close after expiring during write admission");
    }

    #[tokio::test]
    async fn w4_observer_slow_write_verification_leaves_mac_mutations_and_retirement_responsive() {
        use crate::w4_review_gate::tests::activate_with_verification;

        #[derive(Clone, Copy)]
        enum DuringVerification {
            Stop,
            Resize,
            Retire,
            Continue,
        }

        for action in [
            DuringVerification::Stop,
            DuringVerification::Resize,
            DuringVerification::Retire,
            DuringVerification::Continue,
        ] {
            timeout(Duration::from_secs(8), async {
                let (mut fixture, _temp) = Fixture::new().with_observer_publication().await;
                let gate = fixture_gate();
                let pause = Arc::new(Mutex::new(
                    None::<(oneshot::Sender<()>, fixture_channel::Receiver<()>)>,
                ));
                activate_with_verification(&gate, Uuid::new_v4(), Instant::now(), {
                    let pause = pause.clone();
                    move || {
                        let paused = pause.lock().unwrap().take();
                        if let Some((started, released)) = paused {
                            started.send(()).unwrap();
                            let _ = released.recv_timeout(Duration::from_secs(5));
                        }
                    }
                });
                let listener = Arc::new(ListenerControl::new(Some(gate)));
                Arc::get_mut(&mut fixture.0).unwrap().listener = listener.clone();
                let target = fixture.0.target;
                let (engine, catalog) = fixture.0.observer_publication.as_ref().unwrap();
                let mut mac = MacResize::acquire(&fixture).await;
                let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
                let mut connections =
                    Connections::new(pairing.clone(), listener.clone(), Some(fixture.clone()));
                let (phone_stream, stream) = duplex(256);
                let write = Arc::new(Mutex::new(None));
                let identity =
                    load_or_create_identity(&Identity(Slot::HostStatic, 1), Slot::HostStatic)
                        .unwrap();
                connections.start(PausedReplyStream { stream, write: write.clone() }, Arc::new(identity));
                let mut connections = Some(connections);
                let mut phone = fixture_phone(phone_stream, PinStatus::NeedsHostPin).await;
                approve_fixture_phone(&mut phone, &pairing).await;
                let (parked, resume) = pause_reply(&write, 3);
                phone.send_observer(ObserverMessage::AttachObserver { target }).await.unwrap();
                let frame = parked.await.unwrap();
                assert_eq!(frame.accepted, 3);
                assert!(frame.accepted < frame.full_length);
                let (started, verifying) = oneshot::channel();
                let (release, released) = fixture_channel::channel();
                *pause.lock().unwrap() = Some((started, released));
                resume.send(()).unwrap();
                verifying.await.unwrap();

                assert!(listener.submission.try_lock().is_ok());
                let deadline = Instant::now() + Duration::from_secs(2);
                timeout_at(deadline, async {
                    match action {
                        DuringVerification::Stop => {
                            let (stop, witness) = stop_fixture_identity(&fixture).await;
                            let admitted = engine.stops.admit().unwrap();
                            let dispatch = engine.arm_wifi_observer_stop_fixture(
                                catalog, stop, witness, &admitted, deadline,
                            ).await.unwrap().unwrap();
                            assert!(dispatch.abandon().await.unwrap());
                        }
                        DuringVerification::Resize => {
                            let size = TerminalSize { cols: 90, rows: 27 };
                            assert!(matches!(mac.resize(&fixture, size, WifiResizeFixture::Committed).await,
                                ResizeResult::Committed { .. }));
                        }
                        DuringVerification::Retire => {
                            drop(connections.take().unwrap());
                            assert_eq!(phone.next_observer_message().await, Err(WireError::Io));
                            wait_until(|| fixture.cleanups() == [0]).await;
                        }
                        DuringVerification::Continue => {}
                    }
                }).await.expect("Mac mutation or listener retirement waited for phone verification");
                release.send(()).unwrap();

                let accepted = match action {
                    DuringVerification::Stop | DuringVerification::Resize => {
                        assert_eq!(phone.next_observer_message().await, Err(WireError::Io));
                        frame.accepted
                    }
                    DuringVerification::Continue => {
                        assert!(matches!(phone.next_observer_message().await.unwrap(),
                            ObserverMessage::ViewAttached { target: attached, .. } if attached == target));
                        frame.full_length
                    }
                    DuringVerification::Retire => frame.accepted,
                };
                assert_eq!(write.lock().unwrap().as_ref().unwrap().frame.accepted, accepted);
            })
            .await
            .expect("phone write did not settle after verification");
        }
    }

    #[tokio::test]
    async fn w4_observer_initial_attach_rechecks_review_at_socket_write() {
        use crate::w4_review_gate::tests::{
            assert_runtime_write_locked, expire_active_fixture, renew,
        };

        enum ReviewChange {
            Retire,
            Expire,
            Renew,
            Current,
        }

        for (cutoff, change) in [
            (0, ReviewChange::Retire),
            (3, ReviewChange::Retire),
            (3, ReviewChange::Expire),
            (0, ReviewChange::Renew),
            (3, ReviewChange::Renew),
            (3, ReviewChange::Current),
        ] {
            timeout(Duration::from_secs(8), async {
                let (mut fixture, _temp) = Fixture::new().with_observer_publication().await;
                let review = fixture_gate();
                let review_id = Uuid::new_v4();
                let activated = Instant::now();
                activate(&review, review_id, activated);
                Arc::get_mut(&mut fixture.0).unwrap().listener =
                    Arc::new(ListenerControl::new(Some(review.clone())));
                let target = fixture.0.target;
                let PausedObserver {
                    mut phone,
                    served,
                    write,
                    #[cfg(target_os = "macos")]
                    witnesses,
                    ..
                } = paused_observer(&fixture).await;
                let (parked, resume) = pause_reply(&write, cutoff);
                phone
                    .send_observer(ObserverMessage::AttachObserver { target })
                    .await
                    .unwrap();
                let frame = parked.await.unwrap();
                assert_eq!(frame.accepted, cutoff);
                assert!(cutoff < frame.full_length);

                {
                    let mut write = write.lock().unwrap();
                    let pause = write.as_mut().unwrap();
                    match change {
                        ReviewChange::Retire => {
                            pause.before_probe = Some(Box::new(move || review.close(review_id)));
                        }
                        ReviewChange::Expire => {
                            pause.before_probe =
                                Some(Box::new(move || expire_active_fixture(&review)));
                        }
                        ReviewChange::Renew => {
                            pause.before_probe = Some(Box::new(move || {
                                renew(&review, review_id, activated + Duration::from_secs(1));
                            }));
                        }
                        ReviewChange::Current => {
                            pause.before_write =
                                Some(Box::new(move || assert_runtime_write_locked(&review)));
                        }
                    }
                }
                resume.send(()).unwrap();
                if matches!(change, ReviewChange::Renew | ReviewChange::Current) {
                    let ObserverMessage::ViewAttached {
                        target: attached,
                        scope,
                        ..
                    } = phone.next_observer_message().await.unwrap()
                    else {
                        panic!("current review did not publish ViewAttached");
                    };
                    assert_eq!(attached, target);
                    let pause = write.lock().unwrap().take().unwrap();
                    assert!(pause.before_write.is_none());
                    assert!(pause.before_probe.is_none());
                    assert_eq!(pause.frame.accepted, frame.full_length);
                    #[cfg(target_os = "macos")]
                    assert_eq!(*witnesses.lock().unwrap(), [scope]);
                    fixture.emit(target, b"live redraw");
                    expect_output(&mut phone, scope, 1, b"live redraw").await;
                    drop(phone);
                    assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                } else {
                    assert_eq!(served.await.unwrap(), Err(WireError::Io));
                    let error = if cutoff == 0 {
                        WireError::Closed
                    } else {
                        WireError::Io
                    };
                    assert_eq!(phone.next_observer_message().await, Err(error));
                    let pause = write.lock().unwrap().take().unwrap();
                    assert!(pause.before_probe.is_none());
                    assert_eq!(pause.frame.accepted, cutoff);
                    #[cfg(target_os = "macos")]
                    assert!(witnesses.lock().unwrap().is_empty());
                }
                wait_until(|| fixture.cleanups() == [0]).await;
            })
            .await
            .expect("initial attach did not settle after the final review check");
        }
    }

    #[tokio::test]
    async fn w4_control_grant_producer_handoff() {
        for renew in [false, true] {
            for cutoff in [0, 1, 3] {
                timeout(Duration::from_secs(8), async {
                    let (fixture, _temp) = Fixture::new()
                        .with_writer(|_| panic!("control grant submitted input"))
                        .with_observer_publication()
                        .await;
                    let target = fixture.0.target;
                    let runtime = Uuid::from_bytes(target.runtime_id);
                    let writer = fixture.0.writer.as_ref().unwrap();
                    let PausedObserver {
                        mut phone,
                        served,
                        write,
                        ..
                    } = paused_observer(&fixture).await;
                    let scope = attach_phone(&mut phone, target).await;
                    let acquire = ObserverMessage::RequestControl { target, scope };
                    let request = if renew {
                        let ObserverMessage::ControlGranted { grant } =
                            exchange(&mut phone, acquire).await
                        else {
                            panic!("initial phone writer grant missing");
                        };
                        ObserverMessage::RenewControl { grant }
                    } else {
                        acquire
                    };

                    let (parked, _resume) = pause_reply(&write, cutoff);
                    phone.send_observer(request).await.unwrap();
                    let frame = parked.await.unwrap();
                    assert_eq!(frame.accepted, cutoff);
                    assert!(cutoff < frame.full_length);
                    assert!(!writer.wifi_writer_fixture_unowned(runtime));

                    *fixture.0.phone_read.lock().unwrap() = FixtureRead::Eof;
                    if cutoff == 0 {
                        assert_eq!(
                            phone.next_observer_message().await,
                            Ok(status(Some(scope), ObserverStatus::Unavailable))
                        );
                        assert_eq!(
                            phone.next_observer_message().await,
                            Ok(ObserverMessage::ControlDenied { target, scope })
                        );
                        assert_eq!(write.lock().unwrap().take().unwrap().frame.accepted, 0);
                        assert!(writer.wifi_writer_fixture_unowned(runtime));
                        wait_until(|| fixture.cleanups() == [0]).await;
                        assert!(matches!(
                            exchange(
                                &mut phone,
                                ObserverMessage::ListManagedSessions { cursor: None }
                            )
                            .await,
                            ObserverMessage::SessionInventory { .. }
                        ));
                        *fixture.0.phone_read.lock().unwrap() = FixtureRead::Live;
                        let fresh = attach_phone(&mut phone, target).await;
                        assert_ne!(fresh, scope);
                        assert!(matches!(
                            exchange(
                                &mut phone,
                                ObserverMessage::RequestControl {
                                    target,
                                    scope: fresh,
                                }
                            )
                            .await,
                            ObserverMessage::ControlGranted { grant }
                                if grant.target == target && grant.scope == fresh
                        ));
                        drop(phone);
                        assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                        wait_until(|| fixture.cleanups() == [0, 1]).await;
                    } else {
                        assert_eq!(served.await.unwrap(), Err(WireError::Io));
                        assert_eq!(phone.next_observer_message().await, Err(WireError::Io));
                        assert_eq!(write.lock().unwrap().take().unwrap().frame.accepted, cutoff);
                        assert!(writer.wifi_writer_fixture_unowned(runtime));
                        wait_until(|| fixture.cleanups() == [0]).await;
                    }
                })
                .await
                .unwrap_or_else(|_| {
                    panic!("control handoff stalled (renew={renew}, bytes={cutoff})")
                });
            }
        }
    }

    #[tokio::test]
    async fn w4_control_grant_rechecks_review_at_socket_write() {
        use crate::w4_review_gate::tests::{assert_runtime_write_locked, expire_active_fixture};

        for (renew, expire) in [(false, true), (true, true), (false, false), (true, false)] {
            timeout(Duration::from_secs(8), async {
                let (mut fixture, _temp) = Fixture::new()
                    .with_writer(|_| panic!("control grant submitted input"))
                    .with_observer_publication()
                    .await;
                let review = fixture_gate();
                activate(&review, Uuid::new_v4(), Instant::now());
                Arc::get_mut(&mut fixture.0).unwrap().listener =
                    Arc::new(ListenerControl::new(Some(review.clone())));
                let PausedObserver {
                    mut phone,
                    served,
                    write,
                    ..
                } = paused_observer(&fixture).await;
                let target = fixture.0.target;
                let scope = attach_phone(&mut phone, target).await;
                let request = ObserverMessage::RequestControl { target, scope };
                let previous = if renew {
                    let ObserverMessage::ControlGranted { grant } =
                        exchange(&mut phone, request.clone()).await
                    else {
                        panic!("initial phone writer grant missing");
                    };
                    Some(grant)
                } else {
                    None
                };

                let (parked, resume) = pause_reply(&write, 3);
                phone
                    .send_observer(
                        previous.map_or(request, |grant| ObserverMessage::RenewControl { grant }),
                    )
                    .await
                    .unwrap();
                let frame = parked.await.unwrap();
                assert_eq!(frame.accepted, 3);
                assert!(frame.accepted < frame.full_length);
                {
                    let mut write = write.lock().unwrap();
                    let pause = write.as_mut().unwrap();
                    if expire {
                        pause.before_probe = Some(Box::new(move || expire_active_fixture(&review)));
                    } else {
                        pause.before_write =
                            Some(Box::new(move || assert_runtime_write_locked(&review)));
                    }
                }
                resume.send(()).unwrap();
                let reply = phone.next_observer_message().await;
                if expire {
                    assert_eq!(reply, Err(WireError::Io));
                    assert_eq!(served.await.unwrap(), Err(WireError::Io));
                    let pause = write.lock().unwrap().take().unwrap();
                    assert!(pause.before_probe.is_none());
                    assert_eq!(pause.frame.accepted, frame.accepted);
                } else {
                    let Ok(ObserverMessage::ControlGranted { grant }) = reply else {
                        panic!("current review did not publish the writer grant");
                    };
                    assert_eq!(grant.target, target);
                    assert_eq!(grant.scope, scope);
                    if let Some(previous) = previous {
                        assert_eq!(grant, previous);
                    }
                    let pause = write.lock().unwrap().take().unwrap();
                    assert!(pause.before_write.is_none());
                    assert_eq!(pause.frame.accepted, frame.full_length);
                    drop(phone);
                    assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                }
                wait_until(|| fixture.cleanups() == [0]).await;
            })
            .await
            .unwrap_or_else(|_| {
                panic!("control reply did not settle (renew={renew}, expire={expire})")
            });
        }
    }

    #[tokio::test]
    async fn w4_observer_initial_pty_liveness() {
        timeout(Duration::from_secs(8), async {
            let (fixture, _temp) = Fixture::new().with_observer_publication().await;
            let target = fixture.0.target;
            let mac = fixture.mac_view(target);
            let PausedObserver {
                mut phone,
                served,
                #[cfg(target_os = "macos")]
                witnesses,
                ..
            } = paused_observer(&fixture).await;

            for (index, read) in [
                FixtureRead::Eof,
                FixtureRead::BufferedEof,
                FixtureRead::Error,
            ]
            .into_iter()
            .enumerate()
            {
                *fixture.0.phone_read.lock().unwrap() = read;
                assert_eq!(
                    exchange(&mut phone, ObserverMessage::AttachObserver { target }).await,
                    status(None, ObserverStatus::Unavailable)
                );
                wait_until(|| fixture.cleanups().len() == index + 1).await;
                assert!(fixture.0.views.lock().unwrap().phone.is_empty());
                #[cfg(target_os = "macos")]
                assert!(witnesses.lock().unwrap().is_empty());
            }
            assert_eq!(fixture.0.reads.load(Ordering::SeqCst), 1);

            *fixture.0.phone_read.lock().unwrap() = FixtureRead::Live;
            let scope = attach_phone(&mut phone, target).await;
            assert_eq!(
                exchange(&mut phone, ObserverMessage::AttachObserver { target }).await,
                status(None, ObserverStatus::Busy)
            );
            fixture.emit(target, b"live redraw");
            expect_output(&mut phone, scope, 1, b"live redraw").await;
            assert_eq!(mac.1.try_recv().unwrap(), b"live redraw");
            #[cfg(target_os = "macos")]
            assert_eq!(*witnesses.lock().unwrap(), [scope]);
            drop(phone);
            assert_eq!(served.await.unwrap(), Err(WireError::Closed));
            wait_until(|| fixture.cleanups() == [0, 1, 2, 3]).await;
        })
        .await
        .expect("initial attach did not distinguish retired and live PTY producers");
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn w4_observer_peer_authority_before_write() {
        #[derive(Clone, Copy, Debug)]
        enum Data {
            Inventory,
            Output,
            Geometry,
        }
        #[derive(Clone, Copy, Debug)]
        enum AuthorityChange {
            Revoking,
            Revoked,
            ListenerRetired,
            Current,
        }
        use AuthorityChange::{Current, ListenerRetired, Revoked, Revoking};

        for data in [Data::Inventory, Data::Output, Data::Geometry] {
            for (cutoff, change) in [
                (0, Revoking),
                (3, Revoking),
                (3, Revoked),
                (3, ListenerRetired),
                (3, Current),
            ] {
                timeout(Duration::from_secs(8), async {
                    let (mut fixture, _temp) = Fixture::new().with_observer_publication().await;
                    let review = fixture_gate();
                    let review_id = Uuid::new_v4();
                    activate(&review, review_id, Instant::now());
                    Arc::get_mut(&mut fixture.0).unwrap().listener =
                        Arc::new(ListenerControl::new(Some(review.clone())));
                    let listener = &fixture.0.listener;
                    let target = fixture.0.target;
                    let PausedObserver {
                        mut phone,
                        served,
                        write,
                        pairing,
                        ..
                    } = paused_observer(&fixture).await;
                    let device = pairing.paired_phone().await.unwrap().unwrap();
                    let scope = match data {
                        Data::Inventory => None,
                        Data::Output | Data::Geometry => {
                            Some(attach_phone(&mut phone, target).await)
                        }
                    };
                    let (parked, resume) = pause_reply(&write, cutoff);
                    let expected = match data {
                        Data::Inventory => {
                            phone
                                .send_observer(ObserverMessage::ListManagedSessions {
                                    cursor: None,
                                })
                                .await
                                .unwrap();
                            ObserverMessage::SessionInventory {
                                rows: vec![ManagedSession {
                                    session_id: target.session_id,
                                    runtime_id: Some(target.runtime_id),
                                    provider: ManagedProvider::Codex,
                                    state: ManagedState::Running,
                                }],
                                next_cursor: None,
                            }
                        }
                        Data::Output => {
                            let bytes = b"observer output".to_vec();
                            fixture.emit(target, &bytes);
                            ObserverMessage::TerminalOutput {
                                scope: scope.unwrap(),
                                sequence: 1,
                                bytes,
                            }
                        }
                        Data::Geometry => {
                            let size = TerminalSize { cols: 90, rows: 27 };
                            let mut mac = MacResize::acquire(&fixture).await;
                            assert!(matches!(
                                mac.resize(&fixture, size, WifiResizeFixture::Committed)
                                    .await,
                                ResizeResult::Committed { .. }
                            ));
                            ObserverMessage::ViewGeometry {
                                scope: scope.unwrap(),
                                sequence: 1,
                                cols: size.cols,
                                rows: size.rows,
                            }
                        }
                    };
                    let PausedFrame {
                        accepted,
                        full_length,
                        kind,
                    } = parked.await.unwrap();
                    assert_eq!(kind, Some(std::mem::discriminant(&expected)));
                    assert_eq!(accepted, cutoff);
                    assert!(accepted < full_length);

                    let revocation = match change {
                        Revoking => Some(listener.revocation.write().await),
                        Revoked => {
                            let _revocation = listener.revocation.write().await;
                            assert_eq!(pairing.revoke(device).await.unwrap(), device);
                            None
                        }
                        ListenerRetired => {
                            review.close(review_id);
                            assert!(listener.admission() == RuntimeAdmission::Closed);
                            None
                        }
                        Current => None,
                    };
                    if matches!(change, Revoked) {
                        let _ = resume.send(());
                    } else {
                        resume.send(()).unwrap();
                    }
                    if matches!(change, Current) {
                        assert_eq!(phone.next_observer_message().await, Ok(expected));
                        assert_eq!(
                            write.lock().unwrap().take().unwrap().frame.accepted,
                            full_length
                        );
                        let _revocation = listener.revocation.write().await;
                        assert_eq!(pairing.revoke(device).await.unwrap(), device);
                        assert_eq!(phone.next_observer_message().await, Err(WireError::Closed));
                    } else {
                        let error = if cutoff == 0 {
                            WireError::Closed
                        } else {
                            WireError::Io
                        };
                        assert_eq!(phone.next_observer_message().await, Err(error));
                        assert_eq!(
                            write.lock().unwrap().as_ref().unwrap().frame.accepted,
                            cutoff
                        );
                    }
                    assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                    drop(revocation);
                })
                .await
                .unwrap_or_else(|_| {
                    panic!("{data:?} did not settle at byte {cutoff} with {change:?}")
                });
            }
        }

        timeout(Duration::from_secs(8), async {
            let (entered, submitted) = oneshot::channel();
            let entered = Mutex::new(Some(entered));
            let (resume, settle) = fixture_channel::channel();
            let settle = Mutex::new(settle);
            let (fixture, _temp) = Fixture::new()
                .with_writer(move |_| {
                    entered.lock().unwrap().take().unwrap().send(()).unwrap();
                    settle
                        .lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(3))?;
                    Ok("rs-input-accepted".into())
                })
                .with_observer_publication()
                .await;
            let PausedObserver {
                mut phone,
                served,
                pairing,
                ..
            } = paused_observer(&fixture).await;
            let target = fixture.0.target;
            let scope = attach_phone(&mut phone, target).await;
            let ObserverMessage::ControlGranted { grant } = exchange(
                &mut phone,
                ObserverMessage::RequestControl { target, scope },
            )
            .await
            else {
                panic!("phone writer grant missing");
            };
            phone
                .send_observer(ObserverMessage::TerminalInput {
                    grant,
                    sequence: 0,
                    action: TerminalAction::Scalar('x'),
                })
                .await
                .unwrap();
            submitted.await.unwrap();
            let mut revoking = std::pin::pin!(fixture.0.listener.revocation.write());
            tokio::select! {
                biased;
                _ = &mut revoking => panic!("revocation overtook admitted input"),
                _ = std::future::ready(()) => {}
            }
            resume.send(()).unwrap();
            let _revocation = revoking.await;
            assert_eq!(
                phone.next_observer_message().await,
                Ok(ObserverMessage::InputDisposition {
                    grant,
                    sequence: 0,
                    disposition: InputDisposition::Accepted,
                })
            );
            let device = pairing.paired_phone().await.unwrap().unwrap();
            assert_eq!(pairing.revoke(device).await.unwrap(), device);
            assert_eq!(phone.next_observer_message().await, Err(WireError::Closed));
            assert_eq!(served.await.unwrap(), Err(WireError::Closed));
        })
        .await
        .expect("admitted input did not settle during revocation");
    }

    #[tokio::test]
    async fn w4_observer_publication_fences_armed_stop() {
        let (fixture, _temp) = Fixture::new().with_observer_publication().await;
        let (engine, catalog) = fixture.0.observer_publication.as_ref().unwrap();
        let target = fixture.0.target;
        let runtime_id = Uuid::from_bytes(target.runtime_id);
        let (stop, witness) = stop_fixture_identity(&fixture).await;
        let deadline = Instant::now() + Duration::from_secs(8);
        let list = ObserverMessage::ListManagedSessions { cursor: None };
        let attach = ObserverMessage::AttachObserver { target };
        let (_live, retired) = watch::channel(());
        let mut inventory = publication_connection(retired.clone());
        let mut observer = publication_connection(retired);
        let assert_inventory = |reply, state, runtime_id| {
            assert_eq!(
                reply,
                ObserverMessage::SessionInventory {
                    rows: vec![ManagedSession {
                        session_id: target.session_id,
                        runtime_id,
                        provider: ManagedProvider::Codex,
                        state,
                    }],
                    next_cursor: None,
                }
            );
        };

        let page = fixture.inventory(None).await.unwrap();
        assert_eq!(page.rows[0].state, ManagedState::Running);
        assert!(!engine.wifi_runtime_lane_available(runtime_id));
        drop(page);
        assert!(engine.wifi_runtime_lane_available(runtime_id));

        assert_inventory(
            inventory
                .dispatch(&fixture, list.clone(), deadline)
                .await
                .unwrap(),
            ManagedState::Running,
            Some(target.runtime_id),
        );
        assert!(matches!(
            observer.dispatch(&fixture, attach.clone(), deadline).await.unwrap(),
            ObserverMessage::ViewAttached { target: attached, .. } if attached == target
        ));
        observer.view.take();

        let (sampled, publish) = engine.pause_wifi_publication(3);
        let admitted = engine.stops.admit().unwrap();
        let arm = async {
            sampled.wait().await;
            let lane = engine.hold_runtime_lane_fixture(runtime_id).await;
            let dispatch = catalog
                .arm_stop(stop, witness.clone(), &admitted, deadline)
                .await
                .unwrap()
                .unwrap();
            engine.resume_wifi_publication();
            publish.wait().await;
            (lane, dispatch)
        };
        let (page, view, (lane, dispatch)) = timeout_at(deadline, async {
            tokio::join!(
                inventory.dispatch(&fixture, list.clone(), deadline),
                observer.dispatch(&fixture, attach.clone(), deadline),
                arm,
            )
        })
        .await
        .unwrap();
        assert_inventory(page.unwrap(), ManagedState::Unavailable, None);
        assert_eq!(view.unwrap(), status(None, ObserverStatus::Unavailable));
        assert!(observer.view.is_none());
        assert_eq!(fixture.0.reads.load(Ordering::SeqCst), 0);

        drop(lane);
        assert_inventory(
            inventory
                .dispatch(&fixture, list.clone(), deadline)
                .await
                .unwrap(),
            ManagedState::Unavailable,
            None,
        );
        assert_eq!(
            observer
                .dispatch(&fixture, attach.clone(), deadline)
                .await
                .unwrap(),
            status(None, ObserverStatus::Unavailable),
        );
        assert!(dispatch.abandon().await.unwrap());
        assert_inventory(
            inventory
                .dispatch(&fixture, list.clone(), deadline)
                .await
                .unwrap(),
            ManagedState::Running,
            Some(target.runtime_id),
        );
        assert!(matches!(
            observer
                .dispatch(&fixture, attach.clone(), deadline)
                .await
                .unwrap(),
            ObserverMessage::ViewAttached { .. }
        ));
        observer.view.take();

        for (request, write_prefix, settle_before_resume) in [
            (list.clone(), false, false),
            (list.clone(), true, false),
            (list.clone(), false, true),
            (attach.clone(), false, false),
            (attach.clone(), true, false),
            (attach.clone(), false, true),
        ] {
            let deadline = Instant::now() + Duration::from_secs(8);
            timeout_at(deadline, async {
                let PausedObserver {
                    mut phone,
                    served,
                    write,
                    ..
                } = paused_observer(&fixture).await;
                assert_inventory(
                    exchange(&mut phone, list.clone()).await,
                    ManagedState::Running,
                    Some(target.runtime_id),
                );
                let (parked, resume) = pause_reply(&write, usize::from(write_prefix));

                let attachment_id = matches!(request, ObserverMessage::AttachObserver { .. })
                    .then(|| fixture.0.views.lock().unwrap().next_phone);
                phone.send_observer(request).await.unwrap();
                parked.await.unwrap();
                assert!(engine.wifi_runtime_lane_available(runtime_id));
                if let Some(attachment_id) = attachment_id {
                    assert!(
                        fixture
                            .0
                            .views
                            .lock()
                            .unwrap()
                            .phone
                            .contains_key(&attachment_id)
                    );
                }
                let pending = StopIdentity {
                    mutation_id: Uuid::new_v4(),
                    ..stop
                };
                let dispatch = engine
                    .arm_wifi_observer_stop_fixture(
                        catalog,
                        pending,
                        witness.clone(),
                        &admitted,
                        deadline,
                    )
                    .await
                    .unwrap()
                    .unwrap();
                let pending_dispatch = if settle_before_resume {
                    assert!(dispatch.abandon().await.unwrap());
                    None
                } else {
                    Some(dispatch)
                };
                let _ = resume.send(());
                let expected = if write_prefix {
                    WireError::Io
                } else {
                    WireError::Closed
                };
                assert_eq!(phone.next_observer_message().await, Err(expected));
                assert_eq!(served.await.unwrap(), Err(WireError::Io));
                if let Some(attachment_id) = attachment_id {
                    wait_until(|| fixture.cleanups().contains(&attachment_id)).await;
                }
                if let Some(dispatch) = pending_dispatch {
                    assert!(dispatch.abandon().await.unwrap());
                }
            })
            .await
            .expect("Stop did not fence the parked observer reply");
        }

        let stopped = StopIdentity {
            mutation_id: Uuid::new_v4(),
            ..stop
        };
        let deadline = Instant::now() + Duration::from_secs(8);
        let lane = engine.hold_runtime_lane_fixture(runtime_id).await;
        assert!(
            catalog
                .arm_stop(stopped, witness.clone(), &admitted, deadline)
                .await
                .unwrap()
                .unwrap()
                .dispatched()
                .wait_for_settlement(StopDisposition::Witnessed)
                .await
                .unwrap()
        );
        assert!(
            catalog
                .run(move |db, _| {
                    db.advance_stop(
                        stopped,
                        &witness,
                        StopDisposition::Witnessed,
                        StopDisposition::Stopped,
                    )
                })
                .await
                .unwrap()
        );
        drop(lane);
        assert_inventory(
            inventory.dispatch(&fixture, list, deadline).await.unwrap(),
            ManagedState::Exited,
            Some(target.runtime_id),
        );
        assert_eq!(
            observer.dispatch(&fixture, attach, deadline).await.unwrap(),
            status(None, ObserverStatus::Unavailable),
        );
        assert!(observer.view.is_none());
    }

    #[tokio::test]
    async fn w4_observer_publication_fences_resize() {
        let (fixture, _temp) = Fixture::new().with_observer_publication().await;
        let (engine, _) = fixture.0.observer_publication.as_ref().unwrap();
        let target = fixture.0.target;
        let (_live, retired) = watch::channel(());
        let mut connection = publication_connection(retired);
        let attached = connection
            .dispatch(
                &fixture,
                ObserverMessage::AttachObserver { target },
                Instant::now() + Duration::from_secs(2),
            )
            .await
            .unwrap();
        let ObserverMessage::ViewAttached { scope, .. } = attached else {
            panic!("expected initial View, got {attached:?}");
        };
        let resized = TerminalSize { cols: 90, rows: 27 };
        for (index, sizes) in [vec![resized], vec![GRID, resized]].into_iter().enumerate() {
            fixture.emit(target, b"old grid in flight");
            fixture.emit(target, b"old grid still queued");
            let output = &mut connection.view.as_mut().unwrap().grid.output;
            timeout(Duration::from_secs(1), wait_until(|| output.len() == 2))
                .await
                .unwrap();
            let old = output.try_recv().unwrap();
            assert_eq!(old.bytes, b"old grid in flight");
            assert_eq!(output.len(), 1);
            fixture
                .0
                .next_open_requires_runtime_fence
                .store(true, Ordering::SeqCst);
            let (sampled, publish) = engine.pause_wifi_publication(2);
            let resize = async {
                sampled.wait().await;
                for size in sizes {
                    fixture.commit_grid(size);
                    let committed = *fixture.0.committed_grid.lock().unwrap();
                    engine.commit_wifi_observer_grid_fixture(committed).await;
                }
                engine.resume_wifi_publication();
                publish.wait().await;
            };
            let (result, ()) = timeout(Duration::from_secs(4), async {
                tokio::join!(connection.output_messages(&fixture, Some(old)), resize)
            })
            .await
            .unwrap();
            let sequence = 2 * index as u64 + 1;
            assert_eq!(
                result.unwrap(),
                (
                    Some(ObserverMessage::ViewGeometry {
                        scope,
                        sequence,
                        cols: resized.cols,
                        rows: resized.rows,
                    }),
                    None
                )
            );
            assert!(engine.wifi_runtime_lane_available(Uuid::from_bytes(target.runtime_id)));
            timeout(
                Duration::from_secs(1),
                wait_until(|| fixture.cleanups().len() == index + 1),
            )
            .await
            .unwrap();
            fixture.emit(target, b"fresh redraw");
            let view = connection.view.as_mut().unwrap();
            assert_eq!(view.target, target);
            assert_eq!(view.scope, scope);
            let redraw = timeout(Duration::from_secs(1), view.grid.output.recv())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(redraw.committed.revision, if index == 0 { 1 } else { 3 });
            assert_eq!(
                connection
                    .output_messages(&fixture, Some(redraw))
                    .await
                    .unwrap(),
                (
                    None,
                    Some(ObserverMessage::TerminalOutput {
                        scope,
                        sequence: sequence + 1,
                        bytes: b"fresh redraw".to_vec(),
                    })
                )
            );
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn w4_observer_grid_replacement_retires_overflow_before_cleanup() {
        let (fixture, _temp) = Fixture::new()
            .with_writer(|_| panic!("retirement submitted input"))
            .with_observer_publication()
            .await;
        let target = fixture.0.target;
        let runtime = Uuid::from_bytes(target.runtime_id);
        let writer = fixture.0.writer.as_ref().unwrap();
        let (_live, retired) = watch::channel(());
        let mut connection = publication_connection(retired);
        let deadline = Instant::now() + Duration::from_secs(3);
        let ObserverMessage::ViewAttached { scope, .. } = connection
            .dispatch(
                &fixture,
                ObserverMessage::AttachObserver { target },
                deadline,
            )
            .await
            .unwrap()
        else {
            panic!("phone View missing");
        };
        assert!(matches!(
            connection
                .request_control(&fixture, target, scope, deadline)
                .await,
            ObserverMessage::ControlGranted { .. }
        ));
        assert!(!writer.wifi_writer_fixture_unowned(runtime));

        fixture.emit(target, b"old grid in flight");
        let grid = &mut connection.view.as_mut().unwrap().grid;
        let old = timeout(Duration::from_secs(1), grid.output.recv())
            .await
            .unwrap()
            .unwrap();
        let producer = Arc::downgrade(&grid.producer);
        let old_reader = fixture.0.views.lock().unwrap().phone[&0].clone();
        let resized = TerminalSize { cols: 90, rows: 27 };
        let mut mac = MacResize::acquire(&fixture).await;
        assert!(matches!(
            mac.resize(&fixture, resized, WifiResizeFixture::Committed)
                .await,
            ResizeResult::Committed { .. }
        ));

        let submission = fixture.0.listener.submission.clone();
        *fixture.0.after_redraw_proof.lock().unwrap() = Some(Box::new(move || {
            let _cleanup_fence = submission.lock().unwrap();
            let producer = producer.upgrade().unwrap();
            let mut producer = GridProducer::lock_live(&producer).unwrap();
            let mut buffer = [0; MAX_OUTPUT_BYTES];
            for _ in 0..MAX_VIEW_OUTPUT_CHUNKS {
                old_reader.send(b"queued old grid".to_vec()).unwrap();
                assert!(matches!(producer.read(&mut buffer), ProducerRead::Output));
            }
            old_reader.send(b"overflow".to_vec()).unwrap();
            assert!(matches!(producer.read(&mut buffer), ProducerRead::Retired));
            assert!(producer.overflowed);
            assert!(producer.source.is_some());
        }));

        assert_eq!(
            connection
                .output_messages(&fixture, Some(old))
                .await
                .unwrap(),
            (Some(status(Some(scope), ObserverStatus::Overflow)), None)
        );
        assert!(connection.view.is_none());
        assert!(writer.wifi_writer_fixture_unowned(runtime));
        timeout(
            Duration::from_secs(1),
            wait_until(|| fixture.cleanups().len() == 2),
        )
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn w4_observer_mismatched_client_pty_denies_view_and_output() {
        let fixture = Fixture::new();
        let target = fixture.0.target;
        let mac = fixture.mac_view(target);
        fixture.0.drift_after_open.store(true, Ordering::SeqCst);
        let (_live, retired) = watch::channel(());
        let mut connection = Connection {
            peer: ControlPeer {
                key: [0; 32],
                epoch: [0; 32],
            },
            retired,
            read_fence: None,
            continuation: None,
            view: None,
        };
        let reply = connection
            .dispatch(
                &fixture,
                ObserverMessage::AttachObserver { target },
                tokio::time::Instant::now() + Duration::from_secs(1),
            )
            .await
            .unwrap();
        assert_eq!(reply, status(None, ObserverStatus::Unavailable));
        assert!(connection.view.is_none());
        assert_eq!(fixture.cleanups(), [0]);
        assert_eq!(fixture.0.reads.load(Ordering::SeqCst), 0);

        fixture.0.wrong_client_pty.store(false, Ordering::SeqCst);
        let view = attach(&fixture, target, connection.retired.clone())
            .await
            .unwrap();
        let scope = view.scope;
        let generation = view.grid.generation;
        connection.view = Some(view);
        fixture.0.wrong_client_pty.store(true, Ordering::SeqCst);
        assert_eq!(
            connection
                .output_messages(
                    &fixture,
                    Some(GridOutput {
                        generation,
                        committed: INITIAL_GRID,
                        bytes: b"unverified redraw".to_vec(),
                    })
                )
                .await
                .unwrap(),
            (Some(status(Some(scope), ObserverStatus::Unavailable)), None)
        );
        assert!(connection.view.is_none());
        timeout(
            Duration::from_secs(1),
            wait_until(|| fixture.cleanups() == [0, 1]),
        )
        .await
        .unwrap();
        fixture.emit(target, b"Mac continues");
        assert_eq!(mac.1.try_recv().unwrap(), b"Mac continues");
    }

    #[tokio::test]
    async fn w4_observer_grid_discards_queued_old_bytes_before_same_view_redraw() {
        let fixture = Fixture::new();
        let target = fixture.0.target;
        let (_live, retired) = watch::channel(());
        let view = attach(&fixture, target, retired.clone()).await.unwrap();
        let scope = view.scope;
        let mut connection = Connection {
            peer: ControlPeer {
                key: [0; 32],
                epoch: [0; 32],
            },
            retired,
            read_fence: None,
            continuation: None,
            view: Some(view),
        };
        fixture.emit(target, b"old grid in flight");
        fixture.emit(target, b"old grid still queued");
        let grid = &mut connection.view.as_mut().unwrap().grid;
        timeout(
            Duration::from_secs(1),
            wait_until(|| grid.output.len() == 2),
        )
        .await
        .unwrap();
        let old_output = grid.output.try_recv().unwrap();
        assert_eq!(old_output.bytes, b"old grid in flight");
        assert_eq!(grid.output.len(), 1);
        fixture.commit_grid(TerminalSize { cols: 90, rows: 27 });
        let (geometry, bytes) = connection
            .output_messages(&fixture, Some(old_output))
            .await
            .unwrap();
        assert_eq!(
            geometry,
            Some(ObserverMessage::ViewGeometry {
                scope,
                sequence: 1,
                cols: 90,
                rows: 27
            })
        );
        assert!(bytes.is_none());
        timeout(
            Duration::from_secs(1),
            wait_until(|| fixture.cleanups() == [0]),
        )
        .await
        .unwrap();
        fixture.emit(target, b"new grid redraw");
        let grid = &mut connection.view.as_mut().unwrap().grid;
        let redraw = timeout(Duration::from_secs(1), grid.output.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(redraw.committed.revision, 1);
        assert_eq!(
            connection
                .output_messages(&fixture, Some(redraw))
                .await
                .unwrap(),
            (
                None,
                Some(ObserverMessage::TerminalOutput {
                    scope,
                    sequence: 2,
                    bytes: b"new grid redraw".to_vec()
                })
            )
        );
        let view = connection.view.as_ref().unwrap();
        assert_eq!(view.target, target);
        assert_eq!(
            view.client.master.lock().unwrap().get_size().unwrap(),
            pty_size(TerminalSize { cols: 90, rows: 27 })
        );
        assert!(view.grant.is_none());

        fixture.commit_grid(TerminalSize {
            cols: 100,
            rows: 31,
        });
        assert_eq!(
            connection
                .reconcile_geometry_message(&fixture)
                .await
                .unwrap(),
            Some(ObserverMessage::ViewGeometry {
                scope,
                sequence: 3,
                cols: 100,
                rows: 31
            })
        );
        let view = connection.view.as_ref().unwrap();
        assert_eq!(
            view.client.master.lock().unwrap().get_size().unwrap(),
            pty_size(TerminalSize {
                cols: 100,
                rows: 31
            })
        );
    }

    #[tokio::test]
    async fn w4_observer_grid_fences_unobserved_aba_at_same_size() {
        let fixture = Fixture::new();
        let target = fixture.0.target;
        let (_live, retired) = watch::channel(());
        let view = attach(&fixture, target, retired.clone()).await.unwrap();
        let scope = view.scope;
        let mut connection = Connection {
            peer: ControlPeer {
                key: [0; 32],
                epoch: [0; 32],
            },
            retired,
            read_fence: None,
            continuation: None,
            view: Some(view),
        };
        fixture.emit(target, b"old A bytes");
        fixture.commit_grid(TerminalSize { cols: 90, rows: 27 });
        fixture.emit(target, b"intermediate B bytes");
        fixture.commit_grid(GRID);

        let output = &mut connection.view.as_mut().unwrap().grid.output;
        timeout(Duration::from_secs(1), wait_until(|| output.len() == 2))
            .await
            .unwrap();
        let old = output.try_recv().unwrap();
        let intermediate = output.try_recv().unwrap();
        assert_eq!(old.committed.revision, 0);
        assert_eq!(
            connection
                .output_messages(&fixture, Some(old))
                .await
                .unwrap(),
            (
                Some(ObserverMessage::ViewGeometry {
                    scope,
                    sequence: 1,
                    cols: GRID.cols,
                    rows: GRID.rows,
                }),
                None,
            )
        );
        assert_eq!(
            connection
                .output_messages(&fixture, Some(intermediate))
                .await
                .unwrap(),
            (None, None)
        );
        timeout(
            Duration::from_secs(1),
            wait_until(|| fixture.cleanups() == [0]),
        )
        .await
        .unwrap();
        fixture.emit(target, b"new A redraw");
        let view = connection.view.as_mut().unwrap();
        assert_eq!(view.scope, scope);
        assert_eq!(view.target, target);
        assert_eq!(view.proof.committed.revision, 2);
        let redraw = timeout(Duration::from_secs(1), view.grid.output.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(redraw.committed.revision, 2);
        assert_eq!(
            connection
                .output_messages(&fixture, Some(redraw))
                .await
                .unwrap(),
            (
                None,
                Some(ObserverMessage::TerminalOutput {
                    scope,
                    sequence: 2,
                    bytes: b"new A redraw".to_vec(),
                })
            )
        );
    }

    #[tokio::test]
    async fn w4_control_retires_stale_client_after_writer_proof_resolution() {
        use crate::model::{Request, Response};

        timeout(Duration::from_secs(8), async {
            for (operation, change) in [
                ("request", "tty"),
                ("renew", "process"),
                ("input", "pane"),
                ("renew", "revision"),
                ("input", "overflow"),
            ] {
                let fixture = Fixture::new().with_writer(|_| panic!("stale client sent input"));
                let target = fixture.0.target;
                let mac = fixture.mac_view(target);
                let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
                let host = Arc::new(
                    load_or_create_identity(&Identity(Slot::HostStatic, 1), Slot::HostStatic)
                        .unwrap(),
                );
                let (mut phone, served) = connect(
                    &pairing,
                    &host,
                    Some(fixture.clone()),
                    PinStatus::NeedsHostPin,
                )
                .await;
                approve_fixture_phone(&mut phone, &pairing).await;
                let scope = attach_phone(&mut phone, target).await;
                let request = ObserverMessage::RequestControl { target, scope };
                let denied = ObserverMessage::ControlDenied { target, scope };
                let (message, expected) = if operation == "request" {
                    (request.clone(), denied.clone())
                } else {
                    let ObserverMessage::ControlGranted { grant } =
                        exchange(&mut phone, request.clone()).await
                    else {
                        panic!("phone writer grant missing");
                    };
                    if operation == "renew" {
                        (ObserverMessage::RenewControl { grant }, denied.clone())
                    } else {
                        (
                            ObserverMessage::TerminalInput {
                                grant,
                                sequence: 0,
                                action: TerminalAction::Scalar('x'),
                            },
                            ObserverMessage::InputDisposition {
                                grant,
                                sequence: 0,
                                disposition: InputDisposition::Rejected,
                            },
                        )
                    }
                };
                let changed = fixture.clone();
                *fixture.0.after_writer_binding.lock().unwrap() = Some(Box::pin(async move {
                    match change {
                        "tty" => changed.0.wrong_client_pty.store(true, Ordering::SeqCst),
                        "process" => {
                            changed.0.client_start.fetch_add(1, Ordering::SeqCst);
                        }
                        "pane" => changed.0.wrong_client_pane.store(true, Ordering::SeqCst),
                        "revision" => changed.commit_grid(GRID),
                        "overflow" => {
                            let output = changed.0.views.lock().unwrap().phone[&0].clone();
                            for _ in 0..=MAX_VIEW_OUTPUT_CHUNKS {
                                output.send(b"queued".to_vec()).unwrap();
                            }
                            wait_until(|| changed.cleanups() == [0]).await;
                        }
                        _ => unreachable!(),
                    }
                }));
                let reason = if change == "overflow" {
                    ObserverStatus::Overflow
                } else {
                    ObserverStatus::Unavailable
                };
                assert_eq!(
                    exchange(&mut phone, message).await,
                    status(Some(scope), reason)
                );
                assert_eq!(phone.next_observer_message().await, Ok(expected));
                assert_eq!(exchange(&mut phone, request).await, denied);
                wait_until(|| fixture.cleanups() == [0]).await;

                let engine = fixture.0.writer.as_ref().unwrap();
                let terminal = engine.wifi_terminal_view(&fixture.0.proof.terminal, Uuid::new_v4());
                assert!(matches!(
                    engine
                        .handle(Request::AcquireTerminal { terminal }, None)
                        .await
                        .unwrap(),
                    Response::TerminalControl { .. }
                ));
                fixture.emit(target, b"Mac continues");
                assert_eq!(mac.1.try_recv().unwrap(), b"Mac continues");
                drop(phone);
                assert_eq!(served.await.unwrap(), Err(WireError::Closed));
            }
        })
        .await
        .expect("stale writer attachment fixture timed out");
    }

    #[derive(Clone, Copy)]
    enum PublicationDrift {
        None,
        ClientPid,
        ClientTty,
        Session,
        Window,
        Pane,
        ServerBirth,
        ServerGeneration,
        Revision,
        EpochReadbackRevision,
        EpochReadbackServer,
        ReadbackRevision,
        AfterReadFence,
        LeaseExpired,
    }

    impl PublicationDrift {
        const CASES: [Self; 11] = [
            Self::None,
            Self::ClientPid,
            Self::ClientTty,
            Self::Session,
            Self::Window,
            Self::Pane,
            Self::ServerBirth,
            Self::ServerGeneration,
            Self::Revision,
            Self::ReadbackRevision,
            Self::AfterReadFence,
        ];
    }

    async fn writer_current_attachment_case(renew: bool, drift: PublicationDrift) {
        use crate::{
            model::{INPUT_LEASE_TTL, Request, Response},
            product_launch::ServiceProfiles,
        };

        let catalog = CatalogLane::start(
            || anyhow::bail!("Writer publication fixture has no catalog"),
            ServiceProfiles::new(None),
        );
        let mut fixture = Fixture::new();
        let state = Arc::get_mut(&mut fixture.0).unwrap();
        state.client_start.store(
            wifi_client_start(std::process::id()).unwrap() as usize,
            Ordering::SeqCst,
        );
        let grant_readback_drift = match (renew, drift) {
            (
                false,
                PublicationDrift::EpochReadbackRevision | PublicationDrift::EpochReadbackServer,
            ) => Some(0),
            (false, PublicationDrift::ReadbackRevision) => Some(1),
            _ => None,
        };
        if renew || grant_readback_drift.is_some() || matches!(drift, PublicationDrift::Revision) {
            state.proof.committed.revision = 1;
            state.proof.committed.intent = Some(ResizeIntent {
                epoch: ResizeEpoch {
                    agent: Uuid::new_v4(),
                    owner: Uuid::new_v4(),
                },
                id: Uuid::new_v4(),
            });
            *state.committed_grid.get_mut().unwrap() = state.proof.committed;
        }
        let server = state.proof.server;
        let committed = state.proof.committed;
        let grid = committed.size;
        let listener = state.listener.clone();
        let paused_sample = Arc::new(Mutex::new(None::<WriterBindingPause>));
        let sample_barrier = paused_sample.clone();
        let sample_drift = Arc::new(Mutex::new(PublicationDrift::None));
        let current = sample_drift.clone();
        let samples = Arc::new(AtomicUsize::new(0));
        let sample_count = samples.clone();
        let grant_reads = Arc::new(AtomicUsize::new(0));
        let grant_samples = grant_reads.clone();
        let engine = Arc::new(
            Engine::new("unused-tmux".into(), "unused-socket".into())
                .with_wifi_writer_fixture(&state.proof, |_| panic!("unexpected input"))
                .with_wifi_client_sample(Box::new(move |client, args| {
                    assert_eq!(&args[..2], ["list-clients", "-F"]);
                    assert!(
                        args[2].ends_with("|#{@rs_resize_intent}|#{window_width}|#{window_height}")
                    );
                    assert!(listener.submission.try_lock().is_ok());
                    sample_count.fetch_add(1, Ordering::SeqCst);
                    let pause = sample_barrier.lock().unwrap().take();
                    let current = current.clone();
                    let pid = client.pid;
                    let tty = client.tty.clone();
                    Box::pin(async move {
                        if let Some(pause) = pause {
                            pause.await;
                        }
                        let drift = *current.lock().unwrap();
                        let pid = pid + u32::from(matches!(drift, PublicationDrift::ClientPid));
                        let tty = if matches!(drift, PublicationDrift::ClientTty) {
                            std::path::Path::new("/fixture/wrong-pty")
                        } else {
                            tty.as_path()
                        };
                        let (session, window, pane, generation) = match drift {
                            PublicationDrift::Session => ("$7", "@4", "%5", server.token),
                            PublicationDrift::Window => ("$3", "@7", "%5", server.token),
                            PublicationDrift::Pane => ("$3", "@4", "%6", server.token),
                            PublicationDrift::ServerGeneration => ("$3", "@4", "%5", Uuid::nil()),
                            _ => ("$3", "@4", "%5", server.token),
                        };
                        let server_birth =
                            server.start + u64::from(matches!(drift, PublicationDrift::ServerBirth));
                        let revision = committed.revision
                            + u64::from(matches!(drift, PublicationDrift::Revision));
                        let marker = committed.intent.map_or_else(String::new, |intent| {
                            format!(
                                "{}:{}:{}:{revision}:{}:{}",
                                intent.epoch.agent,
                                intent.epoch.owner,
                                intent.id,
                                grid.cols,
                                grid.rows,
                            )
                        });
                        Ok(format!(
                            "{pid}|{}|{session}|{window}|{pane}|ignore-size|{}|{}|{generation}|{marker}|{}|{}\n",
                            tty.display(),
                            server.pid,
                            server_birth,
                            grid.cols,
                            grid.rows,
                        ))
                    })
                }))
                .with_wifi_grant_geometry_sample(move |committed, server| {
                    if Some(grant_samples.fetch_add(1, Ordering::SeqCst)) == grant_readback_drift {
                        if matches!(drift, PublicationDrift::EpochReadbackServer) {
                            server.start += 1;
                        } else {
                            committed.revision += 1;
                        }
                    }
                }),
        );
        state.writer_publication = Some(InstalledObserver {
            engine: engine.clone(),
            catalog,
            listener: Some(state.listener.clone()),
            #[cfg(target_os = "macos")]
            attachment_listener_generation: Uuid::new_v4(),
            #[cfg(target_os = "macos")]
            fixture: None,
        });
        state.writer = Some(engine.clone());

        let target = fixture.0.target;
        let runtime_id = Uuid::from_bytes(target.runtime_id);
        let (_lifetime, retired) = PeerLifetime::new(Some(&fixture.0.listener.submission));
        let view = attach(&fixture, target, retired.clone()).await.unwrap();
        let scope = view.scope;
        let retry = matches!(drift, PublicationDrift::AfterReadFence);
        let read_pending = Arc::new(AtomicBool::new(false));
        let read_fence = retry.then(|| {
            let (requests, mut fences) = mpsc::channel::<oneshot::Sender<()>>(1);
            let pending = read_pending.clone();
            let drift = sample_drift.clone();
            tokio::spawn(async move {
                while let Some(checked) = fences.recv().await {
                    if pending.swap(false, Ordering::SeqCst) {
                        *drift.lock().unwrap() = PublicationDrift::Pane;
                    }
                    let _ = checked.send(());
                }
            });
            let pending = read_pending.clone();
            ReadFence {
                requests,
                probe: Box::new(move || {
                    if pending.load(Ordering::SeqCst) {
                        ReadState::Data
                    } else {
                        ReadState::Idle
                    }
                }),
            }
        });
        let mut connection = Connection {
            peer: ControlPeer {
                key: [0; 32],
                epoch: [0; 32],
            },
            retired,
            read_fence,
            continuation: None,
            view: Some(view),
        };
        let clock = engine.fixture_clock();
        let started = std::time::Instant::now();
        *clock.lock().unwrap() = Some(started);
        let deadline = Instant::now() + Duration::from_secs(3);
        let request = ObserverMessage::RequestControl { target, scope };
        let denied = ObserverMessage::ControlDenied { target, scope };
        let (message, grant, token) = if renew {
            let ObserverMessage::ControlGranted { grant } = connection
                .dispatch(&fixture, request.clone(), deadline)
                .await
                .unwrap()
            else {
                panic!("initial phone writer grant missing");
            };
            let token = connection
                .view
                .as_ref()
                .unwrap()
                .grant
                .as_ref()
                .unwrap()
                .token();
            *clock.lock().unwrap() = Some(started + Duration::from_secs(1));
            let stale = ControlGrant {
                id: Uuid::new_v4().into_bytes(),
                ..grant
            };
            assert_eq!(
                connection
                    .dispatch(
                        &fixture,
                        ObserverMessage::RenewControl { grant: stale },
                        deadline
                    )
                    .await
                    .unwrap(),
                denied,
            );
            if matches!(drift, PublicationDrift::ReadbackRevision) {
                engine.advance_wifi_writer_fixture_revision();
            }
            (
                ObserverMessage::RenewControl { grant },
                Some(grant),
                Some(token),
            )
        } else {
            (request.clone(), None, None)
        };

        let epoch_server_drift = matches!(drift, PublicationDrift::EpochReadbackServer);
        let reply = if epoch_server_drift {
            let reply = connection.dispatch(&fixture, message, deadline).await;
            assert!(engine.wifi_writer_fixture_epoch().is_some());
            assert_eq!(grant_reads.load(Ordering::SeqCst), 1);
            reply
        } else {
            let (entered, at_sample) = oneshot::channel();
            let (resume, resumed) = oneshot::channel();
            *paused_sample.lock().unwrap() = Some(Box::pin(async move {
                entered.send(()).unwrap();
                resumed.await.unwrap();
            }));
            let dispatch = connection.dispatch(&fixture, message, deadline);
            tokio::pin!(dispatch);
            tokio::select! {
                reply = &mut dispatch => panic!("Control request completed before sampling: {reply:?}"),
                entered = at_sample => entered.expect("Publication sample dropped before entry"),
            }
            assert!(fixture.0.listener.submission.try_lock().is_ok());
            assert!(engine.wifi_writer_fixture_epoch().is_some());
            if let Some(token) = token {
                assert_eq!(
                    engine.wifi_writer_deadline(runtime_id, token),
                    Some(started + INPUT_LEASE_TTL),
                );
            } else {
                assert!(engine.wifi_writer_fixture_unowned(runtime_id));
            }
            if retry {
                read_pending.store(true, Ordering::SeqCst);
            } else if grant_readback_drift.is_some() {
                assert_eq!(grant_reads.load(Ordering::SeqCst), 2);
            } else if matches!(drift, PublicationDrift::LeaseExpired) {
                *clock.lock().unwrap() = Some(started + INPUT_LEASE_TTL);
            } else {
                *sample_drift.lock().unwrap() = drift;
            }
            resume.send(()).unwrap();
            dispatch.await
        };
        assert_eq!(
            samples.load(Ordering::SeqCst),
            usize::from(!epoch_server_drift) + usize::from(renew) + usize::from(retry),
        );

        let mac_terminal = engine.wifi_terminal_view(&fixture.0.proof.terminal, Uuid::new_v4());
        let mac_acquire = Request::AcquireTerminal {
            terminal: mac_terminal,
        };
        if matches!(drift, PublicationDrift::None) {
            let ObserverMessage::ControlGranted { grant: granted } = reply.unwrap() else {
                panic!("current attachment did not receive control");
            };
            let resulting_token = connection
                .view
                .as_ref()
                .unwrap()
                .grant
                .as_ref()
                .unwrap()
                .token();
            if let (Some(grant), Some(token)) = (grant, token) {
                assert_eq!(granted, grant);
                assert_eq!(resulting_token, token);
            }
            assert_eq!(
                engine.wifi_writer_deadline(runtime_id, resulting_token),
                Some(started + INPUT_LEASE_TTL + Duration::from_secs(u64::from(renew))),
            );
            assert_eq!(connection.retire_lost_attachment().unwrap(), None);
            assert_eq!(
                connection
                    .dispatch(&fixture, request, deadline)
                    .await
                    .unwrap(),
                denied
            );
            assert_eq!(samples.load(Ordering::SeqCst), 1 + usize::from(renew));
            assert!(engine.handle(mac_acquire, None).await.is_err());
        } else if matches!(drift, PublicationDrift::LeaseExpired) {
            assert_eq!(reply.unwrap(), denied);
            assert!(connection.view.as_ref().unwrap().grant.is_none());
            assert!(engine.wifi_writer_fixture_unowned(runtime_id));
            assert_eq!(connection.retire_lost_attachment().unwrap(), None);
        } else {
            assert_eq!(reply.unwrap(), denied);
            let view = connection.view.as_ref().unwrap();
            assert!(view.grant.is_none());
            view.client.verify_process().unwrap();
            view.client.verify_pty(view.proof.committed.size).unwrap();
            if let Some(token) = token {
                assert_eq!(engine.wifi_writer_deadline(runtime_id, token), None);
            }
            assert!(engine.wifi_writer_fixture_unowned(runtime_id));
            assert_eq!(
                connection.retire_lost_attachment().unwrap(),
                Some(status(Some(scope), ObserverStatus::Unavailable)),
            );
            assert!(connection.view.is_none());
            assert_eq!(
                connection
                    .dispatch(&fixture, request, deadline)
                    .await
                    .unwrap(),
                denied
            );
            assert!(matches!(
                engine.handle(mac_acquire, None).await.unwrap(),
                Response::TerminalControl { .. },
            ));
            *sample_drift.lock().unwrap() = PublicationDrift::None;
            let ObserverMessage::ViewAttached {
                scope: recovered, ..
            } = connection
                .dispatch(
                    &fixture,
                    ObserverMessage::AttachObserver { target },
                    deadline,
                )
                .await
                .unwrap()
            else {
                panic!("read-only reattachment failed after writer retirement");
            };
            assert_ne!(recovered, scope);
            assert!(connection.view.as_ref().unwrap().grant.is_none());
        }
    }

    #[tokio::test]
    async fn w4_writer_current_attachment_grant() {
        timeout(Duration::from_secs(8), async {
            for drift in PublicationDrift::CASES.into_iter().chain([
                PublicationDrift::EpochReadbackRevision,
                PublicationDrift::EpochReadbackServer,
            ]) {
                writer_current_attachment_case(false, drift).await;
            }
        })
        .await
        .expect("grant publication fixture timed out");
    }

    #[tokio::test]
    async fn w4_writer_current_attachment_renew() {
        timeout(Duration::from_secs(8), async {
            for drift in PublicationDrift::CASES
                .into_iter()
                .chain([PublicationDrift::LeaseExpired])
            {
                writer_current_attachment_case(true, drift).await;
            }
        })
        .await
        .expect("renewal publication fixture timed out");
    }

    #[tokio::test]
    async fn w4_control_peer_close_fences_buffered_and_authorizing_input() {
        timeout(Duration::from_secs(8), async {
            for wait_for_authorization in [false, true] {
                let effects = Arc::new(AtomicUsize::new(0));
                let sends = effects.clone();
                let fixture = Fixture::new().with_writer(move |_| {
                    sends.fetch_add(1, Ordering::SeqCst);
                    Ok("rs-input-accepted".into())
                });
                let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
                let host = Arc::new(
                    load_or_create_identity(&Identity(Slot::HostStatic, 1), Slot::HostStatic)
                        .unwrap(),
                );
                let (mut phone, served) = connect(
                    &pairing,
                    &host,
                    Some(fixture.clone()),
                    PinStatus::NeedsHostPin,
                )
                .await;
                approve_fixture_phone(&mut phone, &pairing).await;
                let target = fixture.0.target;
                let scope = attach_phone(&mut phone, target).await;
                let ObserverMessage::ControlGranted { grant } = exchange(
                    &mut phone,
                    ObserverMessage::RequestControl { target, scope },
                )
                .await
                else {
                    panic!("phone writer grant missing");
                };
                let calls = fixture.0.control_calls.load(Ordering::SeqCst);
                let gate = if wait_for_authorization {
                    Some(fixture.0.listener.revocation.write().await)
                } else {
                    None
                };
                phone
                    .send_observer(ObserverMessage::TerminalInput {
                        grant,
                        sequence: 0,
                        action: TerminalAction::Scalar('x'),
                    })
                    .await
                    .unwrap();
                if wait_for_authorization {
                    wait_until(|| fixture.0.control_calls.load(Ordering::SeqCst) > calls).await;
                }
                drop(phone);
                assert_eq!(served.await.unwrap(), Err(WireError::Closed));
                wait_until(|| fixture.cleanups() == [0]).await;
                drop(gate);
                assert_eq!(effects.load(Ordering::SeqCst), 0);
            }
        })
        .await
        .expect("peer close fixture timed out");
    }

    #[tokio::test]
    async fn w4_control_peer_close_fences_final_input_admission() {
        timeout(Duration::from_secs(8), async {
            let effects = Arc::new(AtomicUsize::new(0));
            let sends = effects.clone();
            let mut fixture = Fixture::new().with_writer(move |_| {
                sends.fetch_add(1, Ordering::SeqCst);
                Ok("rs-input-accepted".into())
            });
            let gate = fixture_gate();
            activate(&gate, Uuid::new_v4(), Instant::now());
            let listener = Arc::new(ListenerControl::new(Some(gate)));
            Arc::get_mut(&mut fixture.0).unwrap().listener = listener.clone();
            let host =
                load_or_create_identity(&Identity(Slot::HostStatic, 1), Slot::HostStatic).unwrap();
            let (pause_reader, pause) = oneshot::channel();
            let (reader_paused, paused) = oneshot::channel();
            let (resume_reader, resume) = oneshot::channel();
            let (phone_stream, host_stream) = duplex(256);
            let authority = fixture.clone();
            let served = tokio::spawn(async move {
                let stream = PeerTransport::new(host_stream);
                let probe = stream.admission_probe();
                let channel = Channel::handshake(stream, Role::Host, &host).await.unwrap();
                let serve = serve(
                    channel,
                    TrialConnectionId::from_bytes(Uuid::new_v4().into_bytes()).unwrap(),
                    probe,
                    Some(authority),
                    &listener,
                    || true,
                );
                tokio::pin!(serve);
                tokio::select! {
                    result = &mut serve => return result,
                    _ = pause => {}
                }
                reader_paused.send(()).unwrap();
                resume.await.unwrap();
                serve.await
            });
            let identity =
                load_or_create_identity(&Identity(Slot::PhoneStatic, 2), Slot::PhoneStatic)
                    .unwrap();
            let mut phone = Channel::handshake(phone_stream, Role::Phone, &identity)
                .await
                .unwrap();
            let target = fixture.0.target;
            let scope = attach_phone(&mut phone, target).await;
            let ObserverMessage::ControlGranted { grant } = exchange(
                &mut phone,
                ObserverMessage::RequestControl { target, scope },
            )
            .await
            else {
                panic!("phone writer grant missing");
            };
            let (entered, at_binding) = oneshot::channel();
            let (resume_binding, resume) = oneshot::channel();
            let (binding_done, done) = oneshot::channel();
            *fixture.0.before_writer_binding.lock().unwrap() = Some(Box::pin(async move {
                entered.send(()).unwrap();
                resume.await.unwrap();
                binding_done.send(()).unwrap();
            }));
            phone
                .send_observer(ObserverMessage::TerminalInput {
                    grant,
                    sequence: 0,
                    action: TerminalAction::Scalar('x'),
                })
                .await
                .unwrap();
            at_binding.await.unwrap();
            pause_reader.send(()).unwrap();
            paused.await.unwrap();
            drop(phone);
            resume_binding.send(()).unwrap();
            done.await.unwrap();
            let _settled = fixture.0.listener.revocation.write().await;
            assert_eq!(effects.load(Ordering::SeqCst), 0);
            resume_reader.send(()).unwrap();
            assert_eq!(served.await.unwrap(), Err(WireError::Closed));
            wait_until(|| fixture.cleanups() == [0]).await;
            assert_eq!(effects.load(Ordering::SeqCst), 0);
        })
        .await
        .expect("final peer admission fixture timed out");
    }

    #[tokio::test]
    async fn w4_control_admitted_input_keeps_its_definitive_disposition() {
        for (witness, disposition) in [
            ("rs-input-accepted", InputDisposition::Accepted),
            ("rs-input-rejected", InputDisposition::Rejected),
            ("rs-observer-changed", InputDisposition::Rejected),
        ] {
            let fixture = Fixture::new();
            let client_start = fixture.0.client_start.clone();
            let listener = fixture.0.listener.clone();
            let (watched, watch_peer) = tokio::sync::oneshot::channel();
            let (close_peer, close) = fixture_channel::channel();
            let (checked, check) = fixture_channel::channel();
            let retirement = tokio::task::spawn_blocking(move || {
                let (lifetime, retired) = ObserverLifetime::new(&listener);
                watched.send(retired.clone()).unwrap();
                close.recv_timeout(Duration::from_secs(1)).unwrap();
                assert!(listener.submission.try_lock().is_err());
                assert!(retired.has_changed().is_ok());
                checked.send(()).unwrap();
                drop(lifetime);
            });
            let retired = watch_peer.await.unwrap();
            let check = Mutex::new(check);
            let fixture = fixture.with_writer(move |_| {
                client_start.fetch_add(1, Ordering::SeqCst);
                close_peer.send(()).unwrap();
                check
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(1))
                    .unwrap();
                Ok(witness.into())
            });
            let target = fixture.0.target;
            let view = attach(&fixture, target, retired.clone()).await.unwrap();
            let scope = view.scope;
            let mut connection = Connection {
                peer: ControlPeer {
                    key: [0; 32],
                    epoch: [0; 32],
                },
                retired,
                read_fence: None,
                continuation: None,
                view: Some(view),
            };
            let deadline = Instant::now() + Duration::from_secs(1);
            let ObserverMessage::ControlGranted { grant } = connection
                .request_control(&fixture, target, scope, deadline)
                .await
            else {
                panic!("phone writer grant missing");
            };
            assert_eq!(
                connection
                    .terminal_input(&fixture, grant, 0, TerminalAction::Scalar('x'), deadline)
                    .await,
                ObserverMessage::InputDisposition {
                    grant,
                    sequence: 0,
                    disposition
                }
            );
            retirement.await.unwrap();
            assert!(connection.retired.has_changed().is_err());
            assert_eq!(
                connection
                    .view
                    .as_ref()
                    .unwrap()
                    .attachment_lost
                    .load(Ordering::Acquire),
                witness == "rs-observer-changed",
            );
            assert_eq!(
                connection
                    .terminal_input(&fixture, grant, 1, TerminalAction::Scalar('y'), deadline)
                    .await,
                ObserverMessage::InputDisposition {
                    grant,
                    sequence: 1,
                    disposition: InputDisposition::Rejected,
                }
            );
        }
    }

    #[tokio::test]
    async fn w4_control_slow_guest_verification_precedes_runtime_and_submission_locks() {
        use crate::w4_review_gate::tests::activate_with_verification;

        let gate = fixture_gate();
        let pause = Arc::new(Mutex::new(
            None::<(oneshot::Sender<()>, fixture_channel::Receiver<()>)>,
        ));
        activate_with_verification(&gate, Uuid::new_v4(), Instant::now(), {
            let pause = pause.clone();
            move || {
                let paused = pause.lock().unwrap().take();
                if let Some((started, released)) = paused {
                    started.send(()).unwrap();
                    let _ = released.recv_timeout(Duration::from_secs(5));
                }
            }
        });
        let mut fixture = Fixture::new().with_writer(|_| Ok("rs-input-accepted".into()));
        let listener = Arc::new(ListenerControl::new(Some(gate)));
        Arc::get_mut(&mut fixture.0).unwrap().listener = listener.clone();
        let (_lifetime, retired) = PeerLifetime::new(Some(&listener.submission));
        let target = fixture.0.target;
        let mut connection = publication_connection(retired.clone());
        let view = attach(&fixture, target, retired).await.unwrap();
        let scope = view.scope;
        let producer = view.grid.producer.clone();
        connection.view = Some(view);
        let deadline = Instant::now() + Duration::from_secs(3);
        let ObserverMessage::ControlGranted { grant } = connection
            .request_control(&fixture, target, scope, deadline)
            .await
        else {
            panic!("initial phone writer grant missing");
        };

        let (started, verifying) = oneshot::channel();
        let (release, released) = fixture_channel::channel();
        *pause.lock().unwrap() = Some((started, released));
        let check_locks = async {
            verifying.await.unwrap();
            assert!(listener.submission.try_lock().is_ok());
            assert!(producer.try_lock().is_ok());
            let engine = fixture.0.writer.as_ref().unwrap();
            assert!(engine.wifi_runtime_lane_available(Uuid::from_bytes(target.runtime_id)));
            release.send(()).unwrap();
        };
        let (reply, ()) = timeout(Duration::from_secs(3), async {
            tokio::join!(
                connection.terminal_input(
                    &fixture,
                    grant,
                    0,
                    TerminalAction::Scalar('x'),
                    deadline
                ),
                check_locks,
            )
        })
        .await
        .unwrap();
        assert_eq!(
            reply,
            ObserverMessage::InputDisposition {
                grant,
                sequence: 0,
                disposition: InputDisposition::Accepted,
            }
        );
    }

    #[tokio::test]
    async fn w4_control_rechecks_authority_after_final_disable_endpoint_check() {
        use crate::w4_review_gate::tests::{assert_runtime_write_locked, fixture_gate_with_clock};

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum Operation {
            Acquire,
            Renew,
            Input,
        }

        #[derive(Clone, Copy, PartialEq, Eq)]
        enum EndpointEvent {
            ReviewExpiry,
            PeerEof,
            RequestExpiry,
            Live,
        }

        static REVIEW_EXPIRED: AtomicBool = AtomicBool::new(false);

        for (operation, event) in [
            (Operation::Acquire, EndpointEvent::ReviewExpiry),
            (Operation::Acquire, EndpointEvent::PeerEof),
            (Operation::Renew, EndpointEvent::ReviewExpiry),
            (Operation::Renew, EndpointEvent::PeerEof),
            (Operation::Input, EndpointEvent::ReviewExpiry),
            (Operation::Input, EndpointEvent::PeerEof),
            (Operation::Input, EndpointEvent::RequestExpiry),
            (Operation::Input, EndpointEvent::Live),
        ] {
            REVIEW_EXPIRED.store(false, Ordering::SeqCst);
            let gate = fixture_gate_with_clock(|sample| {
                if REVIEW_EXPIRED.load(Ordering::SeqCst) {
                    sample + Duration::from_secs(31)
                } else {
                    sample
                }
            });
            activate(&gate, Uuid::new_v4(), Instant::now());
            let submissions = Arc::new(AtomicUsize::new(0));
            let submitted = submissions.clone();
            let submission_gate = gate.clone();
            let mut fixture = Fixture::new().with_writer(move |_| {
                assert_runtime_write_locked(&submission_gate);
                submitted.fetch_add(1, Ordering::SeqCst);
                REVIEW_EXPIRED.store(true, Ordering::SeqCst);
                Ok("rs-input-accepted".into())
            });
            Arc::get_mut(&mut fixture.0).unwrap().listener =
                Arc::new(ListenerControl::new(Some(gate.clone())));
            let listener = &fixture.0.listener;
            let (_lifetime, retired) = PeerLifetime::new(Some(&listener.submission));
            let target = fixture.0.target;
            let runtime = Uuid::from_bytes(target.runtime_id);
            let engine = fixture.0.writer.as_ref().unwrap();
            let view = attach(&fixture, target, retired.clone()).await.unwrap();
            let scope = view.scope;
            let mut connection = publication_connection(retired);
            connection.view = Some(view);
            let grant = if operation == Operation::Acquire {
                None
            } else {
                let ObserverMessage::ControlGranted { grant } = connection
                    .request_control(
                        &fixture,
                        target,
                        scope,
                        Instant::now() + Duration::from_secs(3),
                    )
                    .await
                else {
                    panic!("phone writer grant missing");
                };
                Some(grant)
            };

            let (phone, host) = duplex(64);
            let mut phone = Some(phone);
            let mut transport = PeerTransport::new(host);
            let probe = transport.admission_probe();
            poll_fn(|cx| {
                assert!(
                    Pin::new(&mut transport)
                        .poll_read(cx, &mut ReadBuf::new(&mut [0]))
                        .is_pending()
                );
                Poll::Ready(())
            })
            .await;
            let (requests, mut fences) = mpsc::channel::<oneshot::Sender<()>>(1);
            let reader = tokio::spawn(async move {
                while let Some(checked) = fences.recv().await {
                    checked.send(()).unwrap();
                }
            });
            connection.read_fence = Some(ReadFence {
                requests,
                probe: Box::new(probe),
            });

            let deadline = Instant::now()
                + Duration::from_secs(if event == EndpointEvent::RequestExpiry {
                    1
                } else {
                    3
                });
            let endpoint_checks = Arc::new(AtomicUsize::new(0));
            let checked = endpoint_checks.clone();
            let endpoint_gate = gate.clone();
            let final_check = if operation == Operation::Acquire {
                3
            } else {
                1
            };
            listener.before_submission_endpoint_check(move || {
                assert_runtime_write_locked(&endpoint_gate);
                if checked.fetch_add(1, Ordering::SeqCst) + 1 == final_check {
                    match event {
                        EndpointEvent::ReviewExpiry => REVIEW_EXPIRED.store(true, Ordering::SeqCst),
                        EndpointEvent::PeerEof => drop(phone.take().unwrap()),
                        EndpointEvent::RequestExpiry => {
                            std::thread::sleep(deadline.saturating_duration_since(Instant::now()));
                        }
                        EndpointEvent::Live => {}
                    }
                }
            });
            let denied = ObserverMessage::ControlDenied { target, scope };
            let accepted = event == EndpointEvent::Live;
            match operation {
                Operation::Acquire => {
                    assert_eq!(
                        connection
                            .request_control(&fixture, target, scope, deadline)
                            .await,
                        denied
                    );
                    assert!(engine.wifi_writer_fixture_epoch().is_some());
                }
                Operation::Renew => {
                    assert_eq!(
                        connection
                            .renew_control(&fixture, grant.unwrap(), deadline)
                            .await,
                        denied
                    );
                }
                Operation::Input => {
                    let grant = grant.unwrap();
                    assert_eq!(
                        connection
                            .terminal_input(
                                &fixture,
                                grant,
                                0,
                                TerminalAction::Scalar('x'),
                                deadline
                            )
                            .await,
                        ObserverMessage::InputDisposition {
                            grant,
                            sequence: 0,
                            disposition: if accepted {
                                InputDisposition::Accepted
                            } else {
                                InputDisposition::Rejected
                            },
                        }
                    );
                }
            }
            assert_eq!(endpoint_checks.load(Ordering::SeqCst), final_check);
            assert_eq!(submissions.load(Ordering::SeqCst), usize::from(accepted));
            assert_eq!(engine.wifi_writer_fixture_unowned(runtime), !accepted);
            assert!(connection.retired.has_changed().is_ok());
            assert_eq!(
                gate.snapshot(Instant::now()).active.is_none(),
                accepted || event == EndpointEvent::ReviewExpiry,
            );
            drop(connection);
            reader.await.unwrap();
            drop(transport);
        }
    }

    #[tokio::test]
    async fn w4_control_checks_peer_and_review_after_live_producer_contention() {
        use crate::w4_review_gate::tests::expire_active_fixture;

        for close_peer in [true, false] {
            let submissions = Arc::new(AtomicUsize::new(0));
            let submitted = submissions.clone();
            let mut fixture = Fixture::new().with_writer(move |_| {
                submitted.fetch_add(1, Ordering::SeqCst);
                Ok("rs-input-accepted".into())
            });
            let gate = fixture_gate();
            activate(&gate, Uuid::new_v4(), Instant::now());
            Arc::get_mut(&mut fixture.0).unwrap().listener =
                Arc::new(ListenerControl::new(Some(gate.clone())));
            let (_lifetime, retired) = PeerLifetime::new(Some(&fixture.0.listener.submission));
            let target = fixture.0.target;
            let view = attach(&fixture, target, retired.clone()).await.unwrap();
            let scope = view.scope;
            let mut connection = publication_connection(retired);
            connection.view = Some(view);
            let deadline = Instant::now() + Duration::from_secs(5);
            let ObserverMessage::ControlGranted { grant } = connection
                .request_control(&fixture, target, scope, deadline)
                .await
            else {
                panic!("phone writer grant missing");
            };
            let (phone, host) = duplex(64);
            let mut transport = PeerTransport::new(host);
            let probe = transport.admission_probe();
            poll_fn(|cx| {
                assert!(
                    Pin::new(&mut transport)
                        .poll_read(cx, &mut ReadBuf::new(&mut [0]))
                        .is_pending()
                );
                Poll::Ready(())
            })
            .await;
            let (requests, mut fences) = mpsc::channel::<oneshot::Sender<()>>(1);
            let reader = tokio::spawn(async move {
                while let Some(checked) = fences.recv().await {
                    checked.send(()).unwrap();
                }
            });
            connection.read_fence = Some(ReadFence {
                requests,
                probe: Box::new(probe),
            });
            assert_eq!(
                connection
                    .terminal_input(&fixture, grant, 0, TerminalAction::Scalar('x'), deadline)
                    .await,
                ObserverMessage::InputDisposition {
                    grant,
                    sequence: 0,
                    disposition: InputDisposition::Accepted,
                }
            );

            let grid = &connection.view.as_ref().unwrap().grid;
            let producer = grid.producer.clone();
            let held_producer = producer.clone();
            let (start, started) = fixture_channel::channel();
            let (held, holding) = fixture_channel::channel();
            let (acquiring, acquire) = fixture_channel::channel();
            let engine = fixture.0.writer.as_ref().unwrap().clone();
            let mac_runtime = Uuid::new_v4();
            assert_ne!(mac_runtime.into_bytes(), target.runtime_id);
            let mac_token = engine.fixture_local_lease(mac_runtime);
            let (release_mac, release) = fixture_channel::channel();
            let (mac_released, mac_done) = fixture_channel::channel();
            let runtime = tokio::runtime::Handle::current();
            let mac = tokio::task::spawn_blocking(move || {
                release.recv_timeout(Duration::from_secs(3)).unwrap();
                let response = runtime
                    .block_on(engine.handle(
                        crate::model::Request::Release {
                            runtime_id: mac_runtime,
                            token: mac_token,
                        },
                        None,
                    ))
                    .unwrap();
                assert!(matches!(response, crate::model::Response::Accepted {}));
                assert!(engine.wifi_writer_fixture_unowned(mac_runtime));
                mac_released.send(()).unwrap();
            });
            let change = tokio::task::spawn_blocking(move || {
                started.recv_timeout(Duration::from_secs(3)).unwrap();
                let mut producer = GridProducer::lock_live(&held_producer).unwrap();
                held.send(()).unwrap();
                acquire.recv_timeout(Duration::from_secs(3)).unwrap();
                release_mac.send(()).unwrap();
                mac_done
                    .recv_timeout(Duration::from_secs(3))
                    .expect("local lease release blocked behind another Runtime's phone producer");
                let phone = if close_peer {
                    drop(phone);
                    None
                } else {
                    expire_active_fixture(&gate);
                    Some(phone)
                };
                assert!(matches!(
                    producer.read(&mut [0; MAX_OUTPUT_BYTES]),
                    ProducerRead::Idle
                ));
                phone
            });
            *grid.before_writer_lock.lock().unwrap() = Some(Box::new(move || {
                start.send(()).unwrap();
                holding.recv_timeout(Duration::from_secs(3)).unwrap();
                assert!(matches!(producer.try_lock(), Err(TryLockError::WouldBlock)));
                acquiring.send(()).unwrap();
            }));

            assert_eq!(
                connection
                    .terminal_input(&fixture, grant, 1, TerminalAction::Scalar('y'), deadline)
                    .await,
                ObserverMessage::InputDisposition {
                    grant,
                    sequence: 1,
                    disposition: InputDisposition::Rejected,
                }
            );
            let _phone = change.await.unwrap();
            mac.await.unwrap();
            assert!(connection.view.as_ref().unwrap().grid.producer_live());
            assert_eq!(submissions.load(Ordering::SeqCst), 1);
            drop(connection);
            reader.await.unwrap();
        }
    }

    #[tokio::test]
    async fn w4_control_fences_retired_producer_before_input_submission() {
        for (read, status_reason) in [
            (Some(FixtureRead::Eof), ObserverStatus::Unavailable),
            (Some(FixtureRead::Error), ObserverStatus::Unavailable),
            (None, ObserverStatus::Overflow),
        ] {
            let submissions = Arc::new(AtomicUsize::new(0));
            let submitted = submissions.clone();
            let fixture = Fixture::new().with_writer(move |_| {
                submitted.fetch_add(1, Ordering::SeqCst);
                Ok("rs-input-accepted".into())
            });
            let (_lifetime, retired) = PeerLifetime::new(Some(&fixture.0.listener.submission));
            let target = fixture.0.target;
            let view = attach(&fixture, target, retired.clone()).await.unwrap();
            let scope = view.scope;
            let producer = view.grid.producer.clone();
            let mut connection = publication_connection(retired);
            connection.view = Some(view);
            let deadline = Instant::now() + Duration::from_secs(3);
            let ObserverMessage::ControlGranted { grant } = connection
                .request_control(&fixture, target, scope, deadline)
                .await
            else {
                panic!("phone writer grant missing");
            };
            assert_eq!(
                connection
                    .terminal_input(&fixture, grant, 0, TerminalAction::Scalar('x'), deadline)
                    .await,
                ObserverMessage::InputDisposition {
                    grant,
                    sequence: 0,
                    disposition: InputDisposition::Accepted,
                }
            );

            let reporting_fixture = fixture.clone();
            *connection
                .view
                .as_ref()
                .unwrap()
                .grid
                .before_writer_lock
                .lock()
                .unwrap() = Some(Box::new(move || {
                assert!(reporting_fixture.0.listener.submission.try_lock().is_err());
                let mut producer = producer.try_lock().unwrap();
                let mut buffer = [0; MAX_OUTPUT_BYTES];
                if let Some(read) = read {
                    *reporting_fixture.0.phone_read.lock().unwrap() = read;
                } else {
                    for _ in 0..MAX_VIEW_OUTPUT_CHUNKS {
                        reporting_fixture.emit(target, b"queued");
                        assert!(matches!(producer.read(&mut buffer), ProducerRead::Output));
                    }
                    reporting_fixture.emit(target, b"overflow");
                }
                assert!(matches!(producer.read(&mut buffer), ProducerRead::Retired));
                assert!(producer.source.is_some());
            }));

            assert_eq!(
                connection
                    .terminal_input(&fixture, grant, 1, TerminalAction::Scalar('y'), deadline)
                    .await,
                ObserverMessage::InputDisposition {
                    grant,
                    sequence: 1,
                    disposition: InputDisposition::Rejected,
                }
            );
            assert_eq!(submissions.load(Ordering::SeqCst), 1);
            assert!(connection.view.as_ref().unwrap().grant.is_none());
            assert_eq!(
                connection.retire_lost_attachment().unwrap(),
                Some(status(Some(scope), status_reason))
            );
            drop(connection);
            timeout(
                Duration::from_secs(2),
                wait_until(|| fixture.cleanups() == [0]),
            )
            .await
            .expect("retired producer was not cleaned up");
        }
    }

    #[tokio::test(flavor = "current_thread")]
    async fn w4_control_producer_retirement_waits_for_final_input_submission() {
        for (read, status_reason) in [
            (Some(FixtureRead::Eof), ObserverStatus::Unavailable),
            (Some(FixtureRead::Error), ObserverStatus::Unavailable),
            (None, ObserverStatus::Overflow),
        ] {
            let (submitting, submitted) = fixture_channel::channel();
            let (resume, wait) = fixture_channel::channel();
            let wait = Mutex::new(wait);
            let fixture = Fixture::new().with_writer(move |_| {
                submitting.send(())?;
                wait.lock().unwrap().recv_timeout(Duration::from_secs(3))?;
                Ok("rs-input-accepted".into())
            });
            let listener = &fixture.0.listener;
            let (_lifetime, retired) = PeerLifetime::new(Some(&listener.submission));
            let target = fixture.0.target;
            let view = attach(&fixture, target, retired.clone()).await.unwrap();
            let producer = view.grid.producer.clone();
            let scope = view.scope;
            let mut connection = Connection {
                peer: ControlPeer {
                    key: [0; 32],
                    epoch: [0; 32],
                },
                retired,
                read_fence: None,
                continuation: None,
                view: Some(view),
            };
            let deadline = Instant::now() + Duration::from_secs(4);
            let ObserverMessage::ControlGranted { grant } = connection
                .request_control(&fixture, target, scope, deadline)
                .await
            else {
                panic!("phone writer grant missing");
            };
            let view = connection.view.as_ref().unwrap();
            let grant_token = view.grant.as_ref().unwrap().token();
            let engine = fixture.0.writer.as_ref().unwrap();
            let runtime = Uuid::from_bytes(target.runtime_id);
            assert!(engine.wifi_writer_deadline(runtime, grant_token).is_some());
            let source = fixture.clone();
            let race = tokio::task::spawn_blocking(move || {
                submitted.recv_timeout(Duration::from_secs(2)).unwrap();
                if let Some(read) = read {
                    *source.0.phone_read.lock().unwrap() = read;
                } else {
                    for _ in 0..=MAX_VIEW_OUTPUT_CHUNKS {
                        source.emit(target, b"queued");
                    }
                }
                let fenced = matches!(producer.try_lock(), Err(TryLockError::WouldBlock));
                resume.send(()).unwrap();
                assert!(fenced, "producer retirement crossed writer submission");
            });

            assert_eq!(
                connection
                    .terminal_input(&fixture, grant, 0, TerminalAction::Scalar('x'), deadline)
                    .await,
                ObserverMessage::InputDisposition {
                    grant,
                    sequence: 0,
                    disposition: InputDisposition::Accepted,
                }
            );
            race.await.unwrap();
            timeout(
                Duration::from_secs(2),
                wait_until(|| fixture.cleanups() == [0]),
            )
            .await
            .expect("submitted input did not release producer retirement");
            let retired = if status_reason == ObserverStatus::Overflow {
                connection
                    .reconcile_geometry_message(&fixture)
                    .await
                    .unwrap()
            } else {
                let view = connection.view.as_mut().unwrap();
                let output = view.grid.output.recv().await;
                assert!(output.is_none());
                connection
                    .output_messages(&fixture, output)
                    .await
                    .unwrap()
                    .0
            };
            assert_eq!(retired, Some(status(Some(scope), status_reason)));
            assert!(connection.view.is_none());
            assert!(engine.wifi_writer_deadline(runtime, grant_token).is_none());
            assert_eq!(
                connection
                    .terminal_input(&fixture, grant, 1, TerminalAction::Scalar('y'), deadline)
                    .await,
                ObserverMessage::InputDisposition {
                    grant,
                    sequence: 1,
                    disposition: InputDisposition::Rejected,
                }
            );
        }
    }

    #[tokio::test]
    async fn w4_control_single_writer_no_replay() {
        use crate::model::{Request, Response};
        use std::time::Instant;

        timeout(Duration::from_secs(8), async {
            let effects = Arc::new(Mutex::new(Vec::new()));
            let seen = effects.clone();
            let fixture = Fixture::new().with_writer(move |args| {
                assert_eq!(&args[..4], ["if-shell", "-F", "-t", "%5"]);
                assert!(args[4].contains("pane_input_off"));
                assert!(args[6].contains("rs-input-rejected"));
                seen.lock().unwrap().push(args[5].to_owned());
                anyhow::bail!("guarded sender reply lost after delivery")
            });
            let engine = fixture.0.writer.as_ref().unwrap();
            let target = fixture.0.target;
            let runtime_id = Uuid::from_bytes(target.runtime_id);
            let mac = fixture.mac_view(target);
            let mac_terminal = engine.wifi_terminal_view(&fixture.0.proof.terminal, Uuid::new_v4());
            let acquire = || Request::AcquireTerminal {
                terminal: mac_terminal.clone(),
            };
            let release = |token| Request::Release { runtime_id, token };
            let renew = |token| Request::Renew { runtime_id, token };

            let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
            let host = Arc::new(
                load_or_create_identity(&Identity(Slot::HostStatic, 1), Slot::HostStatic).unwrap(),
            );
            let (mut phone, disconnected) = connect(
                &pairing,
                &host,
                Some(fixture.clone()),
                PinStatus::NeedsHostPin,
            )
            .await;
            approve_fixture_phone(&mut phone, &pairing).await;

            let scope = attach_phone(&mut phone, target).await;
            let request = ObserverMessage::RequestControl { target, scope };
            let denied = ObserverMessage::ControlDenied { target, scope };
            let Response::TerminalControl {
                token: mac_token, ..
            } = engine.handle(acquire(), None).await.unwrap()
            else {
                panic!("Mac writer grant missing");
            };
            assert_eq!(exchange(&mut phone, request.clone()).await, denied);
            engine.handle(release(mac_token), None).await.unwrap();

            let started = Instant::now();
            let clock = engine.fixture_clock();
            *clock.lock().unwrap() = Some(started);
            let ObserverMessage::ControlGranted { grant } =
                exchange(&mut phone, request.clone()).await
            else {
                panic!("phone writer grant missing");
            };
            assert!(engine.handle(acquire(), None).await.is_err());

            let stale = ControlGrant {
                id: Uuid::new_v4().into_bytes(),
                ..grant
            };
            assert_eq!(
                exchange(&mut phone, ObserverMessage::ReleaseControl { grant: stale }).await,
                denied
            );
            assert!(engine.handle(acquire(), None).await.is_err());
            assert_eq!(
                exchange(&mut phone, ObserverMessage::RenewControl { grant: stale }).await,
                denied
            );
            *clock.lock().unwrap() = Some(started + CONTROL_RENEW_INTERVAL);
            assert_eq!(
                exchange(&mut phone, ObserverMessage::RenewControl { grant }).await,
                ObserverMessage::ControlGranted { grant }
            );
            *clock.lock().unwrap() = Some(started + Duration::from_secs(16));
            assert!(engine.handle(acquire(), None).await.is_err());

            let wrong_epoch = ControlGrant {
                scope: ObserverScope {
                    epoch: Uuid::new_v4().into_bytes(),
                    ..scope
                },
                ..grant
            };
            let wrong_target = ControlGrant {
                target: ManagedTarget {
                    runtime_id: Uuid::new_v4().into_bytes(),
                    ..target
                },
                ..grant
            };
            let action = TerminalAction::Scalar('Ж');
            let input = |grant, sequence| ObserverMessage::TerminalInput {
                grant,
                sequence,
                action,
            };
            let disposition = |grant, sequence, disposition| ObserverMessage::InputDisposition {
                grant,
                sequence,
                disposition,
            };
            for (invalid, sequence) in [(wrong_epoch, 0), (wrong_target, 0), (stale, 0), (grant, 1)]
            {
                assert_eq!(
                    exchange(&mut phone, input(invalid, sequence)).await,
                    disposition(invalid, sequence, InputDisposition::Rejected)
                );
            }
            assert!(effects.lock().unwrap().is_empty());
            assert_eq!(
                exchange(&mut phone, input(grant, 0)).await,
                disposition(grant, 0, InputDisposition::Unknown)
            );
            for sequence in [0, 1] {
                assert_eq!(
                    exchange(&mut phone, input(grant, sequence)).await,
                    disposition(grant, sequence, InputDisposition::Rejected)
                );
            }
            let sent = "send-keys -H -t %5 d0 96 ; display-message -p -l -t %5 rs-input-accepted";
            assert_eq!(effects.lock().unwrap().as_slice(), [sent]);

            let Response::TerminalControl {
                token: mac_token, ..
            } = engine.handle(acquire(), None).await.unwrap()
            else {
                panic!("Mac writer could not acquire after uncertainty");
            };
            assert_eq!(
                exchange(&mut phone, ObserverMessage::ReleaseControl { grant }).await,
                denied
            );
            assert!(matches!(
                engine.handle(renew(mac_token), None).await.unwrap(),
                Response::Accepted {}
            ));
            engine.handle(release(mac_token), None).await.unwrap();

            let ObserverMessage::ControlGranted {
                grant: changed_proof,
            } = exchange(&mut phone, request.clone()).await
            else {
                panic!("phone could not obtain a fresh grant");
            };
            fixture.0.server_replaced.store(true, Ordering::SeqCst);
            assert_eq!(
                exchange(&mut phone, input(changed_proof, 0)).await,
                status(Some(scope), ObserverStatus::Unavailable)
            );
            assert_eq!(
                phone.next_observer_message().await.unwrap(),
                disposition(changed_proof, 0, InputDisposition::Rejected)
            );
            fixture.0.server_replaced.store(false, Ordering::SeqCst);
            assert_eq!(effects.lock().unwrap().as_slice(), [sent]);
            assert_eq!(exchange(&mut phone, request).await, denied);

            let replacement = attach_phone(&mut phone, target).await;
            assert_ne!(replacement, scope);
            let ObserverMessage::ControlGranted { grant: abandoned } = exchange(
                &mut phone,
                ObserverMessage::RequestControl {
                    target,
                    scope: replacement,
                },
            )
            .await
            else {
                panic!("phone could not reacquire after the target was proven again");
            };
            assert!(engine.handle(acquire(), None).await.is_err());
            drop(phone);
            assert_eq!(disconnected.await.unwrap(), Err(WireError::Closed));
            wait_until(|| fixture.cleanups() == [0, 1]).await;

            let Response::TerminalControl {
                token: mac_token, ..
            } = engine.handle(acquire(), None).await.unwrap()
            else {
                panic!("disconnect did not release the phone writer");
            };
            let (mut phone, reconnected) = connect(
                &pairing,
                &host,
                Some(fixture.clone()),
                PinStatus::PinnedMatch,
            )
            .await;
            assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
            let fresh = attach_phone(&mut phone, target).await;
            assert_ne!(fresh, scope);
            let delayed = ObserverMessage::TerminalInput {
                grant: abandoned,
                sequence: 0,
                action: TerminalAction::Key(OrdinaryKey::ArrowLeft),
            };
            assert_eq!(
                exchange(&mut phone, delayed).await,
                disposition(abandoned, 0, InputDisposition::Rejected)
            );
            assert_eq!(effects.lock().unwrap().as_slice(), [sent]);
            drop(phone);
            assert_eq!(reconnected.await.unwrap(), Err(WireError::Closed));
            wait_until(|| fixture.cleanups() == [0, 1, 2]).await;
            assert!(matches!(
                engine.handle(renew(mac_token), None).await.unwrap(),
                Response::Accepted {}
            ));
            fixture.emit(target, b"Mac still attached");
            assert_eq!(mac.1.try_recv().unwrap(), b"Mac still attached");
            assert_eq!(fixture.0.views.lock().unwrap().mac_cleanups, 0);
            assert!(
                fixture
                    .resolve(target)
                    .await
                    .unwrap()
                    .same_target(&fixture.0.proof)
            );
        })
        .await
        .expect("encrypted control fixture timed out");
    }

    #[tokio::test]
    async fn w4_control_sequences_input_after_revocation_check() {
        timeout(Duration::from_secs(8), async {
            let effects = Arc::new(AtomicUsize::new(0));
            let seen = effects.clone();
            let fixture = Fixture::new().with_writer(move |args| {
                let (hex, reply) = match seen.fetch_add(1, Ordering::SeqCst) {
                    0 => ("61", "rs-input-accepted"),
                    1 => ("62", "rs-input-rejected"),
                    _ => panic!("stale input reached the sender"),
                };
                assert!(args[5].starts_with(&format!("send-keys -H -t %5 {hex} ; ")));
                Ok(reply.into())
            });
            let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
            let host = Arc::new(
                load_or_create_identity(&Identity(Slot::HostStatic, 1), Slot::HostStatic).unwrap(),
            );
            let (mut phone, disconnected) = connect(
                &pairing,
                &host,
                Some(fixture.clone()),
                PinStatus::NeedsHostPin,
            )
            .await;
            approve_fixture_phone(&mut phone, &pairing).await;
            let target = fixture.0.target;
            let scope = attach_phone(&mut phone, target).await;
            let ObserverMessage::ControlGranted { grant } = exchange(
                &mut phone,
                ObserverMessage::RequestControl { target, scope },
            )
            .await
            else {
                panic!("phone writer grant missing");
            };
            let input = |sequence, scalar| ObserverMessage::TerminalInput {
                grant,
                sequence,
                action: TerminalAction::Scalar(scalar),
            };
            let disposition = |sequence, disposition| ObserverMessage::InputDisposition {
                grant,
                sequence,
                disposition,
            };

            let revoke = fixture.0.listener.revocation.write().await;
            let control_calls = fixture.0.control_calls.load(Ordering::SeqCst);
            let resolutions = fixture.0.resolutions.load(Ordering::SeqCst);
            phone.send_observer(input(0, 'a')).await.unwrap();
            wait_until(|| fixture.0.control_calls.load(Ordering::SeqCst) > control_calls).await;
            assert_eq!(fixture.0.resolutions.load(Ordering::SeqCst), resolutions);
            assert_eq!(effects.load(Ordering::SeqCst), 0);
            drop(revoke);
            assert_eq!(
                phone.next_observer_message().await.unwrap(),
                disposition(0, InputDisposition::Accepted)
            );
            for sequence in [0, 2] {
                assert_eq!(
                    exchange(&mut phone, input(sequence, 'a')).await,
                    disposition(sequence, InputDisposition::Rejected)
                );
            }
            assert_eq!(effects.load(Ordering::SeqCst), 1);
            assert_eq!(
                exchange(&mut phone, input(1, 'b')).await,
                disposition(1, InputDisposition::Rejected)
            );
            assert_eq!(effects.load(Ordering::SeqCst), 2);
            assert_eq!(
                exchange(&mut phone, input(1, 'b')).await,
                disposition(1, InputDisposition::Rejected)
            );
            drop(phone);
            assert_eq!(disconnected.await.unwrap(), Err(WireError::Closed));
        })
        .await
        .expect("encrypted sequence fixture timed out");
    }

    #[tokio::test]
    async fn w4_control_lost_disposition_releases_grant() {
        use crate::model::{INPUT_LEASE_TTL, Request, Response};

        timeout(Duration::from_secs(8), async {
            let effects = Arc::new(AtomicUsize::new(0));
            let seen = effects.clone();
            let fixture = Fixture::new().with_writer(move |args| {
                assert!(args[5].starts_with("send-keys -H -t %5 1b 5b 44 ; "));
                assert_eq!(seen.fetch_add(1, Ordering::SeqCst), 0);
                Ok("rs-input-accepted".into())
            });
            let engine = fixture.0.writer.as_ref().unwrap();
            let target = fixture.0.target;
            let mac = fixture.mac_view(target);
            let mac_terminal = engine.wifi_terminal_view(&fixture.0.proof.terminal, Uuid::new_v4());
            let acquire = || Request::AcquireTerminal {
                terminal: mac_terminal.clone(),
            };
            let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
            let host = Arc::new(
                load_or_create_identity(&Identity(Slot::HostStatic, 1), Slot::HostStatic).unwrap(),
            );
            let (mut phone, disconnected) = connect_buffered(
                &pairing,
                &host,
                Some(fixture.clone()),
                PinStatus::NeedsHostPin,
                64,
            )
            .await;
            approve_fixture_phone(&mut phone, &pairing).await;
            let scope = attach_phone(&mut phone, target).await;
            let request = ObserverMessage::RequestControl { target, scope };
            let clock = engine.fixture_clock();
            let started = std::time::Instant::now();
            *clock.lock().unwrap() = Some(started);
            let ObserverMessage::ControlGranted { grant: expired } =
                exchange(&mut phone, request.clone()).await
            else {
                panic!("initial phone writer grant missing");
            };
            *clock.lock().unwrap() = Some(started + INPUT_LEASE_TTL);
            assert_eq!(
                exchange(&mut phone, ObserverMessage::RenewControl { grant: expired }).await,
                ObserverMessage::ControlDenied { target, scope }
            );
            let ObserverMessage::ControlGranted { grant } = exchange(&mut phone, request).await
            else {
                panic!("phone writer grant missing");
            };
            assert_ne!(grant, expired);
            assert!(engine.handle(acquire(), None).await.is_err());

            let input = ObserverMessage::TerminalInput {
                grant,
                sequence: 0,
                action: TerminalAction::Key(OrdinaryKey::ArrowLeft),
            };
            phone.send_observer(input.clone()).await.unwrap();
            wait_until(|| effects.load(Ordering::SeqCst) == 1).await;
            drop(phone);
            assert!(matches!(
                disconnected.await.unwrap(),
                Err(WireError::Closed | WireError::Io)
            ));
            wait_until(|| fixture.cleanups() == [0]).await;
            let Response::TerminalControl { token, .. } =
                engine.handle(acquire(), None).await.unwrap()
            else {
                panic!("lost disposition did not release the phone writer");
            };
            engine
                .handle(
                    Request::Release {
                        runtime_id: mac_terminal.target.runtime_id,
                        token,
                    },
                    None,
                )
                .await
                .unwrap();

            let (mut phone, reconnected) = connect(
                &pairing,
                &host,
                Some(fixture.clone()),
                PinStatus::PinnedMatch,
            )
            .await;
            assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
            let fresh = attach_phone(&mut phone, target).await;
            assert_ne!(fresh, scope);
            assert!(matches!(
                exchange(
                    &mut phone,
                    ObserverMessage::RequestControl {
                        target,
                        scope: fresh
                    }
                )
                .await,
                ObserverMessage::ControlGranted { .. }
            ));
            assert_eq!(
                exchange(&mut phone, input).await,
                ObserverMessage::InputDisposition {
                    grant,
                    sequence: 0,
                    disposition: InputDisposition::Rejected,
                }
            );
            assert_eq!(effects.load(Ordering::SeqCst), 1);
            assert!(engine.handle(acquire(), None).await.is_err());
            pairing
                .revoke(pairing.paired_phone().await.unwrap().unwrap())
                .await
                .unwrap();
            assert_eq!(reconnected.await.unwrap(), Err(WireError::Closed));
            wait_until(|| fixture.cleanups() == [0, 1]).await;
            assert!(matches!(
                engine.handle(acquire(), None).await.unwrap(),
                Response::TerminalControl { .. }
            ));
            fixture.emit(target, b"Mac still attached");
            assert_eq!(mac.1.try_recv().unwrap(), b"Mac still attached");
        })
        .await
        .expect("encrypted disposition fixture timed out");
    }

    #[tokio::test]
    async fn w4_pairing_review_hold() {
        timeout(Duration::from_secs(8), async {
            let host = Arc::new(
                load_or_create_identity(&Identity(Slot::HostStatic, 1), Slot::HostStatic).unwrap(),
            );
            for gate in [None, Some(fixture_gate())] {
                let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
                let fixture = Fixture::new();
                let control = Arc::new(ListenerControl::new(gate.clone()));
                let mut connections =
                    Connections::new(pairing.clone(), control, Some(fixture.clone()));
                let (phone_stream, host_stream) = duplex(256);
                connections.start(host_stream, host.clone());
                let phone = PhoneConnection::over_test_stream(phone_stream, PhoneKeys::default());
                let mut observed = phone.subscribe();
                let fingerprint = {
                    let state = observed
                        .wait_for(|state| *state != ConnectionState::Connecting)
                        .await
                        .unwrap();
                    let ConnectionState::PairingPending { fingerprint, .. } = &*state else {
                        panic!("expected a pending fingerprint, got {state:?}");
                    };
                    fingerprint.clone()
                };
                phone.confirm_fingerprint(phone.id().clone()).await.unwrap();
                wait_until(|| pairing.status().phone_confirmed).await;
                pairing
                    .decide(pairing.status().handle.unwrap(), &fingerprint, true)
                    .unwrap();
                assert_eq!(
                    *observed
                        .wait_for(|state| !matches!(
                            state,
                            ConnectionState::PairingPending { .. }
                                | ConnectionState::AwaitingMacApproval { .. }
                                | ConnectionState::SavingHostPin
                        ))
                        .await
                        .unwrap(),
                    ConnectionState::Connected
                );
                let before = serde_json::to_value(phone.bridge_status()).unwrap();
                assert!(before["connectionId"].is_string());

                // @contract: This is the native operation invoked for the first automatic inventory load.
                assert!(matches!(
                    phone.inventory(None).await,
                    Err(PhoneCommandError::PendingReview)
                ));
                let target: PhoneTarget = serde_json::from_value(serde_json::json!({
                    "sessionId": Uuid::from_bytes(fixture.0.target.session_id).simple().to_string(),
                    "runtimeId": Uuid::from_bytes(fixture.0.target.runtime_id).simple().to_string(),
                }))
                .unwrap();
                assert!(matches!(
                    phone.attach(target).await,
                    Err(PhoneCommandError::PendingReview)
                ));
                let scope = ObserverScope {
                    view_id: [3; 16],
                    epoch: [4; 16],
                };
                assert!(matches!(
                    phone.read(PhoneViewScope::from(scope)).await,
                    Err(PhoneCommandError::ViewRetired)
                ));
                assert_eq!(
                    phone.request_control(scope.into()).await,
                    Err(PhoneCommandError::ViewRetired)
                );
                assert!(matches!(
                    phone.inventory(None).await,
                    Err(PhoneCommandError::PendingReview)
                ));
                assert_eq!(serde_json::to_value(phone.bridge_status()).unwrap(), before);
                assert_eq!(fixture.0.inventory_calls.load(Ordering::SeqCst), 0);
                assert_eq!(fixture.0.resolutions.load(Ordering::SeqCst), 0);
                assert_eq!(fixture.0.control_calls.load(Ordering::SeqCst), 0);
                assert_eq!(fixture.0.views.lock().unwrap().next_phone, 0);
                assert_eq!(fixture.0.reads.load(Ordering::SeqCst), 0);

                if let Some(gate) = gate {
                    let id = Uuid::new_v4();
                    activate(&gate, id, tokio::time::Instant::now());
                    let first = serde_json::to_value(phone.inventory(None).await.unwrap()).unwrap();
                    assert_eq!(first["rows"].as_array().unwrap().len(), MAX_INVENTORY_ROWS);
                    let cursor = first["nextCursor"].as_str().unwrap().to_owned();
                    let last =
                        serde_json::to_value(phone.inventory(Some(cursor)).await.unwrap()).unwrap();
                    assert_eq!(last["rows"].as_array().unwrap().len(), 1);
                    assert!(last.get("nextCursor").is_none());
                    assert_eq!(fixture.0.inventory_calls.load(Ordering::SeqCst), 2);
                    assert_eq!(serde_json::to_value(phone.bridge_status()).unwrap(), before);
                    gate.close(id);
                    assert!(matches!(
                        phone.inventory(None).await,
                        Err(PhoneCommandError::Unavailable)
                    ));
                    assert_eq!(fixture.0.inventory_calls.load(Ordering::SeqCst), 2);
                }
            }
        })
        .await
        .expect("encrypted Runtime review hold fixture timed out");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_observer_peer_eof() {
        use crate::wifi_pairing::tests::CatalogFixture;

        timeout(Duration::from_secs(8), async {
            let catalog = CatalogFixture::new().await;
            let pairing = &catalog.pairing;
            let host = fixture_host_identity();
            let (mut original, served) =
                connect(pairing, &host, None, PinStatus::NeedsHostPin).await;
            approve_fixture_phone(&mut original, pairing).await;
            let paired = pairing.paired_phone().await.unwrap().unwrap();
            drop(original);
            assert_eq!(served.await.unwrap(), Err(WireError::Closed));

            let fixture = Fixture::new();
            let gate = fixture_gate();
            activate(&gate, Uuid::new_v4(), Instant::now());
            let generation = Arc::new(ListenerControl::new(Some(gate)));
            assert!(generation.runtime_live());
            let start = || {
                start_in_generation(
                    pairing,
                    &host,
                    Some(fixture.clone()),
                    256,
                    generation.clone(),
                )
            };

            let (blocked, release) = pairing.block_lookup_fixture();
            let (stream, abandoned) = start();
            let phone = send_fixture_hello(stream, PinStatus::PinnedMatch).await;
            blocked.await.unwrap();
            let abandoned_id = pairing.checking_peer_fixture().unwrap();
            drop(phone);
            let closed = timeout(Duration::from_secs(1), abandoned)
                .await
                .expect("EOF must retire the peer before the catalog deadline");
            assert_eq!(closed.unwrap(), Err(WireError::Closed));

            let (stream, successor) = start();
            let mut phone = send_fixture_hello(stream, PinStatus::NeedsHostPin).await;
            wait_until(|| pairing.checking_peer_fixture().is_some()).await;
            let successor_id = pairing.checking_peer_fixture().unwrap();
            assert_ne!(successor_id, abandoned_id);

            let (stream, contender) = start();
            let mut other = send_fixture_hello(stream, PinStatus::PinnedMatch).await;
            assert_eq!(other.next_pairing_message().await, Err(WireError::Closed));
            assert_eq!(contender.await.unwrap(), Err(WireError::Closed));
            assert_eq!(pairing.checking_peer_fixture(), Some(successor_id));

            release.send(()).unwrap();
            assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
            assert_eq!(
                phone.next_pairing_message().await,
                Ok(Message::PairingPending)
            );
            let status = pairing.status();
            assert_eq!(status.handle, Some(successor_id));
            assert_eq!(status.fingerprint, Some(phone.fingerprint()));
            assert!(!status.phone_confirmed);
            assert_eq!(pairing.paired_phone().await.unwrap(), Some(paired));

            phone
                .send_observer(ObserverMessage::ListManagedSessions { cursor: None })
                .await
                .unwrap();
            assert_eq!(phone.next_observer_message().await, Err(WireError::Closed));
            assert_eq!(successor.await.unwrap(), Err(WireError::Message));
            assert_eq!(fixture.0.inventory_calls.load(Ordering::SeqCst), 0);
        })
        .await
        .expect("stalled lookup held the peer slot after EOF");
    }

    #[tokio::test]
    async fn w4_observer_reconnect_same_runtime() {
        timeout(Duration::from_secs(8), async {
            let pair = Arc::new(Pairing::new(WifiPeerStore::memory()));
            let keys = Identity(Slot::HostStatic, 1);
            let host = Arc::new(load_or_create_identity(&keys, Slot::HostStatic).unwrap());
            let fixture = Fixture::new().with_writer(|_| panic!("unexpected phone input"));

            let (mut pending, retired) =
                connect(&pair, &host, Some(fixture.clone()), PinStatus::NeedsHostPin).await;
            assert_eq!(
                pending.next_pairing_message().await,
                Ok(Message::PairingPending)
            );
            pending
                .send_observer(ObserverMessage::ListManagedSessions { cursor: None })
                .await
                .unwrap();
            assert_eq!(
                pending.next_observer_message().await,
                Err(WireError::Closed)
            );
            assert_eq!(retired.await.unwrap(), Err(WireError::Message));
            assert_eq!(fixture.0.inventory_calls.load(Ordering::SeqCst), 0);

            let (mut phone, disconnected) =
                connect(&pair, &host, Some(fixture.clone()), PinStatus::NeedsHostPin).await;
            assert_eq!(
                phone.next_pairing_message().await,
                Ok(Message::PairingPending)
            );
            phone.send(Message::PhoneConfirmed).await.unwrap();
            assert_eq!(
                phone.next_pairing_message().await,
                Ok(Message::PairingPending)
            );
            let fingerprint = phone.fingerprint();
            let status = pair.status();
            assert!(status.phone_confirmed);
            pair.decide(status.handle.unwrap(), &fingerprint, true)
                .unwrap();
            phone
                .send(Message::PhoneHello(PinStatus::NeedsHostPin))
                .await
                .unwrap();
            assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
            phone.send(Message::PinStored).await.unwrap();
            assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));

            let ObserverMessage::SessionInventory {
                rows,
                next_cursor: Some(cursor),
            } = exchange(
                &mut phone,
                ObserverMessage::ListManagedSessions { cursor: None },
            )
            .await
            else {
                panic!("expected first page and cursor");
            };
            assert_eq!(rows.len(), 32);
            assert!(
                !rows
                    .iter()
                    .any(|row| row.session_id == fixture.0.target.session_id)
            );
            let mut wrong_cursor = cursor;
            wrong_cursor[31] ^= 1;
            assert_eq!(
                exchange(
                    &mut phone,
                    ObserverMessage::ListManagedSessions {
                        cursor: Some(wrong_cursor)
                    }
                )
                .await,
                super::status(None, ObserverStatus::InvalidCursor)
            );
            assert_eq!(fixture.0.inventory_calls.load(Ordering::SeqCst), 1);
            let ObserverMessage::SessionInventory {
                rows,
                next_cursor: None,
            } = exchange(
                &mut phone,
                ObserverMessage::ListManagedSessions {
                    cursor: Some(cursor),
                },
            )
            .await
            else {
                panic!("expected final inventory page");
            };
            assert_eq!(rows.len(), 1);
            let target = ManagedTarget {
                session_id: rows[0].session_id,
                runtime_id: rows[0].runtime_id.unwrap(),
            };
            assert_eq!(target, fixture.0.target);
            assert_eq!(fixture.0.inventory_calls.load(Ordering::SeqCst), 2);
            let first = attach_phone(&mut phone, target).await;
            assert_eq!(
                exchange(&mut phone, ObserverMessage::AttachObserver { target }).await,
                super::status(None, ObserverStatus::Busy),
            );
            fixture.emit(target, b"initial redraw");
            expect_output(&mut phone, first, 1, b"initial redraw").await;
            fixture.emit(target, b"following bytes");
            expect_output(&mut phone, first, 2, b"following bytes").await;
            let ObserverMessage::SessionInventory {
                next_cursor: Some(abandoned_cursor),
                ..
            } = exchange(
                &mut phone,
                ObserverMessage::ListManagedSessions { cursor: None },
            )
            .await
            else {
                panic!("expected a continuation to leave behind on disconnect");
            };
            let old_reader = fixture.0.views.lock().unwrap().phone[&0].clone();
            drop(phone);
            assert_eq!(disconnected.await.unwrap(), Err(WireError::Closed));
            wait_until(|| fixture.cleanups() == [0]).await;

            let (mut phone, reconnected) =
                connect(&pair, &host, Some(fixture.clone()), PinStatus::PinnedMatch).await;
            assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
            assert_eq!(
                exchange(
                    &mut phone,
                    ObserverMessage::ListManagedSessions {
                        cursor: Some(abandoned_cursor)
                    }
                )
                .await,
                super::status(None, ObserverStatus::InvalidCursor),
            );
            assert_eq!(fixture.0.inventory_calls.load(Ordering::SeqCst), 3);
            let fresh = attach_phone(&mut phone, target).await;
            assert_ne!(fresh.view_id, first.view_id);
            assert_ne!(fresh.epoch, first.epoch);
            assert!(old_reader.send(b"stale redraw".to_vec()).is_err());
            assert_eq!(
                exchange(&mut phone, ObserverMessage::DetachView { scope: first }).await,
                super::status(Some(first), ObserverStatus::StaleView),
            );
            fixture.emit(target, b"fresh redraw");
            expect_output(&mut phone, fresh, 1, b"fresh redraw").await;
            assert_eq!(
                exchange(&mut phone, ObserverMessage::DetachView { scope: fresh }).await,
                super::status(Some(fresh), ObserverStatus::Detached),
            );
            wait_until(|| fixture.cleanups() == [0, 1]).await;
            drop(phone);
            assert_eq!(reconnected.await.unwrap(), Err(WireError::Closed));

            let (mut phone, overloaded) =
                connect(&pair, &host, Some(fixture.clone()), PinStatus::PinnedMatch).await;
            assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
            let mac = fixture.mac_view(target);
            let proof_before = fixture.resolve(target).await.unwrap();
            let scope = attach_phone(&mut phone, target).await;
            assert!(matches!(
                exchange(
                    &mut phone,
                    ObserverMessage::RequestControl { target, scope }
                )
                .await,
                ObserverMessage::ControlGranted { .. }
            ));
            let resolved = fixture.0.resolutions.load(Ordering::SeqCst);
            let first_output = [b'X'; MAX_OUTPUT_BYTES];
            fixture.emit(target, &first_output);
            assert_eq!(mac.1.try_recv().unwrap(), first_output);
            wait_until(|| fixture.0.resolutions.load(Ordering::SeqCst) == resolved + 1).await;
            let reads = fixture.0.reads.load(Ordering::SeqCst);
            for index in 0..MAX_VIEW_OUTPUT_CHUNKS {
                let bytes = [index as u8; MAX_OUTPUT_BYTES];
                fixture.emit(target, &bytes);
                assert_eq!(mac.1.try_recv().unwrap(), bytes);
            }
            wait_until(|| fixture.0.reads.load(Ordering::SeqCst) == reads + MAX_VIEW_OUTPUT_CHUNKS)
                .await;
            assert_eq!(fixture.cleanups(), [0, 1]);
            assert_eq!(fixture.0.views.lock().unwrap().phone.len(), 1);

            fixture.emit(target, b"seventeenth");
            assert_eq!(mac.1.try_recv().unwrap(), b"seventeenth");
            wait_until(|| fixture.cleanups() == [0, 1, 2]).await;
            assert_eq!(overloaded.await.unwrap(), Err(WireError::Io));
            assert_eq!(phone.next_observer_message().await, Err(WireError::Io));
            let engine = fixture.0.writer.as_ref().unwrap();
            assert!(engine.wifi_writer_fixture_unowned(Uuid::from_bytes(target.runtime_id)));
            fixture.emit(target, b"Mac continues");
            assert_eq!(mac.1.try_recv().unwrap(), b"Mac continues");
            assert!(
                fixture
                    .resolve(target)
                    .await
                    .unwrap()
                    .same_target(&proof_before)
            );
            {
                let views = fixture.0.views.lock().unwrap();
                assert!(views.phone.is_empty());
                assert_eq!(views.phone_cleanups, [0, 1, 2]);
                assert_eq!(views.mac_cleanups, 0);
            }
            drop(phone);

            let (mut held, held_task) = connect(&pair, &host, None, PinStatus::PinnedMatch).await;
            assert_eq!(held.next_pairing_message().await, Ok(Message::HostHello));
            let scope = ObserverScope {
                view_id: [3; 16],
                epoch: [4; 16],
            };
            let grant = ControlGrant {
                target,
                scope,
                id: [5; 16],
            };
            for request in [
                ObserverMessage::ListManagedSessions { cursor: None },
                ObserverMessage::AttachObserver { target },
                ObserverMessage::DetachView { scope },
                ObserverMessage::RequestControl { target, scope },
                ObserverMessage::RenewControl { grant },
                ObserverMessage::ReleaseControl { grant },
                ObserverMessage::TerminalInput {
                    grant,
                    sequence: 0,
                    action: TerminalAction::Scalar('x'),
                },
            ] {
                assert_eq!(
                    exchange(&mut held, request).await,
                    ObserverMessage::RuntimeReviewHold
                );
            }
            drop(held);
            assert_eq!(held_task.await.unwrap(), Err(WireError::Closed));

            let (mut phone, revoked) =
                connect(&pair, &host, Some(fixture.clone()), PinStatus::PinnedMatch).await;
            assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
            let scope = attach_phone(&mut phone, target).await;
            fixture.0.server_replaced.store(true, Ordering::SeqCst);
            fixture.emit(target, b"output with stale server proof");
            assert_eq!(mac.1.try_recv().unwrap(), b"output with stale server proof");
            assert_eq!(
                phone.next_observer_message().await,
                Ok(super::status(Some(scope), ObserverStatus::Unavailable)),
            );
            wait_until(|| fixture.cleanups() == [0, 1, 2, 3]).await;
            fixture.0.server_replaced.store(false, Ordering::SeqCst);
            attach_phone(&mut phone, target).await;
            pair.revoke(pair.paired_phone().await.unwrap().unwrap())
                .await
                .unwrap();
            assert_eq!(phone.next_observer_message().await, Err(WireError::Closed));
            assert_eq!(revoked.await.unwrap(), Err(WireError::Closed));
            wait_until(|| fixture.cleanups() == [0, 1, 2, 3, 4]).await;
            fixture.emit(target, b"Mac continues after revocation");
            assert_eq!(mac.1.try_recv().unwrap(), b"Mac continues after revocation");
        })
        .await
        .expect("encrypted observer fixture timed out");
    }
}
