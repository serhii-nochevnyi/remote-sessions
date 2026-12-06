//! Trusted client boundary. Runtime operations are not exposed to the WebView yet.
pub use remote_sessions_protocol::{Status, scaffold_status};

#[cfg(any(target_os = "ios", feature = "wifi-test-fixtures", test))]
pub mod wifi {
    use remote_sessions_protocol::{
        wifi_keystore::{KeyStoreError, StaticIdentity},
        wifi_wire::{Channel, Message, PinStatus, Role, WireError},
    };
    use serde::{Deserialize, Serialize};
    use std::{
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
        state: watch::Receiver<ConnectionState>,
        updates: watch::Sender<ConnectionState>,
        confirm: mpsc::Sender<Confirmation>,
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
            Self::connect_ios(endpoint, false)
        }

        #[cfg(target_os = "ios")]
        pub fn repair(endpoint: PrivateEndpoint) -> Self {
            Self::connect_ios(endpoint, true)
        }

        #[cfg(target_os = "ios")]
        fn connect_ios(endpoint: PrivateEndpoint, reset_pin: bool) -> Self {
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
            let task_status = ConnectionTaskStatus(updates.clone());
            let operation = run(PhoneTask {
                attempt_id: AttemptId(NEXT_ATTEMPT.fetch_add(1, Ordering::Relaxed).to_string()),
                updates: updates.clone(),
                confirm: requests,
            });
            let task = tokio::spawn(async move {
                let result = operation.await;
                task_status.finish(result);
            });
            Self {
                state,
                updates,
                confirm,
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

        let updates = task.updates.clone();
        let pairing = async {
            channel.send(Message::PhoneHello(pin)).await?;
            expect(&mut channel, Message::HostHello).await?;
            match channel.next_pairing_message().await? {
                Message::PairingPending => {
                    compare_fingerprint(&mut channel, task, pin).await?;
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
            channel.next_pairing_message().await?;
            Err(WireError::Message)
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

    async fn compare_fingerprint<S: AsyncRead + AsyncWrite + Unpin>(
        channel: &mut Channel<S>,
        task: PhoneTask,
        pin: PinStatus,
    ) -> Result<(), WireError> {
        let PhoneTask {
            attempt_id,
            updates,
            mut confirm,
        } = task;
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
