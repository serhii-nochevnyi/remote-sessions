use crate::wifi_keystore::StaticIdentity;
use snow::{Builder, HandshakeState, TransportState};
use std::{io, time::Duration};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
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

pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(60);
pub const CONNECTION_LIFETIME: Duration = Duration::from_secs(30 * 60);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const FRAME_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(10);
const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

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

const PAIRING_ID_BYTES: usize = 16;

struct Codec {
    role: Role,
    noise: TransportState,
    transcript: [u8; 32],
    peer_static: [u8; 32],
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

        let mut cipher = vec![0; plain.len() + TAG_BYTES];
        let count = self
            .noise
            .write_message(&plain, &mut cipher)
            .map_err(|_| WireError::Noise)?;
        cipher.truncate(count);
        Ok(cipher)
    }

    fn open(&mut self, cipher: &[u8]) -> Result<Message, WireError> {
        check_length(cipher.len(), TAG_BYTES, MAX_CIPHERTEXT)?;
        let mut plain = vec![0; cipher.len() - TAG_BYTES];
        let count = self
            .noise
            .read_message(cipher, &mut plain)
            .map_err(|_| WireError::Noise)?;
        match (&plain[..count], self.role.peer()) {
            ([VERSION, 1, 1, 0, 0], Role::Phone) => Ok(Message::PhoneHello(PinStatus::PinnedMatch)),
            ([VERSION, 1, 2, 0, 0], Role::Phone) => {
                Ok(Message::PhoneHello(PinStatus::NeedsHostPin))
            }
            ([VERSION, 2, 0, 0], Role::Host) => Ok(Message::HostHello),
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

async fn write_frame(
    stream: &mut (impl AsyncWrite + Unpin),
    frame: &[u8],
    min: usize,
    max: usize,
) -> Result<(), WireError> {
    check_length(frame.len(), min, max)?;
    finish_before(Instant::now() + FRAME_TIMEOUT, async {
        stream
            .write_all(&(frame.len() as u16).to_be_bytes())
            .await?;
        stream.write_all(frame).await?;
        stream.flush().await?;
        Ok(())
    })
    .await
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
) -> Result<(), WireError> {
    let mut frame = [0; MAX_HANDSHAKE];
    let length = state
        .write_message(&[], &mut frame)
        .map_err(|_| WireError::Noise)?;
    write_frame(stream, &frame[..length], 1, MAX_HANDSHAKE).await
}

pub struct Channel<S> {
    stream: S,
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
        let codec = finish_before(Instant::now() + HANDSHAKE_TIMEOUT, async {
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
                write_handshake(&mut stream, &mut state).await?;
            }
            read_handshake(&mut stream, &mut state).await?;
            write_handshake(&mut stream, &mut state).await?;
            if role == Role::Host {
                read_handshake(&mut stream, &mut state).await?;
            }
            Codec::finish(role, state)
        })
        .await?;

        let established = Instant::now();
        Ok(Self {
            stream,
            codec,
            established,
            last_received: established,
            next_ping: established + HEARTBEAT_INTERVAL,
        })
    }

    pub fn peer_static(&self) -> &[u8; 32] {
        &self.codec.peer_static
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
        finish_before(self.pairing_deadline(), async {
            let frame = self.codec.seal(message)?;
            write_frame(&mut self.stream, &frame, TAG_BYTES, MAX_CIPHERTEXT).await
        })
        .await
    }

    // @contract: Callers retire the channel after a read or write failure.
    pub async fn next_pairing_message(&mut self) -> Result<Message, WireError> {
        loop {
            let deadline = self.pairing_deadline();
            let frame = finish_before(deadline, async {
                let first = tokio::select! {
                    biased;
                    _ = sleep_until(self.next_ping) => return Ok(None),
                    first = read_start(&mut self.stream) => first?,
                };
                read_rest(&mut self.stream, first, TAG_BYTES, MAX_CIPHERTEXT)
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wifi_keystore::{
        Add, KeyStore, KeyStoreError, KeyValue, Slot, host_pin_status, load_or_create_identity,
        store_host_pin,
    };
    use std::cell::{Cell, RefCell};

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
            for expected in [Message::Ping, Message::Pong] {
                let frame = read_frame(&mut phone.stream, TAG_BYTES, MAX_CIPHERTEXT)
                    .await
                    .unwrap();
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
