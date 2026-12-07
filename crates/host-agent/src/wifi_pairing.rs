use crate::{
    catalog::{WifiPeerStore, wifi_peers},
    model::ProductIssue,
    wifi_listener::{RuntimeAdmission, WifiListenerIssue},
    wifi_observer::{self, ObserverAuthority, PeerStream, ReadState},
};
use remote_sessions_protocol::{
    wifi_keystore::StaticIdentity,
    wifi_wire::{Channel, Message, ObserverEvent, PinStatus, Role, WireError},
};
use rusqlite::TransactionBehavior;
use std::sync::{Arc, Mutex};
use tokio::{
    sync::oneshot,
    time::{Instant, sleep_until},
};
use uuid::Uuid;

#[derive(Clone, Copy, Eq, PartialEq)]
enum Stage {
    Checking,
    Comparing,
    Confirmed,
    Approved,
    AwaitingPin,
    Authorized,
}

#[derive(Debug, Eq, PartialEq)]
enum Activation {
    Applied,
    ReadPending,
}

struct LivePeer {
    id: Uuid,
    key: [u8; 32],
    fingerprint: String,
    expires: Instant,
    stage: Stage,
    _cancel_on_remove: oneshot::Sender<()>,
}

#[derive(Default)]
pub(super) struct PairingStatus {
    pub handle: Option<Uuid>,
    pub fingerprint: Option<String>,
    pub phone_confirmed: bool,
}

pub(super) struct Pairing {
    store: WifiPeerStore,
    live: Mutex<Option<LivePeer>>,
    #[cfg(all(test, target_os = "macos"))]
    activation_pause: Mutex<Option<ActivationPause>>,
}

#[cfg(all(test, target_os = "macos"))]
struct ActivationPause {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

impl Pairing {
    pub(super) fn new(store: WifiPeerStore) -> Self {
        Self {
            store,
            live: Mutex::new(None),
            #[cfg(all(test, target_os = "macos"))]
            activation_pause: Mutex::new(None),
        }
    }

    pub(super) fn close(&self) {
        self.live.lock().unwrap().take();
    }

    fn retire(&self, id: Uuid) {
        let mut live = self.live.lock().unwrap();
        if live.as_ref().is_some_and(|peer| peer.id == id) {
            live.take();
        }
    }

    pub(super) fn status(&self) -> PairingStatus {
        let live = self.live.lock().unwrap();
        let Some(peer) = live.as_ref().filter(|peer| {
            Instant::now() < peer.expires
                && matches!(
                    peer.stage,
                    Stage::Comparing | Stage::Confirmed | Stage::Approved | Stage::AwaitingPin
                )
        }) else {
            return PairingStatus::default();
        };
        PairingStatus {
            handle: Some(peer.id),
            fingerprint: Some(peer.fingerprint.clone()),
            phone_confirmed: matches!(
                peer.stage,
                Stage::Confirmed | Stage::Approved | Stage::AwaitingPin
            ),
        }
    }

    pub(super) async fn paired_phone(&self) -> Result<Option<Uuid>, WifiListenerIssue> {
        self.store
            .run(|db, _| wifi_peers::active(db))
            .await
            .map_err(|_| WifiListenerIssue::PairingUnavailable)
    }

    pub(super) fn decide(
        &self,
        id: Uuid,
        fingerprint: &str,
        approve: bool,
    ) -> Result<(), WifiListenerIssue> {
        let mut live = self.live.lock().unwrap();
        let peer = live
            .as_mut()
            .filter(|peer| {
                peer.id == id && Instant::now() < peer.expires && peer.fingerprint == fingerprint
            })
            .ok_or(WifiListenerIssue::PairingNotPending)?;
        match (approve, peer.stage) {
            (true, Stage::Confirmed) => peer.stage = Stage::Approved,
            (true, Stage::Comparing) => return Err(WifiListenerIssue::PhoneNotConfirmed),
            (false, Stage::Comparing | Stage::Confirmed | Stage::Approved | Stage::AwaitingPin) => {
                live.take();
            }
            _ => return Err(WifiListenerIssue::PairingNotPending),
        }
        Ok(())
    }

