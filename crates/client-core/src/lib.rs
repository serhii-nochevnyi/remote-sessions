//! Trusted client boundary. Runtime operations are not exposed to the WebView yet.
pub use remote_sessions_protocol::{Status, scaffold_status};

#[cfg(any(target_os = "ios", feature = "wifi-test-fixtures"))]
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

    /// Keep one owner for the active foreground connection. Dropping it closes the stream.
    pub struct PhoneConnection {
        state: watch::Receiver<ConnectionState>,
        updates: watch::Sender<ConnectionState>,
        task: Option<JoinHandle<()>>,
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
            let final_update = updates.clone();
            let operation = run(updates.clone());
            let task = tokio::spawn(async move {
                final_update.send_replace(operation.await);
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

        #[cfg(feature = "wifi-test-fixtures")]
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

        // Both fresh and previously pinned phones are pending until the Mac has its own peer gate.
        let deadline = channel.approval_deadline();
        let pairing = async {
            let pin = match pin_status(*channel.peer_static()).await {
                Ok(pin) => pin,
                Err(KeyStoreError::PinMismatch) => return Ok(ConnectionState::HostPinChanged),
                Err(_) => return Ok(ConnectionState::KeyStoreUnavailable),
            };
            channel.send(Message::PhoneHello(pin)).await?;
            if channel.next_pairing_message().await? != Message::HostHello
                || channel.next_pairing_message().await? != Message::PairingPending
            {
                return Err(WireError::Message);
            }
            updates.send_replace(ConnectionState::PairingPending {
                fingerprint: channel.fingerprint(),
            });
            channel.next_pairing_message().await?;
            Err(WireError::Message)
        };
        match timeout_at(deadline, pairing).await {
            Ok(Ok(state)) => state,
            Ok(Err(error)) => transport_state(error),
            Err(_) => ConnectionState::Reconnect,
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
}
