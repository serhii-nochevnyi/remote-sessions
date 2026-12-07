//! Trusted client boundary for pairing and scoped read-only phone Views.
pub use remote_sessions_protocol::{Status, scaffold_status};

#[cfg(any(target_os = "ios", feature = "wifi-test-fixtures", test))]
pub mod wifi {
    use remote_sessions_protocol::{
        wifi_keystore::{KeyStoreError, StaticIdentity},
        wifi_wire::{
            Channel, InventoryCursor, MAX_VIEW_OUTPUT_CHUNKS, ManagedProvider, ManagedSession,
            ManagedState, ManagedTarget, Message, ObserverEvent, ObserverMessage, ObserverScope,
            ObserverStatus, PinStatus, Role, WireError,
        },
    };
    use serde::{Deserialize, Serialize};
    use std::{
        fmt::Write,
        sync::atomic::{AtomicU64, Ordering},
        time::Duration,
    };
    use tokio::{
        io::{AsyncRead, AsyncWrite},
        sync::{mpsc, oneshot, watch},
        task::JoinHandle,
        time::{Instant, sleep, timeout_at},
    };

    static NEXT_ATTEMPT: AtomicU64 = AtomicU64::new(1);
    const PAIRING_POLL: Duration = Duration::from_millis(250);

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(transparent)]
    pub struct AttemptId(String);

    #[derive(Clone, Debug, Eq, PartialEq, Serialize)]
    #[serde(tag = "state", rename_all = "snake_case")]
    pub enum ConnectionState {
        Connecting,
        PairingPending {
            fingerprint: String,
            attempt_id: AttemptId,
        },
        AwaitingMacApproval {
            fingerprint: String,
        },
        SavingHostPin,
        Connected,
        KeyStoreUnavailable,
        HostPinChanged,
        Unreachable {
            advice: &'static str,
        },
        ProtocolRejected,
        Reconnect,
        Disconnected,
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum PhoneCommandError {
        InvalidEndpoint,
        StaleAttempt,
        InvalidCursor,
        Unavailable,
        Busy,
        PendingReview,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct PhoneStatus {
        #[serde(flatten)]
        state: ConnectionState,
        #[serde(skip_serializing_if = "Option::is_none")]
        connection_id: Option<AttemptId>,
    }

    impl From<ConnectionState> for PhoneStatus {
        fn from(state: ConnectionState) -> Self {
            Self {
                state,
                connection_id: None,
            }
        }
    }

    #[derive(Clone, Deserialize, Serialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct PhoneTarget {
        session_id: String,
        runtime_id: String,
    }

    impl PhoneTarget {
        fn decode(self) -> Result<ManagedTarget, PhoneCommandError> {
            Ok(ManagedTarget {
                session_id: decode_id(&self.session_id)?,
                runtime_id: decode_id(&self.runtime_id)?,
            })
        }
    }

    #[derive(Deserialize, Serialize)]
    #[serde(rename_all = "camelCase", deny_unknown_fields)]
    pub struct PhoneViewScope {
        view_id: String,
        epoch: String,
    }

    impl PhoneViewScope {
        fn decode(self) -> Result<ObserverScope, PhoneCommandError> {
            Ok(ObserverScope {
                view_id: decode_id(&self.view_id)?,
                epoch: decode_id(&self.epoch)?,
            })
        }
    }

    impl From<ObserverScope> for PhoneViewScope {
        fn from(scope: ObserverScope) -> Self {
            Self {
                view_id: encode_hex(scope.view_id),
                epoch: encode_hex(scope.epoch),
            }
        }
    }

    fn encode_hex<const N: usize>(bytes: [u8; N]) -> String {
        bytes
            .iter()
            .fold(String::with_capacity(N * 2), |mut encoded, byte| {
                write!(encoded, "{byte:02x}").expect("writing to a String cannot fail");
                encoded
            })
    }

    fn decode_hex<const N: usize>(value: &str) -> Option<[u8; N]> {
        fn digit(byte: u8) -> Option<u8> {
            match byte {
                b'0'..=b'9' => Some(byte - b'0'),
                b'a'..=b'f' => Some(byte - b'a' + 10),
                _ => None,
            }
        }
        if value.len() != N * 2 {
            return None;
        }
        let mut decoded = [0; N];
        for (byte, pair) in decoded.iter_mut().zip(value.as_bytes().chunks_exact(2)) {
            *byte = (digit(pair[0])? << 4) | digit(pair[1])?;
        }
        Some(decoded)
    }

    fn decode_id(value: &str) -> Result<[u8; 16], PhoneCommandError> {
        decode_hex(value)
            .filter(|id| *id != [0; 16])
            .ok_or(PhoneCommandError::Unavailable)
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    struct PhoneInventoryRow {
        session_id: String,
        runtime_id: Option<String>,
        provider: &'static str,
        state: &'static str,
    }

    impl From<ManagedSession> for PhoneInventoryRow {
        fn from(row: ManagedSession) -> Self {
            Self {
                session_id: encode_hex(row.session_id),
                runtime_id: row.runtime_id.map(encode_hex),
                provider: match row.provider {
                    ManagedProvider::ClaudeCode => "claude_code",
                    ManagedProvider::Codex => "codex",
                },
                state: match row.state {
                    ManagedState::Running => "running",
                    ManagedState::Exited => "exited",
                    ManagedState::Unavailable => "unavailable",
                },
            }
        }
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct PhoneInventory {
        rows: Vec<PhoneInventoryRow>,
        #[serde(skip_serializing_if = "Option::is_none")]
        next_cursor: Option<String>,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct PhoneAttachment {
        target: PhoneTarget,
        scope: PhoneViewScope,
        cols: u16,
        rows: u16,
        read_only: bool,
    }

    #[derive(Serialize)]
    #[serde(rename_all = "camelCase")]
    pub struct PhoneReattachment {
        pub connection_id: AttemptId,
        pub attachment: PhoneAttachment,
    }

    #[derive(Serialize)]
    pub struct PhoneOutput {
        scope: PhoneViewScope,
        chunks: Vec<OutputChunk>,
    }

    #[derive(Serialize)]
    struct OutputChunk {
        sequence: u64,
        bytes: Vec<u8>,
    }

    type Reply<T> = oneshot::Sender<Result<T, PhoneCommandError>>;

    enum ObserverRequest {
        Inventory(Option<InventoryCursor>, Reply<PhoneInventory>),
        Attach(ManagedTarget, Reply<PhoneAttachment>),
        Read(ObserverScope, Reply<PhoneOutput>),
        Detach(ObserverScope, Reply<()>),
    }

    enum PendingRequest {
        Inventory(Reply<PhoneInventory>),
        Attach(ManagedTarget, Reply<PhoneAttachment>),
        Detach(ObserverScope, Reply<()>),
    }

    struct CurrentView {
        scope: ObserverScope,
        sequence: u64,
        chunks: Vec<OutputChunk>,
    }

    #[cfg(target_os = "ios")]
    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct PhoneConnectRequest {
        pub endpoint: String,
    }

    #[cfg(target_os = "ios")]
    pub struct PrivateEndpoint(std::net::SocketAddrV4);

    #[cfg(target_os = "ios")]
    impl PhoneConnectRequest {
        pub fn private_endpoint(&self) -> Result<PrivateEndpoint, PhoneCommandError> {
            let endpoint = self
                .endpoint
                .parse::<std::net::SocketAddrV4>()
                .map_err(|_| PhoneCommandError::InvalidEndpoint)?;
            if !endpoint.ip().is_private() || endpoint.port() == 0 {
                return Err(PhoneCommandError::InvalidEndpoint);
            }
            Ok(PrivateEndpoint(endpoint))
        }
    }

    pub struct PhoneConnection {
        attempt_id: AttemptId,
        state: watch::Receiver<ConnectionState>,
        updates: watch::Sender<ConnectionState>,
        confirm: mpsc::Sender<Confirmation>,
        observer: mpsc::Sender<ObserverRequest>,
        task: Option<JoinHandle<()>>,
        #[cfg(target_os = "ios")]
        cancelled: Option<std::sync::Arc<std::sync::atomic::AtomicBool>>,
    }

    struct Confirmation {
        attempt_id: AttemptId,
        reply: oneshot::Sender<Result<ConnectionState, PhoneCommandError>>,
    }

    struct PhoneTask {
        attempt_id: AttemptId,
        updates: watch::Sender<ConnectionState>,
        confirm: mpsc::Receiver<Confirmation>,
        observer: mpsc::Receiver<ObserverRequest>,
    }

    struct ConnectionTaskStatus(watch::Sender<ConnectionState>);

    impl ConnectionTaskStatus {
        fn finish(self, state: ConnectionState) {
            self.0.send_replace(state);
        }
    }

    impl Drop for ConnectionTaskStatus {
        fn drop(&mut self) {
            self.0.send_if_modified(|state| {
                if matches!(
                    state,
                    ConnectionState::Connecting
                        | ConnectionState::PairingPending { .. }
                        | ConnectionState::AwaitingMacApproval { .. }
                        | ConnectionState::SavingHostPin
                        | ConnectionState::Connected
                ) {
                    *state = ConnectionState::Disconnected;
                    return true;
                }
                false
            });
        }
    }

    impl PhoneConnection {
        #[cfg(target_os = "ios")]
        pub fn connect(endpoint: PrivateEndpoint) -> Self {
            Self::connect_ios(endpoint, false, false)
        }

        #[cfg(target_os = "ios")]
        pub fn repair(endpoint: PrivateEndpoint) -> Self {
            Self::connect_ios(endpoint, true, false)
        }

        #[cfg(target_os = "ios")]
        pub fn reconnect(endpoint: PrivateEndpoint) -> Self {
            Self::connect_ios(endpoint, false, true)
        }

        #[cfg(target_os = "ios")]
        fn connect_ios(endpoint: PrivateEndpoint, reset_pin: bool, pinned_only: bool) -> Self {
            use remote_sessions_protocol::{
                wifi_keystore::{
                    AppleKeyStore, Slot, host_pin_status, load_or_create_identity, store_host_pin,
                },
                wifi_wire::CONNECT_TIMEOUT,
            };
            use std::sync::{Arc, atomic::AtomicBool};
            use tokio::{net::TcpStream, time::timeout};

            let cancelled = Arc::new(AtomicBool::new(false));
            let running = cancelled.clone();
            let mut connection = Self::start(move |task| async move {
                let deadline = Instant::now() + CONNECT_TIMEOUT;
                let identity = timeout_at(
                    deadline,
                    ios_keys::access(running.clone(), deadline, move || {
                        if reset_pin {
                            ios_keys::clear_host_pin()?;
                        }
                        load_or_create_identity(&AppleKeyStore::new(), Slot::PhoneStatic)
                    }),
                )
                .await;
                let Ok(Ok(identity)) = identity else {
                    return ConnectionState::KeyStoreUnavailable;
                };
                let stream = match timeout(CONNECT_TIMEOUT, TcpStream::connect(endpoint.0)).await {
                    Ok(Ok(stream)) => stream,
                    _ => return unreachable(),
                };
                let checking = running.clone();
                drive(
                    stream,
                    identity,
                    task,
                    pinned_only,
                    move |host, deadline| {
                        ios_keys::access(checking, deadline, move || {
                            host_pin_status(&AppleKeyStore::new(), &host)
                        })
                    },
                    move |host, deadline| {
                        ios_keys::access(running, deadline, move || {
                            store_host_pin(&AppleKeyStore::new(), &host)
                        })
                    },
                )
                .await
            });
            connection.cancelled = Some(cancelled);
            connection
        }

        fn start<F: Future<Output = ConnectionState> + Send + 'static>(
            run: impl FnOnce(PhoneTask) -> F,
        ) -> Self {
            let (updates, state) = watch::channel(ConnectionState::Connecting);
            let (confirm, requests) = mpsc::channel(1);
            let (observer, observer_requests) = mpsc::channel(1);
            let attempt_id = AttemptId(NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed).to_string());
            let task_status = ConnectionTaskStatus(updates.clone());
            let operation = run(PhoneTask {
                attempt_id: attempt_id.clone(),
                updates: updates.clone(),
                confirm: requests,
                observer: observer_requests,
            });
            let task = tokio::spawn(async move {
                let result = operation.await;
                task_status.finish(result);
            });
            Self {
                attempt_id,
                state,
                updates,
                confirm,
                observer,
                task: Some(task),
                #[cfg(target_os = "ios")]
                cancelled: None,
            }
        }

        pub fn status(&self) -> ConnectionState {
            self.state.borrow().clone()
        }

        pub fn subscribe(&self) -> watch::Receiver<ConnectionState> {
            self.state.clone()
        }

        pub fn id(&self) -> &AttemptId {
            &self.attempt_id
        }

        pub fn bridge_status(&self) -> PhoneStatus {
            let state = self.status();
            let connection_id =
                (state == ConnectionState::Connected).then(|| self.attempt_id.clone());
            PhoneStatus {
                state,
                connection_id,
            }
        }

        pub fn inventory(
            &self,
            cursor: Option<String>,
        ) -> impl Future<Output = Result<PhoneInventory, PhoneCommandError>> + use<> {
            let cursor = cursor
                .map(|value| decode_hex(&value).ok_or(PhoneCommandError::InvalidCursor))
                .transpose();
            self.submit(move |reply| Ok(ObserverRequest::Inventory(cursor?, reply)))
        }

        pub fn attach(
            &self,
            target: PhoneTarget,
        ) -> impl Future<Output = Result<PhoneAttachment, PhoneCommandError>> + use<> {
            self.submit(move |reply| Ok(ObserverRequest::Attach(target.decode()?, reply)))
        }

        pub fn read(
            &self,
            scope: PhoneViewScope,
        ) -> impl Future<Output = Result<PhoneOutput, PhoneCommandError>> + use<> {
            self.submit(move |reply| Ok(ObserverRequest::Read(scope.decode()?, reply)))
        }

        pub fn detach(
            &self,
            scope: PhoneViewScope,
        ) -> impl Future<Output = Result<(), PhoneCommandError>> + use<> {
            self.submit(move |reply| Ok(ObserverRequest::Detach(scope.decode()?, reply)))
        }

        // Enqueue while the native owner still holds the matching connection.
        fn submit<T, F>(
            &self,
            request: F,
        ) -> impl Future<Output = Result<T, PhoneCommandError>> + use<T, F>
        where
            F: FnOnce(Reply<T>) -> Result<ObserverRequest, PhoneCommandError>,
        {
            let (reply, response) = oneshot::channel();
            let queued = request(reply).and_then(|request| {
                if self.status() != ConnectionState::Connected {
                    return Err(PhoneCommandError::Unavailable);
                }
                self.observer
                    .try_send(request)
                    .map_err(|error| match error {
                        mpsc::error::TrySendError::Full(_) => PhoneCommandError::Busy,
                        mpsc::error::TrySendError::Closed(_) => PhoneCommandError::Unavailable,
                    })
            });
            async move {
                queued?;
                response.await.map_err(|_| PhoneCommandError::Unavailable)?
            }
        }

        // @invariant: Queue the request on this connection before the native owner releases its lock.
        pub fn confirm_fingerprint(
            &self,
            attempt_id: AttemptId,
        ) -> impl Future<Output = Result<ConnectionState, PhoneCommandError>> + use<> {
            let response = if matches!(
                self.status(),
                ConnectionState::PairingPending { attempt_id: live, .. } if live == attempt_id
            ) {
                let (reply, response) = oneshot::channel();
                self.confirm
                    .try_send(Confirmation { attempt_id, reply })
                    .map(|()| response)
                    .map_err(|_| PhoneCommandError::StaleAttempt)
            } else {
                Err(PhoneCommandError::StaleAttempt)
            };
            async move {
                response?
                    .await
                    .map_err(|_| PhoneCommandError::StaleAttempt)?
            }
        }

        pub async fn disconnect(&mut self) {
            self.cancel();
            if let Some(task) = self.task.take() {
                let _ = task.await;
            }
            self.updates.send_replace(ConnectionState::Disconnected);
        }

        fn cancel(&self) {
            #[cfg(target_os = "ios")]
            if let Some(cancelled) = &self.cancelled {
                cancelled.store(true, Ordering::Release);
            }
            if let Some(task) = &self.task {
                task.abort();
            }
        }

        #[cfg(any(feature = "wifi-test-fixtures", test))]
        #[doc(hidden)]
        pub fn over_test_stream<S, K>(stream: S, store: K) -> Self
        where
            S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
            K: remote_sessions_protocol::wifi_keystore::KeyStore + Send + Sync + 'static,
        {
            use remote_sessions_protocol::wifi_keystore::{
                Slot, host_pin_status, load_or_create_identity, store_host_pin,
            };
            Self::start(move |task| async move {
                let identity = match load_or_create_identity(&store, Slot::PhoneStatic) {
                    Ok(identity) => identity,
                    Err(_) => return ConnectionState::KeyStoreUnavailable,
                };
                drive(
                    stream,
                    identity,
                    task,
                    false,
                    |host, _| std::future::ready(host_pin_status(&store, &host)),
                    |host, _| std::future::ready(store_host_pin(&store, &host)),
                )
                .await
            })
        }
    }

    impl Drop for PhoneConnection {
        fn drop(&mut self) {
            self.cancel();
        }
    }

    async fn drive<S, F, W>(
        stream: S,
        identity: StaticIdentity,
        task: PhoneTask,
        pinned_only: bool,
        pin_status: impl FnOnce([u8; 32], Instant) -> F,
        persist_pin: impl FnOnce([u8; 32], Instant) -> W,
    ) -> ConnectionState
    where
        S: AsyncRead + AsyncWrite + Unpin,
        F: Future<Output = Result<PinStatus, KeyStoreError>>,
        W: Future<Output = Result<(), KeyStoreError>>,
    {
        let mut channel = match Channel::handshake(stream, Role::Phone, &identity).await {
            Ok(channel) => channel,
            #[cfg(target_os = "ios")]
            Err(WireError::Io | WireError::Timeout) => return unreachable(),
            Err(error) => return transport_state(error),
        };
        drop(identity);

        let host = *channel.peer_static();
        let deadline = channel.pairing_deadline();
        let pin = match timeout_at(deadline, pin_status(host, deadline)).await {
            Ok(Ok(pin)) => pin,
            Ok(Err(KeyStoreError::PinMismatch)) => return ConnectionState::HostPinChanged,
            Ok(Err(_)) | Err(_) => return ConnectionState::KeyStoreUnavailable,
        };
        if pinned_only && pin != PinStatus::PinnedMatch {
            return ConnectionState::HostPinChanged;
        }

        let PhoneTask {
            attempt_id,
            updates,
            confirm,
            observer,
        } = task;
        let pairing = async {
            channel.send(Message::PhoneHello(pin)).await?;
            expect(&mut channel, Message::HostHello).await?;
            match channel.next_pairing_message().await? {
                Message::PairingPending if !pinned_only => {
                    compare_fingerprint(&mut channel, attempt_id, &updates, confirm, pin).await?;
                    updates.send_replace(ConnectionState::SavingHostPin);
                    let deadline = channel.pairing_deadline();
                    match timeout_at(deadline, persist_pin(host, deadline)).await {
                        Ok(Ok(())) => {}
                        Ok(Err(_)) | Err(_) => return Ok(ConnectionState::KeyStoreUnavailable),
                    }
                    channel.send(Message::PinStored).await?;
                    expect(&mut channel, Message::HostHello).await?;
                }
                Message::HostHello if pin == PinStatus::PinnedMatch => {}
                _ => return Err(WireError::Message),
            }
            updates.send_replace(ConnectionState::Connected);
            run_observer(&mut channel, observer).await?;
            Ok(ConnectionState::Reconnect)
        };
        match pairing.await {
            Ok(state) => state,
            Err(error) => transport_state(error),
        }
    }

    async fn expect<S: AsyncRead + AsyncWrite + Unpin>(
        channel: &mut Channel<S>,
        expected: Message,
    ) -> Result<(), WireError> {
        (channel.next_pairing_message().await? == expected)
            .then_some(())
            .ok_or(WireError::Message)
    }

    async fn run_observer<S: AsyncRead + AsyncWrite + Unpin>(
        channel: &mut Channel<S>,
        mut requests: mpsc::Receiver<ObserverRequest>,
    ) -> Result<(), WireError> {
        let mut pending = None;
        let mut view: Option<CurrentView> = None;
        loop {
            match channel.next_observer_event(requests.recv()).await? {
                ObserverEvent::Ready(Some(ObserverRequest::Inventory(cursor, reply))) => {
                    if pending.is_some() {
                        let _ = reply.send(Err(PhoneCommandError::Busy));
                        continue;
                    }
                    channel
                        .send_observer(ObserverMessage::ListManagedSessions { cursor })
                        .await?;
                    pending = Some(PendingRequest::Inventory(reply));
                }
                ObserverEvent::Ready(Some(ObserverRequest::Attach(target, reply))) => {
                    if pending.is_some() || view.is_some() {
                        let _ = reply.send(Err(PhoneCommandError::Busy));
                        continue;
                    }
                    channel
                        .send_observer(ObserverMessage::AttachObserver { target })
                        .await?;
                    pending = Some(PendingRequest::Attach(target, reply));
                }
                ObserverEvent::Ready(Some(ObserverRequest::Read(scope, reply))) => {
                    let result = view
                        .as_mut()
                        .filter(|current| current.scope == scope)
                        .map(|current| PhoneOutput {
                            scope: scope.into(),
                            chunks: std::mem::take(&mut current.chunks),
                        })
                        .ok_or(PhoneCommandError::Unavailable);
                    let _ = reply.send(result);
                }
                ObserverEvent::Ready(Some(ObserverRequest::Detach(scope, reply))) => {
                    if pending.is_some() {
                        let _ = reply.send(Err(PhoneCommandError::Busy));
                        continue;
                    }
                    if !view.as_ref().is_some_and(|current| current.scope == scope) {
                        let _ = reply.send(Err(PhoneCommandError::Unavailable));
                        continue;
                    }
                    view = None;
                    channel
                        .send_observer(ObserverMessage::DetachView { scope })
                        .await?;
                    pending = Some(PendingRequest::Detach(scope, reply));
                }
                ObserverEvent::Ready(None) => return Err(WireError::Closed),
                ObserverEvent::Message(message) => {
                    receive_observer(message, &mut pending, &mut view)?
                }
            }
        }
    }

    fn receive_observer(
        message: ObserverMessage,
        pending: &mut Option<PendingRequest>,
        view: &mut Option<CurrentView>,
    ) -> Result<(), WireError> {
        match message {
            ObserverMessage::SessionInventory { rows, next_cursor } => {
                let Some(PendingRequest::Inventory(reply)) = pending.take() else {
                    return Err(WireError::Message);
                };
                let _ = reply.send(Ok(PhoneInventory {
                    rows: rows.into_iter().map(PhoneInventoryRow::from).collect(),
                    next_cursor: next_cursor.map(encode_hex),
                }));
            }
            ObserverMessage::ViewAttached {
                target,
                scope,
                cols,
                rows,
            } => {
                let Some(PendingRequest::Attach(expected, reply)) = pending.take() else {
                    return Err(WireError::Message);
                };
                if expected != target {
                    let _ = reply.send(Err(PhoneCommandError::Unavailable));
                    return Err(WireError::Message);
                }
                *view = Some(CurrentView {
                    scope,
                    sequence: 0,
                    chunks: Vec::new(),
                });
                reply
                    .send(Ok(PhoneAttachment {
                        target: PhoneTarget {
                            session_id: encode_hex(target.session_id),
                            runtime_id: encode_hex(target.runtime_id),
                        },
                        scope: scope.into(),
                        cols,
                        rows,
                        read_only: true,
                    }))
                    .map_err(|_| WireError::Closed)?;
            }
            ObserverMessage::TerminalOutput {
                scope,
                sequence,
                bytes,
            } => {
                let Some(current) = view.as_mut().filter(|current| current.scope == scope) else {
                    // Output already in transit for a View being detached is discarded.
                    return Ok(());
                };
                if current.sequence.checked_add(1) != Some(sequence) {
                    return Err(WireError::Message);
                }
                if current.chunks.len() == MAX_VIEW_OUTPUT_CHUNKS {
                    return Err(WireError::Closed);
                }
                current.sequence = sequence;
                current.chunks.push(OutputChunk { sequence, bytes });
            }
            ObserverMessage::Status {
                scope: Some(scope),
                status,
            } => {
                if matches!(pending, Some(PendingRequest::Detach(expected, _)) if *expected == scope)
                    && matches!(status, ObserverStatus::Detached | ObserverStatus::StaleView)
                {
                    if let Some(PendingRequest::Detach(_, reply)) = pending.take() {
                        let _ = reply.send(Ok(()));
                    }
                } else if view.as_ref().is_some_and(|current| current.scope == scope) {
                    *view = None;
                }
            }
            ObserverMessage::Status {
                scope: None,
                status,
            } => {
                let error = match status {
                    ObserverStatus::InvalidCursor => PhoneCommandError::InvalidCursor,
                    ObserverStatus::Busy => PhoneCommandError::Busy,
                    ObserverStatus::Denied => PhoneCommandError::PendingReview,
                    _ => PhoneCommandError::Unavailable,
                };
                match pending.take() {
                    Some(PendingRequest::Inventory(reply)) => {
                        let _ = reply.send(Err(error));
                    }
                    Some(PendingRequest::Attach(_, reply)) => {
                        let _ = reply.send(Err(error));
                    }
                    _ => return Err(WireError::Message),
                }
            }
            _ => return Err(WireError::Message),
        }
        Ok(())
    }

    async fn compare_fingerprint<S: AsyncRead + AsyncWrite + Unpin>(
        channel: &mut Channel<S>,
        attempt_id: AttemptId,
        updates: &watch::Sender<ConnectionState>,
        mut confirm: mpsc::Receiver<Confirmation>,
        pin: PinStatus,
    ) -> Result<(), WireError> {
        let fingerprint = channel.fingerprint();
        updates.send_replace(ConnectionState::PairingPending {
            attempt_id: attempt_id.clone(),
            fingerprint: fingerprint.clone(),
        });
        let confirmation = loop {
            tokio::select! {
                biased;
                confirmation = confirm.recv() => {
                    let confirmation = confirmation.ok_or(WireError::Closed)?;
                    if confirmation.attempt_id != attempt_id
                        || Instant::now() >= channel.pairing_deadline()
                        || confirmation.reply.is_closed()
                    {
                        let _ = confirmation.reply.send(Err(PhoneCommandError::StaleAttempt));
                        continue;
                    }
                    break confirmation;
                }
                _ = sleep(PAIRING_POLL) => {
                    channel.send(Message::PhoneHello(pin)).await?;
                    expect(channel, Message::PairingPending).await?;
                }
            }
        };
        drop(confirm);
        channel.send(Message::PhoneConfirmed).await?;
        expect(channel, Message::PairingPending).await?;
        let state = ConnectionState::AwaitingMacApproval { fingerprint };
        updates.send_replace(state.clone());
        let _ = confirmation.reply.send(Ok(state));
        loop {
            sleep(PAIRING_POLL).await;
            channel.send(Message::PhoneHello(pin)).await?;
            match channel.next_pairing_message().await? {
                Message::HostHello => return Ok(()),
                Message::PairingPending => {}
                _ => return Err(WireError::Message),
            }
        }
    }

    #[cfg(target_os = "ios")]
    fn unreachable() -> ConnectionState {
        ConnectionState::Unreachable {
            advice: "Check that both devices are on the same Wi-Fi and the Mac listener is enabled. Allow Local Network access in iPhone Settings, then retry with the Mac's current address.",
        }
    }

    fn transport_state(error: WireError) -> ConnectionState {
        match error {
            WireError::Closed | WireError::Io | WireError::Timeout => ConnectionState::Reconnect,
            WireError::Length | WireError::Noise | WireError::Message => {
                ConnectionState::ProtocolRejected
            }
        }
    }

    #[cfg(target_os = "ios")]
    mod ios_keys {
        use super::{Instant, KeyStoreError};
        use std::{
            ffi::{c_char, c_void},
            ptr,
            sync::{
                Arc, Mutex,
                atomic::{AtomicBool, Ordering},
            },
        };

        static KEYCHAIN: Mutex<()> = Mutex::new(());
        type CfRef = *const c_void;

        #[link(name = "Security", kind = "framework")]
        unsafe extern "C" {
            static kSecClass: CfRef;
            static kSecClassGenericPassword: CfRef;
            static kSecAttrService: CfRef;
            static kSecAttrAccount: CfRef;
            static kSecAttrSynchronizable: CfRef;
            static kSecUseAuthenticationUI: CfRef;
            static kSecUseAuthenticationUIFail: CfRef;
            fn SecItemDelete(query: CfRef) -> i32;
        }

        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            static kCFBooleanFalse: CfRef;
            static kCFTypeDictionaryKeyCallBacks: c_void;
            static kCFTypeDictionaryValueCallBacks: c_void;
            fn CFStringCreateWithCString(
                allocator: CfRef,
                string: *const c_char,
                encoding: u32,
            ) -> CfRef;
            fn CFDictionaryCreate(
                allocator: CfRef,
                keys: *const CfRef,
                values: *const CfRef,
                count: isize,
                key_callbacks: CfRef,
                value_callbacks: CfRef,
            ) -> CfRef;
            fn CFRelease(value: CfRef);
        }

        struct Owned(CfRef);

        impl Owned {
            fn new(value: CfRef) -> Result<Self, KeyStoreError> {
                if value.is_null() {
                    return Err(KeyStoreError::Unavailable);
                }
                Ok(Self(value))
            }
        }

        impl Drop for Owned {
            fn drop(&mut self) {
                unsafe { CFRelease(self.0) };
            }
        }

        pub(super) async fn access<T: Send + 'static>(
            cancelled: Arc<AtomicBool>,
            deadline: Instant,
            operation: impl FnOnce() -> Result<T, KeyStoreError> + Send + 'static,
        ) -> Result<T, KeyStoreError> {
            tokio::task::spawn_blocking(move || {
                let _guard = KEYCHAIN.lock().map_err(|_| KeyStoreError::Unavailable)?;
                // @invariant: A blocking job can acquire the Keychain lock after its caller times out.
                if cancelled.load(Ordering::Acquire) || Instant::now() >= deadline {
                    return Err(KeyStoreError::Unavailable);
                }
                operation()
            })
            .await
            .map_err(|_| KeyStoreError::Unavailable)?
        }

        pub(super) fn clear_host_pin() -> Result<(), KeyStoreError> {
            const UTF8: u32 = 0x0800_0100;
            // Keep the strings alive for the borrowed dictionary entries.
            let status = unsafe {
                let service = Owned::new(CFStringCreateWithCString(
                    ptr::null(),
                    c"dev.remotesessions.app.wifi-trial".as_ptr(),
                    UTF8,
                ))?;
                let account = Owned::new(CFStringCreateWithCString(
                    ptr::null(),
                    c"pinned-host-v1".as_ptr(),
                    UTF8,
                ))?;
                let keys = [
                    kSecClass,
                    kSecAttrService,
                    kSecAttrAccount,
                    kSecAttrSynchronizable,
                    kSecUseAuthenticationUI,
                ];
                let values = [
                    kSecClassGenericPassword,
                    service.0,
                    account.0,
                    kCFBooleanFalse,
                    kSecUseAuthenticationUIFail,
                ];
                let query = Owned::new(CFDictionaryCreate(
                    ptr::null(),
                    keys.as_ptr(),
                    values.as_ptr(),
                    keys.len() as isize,
                    &raw const kCFTypeDictionaryKeyCallBacks,
                    &raw const kCFTypeDictionaryValueCallBacks,
                ))?;
                SecItemDelete(query.0)
            };
            match status {
                0 | -25300 => Ok(()),
                -128 | -25293 | -25308 | -25315 | -34018 => Err(KeyStoreError::AccessDenied),
                _ => Err(KeyStoreError::Unavailable),
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use remote_sessions_protocol::wifi_keystore::{
            Add, KeyStore, KeyValue, Slot, load_or_create_identity,
        };
        use std::{future::pending, time::Duration};
        use tokio::{
            io::duplex,
            time::{Instant, timeout},
        };

        struct FixtureKeys;

        impl KeyStore for FixtureKeys {
            fn read(&self, slot: Slot) -> Result<Option<KeyValue>, KeyStoreError> {
                Ok(match slot {
                    Slot::HostStatic => Some(KeyValue::new([1; 32])),
                    Slot::PhoneStatic => Some(KeyValue::new([2; 32])),
                    Slot::PinnedHost => None,
                })
            }

            fn add(&self, _: Slot, _: &KeyValue) -> Result<Add, KeyStoreError> {
                panic!("fixture identities are preloaded")
            }
        }

        #[tokio::test(start_paused = true)]
        async fn phone_observer_forwards_cursor_and_drains_only_current_scope() {
            let phone_identity = load_or_create_identity(&FixtureKeys, Slot::PhoneStatic).unwrap();
            let host_identity = load_or_create_identity(&FixtureKeys, Slot::HostStatic).unwrap();
            let (phone_stream, host_stream) = duplex(8192);
            let target = ManagedTarget {
                session_id: [1; 16],
                runtime_id: [2; 16],
            };
            let scope = ObserverScope {
                view_id: [3; 16],
                epoch: [4; 16],
            };
            let stale = ObserverScope {
                view_id: scope.view_id,
                epoch: [5; 16],
            };
            let cursor = [0xab; 32];
            let (sent, output_ready) = oneshot::channel();
            let host = tokio::spawn(async move {
                let mut host = Channel::handshake(host_stream, Role::Host, &host_identity)
                    .await
                    .unwrap();
                expect(&mut host, Message::PhoneHello(PinStatus::PinnedMatch))
                    .await
                    .unwrap();
                host.send(Message::HostHello).await.unwrap();
                host.send(Message::HostHello).await.unwrap();
                for (request_cursor, next_cursor) in [(None, Some(cursor)), (Some(cursor), None)] {
                    assert_eq!(
                        host.next_observer_message().await,
                        Ok(ObserverMessage::ListManagedSessions {
                            cursor: request_cursor
                        }),
                    );
                    host.send_observer(ObserverMessage::SessionInventory {
                        rows: vec![ManagedSession {
                            session_id: target.session_id,
                            runtime_id: Some(target.runtime_id),
                            provider: ManagedProvider::Codex,
                            state: ManagedState::Running,
                        }],
                        next_cursor,
                    })
                    .await
                    .unwrap();
                }
                assert_eq!(
                    host.next_observer_message().await,
                    Ok(ObserverMessage::AttachObserver { target }),
                );
                host.send_observer(ObserverMessage::ViewAttached {
                    target,
                    scope,
                    cols: 120,
                    rows: 36,
                })
                .await
                .unwrap();
                host.send_observer(ObserverMessage::TerminalOutput {
                    scope: stale,
                    sequence: 1,
                    bytes: vec![255],
                })
                .await
                .unwrap();
                for sequence in 1..=MAX_VIEW_OUTPUT_CHUNKS as u64 {
                    host.send_observer(ObserverMessage::TerminalOutput {
                        scope,
                        sequence,
                        bytes: vec![sequence as u8],
                    })
                    .await
                    .unwrap();
                }
                sent.send(()).unwrap();
                assert_eq!(
                    host.next_observer_message().await,
                    Ok(ObserverMessage::DetachView { scope })
                );
                host.send_observer(ObserverMessage::Status {
                    scope: Some(scope),
                    status: ObserverStatus::Detached,
                })
                .await
                .unwrap();
                assert_eq!(host.next_observer_message().await, Err(WireError::Closed));
            });
            let mut phone = PhoneConnection::start(move |task| {
                drive(
                    phone_stream,
                    phone_identity,
                    task,
                    true,
                    |_, _| async { Ok(PinStatus::PinnedMatch) },
                    |_, _| async { unreachable!() },
                )
            });
            phone
                .subscribe()
                .wait_for(|state| *state == ConnectionState::Connected)
                .await
                .unwrap();
            let page = phone.inventory(None).await.unwrap();
            assert_eq!(page.next_cursor.as_deref(), Some("ab".repeat(32).as_str()));
            assert!(matches!(
                phone.inventory(Some("AB".repeat(32))).await,
                Err(PhoneCommandError::InvalidCursor)
            ));
            assert!(
                phone
                    .inventory(page.next_cursor)
                    .await
                    .unwrap()
                    .next_cursor
                    .is_none()
            );
            let attachment = phone
                .attach(PhoneTarget {
                    session_id: encode_hex(target.session_id),
                    runtime_id: encode_hex(target.runtime_id),
                })
                .await
                .unwrap();
            assert!(attachment.read_only);
            assert_eq!((attachment.cols, attachment.rows), (120, 36));
            output_ready.await.unwrap();
            assert!(matches!(
                phone.read(stale.into()).await,
                Err(PhoneCommandError::Unavailable)
            ));
            let output = phone.read(scope.into()).await.unwrap();
            assert_eq!(output.chunks.len(), MAX_VIEW_OUTPUT_CHUNKS);
            for (index, chunk) in output.chunks.iter().enumerate() {
                assert_eq!(chunk.sequence, index as u64 + 1);
                assert_eq!(chunk.bytes, [index as u8 + 1]);
            }
            assert!(phone.read(scope.into()).await.unwrap().chunks.is_empty());
            phone.detach(scope.into()).await.unwrap();
            assert!(matches!(
                phone.read(scope.into()).await,
                Err(PhoneCommandError::Unavailable)
            ));
            phone.disconnect().await;
            host.await.unwrap();
        }

        #[tokio::test(start_paused = true)]
        async fn dropping_phone_owner_clears_pairing_and_closes_stream() {
            let identity = load_or_create_identity(&FixtureKeys, Slot::HostStatic).unwrap();
            let (phone_stream, host_stream) = duplex(256);
            let (received, confirming) = oneshot::channel();
            let host = tokio::spawn(async move {
                let mut host = Channel::handshake(host_stream, Role::Host, &identity)
                    .await
                    .unwrap();
                assert_eq!(
                    host.next_pairing_message().await,
                    Ok(Message::PhoneHello(PinStatus::NeedsHostPin))
                );
                host.send(Message::HostHello).await.unwrap();
                host.send(Message::PairingPending).await.unwrap();
                expect(&mut host, Message::PhoneConfirmed).await.unwrap();
                received.send(()).unwrap();
                host.next_pairing_message().await
            });
            let phone = PhoneConnection::over_test_stream(phone_stream, FixtureKeys);
            let mut observed = phone.subscribe();
            let attempt = match &*timeout(
                Duration::from_secs(1),
                observed.wait_for(|state| matches!(state, ConnectionState::PairingPending { .. })),
            )
            .await
            .unwrap()
            .unwrap()
            {
                ConnectionState::PairingPending { attempt_id, .. } => attempt_id.clone(),
                _ => unreachable!(),
            };

            let response = phone.confirm_fingerprint(attempt);
            confirming.await.unwrap();
            drop(phone);

            assert_eq!(response.await, Err(PhoneCommandError::StaleAttempt));
            let closed = timeout(Duration::from_secs(1), host)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(closed, Err(WireError::Closed));
            assert_eq!(*observed.borrow(), ConnectionState::Disconnected);
        }

        #[tokio::test(start_paused = true)]
        async fn phone_confirmation_fails_if_host_closes_before_acknowledgment() {
            let identity = load_or_create_identity(&FixtureKeys, Slot::HostStatic).unwrap();
            let (phone_stream, host_stream) = duplex(256);
            let (received, confirming) = oneshot::channel();
            let (close, held) = oneshot::channel();
            let host = tokio::spawn(async move {
                let mut host = Channel::handshake(host_stream, Role::Host, &identity)
                    .await
                    .unwrap();
                expect(&mut host, Message::PhoneHello(PinStatus::NeedsHostPin))
                    .await
                    .unwrap();
                host.send(Message::HostHello).await.unwrap();
                host.send(Message::PairingPending).await.unwrap();
                expect(&mut host, Message::PhoneConfirmed).await.unwrap();
                received.send(()).unwrap();
                held.await.unwrap();
            });
            let phone = PhoneConnection::over_test_stream(phone_stream, FixtureKeys);
            let mut observed = phone.subscribe();
            let attempt = match &*observed
                .wait_for(|state| matches!(state, ConnectionState::PairingPending { .. }))
                .await
                .unwrap()
            {
                ConnectionState::PairingPending { attempt_id, .. } => attempt_id.clone(),
                _ => unreachable!(),
            };

            let response = phone.confirm_fingerprint(attempt.clone());
            confirming.await.unwrap();
            assert_eq!(
                timeout(Duration::from_secs(1), phone.confirm_fingerprint(attempt))
                    .await
                    .expect("duplicate confirmation waited for the host"),
                Err(PhoneCommandError::StaleAttempt)
            );
            close.send(()).unwrap();
            assert_eq!(response.await, Err(PhoneCommandError::StaleAttempt));
            host.await.unwrap();
            assert_eq!(phone.status(), ConnectionState::Reconnect);
        }

        #[tokio::test(start_paused = true)]
        async fn failed_pin_write_closes_without_acknowledging_trust() {
            let identity = load_or_create_identity(&FixtureKeys, Slot::HostStatic).unwrap();
            let phone_identity = load_or_create_identity(&FixtureKeys, Slot::PhoneStatic).unwrap();
            let (phone_stream, host_stream) = duplex(256);
            let host = tokio::spawn(async move {
                let mut host = Channel::handshake(host_stream, Role::Host, &identity)
                    .await
                    .unwrap();
                expect(&mut host, Message::PhoneHello(PinStatus::NeedsHostPin))
                    .await
                    .unwrap();
                host.send(Message::HostHello).await.unwrap();
                host.send(Message::PairingPending).await.unwrap();
                expect(&mut host, Message::PhoneConfirmed).await.unwrap();
                host.send(Message::PairingPending).await.unwrap();
                expect(&mut host, Message::PhoneHello(PinStatus::NeedsHostPin))
                    .await
                    .unwrap();
                host.send(Message::HostHello).await.unwrap();
                host.next_pairing_message().await
            });
            let phone = PhoneConnection::start(move |task| {
                drive(
                    phone_stream,
                    phone_identity,
                    task,
                    false,
                    |_, _| async { Ok(PinStatus::NeedsHostPin) },
                    |_, _| async { Err(KeyStoreError::AccessDenied) },
                )
            });
            let mut observed = phone.subscribe();
            let attempt = match &*observed
                .wait_for(|state| matches!(state, ConnectionState::PairingPending { .. }))
                .await
                .unwrap()
            {
                ConnectionState::PairingPending { attempt_id, .. } => attempt_id.clone(),
                _ => unreachable!(),
            };
            phone.confirm_fingerprint(attempt).await.unwrap();
            assert_eq!(host.await.unwrap(), Err(WireError::Closed));
            assert_eq!(phone.status(), ConnectionState::KeyStoreUnavailable);
        }

        #[tokio::test(start_paused = true)]
        async fn phone_pin_lookup_obeys_channel_idle_deadline() {
            let phone = load_or_create_identity(&FixtureKeys, Slot::PhoneStatic).unwrap();
            let host = load_or_create_identity(&FixtureKeys, Slot::HostStatic).unwrap();
            let (phone_stream, host_stream) = duplex(256);
            let phone = PhoneConnection::start(move |task| {
                drive(
                    phone_stream,
                    phone,
                    task,
                    false,
                    |_, _| pending(),
                    |_, _| async { unreachable!() },
                )
            });
            let mut state = phone.subscribe();
            let _host = Channel::handshake(host_stream, Role::Host, &host)
                .await
                .unwrap();
            let established = Instant::now();

            let state = timeout(
                Duration::from_secs(31),
                state.wait_for(|state| *state == ConnectionState::KeyStoreUnavailable),
            )
            .await
            .unwrap()
            .unwrap();
            assert_eq!(*state, ConnectionState::KeyStoreUnavailable);
            assert!(established.elapsed() >= Duration::from_secs(30));
        }
    }
}
