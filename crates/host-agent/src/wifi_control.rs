use super::{Connection, ObserverAuthority, ReadFence, ReadState, View};
use crate::{
    catalog::CatalogLane,
    engine::{
        Engine, InputOutcome, WifiWriterAttachment, WriterAdmission, WriterCheckFuture,
        WriterCheckKind, WriterSubmissionProbe,
    },
    model::Response,
    wifi_listener::{ListenerControl, RuntimeWriteProof},
};
use anyhow::{Result, ensure};
use remote_sessions_protocol::wifi_wire::{
    ControlGrant, InputDisposition, MAX_INPUT_BYTES, ManagedTarget, ObserverMessage, ObserverScope,
    OrdinaryKey, TerminalAction,
};
use std::sync::{Arc, Mutex, atomic::Ordering};
use tokio::{
    sync::{RwLockReadGuard, oneshot, watch},
    time::{Instant, sleep_until, timeout_at},
};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ControlPeer {
    pub key: [u8; 32],
    pub epoch: [u8; 32],
}

struct PeerAdmission<'a> {
    retired: &'a watch::Receiver<()>,
    read_fence: Option<&'a ReadFence>,
    deadline: Instant,
}

pub(super) struct PeerLifetime<'a> {
    live: Option<watch::Sender<()>>,
    submission: Option<&'a Mutex<()>>,
}

impl<'a> PeerLifetime<'a> {
    pub(super) fn new(submission: Option<&'a Mutex<()>>) -> (Self, watch::Receiver<()>) {
        let (live, retired) = watch::channel(());
        (
            Self {
                live: Some(live),
                submission,
            },
            retired,
        )
    }
}

impl Drop for PeerLifetime<'_> {
    fn drop(&mut self) {
        // Engine holds this same guard from the final peer check through submission.
        let _submission = self.submission.map(|lock| lock.lock().unwrap());
        drop(self.live.take());
    }
}

impl PeerAdmission<'_> {
    fn check(&self) -> Result<()> {
        ensure!(
            self.retired.has_changed().is_ok() && Instant::now() < self.deadline,
            "Wi-Fi peer admission ended"
        );
        Ok(())
    }

    async fn ended(&self) {
        let mut retired = self.retired.clone();
        tokio::select! {
            _ = retired.changed() => {}
            _ = sleep_until(self.deadline) => {}
        }
    }

    async fn fence_read(&self) -> Result<()> {
        self.check()?;
        if let Some(fence) = self.read_fence {
            let (request, read_checked) = oneshot::channel();
            fence
                .requests
                .try_send(request)
                .map_err(|_| anyhow::anyhow!("Wi-Fi read fence unavailable"))?;
            timeout_at(self.deadline, read_checked).await??;
        }
        self.check()
    }

    fn probe_submission(&self) -> Result<WriterSubmissionProbe> {
        match self.read_fence.map(|fence| (fence.probe)()) {
            Some(ReadState::Closed) => anyhow::bail!("Wi-Fi peer closed"),
            Some(ReadState::Data) => Ok(WriterSubmissionProbe::FenceRead),
            Some(ReadState::Idle) | None => Ok(WriterSubmissionProbe::Ready),
        }
    }
}

pub(crate) struct ControlAuthority<'a> {
    engine: &'a Arc<Engine>,
    catalog: Option<&'a CatalogLane>,
    listener: &'a ListenerControl,
}

impl<'a> ControlAuthority<'a> {
    pub(super) fn installed(
        engine: &'a Arc<Engine>,
        catalog: &'a CatalogLane,
        listener: &'a ListenerControl,
    ) -> Self {
        Self {
            engine,
            catalog: Some(catalog),
            listener,
        }
    }

    #[cfg(test)]
    pub(super) fn fixture(engine: &'a Arc<Engine>, listener: &'a ListenerControl) -> Self {
        Self {
            engine,
            catalog: None,
            listener,
        }
    }

    async fn permit(
        &self,
        peer: ControlPeer,
        admission: &PeerAdmission<'_>,
    ) -> Result<(RuntimeWriteProof, RwLockReadGuard<'_, ()>)> {
        tokio::select! {
            biased;
            _ = admission.ended() => anyhow::bail!("Wi-Fi peer admission ended"),
            permit = async {
                let review = self.listener.listening.verify_runtime_write(self.catalog.is_some())
                    .await.ok_or_else(|| anyhow::anyhow!("Wi-Fi listener is unavailable"))?;
                Ok((review, self.approved_peer(peer).await?))
            } => {
                admission.check()?;
                permit
            }
        }
    }