    pub(super) async fn revoke(self: &Arc<Self>, id: Uuid) -> Result<(), WifiListenerIssue> {
        let pairing = Arc::clone(self);
        let revoked = self
            .store
            .run(move |db, cancelled| {
                let tx = wifi_peers::transaction(db)?;
                let Some(key) = wifi_peers::revoke(&tx, id)? else {
                    return Ok(false);
                };
                if cancelled() {
                    return Ok(false);
                }
                wifi_peers::commit(tx)?;
                let mut live = pairing.live.lock().unwrap();
                if live.as_ref().is_some_and(|peer| peer.key == key) {
                    live.take();
                }
                Ok(true)
            })
            .await
            .map_err(|_| WifiListenerIssue::PairingUnavailable)?;
        revoked
            .then_some(())
            .ok_or(WifiListenerIssue::PhoneNotPaired)
    }

    async fn admit(self: &Arc<Self>, id: Uuid, pin: PinStatus) -> Result<Stage, WireError> {
        let pairing = Arc::clone(self);
        self.store
            .run(move |db, cancelled| {
                let Some(key) = pairing
                    .peer_key(id, Stage::Checking)
                    .filter(|_| !cancelled())
                else {
                    return Ok(None);
                };
                let stage = match wifi_peers::record(db, &key)? {
                    Some(true) => return Ok(None),
                    Some(false) if pin == PinStatus::PinnedMatch => {
                        if cancelled() || !wifi_peers::touch(db, &key)? {
                            return Ok(None);
                        }
                        Stage::Authorized
                    }
                    _ => Stage::Comparing,
                };
                Ok(pairing.advance(id, Stage::Checking, stage).then_some(stage))
            })
            .await
            .map_err(|_| WireError::Closed)?
            .ok_or(WireError::Closed)
    }

    async fn finish(
        self: &Arc<Self>,
        id: Uuid,
        submission: Option<Arc<Mutex<()>>>,
        probe: impl FnOnce() -> ReadState + Send + 'static,
    ) -> Result<Activation, WireError> {
        let pairing = Arc::clone(self);
        let saved = self
            .store
            .run(move |db, cancelled| {
                let Some(key) = pairing
                    .peer_key(id, Stage::AwaitingPin)
                    .filter(|_| !cancelled())
                else {
                    return Ok(None);
                };
                // Acquire the catalog write lock before the activation check.
                // In rollback-journal mode this also waits out existing readers.
                let proposal = db
                    .transaction_with_behavior(TransactionBehavior::Exclusive)
                    .map_err(|_| ProductIssue::CatalogUnavailable)?;
                if !wifi_peers::approve(&proposal, &key)? {
                    return Ok(None);
                }
                #[cfg(all(test, target_os = "macos"))]
                pairing.pause_activation();
                // Listener retirement takes this fence before closing the live handle.
                let _submission = submission.as_ref().map(|lock| lock.lock().unwrap());
                let mut live = pairing.live.lock().unwrap();
                let Some(peer) =
                    current(&mut live, id, Stage::AwaitingPin).filter(|_| !cancelled())
                else {
                    return Ok(None);
                };
                match probe() {
                    ReadState::Closed => return Ok(None),
                    // A frame can precede EOF. Let the channel decode it before activation.
                    ReadState::Data => return Ok(Some(Activation::ReadPending)),
                    ReadState::Idle => {}
                }
                // The live handle owns activation from this check through commit.
                // Before this point the writes are only an uncommitted proposal.
                wifi_peers::commit(proposal)?;
                peer.stage = Stage::Authorized;
                Ok(Some(Activation::Applied))
            })
            .await;
        if let Ok(Some(outcome)) = saved {
            return Ok(outcome);
        }
        // @invariant: A failed settlement invalidates this exact handle before the caller can continue.
        self.retire(id);
        Err(WireError::Closed)
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn block_activation_fixture(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, blocked) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        *self.activation_pause.lock().unwrap() = Some(ActivationPause {
            entered,
            release: wait,
        });
        (blocked, release)
    }

    #[cfg(all(test, target_os = "macos"))]
    fn pause_activation(&self) {
        let pause = self.activation_pause.lock().unwrap().take();
        if let Some(pause) = pause {
            let _ = pause.entered.send(());
            let _ = pause.release.blocking_recv();
        }
    }

