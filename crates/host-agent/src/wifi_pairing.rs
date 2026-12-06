use crate::{
    catalog::{WifiPeerStore, wifi_peers},
    wifi_listener::WifiListenerIssue,
};
use remote_sessions_protocol::{
    wifi_keystore::StaticIdentity,
    wifi_wire::{Channel, Message, PinStatus, Role, WireError},
};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::oneshot,
    time::Instant,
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

struct LivePeer {
    id: Uuid,
    key: [u8; 32],
    // The fingerprint comes from this channel's Noise transcript. The wire
    // codec checks the transcript binding again on PhoneConfirmed and PinStored.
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
    #[cfg(test)]
    inventory_probe: Option<Box<dyn Fn() + Send + Sync>>,
}

impl Pairing {
    pub(super) fn new(store: WifiPeerStore) -> Self {
        Self {
            store,
            live: Mutex::new(None),
            #[cfg(test)]
            inventory_probe: None,
        }
    }

    #[cfg(test)]
    pub(super) fn with_inventory_probe(mut self, probe: impl Fn() + Send + Sync + 'static) -> Self {
        self.inventory_probe = Some(Box::new(probe));
        self
    }

    pub(super) fn close(&self) {
        self.live.lock().unwrap().take();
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
                // Serialize publication of revocation with every application dispatch.
                let mut live = pairing.live.lock().unwrap();
                if cancelled() {
                    return Ok(false);
                }
                wifi_peers::commit(tx)?;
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

    async fn admit(
        self: &Arc<Self>,
        id: Uuid,
        key: [u8; 32],
        pin: PinStatus,
    ) -> Result<Stage, WireError> {
        let pairing = Arc::clone(self);
        self.store
            .run(move |db, cancelled| {
                let mut live = pairing.live.lock().unwrap();
                let Some(peer) = current(&mut live, id, Stage::Checking).filter(|_| !cancelled())
                else {
                    return Ok(None);
                };
                peer.stage = match wifi_peers::record(db, &key)? {
                    Some(true) => return Ok(None),
                    Some(false) if pin == PinStatus::PinnedMatch => {
                        if !wifi_peers::touch(db, &key)? {
                            return Ok(None);
                        }
                        Stage::Authorized
                    }
                    _ => Stage::Comparing,
                };
                Ok(Some(peer.stage))
            })
            .await
            .map_err(|_| WireError::Closed)?
            .ok_or(WireError::Closed)
    }

    async fn finish(self: &Arc<Self>, id: Uuid, key: [u8; 32]) -> Result<(), WireError> {
        let pairing = Arc::clone(self);
        let saved = self
            .store
            .run(move |db, cancelled| {
                let tx = wifi_peers::transaction(db)?;
                if !wifi_peers::approve(&tx, &key)? {
                    return Ok(false);
                }
                let mut live = pairing.live.lock().unwrap();
                let Some(peer) =
                    current(&mut live, id, Stage::AwaitingPin).filter(|_| !cancelled())
                else {
                    return Ok(false);
                };
                wifi_peers::commit(tx)?;
                peer.stage = Stage::Authorized;
                Ok(true)
            })
            .await
            .map_err(|_| WireError::Closed)?;
        saved.then_some(()).ok_or(WireError::Closed)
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

    fn dispatch(&self, id: Uuid, message: Message) -> Result<Message, WireError> {
        let mut live = self.live.lock().unwrap();
        current(&mut live, id, Stage::Authorized).ok_or(WireError::Closed)?;

        // The landed codec has no inventory messages. Exercise authority at
        // this boundary with an explicit fixture and a reserved test exchange.
        #[cfg(test)]
        if message == Message::PhoneHello(PinStatus::PinnedMatch)
            && let Some(probe) = &self.inventory_probe
        {
            probe();
            return Ok(Message::PairingPending);
        }
        let _ = message;
        Err(WireError::Message)
    }
}

fn current(live: &mut Option<LivePeer>, id: Uuid, stage: Stage) -> Option<&mut LivePeer> {
    live.as_mut()
        .filter(|peer| peer.id == id && peer.stage == stage && Instant::now() < peer.expires)
}

struct Retire(Arc<Pairing>, Uuid);

impl Drop for Retire {
    fn drop(&mut self) {
        let mut live = self.0.live.lock().unwrap();
        if live.as_ref().is_some_and(|peer| peer.id == self.1) {
            live.take();
        }
    }
}

pub(super) async fn respond<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    identity: &StaticIdentity,
    pairing: Arc<Pairing>,
    listening: &AtomicBool,
) -> Result<(), WireError> {
    let mut channel = Channel::handshake(stream, Role::Host, identity).await?;
    let Message::PhoneHello(pin) = channel.next_pairing_message().await? else {
        return Err(WireError::Message);
    };
    let id = Uuid::new_v4();
    let key = *channel.peer_static();
    let (cancel, retired) = oneshot::channel();
    {
        let mut live = pairing.live.lock().unwrap();
        if !listening.load(Ordering::Acquire) || live.is_some() {
            return Err(WireError::Closed);
        }
        *live = Some(LivePeer {
            id,
            key,
            fingerprint: channel.fingerprint(),
            expires: channel.approval_deadline(),
            stage: Stage::Checking,
            _cancel_on_remove: cancel,
        });
    }
    let _retire = Retire(Arc::clone(&pairing), id);
    tokio::select! {
        biased;
        _ = retired => Err(WireError::Closed),
        result = async {
            let stage = pairing.admit(id, key, pin).await?;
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
                pairing.finish(id, key).await?;
            }
            // In the negotiated sequence a second greeting acknowledges
            // trust. Liveness stays inside Channel, outside app dispatch.
            channel.send(Message::HostHello).await?;
            loop {
                let message = channel.next_pairing_message().await?;
                let reply = pairing.dispatch(id, message)?;
                channel.send(reply).await?;
            }
        } => result,
    }
}