    async fn approved_peer(&self, peer: ControlPeer) -> Result<RwLockReadGuard<'_, ()>> {
        let permit = self.listener.revocation.read().await;
        ensure!(
            self.listener.listening.load(Ordering::Acquire),
            "Wi-Fi listener is disabled"
        );
        #[cfg(target_os = "macos")]
        if let Some(catalog) = self.catalog {
            use crate::catalog::{WifiPeerStore, wifi_peers};
            ensure!(
                WifiPeerStore::Installed(catalog.clone())
                    .run(move |db, _| wifi_peers::record(db, &peer.key))
                    .await
                    == Ok(Some(false)),
                "Phone approval changed"
            );
            return Ok(permit);
        }
        let _ = peer;
        ensure!(
            cfg!(test) && self.catalog.is_none(),
            "Wi-Fi control unavailable"
        );
        Ok(permit)
    }
}

pub(super) struct Grant {
    scope: ControlGrant,
    peer: ControlPeer,
    engine: Arc<Engine>,
    token: Uuid,
    next_sequence: u64,
}

impl Grant {
    fn runtime(&self) -> Uuid {
        Uuid::from_bytes(self.scope.target.runtime_id)
    }

    pub(super) fn deadline(&self) -> Option<Instant> {
        self.engine
            .wifi_writer_deadline(self.runtime(), self.token)
            .map(Instant::from_std)
    }

    #[cfg(test)]
    pub(super) fn token(&self) -> Uuid {
        self.token
    }
}

impl Drop for Grant {
    fn drop(&mut self) {
        self.engine.release_wifi_writer(self.runtime(), self.token);
    }
}

impl View {
    fn matches(&self, target: ManagedTarget, scope: ObserverScope) -> bool {
        self.target == target && self.scope == scope
    }

    fn require_attachment(&self, verified: bool) -> Result<()> {
        if !verified {
            self.attachment_lost.store(true, Ordering::Release);
            anyhow::bail!("Wi-Fi writer attachment changed");
        }
        Ok(())
    }

    async fn verify_writer_attachment(
        &self,
        authority: &impl ObserverAuthority,
        admission: &PeerAdmission<'_>,
    ) -> Result<()> {
        let verified = tokio::select! {
            biased;
            _ = admission.ended() => anyhow::bail!("Wi-Fi peer admission ended"),
            fresh = self.reconcile_attachment(authority) => {
                fresh.is_some_and(|fresh| fresh.committed == self.proof.committed)
            },
        };
        self.require_attachment(
            verified
                && self.client.verify_pty(self.proof.committed.size).is_ok()
                && self.grid.producer_live(),
        )?;
        admission.check()
    }

    fn current_grant(&self, peer: ControlPeer, scope: ControlGrant) -> Option<&Grant> {
        self.grant.as_ref().filter(|grant| {
            self.matches(scope.target, scope.scope)
                && grant.scope == scope
                && grant.peer == peer
                && grant.deadline().is_some()
        })
    }

