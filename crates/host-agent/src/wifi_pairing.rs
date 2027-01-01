use crate::{
    catalog::{WifiPeerStore, wifi_peers},
    model::ProductIssue,
    wifi_listener::{ListenerControl, WifiListenerIssue},
    wifi_observer::{self, ObserverAuthority, PeerStream, ReadState},
};
use remote_sessions_protocol::{
    wifi_keystore::StaticIdentity,
    wifi_wire::{Channel, Message, ObserverEvent, PinStatus, Role, TrialConnectionId, WireError},
};
use rusqlite::{Connection, OptionalExtension, TransactionBehavior, params};
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicU64, Ordering},
};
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
    Activating,
    Authorized,
}

#[derive(Debug, Eq, PartialEq)]
enum Activation {
    Applied(Option<Uuid>),
    ReadPending,
}

struct LivePeer {
    id: Uuid,
    generation: Arc<ListenerControl>,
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

#[derive(Clone, Copy)]
pub(super) struct PairingCatalogStatus {
    revision: u64,
    phone: Result<Option<Uuid>, WifiListenerIssue>,
}

pub(super) struct Pairing {
    store: WifiPeerStore,
    live: Mutex<Option<LivePeer>>,
    catalog_revision: AtomicU64,
    #[cfg(all(test, target_os = "macos"))]
    catalog_status_pause: Mutex<Option<LookupPause>>,
    #[cfg(all(test, target_os = "macos"))]
    revoke_pause: Mutex<Option<LookupPause>>,
    #[cfg(all(test, target_os = "macos"))]
    lookup_pause: Mutex<Option<LookupPause>>,
    #[cfg(all(test, target_os = "macos"))]
    activation_pause: Mutex<Option<ActivationPause>>,
}

#[cfg(all(test, target_os = "macos"))]
struct LookupPause {
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

#[cfg(all(test, target_os = "macos"))]
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum ActivationPoint {
    BeforeAdmission,
    AfterAdmission,
}

#[cfg(all(test, target_os = "macos"))]
struct ActivationPause {
    point: ActivationPoint,
    entered: oneshot::Sender<()>,
    release: oneshot::Receiver<()>,
}

impl Pairing {
    pub(super) fn new(store: WifiPeerStore) -> Self {
        Self {
            store,
            live: Mutex::new(None),
            catalog_revision: AtomicU64::new(0),
            #[cfg(all(test, target_os = "macos"))]
            catalog_status_pause: Mutex::new(None),
            #[cfg(all(test, target_os = "macos"))]
            revoke_pause: Mutex::new(None),
            #[cfg(all(test, target_os = "macos"))]
            lookup_pause: Mutex::new(None),
            #[cfg(all(test, target_os = "macos"))]
            activation_pause: Mutex::new(None),
        }
    }

    pub(super) fn close_generation(&self, generation: &Arc<ListenerControl>) {
        let mut live = self.live.lock().unwrap();
        if live
            .as_ref()
            .is_some_and(|peer| Arc::ptr_eq(&peer.generation, generation))
        {
            live.take();
        }
    }

