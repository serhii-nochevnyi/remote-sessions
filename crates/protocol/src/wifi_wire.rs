use crate::wifi_keystore::StaticIdentity;
use snow::{Builder, HandshakeState, TransportState};
use std::{
    future::poll_fn,
    io,
    pin::Pin,
    task::{Context, Poll},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite},
    time::{Instant, sleep_until, timeout_at},
};

const SUITE: &str = "Noise_XX_25519_ChaChaPoly_BLAKE2s";
const VERSION: u8 = 1;
const PROLOGUE: &[u8] = &[b'W', b'4', VERSION];
const MAX_HANDSHAKE: usize = 256;
const TAG_BYTES: usize = 16;
const MAX_PLAINTEXT: usize = 16_384;
const MAX_CIPHERTEXT: usize = MAX_PLAINTEXT + TAG_BYTES;

pub const MAX_INVENTORY_ROWS: usize = 32;
pub const MAX_INPUT_BYTES: usize = 4_096;
pub const MAX_OUTPUT_BYTES: usize = 8_192;
pub const MAX_VIEW_OUTPUT_CHUNKS: usize = 16;
pub const CONTROL_RENEW_INTERVAL: Duration = Duration::from_secs(5);

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
pub const CONNECTION_LIFETIME: Duration = Duration::from_secs(30 * 60);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

tokio::task_local! {
    static FRAME_WRITE_DEADLINE: Instant;
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum WireError {
    Closed,
    Io,
    Timeout,
    Length,
    Noise,
    Message,
}

impl From<io::Error> for WireError {
    fn from(_: io::Error) -> Self {
        Self::Io
    }
}

#[derive(Debug)]
pub struct CancelFrameBeforeWrite;

impl std::fmt::Display for CancelFrameBeforeWrite {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("frame cancelled before transmission")
    }
}