    fn writer_check<'a>(
        &'a self,
        control: &'a ControlAuthority<'_>,
        authority: &'a impl ObserverAuthority,
        admission: &'a PeerAdmission<'_>,
        review: RuntimeWriteProof,
        scope_matches: impl FnOnce() -> bool + Copy + Send + Sync + 'a,
    ) -> impl Fn(WriterCheckKind) -> WriterCheckFuture<'a> + Sync + 'a {
        let queue_generation = self.grid.generation;
        move |kind| {
            Box::pin(async move {
                admission.fence_read().await.inspect_err(|_| {
                    self.attachment_lost.store(true, Ordering::Release);
                })?;
                let verified = tokio::select! {
                    biased;
                    _ = admission.ended() => {
                        self.attachment_lost.store(true, Ordering::Release);
                        anyhow::bail!("Wi-Fi peer admission ended");
                    }
                    verified = async {
                        if authority
                            .verify_writer_binding(
                                self.target, &self.client, &self.proof, admission.deadline,
                            )
                            .await
                            .is_err()
                        {
                            return false;
                        }
                        match kind {
                            WriterCheckKind::GuardedSubmission => true,
                            WriterCheckKind::PublishLease => authority
                                .verify_writer_publication(&self.client, &self.proof)
                                .await
                                .is_ok(),
                        }
                    } => verified,
                };
                let submission = control.listener.submission.try_lock();
                self.require_attachment(verified && queue_generation == self.grid.generation)?;
                let submission =
                    submission.map_err(|_| anyhow::anyhow!("Wi-Fi submission unavailable"))?;
                ensure!(scope_matches(), "Wi-Fi writer scope changed");
                Ok(WriterAdmission {
                    submission,
                    observer: WifiWriterAttachment {
                        pid: self.client.pid,
                        tty: &self.client.tty,
                        target: &self.proof.terminal,
                        server: self.proof.server,
                        committed: self.proof.committed,
                        lost: &self.attachment_lost,
                    },
                    revalidate_attachment: Box::new(move || {
                        authority.revalidate_writer_binding(&self.client, &self.proof)
                    }),
                    probe_submission: Box::new(move || admission.probe_submission()),
                    check_peer: Box::new(move || admission.check()),
                    producer: &self.grid.producer,
                    listener: control.listener,
                    review,
                    #[cfg(test)]
                    before_producer_lock: Box::new(|| {
                        let before = self.grid.before_writer_lock.lock().unwrap().take();
                        if let Some(before) = before {
                            before();
                        }
                    }),
                })
            })
        }
    }
}

impl Connection {
    pub(super) async fn request_control(
        &mut self,
        authority: &impl ObserverAuthority,
        target: ManagedTarget,
        scope: ObserverScope,
        deadline: Instant,
    ) -> ObserverMessage {
        let admission = PeerAdmission {
            retired: &self.retired,
            read_fence: self.read_fence.as_ref(),
            deadline,
        };
        let result = async {
            let view = self
                .view
                .as_mut()
                .filter(|view| view.matches(target, scope))?;
            let control = authority.control()?;
            let (review, _permit) = control.permit(self.peer, &admission).await.ok()?;
            view.verify_writer_attachment(authority, &admission)
                .await
                .ok()?;
            if view.grant.as_ref().and_then(Grant::deadline).is_some() {
                return None;
            }
            view.grant = None;
            let terminal = control
                .engine
                .wifi_terminal_view(&view.proof.terminal, Uuid::from_bytes(scope.view_id));
            let outcome = {
                let check = view.writer_check(&control, authority, &admission, review, || true);
                control
                    .engine
                    .acquire_terminal(
                        terminal.target.runtime_id,
                        Some(terminal),
                        control.catalog,
                        Some(&check),
                    )
                    .await
                    .ok()?
            };
            let Response::TerminalControl { token, .. } = outcome else {
                #[cfg(test)]
                if let Response::ControlRecovering { paste_admission } = outcome {
                    authority.record_control_recovery(paste_admission);
                }
                return None;
            };
            let grant = ControlGrant {
                target,
                scope,
                id: Uuid::new_v4().into_bytes(),
            };
            view.grant = Some(Grant {
                scope: grant,
                peer: self.peer,
                engine: control.engine.clone(),
                token,
                next_sequence: 0,
            });
            Some(ObserverMessage::ControlGranted { grant })
        }
        .await;
        result.unwrap_or(ObserverMessage::ControlDenied { target, scope })
    }

    pub(super) async fn renew_control(
        &mut self,
        authority: &impl ObserverAuthority,
        scope: ControlGrant,
        deadline: Instant,
    ) -> ObserverMessage {
        let admission = PeerAdmission {
            retired: &self.retired,
            read_fence: self.read_fence.as_ref(),
            deadline,
        };
        let denied = ObserverMessage::ControlDenied {
            target: scope.target,
            scope: scope.scope,
        };
        let Some(view) = &mut self.view else {
            return denied;
        };
        let Some(grant) = view.current_grant(self.peer, scope) else {
            return denied;
        };
        let renewed = async {
            let control = authority.control()?;
            let (review, _permit) = control.permit(self.peer, &admission).await.ok()?;
            view.verify_writer_attachment(authority, &admission)
                .await
                .ok()?;
            let check = view.writer_check(&control, authority, &admission, review, || {
                view.current_grant(self.peer, scope).is_some()
            });
            control
                .engine
                .renew_writer(grant.runtime(), grant.token, control.catalog, Some(&check))
                .await
                .ok()
        }
        .await;
        if matches!(renewed, Some(Response::Accepted {})) {
            ObserverMessage::ControlGranted { grant: scope }
        } else {
            view.grant = None;
            denied
        }
    }

