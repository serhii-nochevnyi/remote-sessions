use crate::{
    catalog::{CatalogLane, ServerGeneration},
    engine::Engine,
    model::{TerminalSize, TerminalTarget},
    terminal_attachment::{LaunchedAttachment, poll_child},
};
use anyhow::{Result, ensure};
use portable_pty::{Child, MasterPty};
use remote_sessions_protocol::wifi_wire::{
    Channel, InventoryCursor, MAX_INVENTORY_ROWS, MAX_OUTPUT_BYTES, MAX_VIEW_OUTPUT_CHUNKS,
    ManagedSession, ManagedTarget, ObserverEvent, ObserverMessage, ObserverScope, ObserverStatus,
    WireError,
};
use std::{
    future::pending,
    io::{ErrorKind, Read},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::mpsc,
    task::JoinHandle,
};
use uuid::Uuid;

const PTY_POLL: Duration = Duration::from_millis(5);

pub(super) struct InventoryPage {
    pub rows: Vec<ManagedSession>,
    pub after: Option<Uuid>,
}

#[derive(Clone)]
pub(super) struct ProvenObserver {
    pub terminal: TerminalTarget,
    pub server: ServerGeneration,
    pub size: TerminalSize,
}

impl ProvenObserver {
    fn same_target(&self, other: &Self) -> bool {
        self.terminal == other.terminal && self.server == other.server
    }
}

pub(super) trait ObserverAuthority: Send + Sync + 'static {
    fn inventory(&self, after: Option<Uuid>) -> impl Future<Output = Result<InventoryPage>> + Send;
    fn resolve(&self, target: ManagedTarget)
    -> impl Future<Output = Result<ProvenObserver>> + Send;
    fn open(&self, target: &ProvenObserver) -> Result<ObserverReader>;
}

pub(super) struct ObserverReader {
    reader: Box<dyn Read + Send>,
    _attachment: Box<dyn Send>,
}

struct ObserverChild {
    master: Option<Box<dyn MasterPty + Send>>,
    child: Option<Box<dyn Child + Send + Sync>>,
}

impl Drop for ObserverChild {
    fn drop(&mut self) {
        drop(self.master.take());
        if let Some(mut child) = self.child.take() {
            tokio::task::spawn_blocking(move || {
                let mut signalled = false;
                while !poll_child(child.as_mut(), &mut signalled) {
                    std::thread::sleep(PTY_POLL);
                }
            });
        }
    }
}

#[derive(Clone)]
pub(super) struct InstalledObserver {
    engine: Arc<Engine>,
    catalog: CatalogLane,
}

impl InstalledObserver {
    #[cfg(target_os = "macos")]
    pub(super) fn for_listener(engine: Arc<Engine>, catalog: CatalogLane) -> Option<Self> {
        // @security: Only the reviewed activation in 04-09 can authorize real Runtime data.
        const REVIEWED_RUNTIME_ACCESS: bool = false;
        REVIEWED_RUNTIME_ACCESS.then_some(Self { engine, catalog })
    }
}

impl ObserverAuthority for InstalledObserver {
    async fn inventory(&self, after: Option<Uuid>) -> Result<InventoryPage> {
        self.engine.wifi_inventory(&self.catalog, after).await
    }

    async fn resolve(&self, target: ManagedTarget) -> Result<ProvenObserver> {
        self.engine
            .wifi_observer_target(&self.catalog, target)
            .await
    }

    fn open(&self, target: &ProvenObserver) -> Result<ObserverReader> {
        let LaunchedAttachment {
            reader,
            master,
            child,
            ..
        } = self.engine.wifi_observer_attachment(target)?.launch()?;
        Ok(ObserverReader {
            reader,
            _attachment: Box::new(ObserverChild {
                master: Some(master),
                child: Some(child),
            }),
        })
    }
}

struct View {
    target: ManagedTarget,
    proof: ProvenObserver,
    scope: ObserverScope,
    sequence: u64,
    overflow: Arc<AtomicBool>,
    output: mpsc::Receiver<Vec<u8>>,
    producer: JoinHandle<()>,
}

