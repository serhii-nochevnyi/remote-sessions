//! Trusted client boundary. Runtime operations are not exposed to the WebView yet.
pub use remote_sessions_protocol::{Status, scaffold_status};

#[cfg(any(target_os = "ios", feature = "wifi-test-fixtures", test))]
pub mod wifi {
    use remote_sessions_protocol::{
        wifi_keystore::{KeyStoreError, StaticIdentity},
        wifi_wire::{Channel, Message, PinStatus, Role, WireError},
    };
    use serde::Serialize;
    use tokio::{
        io::{AsyncRead, AsyncWrite},
        sync::watch,
        task::JoinHandle,
        time::timeout_at,
    };

    #[derive(Clone, Debug, Eq, PartialEq, Serialize)]
    #[serde(tag = "state", rename_all = "snake_case")]
    pub enum ConnectionState {
        Connecting,
        PairingPending { fingerprint: String },
        KeyStoreUnavailable,
        HostPinChanged,
        Unreachable,
        ProtocolRejected,
        Reconnect,
        Disconnected,
    }

    pub struct PhoneConnection {
        state: watch::Receiver<ConnectionState>,
        updates: watch::Sender<ConnectionState>,
        task: Option<JoinHandle<()>>,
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
                    ConnectionState::Connecting | ConnectionState::PairingPending { .. }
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
        pub fn connect(endpoint: &str) -> Result<Self, EndpointError> {
            use remote_sessions_protocol::{
                wifi_keystore::{AppleKeyStore, Slot, host_pin_status, load_or_create_identity},
                wifi_wire::CONNECT_TIMEOUT,
            };
            use std::net::SocketAddrV4;
            use tokio::{net::TcpStream, task::spawn_blocking, time::timeout};

            let endpoint = endpoint
                .parse::<SocketAddrV4>()
                .map_err(|_| EndpointError)?;
            if !endpoint.ip().is_private() || endpoint.port() == 0 {
                return Err(EndpointError);
            }

            Ok(Self::start(move |updates| async move {
                let identity = match spawn_blocking(|| {
                    load_or_create_identity(&AppleKeyStore::new(), Slot::PhoneStatic)
                })
                .await
                {
                    Ok(Ok(identity)) => identity,
                    _ => return ConnectionState::KeyStoreUnavailable,
                };
                let stream = match timeout(CONNECT_TIMEOUT, TcpStream::connect(endpoint)).await {
                    Ok(Ok(stream)) => stream,
                    _ => return ConnectionState::Unreachable,
                };
                drive(stream, identity, updates, |host| async move {
                    spawn_blocking(move || host_pin_status(&AppleKeyStore::new(), &host))
                        .await
                        .map_err(|_| KeyStoreError::Unavailable)?
                })
                .await
            }))
        }

        fn start<F: Future<Output = ConnectionState> + Send + 'static>(
            run: impl FnOnce(watch::Sender<ConnectionState>) -> F,
        ) -> Self {
            let (updates, state) = watch::channel(ConnectionState::Connecting);
            let task_status = ConnectionTaskStatus(updates.clone());
            let operation = run(updates.clone());
            let task = tokio::spawn(async move {
                let result = operation.await;
                task_status.finish(result);
            });
            Self {
                state,
                updates,
                task: Some(task),
            }
        }

        pub fn status(&self) -> ConnectionState {
            self.state.borrow().clone()
        }

        pub fn subscribe(&self) -> watch::Receiver<ConnectionState> {
            self.state.clone()
        }

        pub async fn disconnect(&mut self) {
            if let Some(task) = self.task.take() {
                task.abort();
                let _ = task.await;
            }
            self.updates.send_replace(ConnectionState::Disconnected);
        }

