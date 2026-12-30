//! Trusted client boundary for pairing and scoped phone Views.
pub use remote_sessions_protocol::{Status, scaffold_status};

#[cfg(any(target_os = "ios", feature = "wifi-test-fixtures", test))]
pub mod wifi {
    use remote_sessions_protocol::{
        wifi_keystore::{KeyStoreError, StaticIdentity},
        wifi_wire::{
            CONTROL_RENEW_INTERVAL, Channel, ControlGrant, InputDisposition, InventoryCursor,
            MAX_VIEW_OUTPUT_CHUNKS, ManagedProvider, ManagedSession, ManagedState, ManagedTarget,
            Message, ObserverEvent, ObserverMessage, ObserverScope, ObserverStatus, OrdinaryKey,
            PinStatus, Role, TerminalAction, TrialConnectionId, WireError,
            check_frame_write_deadline,
        },
    };
    use serde::{Deserialize, Serialize};
    use std::{
        fmt::Write,
        future, io,
        pin::Pin,
        sync::atomic::{AtomicU64, Ordering},
        sync::{Arc, Mutex},
        task::{Context, Poll},
        time::Duration,
    };
    use tokio::{
        io::{AsyncRead, AsyncWrite, ReadBuf},
        sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot, watch},
        task::JoinHandle,
        time::{Instant, sleep, timeout_at},
    };

    static NEXT_ATTEMPT: AtomicU64 = AtomicU64::new(1);
    const PAIRING_POLL: Duration = Duration::from_millis(250);
    const RENDERER_TIMEOUT: Duration = Duration::from_secs(3);

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(transparent)]
    pub struct AttemptId(String);

    impl AttemptId {
        pub fn reserve() -> Self {
            Self(NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed).to_string())
        }
    }

    #[derive(Clone)]
    struct RendererLifetime(watch::Sender<Option<Instant>>);

    impl RendererLifetime {
        #[cfg(any(target_os = "ios", test))]
        fn new() -> Self {
            Self(watch::channel(Some(Instant::now() + RENDERER_TIMEOUT)).0)
        }

        fn pulse(&self) -> bool {
            self.0.send_if_modified(|deadline| {
                let now = Instant::now();
                if deadline.is_some_and(|deadline| now < deadline) {
                    *deadline = Some(now + RENDERER_TIMEOUT);
                    true
                } else {
                    false
                }
            })
        }

        fn is_live(&self) -> bool {
            self.0
                .borrow()
                .is_some_and(|deadline| Instant::now() < deadline)
        }

        async fn lost(&self) {
            let mut observed = self.0.subscribe();
            loop {
                let deadline = observed
                    .borrow_and_update()
                    .filter(|deadline| Instant::now() < *deadline);
                let Some(deadline) = deadline else {
                    return;
                };
                tokio::select! {
                    _ = observed.changed() => {}
                    _ = tokio::time::sleep_until(deadline) => {}
                }
            }
        }
    }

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

    impl ConnectionState {
        fn is_active(&self) -> bool {
            matches!(
                self,
                Self::Connecting
                    | Self::PairingPending { .. }
                    | Self::AwaitingMacApproval { .. }
                    | Self::SavingHostPin
                    | Self::Connected
            )
        }
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum PhoneCommandError {
        InvalidEndpoint,
        StaleAttempt,
        InvalidCursor,
        Unavailable,
        ViewRetired,
        Busy,
        PendingReview,
        InvalidInput,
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
    #[serde(rename_all = "camelCase")]
    pub struct PhoneOutput {
        scope: PhoneViewScope,
        chunks: Vec<OutputChunk>,
        control_granted: bool,
    }

    #[derive(Serialize)]
    #[serde(untagged)]
    enum OutputChunk {
        Bytes { sequence: u64, bytes: Vec<u8> },
        Geometry { sequence: u64, geometry: ViewGrid },
    }

    #[derive(Serialize)]
    struct ViewGrid {
        cols: u16,
        rows: u16,
    }

    type Reply<T> = oneshot::Sender<Result<T, PhoneCommandError>>;

    #[derive(Deserialize)]
    #[serde(
        tag = "kind",
        content = "value",
        rename_all = "snake_case",
        deny_unknown_fields
    )]
    pub enum PhoneTypedAction {
        Scalar(char),
        Key(PhoneOrdinaryKey),
    }

    #[derive(Deserialize)]
    pub enum PhoneOrdinaryKey {
        Backspace,
        ArrowLeft,
        ArrowRight,
        ArrowUp,
        ArrowDown,
        Tab,
        Escape,
        Enter,
    }

    impl From<PhoneOrdinaryKey> for OrdinaryKey {
        fn from(key: PhoneOrdinaryKey) -> Self {
            match key {
                PhoneOrdinaryKey::Backspace => Self::Backspace,
                PhoneOrdinaryKey::ArrowLeft => Self::ArrowLeft,
                PhoneOrdinaryKey::ArrowRight => Self::ArrowRight,
                PhoneOrdinaryKey::ArrowUp => Self::ArrowUp,
                PhoneOrdinaryKey::ArrowDown => Self::ArrowDown,
                PhoneOrdinaryKey::Tab => Self::Tab,
                PhoneOrdinaryKey::Escape => Self::Escape,
                PhoneOrdinaryKey::Enter => Self::Enter,
            }
        }
    }

    #[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
    #[serde(rename_all = "snake_case")]
    pub enum PhoneInputReceipt {
        Accepted,
        Rejected,
        Unknown,
    }

    struct ControlReply<T> {
        reply: Reply<T>,
        _slot: OwnedSemaphorePermit,
    }

    impl<T> ControlReply<T> {
        fn send(self, result: Result<T, PhoneCommandError>) -> Result<(), WireError> {
            self.reply.send(result).map_err(|_| WireError::Closed)
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    enum WriteProgress {
        NotStarted,
        Written,
    }

    struct PhoneTransport<S> {
        stream: S,
        writes: Arc<Mutex<WriteProgress>>,
        renderer: Option<RendererLifetime>,
    }

    impl<S> PhoneTransport<S> {
        fn new(stream: S, renderer: Option<RendererLifetime>) -> Self {
            Self {
                stream,
                writes: Arc::new(Mutex::new(WriteProgress::NotStarted)),
                renderer,
            }
        }
    }

    impl<S: AsyncRead + Unpin> AsyncRead for PhoneTransport<S> {
        fn poll_read(
            mut self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            buf: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Pin::new(&mut self.stream).poll_read(cx, buf)
        }
    }

    impl<S: AsyncWrite + Unpin> AsyncWrite for PhoneTransport<S> {
        fn poll_write(
            self: Pin<&mut Self>,
            cx: &mut Context<'_>,
            bytes: &[u8],
        ) -> Poll<io::Result<usize>> {
            let transport = self.get_mut();
            let deadline = transport
                .renderer
                .as_ref()
                .map(|renderer| renderer.0.borrow());
            if deadline
                .as_ref()
                .is_some_and(|deadline| deadline.is_none_or(|until| Instant::now() >= until))
            {
                return Poll::Ready(Err(io::ErrorKind::BrokenPipe.into()));
            }
            #[cfg(test)]
            tests::advance_to_write_deadline(cx);
            check_frame_write_deadline()?;
            let result = Pin::new(&mut transport.stream).poll_write(cx, bytes);
            if matches!(result, Poll::Ready(Ok(count)) if count > 0) {
                *transport.writes.lock().unwrap() = WriteProgress::Written;
            }
            result
        }

        fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            check_frame_write_deadline()?;
            Pin::new(&mut self.stream).poll_flush(cx)
        }

        fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Pin::new(&mut self.stream).poll_shutdown(cx)
        }
    }

    enum InputSend {
        NotStarted,
        Sending(Arc<Mutex<WriteProgress>>),
        Possible,
    }

    impl InputSend {
        fn possible(&self) -> bool {
            match self {
                Self::NotStarted => false,
                Self::Sending(writes) => *writes.lock().unwrap() == WriteProgress::Written,
                Self::Possible => true,
            }
        }
    }

    struct InFlightInput {
        reply: Option<ControlReply<PhoneInputReceipt>>,
        send: InputSend,
    }

    impl InFlightInput {
        fn new(reply: ControlReply<PhoneInputReceipt>) -> Self {
            Self {
                reply: Some(reply),
                send: InputSend::NotStarted,
            }
        }

        fn resolve(mut self, receipt: PhoneInputReceipt) -> Result<(), WireError> {
            self.reply
                .take()
                .expect("pending input reply")
                .send(Ok(receipt))
        }
    }

    impl Drop for InFlightInput {
        fn drop(&mut self) {
            if let Some(reply) = self.reply.take() {
                let receipt = if self.send.possible() {
                    PhoneInputReceipt::Unknown
                } else {
                    PhoneInputReceipt::Rejected
                };
                let _ = reply.send(Ok(receipt));
            }
        }
    }

    enum ControlRequest {
        Acquire(ControlReply<bool>),
        Release(ControlReply<()>),
        Input(TerminalAction, ControlReply<PhoneInputReceipt>),
    }

    impl ControlRequest {
        fn is_closed(&self) -> bool {
            match self {
                Self::Acquire(reply) => reply.reply.is_closed(),
                Self::Release(reply) => reply.reply.is_closed(),
                Self::Input(_, reply) => reply.reply.is_closed(),
            }
        }

        fn reject(self, error: PhoneCommandError) {
            match self {
                Self::Acquire(reply) => {
                    let _ = reply.send(Err(error));
                }
                Self::Release(reply) => {
                    let _ = reply.send(Err(error));
                }
                Self::Input(_, reply) => {
                    let _ = reply.send(Err(error));
                }
            }
        }
    }

    enum ObserverRequest {
        Inventory(Option<InventoryCursor>, Reply<PhoneInventory>),
        Attach(ManagedTarget, Reply<PhoneAttachment>),
        Read(ObserverScope, Reply<PhoneOutput>),
        Detach(ObserverScope, Reply<()>),
        Control(ObserverScope, ControlRequest),
    }

    enum PendingRequest {
        Inventory(Reply<PhoneInventory>),
        Attach(ManagedTarget, Reply<PhoneAttachment>),
        Detach(ObserverScope, Option<Reply<()>>),
    }

    struct CurrentView {
        target: ManagedTarget,
        scope: ObserverScope,
        sequence: u64,
        chunks: Vec<OutputChunk>,
        writer: Option<PhoneWriter>,
    }

    struct PhoneWriter {
        grant: ControlGrant,
        next_sequence: u64,
        renew_at: Instant,
    }

    struct PendingControl {
        target: ManagedTarget,
        scope: ObserverScope,
        deadline: Instant,
        operation: ControlOperation,
    }

    enum ControlOperation {
        Acquire(ControlReply<bool>),
        Renew(ControlGrant),
        Release(ControlReply<()>),
        Input(ControlGrant, u64, InFlightInput),
    }

    enum ObserverWork {
        Request(Option<ObserverRequest>),
        Timer,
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
        control_slot: Arc<Semaphore>,
        task: Option<JoinHandle<()>>,
        renderer: Option<RendererLifetime>,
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
        renderer: Option<RendererLifetime>,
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
                if state.is_active() {
                    *state = ConnectionState::Disconnected;
                    return true;
                }
                false
            });
        }
    }

    impl PhoneConnection {
        #[cfg(target_os = "ios")]
        pub fn connect(endpoint: PrivateEndpoint, connection_id: AttemptId) -> Self {
            Self::connect_ios(endpoint, connection_id, false, false)
        }

        #[cfg(target_os = "ios")]
        pub fn repair(endpoint: PrivateEndpoint, connection_id: AttemptId) -> Self {
            Self::connect_ios(endpoint, connection_id, true, false)
        }

        #[cfg(target_os = "ios")]
        pub fn reconnect(endpoint: PrivateEndpoint, connection_id: AttemptId) -> Self {
            Self::connect_ios(endpoint, connection_id, false, true)
        }

        #[cfg(target_os = "ios")]
        fn connect_ios(
            endpoint: PrivateEndpoint,
            connection_id: AttemptId,
            reset_pin: bool,
            pinned_only: bool,
        ) -> Self {
            use remote_sessions_protocol::{
                wifi_keystore::{
                    AppleKeyStore, Slot, host_pin_status, load_or_create_identity, store_host_pin,
                },
                wifi_wire::CONNECT_TIMEOUT,
            };
            use tokio::{net::TcpStream, time::timeout};

            let renderer = RendererLifetime::new();
            let running = renderer.clone();
            Self::start(connection_id, Some(renderer), move |task| async move {
                let deadline = Instant::now() + CONNECT_TIMEOUT;
                let identity = timeout_at(
                    deadline,
                    keychain_access(running.clone(), deadline, move || {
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
                        keychain_access(checking, deadline, move || {
                            host_pin_status(&AppleKeyStore::new(), &host)
                        })
                    },
                    move |host, deadline| {
                        keychain_access(running, deadline, move || {
                            store_host_pin(&AppleKeyStore::new(), &host)
                        })
                    },
                )
                .await
            })
        }

        fn start<F: Future<Output = ConnectionState> + Send + 'static>(
            attempt_id: AttemptId,
            renderer: Option<RendererLifetime>,
            run: impl FnOnce(PhoneTask) -> F,
        ) -> Self {
            let (updates, state) = watch::channel(ConnectionState::Connecting);
            let (confirm, requests) = mpsc::channel(1);
            let (observer, observer_requests) = mpsc::channel(1);
            let task_status = ConnectionTaskStatus(updates.clone());
            let operation = run(PhoneTask {
                attempt_id: attempt_id.clone(),
                updates: updates.clone(),
                confirm: requests,
                observer: observer_requests,
                renderer: renderer.clone(),
            });
            let lifetime = renderer.clone();
            let task = tokio::spawn(async move {
                let result = if let Some(renderer) = &lifetime {
                    tokio::select! {
                        biased;
                        () = renderer.lost() => ConnectionState::Reconnect,
                        result = operation => result,
                    }
                } else {
                    operation.await
                };
                task_status.finish(result);
                if let Some(renderer) = lifetime {
                    renderer.0.send_replace(None);
                }
            });
            Self {
                attempt_id,
                state,
                updates,
                confirm,
                observer,
                control_slot: Arc::new(Semaphore::new(1)),
                task: Some(task),
                renderer,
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

        pub fn renderer_pulse(&self, connection_id: &AttemptId) -> bool {
            self.id() == connection_id
                && self.renderer.as_ref().is_some_and(RendererLifetime::pulse)
        }

        fn renderer_is_live(&self) -> bool {
            self.renderer.as_ref().is_none_or(RendererLifetime::is_live)
        }

        pub fn bridge_status(&self) -> PhoneStatus {
            let state = self.status();
            let state = if state.is_active() && !self.renderer_is_live() {
                ConnectionState::Reconnect
            } else {
                state
            };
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

        pub fn request_control(
            &self,
            scope: PhoneViewScope,
        ) -> impl Future<Output = Result<bool, PhoneCommandError>> + use<> {
            self.submit_control(scope, |reply| Ok(ControlRequest::Acquire(reply)))
        }

        pub fn release_control(
            &self,
            scope: PhoneViewScope,
        ) -> impl Future<Output = Result<(), PhoneCommandError>> + use<> {
            self.submit_control(scope, |reply| Ok(ControlRequest::Release(reply)))
        }

        pub fn type_action(
            &self,
            scope: PhoneViewScope,
            action: PhoneTypedAction,
        ) -> impl Future<Output = Result<PhoneInputReceipt, PhoneCommandError>> + use<> {
            let action = match action {
                PhoneTypedAction::Scalar(value) if !value.is_control() => {
                    Ok(TerminalAction::Scalar(value))
                }
                PhoneTypedAction::Scalar(_) => Err(PhoneCommandError::InvalidInput),
                PhoneTypedAction::Key(key) => Ok(TerminalAction::Key(key.into())),
            };
            let response = self.submit_control(scope, move |reply| {
                Ok(ControlRequest::Input(action?, reply))
            });
            async move {
                match response.await {
                    Err(PhoneCommandError::ViewRetired) => Ok(PhoneInputReceipt::Rejected),
                    result => result,
                }
            }
        }

        fn submit_control<T, F>(
            &self,
            scope: PhoneViewScope,
            request: F,
        ) -> impl Future<Output = Result<T, PhoneCommandError>> + use<T, F>
        where
            F: FnOnce(ControlReply<T>) -> Result<ControlRequest, PhoneCommandError>,
        {
            let slot = self.control_slot.clone().try_acquire_owned();
            self.submit(move |reply| {
                let scope = scope.decode()?;
                let _slot = slot.map_err(|_| PhoneCommandError::Busy)?;
                let request = request(ControlReply { reply, _slot })?;
                Ok(ObserverRequest::Control(scope, request))
            })
        }

        fn submit<T, F>(
            &self,
            request: F,
        ) -> impl Future<Output = Result<T, PhoneCommandError>> + use<T, F>
        where
            F: FnOnce(Reply<T>) -> Result<ObserverRequest, PhoneCommandError>,
        {
            let (reply, response) = oneshot::channel();
            let queued = if !self.renderer_is_live() {
                Err(PhoneCommandError::Unavailable)
            } else {
                request(reply).and_then(|request| {
                    if self.status() != ConnectionState::Connected {
                        return Err(PhoneCommandError::Unavailable);
                    }
                    match self.observer.try_send(request) {
                        Ok(()) => Ok(None),
                        Err(mpsc::error::TrySendError::Full(
                            request @ ObserverRequest::Detach(..),
                        )) => Ok(Some((self.observer.clone(), request))),
                        Err(mpsc::error::TrySendError::Full(_)) => Err(PhoneCommandError::Busy),
                        Err(mpsc::error::TrySendError::Closed(_)) => {
                            Err(PhoneCommandError::Unavailable)
                        }
                    }
                })
            };
            async move {
                if let Some((observer, request)) = queued? {
                    observer
                        .send(request)
                        .await
                        .map_err(|_| PhoneCommandError::Unavailable)?;
                }
                response.await.map_err(|_| PhoneCommandError::Unavailable)?
            }
        }

        // @invariant: Queue the request on this connection before the native owner releases its lock.
        pub fn confirm_fingerprint(
            &self,
            attempt_id: AttemptId,
        ) -> impl Future<Output = Result<ConnectionState, PhoneCommandError>> + use<> {
            let response = if self.renderer_is_live()
                && matches!(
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

        pub fn retire_renderer(&self) {
            if let Some(renderer) = &self.renderer {
                renderer.0.send_replace(None);
            }
        }

        fn cancel(&self) {
            self.retire_renderer();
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
            Self::start(AttemptId::reserve(), None, move |task| async move {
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
        let transport = PhoneTransport::new(stream, task.renderer.clone());
        let writes = Arc::clone(&transport.writes);
        let mut channel = match Channel::handshake(transport, Role::Phone, &identity).await {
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
            ..
        } = task;
        let pairing = async {
            channel.send(Message::PhoneHello(pin)).await?;
            expect(&mut channel, Message::HostHello).await?;
            if channel.trial_connection_id().is_some() {
                return Err(WireError::Message);
            }
            let fresh_pairing = match channel.next_pairing_message().await? {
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
                    true
                }
                Message::HostHello if pin == PinStatus::PinnedMatch => false,
                _ => return Err(WireError::Message),
            };
            let connection = channel.trial_connection_id().ok_or(WireError::Message)?;
            let observe_attachment = phone_trust_observer(connection, host, pin, fresh_pairing);
            updates.send_replace(ConnectionState::Connected);
            run_observer(&mut channel, &writes, observer, observe_attachment).await?;
            Ok(ConnectionState::Reconnect)
        };
        match pairing.await {
            Ok(state) => state,
            Err(error) => transport_state(error),
        }
    }

    fn phone_trust_observer(
        connection: TrialConnectionId,
        host: [u8; 32],
        pin: PinStatus,
        fresh_pairing: bool,
    ) -> impl Fn(ManagedTarget, ObserverScope) {
        #[cfg(target_os = "ios")]
        {
            use std::ffi::{CString, c_char, c_int};

            unsafe extern "C" {
                fn CC_SHA256(data: *const u8, len: u32, digest: *mut u8) -> *mut u8;
                fn syslog(priority: c_int, format: *const c_char, ...);
            }

            // @security: Retain the authenticated public identity digest and pin decision from before pairing can write a pin.
            let mut digest = [0; 32];
            unsafe { CC_SHA256(host.as_ptr(), host.len() as u32, digest.as_mut_ptr()) };
            let trial_connection_id = encode_hex(connection.bytes());
            let host_pin_sha256 = encode_hex(digest);
            let pin_status = match pin {
                PinStatus::PinnedMatch => "pinned_match",
                PinStatus::NeedsHostPin => "needs_host_pin",
            };
            let decision = if fresh_pairing {
                "fresh_pairing"
            } else {
                "existing_pin"
            };
            move |target: ManagedTarget, scope: ObserverScope| {
                let message = CString::new(format!(
                    concat!(
                        "Wi-Fi trial native phone trust ",
                        "{{\"trial_connection_id\":\"{}\",\"host_pin_sha256\":\"{}\",",
                        "\"pin_status\":\"{}\",\"decision\":\"{}\",",
                        "\"session_id\":\"{}\",\"runtime_id\":\"{}\",",
                        "\"view_id\":\"{}\",\"attachment_epoch\":\"{}\"}}"
                    ),
                    trial_connection_id,
                    host_pin_sha256,
                    pin_status,
                    decision,
                    encode_hex(target.session_id),
                    encode_hex(target.runtime_id),
                    encode_hex(scope.view_id),
                    encode_hex(scope.epoch),
                ))
                .expect("native trust evidence contains only fixed fields");
                const LOG_NOTICE: c_int = 5;
                unsafe { syslog(LOG_NOTICE, c"%s".as_ptr(), message.as_ptr()) };
            }
        }
        #[cfg(not(target_os = "ios"))]
        {
            let _ = (connection, host, pin, fresh_pairing);
            |_, _| {}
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
        writes: &Arc<Mutex<WriteProgress>>,
        mut requests: mpsc::Receiver<ObserverRequest>,
        observe_attachment: impl Fn(ManagedTarget, ObserverScope),
    ) -> Result<(), WireError> {
        let mut pending = None;
        let mut pending_control: Option<PendingControl> = None;
        let mut view: Option<CurrentView> = None;
        let mut scheduled_detach = None;
        loop {
            if pending.is_none()
                && let Some((scope, reply)) = scheduled_detach.take()
            {
                channel
                    .send_observer(ObserverMessage::DetachView { scope })
                    .await?;
                pending = Some(PendingRequest::Detach(scope, reply));
            }
            let retiring = scheduled_detach.is_some()
                || matches!(pending, Some(PendingRequest::Detach(_, None)));
            let deadline = pending_control
                .as_ref()
                .map(|control| control.deadline)
                .or_else(|| view.as_ref()?.writer.as_ref().map(|writer| writer.renew_at));
            let work = async {
                tokio::select! {
                    biased;
                    () = wait_for_control(deadline) => ObserverWork::Timer,
                    request = requests.recv(), if !retiring => ObserverWork::Request(request),
                }
            };
            let request = match channel.next_observer_event(work).await? {
                ObserverEvent::Ready(ObserverWork::Request(Some(request))) => request,
                ObserverEvent::Ready(ObserverWork::Request(None)) => return Err(WireError::Closed),
                ObserverEvent::Ready(ObserverWork::Timer) => {
                    if pending_control.is_some() {
                        return Err(WireError::Timeout);
                    }
                    let current = view.as_ref().ok_or(WireError::Message)?;
                    let grant = current.writer.as_ref().ok_or(WireError::Message)?.grant;
                    let mut control = current.pending_control(ControlOperation::Renew(grant));
                    control
                        .send(channel, writes, ObserverMessage::RenewControl { grant })
                        .await?;
                    pending_control = Some(control);
                    continue;
                }
                ObserverEvent::Message(
                    message @ (ObserverMessage::ControlGranted { .. }
                    | ObserverMessage::ControlDenied { .. }
                    | ObserverMessage::InputDisposition { .. }),
                ) => {
                    pending_control
                        .take()
                        .ok_or(WireError::Message)?
                        .receive(message, view.as_mut())?;
                    continue;
                }
                ObserverEvent::Message(message) => {
                    if let Some(scope) =
                        receive_observer(message, &mut pending, &mut view, &observe_attachment)?
                    {
                        scheduled_detach = Some((scope, None));
                    }
                    continue;
                }
            };
            match request {
                ObserverRequest::Inventory(cursor, reply) => {
                    if pending.is_some() {
                        let _ = reply.send(Err(PhoneCommandError::Busy));
                        continue;
                    }
                    channel
                        .send_observer(ObserverMessage::ListManagedSessions { cursor })
                        .await?;
                    pending = Some(PendingRequest::Inventory(reply));
                }
                ObserverRequest::Attach(target, reply) => {
                    if pending.is_some() || view.is_some() {
                        let _ = reply.send(Err(PhoneCommandError::Busy));
                        continue;
                    }
                    channel
                        .send_observer(ObserverMessage::AttachObserver { target })
                        .await?;
                    pending = Some(PendingRequest::Attach(target, reply));
                }
                ObserverRequest::Read(scope, reply) => {
                    let result = view
                        .as_mut()
                        .filter(|current| current.scope == scope)
                        .map(|current| PhoneOutput {
                            scope: scope.into(),
                            chunks: std::mem::take(&mut current.chunks),
                            control_granted: current.writer.is_some(),
                        })
                        .ok_or(PhoneCommandError::ViewRetired);
                    let _ = reply.send(result);
                }
                ObserverRequest::Detach(scope, reply) => {
                    if !view.as_ref().is_some_and(|current| current.scope == scope) {
                        let _ = reply.send(Err(PhoneCommandError::ViewRetired));
                        continue;
                    }
                    view = None;
                    scheduled_detach = Some((scope, Some(reply)));
                }
                ObserverRequest::Control(scope, request) => {
                    if request.is_closed() {
                        continue;
                    }
                    let Some(current) = view.as_mut().filter(|current| current.scope == scope)
                    else {
                        request.reject(PhoneCommandError::ViewRetired);
                        continue;
                    };
                    if pending_control.is_some() {
                        request.reject(PhoneCommandError::Busy);
                    } else if let Some((message, mut control)) = current.prepare_control(request)? {
                        control.send(channel, writes, message).await?;
                        pending_control = Some(control);
                    }
                }
            }
        }
    }

    async fn wait_for_control(deadline: Option<Instant>) {
        match deadline {
            Some(deadline) => tokio::time::sleep_until(deadline).await,
            None => future::pending().await,
        }
    }

    impl CurrentView {
        fn pending_control(&self, operation: ControlOperation) -> PendingControl {
            PendingControl {
                target: self.target,
                scope: self.scope,
                deadline: Instant::now() + CONTROL_RENEW_INTERVAL,
                operation,
            }
        }

        fn prepare_control(
            &mut self,
            request: ControlRequest,
        ) -> Result<Option<(ObserverMessage, PendingControl)>, WireError> {
            let (message, operation) = match request {
                ControlRequest::Acquire(reply) => {
                    if self.writer.is_some() {
                        reply.send(Err(PhoneCommandError::Busy))?;
                        return Ok(None);
                    }
                    (
                        ObserverMessage::RequestControl {
                            target: self.target,
                            scope: self.scope,
                        },
                        ControlOperation::Acquire(reply),
                    )
                }
                ControlRequest::Release(reply) => {
                    let Some(writer) = self.writer.take() else {
                        reply.send(Ok(()))?;
                        return Ok(None);
                    };
                    (
                        ObserverMessage::ReleaseControl {
                            grant: writer.grant,
                        },
                        ControlOperation::Release(reply),
                    )
                }
                ControlRequest::Input(action, reply) => {
                    let Some(writer) = self.writer.as_ref() else {
                        reply.send(Ok(PhoneInputReceipt::Rejected))?;
                        return Ok(None);
                    };
                    let grant = writer.grant;
                    let sequence = writer.next_sequence;
                    (
                        ObserverMessage::TerminalInput {
                            grant,
                            sequence,
                            action,
                        },
                        ControlOperation::Input(grant, sequence, InFlightInput::new(reply)),
                    )
                }
            };
            Ok(Some((message, self.pending_control(operation))))
        }
    }

    impl PendingControl {
        async fn send<S: AsyncRead + AsyncWrite + Unpin>(
            &mut self,
            channel: &mut Channel<S>,
            writes: &Arc<Mutex<WriteProgress>>,
            message: ObserverMessage,
        ) -> Result<(), WireError> {
            let input = match &mut self.operation {
                ControlOperation::Input(_, _, input) => {
                    *writes.lock().unwrap() = WriteProgress::NotStarted;
                    input.send = InputSend::Sending(Arc::clone(writes));
                    Some(input)
                }
                _ => None,
            };
            let result = channel.send_observer_before(message, self.deadline).await;
            if let Some(input) = input {
                input.send = if input.send.possible() {
                    InputSend::Possible
                } else {
                    InputSend::NotStarted
                };
            }
            result
        }

        fn receive(
            self,
            message: ObserverMessage,
            view: Option<&mut CurrentView>,
        ) -> Result<(), WireError> {
            let view = view.filter(|view| view.target == self.target && view.scope == self.scope);
            let denied = ObserverMessage::ControlDenied {
                target: self.target,
                scope: self.scope,
            };
            match (self.operation, message) {
                // A decoded, matching input receipt settles before any local timeout.
                (
                    ControlOperation::Input(expected, sent, reply),
                    ObserverMessage::InputDisposition {
                        grant,
                        sequence,
                        disposition,
                    },
                ) if grant == expected && sequence == sent => {
                    let receipt = match disposition {
                        InputDisposition::Accepted => PhoneInputReceipt::Accepted,
                        InputDisposition::Rejected => PhoneInputReceipt::Rejected,
                        InputDisposition::Unknown => PhoneInputReceipt::Unknown,
                    };
                    reply.resolve(receipt)?;
                    let view = view.filter(|view| {
                        view.writer
                            .as_ref()
                            .is_some_and(|writer| writer.grant == grant)
                    });
                    if disposition == InputDisposition::Accepted {
                        if let Some(writer) = view.and_then(|view| view.writer.as_mut()) {
                            writer.next_sequence = sent.checked_add(1).ok_or(WireError::Message)?;
                        }
                    } else if let Some(view) = view {
                        view.writer = None;
                    }
                    Ok(())
                }
                _ if Instant::now() >= self.deadline => Err(WireError::Timeout),
                (ControlOperation::Acquire(reply), ObserverMessage::ControlGranted { grant })
                    if grant.target == self.target && grant.scope == self.scope =>
                {
                    let Some(view) = view else {
                        return reply.send(Err(PhoneCommandError::ViewRetired));
                    };
                    view.writer = Some(PhoneWriter {
                        grant,
                        next_sequence: 0,
                        renew_at: Instant::now() + CONTROL_RENEW_INTERVAL,
                    });
                    reply.send(Ok(true))
                }
                (ControlOperation::Acquire(reply), message) if message == denied => {
                    reply.send(view.map(|_| false).ok_or(PhoneCommandError::ViewRetired))
                }
                (ControlOperation::Renew(expected), ObserverMessage::ControlGranted { grant })
                    if grant == expected =>
                {
                    if let Some(writer) = view.and_then(|view| view.writer.as_mut()) {
                        writer.renew_at = Instant::now() + CONTROL_RENEW_INTERVAL;
                    }
                    Ok(())
                }
                (ControlOperation::Renew(_), message) if message == denied => {
                    if let Some(view) = view {
                        view.writer = None;
                    }
                    Ok(())
                }
                (ControlOperation::Release(reply), message) if message == denied => {
                    reply.send(Ok(()))
                }
                _ => Err(WireError::Message),
            }
        }
    }

    fn receive_observer(
        message: ObserverMessage,
        pending: &mut Option<PendingRequest>,
        view: &mut Option<CurrentView>,
        observe_attachment: &impl Fn(ManagedTarget, ObserverScope),
    ) -> Result<Option<ObserverScope>, WireError> {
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
                    target,
                    scope,
                    sequence: 0,
                    chunks: Vec::new(),
                    writer: None,
                });
                observe_attachment(target, scope);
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
            message @ (ObserverMessage::TerminalOutput {
                scope, sequence, ..
            }
            | ObserverMessage::ViewGeometry {
                scope, sequence, ..
            }) => {
                let Some(current) = view.as_mut().filter(|current| current.scope == scope) else {
                    return Ok(None);
                };
                if current.sequence.checked_add(1) != Some(sequence) {
                    return Err(WireError::Message);
                }
                if current.chunks.len() == MAX_VIEW_OUTPUT_CHUNKS {
                    *view = None;
                    return Ok(Some(scope));
                }
                current.sequence = sequence;
                current.chunks.push(match message {
                    ObserverMessage::TerminalOutput { bytes, .. } => {
                        OutputChunk::Bytes { sequence, bytes }
                    }
                    ObserverMessage::ViewGeometry { cols, rows, .. } => OutputChunk::Geometry {
                        sequence,
                        geometry: ViewGrid { cols, rows },
                    },
                    _ => unreachable!(),
                });
            }
            ObserverMessage::Status {
                scope: Some(scope),
                status,
            } => {
                if matches!(pending, Some(PendingRequest::Detach(expected, _)) if *expected == scope)
                    && matches!(status, ObserverStatus::Detached | ObserverStatus::StaleView)
                {
                    if let Some(PendingRequest::Detach(_, Some(reply))) = pending.take() {
                        let _ = reply.send(Ok(()));
                    }
                } else if view.as_ref().is_some_and(|current| current.scope == scope) {
                    *view = None;
                }
            }
            reply @ (ObserverMessage::Status { scope: None, .. }
            | ObserverMessage::RuntimeReviewHold) => {
                let error = match reply {
                    ObserverMessage::Status {
                        status: ObserverStatus::InvalidCursor,
                        ..
                    } => PhoneCommandError::InvalidCursor,
                    ObserverMessage::Status {
                        status: ObserverStatus::Busy,
                        ..
                    } => PhoneCommandError::Busy,
                    ObserverMessage::Status {
                        status: ObserverStatus::Denied,
                        ..
                    }
                    | ObserverMessage::RuntimeReviewHold => PhoneCommandError::PendingReview,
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
        Ok(None)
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
                Message::HostHello if channel.trial_connection_id().is_none() => return Ok(()),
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

    #[cfg(any(target_os = "ios", test))]
    async fn keychain_access<T: Send + 'static>(
        renderer: RendererLifetime,
        deadline: Instant,
        operation: impl FnOnce() -> Result<T, KeyStoreError> + Send + 'static,
    ) -> Result<T, KeyStoreError> {
        static SLOT: Semaphore = Semaphore::const_new(1);
        let slot = SLOT
            .acquire()
            .await
            .map_err(|_| KeyStoreError::Unavailable)?;
        tokio::task::spawn_blocking(move || {
            let _slot = slot;
            if !renderer.is_live() || Instant::now() >= deadline {
                return Err(KeyStoreError::Unavailable);
            }
            operation()
        })
        .await
        .map_err(|_| KeyStoreError::Unavailable)?
    }

    #[cfg(target_os = "ios")]
    mod ios_keys {
        use super::KeyStoreError;
        use std::{
            ffi::{c_char, c_void},
            ptr,
        };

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
            io::{DuplexStream, duplex},
            time::{Instant, timeout},
        };

        struct FixtureKeys;

        fn fixture_trial_connection_id() -> TrialConnectionId {
            TrialConnectionId::from_bytes([
                1, 2, 3, 4, 5, 6, 0x47, 8, 0x89, 10, 11, 12, 13, 14, 15, 16,
            ])
            .unwrap()
        }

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

        #[test]
        fn timed_out_keychain_retries_leave_the_blocking_pool_available() {
            tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .max_blocking_threads(2)
                .build()
                .unwrap()
                .block_on(async {
                    let (started, running) = oneshot::channel();
                    let (release, stalled) = std::sync::mpsc::channel();
                    let deadline = Instant::now() + Duration::from_secs(2);
                    let first = tokio::spawn(timeout_at(
                        deadline,
                        keychain_access(RendererLifetime::new(), deadline, move || {
                            started.send(()).map_err(|_| KeyStoreError::Unavailable)?;
                            stalled.recv().map_err(|_| KeyStoreError::Unavailable)
                        }),
                    ));
                    running.await.unwrap();
                    assert!(first.await.unwrap().is_err());

                    for _ in 0..3 {
                        let deadline = Instant::now() + Duration::from_millis(20);
                        let retry = keychain_access(RendererLifetime::new(), deadline, || Ok(()));
                        assert!(timeout_at(deadline, retry).await.is_err());
                    }

                    timeout(Duration::from_secs(1), tokio::task::spawn_blocking(|| ()))
                        .await
                        .expect("a Keychain retry occupied the spare blocking thread")
                        .unwrap();
                    release.send(()).unwrap();

                    let deadline = Instant::now() + Duration::from_secs(1);
                    let fresh = keychain_access(RendererLifetime::new(), deadline, || Ok(42));
                    assert_eq!(timeout_at(deadline, fresh).await.unwrap(), Ok(42));
                });
        }

        #[tokio::test(start_paused = true)]
        async fn phone_renderer_loss_retires_writer() {
            async fn host_channel(stream: DuplexStream) -> Channel<DuplexStream> {
                let identity = load_or_create_identity(&FixtureKeys, Slot::HostStatic).unwrap();
                let mut host = Channel::handshake(stream, Role::Host, &identity)
                    .await
                    .unwrap();
                expect(&mut host, Message::PhoneHello(PinStatus::PinnedMatch))
                    .await
                    .unwrap();
                host.send(Message::HostHello).await.unwrap();
                host.send_authorized_hello(fixture_trial_connection_id())
                    .await
                    .unwrap();
                host
            }

            async fn grant_writer(host: &mut Channel<DuplexStream>, grant: ControlGrant) {
                let ControlGrant { target, scope, .. } = grant;
                assert_eq!(
                    host.next_observer_message().await,
                    Ok(ObserverMessage::AttachObserver { target })
                );
                host.send_observer(ObserverMessage::ViewAttached {
                    target,
                    scope,
                    cols: 80,
                    rows: 24,
                })
                .await
                .unwrap();
                assert_eq!(
                    host.next_observer_message().await,
                    Ok(ObserverMessage::RequestControl { target, scope })
                );
                host.send_observer(ObserverMessage::ControlGranted { grant })
                    .await
                    .unwrap();
            }

            let start = |stream| {
                PhoneConnection::start(
                    AttemptId::reserve(),
                    Some(RendererLifetime::new()),
                    move |task| {
                        let identity =
                            load_or_create_identity(&FixtureKeys, Slot::PhoneStatic).unwrap();
                        drive(
                            stream,
                            identity,
                            task,
                            true,
                            |_, _| async { Ok(PinStatus::PinnedMatch) },
                            |_, _| async { unreachable!() },
                        )
                    },
                )
            };
            let target = ManagedTarget {
                session_id: [1; 16],
                runtime_id: [2; 16],
            };
            let phone_target = PhoneTarget {
                session_id: encode_hex(target.session_id),
                runtime_id: encode_hex(target.runtime_id),
            };
            let old = ControlGrant {
                target,
                scope: ObserverScope {
                    view_id: [3; 16],
                    epoch: [4; 16],
                },
                id: [5; 16],
            };
            let successor = ControlGrant {
                target,
                scope: ObserverScope {
                    view_id: [6; 16],
                    epoch: [7; 16],
                },
                id: [8; 16],
            };
            for (disposition, receipt, native_loss) in [
                (
                    Some(InputDisposition::Accepted),
                    PhoneInputReceipt::Accepted,
                    true,
                ),
                (
                    Some(InputDisposition::Rejected),
                    PhoneInputReceipt::Rejected,
                    true,
                ),
                (None, PhoneInputReceipt::Unknown, true),
                (
                    Some(InputDisposition::Accepted),
                    PhoneInputReceipt::Accepted,
                    false,
                ),
            ] {
                let (old_stream, old_host) = duplex(8192);
                let (successor_stream, successor_host) = duplex(8192);
                let (typed, input_received) = oneshot::channel();
                let (retired, retirement_received) = oneshot::channel();
                let (redraw_sent, redraw_ready) = oneshot::channel();
                let host = tokio::spawn(async move {
                    let mut host = host_channel(old_host).await;
                    grant_writer(&mut host, old).await;
                    assert_eq!(
                        host.next_observer_message().await,
                        Ok(ObserverMessage::TerminalInput {
                            grant: old,
                            sequence: 0,
                            action: TerminalAction::Scalar('x'),
                        })
                    );
                    if let Some(disposition) = disposition {
                        host.send_observer(ObserverMessage::InputDisposition {
                            grant: old,
                            sequence: 0,
                            disposition,
                        })
                        .await
                        .unwrap();
                    }
                    typed.send(()).unwrap();
                    assert!(matches!(
                        host.next_observer_message().await,
                        Err(WireError::Closed | WireError::Io)
                    ));
                    retired.send(()).unwrap();

                    let mut host = host_channel(successor_host).await;
                    grant_writer(&mut host, successor).await;
                    host.send_observer(ObserverMessage::TerminalOutput {
                        scope: successor.scope,
                        sequence: 1,
                        bytes: b"runtime still running".to_vec(),
                    })
                    .await
                    .unwrap();
                    redraw_sent.send(()).unwrap();
                    assert_eq!(host.next_observer_message().await, Err(WireError::Closed));
                });
                let phone = start(old_stream);
                phone
                    .subscribe()
                    .wait_for(|state| *state == ConnectionState::Connected)
                    .await
                    .unwrap();
                phone.attach(phone_target.clone()).await.unwrap();
                assert!(phone.request_control(old.scope.into()).await.unwrap());
                let input = phone.type_action(old.scope.into(), PhoneTypedAction::Scalar('x'));
                input_received.await.unwrap();

                if let Some(disposition) = disposition {
                    let output = phone.read(old.scope.into()).await.unwrap();
                    assert_eq!(
                        output.control_granted,
                        disposition == InputDisposition::Accepted
                    );
                }
                let queued = if native_loss {
                    let half_interval = CONTROL_RENEW_INTERVAL / 2;
                    let before_renewal = Duration::from_millis(1);
                    tokio::time::advance(half_interval).await;
                    assert!(phone.renderer_pulse(phone.id()));
                    tokio::time::advance(half_interval - before_renewal).await;
                    assert!(phone.renderer_is_live());
                    let queued = (disposition == Some(InputDisposition::Accepted)).then(|| {
                        phone.type_action(old.scope.into(), PhoneTypedAction::Scalar('q'))
                    });
                    phone.retire_renderer();
                    assert!(!phone.renderer_pulse(phone.id()));
                    assert_eq!(phone.bridge_status().state, ConnectionState::Reconnect);
                    tokio::time::advance(2 * before_renewal).await;
                    queued
                } else {
                    tokio::time::advance(RENDERER_TIMEOUT).await;
                    None
                };
                assert_eq!(
                    *phone
                        .subscribe()
                        .wait_for(|state| !state.is_active())
                        .await
                        .unwrap(),
                    ConnectionState::Reconnect
                );
                if let Some(queued) = queued {
                    assert_eq!(queued.await, Err(PhoneCommandError::Unavailable));
                }
                assert_eq!(input.await, Ok(receipt));
                assert!(!phone.renderer_pulse(phone.id()));
                assert_eq!(
                    phone
                        .type_action(old.scope.into(), PhoneTypedAction::Scalar('y'))
                        .await,
                    Err(PhoneCommandError::Unavailable)
                );
                retirement_received.await.unwrap();

                let mut next = start(successor_stream);
                next.subscribe()
                    .wait_for(|state| *state == ConnectionState::Connected)
                    .await
                    .unwrap();
                assert!(!next.renderer_pulse(phone.id()));
                assert!(next.renderer_pulse(next.id()));
                let attached = next.attach(phone_target.clone()).await.unwrap();
                assert_eq!(attached.target.decode().unwrap(), target);
                assert_eq!(attached.scope.decode().unwrap(), successor.scope);
                assert_eq!(
                    next.detach(old.scope.into()).await,
                    Err(PhoneCommandError::ViewRetired)
                );
                assert!(next.request_control(successor.scope.into()).await.unwrap());
                redraw_ready.await.unwrap();
                let output = next.read(successor.scope.into()).await.unwrap();
                assert!(matches!(
                    output.chunks.as_slice(),
                    [OutputChunk::Bytes { sequence: 1, bytes }] if bytes.as_slice() == b"runtime still running"
                ));
                next.disconnect().await;
                host.await.unwrap();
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
                host.send_authorized_hello(fixture_trial_connection_id())
                    .await
                    .unwrap();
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
                host.send_observer(ObserverMessage::ViewGeometry {
                    scope: stale,
                    sequence: 1,
                    cols: 500,
                    rows: 200,
                })
                .await
                .unwrap();
                host.send_observer(ObserverMessage::Status {
                    scope: Some(stale),
                    status: ObserverStatus::Unavailable,
                })
                .await
                .unwrap();
                for sequence in 1..=MAX_VIEW_OUTPUT_CHUNKS as u64 {
                    let output = if sequence == 2 {
                        ObserverMessage::ViewGeometry {
                            scope,
                            sequence,
                            cols: 90,
                            rows: 27,
                        }
                    } else {
                        ObserverMessage::TerminalOutput {
                            scope,
                            sequence,
                            bytes: vec![sequence as u8],
                        }
                    };
                    host.send_observer(output).await.unwrap();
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
            let mut phone = PhoneConnection::start(AttemptId::reserve(), None, move |task| {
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
                Err(PhoneCommandError::ViewRetired)
            ));
            let output = phone.read(scope.into()).await.unwrap();
            assert_eq!(output.chunks.len(), MAX_VIEW_OUTPUT_CHUNKS);
            for (index, chunk) in output.chunks.iter().enumerate() {
                let expected_sequence = index as u64 + 1;
                match chunk {
                    OutputChunk::Geometry { sequence, geometry } => {
                        assert_eq!(*sequence, expected_sequence);
                        assert_eq!((*sequence, geometry.cols, geometry.rows), (2, 90, 27));
                    }
                    OutputChunk::Bytes { sequence, bytes } => {
                        assert_ne!(expected_sequence, 2);
                        assert_eq!(*sequence, expected_sequence);
                        assert_eq!(bytes.as_slice(), [index as u8 + 1]);
                    }
                }
            }
            assert!(phone.read(scope.into()).await.unwrap().chunks.is_empty());
            phone.detach(scope.into()).await.unwrap();
            assert!(matches!(
                phone.read(scope.into()).await,
                Err(PhoneCommandError::ViewRetired)
            ));
            phone.disconnect().await;
            host.await.unwrap();
        }

        #[tokio::test(start_paused = true)]
        async fn phone_receive_overflow_detaches_only_the_full_view() {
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
            let fresh = ObserverScope {
                view_id: [5; 16],
                epoch: [6; 16],
            };
            let grant = ControlGrant {
                target,
                scope,
                id: [7; 16],
            };
            let (input_received, wait_for_input) = oneshot::channel();
            let (detaching, detach_sent) = oneshot::channel();
            let (settle_detach, wait_to_settle) = oneshot::channel();
            let (redrawn, redraw_ready) = oneshot::channel();
            let (close, wait_to_close) = oneshot::channel();
            let host = tokio::spawn(async move {
                let mut host = Channel::handshake(host_stream, Role::Host, &host_identity)
                    .await
                    .unwrap();
                expect(&mut host, Message::PhoneHello(PinStatus::PinnedMatch))
                    .await
                    .unwrap();
                host.send(Message::HostHello).await.unwrap();
                host.send_authorized_hello(fixture_trial_connection_id())
                    .await
                    .unwrap();
                let list = ObserverMessage::ListManagedSessions { cursor: None };
                let inventory = ObserverMessage::SessionInventory {
                    rows: vec![ManagedSession {
                        session_id: target.session_id,
                        runtime_id: Some(target.runtime_id),
                        provider: ManagedProvider::Codex,
                        state: ManagedState::Running,
                    }],
                    next_cursor: None,
                };
                let attach = async |host: &mut Channel<DuplexStream>, scope| {
                    assert_eq!(
                        host.next_observer_message().await,
                        Ok(ObserverMessage::AttachObserver { target })
                    );
                    host.send_observer(ObserverMessage::ViewAttached {
                        target,
                        scope,
                        cols: 80,
                        rows: 24,
                    })
                    .await
                    .unwrap();
                };
                attach(&mut host, scope).await;
                assert_eq!(
                    host.next_observer_message().await,
                    Ok(ObserverMessage::RequestControl { target, scope })
                );
                host.send_observer(ObserverMessage::ControlGranted { grant })
                    .await
                    .unwrap();
                assert_eq!(
                    host.next_observer_message().await,
                    Ok(ObserverMessage::TerminalInput {
                        grant,
                        sequence: 0,
                        action: TerminalAction::Scalar('x'),
                    })
                );
                input_received.send(()).unwrap();
                assert_eq!(host.next_observer_message().await, Ok(list.clone()));
                for sequence in 1..=MAX_VIEW_OUTPUT_CHUNKS as u64 {
                    host.send_observer(ObserverMessage::TerminalOutput {
                        scope,
                        sequence,
                        bytes: vec![b'x'],
                    })
                    .await
                    .unwrap();
                }
                host.send_observer(ObserverMessage::ViewGeometry {
                    scope,
                    sequence: MAX_VIEW_OUTPUT_CHUNKS as u64 + 1,
                    cols: 100,
                    rows: 30,
                })
                .await
                .unwrap();
                host.send_observer(inventory.clone()).await.unwrap();
                assert_eq!(
                    host.next_observer_message().await,
                    Ok(ObserverMessage::DetachView { scope })
                );
                detaching.send(()).unwrap();
                wait_to_settle.await.unwrap();
                host.send_observer(ObserverMessage::Status {
                    scope: Some(scope),
                    status: ObserverStatus::StaleView,
                })
                .await
                .unwrap();
                host.send_observer(ObserverMessage::InputDisposition {
                    grant,
                    sequence: 0,
                    disposition: InputDisposition::Accepted,
                })
                .await
                .unwrap();
                assert_eq!(host.next_observer_message().await, Ok(list));
                host.send_observer(inventory).await.unwrap();
                attach(&mut host, fresh).await;
                for (scope, bytes) in [(scope, vec![b'x']), (fresh, vec![b'y'])] {
                    host.send_observer(ObserverMessage::TerminalOutput {
                        scope,
                        sequence: 1,
                        bytes,
                    })
                    .await
                    .unwrap();
                }
                redrawn.send(()).unwrap();
                wait_to_close.await.unwrap();
            });
            let phone = PhoneConnection::start(AttemptId::reserve(), None, move |task| {
                drive(
                    phone_stream,
                    phone_identity,
                    task,
                    true,
                    |_, _| async { Ok(PinStatus::PinnedMatch) },
                    |_, _| async { unreachable!() },
                )
            });
            let mut status = phone.subscribe();
            status
                .wait_for(|state| *state == ConnectionState::Connected)
                .await
                .unwrap();
            let target = PhoneTarget {
                session_id: encode_hex(target.session_id),
                runtime_id: encode_hex(target.runtime_id),
            };
            let attached = phone.attach(target.clone()).await.unwrap();
            assert_eq!(attached.scope.decode().unwrap(), scope);
            assert!(phone.request_control(scope.into()).await.unwrap());
            let input = phone.type_action(scope.into(), PhoneTypedAction::Scalar('x'));
            wait_for_input.await.unwrap();
            assert_eq!(phone.inventory(None).await.unwrap().rows.len(), 1);
            detach_sent.await.unwrap();
            let read = phone.read(scope.into());
            let close_view = phone.detach(scope.into());
            tokio::pin!(close_view);
            tokio::select! {
                biased;
                result = &mut close_view => panic!("Close View settled before overflow cleanup: {result:?}"),
                result = phone.inventory(None) => assert!(matches!(result, Err(PhoneCommandError::Busy))),
            }
            settle_detach.send(()).unwrap();
            assert!(matches!(read.await, Err(PhoneCommandError::ViewRetired)));
            assert_eq!(close_view.await, Err(PhoneCommandError::ViewRetired));
            assert_eq!(input.await, Ok(PhoneInputReceipt::Accepted));
            assert_eq!(
                phone
                    .type_action(scope.into(), PhoneTypedAction::Scalar('x'))
                    .await,
                Ok(PhoneInputReceipt::Rejected)
            );
            let page = phone.inventory(None).await.unwrap();
            assert_eq!(page.rows.len(), 1);
            assert_eq!(page.rows[0].session_id, target.session_id);
            assert_eq!(
                page.rows[0].runtime_id.as_deref(),
                Some(target.runtime_id.as_str())
            );
            let attached = phone.attach(target).await.unwrap();
            assert!(attached.read_only);
            redraw_ready.await.unwrap();
            assert_eq!(
                phone.detach(scope.into()).await,
                Err(PhoneCommandError::ViewRetired)
            );
            let output = phone.read(attached.scope).await.unwrap();
            assert_eq!(output.scope.decode().unwrap(), fresh);
            assert!(!output.control_granted);
            assert!(matches!(
                output.chunks.as_slice(),
                [OutputChunk::Bytes { sequence: 1, bytes }] if bytes.as_slice() == b"y"
            ));
            assert_eq!(phone.status(), ConnectionState::Connected);
            close.send(()).unwrap();
            host.await.unwrap();
            assert_eq!(
                *status.wait_for(|state| !state.is_active()).await.unwrap(),
                ConnectionState::Reconnect
            );
        }

        #[tokio::test(start_paused = true)]
        async fn phone_control_renews_exact_grant_and_discards_uncertain_input() {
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
            let grant = ControlGrant {
                target,
                scope,
                id: [5; 16],
            };
            let (renewed, renewal_received) = mpsc::channel(1);
            let mut renewal_received = renewal_received;
            let host = tokio::spawn(async move {
                let mut host = Channel::handshake(host_stream, Role::Host, &host_identity)
                    .await
                    .unwrap();
                expect(&mut host, Message::PhoneHello(PinStatus::PinnedMatch))
                    .await
                    .unwrap();
                host.send(Message::HostHello).await.unwrap();
                host.send_authorized_hello(fixture_trial_connection_id())
                    .await
                    .unwrap();
                assert_eq!(
                    host.next_observer_message().await,
                    Ok(ObserverMessage::AttachObserver { target })
                );
                host.send_observer(ObserverMessage::ViewAttached {
                    target,
                    scope,
                    cols: 80,
                    rows: 24,
                })
                .await
                .unwrap();
                assert_eq!(
                    host.next_observer_message().await,
                    Ok(ObserverMessage::RequestControl { target, scope })
                );
                host.send_observer(ObserverMessage::ControlGranted { grant })
                    .await
                    .unwrap();
                for (sequence, disposition) in [
                    (0, InputDisposition::Accepted),
                    (1, InputDisposition::Unknown),
                ] {
                    if sequence == 1 {
                        assert_eq!(
                            host.next_observer_message().await,
                            Ok(ObserverMessage::RenewControl { grant })
                        );
                        host.send_observer(ObserverMessage::ControlGranted { grant })
                            .await
                            .unwrap();
                        renewed.try_send(()).unwrap();
                    }
                    assert_eq!(
                        host.next_observer_message().await,
                        Ok(ObserverMessage::TerminalInput {
                            grant,
                            sequence,
                            action: TerminalAction::Scalar('é'),
                        })
                    );
                    host.send_observer(ObserverMessage::InputDisposition {
                        grant,
                        sequence,
                        disposition,
                    })
                    .await
                    .unwrap();
                }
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
            });
            let phone = PhoneConnection::start(AttemptId::reserve(), None, move |task| {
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
            phone
                .attach(PhoneTarget {
                    session_id: encode_hex(target.session_id),
                    runtime_id: encode_hex(target.runtime_id),
                })
                .await
                .unwrap();
            let type_scalar = || phone.type_action(scope.into(), PhoneTypedAction::Scalar('é'));
            assert_eq!(type_scalar().await, Ok(PhoneInputReceipt::Rejected));
            assert!(!phone.read(scope.into()).await.unwrap().control_granted);
            assert!(phone.request_control(scope.into()).await.unwrap());
            assert!(phone.read(scope.into()).await.unwrap().control_granted);
            assert_eq!(
                phone
                    .type_action(scope.into(), PhoneTypedAction::Scalar('\u{1b}'))
                    .await,
                Err(PhoneCommandError::InvalidInput)
            );
            let first = type_scalar();
            assert_eq!(type_scalar().await, Err(PhoneCommandError::Busy));
            assert_eq!(first.await, Ok(PhoneInputReceipt::Accepted));
            tokio::time::advance(CONTROL_RENEW_INTERVAL).await;
            renewal_received.recv().await.unwrap();
            assert_eq!(type_scalar().await, Ok(PhoneInputReceipt::Unknown));
            assert!(!phone.read(scope.into()).await.unwrap().control_granted);
            assert_eq!(type_scalar().await, Ok(PhoneInputReceipt::Rejected));
            phone.detach(scope.into()).await.unwrap();
            host.await.unwrap();
        }

        #[tokio::test(start_paused = true)]
        async fn phone_control_denial_settles_after_view_retirement() {
            let phone_identity = load_or_create_identity(&FixtureKeys, Slot::PhoneStatic).unwrap();
            let host_identity = load_or_create_identity(&FixtureKeys, Slot::HostStatic).unwrap();
            let (phone_stream, host_stream) = duplex(8192);
            let target = ManagedTarget {
                session_id: [1; 16],
                runtime_id: [2; 16],
            };
            let scope = |epoch| ObserverScope {
                view_id: [3; 16],
                epoch: [epoch; 16],
            };
            let host = tokio::spawn(async move {
                let mut host = Channel::handshake(host_stream, Role::Host, &host_identity)
                    .await
                    .unwrap();
                expect(&mut host, Message::PhoneHello(PinStatus::PinnedMatch))
                    .await
                    .unwrap();
                host.send(Message::HostHello).await.unwrap();
                host.send_authorized_hello(fixture_trial_connection_id())
                    .await
                    .unwrap();
                for epoch in 4..=6 {
                    let scope = scope(epoch);
                    assert_eq!(
                        host.next_observer_message().await,
                        Ok(ObserverMessage::AttachObserver { target })
                    );
                    host.send_observer(ObserverMessage::ViewAttached {
                        target,
                        scope,
                        cols: 80,
                        rows: 24,
                    })
                    .await
                    .unwrap();
                    assert_eq!(
                        host.next_observer_message().await,
                        Ok(ObserverMessage::RequestControl { target, scope })
                    );
                    if epoch != 4 {
                        let grant = ControlGrant {
                            target,
                            scope,
                            id: [epoch; 16],
                        };
                        host.send_observer(ObserverMessage::ControlGranted { grant })
                            .await
                            .unwrap();
                        if epoch == 6 {
                            break;
                        }
                        assert_eq!(
                            host.next_observer_message().await,
                            Ok(ObserverMessage::RenewControl { grant })
                        );
                    }
                    host.send_observer(ObserverMessage::Status {
                        scope: Some(scope),
                        status: ObserverStatus::Unavailable,
                    })
                    .await
                    .unwrap();
                    host.send_observer(ObserverMessage::ControlDenied { target, scope })
                        .await
                        .unwrap();
                    assert_eq!(
                        host.next_observer_message().await,
                        Ok(ObserverMessage::ListManagedSessions { cursor: None })
                    );
                    host.send_observer(ObserverMessage::SessionInventory {
                        rows: Vec::new(),
                        next_cursor: None,
                    })
                    .await
                    .unwrap();
                }
                assert_eq!(host.next_observer_message().await, Err(WireError::Closed));
            });
            let mut phone = PhoneConnection::start(AttemptId::reserve(), None, move |task| {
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
            let phone_target = PhoneTarget {
                session_id: encode_hex(target.session_id),
                runtime_id: encode_hex(target.runtime_id),
            };
            for epoch in 4..=6 {
                let scope = scope(epoch);
                let attached = phone.attach(phone_target.clone()).await.unwrap();
                assert_eq!(attached.scope.decode().unwrap(), scope);
                assert!(!phone.read(scope.into()).await.unwrap().control_granted);
                let control = phone.request_control(scope.into()).await;
                if epoch == 6 {
                    assert_eq!(control, Ok(true));
                    break;
                }
                if epoch == 4 {
                    assert_eq!(control, Err(PhoneCommandError::ViewRetired));
                } else {
                    assert_eq!(control, Ok(true));
                    tokio::time::advance(CONTROL_RENEW_INTERVAL).await;
                }
                assert!(phone.inventory(None).await.unwrap().rows.is_empty());
                assert!(matches!(
                    phone.read(scope.into()).await,
                    Err(PhoneCommandError::ViewRetired)
                ));
                tokio::time::advance(CONTROL_RENEW_INTERVAL).await;
                assert_eq!(phone.status(), ConnectionState::Connected);
            }
            phone.disconnect().await;
            host.await.unwrap();
        }

        #[derive(Debug, PartialEq, Eq)]
        enum WriteGate {
            Open,
            ReturnZero,
            AllowPrefix { fail_next: bool },
            Blocked,
            PolledPending,
            Fail,
        }

        struct GatedWriter {
            stream: DuplexStream,
            gate: Arc<Mutex<WriteGate>>,
        }

        impl AsyncRead for GatedWriter {
            fn poll_read(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                buf: &mut ReadBuf<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.stream).poll_read(cx, buf)
            }
        }

        impl AsyncWrite for GatedWriter {
            fn poll_write(
                self: Pin<&mut Self>,
                cx: &mut Context<'_>,
                bytes: &[u8],
            ) -> Poll<io::Result<usize>> {
                let writer = self.get_mut();
                let mut gate = writer.gate.lock().unwrap();
                match *gate {
                    WriteGate::Open => Pin::new(&mut writer.stream).poll_write(cx, bytes),
                    WriteGate::ReturnZero => Poll::Ready(Ok(0)),
                    WriteGate::AllowPrefix { fail_next } => {
                        let prefix = &bytes[..bytes.len().min(1)];
                        let result = Pin::new(&mut writer.stream).poll_write(cx, prefix);
                        if matches!(result, Poll::Ready(Ok(count)) if count > 0) {
                            *gate = if fail_next {
                                WriteGate::Fail
                            } else {
                                WriteGate::Blocked
                            };
                        }
                        result
                    }
                    WriteGate::Blocked | WriteGate::PolledPending => {
                        *gate = WriteGate::PolledPending;
                        Poll::Pending
                    }
                    WriteGate::Fail => Poll::Ready(Err(io::ErrorKind::BrokenPipe.into())),
                }
            }

            fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
                Pin::new(&mut self.stream).poll_flush(cx)
            }

            fn poll_shutdown(
                mut self: Pin<&mut Self>,
                cx: &mut Context<'_>,
            ) -> Poll<io::Result<()>> {
                Pin::new(&mut self.stream).poll_shutdown(cx)
            }
        }

        tokio::task_local! {
            static EXPIRE_AT_WRITE_POLL: Instant;
        }

        pub(super) fn advance_to_write_deadline(cx: &mut Context<'_>) {
            let _ = EXPIRE_AT_WRITE_POLL.try_with(|deadline| {
                assert!(check_frame_write_deadline().is_ok());
                let mut advance = std::pin::pin!(tokio::time::advance(*deadline - Instant::now()));
                let _ = advance.as_mut().poll(cx);
                assert_eq!(Instant::now(), *deadline);
            });
        }

        #[tokio::test(start_paused = true)]
        async fn phone_input_send_settles_by_transport_progress() {
            #[derive(Debug, PartialEq, Eq)]
            enum SendCase {
                Expired,
                Closed,
                Zero,
                Blocked,
                Partial,
                BlockedAtSocket,
                PartialAtSocket,
                PartialThenError,
            }

            let phone_identity = load_or_create_identity(&FixtureKeys, Slot::PhoneStatic).unwrap();
            let host_identity = load_or_create_identity(&FixtureKeys, Slot::HostStatic).unwrap();
            let grant = ControlGrant {
                target: ManagedTarget {
                    session_id: [1; 16],
                    runtime_id: [2; 16],
                },
                scope: ObserverScope {
                    view_id: [3; 16],
                    epoch: [4; 16],
                },
                id: [5; 16],
            };
            for (case, error, progress, receipt) in [
                (
                    SendCase::Expired,
                    WireError::Timeout,
                    WriteProgress::NotStarted,
                    PhoneInputReceipt::Rejected,
                ),
                (
                    SendCase::Closed,
                    WireError::Io,
                    WriteProgress::NotStarted,
                    PhoneInputReceipt::Rejected,
                ),
                (
                    SendCase::Zero,
                    WireError::Io,
                    WriteProgress::NotStarted,
                    PhoneInputReceipt::Rejected,
                ),
                (
                    SendCase::Blocked,
                    WireError::Timeout,
                    WriteProgress::NotStarted,
                    PhoneInputReceipt::Rejected,
                ),
                (
                    SendCase::Partial,
                    WireError::Timeout,
                    WriteProgress::Written,
                    PhoneInputReceipt::Unknown,
                ),
                (
                    SendCase::BlockedAtSocket,
                    WireError::Timeout,
                    WriteProgress::NotStarted,
                    PhoneInputReceipt::Rejected,
                ),
                (
                    SendCase::PartialAtSocket,
                    WireError::Timeout,
                    WriteProgress::Written,
                    PhoneInputReceipt::Unknown,
                ),
                (
                    SendCase::PartialThenError,
                    WireError::Io,
                    WriteProgress::Written,
                    PhoneInputReceipt::Unknown,
                ),
            ] {
                let (phone_stream, host_stream) = duplex(8192);
                let gate = Arc::new(Mutex::new(WriteGate::Open));
                let transport = PhoneTransport::new(
                    GatedWriter {
                        stream: phone_stream,
                        gate: Arc::clone(&gate),
                    },
                    Some(RendererLifetime::new()),
                );
                let writes = Arc::clone(&transport.writes);
                let (phone, host) = tokio::join!(
                    Channel::handshake(transport, Role::Phone, &phone_identity),
                    Channel::handshake(host_stream, Role::Host, &host_identity)
                );
                let mut phone = phone.unwrap();
                let mut host = Some(host.unwrap());
                if case == SendCase::Closed {
                    drop(host.take());
                }
                *gate.lock().unwrap() = match case {
                    SendCase::Expired | SendCase::Blocked | SendCase::BlockedAtSocket => {
                        WriteGate::Blocked
                    }
                    SendCase::Closed => WriteGate::Open,
                    SendCase::Zero => WriteGate::ReturnZero,
                    SendCase::Partial | SendCase::PartialAtSocket => {
                        WriteGate::AllowPrefix { fail_next: false }
                    }
                    SendCase::PartialThenError => WriteGate::AllowPrefix { fail_next: true },
                };
                let (reply, mut response) = oneshot::channel();
                let send_window = if case == SendCase::Expired {
                    Duration::ZERO
                } else {
                    CONTROL_RENEW_INTERVAL / 2
                };
                let deadline = Instant::now() + send_window;
                let mut control = PendingControl {
                    target: grant.target,
                    scope: grant.scope,
                    deadline,
                    operation: ControlOperation::Input(
                        grant,
                        0,
                        InFlightInput::new(ControlReply {
                            reply,
                            _slot: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
                        }),
                    ),
                };
                let message = ObserverMessage::TerminalInput {
                    grant,
                    sequence: 0,
                    action: TerminalAction::Scalar('x'),
                };
                let send = control.send(&mut phone, &writes, message.clone());
                let expire_at_socket =
                    matches!(case, SendCase::BlockedAtSocket | SendCase::PartialAtSocket);
                let at_deadline =
                    expire_at_socket || matches!(case, SendCase::Blocked | SendCase::Partial);
                let result = if at_deadline {
                    let mut send = std::pin::pin!(send);
                    let mut cx = Context::from_waker(std::task::Waker::noop());
                    assert!(send.as_mut().poll(&mut cx).is_pending(), "{case:?}");
                    assert_eq!(*gate.lock().unwrap(), WriteGate::PolledPending, "{case:?}");
                    assert_eq!(*writes.lock().unwrap(), progress, "{case:?}");

                    if !expire_at_socket {
                        tokio::time::advance(send_window).await;
                        assert_eq!(Instant::now(), deadline, "{case:?}");
                    }
                    *gate.lock().unwrap() = WriteGate::AllowPrefix { fail_next: true };
                    let mut poll_send = || send.as_mut().poll(&mut cx);
                    let result = if expire_at_socket {
                        EXPIRE_AT_WRITE_POLL.sync_scope(deadline, poll_send)
                    } else {
                        poll_send()
                    };
                    let Poll::Ready(result) = result else {
                        panic!("send remained pending at deadline for {case:?}");
                    };
                    result
                } else {
                    send.await
                };
                assert_eq!(result, Err(error), "{case:?}");
                let expected_gate = match case {
                    SendCase::Expired => WriteGate::Blocked,
                    SendCase::Closed => WriteGate::Open,
                    SendCase::Zero => WriteGate::ReturnZero,
                    SendCase::Blocked
                    | SendCase::Partial
                    | SendCase::BlockedAtSocket
                    | SendCase::PartialAtSocket => WriteGate::AllowPrefix { fail_next: true },
                    SendCase::PartialThenError => WriteGate::Fail,
                };
                if at_deadline {
                    assert_eq!(
                        phone.send_observer(message).await,
                        Err(WireError::Closed),
                        "{case:?}"
                    );
                }
                assert_eq!(*gate.lock().unwrap(), expected_gate, "{case:?}");
                assert_eq!(
                    response.try_recv(),
                    Err(oneshot::error::TryRecvError::Empty)
                );
                drop(host);
                drop(control);
                assert_eq!(response.await.unwrap(), Ok(receipt), "{case:?}");
                assert_eq!(*writes.lock().unwrap(), progress, "{case:?}");
            }
        }

        #[tokio::test(start_paused = true)]
        async fn phone_input_decoded_receipt_wins_at_and_after_deadline() {
            let phone_identity = load_or_create_identity(&FixtureKeys, Slot::PhoneStatic).unwrap();
            let host_identity = load_or_create_identity(&FixtureKeys, Slot::HostStatic).unwrap();
            let grant = ControlGrant {
                target: ManagedTarget {
                    session_id: [1; 16],
                    runtime_id: [2; 16],
                },
                scope: ObserverScope {
                    view_id: [3; 16],
                    epoch: [4; 16],
                },
                id: [5; 16],
            };
            let sent_sequence = 0;
            for (lag, sequence, disposition, result, expected) in [
                (
                    Duration::ZERO,
                    sent_sequence,
                    InputDisposition::Accepted,
                    Ok(()),
                    PhoneInputReceipt::Accepted,
                ),
                (
                    Duration::from_millis(1),
                    sent_sequence,
                    InputDisposition::Rejected,
                    Ok(()),
                    PhoneInputReceipt::Rejected,
                ),
                (
                    Duration::ZERO,
                    sent_sequence + 1,
                    InputDisposition::Accepted,
                    Err(WireError::Timeout),
                    PhoneInputReceipt::Unknown,
                ),
            ] {
                let (phone_stream, host_stream) = duplex(8192);
                let transport = PhoneTransport::new(phone_stream, None);
                let writes = Arc::clone(&transport.writes);
                let (phone, host) = tokio::join!(
                    Channel::handshake(transport, Role::Phone, &phone_identity),
                    Channel::handshake(host_stream, Role::Host, &host_identity)
                );
                let (mut phone, mut host) = (phone.unwrap(), host.unwrap());
                let (reply, response) = oneshot::channel();
                let deadline = Instant::now() + CONTROL_RENEW_INTERVAL;
                let mut control = PendingControl {
                    target: grant.target,
                    scope: grant.scope,
                    deadline,
                    operation: ControlOperation::Input(
                        grant,
                        sent_sequence,
                        InFlightInput::new(ControlReply {
                            reply,
                            _slot: Arc::new(Semaphore::new(1)).try_acquire_owned().unwrap(),
                        }),
                    ),
                };
                let input = ObserverMessage::TerminalInput {
                    grant,
                    sequence: sent_sequence,
                    action: TerminalAction::Scalar('x'),
                };
                control
                    .send(&mut phone, &writes, input.clone())
                    .await
                    .unwrap();
                assert_eq!(host.next_observer_message().await, Ok(input));
                host.send_observer(ObserverMessage::InputDisposition {
                    grant,
                    sequence,
                    disposition,
                })
                .await
                .unwrap();
                tokio::time::advance(CONTROL_RENEW_INTERVAL + lag).await;
                let decoded = phone.next_observer_message().await.unwrap();
                assert_eq!(Instant::now(), deadline + lag);
                assert_eq!(control.receive(decoded, None), result);
                assert_eq!(response.await.unwrap(), Ok(expected));
            }
        }

        #[tokio::test(start_paused = true)]
        async fn phone_input_disposition_survives_view_retirement() {
            let phone_identity = load_or_create_identity(&FixtureKeys, Slot::PhoneStatic).unwrap();
            let host_identity = load_or_create_identity(&FixtureKeys, Slot::HostStatic).unwrap();
            let (phone_stream, host_stream) = duplex(8192);
            let target = ManagedTarget {
                session_id: [1; 16],
                runtime_id: [2; 16],
            };
            let cases = [
                (
                    ObserverStatus::Overflow,
                    Some(InputDisposition::Accepted),
                    PhoneInputReceipt::Accepted,
                ),
                (
                    ObserverStatus::Detached,
                    Some(InputDisposition::Accepted),
                    PhoneInputReceipt::Accepted,
                ),
                (
                    ObserverStatus::Detached,
                    Some(InputDisposition::Rejected),
                    PhoneInputReceipt::Rejected,
                ),
                (ObserverStatus::Detached, None, PhoneInputReceipt::Unknown),
            ];
            let scope = |index: usize| ObserverScope {
                view_id: [3 + index as u8; 16],
                epoch: [6 + index as u8; 16],
            };
            let (input_received, mut wait_for_input) = mpsc::channel(1);
            let host = tokio::spawn(async move {
                let mut host = Channel::handshake(host_stream, Role::Host, &host_identity)
                    .await
                    .unwrap();
                for (index, (status, disposition, _)) in cases.into_iter().enumerate() {
                    let scope = scope(index);
                    let grant = ControlGrant {
                        target,
                        scope,
                        id: [9 + index as u8; 16],
                    };
                    assert_eq!(
                        host.next_observer_message().await,
                        Ok(ObserverMessage::AttachObserver { target })
                    );
                    host.send_observer(ObserverMessage::ViewAttached {
                        target,
                        scope,
                        cols: 80,
                        rows: 24,
                    })
                    .await
                    .unwrap();
                    assert_eq!(
                        host.next_observer_message().await,
                        Ok(ObserverMessage::RequestControl { target, scope })
                    );
                    host.send_observer(ObserverMessage::ControlGranted { grant })
                        .await
                        .unwrap();
                    assert_eq!(
                        host.next_observer_message().await,
                        Ok(ObserverMessage::TerminalInput {
                            grant,
                            sequence: 0,
                            action: TerminalAction::Scalar('x'),
                        })
                    );
                    input_received.try_send(()).unwrap();
                    if status == ObserverStatus::Detached {
                        assert_eq!(
                            host.next_observer_message().await,
                            Ok(ObserverMessage::DetachView { scope })
                        );
                    }
                    host.send_observer(ObserverMessage::Status {
                        scope: Some(scope),
                        status,
                    })
                    .await
                    .unwrap();
                    if let Some(disposition) = disposition {
                        host.send_observer(ObserverMessage::InputDisposition {
                            grant,
                            sequence: 0,
                            disposition,
                        })
                        .await
                        .unwrap();
                    }
                }
            });
            let (attached, mut observations) = mpsc::unbounded_channel();
            let phone =
                PhoneConnection::start(AttemptId::reserve(), None, move |task| async move {
                    let transport = PhoneTransport::new(phone_stream, None);
                    let writes = Arc::clone(&transport.writes);
                    let mut channel = Channel::handshake(transport, Role::Phone, &phone_identity)
                        .await
                        .unwrap();
                    task.updates.send_replace(ConnectionState::Connected);
                    let error =
                        run_observer(&mut channel, &writes, task.observer, |target, scope| {
                            attached.send((target, scope)).unwrap();
                        })
                        .await
                        .unwrap_err();
                    transport_state(error)
                });
            phone
                .subscribe()
                .wait_for(|state| *state == ConnectionState::Connected)
                .await
                .unwrap();
            for (index, (status, _, receipt)) in cases.into_iter().enumerate() {
                let scope = scope(index);
                phone
                    .attach(PhoneTarget {
                        session_id: encode_hex(target.session_id),
                        runtime_id: encode_hex(target.runtime_id),
                    })
                    .await
                    .unwrap();
                assert_eq!(observations.try_recv(), Ok((target, scope)));
                assert!(!phone.read(scope.into()).await.unwrap().control_granted);
                assert!(phone.request_control(scope.into()).await.unwrap());
                let input = phone.type_action(scope.into(), PhoneTypedAction::Scalar('x'));
                assert_eq!(wait_for_input.recv().await, Some(()));
                if status == ObserverStatus::Detached {
                    phone.detach(scope.into()).await.unwrap();
                }
                assert_eq!(input.await, Ok(receipt));
                if status == ObserverStatus::Overflow {
                    assert!(matches!(
                        phone.read(scope.into()).await,
                        Err(PhoneCommandError::ViewRetired)
                    ));
                    assert_eq!(
                        phone.detach(scope.into()).await,
                        Err(PhoneCommandError::ViewRetired)
                    );
                    assert_eq!(
                        phone.release_control(scope.into()).await,
                        Err(PhoneCommandError::ViewRetired)
                    );
                    assert_eq!(
                        phone
                            .type_action(scope.into(), PhoneTypedAction::Scalar('x'))
                            .await,
                        Ok(PhoneInputReceipt::Rejected)
                    );
                    assert_eq!(phone.status(), ConnectionState::Connected);
                }
            }
            host.await.unwrap();
            assert_eq!(
                *phone
                    .subscribe()
                    .wait_for(|state| !state.is_active())
                    .await
                    .unwrap(),
                ConnectionState::Reconnect
            );
        }

        #[tokio::test(start_paused = true)]
        async fn phone_requires_trial_connection_id_in_final_host_hello() {
            for premature in [false, true] {
                let host_identity =
                    load_or_create_identity(&FixtureKeys, Slot::HostStatic).unwrap();
                let phone_identity =
                    load_or_create_identity(&FixtureKeys, Slot::PhoneStatic).unwrap();
                let (phone_stream, host_stream) = duplex(256);
                let host = tokio::spawn(async move {
                    let mut host = Channel::handshake(host_stream, Role::Host, &host_identity)
                        .await
                        .unwrap();
                    expect(&mut host, Message::PhoneHello(PinStatus::PinnedMatch))
                        .await
                        .unwrap();
                    if premature {
                        host.send_authorized_hello(fixture_trial_connection_id())
                            .await
                            .unwrap();
                    } else {
                        host.send(Message::HostHello).await.unwrap();
                        host.send(Message::HostHello).await.unwrap();
                    }
                    assert_eq!(host.next_observer_message().await, Err(WireError::Closed));
                });
                let phone = PhoneConnection::start(AttemptId::reserve(), None, move |task| {
                    drive(
                        phone_stream,
                        phone_identity,
                        task,
                        true,
                        |_, _| async { Ok(PinStatus::PinnedMatch) },
                        |_, _| async { unreachable!() },
                    )
                });
                host.await.unwrap();
                assert_eq!(phone.status(), ConnectionState::ProtocolRejected);
            }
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
            let phone = PhoneConnection::start(AttemptId::reserve(), None, move |task| {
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
            let phone = PhoneConnection::start(AttemptId::reserve(), None, move |task| {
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