impl View {
    fn start(target: ManagedTarget, proof: ProvenObserver, mut reader: ObserverReader) -> Self {
        let scope = ObserverScope {
            view_id: *Uuid::new_v4().as_bytes(),
            epoch: *Uuid::new_v4().as_bytes(),
        };
        let (sender, output) = mpsc::channel(MAX_VIEW_OUTPUT_CHUNKS);
        let overflow = Arc::new(AtomicBool::new(false));
        let saturated = overflow.clone();
        let producer = tokio::spawn(async move {
            let mut buffer = [0; MAX_OUTPUT_BYTES];
            loop {
                match reader.reader.read(&mut buffer) {
                    Ok(0) => break,
                    Ok(count) => match sender.try_send(buffer[..count].to_vec()) {
                        Ok(()) => {}
                        Err(mpsc::error::TrySendError::Full(_)) => {
                            saturated.store(true, Ordering::Release);
                            break;
                        }
                        Err(mpsc::error::TrySendError::Closed(_)) => break,
                    },
                    Err(error) if error.kind() == ErrorKind::Interrupted => {
                        tokio::task::yield_now().await;
                    }
                    Err(error) if error.kind() == ErrorKind::WouldBlock => {
                        tokio::time::sleep(PTY_POLL).await;
                    }
                    Err(_) => break,
                }
            }
            drop(reader);
        });
        Self {
            target,
            proof,
            scope,
            sequence: 0,
            overflow,
            output,
            producer,
        }
    }
}

impl Drop for View {
    fn drop(&mut self) {
        self.producer.abort();
    }
}

#[derive(Default)]
struct Connection {
    continuation: Option<(InventoryCursor, Uuid)>,
    view: Option<View>,
}

fn continuation() -> InventoryCursor {
    let mut token = [0; 32];
    token[..16].copy_from_slice(Uuid::new_v4().as_bytes());
    token[16..].copy_from_slice(Uuid::new_v4().as_bytes());
    token
}

impl Connection {
    async fn dispatch(
        &mut self,
        authority: &impl ObserverAuthority,
        message: ObserverMessage,
    ) -> Result<ObserverMessage, WireError> {
        match message {
            ObserverMessage::ListManagedSessions { cursor } => {
                let after = match (cursor, self.continuation) {
                    (None, _) => None,
                    (Some(token), Some((expected, after))) if token == expected => Some(after),
                    _ => return Ok(status(None, ObserverStatus::InvalidCursor)),
                };
                if after.is_none() {
                    self.continuation = None;
                }
                let Ok(page) = authority.inventory(after).await else {
                    return Ok(status(None, ObserverStatus::Unavailable));
                };
                if page.rows.len() > MAX_INVENTORY_ROWS {
                    return Err(WireError::Length);
                }
                self.continuation = page.after.map(|after| (continuation(), after));
                Ok(ObserverMessage::SessionInventory {
                    rows: page.rows,
                    next_cursor: self.continuation.map(|(token, _)| token),
                })
            }
            ObserverMessage::AttachObserver { target } => {
                if self.view.is_some() {
                    return Ok(status(None, ObserverStatus::Busy));
                }
                match attach(authority, target).await {
                    Ok(view) => {
                        let scope = view.scope;
                        let TerminalSize { cols, rows } = view.proof.size;
                        self.view = Some(view);
                        Ok(ObserverMessage::ViewAttached {
                            target,
                            scope,
                            cols,
                            rows,
                        })
                    }
                    Err(_) => Ok(status(None, ObserverStatus::Unavailable)),
                }
            }
            ObserverMessage::DetachView { scope } => {
                if self.view.as_ref().is_some_and(|view| view.scope == scope) {
                    self.view = None;
                    Ok(status(Some(scope), ObserverStatus::Detached))
                } else {
                    Ok(status(Some(scope), ObserverStatus::StaleView))
                }
            }
            _ => Err(WireError::Message),
        }
    }

