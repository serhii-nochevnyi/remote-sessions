use super::{Connection, ObserverAuthority, View};
use crate::{
    catalog::{CatalogLane, ServerGeneration},
    engine::{Engine, InputOutcome},
    model::{Response, TerminalTarget},
    wifi_listener::ListenerControl,
};
use anyhow::{Result, ensure};
use remote_sessions_protocol::wifi_wire::{
    ControlGrant, InputDisposition, MAX_INPUT_BYTES, ManagedTarget, ObserverMessage, ObserverScope,
    OrdinaryKey, TerminalAction,
};
use std::sync::{Arc, MutexGuard, atomic::Ordering};
use tokio::{sync::RwLockReadGuard, time::Instant};
use uuid::Uuid;

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) struct ControlPeer {
    pub key: [u8; 32],
    pub epoch: [u8; 32],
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

    async fn permit(&self, peer: ControlPeer) -> Result<RwLockReadGuard<'_, ()>> {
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
        !self.overflow.load(Ordering::Acquire) && !self.output.is_closed()
    }

    fn require_attachment(&self, verified: bool) -> Result<()> {
        if !verified || !self.attachment_live() {
            self.client_lost.store(true, Ordering::Release);
            anyhow::bail!("Wi-Fi writer attachment changed");
        }
        Ok(())
    }

    async fn verify_writer_attachment(&self, authority: &impl ObserverAuthority) -> Result<()> {
        self.require_attachment(self.reconcile_attachment(authority).await.is_some())
    }

    fn current_grant(&self, peer: ControlPeer, scope: ControlGrant) -> Option<&Grant> {
        self.grant.as_ref().filter(|grant| {
            self.matches(scope.target, scope.scope)
                && grant.scope == scope
                && grant.peer == peer
                && grant.deadline().is_some()
        })
    }

    fn check_writer<'a>(
        &self,
        control: &'a ControlAuthority<'_>,
        authority: &impl ObserverAuthority,
        deadline: Instant,
        terminal: &TerminalTarget,
        server: ServerGeneration,
        scope_matches: impl FnOnce() -> bool,
    ) -> Result<MutexGuard<'a, ()>> {
        let submission = control.listener.submission.lock().unwrap();
        // The tmux attachment was sampled under the peer permit. Check the
        // same client process again at the engine's serialized admission point.
        self.require_attachment(
            terminal == &self.proof.terminal
                && server == self.proof.server
                && authority.verify_client_process(&self.client).is_ok(),
        )?;
        ensure!(
            control.listening() && Instant::now() < deadline && scope_matches(),
            "Wi-Fi writer scope changed"
        );
        Ok(submission)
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
        let result = async {
            let view = self
                .view
                .as_mut()
                .filter(|view| view.matches(target, scope))?;
            let control = authority.control()?;
            let _permit = control.permit(self.peer).await.ok()?;
            view.verify_writer_attachment(authority).await.ok()?;
            if view.grant.as_ref().and_then(Grant::deadline).is_some() {
                return None;
            }
            view.grant = None;
            let check = |terminal: &TerminalTarget, server| {
                view.check_writer(&control, authority, deadline, terminal, server, || true)
            };
            let terminal = control
                .engine
                .wifi_terminal_view(&view.proof.terminal, Uuid::from_bytes(scope.view_id));
            let Response::TerminalControl { token, .. } = control
                .engine
                .acquire_terminal(
                    terminal.target.runtime_id,
                    Some(terminal),
                    control.catalog,
                    Some(&check),
                )
                .await
                .ok()?
            else {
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
            let _permit = control.permit(self.peer).await.ok()?;
            view.verify_writer_attachment(authority).await.ok()?;
            let check = |terminal: &TerminalTarget, server| {
                view.check_writer(&control, authority, deadline, terminal, server, || {
                    view.current_grant(self.peer, scope).is_some()
                })
            };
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
            let _permit = control.permit(self.peer).await.ok()?;
            view.verify_writer_attachment(authority).await.ok()?;
            let check = |terminal: &TerminalTarget, server| {
                view.check_writer(&control, authority, deadline, terminal, server, || {
                    view.current_grant(self.peer, scope)
                        .is_some_and(|grant| grant.next_sequence == sequence)
                })
            };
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