    fn pairing_reply(
        &self,
        id: Uuid,
        expected_pin: PinStatus,
        message: Message,
    ) -> Result<Message, WireError> {
        let mut live = self.live.lock().unwrap();
        let peer = live
            .as_mut()
            .filter(|peer| peer.id == id && Instant::now() < peer.expires)
            .ok_or(WireError::Closed)?;
        match (peer.stage, message) {
            (Stage::Comparing, Message::PhoneConfirmed) => {
                peer.stage = Stage::Confirmed;
                Ok(Message::PairingPending)
            }
            (Stage::Comparing | Stage::Confirmed, Message::PhoneHello(pin))
                if pin == expected_pin =>
            {
                Ok(Message::PairingPending)
            }
            (Stage::Approved, Message::PhoneHello(pin)) if pin == expected_pin => {
                peer.stage = Stage::AwaitingPin;
                Ok(Message::HostHello)
            }
            _ => Err(WireError::Message),
        }
    }

    fn peer_key(&self, id: Uuid, stage: Stage) -> Option<[u8; 32]> {
        current(&mut self.live.lock().unwrap(), id, stage).map(|peer| peer.key)
    }

    fn advance(&self, id: Uuid, from: Stage, to: Stage) -> bool {
        let mut live = self.live.lock().unwrap();
        let Some(peer) = current(&mut live, id, from) else {
            return false;
        };
        peer.stage = to;
        true
    }
}

fn current(live: &mut Option<LivePeer>, id: Uuid, stage: Stage) -> Option<&mut LivePeer> {
    live.as_mut()
        .filter(|peer| peer.id == id && peer.stage == stage && Instant::now() < peer.expires)
}

struct Retire(Arc<Pairing>, Uuid);

impl Drop for Retire {
    fn drop(&mut self) {
        self.0.retire(self.1);
    }
}

pub(super) async fn respond_observer<S: PeerStream>(
    stream: S,
    identity: &StaticIdentity,
    pairing: Arc<Pairing>,
    admission: impl Fn() -> RuntimeAdmission + Clone + Send + Sync + 'static,
    authority: Option<impl ObserverAuthority>,
) -> Result<(), WireError> {
    if admission() == RuntimeAdmission::Closed {
        return Err(WireError::Closed);
    }
    let stream = wifi_observer::PeerTransport::new(stream);
    let probe = Arc::new(stream.admission_probe());
    let mut channel = Channel::handshake(stream, Role::Host, identity).await?;
    let Message::PhoneHello(pin) = channel.next_pairing_message().await? else {
        return Err(WireError::Message);
    };
    let id = Uuid::new_v4();
    let key = *channel.peer_static();
    let expires = channel.approval_deadline();
    let submission = authority
        .as_ref()
        .and_then(ObserverAuthority::writer_submission);
    let (cancel, mut retired) = oneshot::channel();
    {
        let mut live = pairing.live.lock().unwrap();
        if admission() == RuntimeAdmission::Closed || live.is_some() {
            return Err(WireError::Closed);
        }
        *live = Some(LivePeer {
            id,
            key,
            fingerprint: channel.fingerprint(),
            expires,
            stage: Stage::Checking,
            _cancel_on_remove: cancel,
        });
    }
    let _retire = Retire(Arc::clone(&pairing), id);
    tokio::select! {
        biased;
        _ = &mut retired => return Err(WireError::Closed),
        // Channel frame deadlines do not cover time spent waiting on the catalog.
        _ = sleep_until(expires) => return Err(WireError::Timeout),
        result = async {
            let stage = pairing.admit(id, pin).await?;
            channel.send(Message::HostHello).await?;
            if stage != Stage::Authorized {
                channel.send(Message::PairingPending).await?;
                loop {
                    let message = channel.next_pairing_message().await?;
                    let reply = pairing.pairing_reply(id, pin, message)?;
                    channel.send(reply).await?;
                    if reply == Message::HostHello {
                        break;
                    }
                }
                if channel.next_pairing_message().await? != Message::PinStored {
                    return Err(WireError::Message);
                }
                loop {
                    let check_listener = admission.clone();
                    let check_transport = Arc::clone(&probe);
                    let finish = pairing.finish(id, submission.cloned(), move || {
                        if check_listener() == RuntimeAdmission::Closed {
                            return ReadState::Closed;
                        }
                        check_transport()
                    });
                    // The channel handles heartbeats between activation attempts.
                    match channel.next_observer_event(finish).await? {
                        ObserverEvent::Ready(saved) => {
                            if saved? == Activation::Applied {
                                break;
                            }
                        }
                        ObserverEvent::Message(_) => return Err(WireError::Message),
                    }
                }
            }
            if admission() == RuntimeAdmission::Closed {
                return Err(WireError::Closed);
            }
            channel.send(Message::HostHello).await
        } => result?,
    }
    let deadline = channel.lifetime_deadline();
    {
        let mut live = pairing.live.lock().unwrap();
        let peer = current(&mut live, id, Stage::Authorized).ok_or(WireError::Closed)?;
        peer.expires = deadline;
    }
    tokio::select! {
        biased;
        _ = retired => Err(WireError::Closed),
        _ = sleep_until(deadline) => Err(WireError::Timeout),
        result = wifi_observer::serve(channel, move || probe(), authority, admission, || {
            pairing.peer_key(id, Stage::Authorized).is_some()
        }) => result,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[tokio::test]
    async fn expired_pin_acknowledgment_retires_handle_without_approval() {
        let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
        let id = Uuid::new_v4();
        let (cancel, mut retired) = oneshot::channel();
        *pairing.live.lock().unwrap() = Some(LivePeer {
            id,
            key: [2; 32],
            fingerprint: "fixture fingerprint".into(),
            expires: Instant::now(),
            stage: Stage::AwaitingPin,
            _cancel_on_remove: cancel,
        });

        assert_eq!(
            pairing.finish(id, None, || ReadState::Idle).await,
            Err(WireError::Closed)
        );
        assert_eq!(
            retired.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
        assert_eq!(pairing.paired_phone().await.unwrap(), None);
        assert!(pairing.peer_key(id, Stage::Authorized).is_none());
    }

    #[tokio::test]
    async fn failed_pin_commit_retires_handle_and_preserves_approval() {
        const APPROVED_KEY: [u8; 32] = [1; 32];
        let store = WifiPeerStore::memory();
        let approved = store
            .run(|db, _| {
                let tx = wifi_peers::transaction(db)?;
                assert!(wifi_peers::approve(&tx, &APPROVED_KEY)?);
                wifi_peers::commit(tx)?;
                // @invariant: Deferred SQL constraint is exercised after the writes.
                db.execute_batch(
                    "PRAGMA foreign_keys = ON;
                     CREATE TABLE fixture_parent (id INTEGER PRIMARY KEY);
                     CREATE TABLE fixture_child (
                         parent_id INTEGER REFERENCES fixture_parent(id) DEFERRABLE INITIALLY DEFERRED
                     );
                     CREATE TRIGGER fixture_fail_wifi_commit AFTER INSERT ON wifi_peers BEGIN
                         INSERT INTO fixture_child VALUES (1);
                     END;",
                )
                .unwrap();
                wifi_peers::active(db)
            })
            .await
            .unwrap();
        assert!(approved.is_some());

        let pairing = Arc::new(Pairing::new(store));
        let (cancel, mut retired) = oneshot::channel();
        let id = Uuid::new_v4();
        let key = [2; 32];
        *pairing.live.lock().unwrap() = Some(LivePeer {
            id,
            key,
            fingerprint: "fixture fingerprint".into(),
            expires: Instant::now() + Duration::from_secs(60),
            stage: Stage::AwaitingPin,
            _cancel_on_remove: cancel,
        });

        assert_eq!(
            pairing.finish(id, None, || ReadState::Data).await,
            Ok(Activation::ReadPending)
        );
        assert_eq!(pairing.status().handle, Some(id));
        assert_eq!(pairing.paired_phone().await.unwrap(), approved);
        assert_eq!(
            pairing.finish(id, None, || ReadState::Idle).await,
            Err(WireError::Closed)
        );
        assert!(pairing.status().handle.is_none());
        assert_eq!(
            retired.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
        assert!(pairing.peer_key(id, Stage::Authorized).is_none());
        assert_eq!(
            pairing.finish(id, None, || ReadState::Idle).await,
            Err(WireError::Closed)
        );
        assert_eq!(pairing.paired_phone().await.unwrap(), approved);
        assert_eq!(
            pairing
                .store
                .run(move |db, _| wifi_peers::record(db, &key))
                .await
                .unwrap(),
            None
        );
    }
}