    pub(super) fn release_control(&mut self, scope: ControlGrant) -> ObserverMessage {
        if let Some(view) = &mut self.view
            && view
                .grant
                .as_ref()
                .is_some_and(|grant| grant.peer == self.peer && grant.scope == scope)
        {
            view.grant = None;
        }
        ObserverMessage::ControlDenied {
            target: scope.target,
            scope: scope.scope,
        }
    }

    pub(super) async fn terminal_input(
        &mut self,
        authority: &impl ObserverAuthority,
        scope: ControlGrant,
        sequence: u64,
        action: TerminalAction,
        deadline: Instant,
    ) -> ObserverMessage {
        let disposition = self
            .deliver(authority, scope, sequence, action, deadline)
            .await;
        ObserverMessage::InputDisposition {
            grant: scope,
            sequence,
            disposition,
        }
    }

    async fn deliver(
        &mut self,
        authority: &impl ObserverAuthority,
        scope: ControlGrant,
        sequence: u64,
        action: TerminalAction,
        deadline: Instant,
    ) -> InputDisposition {
        let admission = PeerAdmission {
            retired: &self.retired,
            read_fence: self.read_fence.as_ref(),
            deadline,
        };
        let Some(view) = &mut self.view else {
            return InputDisposition::Rejected;
        };
        let Some(grant) = view.current_grant(self.peer, scope) else {
            return InputDisposition::Rejected;
        };
        let Some(next) = sequence
            .checked_add(1)
            .filter(|_| grant.next_sequence == sequence)
        else {
            return InputDisposition::Rejected;
        };
        let mut scalar = [0; 4];
        let Ok(bytes) = terminal_bytes(action, &mut scalar) else {
            return InputDisposition::Rejected;
        };
        let outcome = async {
            let control = authority.control()?;
            let (review, _permit) = control.permit(self.peer, &admission).await.ok()?;
            view.verify_writer_attachment(authority, &admission)
                .await
                .ok()?;
            let check = view.writer_check(&control, authority, &admission, review, || {
                view.current_grant(self.peer, scope)
                    .is_some_and(|grant| grant.next_sequence == sequence)
            });
            Some(
                control
                    .engine
                    .ordinary_input(
                        grant.runtime(),
                        grant.token,
                        sequence,
                        bytes,
                        control.catalog,
                        Some(&check),
                    )
                    .await,
            )
        }
        .await;
        match outcome {
            Some(InputOutcome::Accepted) => {
                view.grant.as_mut().expect("current grant").next_sequence = next;
                InputDisposition::Accepted
            }
            Some(InputOutcome::Unknown(_)) => {
                view.grant = None;
                InputDisposition::Unknown
            }
            _ => {
                view.grant = None;
                InputDisposition::Rejected
            }
        }
    }
}