    fn retire(&self, id: Uuid, generation: &Arc<ListenerControl>) {
        let mut live = self.live.lock().unwrap();
        if live
            .as_ref()
            .is_some_and(|peer| peer.id == id && Arc::ptr_eq(&peer.generation, generation))
        {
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

    pub(super) async fn catalog_status(self: &Arc<Self>) -> PairingCatalogStatus {
        let started_revision = self.catalog_revision.load(Ordering::Acquire);
        let pairing = Arc::clone(self);
        let status = self
            .store
            .run(move |db, _| {
                let phone = wifi_peers::active(db)?;
                Ok(PairingCatalogStatus {
                    revision: pairing.catalog_revision.load(Ordering::Acquire),
                    phone: Ok(phone),
                })
            })
            .await
            .unwrap_or(PairingCatalogStatus {
                revision: started_revision,
                phone: Err(WifiListenerIssue::PairingUnavailable),
            });
        #[cfg(all(test, target_os = "macos"))]
        {
            let pause = self.catalog_status_pause.lock().unwrap().take();
            if let Some(pause) = pause {
                let _ = pause.entered.send(());
                let _ = pause.release.await;
            }
        }
        status
    }

    pub(super) fn current_catalog_phone(
        &self,
        status: PairingCatalogStatus,
    ) -> Option<Result<Option<Uuid>, WifiListenerIssue>> {
        (status.revision == self.catalog_revision.load(Ordering::Acquire)).then_some(status.phone)
    }

    #[cfg(target_os = "macos")]
    pub(super) fn catalog_phone_present(&self, status: PairingCatalogStatus) -> Option<bool> {
        self.current_catalog_phone(status)?
            .ok()
            .map(|phone| phone.is_some())
    }

    #[cfg(test)]
    pub(super) async fn paired_phone(self: &Arc<Self>) -> Result<Option<Uuid>, WifiListenerIssue> {
        self.catalog_status().await.phone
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

    pub(super) async fn revoke(self: &Arc<Self>, id: Uuid) -> Result<Uuid, WifiListenerIssue> {
        let pairing = Arc::clone(self);
        let result = self
            .store
            .run(move |db, cancelled| {
                let tx = wifi_peers::transaction(db)?;
                let Some(key) = wifi_peers::revoke(&tx, id)? else {
                    return Ok(Err(WifiListenerIssue::PhoneNotPaired));
                };
                if cancelled() {
                    return Ok(Err(WifiListenerIssue::PairingUnavailable));
                }
                pairing.catalog_revision.fetch_add(1, Ordering::AcqRel);
                wifi_peers::commit(tx)?;
                {
                    let mut live = pairing.live.lock().unwrap();
                    if live.as_ref().is_some_and(|peer| peer.key == key) {
                        live.take();
                    }
                }
                // @invariant: Read back the committed row for this exact device and key on the catalog lane.
                let revoked = db
                    .query_row(
                        "SELECT revoked FROM wifi_peers WHERE device_id = ?1 AND public_key = ?2",
                        params![id.to_string(), key.as_slice()],
                        |row| row.get::<_, bool>(0),
                    )
                    .optional()
                    .map_err(|_| ProductIssue::CatalogUnavailable)?;
                Ok(if revoked == Some(true) && !cancelled() {
                    Ok(id)
                } else {
                    Err(WifiListenerIssue::PairingUnavailable)
                })
            })
            .await
            .map_err(|_| WifiListenerIssue::PairingUnavailable)?;
        #[cfg(all(test, target_os = "macos"))]
        {
            let pause = self.revoke_pause.lock().unwrap().take();
            if let Some(pause) = pause {
                let _ = pause.entered.send(());
                let _ = pause.release.await;
            }
        }
        result
    }

    async fn lookup_stage(
        self: &Arc<Self>,
        id: Uuid,
        pin: PinStatus,
    ) -> Result<(Stage, Option<Uuid>), WireError> {
        let pairing = Arc::clone(self);
        self.store
            .run(move |db, cancelled| {
                let Some(key) = pairing
                    .peer_key(id, Stage::Checking)
                    .filter(|_| !cancelled())
                else {
                    return Ok(None);
                };
                let decision = match wifi_peers::record(db, &key)? {
                    Some(true) => return Ok(None),
                    Some(false) if pin == PinStatus::PinnedMatch => {
                        if cancelled() || !wifi_peers::touch(db, &key)? {
                            return Ok(None);
                        }
                        (Stage::Authorized, approved_phone_id(db, &key))
                    }
                    _ => (Stage::Comparing, None),
                };
                #[cfg(all(test, target_os = "macos"))]
                {
                    let pause = pairing.lookup_pause.lock().unwrap().take();
                    if let Some(pause) = pause {
                        let _ = pause.entered.send(());
                        let _ = pause.release.blocking_recv();
                    }
                }
                Ok(Some(decision))
            })
            .await
            .map_err(|_| WireError::Closed)?
            .ok_or(WireError::Closed)
    }

    async fn finish(
        self: &Arc<Self>,
        id: Uuid,
        generation: &Arc<ListenerControl>,
        probe: impl FnOnce() -> ReadState + Send + 'static,
    ) -> Result<Activation, WireError> {
        #[cfg(all(test, target_os = "macos"))]
        if let Some(pause) = self.take_activation_pause(ActivationPoint::BeforeAdmission) {
            tokio::spawn(async move {
                let _ = pause.entered.send(());
                let _ = pause.release.await;
            })
            .await
            .map_err(|_| WireError::Closed)?;
        }
        if !generation.listening.verify_pairing().await {
            self.retire(id, generation);
            return Err(WireError::Closed);
        }
        let pairing = Arc::clone(self);
        let pending_generation = Arc::clone(generation);
        let saved = self
            .store
            .run(move |db, cancelled| {
                let Some(key) = pairing
                    .peer_key(id, Stage::AwaitingPin)
                    .filter(|_| !cancelled())
                else {
                    return Ok(None);
                };
                let proposal = db
                    .transaction_with_behavior(TransactionBehavior::Exclusive)
                    .map_err(|_| ProductIssue::CatalogUnavailable)?;
                if !wifi_peers::approve(&proposal, &key)? {
                    return Ok(None);
                }
                {
                    let _submission = pending_generation.submission.lock().unwrap();
                    let mut live = pairing.live.lock().unwrap();
                    let Some(peer) = current(&mut live, id, Stage::AwaitingPin).filter(|peer| {
                        peer.key == key && Arc::ptr_eq(&peer.generation, &pending_generation)
                    }) else {
                        return Ok(None);
                    };
                    let read = pending_generation
                        .listening
                        .pairing_submission(probe, |read| {
                            if cancelled() || Instant::now() >= peer.expires {
                                return ReadState::Closed;
                            }
                            if matches!(read, ReadState::Idle) {
                                peer.stage = Stage::Activating;
                                pairing.catalog_revision.fetch_add(1, Ordering::AcqRel);
                            }
                            read
                        })
                        .unwrap_or(ReadState::Closed);
                    match read {
                        ReadState::Closed => return Ok(None),
                        ReadState::Data => return Ok(Some(Activation::ReadPending)),
                        ReadState::Idle => {}
                    }
                }
                #[cfg(all(test, target_os = "macos"))]
                pairing.pause_activation(ActivationPoint::AfterAdmission);
                let approved_peer = approved_phone_id(&proposal, &key);
                wifi_peers::commit(proposal)?;
                Ok(Some(Activation::Applied(approved_peer)))
            })
            .await;
        match saved {
            Ok(Some(Activation::ReadPending)) => return Ok(Activation::ReadPending),
            Ok(Some(Activation::Applied(approved_peer)))
                if generation.listening.verify_pairing().await =>
            {
                let _submission = generation.submission.lock().unwrap();
                let mut live = self.live.lock().unwrap();
                if let Some(_runtime) = generation.listening.runtime_submission()
                    && let Some(peer) = current(&mut live, id, Stage::Activating)
                        .filter(|peer| Arc::ptr_eq(&peer.generation, generation))
                {
                    peer.stage = Stage::Authorized;
                    return Ok(Activation::Applied(approved_peer));
                }
            }
            _ => {}
        }
        self.retire(id, generation);
        Err(WireError::Closed)
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn block_catalog_status_fixture(
        &self,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, blocked) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        *self.catalog_status_pause.lock().unwrap() = Some(LookupPause {
            entered,
            release: wait,
        });
        (blocked, release)
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn block_revoke_fixture(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, blocked) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        *self.revoke_pause.lock().unwrap() = Some(LookupPause {
            entered,
            release: wait,
        });
        (blocked, release)
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn block_lookup_fixture(&self) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, blocked) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        *self.lookup_pause.lock().unwrap() = Some(LookupPause {
            entered,
            release: wait,
        });
        (blocked, release)
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn checking_peer_fixture(&self) -> Option<Uuid> {
        self.live
            .lock()
            .unwrap()
            .as_ref()
            .filter(|peer| peer.stage == Stage::Checking)
            .map(|peer| peer.id)
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn block_activation_fixture(
        &self,
        point: ActivationPoint,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, blocked) = oneshot::channel();
        let (release, wait) = oneshot::channel();
        *self.activation_pause.lock().unwrap() = Some(ActivationPause {
            point,
            entered,
            release: wait,
        });
        (blocked, release)
    }

    #[cfg(all(test, target_os = "macos"))]
    fn pause_activation(&self, point: ActivationPoint) {
        if let Some(pause) = self.take_activation_pause(point) {
            let _ = pause.entered.send(());
            let _ = pause.release.blocking_recv();
        }
    }

    #[cfg(all(test, target_os = "macos"))]
    fn take_activation_pause(&self, point: ActivationPoint) -> Option<ActivationPause> {
        let mut slot = self.activation_pause.lock().unwrap();
        if slot.as_ref().is_some_and(|pause| pause.point == point) {
            slot.take()
        } else {
            None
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
}

fn approved_phone_id(db: &Connection, key: &[u8; 32]) -> Option<Uuid> {
    // @security: Record the approved identity for trial evidence without changing admission.
    let id: String = db
        .query_row(
            "SELECT device_id FROM wifi_peers WHERE public_key = ?1 AND revoked = 0",
            [key],
            |row| row.get(0),
        )
        .ok()?;
    Uuid::parse_str(&id).ok()
}

fn current(live: &mut Option<LivePeer>, id: Uuid, stage: Stage) -> Option<&mut LivePeer> {
    live.as_mut()
        .filter(|peer| peer.id == id && peer.stage == stage && Instant::now() < peer.expires)
}

struct Retire<'a>(&'a Pairing, Uuid, &'a Arc<ListenerControl>);

impl Drop for Retire<'_> {
    fn drop(&mut self) {
        self.0.retire(self.1, self.2);
    }
}

pub(super) async fn respond_observer<S: PeerStream>(
    stream: S,
    identity: &StaticIdentity,
    pairing: Arc<Pairing>,
    generation: Arc<ListenerControl>,
    authority: Option<impl ObserverAuthority>,
) -> Result<(), WireError> {
    if !generation.listening.verify_pairing().await {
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
    let (cancel, mut retired) = oneshot::channel();
    let verified = tokio::select! {
        biased;
        _ = sleep_until(expires) => return Err(WireError::Timeout),
        verified = generation.listening.verify_pairing() => verified,
    };
    if !verified {
        return Err(WireError::Closed);
    }
    {
        let mut live = pairing.live.lock().unwrap();
        let _runtime = generation
            .listening
            .runtime_submission()
            .ok_or(WireError::Closed)?;
        if live.is_some() {
            return Err(WireError::Closed);
        }
        *live = Some(LivePeer {
            id,
            generation: generation.clone(),
            key,
            fingerprint: channel.fingerprint(),
            expires,
            stage: Stage::Checking,
            _cancel_on_remove: cancel,
        });
    }
    let _retire = Retire(&pairing, id, &generation);
    let (connection, fresh_approval, approved_peer) = tokio::select! {
        biased;
        _ = &mut retired => return Err(WireError::Closed),
        _ = sleep_until(expires) => return Err(WireError::Timeout),
        result = async {
            let (stage, mut approved_peer) = match channel.next_observer_event(pairing.lookup_stage(id, pin)).await? {
                ObserverEvent::Ready(stage) => stage?,
                ObserverEvent::Message(_) => return Err(WireError::Message),
            };
            if !generation.listening.verify_pairing().await {
                return Err(WireError::Closed);
            }
            {
                let _submission = generation.submission.lock().unwrap();
                let mut live = pairing.live.lock().unwrap();
                let peer = current(&mut live, id, Stage::Checking)
                    .filter(|peer| Arc::ptr_eq(&peer.generation, &generation))
                    .ok_or(WireError::Closed)?;
                generation
                    .listening
                    .pairing_submission(&*probe, |read| {
                        if matches!(read, ReadState::Closed) || Instant::now() >= peer.expires {
                            return Err(WireError::Closed);
                        }
                        peer.stage = stage;
                        Ok(())
                    })
                    .ok_or(WireError::Closed)??;
            }
            channel.send(Message::HostHello).await?;
            let fresh_approval = stage != Stage::Authorized;
            if fresh_approval {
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
                    let check_transport = Arc::clone(&probe);
                    let finish = pairing.finish(id, &generation, move || check_transport());
                    match channel.next_observer_event(finish).await? {
                        ObserverEvent::Ready(saved) => {
                            if let Activation::Applied(peer) = saved? {
                                approved_peer = peer;
                                break;
                            }
                        }
                        ObserverEvent::Message(_) => return Err(WireError::Message),
                    }
                }
            }
            if !generation.listening.verify_pairing().await {
                return Err(WireError::Closed);
            }
            let connection = TrialConnectionId::from_bytes(Uuid::new_v4().into_bytes())?;
            channel.send_authorized_hello(connection).await?;
            Ok::<_, WireError>((connection, fresh_approval, approved_peer))
        } => result?,
    };
    let deadline = channel.lifetime_deadline();
    {
        let mut live = pairing.live.lock().unwrap();
        let peer = current(&mut live, id, Stage::Authorized).ok_or(WireError::Closed)?;
        peer.expires = deadline;
    }
    observe_host_trust(connection, approved_peer, pin, fresh_approval);
    tokio::select! {
        biased;
        _ = retired => Err(WireError::Closed),
        _ = sleep_until(deadline) => Err(WireError::Timeout),
        result = wifi_observer::serve(channel, connection, move || probe(), authority, &generation, || {
            pairing.peer_key(id, Stage::Authorized).is_some()
        }) => result,
    }
}

fn observe_host_trust(
    connection: TrialConnectionId,
    approved_peer: Option<Uuid>,
    pin: PinStatus,
    fresh_approval: bool,
) {
    #[cfg(target_os = "macos")]
    if let Some(peer) = approved_peer {
        let event = serde_json::json!({
            "trial_connection_id": Uuid::from_bytes(connection.bytes()).simple().to_string(),
            "approved_phone_id": peer.simple().to_string(),
            "pin_status": match pin {
                PinStatus::PinnedMatch => "pinned_match",
                PinStatus::NeedsHostPin => "needs_host_pin",
            },
            "decision": if fresh_approval { "fresh_approval" } else { "existing_approval" },
        });
        let message = std::ffi::CString::new(format!("Wi-Fi trial native host trust {event}"))
            .expect("native trust evidence contains only fixed fields");
        unsafe {
            nix::libc::syslog(nix::libc::LOG_NOTICE, c"%s".as_ptr(), message.as_ptr());
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = (connection, approved_peer, pin, fresh_approval);
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use std::time::Duration;

    fn pending_peer(
        pairing: &Pairing,
        generation: &Arc<ListenerControl>,
        key: [u8; 32],
        expires: Instant,
    ) -> (Uuid, oneshot::Receiver<()>) {
        let id = Uuid::new_v4();
        let (cancel, retired) = oneshot::channel();
        let mut live = pairing.live.lock().unwrap();
        assert!(live.is_none());
        *live = Some(LivePeer {
            id,
            generation: generation.clone(),
            key,
            fingerprint: "fixture fingerprint".into(),
            expires,
            stage: Stage::AwaitingPin,
            _cancel_on_remove: cancel,
        });
        (id, retired)
    }

    #[tokio::test]
    async fn w4_pairing_trust_observes_the_approved_identity() {
        let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
        let generation = Arc::new(ListenerControl::new(None));
        let key = [2; 32];
        let expires = Instant::now() + Duration::from_secs(30);
        let (initial, _retired) = pending_peer(&pairing, &generation, key, expires);
        let Activation::Applied(Some(approved)) = pairing
            .finish(initial, &generation, || ReadState::Idle)
            .await
            .unwrap()
        else {
            panic!("fresh approval did not observe the committed phone ID");
        };
        assert_eq!(pairing.paired_phone().await.unwrap(), Some(approved));
        pairing.retire(initial, &generation);

        for (remote, pin, expected) in [
            (key, PinStatus::PinnedMatch, Some(approved)),
            (key, PinStatus::NeedsHostPin, None),
            ([3; 32], PinStatus::PinnedMatch, None),
        ] {
            let (id, _retired) = pending_peer(&pairing, &generation, remote, expires);
            pairing.live.lock().unwrap().as_mut().unwrap().stage = Stage::Checking;
            let (stage, observed) = pairing.lookup_stage(id, pin).await.unwrap();
            assert_eq!(stage == Stage::Authorized, expected.is_some());
            assert_eq!(observed, expected);
            pairing.retire(id, &generation);
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_pairing_trust_recovers_approved_identity_from_reopened_catalog() {
        use crate::{catalog::CatalogLane, product_launch::ServiceProfiles};

        let CatalogFixture {
            db_path,
            previous,
            _directory,
            ..
        } = CatalogFixture::new().await;
        let state = db_path.parent().unwrap().to_path_buf();
        let lane = CatalogLane::start_fixture(move || Ok(state), ServiceProfiles::new(None), None)
            .await
            .unwrap();
        let pairing = Arc::new(Pairing::new(WifiPeerStore::Installed(lane)));
        let generation = Arc::new(ListenerControl::new(None));
        let (id, _retired) = pending_peer(
            &pairing,
            &generation,
            CatalogFixture::PREVIOUS_KEY,
            Instant::now() + Duration::from_secs(30),
        );
        pairing.live.lock().unwrap().as_mut().unwrap().stage = Stage::Checking;
        let (stage, observed) = pairing
            .lookup_stage(id, PinStatus::PinnedMatch)
            .await
            .unwrap();
        assert!(stage == Stage::Authorized);
        assert_eq!(observed, Some(previous));
    }

    #[cfg(target_os = "macos")]
    pub(crate) struct CatalogFixture {
        pub(crate) db_path: std::path::PathBuf,
        pub(crate) lane: crate::catalog::CatalogLane,
        pub(crate) pairing: Arc<Pairing>,
        pub(crate) previous: Uuid,
        _directory: tempfile::TempDir,
    }

    #[cfg(target_os = "macos")]
    impl CatalogFixture {
        const PREVIOUS_KEY: [u8; 32] = [3; 32];

        pub(crate) async fn new() -> Self {
            use crate::{
                catalog::{CatalogLane, provision},
                product_launch::ServiceProfiles,
            };

            let directory = tempfile::tempdir_in("/tmp").unwrap();
            let state = directory.path().canonicalize().unwrap().join("state");
            provision(&state).unwrap();
            let db_path = state.join("catalog.sqlite3");
            let lane =
                CatalogLane::start_fixture(move || Ok(state), ServiceProfiles::new(None), None)
                    .await
                    .unwrap();
            let store = WifiPeerStore::Installed(lane.clone());
            let previous = store
                .run(|db, _| {
                    let tx = wifi_peers::transaction(db)?;
                    assert!(wifi_peers::approve(&tx, &Self::PREVIOUS_KEY)?);
                    wifi_peers::commit(tx)?;
                    wifi_peers::active(db)
                })
                .await
                .unwrap()
                .unwrap();
            let pairing = Arc::new(Pairing::new(store));
            Self {
                db_path,
                lane,
                pairing,
                previous,
                _directory: directory,
            }
        }

        pub(crate) fn assert_retirement_locks_free(&self, generation: &ListenerControl) {
            assert!(
                generation.submission.try_lock().is_ok(),
                "submission fence held while pairing was paused"
            );
            assert!(
                self.pairing.live.try_lock().is_ok(),
                "live handle lock held while pairing was paused"
            );
        }
    }

    #[tokio::test]
    async fn expired_pin_acknowledgment_retires_handle_without_approval() {
        let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
        let generation = Arc::new(ListenerControl::new(None));
        let (id, mut retired) = pending_peer(&pairing, &generation, [2; 32], Instant::now());

        assert_eq!(
            pairing.finish(id, &generation, || ReadState::Idle).await,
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
        let generation = Arc::new(ListenerControl::new(None));
        let key = [2; 32];
        let (id, mut retired) = pending_peer(
            &pairing,
            &generation,
            key,
            Instant::now() + Duration::from_secs(60),
        );

        assert_eq!(
            pairing.finish(id, &generation, || ReadState::Data).await,
            Ok(Activation::ReadPending)
        );
        assert_eq!(pairing.status().handle, Some(id));
        assert_eq!(pairing.paired_phone().await.unwrap(), approved);
        assert_eq!(
            pairing.finish(id, &generation, || ReadState::Idle).await,
            Err(WireError::Closed)
        );
        assert!(pairing.status().handle.is_none());
        assert_eq!(
            retired.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
        assert!(pairing.peer_key(id, Stage::Authorized).is_none());
        assert_eq!(
            pairing.finish(id, &generation, || ReadState::Idle).await,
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

    #[tokio::test]
    async fn w4_pairing_rechecks_peer_after_disable_endpoint_validation() {
        use crate::w4_review_gate::tests::{activate, expire_active_fixture, fixture_gate};
        use std::{
            pin::Pin,
            task::{Context, Poll, Waker},
        };
        use tokio::io::{AsyncReadExt, AsyncWrite, duplex};

        const PREVIOUS_KEY: [u8; 32] = [1; 32];
        const PENDING_KEY: [u8; 32] = [2; 32];
        let pairing = Arc::new(Pairing::new(WifiPeerStore::memory()));
        let generation = Arc::new(ListenerControl::new(None));
        let expires = Instant::now() + Duration::from_secs(30);
        let (previous, _) = pending_peer(&pairing, &generation, PREVIOUS_KEY, expires);
        let Activation::Applied(Some(approved)) = pairing
            .finish(previous, &generation, || ReadState::Idle)
            .await
            .unwrap()
        else {
            panic!("initial approval did not settle");
        };
        pairing.retire(previous, &generation);

        for buffered in [false, true] {
            let (id, mut retired) = pending_peer(&pairing, &generation, PENDING_KEY, expires);
            let (phone, socket) = duplex(16);
            let mut transport = wifi_observer::PeerTransport::new(socket);
            tokio::select! {
                biased;
                _ = transport.read_u8() => panic!("fixture stream must start idle"),
                _ = std::future::ready(()) => {}
            }
            let probe = transport.admission_probe();
            assert!(matches!(probe(), ReadState::Idle));
            let mut phone = Some(phone);
            generation.before_submission_endpoint_check(move || {
                let mut phone = phone.take().unwrap();
                if buffered {
                    let mut cx = Context::from_waker(Waker::noop());
                    assert!(matches!(
                        Pin::new(&mut phone).poll_write(&mut cx, &[17]),
                        Poll::Ready(Ok(1))
                    ));
                }
            });

            let result = pairing.finish(id, &generation, probe).await;
            if buffered {
                assert_eq!(result, Ok(Activation::ReadPending));
                assert_eq!(pairing.status().handle, Some(id));
                assert_eq!(transport.read_u8().await.unwrap(), 17);
                assert_eq!(transport.read(&mut [0]).await.unwrap(), 0);
                pairing.retire(id, &generation);
            } else {
                assert_eq!(result, Err(WireError::Closed));
            }
            assert_eq!(
                retired.try_recv(),
                Err(oneshot::error::TryRecvError::Closed)
            );
            assert_eq!(pairing.status().handle, None);
            assert_eq!(pairing.paired_phone().await.unwrap(), Some(approved));
            assert_eq!(
                pairing
                    .store
                    .run(|db, _| wifi_peers::record(db, &PENDING_KEY))
                    .await
                    .unwrap(),
                None
            );
        }

        let review = fixture_gate();
        activate(&review, Uuid::new_v4(), Instant::now());
        let generation = Arc::new(ListenerControl::new(Some(review.clone())));
        assert!(generation.runtime_live());
        generation.before_submission_endpoint_check({
            let review = review.clone();
            move || expire_active_fixture(&review)
        });
        let (id, mut retired) = pending_peer(&pairing, &generation, PENDING_KEY, expires);
        assert_eq!(
            pairing.finish(id, &generation, || ReadState::Idle).await,
            Err(WireError::Closed)
        );
        assert_eq!(review.retirements(), 1);
        assert_eq!(
            retired.try_recv(),
            Err(oneshot::error::TryRecvError::Closed)
        );
        assert_eq!(pairing.paired_phone().await.unwrap(), Some(approved));
        assert_eq!(
            pairing
                .store
                .run(|db, _| wifi_peers::record(db, &PENDING_KEY))
                .await
                .unwrap(),
            None
        );

        activate(&review, Uuid::new_v4(), Instant::now());
        let generation = Arc::new(ListenerControl::new(Some(review)));
        assert!(generation.runtime_live());
        let (id, _retired) = pending_peer(&pairing, &generation, PENDING_KEY, expires);
        let Activation::Applied(Some(replacement)) = pairing
            .finish(id, &generation, || ReadState::Idle)
            .await
            .unwrap()
        else {
            panic!("reviewed approval did not settle");
        };
        assert_ne!(replacement, approved);
        assert_eq!(pairing.peer_key(id, Stage::Authorized), Some(PENDING_KEY));
        assert_eq!(pairing.paired_phone().await.unwrap(), Some(replacement));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_pairing_activation_retirement_order() {
        use crate::{
            w4_review_gate::tests::{activate_with_verification, fixture_gate},
            wifi_listener::{Connections, RuntimeAdmission},
            wifi_observer::InstalledObserver,
        };
        use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};

        #[derive(Clone, Copy)]
        enum BeforeAdmission {
            StaleHandle,
            RetiredGeneration,
            ClosedPeer,
            BufferedBeforeClose,
            EofDuringReviewVerification,
            RetiredDuringReviewVerification,
            ReviewLostDuringProbe,
        }

        #[derive(Clone, Copy)]
        enum AfterAdmission {
            RetiredGeneration,
            ReplacedPeer,
            UnchangedPeer,
        }

        const NEW_KEY: [u8; 32] = [2; 32];
        const SUCCESSOR_KEY: [u8; 32] = [4; 32];
        let deadline = || Instant::now() + Duration::from_secs(60);
        tokio::time::timeout(Duration::from_secs(8), async {
            for case in [
                BeforeAdmission::StaleHandle,
                BeforeAdmission::RetiredGeneration,
                BeforeAdmission::ClosedPeer,
                BeforeAdmission::BufferedBeforeClose,
                BeforeAdmission::EofDuringReviewVerification,
                BeforeAdmission::RetiredDuringReviewVerification,
                BeforeAdmission::ReviewLostDuringProbe,
            ] {
                let fixture = CatalogFixture::new().await;
                let pairing = &fixture.pairing;
                let review = fixture_gate();
                let review_id = Uuid::new_v4();
                let phone_to_close = Arc::new(Mutex::new(None));
                let review_pause = Arc::new(Mutex::new(None::<LookupPause>));
                activate_with_verification(&review, review_id, Instant::now(), {
                    let phone_to_close = Arc::clone(&phone_to_close);
                    let review_pause = Arc::clone(&review_pause);
                    move || {
                        drop(phone_to_close.lock().unwrap().take());
                        let pause = review_pause.lock().unwrap().take();
                        if let Some(pause) = pause {
                            pause.entered.send(()).unwrap();
                            let _ = pause.release.blocking_recv();
                        }
                    }
                });
                let generation = Arc::new(ListenerControl::new(Some(review.clone())));
                assert!(generation.runtime_live());
                let (id, _) = pending_peer(pairing, &generation, NEW_KEY, deadline());
                let (blocked, release) =
                    pairing.block_activation_fixture(ActivationPoint::BeforeAdmission);
                let (mut phone, socket) = duplex(16);
                let mut transport = wifi_observer::PeerTransport::new(socket);
                tokio::select! {
                    biased;
                    _ = transport.read_u8() => panic!("Fixture stream must start idle"),
                    _ = std::future::ready(()) => {}
                }
                let probe = transport.admission_probe();
                let settling = tokio::spawn({
                    let pairing = pairing.clone();
                    let generation = generation.clone();
                    async move {
                        pairing.finish(id, &generation, move || {
                            let read = probe();
                            if matches!(case, BeforeAdmission::ReviewLostDuringProbe) {
                                assert!(matches!(read, ReadState::Idle));
                                review.close(review_id);
                            }
                            read
                        }).await
                    }
                });
                blocked.await.unwrap();

                let mut paused_review = None;
                match case {
                    BeforeAdmission::StaleHandle => pairing.retire(id, &generation),
                    BeforeAdmission::RetiredGeneration => {
                        drop(Connections::<InstalledObserver>::new(
                            pairing.clone(), generation.clone(), None,
                        ));
                    }
                    BeforeAdmission::ClosedPeer => phone.shutdown().await.unwrap(),
                    BeforeAdmission::BufferedBeforeClose => {
                        phone.write_u8(17).await.unwrap();
                        phone.shutdown().await.unwrap();
                    }
                    BeforeAdmission::EofDuringReviewVerification => {
                        *phone_to_close.lock().unwrap() = Some(phone);
                    }
                    BeforeAdmission::RetiredDuringReviewVerification => {
                        let (entered, started) = oneshot::channel();
                        let (resume, release) = oneshot::channel();
                        *review_pause.lock().unwrap() = Some(LookupPause { entered, release });
                        paused_review = Some((started, resume));
                    }
                    BeforeAdmission::ReviewLostDuringProbe => {}
                }
                release.send(()).unwrap();
                if let Some((started, resume)) = paused_review {
                    started.await.unwrap();
                    fixture.assert_retirement_locks_free(&generation);
                    assert_eq!(pairing.status().handle, Some(id));
                    assert_eq!(pairing.paired_phone().await.unwrap(), Some(fixture.previous));
                    drop(Connections::<InstalledObserver>::new(
                        pairing.clone(), generation.clone(), None,
                    ));
                    assert!(pairing.status().handle.is_none());
                    resume.send(()).unwrap();
                }
                let result = settling.await.unwrap();
                if matches!(case, BeforeAdmission::EofDuringReviewVerification) {
                    assert!(phone_to_close.lock().unwrap().is_none());
                    assert!(generation.runtime_live());
                }
                if matches!(case, BeforeAdmission::BufferedBeforeClose) {
                    assert_eq!(result, Ok(Activation::ReadPending));
                    assert_eq!(pairing.peer_key(id, Stage::AwaitingPin), Some(NEW_KEY));
                    assert_eq!(transport.read_u8().await.unwrap(), 17);
                    assert_eq!(transport.read(&mut [0]).await.unwrap(), 0);
                } else {
                    assert_eq!(result, Err(WireError::Closed));
                    assert!(pairing.status().handle.is_none());
                }
                assert!(pairing.peer_key(id, Stage::Authorized).is_none());
                assert_eq!(pairing.paired_phone().await.unwrap(), Some(fixture.previous));
                assert_eq!(
                    pairing.store.run(|db, _| wifi_peers::record(db, &NEW_KEY)).await.unwrap(),
                    None
                );
            }

            for (case, fail_commit) in [
                (AfterAdmission::RetiredGeneration, false),
                (AfterAdmission::RetiredGeneration, true),
                (AfterAdmission::ReplacedPeer, false),
                (AfterAdmission::ReplacedPeer, true),
                (AfterAdmission::UnchangedPeer, true),
            ] {
                let fixture = CatalogFixture::new().await;
                let pairing = &fixture.pairing;
                if fail_commit {
                    pairing.store.run(|db, _| {
                        db.execute_batch(
                            "CREATE TEMP TABLE fixture_parent (id INTEGER PRIMARY KEY);
                             CREATE TEMP TABLE fixture_child (
                                 parent_id INTEGER REFERENCES fixture_parent(id) DEFERRABLE INITIALLY DEFERRED
                             );
                             CREATE TEMP TRIGGER fixture_fail_wifi_commit AFTER INSERT ON main.wifi_peers BEGIN
                                 INSERT INTO fixture_child VALUES (1);
                             END;",
                        ).unwrap();
                        Ok(())
                    }).await.unwrap();
                }
                let generation = Arc::new(ListenerControl::new(None));
                let (id, mut retired) = pending_peer(pairing, &generation, NEW_KEY, deadline());
                let (blocked, release) =
                    pairing.block_activation_fixture(ActivationPoint::AfterAdmission);
                let settling = tokio::spawn({
                    let pairing = pairing.clone();
                    let generation = generation.clone();
                    async move { pairing.finish(id, &generation, || ReadState::Idle).await }
                });
                blocked.await.unwrap();
                fixture.assert_retirement_locks_free(&generation);
                assert_eq!(pairing.peer_key(id, Stage::Activating), Some(NEW_KEY));

                let successor_generation = match case {
                    AfterAdmission::RetiredGeneration => {
                        drop(Connections::<InstalledObserver>::new(
                            pairing.clone(),
                            generation.clone(),
                            None,
                        ));
                        Some(Arc::new(ListenerControl::new(None)))
                    }
                    AfterAdmission::ReplacedPeer => {
                        pairing.retire(id, &generation);
                        Some(generation.clone())
                    }
                    AfterAdmission::UnchangedPeer => None,
                };
                let successor = if let Some(successor_generation) = successor_generation {
                    assert_eq!(retired.try_recv(), Err(oneshot::error::TryRecvError::Closed));
                    Some(pending_peer(
                        pairing,
                        &successor_generation,
                        SUCCESSOR_KEY,
                        deadline(),
                    ))
                } else {
                    assert_eq!(retired.try_recv(), Err(oneshot::error::TryRecvError::Empty));
                    None
                };

                release.send(()).unwrap();
                assert_eq!(settling.await.unwrap(), Err(WireError::Closed));
                assert!(pairing.peer_key(id, Stage::Authorized).is_none());
                if let Some((successor, mut successor_retired)) = successor {
                    assert_eq!(
                        pairing.peer_key(successor, Stage::AwaitingPin),
                        Some(SUCCESSOR_KEY)
                    );
                    assert_eq!(
                        successor_retired.try_recv(),
                        Err(oneshot::error::TryRecvError::Empty)
                    );
                } else {
                    assert!(generation.admission() == RuntimeAdmission::ReviewHold);
                    assert_eq!(retired.try_recv(), Err(oneshot::error::TryRecvError::Closed));
                    assert!(pairing.live.lock().unwrap().is_none());
                }

                let db = rusqlite::Connection::open_with_flags(
                    &fixture.db_path, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
                ).unwrap();
                let active = wifi_peers::active(&db).unwrap().unwrap();
                assert_eq!(
                    wifi_peers::record(&db, &CatalogFixture::PREVIOUS_KEY).unwrap(),
                    Some(!fail_commit)
                );
                assert_eq!(
                    wifi_peers::record(&db, &NEW_KEY).unwrap(),
                    (!fail_commit).then_some(false)
                );
                assert_eq!(active == fixture.previous, fail_commit);
            }
        })
        .await
        .expect("pairing retirement ordering fixture timed out");
    }
}