impl std::error::Error for CancelFrameBeforeWrite {}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum FrameWriteOutcome {
    Sent,
    Cancelled,
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub enum Role {
    Phone,
    Host,
}

impl Role {
    fn peer(self) -> Self {
        match self {
            Self::Phone => Self::Host,
            Self::Host => Self::Phone,
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum PinStatus {
    PinnedMatch = 1,
    NeedsHostPin = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Message {
    PhoneHello(PinStatus),
    HostHello,
    PairingPending,
    PhoneConfirmed,
    PinStored,
    Ping,
    Pong,
}

pub type ObserverId = [u8; 16];
pub type InventoryCursor = [u8; 32];

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct TrialConnectionId([u8; 16]);

impl TrialConnectionId {
    pub fn from_bytes(bytes: [u8; 16]) -> Result<Self, WireError> {
        if bytes[6] >> 4 != 4 || bytes[8] >> 6 != 2 {
            return Err(WireError::Message);
        }
        Ok(Self(bytes))
    }

    pub fn bytes(self) -> [u8; 16] {
        self.0
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagedTarget {
    pub session_id: ObserverId,
    pub runtime_id: ObserverId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ObserverScope {
    pub view_id: ObserverId,
    pub epoch: ObserverId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ControlGrant {
    pub target: ManagedTarget,
    pub scope: ObserverScope,
    pub id: ObserverId,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum OrdinaryKey {
    Backspace = 1,
    ArrowLeft,
    ArrowRight,
    ArrowUp,
    ArrowDown,
    Tab,
    Escape,
    Enter,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum TerminalAction {
    Scalar(char),
    Key(OrdinaryKey),
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum InputDisposition {
    Accepted = 1,
    Rejected,
    Unknown,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ManagedProvider {
    ClaudeCode = 1,
    Codex = 2,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ManagedState {
    Running = 1,
    Exited = 2,
    Unavailable = 3,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ManagedSession {
    pub session_id: ObserverId,
    pub runtime_id: Option<ObserverId>,
    pub provider: ManagedProvider,
    pub state: ManagedState,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
#[repr(u8)]
pub enum ObserverStatus {
    Denied = 1,
    InvalidCursor = 2,
    Unavailable = 3,
    Busy = 4,
    StaleView = 5,
    Detached = 6,
    Overflow = 7,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum ObserverMessage {
    ListManagedSessions {
        cursor: Option<InventoryCursor>,
    },
    SessionInventory {
        rows: Vec<ManagedSession>,
        next_cursor: Option<InventoryCursor>,
    },
    AttachObserver {
        target: ManagedTarget,
    },
    ViewAttached {
        target: ManagedTarget,
        scope: ObserverScope,
        cols: u16,
        rows: u16,
    },
    TerminalOutput {
        scope: ObserverScope,
        sequence: u64,
        bytes: Vec<u8>,
    },
    ViewGeometry {
        scope: ObserverScope,
        sequence: u64,
        cols: u16,
        rows: u16,
    },
    DetachView {
        scope: ObserverScope,
    },
    Status {
        scope: Option<ObserverScope>,
        status: ObserverStatus,
    },
    RequestControl {
        target: ManagedTarget,
        scope: ObserverScope,
    },
    RenewControl {
        grant: ControlGrant,
    },
    ReleaseControl {
        grant: ControlGrant,
    },
    TerminalInput {
        grant: ControlGrant,
        sequence: u64,
        action: TerminalAction,
    },
    ControlGranted {
        grant: ControlGrant,
    },
    ControlDenied {
        target: ManagedTarget,
        scope: ObserverScope,
    },
    InputDisposition {
        grant: ControlGrant,
        sequence: u64,
        disposition: InputDisposition,
    },
    RuntimeReviewHold,
}

pub enum ObserverEvent<T> {
    Message(ObserverMessage),
    Ready(T),
}

pub fn observer_grid_supported(cols: u16, rows: u16) -> bool {
    (2..=500).contains(&cols) && (2..=200).contains(&rows)
}

impl ManagedTarget {
    fn encode(self, bytes: &mut Vec<u8>) {
        bytes.extend(self.session_id);
        bytes.extend(self.runtime_id);
    }

    fn decode(bytes: &mut &[u8]) -> Result<Self, WireError> {
        Ok(Self {
            session_id: take_id(bytes)?,
            runtime_id: take_id(bytes)?,
        })
    }
}

impl ObserverScope {
    fn encode(self, bytes: &mut Vec<u8>) {
        bytes.extend(self.view_id);
        bytes.extend(self.epoch);
    }

    fn decode(bytes: &mut &[u8]) -> Result<Self, WireError> {
        Ok(Self {
            view_id: take_id(bytes)?,
            epoch: take_id(bytes)?,
        })
    }
}

impl ControlGrant {
    fn encode(self, bytes: &mut Vec<u8>) {
        self.target.encode(bytes);
        self.scope.encode(bytes);
        bytes.extend(self.id);
    }

    fn decode(bytes: &mut &[u8]) -> Result<Self, WireError> {
        Ok(Self {
            target: ManagedTarget::decode(bytes)?,
            scope: ObserverScope::decode(bytes)?,
            id: take_id(bytes)?,
        })
    }
}

impl TerminalAction {
    fn encode(self, bytes: &mut Vec<u8>) -> Result<(), WireError> {
        match self {
            Self::Scalar(scalar) if !scalar.is_control() => {
                bytes.push(1);
                bytes.extend(u32::from(scalar).to_be_bytes());
            }
            Self::Key(key) => bytes.extend([2, key as u8]),
            _ => return Err(WireError::Message),
        }
        Ok(())
    }

    fn decode(bytes: &mut &[u8]) -> Result<Self, WireError> {
        match take::<1>(bytes)?[0] {
            1 => char::from_u32(u32::from_be_bytes(take(bytes)?))
                .filter(|scalar| !scalar.is_control())
                .map(Self::Scalar)
                .ok_or(WireError::Message),
            2 => Ok(Self::Key(match take::<1>(bytes)?[0] {
                1 => OrdinaryKey::Backspace,
                2 => OrdinaryKey::ArrowLeft,
                3 => OrdinaryKey::ArrowRight,
                4 => OrdinaryKey::ArrowUp,
                5 => OrdinaryKey::ArrowDown,
                6 => OrdinaryKey::Tab,
                7 => OrdinaryKey::Escape,
                8 => OrdinaryKey::Enter,
                _ => return Err(WireError::Message),
            })),
            _ => Err(WireError::Message),
        }
    }
}

impl ObserverMessage {
    fn encode(self, role: Role) -> Result<Vec<u8>, WireError> {
        let mut bytes = vec![VERSION];
        match (role, self) {
            (Role::Phone, Self::ListManagedSessions { cursor }) => {
                bytes.push(8);
                put_optional(&mut bytes, cursor, |bytes, cursor| bytes.extend(cursor));
            }
            (Role::Host, Self::SessionInventory { rows, next_cursor }) => {
                check_length(rows.len(), 0, MAX_INVENTORY_ROWS)?;
                bytes.extend([9, rows.len() as u8]);
                for row in rows {
                    bytes.extend(row.session_id);
                    put_optional(&mut bytes, row.runtime_id, |bytes, id| bytes.extend(id));
                    bytes.extend([row.provider as u8, row.state as u8]);
                }
                put_optional(&mut bytes, next_cursor, |bytes, cursor| {
                    bytes.extend(cursor)
                });
            }
            (Role::Phone, Self::AttachObserver { target }) => {
                bytes.push(10);
                target.encode(&mut bytes);
            }
            (
                Role::Host,
                Self::ViewAttached {
                    target,
                    scope,
                    cols,
                    rows,
                },
            ) => {
                if !observer_grid_supported(cols, rows) {
                    return Err(WireError::Message);
                }
                bytes.push(11);
                target.encode(&mut bytes);
                scope.encode(&mut bytes);
                bytes.extend(cols.to_be_bytes());
                bytes.extend(rows.to_be_bytes());
            }
            (
                Role::Host,
                Self::TerminalOutput {
                    scope,
                    sequence,
                    bytes: output,
                },
            ) => {
                check_length(output.len(), 1, MAX_OUTPUT_BYTES)?;
                if sequence == 0 {
                    return Err(WireError::Message);
                }
                bytes.push(12);
                scope.encode(&mut bytes);
                bytes.extend(sequence.to_be_bytes());
                bytes.extend(output);
            }
            (Role::Phone, Self::DetachView { scope }) => {
                bytes.push(13);
                scope.encode(&mut bytes);
            }
            (Role::Host, Self::Status { scope, status }) => {
                bytes.extend([14, status as u8]);
                put_optional(&mut bytes, scope, |bytes, scope| scope.encode(bytes));
            }
            (Role::Phone, Self::RequestControl { target, scope }) => {
                bytes.push(15);
                target.encode(&mut bytes);
                scope.encode(&mut bytes);
            }
            (Role::Phone, Self::RenewControl { grant }) => {
                bytes.push(16);
                grant.encode(&mut bytes);
            }
            (Role::Phone, Self::ReleaseControl { grant }) => {
                bytes.push(17);
                grant.encode(&mut bytes);
            }
            (
                Role::Phone,
                Self::TerminalInput {
                    grant,
                    sequence,
                    action,
                },
            ) => {
                bytes.push(18);
                grant.encode(&mut bytes);
                bytes.extend(sequence.to_be_bytes());
                action.encode(&mut bytes)?;
            }
            (Role::Host, Self::ControlGranted { grant }) => {
                bytes.push(19);
                grant.encode(&mut bytes);
            }
            (Role::Host, Self::ControlDenied { target, scope }) => {
                bytes.push(20);
                target.encode(&mut bytes);
                scope.encode(&mut bytes);
            }
            (
                Role::Host,
                Self::InputDisposition {
                    grant,
                    sequence,
                    disposition,
                },
            ) => {
                bytes.push(21);
                grant.encode(&mut bytes);
                bytes.extend(sequence.to_be_bytes());
                bytes.push(disposition as u8);
            }
            (Role::Host, Self::RuntimeReviewHold) => bytes.push(22),
            (
                Role::Host,
                Self::ViewGeometry {
                    scope,
                    sequence,
                    cols,
                    rows,
                },
            ) => {
                if sequence == 0 || !observer_grid_supported(cols, rows) {
                    return Err(WireError::Message);
                }
                bytes.push(23);
                scope.encode(&mut bytes);
                bytes.extend(sequence.to_be_bytes());
                bytes.extend(cols.to_be_bytes());
                bytes.extend(rows.to_be_bytes());
            }
            _ => return Err(WireError::Message),
        }
        Ok(bytes)
    }

    fn decode(role: Role, mut bytes: &[u8]) -> Result<Self, WireError> {
        let header = take::<2>(&mut bytes)?;
        let message = match (role, header) {
            (Role::Phone, [VERSION, 8]) => Self::ListManagedSessions {
                cursor: take_optional(&mut bytes, take::<32>)?,
            },
            (Role::Host, [VERSION, 9]) => {
                let count = usize::from(take::<1>(&mut bytes)?[0]);
                check_length(count, 0, MAX_INVENTORY_ROWS)?;
                let mut rows = Vec::with_capacity(count);
                for _ in 0..count {
                    let session_id = take_id(&mut bytes)?;
                    let runtime_id = take_optional(&mut bytes, take_id)?;
                    let [provider, state] = take::<2>(&mut bytes)?;
                    let provider = match provider {
                        1 => ManagedProvider::ClaudeCode,
                        2 => ManagedProvider::Codex,
                        _ => return Err(WireError::Message),
                    };
                    let state = match state {
                        1 => ManagedState::Running,
                        2 => ManagedState::Exited,
                        3 => ManagedState::Unavailable,
                        _ => return Err(WireError::Message),
                    };
                    rows.push(ManagedSession {
                        session_id,
                        runtime_id,
                        provider,
                        state,
                    });
                }
                Self::SessionInventory {
                    rows,
                    next_cursor: take_optional(&mut bytes, take::<32>)?,
                }
            }
            (Role::Phone, [VERSION, 10]) => Self::AttachObserver {
                target: ManagedTarget::decode(&mut bytes)?,
            },
            (Role::Host, [VERSION, 11]) => {
                let target = ManagedTarget::decode(&mut bytes)?;
                let scope = ObserverScope::decode(&mut bytes)?;
                let cols = u16::from_be_bytes(take(&mut bytes)?);
                let rows = u16::from_be_bytes(take(&mut bytes)?);
                if !observer_grid_supported(cols, rows) {
                    return Err(WireError::Message);
                }
                Self::ViewAttached {
                    target,
                    scope,
                    cols,
                    rows,
                }
            }
            (Role::Host, [VERSION, 12]) => {
                let scope = ObserverScope::decode(&mut bytes)?;
                let sequence = u64::from_be_bytes(take(&mut bytes)?);
                if sequence == 0 {
                    return Err(WireError::Message);
                }
                check_length(bytes.len(), 1, MAX_OUTPUT_BYTES)?;
                return Ok(Self::TerminalOutput {
                    scope,
                    sequence,
                    bytes: bytes.to_vec(),
                });
            }
            (Role::Phone, [VERSION, 13]) => Self::DetachView {
                scope: ObserverScope::decode(&mut bytes)?,
            },
            (Role::Host, [VERSION, 14]) => {
                let status = match take::<1>(&mut bytes)?[0] {
                    1 => ObserverStatus::Denied,
                    2 => ObserverStatus::InvalidCursor,
                    3 => ObserverStatus::Unavailable,
                    4 => ObserverStatus::Busy,
                    5 => ObserverStatus::StaleView,
                    6 => ObserverStatus::Detached,
                    7 => ObserverStatus::Overflow,
                    _ => return Err(WireError::Message),
                };
                Self::Status {
                    scope: take_optional(&mut bytes, ObserverScope::decode)?,
                    status,
                }
            }
            (Role::Phone, [VERSION, 15]) => Self::RequestControl {
                target: ManagedTarget::decode(&mut bytes)?,
                scope: ObserverScope::decode(&mut bytes)?,
            },
            (Role::Phone, [VERSION, 16]) => Self::RenewControl {
                grant: ControlGrant::decode(&mut bytes)?,
            },
            (Role::Phone, [VERSION, 17]) => Self::ReleaseControl {
                grant: ControlGrant::decode(&mut bytes)?,
            },
            (Role::Phone, [VERSION, 18]) => Self::TerminalInput {
                grant: ControlGrant::decode(&mut bytes)?,
                sequence: u64::from_be_bytes(take(&mut bytes)?),
                action: TerminalAction::decode(&mut bytes)?,
            },
            (Role::Host, [VERSION, 19]) => Self::ControlGranted {
                grant: ControlGrant::decode(&mut bytes)?,
            },
            (Role::Host, [VERSION, 20]) => Self::ControlDenied {
                target: ManagedTarget::decode(&mut bytes)?,
                scope: ObserverScope::decode(&mut bytes)?,
            },
            (Role::Host, [VERSION, 21]) => Self::InputDisposition {
                grant: ControlGrant::decode(&mut bytes)?,
                sequence: u64::from_be_bytes(take(&mut bytes)?),
                disposition: match take::<1>(&mut bytes)?[0] {
                    1 => InputDisposition::Accepted,
                    2 => InputDisposition::Rejected,
                    3 => InputDisposition::Unknown,
                    _ => return Err(WireError::Message),
                },
            },
            (Role::Host, [VERSION, 22]) => Self::RuntimeReviewHold,
            (Role::Host, [VERSION, 23]) => {
                let scope = ObserverScope::decode(&mut bytes)?;
                let sequence = u64::from_be_bytes(take(&mut bytes)?);
                let cols = u16::from_be_bytes(take(&mut bytes)?);
                let rows = u16::from_be_bytes(take(&mut bytes)?);
                if sequence == 0 || !observer_grid_supported(cols, rows) {
                    return Err(WireError::Message);
                }
                Self::ViewGeometry {
                    scope,
                    sequence,
                    cols,
                    rows,
                }
            }
            _ => return Err(WireError::Message),
        };
        if !bytes.is_empty() {
            return Err(WireError::Message);
        }
        Ok(message)
    }
}

fn put_optional<T>(bytes: &mut Vec<u8>, value: Option<T>, put: impl FnOnce(&mut Vec<u8>, T)) {
    bytes.push(u8::from(value.is_some()));
    if let Some(value) = value {
        put(bytes, value);
    }
}

fn take_optional<T>(
    bytes: &mut &[u8],
    parse: impl FnOnce(&mut &[u8]) -> Result<T, WireError>,
) -> Result<Option<T>, WireError> {
    match take::<1>(bytes)?[0] {
        0 => Ok(None),
        1 => parse(bytes).map(Some),
        _ => Err(WireError::Message),
    }
}

fn take<const N: usize>(bytes: &mut &[u8]) -> Result<[u8; N], WireError> {
    let (field, rest) = bytes.split_first_chunk().ok_or(WireError::Message)?;
    *bytes = rest;
    Ok(*field)
}

fn take_id(bytes: &mut &[u8]) -> Result<ObserverId, WireError> {
    let id = take(bytes)?;
    if id == [0; 16] {
        return Err(WireError::Message);
    }
    Ok(id)
}

const PAIRING_ID_BYTES: usize = 16;

struct Codec {
    role: Role,
    noise: TransportState,
    transcript: [u8; 32],
    peer_static: [u8; 32],
    trial_connection_id: Option<TrialConnectionId>,
}

impl Codec {
    fn finish(role: Role, handshake: HandshakeState) -> Result<Self, WireError> {
        if !handshake.is_handshake_finished() {
            return Err(WireError::Noise);
        }
        let transcript = handshake
            .get_handshake_hash()
            .try_into()
            .map_err(|_| WireError::Noise)?;
        let peer_static = handshake
            .get_remote_static()
            .and_then(|key| key.try_into().ok())
            .ok_or(WireError::Noise)?;
        let noise = handshake
            .into_transport_mode()
            .map_err(|_| WireError::Noise)?;
        Ok(Self {
            role,
            noise,
            transcript,
            peer_static,
            trial_connection_id: None,
        })
    }

    fn pairing_id(&self) -> &[u8] {
        &self.transcript[8..8 + PAIRING_ID_BYTES]
    }

    fn seal(&mut self, message: Message) -> Result<Vec<u8>, WireError> {
        let mut plain = Vec::with_capacity(2 + PAIRING_ID_BYTES);
        plain.push(VERSION);
        match (self.role, message) {
            (Role::Phone, Message::PhoneHello(pin)) => {
                plain.extend_from_slice(&[1, pin as u8]);
                plain.extend_from_slice(&0u16.to_be_bytes());
            }
            (Role::Host, Message::HostHello) => {
                plain.push(2);
                plain.extend_from_slice(&0u16.to_be_bytes());
            }
            (Role::Host, Message::PairingPending) => plain.push(3),
            (Role::Phone, Message::PhoneConfirmed) => plain.push(4),
            (Role::Phone, Message::PinStored) => plain.push(5),
            (_, Message::Ping) => plain.push(6),
            (_, Message::Pong) => plain.push(7),
            _ => return Err(WireError::Message),
        }
        if matches!(
            message,
            Message::PairingPending | Message::PhoneConfirmed | Message::PinStored
        ) {
            plain.extend_from_slice(self.pairing_id());
        }

        self.encrypt(&plain)
    }

    fn encrypt(&mut self, plain: &[u8]) -> Result<Vec<u8>, WireError> {
        check_length(plain.len(), 2, MAX_PLAINTEXT)?;
        let mut cipher = vec![0; plain.len() + TAG_BYTES];
        let count = self
            .noise
            .write_message(plain, &mut cipher)
            .map_err(|_| WireError::Noise)?;
        cipher.truncate(count);
        Ok(cipher)
    }

    fn open(&mut self, cipher: &[u8]) -> Result<Message, WireError> {
        let plain = self.decrypt(cipher)?;
        self.decode_pairing(&plain)
    }

    fn decrypt(&mut self, cipher: &[u8]) -> Result<Vec<u8>, WireError> {
        check_length(cipher.len(), TAG_BYTES, MAX_CIPHERTEXT)?;
        let mut plain = vec![0; cipher.len() - TAG_BYTES];
        let count = self
            .noise
            .read_message(cipher, &mut plain)
            .map_err(|_| WireError::Noise)?;
        plain.truncate(count);
        Ok(plain)
    }

    fn decode_pairing(&mut self, plain: &[u8]) -> Result<Message, WireError> {
        match (plain, self.role.peer()) {
            ([VERSION, 1, 1, 0, 0], Role::Phone) => Ok(Message::PhoneHello(PinStatus::PinnedMatch)),
            ([VERSION, 1, 2, 0, 0], Role::Phone) => {
                Ok(Message::PhoneHello(PinStatus::NeedsHostPin))
            }
            ([VERSION, 2, 0, 0], Role::Host) => Ok(Message::HostHello),
            ([VERSION, 2, 0, 0, id @ ..], Role::Host) if self.trial_connection_id.is_none() => {
                let bytes = id.try_into().map_err(|_| WireError::Message)?;
                self.trial_connection_id = Some(TrialConnectionId::from_bytes(bytes)?);
                Ok(Message::HostHello)
            }
            ([VERSION, 3, id @ ..], Role::Host) if id == self.pairing_id() => {
                Ok(Message::PairingPending)
            }
            ([VERSION, 4, id @ ..], Role::Phone) if id == self.pairing_id() => {
                Ok(Message::PhoneConfirmed)
            }
            ([VERSION, 5, id @ ..], Role::Phone) if id == self.pairing_id() => {
                Ok(Message::PinStored)
            }
            ([VERSION, 6], _) => Ok(Message::Ping),
            ([VERSION, 7], _) => Ok(Message::Pong),
            _ => Err(WireError::Message),
        }
    }
}

pub(crate) fn noise_builder() -> Result<Builder<'static>, WireError> {
    Ok(Builder::new(SUITE.parse().map_err(|_| WireError::Noise)?))
}

fn check_length(length: usize, min: usize, max: usize) -> Result<(), WireError> {
    if (min..=max).contains(&length) {
        Ok(())
    } else {
        Err(WireError::Length)
    }
}

async fn finish_before<T>(
    deadline: Instant,
    operation: impl Future<Output = Result<T, WireError>>,
) -> Result<T, WireError> {
    if Instant::now() >= deadline {
        return Err(WireError::Timeout);
    }
    let result = timeout_at(deadline, operation)
        .await
        .map_err(|_| WireError::Timeout)?;
    // @security: Tokio can poll ready I/O before checking its timeout.
    if Instant::now() >= deadline {
        return Err(WireError::Timeout);
    }
    result
}

async fn read_start(stream: &mut (impl AsyncRead + Unpin)) -> Result<u8, WireError> {
    let mut first = [0];
    match stream.read(&mut first).await {
        Ok(0) => Err(WireError::Closed),
        Ok(_) => Ok(first[0]),
        Err(_) => Err(WireError::Io),
    }
}

async fn read_rest(
    stream: &mut (impl AsyncRead + Unpin),
    first: u8,
    min: usize,
    max: usize,
) -> Result<Vec<u8>, WireError> {
    finish_before(Instant::now() + FRAME_TIMEOUT, async {
        let second = stream.read_u8().await?;
        let length = usize::from(u16::from_be_bytes([first, second]));
        check_length(length, min, max)?;
        let mut frame = vec![0; length];
        stream.read_exact(&mut frame).await?;
        Ok(frame)
    })
    .await
}

async fn read_frame(
    stream: &mut (impl AsyncRead + Unpin),
    min: usize,
    max: usize,
) -> Result<Vec<u8>, WireError> {
    let first = read_start(stream).await?;
    read_rest(stream, first, min, max).await
}

async fn write_frame<B: AsRef<[u8]>>(
    stream: &mut (impl AsyncWrite + Unpin),
    length: usize,
    min: usize,
    max: usize,
    deadline: Instant,
    frame: impl FnOnce() -> Result<B, WireError>,
) -> Result<FrameWriteOutcome, WireError> {
    check_length(length, min, max)?;
    let deadline = deadline.min(Instant::now() + FRAME_TIMEOUT);
    let header = (length as u16).to_be_bytes();
    finish_before(deadline, async {
        let written = poll_io_before(deadline, |cx| {
            Pin::new(&mut *stream)
                .poll_write(cx, &header)
                .map(|result| match result {
                    Err(error)
                        if error
                            .get_ref()
                            .is_some_and(|source| source.is::<CancelFrameBeforeWrite>()) =>
                    {
                        Ok(None)
                    }
                    result => result.map(Some),
                })
        })
        .await?;
        let Some(written) = written else {
            return Ok(FrameWriteOutcome::Cancelled);
        };
        if written == 0 {
            return Err(WireError::Io);
        }
        let frame = frame()?;
        for mut remaining in [&header[written..], frame.as_ref()] {
            while !remaining.is_empty() {
                let written = poll_io_before(deadline, |cx| {
                    Pin::new(&mut *stream).poll_write(cx, remaining)
                })
                .await?;
                if written == 0 {
                    return Err(WireError::Io);
                }
                remaining = &remaining[written..];
            }
        }
        poll_io_before(deadline, |cx| Pin::new(&mut *stream).poll_flush(cx)).await?;
        Ok(FrameWriteOutcome::Sent)
    })
    .await
}

async fn poll_io_before<T>(
    deadline: Instant,
    mut poll_io: impl FnMut(&mut Context<'_>) -> Poll<io::Result<T>>,
) -> Result<T, WireError> {
    poll_fn(|cx| {
        if Instant::now() >= deadline {
            return Poll::Ready(Err(WireError::Timeout));
        }
        FRAME_WRITE_DEADLINE.sync_scope(deadline, || {
            poll_io(cx).map(|result| result.map_err(WireError::from))
        })
    })
    .await
}

pub fn check_frame_write_deadline() -> io::Result<()> {
    if FRAME_WRITE_DEADLINE
        .try_with(|deadline| Instant::now() >= *deadline)
        .unwrap_or(false)
    {
        return Err(io::ErrorKind::TimedOut.into());
    }
    Ok(())
}

async fn read_handshake(
    stream: &mut (impl AsyncRead + Unpin),
    state: &mut HandshakeState,
) -> Result<(), WireError> {
    let frame = read_frame(stream, 1, MAX_HANDSHAKE).await?;
    let count = state
        .read_message(&frame, &mut [0; MAX_HANDSHAKE])
        .map_err(|_| WireError::Noise)?;
    if count != 0 {
        return Err(WireError::Message);
    }
    Ok(())
}

async fn write_handshake(
    stream: &mut (impl AsyncWrite + Unpin),
    state: &mut HandshakeState,
    deadline: Instant,
) -> Result<(), WireError> {
    let mut frame = [0; MAX_HANDSHAKE];
    let length = state
        .write_message(&[], &mut frame)
        .map_err(|_| WireError::Noise)?;
    require_frame_sent(
        write_frame(stream, length, 1, MAX_HANDSHAKE, deadline, || {
            Ok(&frame[..length])
        })
        .await?,
    )
}

fn require_frame_sent(outcome: FrameWriteOutcome) -> Result<(), WireError> {
    match outcome {
        FrameWriteOutcome::Sent => Ok(()),
        FrameWriteOutcome::Cancelled => Err(WireError::Io),
    }
}

pub struct Channel<S> {
    stream: Option<S>,
    codec: Codec,
    established: Instant,
    last_received: Instant,
    next_ping: Instant,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Channel<S> {
    pub async fn handshake(
        mut stream: S,
        role: Role,
        identity: &StaticIdentity,
    ) -> Result<Self, WireError> {
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        let codec = finish_before(deadline, async {
            let builder = noise_builder()?
                .prologue(PROLOGUE)
                .map_err(|_| WireError::Noise)?
                .local_private_key(identity.private_key())
                .map_err(|_| WireError::Noise)?;
            let mut state = match role {
                Role::Phone => builder.build_initiator(),
                Role::Host => builder.build_responder(),
            }
            .map_err(|_| WireError::Noise)?;

            if role == Role::Phone {
                write_handshake(&mut stream, &mut state, deadline).await?;
            }
            read_handshake(&mut stream, &mut state).await?;
            write_handshake(&mut stream, &mut state, deadline).await?;
            if role == Role::Host {
                read_handshake(&mut stream, &mut state).await?;
            }
            Codec::finish(role, state)
        })
        .await?;

        let established = Instant::now();
        Ok(Self {
            stream: Some(stream),
            codec,
            established,
            last_received: established,
            next_ping: established + HEARTBEAT_INTERVAL,
        })
    }

    pub fn peer_static(&self) -> &[u8; 32] {
        &self.codec.peer_static
    }

    pub fn control_epoch(&self) -> [u8; 32] {
        self.codec.transcript
    }

    pub fn trial_connection_id(&self) -> Option<TrialConnectionId> {
        self.codec.trial_connection_id
    }

    pub fn fingerprint(&self) -> String {
        let hash = &self.codec.transcript;
        format!(
            "{:04x}-{:04x}-{:04x}-{:04x}",
            u16::from_be_bytes([hash[0], hash[1]]),
            u16::from_be_bytes([hash[2], hash[3]]),
            u16::from_be_bytes([hash[4], hash[5]]),
            u16::from_be_bytes([hash[6], hash[7]]),
        )
    }

    pub fn approval_deadline(&self) -> Instant {
        self.established + APPROVAL_TIMEOUT
    }

    pub fn lifetime_deadline(&self) -> Instant {
        self.established + CONNECTION_LIFETIME
    }

    // @contract: Bounds work on this pending connection, including native pin lookup before Hello.
    pub fn pairing_deadline(&self) -> Instant {
        self.lifetime_deadline()
            .min(self.approval_deadline())
            .min(self.last_received + IDLE_TIMEOUT)
    }

    pub async fn send(&mut self, message: Message) -> Result<(), WireError> {
        self.send_encrypted(self.pairing_deadline(), |codec| codec.seal(message))
            .await
    }

    pub async fn send_authorized_hello(&mut self, id: TrialConnectionId) -> Result<(), WireError> {
        if self.codec.role != Role::Host {
            return Err(WireError::Message);
        }
        let mut plain = [0; 20];
        plain[..4].copy_from_slice(&[VERSION, 2, 0, 0]);
        plain[4..].copy_from_slice(&id.bytes());
        self.send_encrypted(self.pairing_deadline(), |codec| codec.encrypt(&plain))
            .await
    }

    async fn send_encrypted(
        &mut self,
        deadline: Instant,
        seal: impl FnOnce(&mut Codec) -> Result<Vec<u8>, WireError>,
    ) -> Result<(), WireError> {
        let stream = self.stream.as_mut().ok_or(WireError::Closed)?;
        let result = finish_before(deadline, async {
            let frame = seal(&mut self.codec)?;
            require_frame_sent(
                write_frame(
                    stream,
                    frame.len(),
                    TAG_BYTES,
                    MAX_CIPHERTEXT,
                    deadline,
                    || Ok(frame),
                )
                .await?,
            )
        })
        .await;
        if result == Err(WireError::Timeout) {
            self.stream = None;
        }
        result
    }

    // @contract: Callers retire the channel after a read or write failure.
    pub async fn next_pairing_message(&mut self) -> Result<Message, WireError> {
        loop {
            let deadline = self.pairing_deadline();
            let stream = self.stream.as_mut().ok_or(WireError::Closed)?;
            let frame = finish_before(deadline, async {
                let first = tokio::select! {
                    biased;
                    _ = sleep_until(self.next_ping) => return Ok(None),
                    first = read_start(stream) => first?,
                };
                read_rest(stream, first, TAG_BYTES, MAX_CIPHERTEXT)
                    .await
                    .map(Some)
            })
            .await?;

            let Some(frame) = frame else {
                self.send(Message::Ping).await?;
                self.next_ping = Instant::now() + HEARTBEAT_INTERVAL;
                continue;
            };
            let message = self.codec.open(&frame)?;
            let received_at = Instant::now();
            if received_at >= deadline {
                return Err(WireError::Timeout);
            }
            // @contract: Authenticated traffic refreshes idle before any reply is written.
            self.last_received = received_at;
            match message {
                Message::Ping => self.send(Message::Pong).await?,
                Message::Pong => {}
                other => return Ok(other),
            }
        }
    }

    pub fn observer_deadline(&self) -> Instant {
        self.lifetime_deadline()
            .min(self.last_received + IDLE_TIMEOUT)
    }

    pub async fn send_observer(&mut self, message: ObserverMessage) -> Result<(), WireError> {
        self.send_observer_before(message, self.observer_deadline())
            .await
    }

    pub async fn send_observer_before(
        &mut self,
        message: ObserverMessage,
        deadline: Instant,
    ) -> Result<(), WireError> {
        let outcome = self.send_observer_frame(message, deadline).await?;
        if outcome == FrameWriteOutcome::Cancelled {
            self.stream = None;
        }
        require_frame_sent(outcome)
    }

    pub async fn send_observer_cancellable(
        &mut self,
        message: ObserverMessage,
    ) -> Result<FrameWriteOutcome, WireError> {
        self.send_observer_frame(message, self.observer_deadline())
            .await
    }

    async fn send_observer_frame(
        &mut self,
        message: ObserverMessage,
        deadline: Instant,
    ) -> Result<FrameWriteOutcome, WireError> {
        let plain = message.encode(self.codec.role)?;
        let deadline = deadline.min(self.observer_deadline());
        let stream = self.stream.as_mut().ok_or(WireError::Closed)?;
        let result = write_frame(
            stream,
            plain.len() + TAG_BYTES,
            TAG_BYTES,
            MAX_CIPHERTEXT,
            deadline,
            || self.codec.encrypt(&plain),
        )
        .await;
        if result.is_err() {
            self.stream = None;
        }
        result
    }

    async fn send_active(&mut self, plain: &[u8]) -> Result<(), WireError> {
        self.send_encrypted(self.observer_deadline(), |codec| codec.encrypt(plain))
            .await
    }

    pub async fn next_observer_message(&mut self) -> Result<ObserverMessage, WireError> {
        match self
            .next_observer_event(std::future::pending::<std::convert::Infallible>())
            .await?
        {
            ObserverEvent::Message(message) => Ok(message),
            ObserverEvent::Ready(never) => match never {},
        }
    }

    // @invariant: Competing work can win only before the first byte of a frame is consumed.
    pub async fn next_observer_event<T>(
        &mut self,
        ready: impl Future<Output = T>,
    ) -> Result<ObserverEvent<T>, WireError> {
        let mut ready = std::pin::pin!(ready);
        loop {
            let deadline = self.observer_deadline();
            let stream = self.stream.as_mut().ok_or(WireError::Closed)?;
            let first = tokio::select! {
                biased;
                _ = sleep_until(deadline) => return Err(WireError::Timeout),
                _ = sleep_until(self.next_ping) => {
                    self.send_active(&[VERSION, 6]).await?;
                    self.next_ping = Instant::now() + HEARTBEAT_INTERVAL;
                    continue;
                }
                first = read_start(stream) => first?,
                event = &mut ready => return Ok(ObserverEvent::Ready(event)),
            };
            let frame = finish_before(
                deadline,
                read_rest(stream, first, TAG_BYTES, MAX_CIPHERTEXT),
            )
            .await?;
            if let Some(message) = self.receive_observer_frame(&frame, deadline).await? {
                return Ok(ObserverEvent::Message(message));
            }
        }
    }

    async fn receive_observer_frame(
        &mut self,
        frame: &[u8],
        deadline: Instant,
    ) -> Result<Option<ObserverMessage>, WireError> {
        let plain = self.codec.decrypt(frame)?;
        let ping = plain == [VERSION, 6];
        let message = if ping || plain == [VERSION, 7] {
            None
        } else {
            Some(ObserverMessage::decode(self.codec.role.peer(), &plain)?)
        };
        let received_at = Instant::now();
        if received_at >= deadline {
            return Err(WireError::Timeout);
        }
        self.last_received = received_at;
        if ping {
            self.send_active(&[VERSION, 7]).await?;
        }
        Ok(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wifi_keystore::{
        Add, KeyStore, KeyStoreError, KeyValue, Slot, host_pin_status, load_or_create_identity,
        store_host_pin,
    };
    use std::cell::{Cell, RefCell};
    use tokio::io::{AsyncWriteExt, ReadBuf};

    #[test]
    fn observer_wire_rejects_malformed_and_oversized_messages() {
        let cursor = [0xA7; 32];
        let request = ObserverMessage::ListManagedSessions {
            cursor: Some(cursor),
        };
        let mut frame = request.clone().encode(Role::Phone).unwrap();
        assert_eq!(&frame[3..], &cursor);
        assert_eq!(ObserverMessage::decode(Role::Phone, &frame), Ok(request));
        assert_eq!(
            ObserverMessage::decode(Role::Phone, &frame[..frame.len() - 1]),
            Err(WireError::Message)
        );
        frame.push(0);
        for rejected in [frame.as_slice(), &[VERSION, 8, 0, 0], &[VERSION, 8, 2]] {
            assert_eq!(
                ObserverMessage::decode(Role::Phone, rejected),
                Err(WireError::Message)
            );
        }
        let row = ManagedSession {
            session_id: [1; 16],
            runtime_id: Some([2; 16]),
            provider: ManagedProvider::ClaudeCode,
            state: ManagedState::Running,
        };
        let mut page = ObserverMessage::SessionInventory {
            rows: vec![row; MAX_INVENTORY_ROWS],
            next_cursor: Some(cursor),
        };
        let frame = page.clone().encode(Role::Host).unwrap();
        assert!(frame.len() <= MAX_PLAINTEXT);
        assert_eq!(
            ObserverMessage::decode(Role::Host, &frame),
            Ok(page.clone())
        );
        assert_eq!(
            ObserverMessage::decode(Role::Phone, &frame),
            Err(WireError::Message)
        );
        let ObserverMessage::SessionInventory { rows, .. } = &mut page else {
            unreachable!()
        };
        rows.push(row);
        assert_eq!(page.encode(Role::Host), Err(WireError::Length));

        let target = ManagedTarget {
            session_id: [1; 16],
            runtime_id: [2; 16],
        };
        let scope = ObserverScope {
            view_id: [3; 16],
            epoch: [4; 16],
        };
        let attached = ObserverMessage::ViewAttached {
            target,
            scope,
            cols: 500,
            rows: 200,
        };
        let mut frame = attached.clone().encode(Role::Host).unwrap();
        assert_eq!(ObserverMessage::decode(Role::Host, &frame), Ok(attached));
        frame[2 + 2 * 32..].copy_from_slice(&[0, 1, 0, 2]);
        assert_eq!(
            ObserverMessage::decode(Role::Host, &frame),
            Err(WireError::Message)
        );

        let output = ObserverMessage::TerminalOutput {
            scope,
            sequence: 1,
            bytes: vec![0xFF; MAX_OUTPUT_BYTES],
        };
        let mut frame = output.clone().encode(Role::Host).unwrap();
        assert_eq!(ObserverMessage::decode(Role::Host, &frame), Ok(output));
        frame.push(0);
        assert_eq!(
            ObserverMessage::decode(Role::Host, &frame),
            Err(WireError::Length)
        );
    }

    #[test]
    fn observer_grid_is_bounded_and_host_only() {
        let scope = ObserverScope {
            view_id: [3; 16],
            epoch: [4; 16],
        };
        let geometry = |sequence, cols, rows| ObserverMessage::ViewGeometry {
            scope,
            sequence,
            cols,
            rows,
        };
        let update = geometry(1, 120, 36);
        let mut frame = update.clone().encode(Role::Host).unwrap();
        assert_eq!(
            ObserverMessage::decode(Role::Host, &frame),
            Ok(update.clone())
        );
        assert_eq!(update.encode(Role::Phone), Err(WireError::Message));
        assert_eq!(
            ObserverMessage::decode(Role::Phone, &frame),
            Err(WireError::Message)
        );
        for malformed in [
            geometry(0, 120, 36),
            geometry(1, 501, 36),
            geometry(1, 120, 1),
        ] {
            assert_eq!(malformed.encode(Role::Host), Err(WireError::Message));
        }
        let last = frame.len() - 1;
        frame[last] = 201;
        assert_eq!(
            ObserverMessage::decode(Role::Host, &frame),
            Err(WireError::Message)
        );
    }

    #[test]
    fn control_wire_accepts_only_closed_typed_actions() {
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
        let input = |action| ObserverMessage::TerminalInput {
            grant,
            sequence: 0,
            action,
        };
        let round_trip = |role: Role, message: ObserverMessage| {
            let mut plain = message.clone().encode(role).unwrap();
            assert_eq!(ObserverMessage::decode(role, &plain), Ok(message));
            assert_eq!(
                ObserverMessage::decode(role.peer(), &plain),
                Err(WireError::Message)
            );
            plain.push(0);
            assert_eq!(
                ObserverMessage::decode(role, &plain),
                Err(WireError::Message)
            );
        };
        for action in [
            TerminalAction::Scalar('🦀'),
            TerminalAction::Key(OrdinaryKey::Backspace),
            TerminalAction::Key(OrdinaryKey::ArrowLeft),
            TerminalAction::Key(OrdinaryKey::ArrowRight),
            TerminalAction::Key(OrdinaryKey::ArrowUp),
            TerminalAction::Key(OrdinaryKey::ArrowDown),
            TerminalAction::Key(OrdinaryKey::Tab),
            TerminalAction::Key(OrdinaryKey::Escape),
            TerminalAction::Key(OrdinaryKey::Enter),
        ] {
            round_trip(Role::Phone, input(action));
        }
        round_trip(
            Role::Phone,
            ObserverMessage::RequestControl { target, scope },
        );
        round_trip(Role::Phone, ObserverMessage::RenewControl { grant });
        round_trip(Role::Phone, ObserverMessage::ReleaseControl { grant });
        round_trip(Role::Host, ObserverMessage::ControlGranted { grant });
        round_trip(Role::Host, ObserverMessage::ControlDenied { target, scope });
        for disposition in [
            InputDisposition::Accepted,
            InputDisposition::Rejected,
            InputDisposition::Unknown,
        ] {
            round_trip(
                Role::Host,
                ObserverMessage::InputDisposition {
                    grant,
                    sequence: 0,
                    disposition,
                },
            );
        }

        let scalar = input(TerminalAction::Scalar('a'))
            .encode(Role::Phone)
            .unwrap();
        for value in [0x00, 0x1B, 0x7F, 0x9B, 0xD800, 0x11_0000_u32] {
            let mut invalid = scalar.clone();
            let scalar_start = invalid.len() - 4;
            invalid[scalar_start..].copy_from_slice(&value.to_be_bytes());
            assert_eq!(
                ObserverMessage::decode(Role::Phone, &invalid),
                Err(WireError::Message)
            );
        }
        assert_eq!(
            input(TerminalAction::Scalar('\n')).encode(Role::Phone),
            Err(WireError::Message)
        );
        let mut key = input(TerminalAction::Key(OrdinaryKey::Enter))
            .encode(Role::Phone)
            .unwrap();
        *key.last_mut().unwrap() = 9;
        assert_eq!(
            ObserverMessage::decode(Role::Phone, &key),
            Err(WireError::Message)
        );
        let action_kind = key.len() - 2;
        key[action_kind] = 3;
        assert_eq!(
            ObserverMessage::decode(Role::Phone, &key),
            Err(WireError::Message)
        );
    }

    #[derive(Default)]
    struct MemoryStore {
        values: RefCell<[Option<KeyValue>; 3]>,
        denied: Cell<bool>,
        missing_once: Cell<Option<Slot>>,
    }

    impl KeyStore for MemoryStore {
        fn read(&self, slot: Slot) -> Result<Option<KeyValue>, KeyStoreError> {
            if self.denied.get() {
                return Err(KeyStoreError::AccessDenied);
            }
            if self.missing_once.get() == Some(slot) {
                self.missing_once.set(None);
                return Ok(None);
            }
            Ok(self.values.borrow()[slot as usize].clone())
        }

        fn add(&self, slot: Slot, value: &KeyValue) -> Result<Add, KeyStoreError> {
            let mut values = self.values.borrow_mut();
            let entry = &mut values[slot as usize];
            if entry.is_some() {
                return Ok(Add::Duplicate);
            }
            *entry = Some(value.clone());
            Ok(Add::Stored)
        }
    }

    fn from_hex(hex: &str) -> Vec<u8> {
        hex::decode(hex).unwrap()
    }

    // @contract: Public-domain Cacophony vector from Snow v0.10.3.
    // @contract: Vector source: https://github.com/haskell-cryptography/cacophony
    fn cacophony_xx() {
        let prologue = from_hex("4a6f686e2047616c74");
        let init_static =
            from_hex("e61ef9919cde45dd5f82166404bd08e38bceb5dfdfded0a34c8df7ed542214d1");
        let init_e = from_hex("893e28b9dc6ca8d611ab664754b8ceb7bac5117349a4439a6b0569da977c464a");
        let resp_static =
            from_hex("4a3acbfdb163dec651dfa3194dece676d437029c62a408b4c5ea9114246e4893");
        let resp_e = from_hex("bbdb4cdbd309f1a1f2e1456967fe288cadd6f712d65dc7b7793d5e63da6b375b");
        let mut phone = noise_builder()
            .unwrap()
            .prologue(&prologue)
            .unwrap()
            .local_private_key(&init_static)
            .unwrap()
            .fixed_ephemeral_key_for_testing_only(&init_e)
            .build_initiator()
            .unwrap();
        let mut host = noise_builder()
            .unwrap()
            .prologue(&prologue)
            .unwrap()
            .local_private_key(&resp_static)
            .unwrap()
            .fixed_ephemeral_key_for_testing_only(&resp_e)
            .build_responder()
            .unwrap();
        let mut cipher = [0; MAX_HANDSHAKE];
        let mut decoded = [0; MAX_HANDSHAKE];

        for (index, (payload, expected)) in [
            ("4c756477696720766f6e204d69736573", "ca35def5ae56cec33dc2036731ab14896bc4c75dbb07a61f879f8e3afa4c79444c756477696720766f6e204d69736573"),
            ("4d757272617920526f746862617264", "95ebc60d2b1fa672c1f46a8aa265ef51bfe38e7ccb39ec5be34069f1448088437c365eb362a1c991b0557fe8a7fb187d99346765d93ec63db6c1b01504ebeec55a2298d2dbff80eff034d20595153f63a196a6cead1e11b2bb13e336fa13616dd3e8b0a070c882ed3f1a78c7c06c93"),
            ("462e20412e20486179656b", "46c3307de83b014258717d97781c1f50936d8b7d50c0722a1739654d10392d415b670c114f79b9a4f80541570f77ce88802efa4220cff733e7b5668ba38059ec904b4b8eef9448085faf51"),
        ].into_iter().enumerate() {
            let payload = from_hex(payload);
            let (send, receive) = if index % 2 == 0 { (&mut phone, &mut host) } else { (&mut host, &mut phone) };
            let length = send.write_message(&payload, &mut cipher).unwrap();
            assert_eq!(&cipher[..length], from_hex(expected));
            let length = receive.read_message(&cipher[..length], &mut decoded).unwrap();
            assert_eq!(&decoded[..length], payload);
        }

        let hash = from_hex("6c4c56cf71612f72d05ceb96c0155e6f4ea54a26b504c93de632a2db4a49d200");
        assert_eq!(phone.get_handshake_hash(), hash);
        assert_eq!(host.get_handshake_hash(), hash);
        let mut phone = phone.into_transport_mode().unwrap();
        let mut host = host.into_transport_mode().unwrap();
        for (index, (payload, expected)) in [
            (
                "4361726c204d656e676572",
                "d5e83adfaac5dc324a68f1862df54549e56d209fba707205f328b2",
            ),
            (
                "4a65616e2d426170746973746520536179",
                "d102c9029b1f55c788f561ba7737afbccef9c9f1bf2f238167fd40ba9c1c134867",
            ),
            (
                "457567656e2042f6686d20766f6e2042617765726b",
                "cb1ce80960382c6d5d5e740ffb724d1432f0310b200fb6f8424120f506092744baa415e155",
            ),
        ]
        .into_iter()
        .enumerate()
        {
            let payload = from_hex(payload);
            let (send, receive) = if index % 2 == 0 {
                (&mut host, &mut phone)
            } else {
                (&mut phone, &mut host)
            };
            let length = send.write_message(&payload, &mut cipher).unwrap();
            assert_eq!(&cipher[..length], from_hex(expected));
            let length = receive
                .read_message(&cipher[..length], &mut decoded)
                .unwrap();
            assert_eq!(&decoded[..length], payload);
        }
    }

    async fn pair_with_capacity(
        capacity: usize,
    ) -> (
        Channel<tokio::io::DuplexStream>,
        Channel<tokio::io::DuplexStream>,
    ) {
        let store = MemoryStore::default();
        for (slot, key) in [(Slot::PhoneStatic, [1; 32]), (Slot::HostStatic, [2; 32])] {
            store.add(slot, &KeyValue::new(key)).unwrap();
        }
        let phone = load_or_create_identity(&store, Slot::PhoneStatic).unwrap();
        let host = load_or_create_identity(&store, Slot::HostStatic).unwrap();
        let (left, right) = tokio::io::duplex(capacity);
        let (phone, host) = tokio::join!(
            Channel::handshake(left, Role::Phone, &phone),
            Channel::handshake(right, Role::Host, &host)
        );
        (phone.unwrap(), host.unwrap())
    }

    async fn pair() -> (
        Channel<tokio::io::DuplexStream>,
        Channel<tokio::io::DuplexStream>,
    ) {
        pair_with_capacity(MAX_HANDSHAKE).await
    }

    struct GatedWriter<'a> {
        capacity: &'a Cell<usize>,
        accepted: &'a RefCell<Vec<u8>>,
        before_write: Option<&'a dyn Fn()>,
    }

    impl AsyncRead for GatedWriter<'_> {
        fn poll_read(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            _buffer: &mut ReadBuf<'_>,
        ) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    impl AsyncWrite for GatedWriter<'_> {
        fn poll_write(
            self: Pin<&mut Self>,
            _cx: &mut Context<'_>,
            buffer: &[u8],
        ) -> Poll<io::Result<usize>> {
            let mut accepted = self.accepted.borrow_mut();
            let count = buffer.len().min(self.capacity.get() - accepted.len());
            if count == 0 {
                return Poll::Pending;
            }
            if let Some(admit) = self.before_write {
                admit();
                check_frame_write_deadline()?;
            }
            accepted.extend_from_slice(&buffer[..count]);
            Poll::Ready(Ok(count))
        }

        fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }

        fn poll_shutdown(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
            Poll::Ready(Ok(()))
        }
    }

    #[tokio::test(start_paused = true)]
    async fn w4_encrypted_frame_deadline_before_write_poll() {
        for approval_remaining in [APPROVAL_TIMEOUT, FRAME_TIMEOUT / 2] {
            let (phone, _host) = pair().await;
            let capacity = Cell::new(3);
            let accepted = RefCell::new(Vec::new());
            let mut phone = Channel {
                stream: Some(GatedWriter {
                    capacity: &capacity,
                    accepted: &accepted,
                    before_write: None,
                }),
                codec: phone.codec,
                established: phone.established - (APPROVAL_TIMEOUT - approval_remaining),
                last_received: phone.last_received,
                next_ping: phone.next_ping,
            };
            let prefix = {
                let mut send = std::pin::pin!(phone.send(Message::Ping));
                let mut cx = Context::from_waker(std::task::Waker::noop());
                assert!(send.as_mut().poll(&mut cx).is_pending());
                let prefix = accepted.borrow().clone();
                assert_eq!(prefix.len(), 3);
                assert_eq!(prefix[..2], ((TAG_BYTES + 2) as u16).to_be_bytes());

                let write_budget = approval_remaining.min(FRAME_TIMEOUT);
                tokio::time::advance(write_budget + Duration::from_millis(1)).await;
                capacity.set(usize::MAX);
                assert_eq!(
                    send.as_mut().poll(&mut cx),
                    Poll::Ready(Err(WireError::Timeout))
                );
                prefix
            };
            assert!(phone.stream.is_none());
            assert_eq!(phone.send(Message::Ping).await, Err(WireError::Closed));
            assert_eq!(*accepted.borrow(), prefix);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn w4_observer_frame_deadline_at_underlying_write_poll() {
        for requested_budget in [FRAME_TIMEOUT * 2, FRAME_TIMEOUT / 2] {
            let (phone, _host) = pair().await;
            let capacity = Cell::new(3);
            let accepted = RefCell::new(Vec::new());
            let started = Instant::now();
            let elapsed_before_resume = Duration::from_secs(1);
            let admit = || {
                if capacity.get() != usize::MAX {
                    return;
                }
                assert!(check_frame_write_deadline().is_ok());
                let remaining = requested_budget.min(FRAME_TIMEOUT) - elapsed_before_resume;
                let mut advance = std::pin::pin!(tokio::time::advance(remaining));
                let _ = advance
                    .as_mut()
                    .poll(&mut Context::from_waker(std::task::Waker::noop()));
            };
            let mut phone = Channel {
                stream: Some(GatedWriter {
                    capacity: &capacity,
                    accepted: &accepted,
                    before_write: Some(&admit),
                }),
                codec: phone.codec,
                established: phone.established,
                last_received: phone.last_received,
                next_ping: phone.next_ping,
            };
            let message = ObserverMessage::ListManagedSessions { cursor: None };
            let prefix = {
                let mut send = std::pin::pin!(
                    phone.send_observer_before(message.clone(), started + requested_budget)
                );
                let mut cx = Context::from_waker(std::task::Waker::noop());
                assert!(send.as_mut().poll(&mut cx).is_pending());
                let prefix = accepted.borrow().clone();
                assert_eq!(prefix.len(), 3);

                tokio::time::advance(elapsed_before_resume).await;
                capacity.set(usize::MAX);
                assert_eq!(
                    send.as_mut().poll(&mut cx),
                    Poll::Ready(Err(WireError::Timeout))
                );
                prefix
            };
            assert_eq!(*accepted.borrow(), prefix);
            assert_eq!(phone.send_observer(message).await, Err(WireError::Closed));
        }
    }

    #[tokio::test(start_paused = true)]
    async fn observer_receive_deadline_after_frame_read() {
        let request = ObserverMessage::ListManagedSessions { cursor: None };
        let encoded = request.clone().encode(Role::Phone).unwrap();
        let elapsed = Duration::from_secs(1);
        let healthy_budget = elapsed * 2;

        for (idle_budget, lifetime_budget) in [
            (elapsed, healthy_budget),
            (healthy_budget, elapsed),
            (healthy_budget, healthy_budget),
        ] {
            for (plain, expected) in [
                (encoded.as_slice(), Some(request.clone())),
                (&[VERSION, 6], None),
                (&[VERSION, 7], None),
            ] {
                let (mut phone, mut host) = pair().await;
                let started = Instant::now();
                host.last_received = started - (IDLE_TIMEOUT - idle_budget);
                host.established = started - (CONNECTION_LIFETIME - lifetime_budget);
                let last_received = host.last_received;
                let deadline = host.observer_deadline();
                phone.send_active(plain).await.unwrap();
                let frame = read_frame(host.stream.as_mut().unwrap(), TAG_BYTES, MAX_CIPHERTEXT)
                    .await
                    .unwrap();
                assert!(Instant::now() < deadline);
                tokio::time::advance(elapsed).await;

                let result = host.receive_observer_frame(&frame, deadline).await;
                let expired = idle_budget.min(lifetime_budget) == elapsed;
                if expired {
                    assert_eq!(result, Err(WireError::Timeout));
                    assert_eq!(host.last_received, last_received);
                } else {
                    assert_eq!(result, Ok(expected));
                    assert_eq!(host.last_received, Instant::now());
                }
                if plain == [VERSION, 6] {
                    let reply = tokio::time::timeout(
                        Duration::from_millis(100),
                        read_frame(phone.stream.as_mut().unwrap(), TAG_BYTES, MAX_CIPHERTEXT),
                    )
                    .await;
                    if expired {
                        assert!(reply.is_err());
                    } else {
                        assert_eq!(
                            phone.codec.open(&reply.unwrap().unwrap()),
                            Ok(Message::Pong)
                        );
                    }
                }
            }
        }
    }

    #[tokio::test(start_paused = true)]
    async fn heartbeat_reply_uses_refreshed_idle_deadline() {
        let (mut phone, mut host) = pair_with_capacity(2 + TAG_BYTES + 2).await;
        // @contract: Fill the host's write buffer so the Pong waits for the phone to read.
        host.send(Message::Ping).await.unwrap();
        phone.send(Message::Ping).await.unwrap();
        host.last_received = Instant::now() - IDLE_TIMEOUT + Duration::from_secs(1);

        let receive = host.next_pairing_message();
        tokio::pin!(receive);
        tokio::select! {
            biased;
            result = &mut receive => panic!("expected a pending Pong write, got {result:?}"),
            _ = std::future::ready(()) => {}
        }
        tokio::time::advance(Duration::from_secs(2)).await;

        let phone_exchange = async {
            let stream = phone.stream.as_mut().unwrap();
            for expected in [Message::Ping, Message::Pong] {
                let frame = read_frame(stream, TAG_BYTES, MAX_CIPHERTEXT).await.unwrap();
                assert_eq!(phone.codec.open(&frame), Ok(expected));
            }
            phone
                .send(Message::PhoneHello(PinStatus::PinnedMatch))
                .await
        };
        let result = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(&mut receive, phone_exchange)
        })
        .await;
        assert_eq!(
            result.unwrap(),
            (Ok(Message::PhoneHello(PinStatus::PinnedMatch)), Ok(()))
        );
    }

    #[tokio::test]
    async fn trial_connection_id_is_authenticated_and_separate_from_pairing() {
        let (mut phone, mut host) = pair().await;
        let fingerprint = phone.fingerprint();
        let id = TrialConnectionId::from_bytes([
            1, 2, 3, 4, 5, 6, 0x47, 8, 0x89, 10, 11, 12, 13, 14, 15, 16,
        ])
        .unwrap();
        assert_eq!(
            phone.send_authorized_hello(id).await,
            Err(WireError::Message)
        );
        host.send(Message::HostHello).await.unwrap();
        assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
        assert_eq!(phone.trial_connection_id(), None);
        for bytes in [&[0; 15][..], &[0; 16], &[0; 17]] {
            let mut plain = vec![VERSION, 2, 0, 0];
            plain.extend_from_slice(bytes);
            assert_eq!(phone.codec.decode_pairing(&plain), Err(WireError::Message));
            assert_eq!(phone.trial_connection_id(), None);
        }
        host.send_authorized_hello(id).await.unwrap();
        assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
        assert_eq!(phone.trial_connection_id(), Some(id));
        assert_eq!(phone.fingerprint(), fingerprint);
        assert_eq!(host.fingerprint(), fingerprint);
        host.send_authorized_hello(id).await.unwrap();
        assert_eq!(phone.next_pairing_message().await, Err(WireError::Message));
    }

    #[tokio::test]
    async fn w4_noise_bounds_and_vectors() {
        cacophony_xx();
        assert_eq!(check_length(0, 1, MAX_HANDSHAKE), Err(WireError::Length));
        assert!(check_length(256, 1, MAX_HANDSHAKE).is_ok());
        assert_eq!(check_length(257, 1, MAX_HANDSHAKE), Err(WireError::Length));
        assert_eq!(
            check_length(15, TAG_BYTES, MAX_CIPHERTEXT),
            Err(WireError::Length)
        );
        assert!(check_length(16_400, TAG_BYTES, MAX_CIPHERTEXT).is_ok());
        assert_eq!(
            check_length(16_401, TAG_BYTES, MAX_CIPHERTEXT),
            Err(WireError::Length)
        );
        let (mut tx, mut rx) = tokio::io::duplex(16);
        tx.write_all(&257u16.to_be_bytes()).await.unwrap();
        assert_eq!(
            read_frame(&mut rx, 1, MAX_HANDSHAKE).await,
            Err(WireError::Length)
        );
        let (mut phone, mut host) = pair().await;
        assert_eq!(phone.fingerprint(), host.fingerprint());
        assert_ne!(phone.peer_static(), host.peer_static());
        assert_eq!(phone.fingerprint().len(), 19);
        use hex::FromHex;
        assert_eq!(
            phone.peer_static(),
            &<[u8; 32]>::from_hex(
                "ce8d3ad1ccb633ec7b70c17814a5c76ecd029685050d344745ba05870e587d59"
            )
            .unwrap(),
        );
        assert_eq!(
            host.peer_static(),
            &<[u8; 32]>::from_hex(
                "a4e09292b651c278b9772c569f5fa9bb13d906b46ab68c9df9dc2b4409f8a209"
            )
            .unwrap(),
        );

        phone
            .send(Message::PhoneHello(PinStatus::NeedsHostPin))
            .await
            .unwrap();
        assert_eq!(
            host.next_pairing_message().await,
            Ok(Message::PhoneHello(PinStatus::NeedsHostPin))
        );
        host.send(Message::HostHello).await.unwrap();
        assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
        host.send(Message::PairingPending).await.unwrap();
        assert_eq!(
            phone.next_pairing_message().await,
            Ok(Message::PairingPending)
        );
        for message in [Message::PhoneConfirmed, Message::PinStored] {
            phone.send(message).await.unwrap();
            assert_eq!(host.next_pairing_message().await, Ok(message));
        }
        assert_eq!(
            host.codec.seal(Message::PhoneConfirmed),
            Err(WireError::Message)
        );
        let cipher = phone.codec.seal(Message::PhoneConfirmed).unwrap();
        assert_eq!(host.codec.open(&cipher), Ok(Message::PhoneConfirmed));
        assert_eq!(host.codec.open(&cipher), Err(WireError::Noise));

        let (mut phone, mut host) = pair().await;
        let mut cipher = phone.codec.seal(Message::PhoneConfirmed).unwrap();
        cipher[0] ^= 1;
        assert_eq!(host.codec.open(&cipher), Err(WireError::Noise));

        for rejected in [
            &[VERSION, 1, 0, 0][..],
            &[VERSION, 1, 99, 0, 0][..],
            &[VERSION, 1, 1, 0, 0, 0][..],
            &[VERSION, 4, 0][..],
            &[VERSION, 32][..],
        ] {
            let (mut phone, mut host) = pair().await;
            let mut cipher = [0; 64];
            let length = phone
                .codec
                .noise
                .write_message(rejected, &mut cipher)
                .unwrap();
            assert_eq!(host.codec.open(&cipher[..length]), Err(WireError::Message));
        }

        let (mut phone, mut host) = pair().await;
        phone
            .send(Message::PhoneHello(PinStatus::PinnedMatch))
            .await
            .unwrap();
        host.established = Instant::now() - APPROVAL_TIMEOUT;
        assert_eq!(host.next_pairing_message().await, Err(WireError::Timeout));

        let (mut phone, mut host) = pair().await;
        phone.send(Message::Ping).await.unwrap();
        host.last_received = Instant::now() - IDLE_TIMEOUT;
        assert_eq!(host.next_pairing_message().await, Err(WireError::Timeout));
        phone.established = Instant::now() - CONNECTION_LIFETIME;
        assert_eq!(phone.send(Message::Ping).await, Err(WireError::Timeout));

        let store = MemoryStore::default();
        let key = load_or_create_identity(&store, Slot::PhoneStatic).unwrap();
        let reloaded = load_or_create_identity(&store, Slot::PhoneStatic).unwrap();
        assert!(key.private_key() == reloaded.private_key());
        // @contract: Simulate an identity added by another caller after the initial read.
        store.missing_once.set(Some(Slot::PhoneStatic));
        let raced = load_or_create_identity(&store, Slot::PhoneStatic).unwrap();
        assert!(key.private_key() == raced.private_key());
        assert_eq!(
            host_pin_status(&store, &[3; 32]),
            Ok(PinStatus::NeedsHostPin)
        );
        store_host_pin(&store, &[3; 32]).unwrap();
        store_host_pin(&store, &[3; 32]).unwrap();
        assert_eq!(
            host_pin_status(&store, &[3; 32]),
            Ok(PinStatus::PinnedMatch)
        );
        assert_eq!(
            store_host_pin(&store, &[4; 32]),
            Err(KeyStoreError::PinMismatch)
        );
        store.denied.set(true);
        assert_eq!(
            host_pin_status(&store, &[3; 32]),
            Err(KeyStoreError::AccessDenied)
        );
        assert!(matches!(
            load_or_create_identity(&store, Slot::PhoneStatic),
            Err(KeyStoreError::AccessDenied)
        ));
    }
}