fn terminal_bytes(action: TerminalAction, scalar: &mut [u8; 4]) -> Result<&[u8]> {
    let bytes: &[u8] = match action {
        TerminalAction::Scalar(value) => {
            ensure!(!value.is_control(), "Invalid terminal scalar");
            value.encode_utf8(scalar).as_bytes()
        }
        TerminalAction::Key(key) => match key {
            OrdinaryKey::Backspace => b"\x7f",
            OrdinaryKey::ArrowLeft => b"\x1b[D",
            OrdinaryKey::ArrowRight => b"\x1b[C",
            OrdinaryKey::ArrowUp => b"\x1b[A",
            OrdinaryKey::ArrowDown => b"\x1b[B",
            OrdinaryKey::Tab => b"\t",
            OrdinaryKey::Escape => b"\x1b",
            OrdinaryKey::Enter => b"\r",
        },
    };
    ensure!(
        (1..=MAX_INPUT_BYTES).contains(&bytes.len()),
        "Invalid terminal input length"
    );
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog::ServerGeneration,
        model::{CommittedGeometry, TerminalSize, TerminalTarget},
        terminal_attachment::pty_size,
        wifi_observer::{
            InventoryPage, ObserverClient, OpenObserver, PeerTransport, ProvenObserver, attach,
        },
    };
    use remote_sessions_protocol::wifi_wire::ObserverStatus;
    use std::{
        future::poll_fn,
        io::{self, Read},
        pin::Pin,
        sync::atomic::AtomicUsize,
        task::{Context, Poll, Waker},
        time::Duration,
    };
    use tokio::{
        io::{AsyncRead, AsyncReadExt, AsyncWrite, DuplexStream, ReadBuf, duplex},
        sync::mpsc,
    };

    struct IdlePty {
        _slave: Box<dyn portable_pty::SlavePty + Send>,
    }

    impl Read for IdlePty {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::WouldBlock.into())
        }
    }

    struct WriterFixture {
        proof: ProvenObserver,
        engine: Arc<Engine>,
        listener: ListenerControl,
        peer: Arc<Mutex<Option<DuplexStream>>>,
        revalidations_until_transport_change: AtomicUsize,
        transport_change: TransportChange,
    }

    #[derive(Clone, Copy)]
    enum TransportChange {
        Close,
        BufferAndClose,
        Buffer,
    }

    impl ObserverAuthority for WriterFixture {
        async fn inventory(&self, _: Option<Uuid>) -> Result<InventoryPage> {
            unreachable!("inventory is outside this fixture")
        }

        async fn open(&self, target: ManagedTarget) -> Result<OpenObserver> {
            assert_eq!(
                target.runtime_id,
                self.proof.terminal.runtime_id.into_bytes()
            );
            let pair =
                portable_pty::native_pty_system().openpty(pty_size(self.proof.committed.size))?;
            let tty = pair.master.tty_name().unwrap();
            Ok(OpenObserver {
                proof: self.proof.clone(),
                reader: Box::new(IdlePty { _slave: pair.slave }),
                client: ObserverClient {
                    pid: 44,
                    start: 5,
                    device: crate::engine::tty_identity(&std::fs::symlink_metadata(&tty)?)?,
                    tty,
                    master: Mutex::new(pair.master),
                },
            })
        }

        async fn resolve_attachment(
            &self,
            _: ManagedTarget,
            _: &ObserverClient,
        ) -> Result<ProvenObserver> {
            Ok(self.proof.clone())
        }

        async fn verify_writer_binding(
            &self,
            _: ManagedTarget,
            client: &ObserverClient,
            proof: &ProvenObserver,
            _: Instant,
        ) -> Result<()> {
            client.verify_pty(proof.committed.size)
        }

        async fn verify_writer_publication(
            &self,
            _: &ObserverClient,
            _: &ProvenObserver,
        ) -> Result<()> {
            Ok(())
        }

        fn revalidate_writer_binding(
            &self,
            client: &ObserverClient,
            proof: &ProvenObserver,
        ) -> Result<()> {
            assert!(self.listener.submission.try_lock().is_err());
            client.verify_pty(proof.committed.size)?;
            let remaining = self
                .revalidations_until_transport_change
                .load(Ordering::SeqCst);
            if remaining == 1 {
                let mut peer = self.peer.lock().unwrap();
                if matches!(
                    self.transport_change,
                    TransportChange::BufferAndClose | TransportChange::Buffer
                ) {
                    let mut cx = Context::from_waker(Waker::noop());
                    assert!(matches!(
                        Pin::new(peer.as_mut().unwrap()).poll_write(&mut cx, &[0]),
                        Poll::Ready(Ok(1))
                    ));
                }
                if matches!(
                    self.transport_change,
                    TransportChange::Close | TransportChange::BufferAndClose
                ) {
                    drop(peer.take().unwrap());
                }
            }
            self.revalidations_until_transport_change
                .store(remaining.saturating_sub(1), Ordering::SeqCst);
            assert_eq!(client.start, 5);
            Ok(())
        }

        fn control(&self) -> Option<ControlAuthority<'_>> {
            Some(ControlAuthority::fixture(&self.engine, &self.listener))
        }

        fn writer_submission(&self) -> Option<&Arc<Mutex<()>>> {
            Some(&self.listener.submission)
        }
    }

    #[derive(Clone, Copy)]
    enum WriterAction {
        Acquire { close_on_check: usize },
        Renew,
        Input(Option<&'static str>),
        InputWithBufferedClose,
        InputWithBufferedData,
    }

    #[tokio::test]
    async fn w4_transport_close_during_revalidation_is_fenced_at_writer_submission() {
        for (action, disposition) in [
            (
                WriterAction::Acquire { close_on_check: 1 },
                InputDisposition::Rejected,
            ),
            (
                WriterAction::Acquire { close_on_check: 2 },
                InputDisposition::Rejected,
            ),
            (
                WriterAction::Acquire { close_on_check: 3 },
                InputDisposition::Rejected,
            ),
            (WriterAction::Renew, InputDisposition::Rejected),
            (WriterAction::Input(None), InputDisposition::Rejected),
            (
                WriterAction::InputWithBufferedClose,
                InputDisposition::Rejected,
            ),
            (
                WriterAction::InputWithBufferedData,
                InputDisposition::Accepted,
            ),
            (
                WriterAction::Input(Some("rs-input-accepted")),
                InputDisposition::Accepted,
            ),
            (
                WriterAction::Input(Some("rs-input-rejected")),
                InputDisposition::Rejected,
            ),
            (
                WriterAction::Input(Some("rs-observer-changed")),
                InputDisposition::Rejected,
            ),
            (WriterAction::Input(Some("")), InputDisposition::Unknown),
        ] {
            let engine_reply = match action {
                WriterAction::Input(reply) => reply,
                WriterAction::InputWithBufferedData => Some("rs-input-accepted"),
                _ => None,
            };
            let close_during_revalidation = engine_reply.is_none();
            let retires_view =
                close_during_revalidation || engine_reply == Some("rs-observer-changed");
            let buffered_close = matches!(action, WriterAction::InputWithBufferedClose);
            let transport_change = match action {
                WriterAction::InputWithBufferedClose => TransportChange::BufferAndClose,
                WriterAction::InputWithBufferedData => TransportChange::Buffer,
                _ => TransportChange::Close,
            };
            let buffered_data = !matches!(transport_change, TransportChange::Close);
            let (phone, host) = duplex(64);
            let mut host = PeerTransport::new(host);
            let probe = host.admission_probe();
            poll_fn(|cx| {
                let mut byte = [0];
                let mut buf = ReadBuf::new(&mut byte);
                assert!(Pin::new(&mut host).poll_read(cx, &mut buf).is_pending());
                Poll::Ready(())
            })
            .await;
            assert!(matches!(probe(), ReadState::Idle));
            let (requests, mut fences) = mpsc::channel::<oneshot::Sender<()>>(1);
            let read_probe = host.admission_probe();
            let inspect_transport = host.admission_probe();
            let fence_reader = tokio::spawn(async move {
                let mut drained = 0;
                while let Some(fence) = fences.recv().await {
                    if buffered_data && matches!(read_probe(), ReadState::Data) {
                        let mut byte = [0];
                        assert_eq!(host.read(&mut byte).await.unwrap(), 1);
                        drained += 1;
                        if buffered_close {
                            assert_eq!(host.read(&mut byte).await.unwrap(), 0);
                            break;
                        }
                    }
                    let _ = fence.send(());
                }
                drained
            });
            let runtime_id = Uuid::new_v4();
            let generation = Uuid::new_v4();
            let target = ManagedTarget {
                session_id: Uuid::new_v4().into_bytes(),
                runtime_id: runtime_id.into_bytes(),
            };
            let proof = ProvenObserver {
                terminal: TerminalTarget {
                    runtime_id,
                    generation,
                    session: "$1".into(),
                    window: "@2".into(),
                    pane: "%3".into(),
                    pid: 21,
                    process_start: 22,
                },
                server: ServerGeneration {
                    pid: 19,
                    start: 20,
                    token: generation,
                },
                committed: CommittedGeometry {
                    size: TerminalSize { cols: 80, rows: 24 },
                    revision: 0,
                    intent: None,
                },
            };
            let peer = Arc::new(Mutex::new(Some(phone)));
            let submitted_peer = peer.clone();
            let submissions = Arc::new(AtomicUsize::new(0));
            let sent = submissions.clone();
            let listener = ListenerControl::new(None);
            let submission = listener.submission.clone();
            let probe_guard = submission.clone();
            let engine = Engine::new("unused-tmux".into(), "unused-socket".into())
                .with_wifi_writer_fixture(&proof, move |_| {
                    let reply = engine_reply.expect("pre-admission EOF must prevent submission");
                    assert!(matches!(
                        submission.try_lock(),
                        Err(std::sync::TryLockError::WouldBlock)
                    ));
                    sent.fetch_add(1, Ordering::SeqCst);
                    drop(submitted_peer.lock().unwrap().take().unwrap());
                    Ok(reply.into())
                });
            let fixture = WriterFixture {
                proof,
                engine: Arc::new(engine),
                listener,
                peer,
                revalidations_until_transport_change: AtomicUsize::new(0),
                transport_change,
            };
            let (_lifetime, retired) = PeerLifetime::new(Some(&fixture.listener.submission));
            let view = attach(&fixture, target, retired.clone()).await.unwrap();
            let scope = view.scope;
            let mut connection = Connection {
                peer: ControlPeer {
                    key: [0; 32],
                    epoch: [0; 32],
                },
                retired,
                read_fence: Some(ReadFence {
                    requests,
                    probe: Box::new(move || {
                        assert!(matches!(
                            probe_guard.try_lock(),
                            Err(std::sync::TryLockError::WouldBlock)
                        ));
                        probe()
                    }),
                }),
                continuation: None,
                view: Some(view),
            };
            let deadline = Instant::now() + Duration::from_secs(3);
            let denied = ObserverMessage::ControlDenied { target, scope };
            let token = if let WriterAction::Acquire { close_on_check } = action {
                fixture
                    .revalidations_until_transport_change
                    .store(close_on_check, Ordering::SeqCst);
                assert_eq!(
                    connection
                        .request_control(&fixture, target, scope, deadline)
                        .await,
                    denied
                );
                assert_eq!(
                    fixture.engine.wifi_writer_fixture_epoch().is_some(),
                    close_on_check == 3
                );
                None
            } else {
                let ObserverMessage::ControlGranted { grant } = connection
                    .request_control(&fixture, target, scope, deadline)
                    .await
                else {
                    panic!("phone writer grant missing");
                };
                let token = connection
                    .view
                    .as_ref()
                    .unwrap()
                    .grant
                    .as_ref()
                    .unwrap()
                    .token;
                fixture.revalidations_until_transport_change.store(
                    usize::from(close_during_revalidation || buffered_data),
                    Ordering::SeqCst,
                );
                if matches!(action, WriterAction::Renew) {
                    assert_eq!(
                        connection.renew_control(&fixture, grant, deadline).await,
                        denied
                    );
                } else {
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
                            disposition,
                        }
                    );
                }
                Some(token)
            };
            assert!(matches!(inspect_transport(), ReadState::Closed));
            assert!(connection.retired.has_changed().is_ok());
            let view = connection.view.as_ref().unwrap();
            assert_eq!(view.attachment_lost.load(Ordering::Acquire), retires_view);
            assert_eq!(
                view.grant.as_ref().map(|grant| grant.next_sequence),
                (disposition == InputDisposition::Accepted).then_some(1)
            );
            assert_eq!(
                submissions.load(Ordering::SeqCst),
                usize::from(!close_during_revalidation)
            );
            if let Some(token) = token {
                assert_eq!(
                    fixture
                        .engine
                        .wifi_writer_deadline(runtime_id, token)
                        .is_none(),
                    disposition != InputDisposition::Accepted
                );
            }
            if retires_view {
                assert_eq!(
                    connection.retire_view().unwrap(),
                    ObserverMessage::Status {
                        scope: Some(scope),
                        status: ObserverStatus::Unavailable,
                    }
                );
                assert!(connection.view.is_none());
            }
            drop(connection);
            if let Some(token) = token {
                assert!(
                    fixture
                        .engine
                        .wifi_writer_deadline(runtime_id, token)
                        .is_none()
                );
            }
            assert_eq!(fence_reader.await.unwrap(), usize::from(buffered_data));
        }
    }
}