        #[cfg(any(feature = "wifi-test-fixtures", test))]
        #[doc(hidden)]
        pub fn over_test_stream<S, K>(stream: S, store: K) -> Self
        where
            S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
            K: remote_sessions_protocol::wifi_keystore::KeyStore + Send + 'static,
        {
            use remote_sessions_protocol::wifi_keystore::{
                Slot, host_pin_status, load_or_create_identity,
            };
            Self::start(move |updates| async move {
                let identity = match load_or_create_identity(&store, Slot::PhoneStatic) {
                    Ok(identity) => identity,
                    Err(_) => return ConnectionState::KeyStoreUnavailable,
                };
                drive(stream, identity, updates, |host| async move {
                    host_pin_status(&store, &host)
                })
                .await
            })
        }
    }

    impl Drop for PhoneConnection {
        fn drop(&mut self) {
            if let Some(task) = &self.task {
                task.abort();
            }
        }
    }

    #[cfg(target_os = "ios")]
    #[derive(Clone, Copy, Debug, Eq, PartialEq)]
    pub struct EndpointError;

    async fn drive<S, F>(
        stream: S,
        identity: StaticIdentity,
        updates: watch::Sender<ConnectionState>,
        pin_status: impl FnOnce([u8; 32]) -> F,
    ) -> ConnectionState
    where
        S: AsyncRead + AsyncWrite + Unpin,
        F: Future<Output = Result<PinStatus, KeyStoreError>>,
    {
        let mut channel = match Channel::handshake(stream, Role::Phone, &identity).await {
            Ok(channel) => channel,
            Err(error) => return transport_state(error),
        };
        drop(identity);

        let pin = match timeout_at(
            channel.pairing_deadline(),
            pin_status(*channel.peer_static()),
        )
        .await
        {
            Ok(Ok(pin)) => pin,
            Ok(Err(KeyStoreError::PinMismatch)) => return ConnectionState::HostPinChanged,
            Ok(Err(_)) => return ConnectionState::KeyStoreUnavailable,
            Err(_) => return ConnectionState::Reconnect,
        };

        let pairing = async {
            channel.send(Message::PhoneHello(pin)).await?;
            if channel.next_pairing_message().await? != Message::HostHello
                || channel.next_pairing_message().await? != Message::PairingPending
            {
                return Err(WireError::Message);
            }
            updates.send_replace(ConnectionState::PairingPending {
                fingerprint: channel.fingerprint(),
            });
            channel.next_pairing_message().await
        };
        match pairing.await {
            Ok(_) => ConnectionState::ProtocolRejected,
            Err(error) => transport_state(error),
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
                host.next_pairing_message().await
            });
            let phone = PhoneConnection::over_test_stream(phone_stream, FixtureKeys);
            let mut observed = phone.subscribe();
            timeout(
                Duration::from_secs(1),
                observed.wait_for(|state| matches!(state, ConnectionState::PairingPending { .. })),
            )
            .await
            .unwrap()
            .unwrap();

            drop(phone);

            let closed = timeout(Duration::from_secs(1), host)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(closed, Err(WireError::Closed));
            assert_eq!(*observed.borrow(), ConnectionState::Disconnected);
        }

        #[tokio::test(start_paused = true)]
        async fn phone_pin_lookup_obeys_channel_idle_deadline() {
            let phone = load_or_create_identity(&FixtureKeys, Slot::PhoneStatic).unwrap();
            let host = load_or_create_identity(&FixtureKeys, Slot::HostStatic).unwrap();
            let (phone_stream, host_stream) = duplex(256);
            let (updates, _) = watch::channel(ConnectionState::Connecting);
            let phone = tokio::spawn(drive(phone_stream, phone, updates, |_| pending()));
            let _host = Channel::handshake(host_stream, Role::Host, &host)
                .await
                .unwrap();
            let established = Instant::now();

            let state = timeout(Duration::from_secs(31), phone)
                .await
                .unwrap()
                .unwrap();
            assert_eq!(state, ConnectionState::Reconnect);
            assert!(established.elapsed() >= Duration::from_secs(30));
        }
    }
}