    async fn output(
        &mut self,
        authority: &impl ObserverAuthority,
        bytes: Option<Vec<u8>>,
    ) -> Result<ObserverMessage, WireError> {
        let Some(view) = self.view.as_mut() else {
            return Err(WireError::Closed);
        };
        let scope = view.scope;
        let mut retired = ObserverStatus::Unavailable;
        if !view.overflow.load(Ordering::Acquire)
            && let Some(bytes) = bytes
            && authority
                .resolve(view.target)
                .await
                .is_ok_and(|fresh| view.proof.same_target(&fresh))
            && !view.overflow.load(Ordering::Acquire)
        {
            view.sequence = view.sequence.checked_add(1).ok_or(WireError::Closed)?;
            return Ok(ObserverMessage::TerminalOutput {
                scope,
                sequence: view.sequence,
                bytes,
            });
        }
        if view.overflow.load(Ordering::Acquire) {
            retired = ObserverStatus::Overflow;
        }
        self.view = None;
        Ok(status(Some(scope), retired))
    }
}

async fn attach(authority: &impl ObserverAuthority, target: ManagedTarget) -> Result<View> {
    let proof = authority.resolve(target).await?;
    ensure!(
        proof.terminal.runtime_id.as_bytes() == &target.runtime_id && proof.size.supported(),
        "Observer Runtime or committed grid changed"
    );
    let reader = authority.open(&proof)?;
    let checked = authority.resolve(target).await?;
    ensure!(
        proof.same_target(&checked) && proof.size == checked.size,
        "Observer target or committed grid changed during attach"
    );
    Ok(View::start(target, proof, reader))
}

fn status(scope: Option<ObserverScope>, status: ObserverStatus) -> ObserverMessage {
    ObserverMessage::Status { scope, status }
}

