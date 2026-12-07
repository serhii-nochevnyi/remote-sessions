use crate::{
    catalog::{WifiPeerStore, wifi_peers},
    wifi_listener::{RuntimeAdmission, WifiListenerIssue},
    wifi_observer::{self, ObserverAuthority, PeerStream},
};
use remote_sessions_protocol::{
    wifi_keystore::StaticIdentity,
    wifi_wire::{Channel, Message, PinStatus, Role, WireError},
};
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
    CommittingPin,
    Authorized,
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
}

impl Pairing {
    pub(super) fn new(store: WifiPeerStore) -> Self {
        Self {
            store,
            live: Mutex::new(None),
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

    async fn finish(self: &Arc<Self>, id: Uuid) -> Result<(), WireError> {
        let pairing = Arc::clone(self);
        let saved = self
            .store
            .run(move |db, cancelled| {
                let Some(key) = pairing
                    .peer_key(id, Stage::AwaitingPin)
                    .filter(|_| !cancelled())
                else {
                    return Ok(false);
                };
                let tx = wifi_peers::transaction(db)?;
                // Admit the durable operation while this handle is current.
                // Closing the listener remains independent of the SQL commit.
                if !wifi_peers::approve(&tx, &key)?
                    || cancelled()
                    || !pairing.advance(id, Stage::AwaitingPin, Stage::CommittingPin)
                {
                    return Ok(false);
                }
                wifi_peers::commit(tx)?;
                Ok(pairing.advance(id, Stage::CommittingPin, Stage::Authorized))
            })
            .await;
        if matches!(saved, Ok(true)) {
            return Ok(());
        }
        // @invariant: A failed settlement invalidates this exact handle before the caller can continue.
        self.retire(id);
        Err(WireError::Closed)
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
    admission: impl Fn() -> RuntimeAdmission + Send,
    authority: Option<impl ObserverAuthority>,
) -> Result<(), WireError> {
    if admission() == RuntimeAdmission::Closed {
        return Err(WireError::Closed);
    }
    let stream = wifi_observer::PeerTransport::new(stream);
    let probe = stream.admission_probe();
    let mut channel = Channel::handshake(stream, Role::Host, identity).await?;
    let Message::PhoneHello(pin) = channel.next_pairing_message().await? else {
        return Err(WireError::Message);
    };
    let id = Uuid::new_v4();
    let key = *channel.peer_static();
    let expires = channel.approval_deadline();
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
                pairing.finish(id).await?;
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
        result = wifi_observer::serve(channel, probe, authority, admission, || {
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

        assert_eq!(pairing.finish(id).await, Err(WireError::Closed));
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

        assert_eq!(pairing.finish(id).await, Err(WireError::Closed));
        assert!(pairing.status().handle.is_none());
        assert_eq!(
            retired.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
        assert!(pairing.peer_key(id, Stage::Authorized).is_none());
        assert_eq!(pairing.finish(id).await, Err(WireError::Closed));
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
