use super::{Connection, ObserverAuthority, ReadFence, ReadState, View};
use crate::{
    catalog::{CatalogLane, ServerGeneration},
    engine::{Engine, InputOutcome, WifiWriterAttachment, WriterAdmission, WriterCheckFuture},
    model::{CommittedGeometry, Response, TerminalTarget},
    wifi_listener::ListenerControl,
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
        if let Some(fence) = self.read_fence {
            let (request, read_checked) = oneshot::channel();
            fence
                .requests
                .try_send(request)
                .map_err(|_| anyhow::anyhow!("Wi-Fi read fence unavailable"))?;
            timeout_at(self.deadline, read_checked).await??;
        }
        Ok(())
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

    fn listening(&self) -> bool {
        self.listener.listening.load(Ordering::Acquire)
    }

    async fn permit(
        &self,
        peer: ControlPeer,
        admission: &PeerAdmission<'_>,
    ) -> Result<RwLockReadGuard<'_, ()>> {
        tokio::select! {
            biased;
            _ = admission.ended() => anyhow::bail!("Wi-Fi peer admission ended"),
            permit = self.approved_peer(peer) => {
                admission.check()?;
                permit
            }
        }
    }

    async fn approved_peer(&self, peer: ControlPeer) -> Result<RwLockReadGuard<'_, ()>> {
        let permit = self.listener.revocation.read().await;
        ensure!(self.listening(), "Wi-Fi listener is disabled");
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

    fn attachment_live(&self) -> bool {
        !self.grid.overflow.load(Ordering::Acquire) && !self.grid.output.is_closed()
    }

    fn require_attachment(&self, verified: bool) -> Result<()> {
        if !verified || !self.attachment_live() {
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
            verified && self.client.verify_pty(self.proof.committed.size).is_ok(),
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
        scope_matches: impl FnOnce() -> bool + Copy + Send + Sync + 'a,
    ) -> impl Fn(&TerminalTarget, ServerGeneration, CommittedGeometry) -> WriterCheckFuture<'a> + Sync + 'a
    {
        let queue_generation = self.grid.generation;
        move |terminal, server, committed| {
            let exact = terminal == &self.proof.terminal
                && server == self.proof.server
                && committed == self.proof.committed;
            Box::pin(async move {
                loop {
                    admission.check()?;
                    admission.fence_read().await?;
                    let verified = tokio::select! {
                        biased;
                        _ = admission.ended() => anyhow::bail!("Wi-Fi peer admission ended"),
                        verified = async {
                            exact && authority
                                .verify_writer_binding(
                                    self.target, &self.client, &self.proof, admission.deadline,
                                )
                                .await
                                .is_ok()
                        } => verified,
                    };
                    let submission = control
                        .listener
                        .submission
                        .try_lock()
                        .map_err(|_| anyhow::anyhow!("Wi-Fi submission unavailable"))?;
                    self.require_attachment(verified && queue_generation == self.grid.generation)?;
                    ensure!(
                        control.listening() && scope_matches(),
                        "Wi-Fi writer scope changed"
                    );
                    // The async proof can outlive the fence acknowledgment.
                    // Poll again under the Engine's submission guard.
                    match admission.read_fence.map(|fence| (fence.probe)()) {
                        Some(ReadState::Data) => continue,
                        Some(ReadState::Closed) => anyhow::bail!("Wi-Fi peer closed"),
                        Some(ReadState::Idle) | None => {}
                    }
                    admission.check()?;
                    self.require_attachment(
                        authority
                            .revalidate_writer_binding(&self.client, &self.proof)
                            .is_ok(),
                    )?;
                    return Ok(WriterAdmission {
                        _submission: submission,
                        observer: Some(WifiWriterAttachment {
                            pid: self.client.pid,
                            tty: &self.client.tty,
                            committed,
                            lost: &self.attachment_lost,
                        }),
                    });
                }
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
            let _permit = control.permit(self.peer, &admission).await.ok()?;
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
                let check = view.writer_check(&control, authority, &admission, || true);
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
            let _permit = control.permit(self.peer, &admission).await.ok()?;
            view.verify_writer_attachment(authority, &admission)
                .await
                .ok()?;
            let check = view.writer_check(&control, authority, &admission, || {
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
            let _permit = control.permit(self.peer, &admission).await.ok()?;
            view.verify_writer_attachment(authority, &admission)
                .await
                .ok()?;
            let check = view.writer_check(&control, authority, &admission, || {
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