pub(super) async fn serve<S: AsyncRead + AsyncWrite + Unpin>(
    mut channel: Channel<S>,
    authority: impl ObserverAuthority,
) -> Result<(), WireError> {
    let mut connection = Connection::default();
    loop {
        let event = channel
            .next_observer_event(async {
                match &mut connection.view {
                    Some(view) => view.output.recv().await,
                    None => pending().await,
                }
            })
            .await?;
        let reply = match event {
            ObserverEvent::Message(message) => connection.dispatch(&authority, message).await?,
            ObserverEvent::Ready(bytes) => connection.output(&authority, bytes).await?,
        };
        channel.send_observer(reply).await?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        catalog::WifiPeerStore,
        wifi_pairing::{Pairing, respond, respond_observer},
    };
    use remote_sessions_protocol::{
        wifi_keystore::{
            Add, KeyStore, KeyStoreError, KeyValue, Slot, StaticIdentity, load_or_create_identity,
        },
        wifi_wire::{ManagedProvider, ManagedState, Message, PinStatus, Role},
    };
    use std::{
        collections::HashMap,
        io,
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

    struct Identity(Slot, u8);

    impl KeyStore for Identity {
        fn read(&self, slot: Slot) -> Result<Option<KeyValue>, KeyStoreError> {
            Ok((slot == self.0).then(|| KeyValue::new([self.1; 32])))
        }

        fn add(&self, _: Slot, _: &KeyValue) -> Result<Add, KeyStoreError> {
            panic!("test identities are already loaded")
        }
    }

    struct FixtureState {
        proof: ProvenObserver,
        target: ManagedTarget,
        rows: Vec<ManagedSession>,
        inventory_calls: AtomicUsize,
        resolutions: AtomicUsize,
        reads: Arc<AtomicUsize>,
        views: Mutex<FixtureViews>,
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
    struct Fixture(Arc<FixtureState>);

    struct FixtureReader {
        output: fixture_channel::Receiver<Vec<u8>>,
        reads: Arc<AtomicUsize>,
    }

    impl Read for FixtureReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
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
                    size: GRID,
                },
                rows,
                inventory_calls: AtomicUsize::new(0),
                resolutions: AtomicUsize::new(0),
                reads: Arc::new(AtomicUsize::new(0)),
                views: Mutex::default(),
            }))
        }

        fn mac_view(&self, target: ManagedTarget) -> MacAttachment {
            assert_eq!(target, self.0.target);
            let (send, receive) = fixture_channel::channel();
            assert!(self.0.views.lock().unwrap().mac.replace(send).is_none());
            MacAttachment(self.clone(), receive)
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
    }

    impl ObserverAuthority for Fixture {
        async fn inventory(&self, after: Option<Uuid>) -> Result<InventoryPage> {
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
            })
        }

        async fn resolve(&self, target: ManagedTarget) -> Result<ProvenObserver> {
            ensure!(target == self.0.target, "Fixture exact Runtime changed");
            self.0.resolutions.fetch_add(1, Ordering::SeqCst);
            Ok(self.0.proof.clone())
        }

        fn open(&self, proof: &ProvenObserver) -> Result<ObserverReader> {
            assert!(proof.same_target(&self.0.proof));
            let (send, receive) = fixture_channel::channel();
            let mut views = self.0.views.lock().unwrap();
            let id = views.next_phone;
            views.next_phone += 1;
            views.phone.insert(id, send);
            Ok(ObserverReader {
                reader: Box::new(FixtureReader {
                    output: receive,
                    reads: self.0.reads.clone(),
                }),
                _attachment: Box::new(PhoneAttachment(self.clone(), id)),
            })
        }
    }

    async fn connect(
        pairing: &Arc<Pairing>,
        host_identity: &Arc<StaticIdentity>,
        authority: Option<Fixture>,
        pin: PinStatus,
    ) -> (Channel<DuplexStream>, JoinHandle<Result<(), WireError>>) {
        let (phone_stream, host_stream) = duplex(256);
        let host_identity = host_identity.clone();
        let pairing = pairing.clone();
        let task = tokio::spawn(async move {
            let listening = AtomicBool::new(true);
            match authority {
                Some(authority) => {
                    respond_observer(host_stream, &host_identity, pairing, &listening, authority)
                        .await
                }
                None => respond(host_stream, &host_identity, pairing, &listening).await,
            }
        });
        let keys = Identity(Slot::PhoneStatic, 2);
        let phone_identity = load_or_create_identity(&keys, Slot::PhoneStatic).unwrap();
        let mut phone = Channel::handshake(phone_stream, Role::Phone, &phone_identity)
            .await
            .unwrap();
        phone.send(Message::PhoneHello(pin)).await.unwrap();
        assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
        (phone, task)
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

    #[tokio::test]
    async fn w4_observer_reconnect_same_runtime() {
        timeout(Duration::from_secs(8), async {
            let pair = Arc::new(Pairing::new(WifiPeerStore::memory()));
            let keys = Identity(Slot::HostStatic, 1);
            let host = Arc::new(load_or_create_identity(&keys, Slot::HostStatic).unwrap());
            let fixture = Fixture::new();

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

            // Block one in-flight frame in the duplex pipe while the phone's queue fills.
            let (mut phone, overloaded) =
                connect(&pair, &host, Some(fixture.clone()), PinStatus::PinnedMatch).await;
            assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
            let mac = fixture.mac_view(target);
            let proof_before = fixture.resolve(target).await.unwrap();
            let scope = attach_phone(&mut phone, target).await;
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
            expect_output(&mut phone, scope, 1, &first_output).await;
            assert_eq!(
                phone.next_observer_message().await,
                Ok(super::status(Some(scope), ObserverStatus::Overflow)),
            );
            assert!(!overloaded.is_finished());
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
            assert_eq!(overloaded.await.unwrap(), Err(WireError::Closed));

            for request in [
                ObserverMessage::ListManagedSessions { cursor: None },
                ObserverMessage::AttachObserver { target },
            ] {
                let (mut denied, denied_task) =
                    connect(&pair, &host, None, PinStatus::PinnedMatch).await;
                assert_eq!(denied.next_pairing_message().await, Ok(Message::HostHello));
                denied.send_observer(request).await.unwrap();
                assert_eq!(denied.next_observer_message().await, Err(WireError::Closed));
                assert_eq!(denied_task.await.unwrap(), Err(WireError::Message));
            }

            let (mut phone, revoked) =
                connect(&pair, &host, Some(fixture.clone()), PinStatus::PinnedMatch).await;
            assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
            attach_phone(&mut phone, target).await;
            pair.revoke(pair.paired_phone().await.unwrap().unwrap())
                .await
                .unwrap();
            assert_eq!(phone.next_observer_message().await, Err(WireError::Closed));
            assert_eq!(revoked.await.unwrap(), Err(WireError::Closed));
            wait_until(|| fixture.cleanups() == [0, 1, 2, 3]).await;
            fixture.emit(target, b"Mac continues after revocation");
            assert_eq!(mac.1.try_recv().unwrap(), b"Mac continues after revocation");
        })
        .await
        .expect("encrypted observer fixture timed out");
    }
}
