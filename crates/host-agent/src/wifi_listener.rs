#[cfg(any(target_os = "macos", test))]
use remote_sessions_protocol::{
    wifi_keystore::StaticIdentity,
    wifi_wire::{Channel, Message, Role, WireError},
};
use serde::{Deserialize, Serialize};
use std::{
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    time::Duration,
};
use tokio::time::Instant;

#[cfg(any(target_os = "macos", test))]
use std::sync::Arc;
#[cfg(any(target_os = "macos", test))]
use tokio::{
    io::{AsyncRead, AsyncWrite},
    sync::{Semaphore, watch},
    task::JoinSet,
    time::timeout_at,
};

const REVALIDATE_INTERVAL: Duration = Duration::from_secs(2);

#[derive(Clone, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WifiAddress {
    pub interface: String,
    pub index: u32,
    pub address: Ipv4Addr,
}

#[derive(Debug, Deserialize, Serialize)]
#[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
pub enum WifiOwnerRequest {
    Status {},
    Enable { selection: WifiAddress },
    Disable {},
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum WifiListenerIssue {
    AddressUnavailable,
    AlreadyEnabled,
    BindFailed,
    InterfaceLost,
    ListenerFailed,
    KeyStoreUnavailable,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct WifiOwnerReply {
    pub candidates: Vec<WifiAddress>,
    pub endpoint: Option<SocketAddrV4>,
    pub issue: Option<WifiListenerIssue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_fingerprint: Option<String>,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OwnerEnvelope<T> {
    pub wifi_owner: T,
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct InterfaceAddress {
    selection: WifiAddress,
    netmask: Ipv4Addr,
}

impl InterfaceAddress {
    fn eligible(&self) -> bool {
        let mask = u32::from(self.netmask);
        let host_mask = !mask;
        self.selection.index != 0
            && mask != 0
            && host_mask & host_mask.wrapping_add(1) == 0
            && self.contains(self.selection.address)
    }

    fn contains(&self, address: Ipv4Addr) -> bool {
        let mask = u32::from(self.netmask);
        let host_mask = !mask;
        let host = u32::from(address) & host_mask;
        address.is_private()
            && u32::from(address) & mask == u32::from(self.selection.address) & mask
            && (host_mask <= 1 || (host != 0 && host != host_mask))
    }
}

trait Platform {
    type Listener;

    fn interfaces(&mut self) -> Vec<InterfaceAddress>;
    fn bind(&mut self, interface: &InterfaceAddress) -> io::Result<(Self::Listener, SocketAddrV4)>;
}

struct Generation<L> {
    interface: InterfaceAddress,
    endpoint: SocketAddrV4,
    listener: L,
    revalidate_at: Instant,
    #[cfg(any(target_os = "macos", test))]
    connections: Connections,
}

struct Supervisor<P: Platform> {
    platform: P,
    active: Option<Generation<P::Listener>>,
    issue: Option<WifiListenerIssue>,
}

impl<P: Platform> Supervisor<P> {
    fn new(platform: P) -> Self {
        Self {
            platform,
            active: None,
            issue: None,
        }
    }

    fn refresh(&mut self, now: Instant) -> Vec<InterfaceAddress> {
        let mut eligible = self.platform.interfaces();
        eligible.retain(InterfaceAddress::eligible);
        if let Some(active) = &mut self.active {
            if selected_interface(&eligible, &active.interface.selection) == Some(&active.interface)
            {
                active.revalidate_at = now + REVALIDATE_INTERVAL;
            } else {
                self.active = None;
                self.issue = Some(WifiListenerIssue::InterfaceLost);
            }
        }
        eligible
    }

    fn revalidate(&mut self, now: Instant) {
        if self
            .active
            .as_ref()
            .is_some_and(|active| now >= active.revalidate_at)
        {
            self.refresh(now);
        }
    }

    fn handle_owner(
        &mut self,
        request: OwnerEnvelope<WifiOwnerRequest>,
        now: Instant,
    ) -> OwnerEnvelope<WifiOwnerReply> {
        let request = request.wifi_owner;
        if matches!(request, WifiOwnerRequest::Disable {}) {
            self.active = None;
            self.issue = None;
        }
        let was_active = self.active.is_some();
        let mut eligible = self.refresh(now);
        let mut request_issue = None;
        if let WifiOwnerRequest::Enable { selection } = request {
            if let Some(active) = &self.active {
                if selection != active.interface.selection {
                    request_issue = Some(WifiListenerIssue::AlreadyEnabled);
                }
            } else if was_active {
                request_issue = Some(WifiListenerIssue::InterfaceLost);
            } else if let Some(interface) = selected_interface(&eligible, &selection) {
                match self.platform.bind(interface) {
                    Ok((listener, endpoint))
                        if *endpoint.ip() == selection.address && endpoint.port() != 0 =>
                    {
                        self.active = Some(Generation {
                            interface: interface.clone(),
                            endpoint,
                            listener,
                            revalidate_at: now + REVALIDATE_INTERVAL,
                            #[cfg(any(target_os = "macos", test))]
                            connections: Connections::new(),
                        });
                        self.issue = None;
                        eligible = self.refresh(now);
                    }
                    _ => self.issue = Some(WifiListenerIssue::BindFailed),
                }
            } else {
                request_issue = Some(WifiListenerIssue::AddressUnavailable);
            }
        }
        self.owner_reply(&eligible, request_issue)
    }

    fn owner_reply(
        &self,
        eligible: &[InterfaceAddress],
        request_issue: Option<WifiListenerIssue>,
    ) -> OwnerEnvelope<WifiOwnerReply> {
        let mut candidates: Vec<_> = eligible
            .iter()
            .filter(|interface| selected_interface(eligible, &interface.selection).is_some())
            .map(|interface| interface.selection.clone())
            .collect();
        candidates.sort_unstable();
        candidates.dedup();
        OwnerEnvelope {
            wifi_owner: WifiOwnerReply {
                candidates,
                endpoint: self.active.as_ref().map(|active| active.endpoint),
                issue: request_issue.or(self.issue),
                #[cfg(any(target_os = "macos", test))]
                pairing_fingerprint: self
                    .active
                    .as_ref()
                    .and_then(|active| active.connections.fingerprint.borrow().clone()),
                #[cfg(not(any(target_os = "macos", test)))]
                pairing_fingerprint: None,
            },
        }
    }

    fn admit_connection<C>(
        &mut self,
        result: io::Result<(C, SocketAddr)>,
        now: Instant,
    ) -> Option<C> {
        match result {
            Ok((connection, peer)) => {
                self.refresh(now);
                let SocketAddr::V4(peer) = peer else {
                    return None;
                };
                self.active
                    .as_ref()
                    .filter(|active| active.interface.contains(*peer.ip()))
                    .map(|_| connection)
            }
            Err(_) => {
                self.active = None;
                self.issue = Some(WifiListenerIssue::ListenerFailed);
                None
            }
        }
    }
}

fn selected_interface<'a>(
    eligible: &'a [InterfaceAddress],
    selection: &WifiAddress,
) -> Option<&'a InterfaceAddress> {
    let mut matching = eligible
        .iter()
        .filter(|entry| &entry.selection == selection);
    let first = matching.next()?;
    matching.all(|entry| entry == first).then_some(first)
}

#[cfg(any(target_os = "macos", test))]
struct Connections {
    tasks: JoinSet<()>,
    pending: Arc<Semaphore>,
    fingerprint: watch::Sender<Option<String>>,
}

#[cfg(any(target_os = "macos", test))]
impl Connections {
    fn new() -> Self {
        Self {
            tasks: JoinSet::new(),
            pending: Arc::new(Semaphore::new(1)),
            fingerprint: watch::channel(None).0,
        }
    }

    fn start<S>(&mut self, stream: S, identity: Arc<StaticIdentity>)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        while self.tasks.try_join_next().is_some() {}
        if self.tasks.len() >= 2 {
            return;
        }
        let pending = self.pending.clone();
        let fingerprint = self.fingerprint.clone();
        self.tasks.spawn(async move {
            let _ = respond(stream, &identity, pending, fingerprint).await;
        });
    }
}

#[cfg(any(target_os = "macos", test))]
struct PendingFingerprint(watch::Sender<Option<String>>);

#[cfg(any(target_os = "macos", test))]
impl Drop for PendingFingerprint {
    fn drop(&mut self) {
        self.0.send_replace(None);
    }
}

#[cfg(any(target_os = "macos", test))]
async fn respond<S: AsyncRead + AsyncWrite + Unpin>(
    stream: S,
    identity: &StaticIdentity,
    pending: Arc<Semaphore>,
    fingerprint: watch::Sender<Option<String>>,
) -> Result<(), WireError> {
    let mut channel = Channel::handshake(stream, Role::Host, identity).await?;
    timeout_at(channel.approval_deadline(), async {
        let Message::PhoneHello(_) = channel.next_pairing_message().await? else {
            return Err(WireError::Message);
        };

        let _permit = pending.try_acquire().map_err(|_| WireError::Closed)?;
        let clear = PendingFingerprint(fingerprint);
        channel.send(Message::HostHello).await?;
        clear.0.send_replace(Some(channel.fingerprint()));
        channel.send(Message::PairingPending).await?;

        if channel.next_pairing_message().await? != Message::PhoneConfirmed {
            return Err(WireError::Message);
        }
        channel.next_pairing_message().await?;
        Err(WireError::Message)
    })
    .await
    .map_err(|_| WireError::Timeout)?
}

#[cfg(target_os = "macos")]
pub(super) use macos::OwnerListener;

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use anyhow::{Context, Result};
    use nix::libc;
    use remote_sessions_protocol::wifi_keystore::{AppleKeyStore, Slot, load_or_create_identity};
    use std::{
        collections::HashMap,
        ffi::{CStr, c_void},
        future::pending,
        mem::size_of_val,
        os::fd::AsRawFd,
        ptr::{null, null_mut},
    };
    use tokio::{
        net::{TcpListener, TcpSocket},
        sync::{mpsc, oneshot},
        task::{JoinHandle, spawn_blocking},
        time::sleep_until,
    };

    type CfRef = *const c_void;

    #[link(name = "SystemConfiguration", kind = "framework")]
    unsafe extern "C" {
        static kSCNetworkInterfaceTypeIEEE80211: CfRef;
        static kSCDynamicStoreDomainState: CfRef;
        static kSCEntNetLink: CfRef;
        static kSCPropNetLinkActive: CfRef;
        fn SCNetworkInterfaceCopyAll() -> CfRef;
        fn SCNetworkInterfaceGetInterfaceType(interface: CfRef) -> CfRef;
        fn SCNetworkInterfaceGetBSDName(interface: CfRef) -> CfRef;
        fn SCDynamicStoreKeyCreateNetworkInterfaceEntity(
            allocator: CfRef,
            domain: CfRef,
            interface: CfRef,
            entity: CfRef,
        ) -> CfRef;
        fn SCDynamicStoreCopyValue(store: CfRef, key: CfRef) -> CfRef;
    }

    #[link(name = "CoreFoundation", kind = "framework")]
    unsafe extern "C" {
        static kCFBooleanTrue: CfRef;
        fn CFArrayGetCount(array: CfRef) -> libc::c_long;
        fn CFArrayGetValueAtIndex(array: CfRef, index: libc::c_long) -> CfRef;
        fn CFDictionaryGetTypeID() -> libc::c_ulong;
        fn CFDictionaryGetValue(dictionary: CfRef, key: CfRef) -> CfRef;
        fn CFGetTypeID(value: CfRef) -> libc::c_ulong;
        fn CFEqual(left: CfRef, right: CfRef) -> u8;
        fn CFRelease(value: CfRef);
        fn CFStringGetCString(
            string: CfRef,
            buffer: *mut libc::c_char,
            size: libc::c_long,
            encoding: u32,
        ) -> u8;
    }

    struct CfOwned(CfRef);

    impl CfOwned {
        fn new(value: CfRef) -> Option<Self> {
            if value.is_null() {
                return None;
            }
            Some(Self(value))
        }
    }

    impl Drop for CfOwned {
        fn drop(&mut self) {
            // @security: CfOwned wraps a non-null result owned via the CF Copy/Create rule.
            unsafe { CFRelease(self.0) };
        }
    }

    fn active_wifi_interfaces() -> HashMap<String, u32> {
        let mut names = HashMap::new();
        // @security: Keep the array alive while borrowing its interfaces and BSD names.
        unsafe {
            let Some(interfaces) = CfOwned::new(SCNetworkInterfaceCopyAll()) else {
                return names;
            };
            for position in 0..CFArrayGetCount(interfaces.0) {
                let interface = CFArrayGetValueAtIndex(interfaces.0, position);
                let kind = SCNetworkInterfaceGetInterfaceType(interface);
                if kind.is_null() || CFEqual(kind, kSCNetworkInterfaceTypeIEEE80211) == 0 {
                    continue;
                }
                let name = SCNetworkInterfaceGetBSDName(interface);
                if name.is_null() || !link_active(name) {
                    continue;
                }
                const CF_STRING_ENCODING_ASCII: u32 = 0x0600;
                let mut buffer = [0; libc::IFNAMSIZ];
                if CFStringGetCString(
                    name,
                    buffer.as_mut_ptr(),
                    buffer.len() as libc::c_long,
                    CF_STRING_ENCODING_ASCII,
                ) == 0
                {
                    continue;
                }
                let index = libc::if_nametoindex(buffer.as_ptr());
                let name = CStr::from_ptr(buffer.as_ptr());
                if index != 0
                    && let Ok(name) = name.to_str()
                {
                    names.insert(name.to_owned(), index);
                }
            }
        }
        names
    }

    fn link_active(name: CfRef) -> bool {
        // @security: The caller holds the borrowed CFString. Check the property type before use.
        unsafe {
            let Some(key) = CfOwned::new(SCDynamicStoreKeyCreateNetworkInterfaceEntity(
                null(),
                kSCDynamicStoreDomainState,
                name,
                kSCEntNetLink,
            )) else {
                return false;
            };
            let Some(link) = CfOwned::new(SCDynamicStoreCopyValue(null(), key.0)) else {
                return false;
            };
            CFGetTypeID(link.0) == CFDictionaryGetTypeID()
                && CFDictionaryGetValue(link.0, kSCPropNetLinkActive) == kCFBooleanTrue
        }
    }

    struct IfAddrs(*mut libc::ifaddrs);

    impl Drop for IfAddrs {
        fn drop(&mut self) {
            // @security: getifaddrs allocated this list, which is owned by this guard.
            unsafe { libc::freeifaddrs(self.0) };
        }
    }

    fn ipv4(address: *const libc::sockaddr, netmask: bool) -> Option<Ipv4Addr> {
        if address.is_null() {
            return None;
        }
        // @security: Darwin may omit trailing zero bytes and the family in a routing netmask.
        // @security: getifaddrs supplies sa_len bytes, with a readable length byte.
        unsafe {
            let length = usize::from((&raw const (*address).sa_len).read());
            let offset = std::mem::offset_of!(libc::sockaddr_in, sin_addr);
            if length <= offset {
                return None;
            }
            let family = i32::from((&raw const (*address).sa_family).read());
            let mut octets = [0; 4];
            if (family != libc::AF_INET && !(netmask && family == libc::AF_UNSPEC))
                || (!netmask && length < offset + octets.len())
            {
                return None;
            }
            let count = (length - offset).min(octets.len());
            std::ptr::copy_nonoverlapping(
                address.cast::<u8>().add(offset),
                octets.as_mut_ptr(),
                count,
            );
            Some(Ipv4Addr::from(octets))
        }
    }

    struct MacWifi;

    impl Platform for MacWifi {
        type Listener = TcpListener;

        fn interfaces(&mut self) -> Vec<InterfaceAddress> {
            let wifi = active_wifi_interfaces();
            let mut candidates = Vec::new();
            if wifi.is_empty() {
                return candidates;
            }
            let mut head = null_mut();
            // @security: head is writable and is dereferenced only after successful enumeration.
            if unsafe { libc::getifaddrs(&mut head) } != 0 || head.is_null() {
                return candidates;
            }
            let addresses = IfAddrs(head);
            let mut cursor = addresses.0;
            // @security: getifaddrs owns a null-terminated list for the lifetime of addresses.
            while let Some(entry) = unsafe { cursor.as_ref() } {
                cursor = entry.ifa_next;
                let up = (libc::IFF_UP | libc::IFF_RUNNING) as libc::c_uint;
                if entry.ifa_flags & up != up || entry.ifa_name.is_null() {
                    continue;
                }
                // @security: getifaddrs supplies a null-terminated name.
                let name = unsafe { CStr::from_ptr(entry.ifa_name) };
                if let Ok(name) = name.to_str()
                    && let Some(&index) = wifi.get(name)
                    && let (Some(address), Some(netmask)) =
                        (ipv4(entry.ifa_addr, false), ipv4(entry.ifa_netmask, true))
                {
                    candidates.push(InterfaceAddress {
                        selection: WifiAddress {
                            interface: name.to_owned(),
                            index,
                            address,
                        },
                        netmask,
                    });
                }
            }
            candidates
        }

        fn bind(
            &mut self,
            interface: &InterfaceAddress,
        ) -> io::Result<(TcpListener, SocketAddrV4)> {
            let socket = TcpSocket::new_v4()?;
            let index = interface.selection.index;
            // @security: IP_BOUND_IF takes a four-byte interface index on this live IPv4 socket.
            let restricted = unsafe {
                libc::setsockopt(
                    socket.as_raw_fd(),
                    libc::IPPROTO_IP,
                    libc::IP_BOUND_IF,
                    (&raw const index).cast(),
                    size_of_val(&index) as libc::socklen_t,
                )
            };
            if restricted != 0 {
                return Err(io::Error::last_os_error());
            }
            socket.bind(SocketAddrV4::new(interface.selection.address, 0).into())?;
            let listener = socket.listen(8)?;
            let SocketAddr::V4(endpoint) = listener.local_addr()? else {
                return Err(io::Error::other("expected an IPv4 listener"));
            };
            Ok((listener, endpoint))
        }
    }

    struct OwnerCall {
        request: OwnerEnvelope<WifiOwnerRequest>,
        reply: oneshot::Sender<OwnerEnvelope<WifiOwnerReply>>,
    }

    #[derive(Clone)]
    pub(crate) struct OwnerHandle(mpsc::Sender<OwnerCall>);

    impl OwnerHandle {
        pub(crate) async fn call(
            &self,
            request: OwnerEnvelope<WifiOwnerRequest>,
        ) -> Result<Vec<u8>> {
            let (reply, result) = oneshot::channel();
            self.0
                .send(OwnerCall { request, reply })
                .await
                .map_err(|_| anyhow::anyhow!("Wi-Fi listener supervisor is unavailable"))?;
            Ok(serde_json::to_vec(
                &result.await.context("Wi-Fi owner action was interrupted")?,
            )?)
        }
    }

    pub(crate) struct OwnerListener {
        sender: OwnerHandle,
        task: JoinHandle<()>,
    }

    impl OwnerListener {
        pub(crate) fn start() -> Self {
            let (sender, receiver) = mpsc::channel(16);
            Self {
                sender: OwnerHandle(sender),
                task: tokio::spawn(supervise(receiver)),
            }
        }

        pub(crate) fn handle(&self) -> OwnerHandle {
            self.sender.clone()
        }

        pub(crate) async fn shutdown(mut self) {
            self.task.abort();
            let _ = (&mut self.task).await;
        }
    }

    impl Drop for OwnerListener {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    async fn supervise(mut requests: mpsc::Receiver<OwnerCall>) {
        let mut supervisor = Supervisor::new(MacWifi);
        let mut identity: Option<Arc<StaticIdentity>> = None;
        loop {
            let active = supervisor.active.as_ref();
            tokio::select! {
                biased;
                call = requests.recv() => {
                    let Some(call) = call else { break };
                    if let WifiOwnerRequest::Enable { selection } = &call.request.wifi_owner
                        && supervisor.active.is_none()
                    {
                        let eligible = supervisor.refresh(Instant::now());
                        if selected_interface(&eligible, selection).is_none() {
                            // @security: End this enable attempt before a later refresh can bind
                            // an interface that was absent when the identity check was reached.
                            let reply = supervisor.owner_reply(
                                &eligible,
                                Some(WifiListenerIssue::AddressUnavailable),
                            );
                            let _ = call.reply.send(reply);
                            continue;
                        }
                        identity = match spawn_blocking(|| {
                            load_or_create_identity(&AppleKeyStore::new()?, Slot::HostStatic)
                        }).await {
                            Ok(Ok(key)) => Some(Arc::new(key)),
                            _ => None,
                        };
                        if identity.is_none() {
                            supervisor.issue = Some(WifiListenerIssue::KeyStoreUnavailable);
                            let status = OwnerEnvelope { wifi_owner: WifiOwnerRequest::Status {} };
                            let _ = call.reply.send(supervisor.handle_owner(status, Instant::now()));
                            continue;
                        }
                    }
                    let _ = call.reply.send(supervisor.handle_owner(call.request, Instant::now()));
                }
                _ = async {
                    match active {
                        Some(active) => sleep_until(active.revalidate_at).await,
                        None => pending().await,
                    }
                } => supervisor.revalidate(Instant::now()),
                accepted = async {
                    match active {
                        Some(active) => active.listener.accept().await,
                        None => pending().await,
                    }
                } => {
                    if let Some(stream) = supervisor.admit_connection(accepted, Instant::now())
                        && let (Some(active), Some(identity)) = (&mut supervisor.active, &identity)
                    {
                        active.connections.start(stream, identity.clone());
                    }
                }
            }
            if supervisor.active.is_none() {
                identity = None;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::RefCell, rc::Rc};

    const PORT: u16 = 49152;

    #[derive(Default)]
    struct Observations {
        binds: Vec<InterfaceAddress>,
        closes: Vec<&'static str>,
    }

    struct FakeSocket {
        name: &'static str,
        observations: Rc<RefCell<Observations>>,
    }

    impl FakeSocket {
        fn accept(&self, name: &'static str, peer: Ipv4Addr) -> (Self, SocketAddr) {
            let connection = Self {
                name,
                observations: self.observations.clone(),
            };
            (connection, SocketAddr::from((peer, 55000)))
        }
    }

    impl Drop for FakeSocket {
        fn drop(&mut self) {
            self.observations.borrow_mut().closes.push(self.name);
        }
    }

    struct FakePlatform {
        interfaces: Vec<InterfaceAddress>,
        observations: Rc<RefCell<Observations>>,
        fail_bind: bool,
    }

    impl Platform for FakePlatform {
        type Listener = FakeSocket;

        fn interfaces(&mut self) -> Vec<InterfaceAddress> {
            self.interfaces.clone()
        }

        fn bind(&mut self, interface: &InterfaceAddress) -> io::Result<(FakeSocket, SocketAddrV4)> {
            self.observations.borrow_mut().binds.push(interface.clone());
            if self.fail_bind {
                return Err(io::Error::other("bind failed"));
            }
            Ok((
                self.socket("listener"),
                SocketAddrV4::new(interface.selection.address, PORT),
            ))
        }
    }

    impl FakePlatform {
        fn socket(&self, name: &'static str) -> FakeSocket {
            FakeSocket {
                name,
                observations: self.observations.clone(),
            }
        }
    }

    fn fixture() -> (Supervisor<FakePlatform>, WifiAddress) {
        let selection = WifiAddress {
            interface: "en1".into(),
            index: 8,
            address: Ipv4Addr::new(192, 168, 42, 18),
        };
        let platform = FakePlatform {
            interfaces: vec![InterfaceAddress {
                selection: selection.clone(),
                netmask: Ipv4Addr::new(255, 255, 255, 0),
            }],
            observations: Rc::default(),
            fail_bind: false,
        };
        (Supervisor::new(platform), selection)
    }

    fn owner(
        supervisor: &mut Supervisor<FakePlatform>,
        request: WifiOwnerRequest,
        now: Instant,
    ) -> WifiOwnerReply {
        let frame = serde_json::to_vec(&OwnerEnvelope {
            wifi_owner: request,
        })
        .unwrap();
        supervisor
            .handle_owner(serde_json::from_slice(&frame).unwrap(), now)
            .wifi_owner
    }

    #[tokio::test]
    async fn w4_native_encrypted_connection() {
        use remote_sessions_core::wifi::{ConnectionState, PhoneConnection};
        use remote_sessions_protocol::wifi_keystore::{
            Add, KeyStore, KeyStoreError, KeyValue, Slot, load_or_create_identity,
        };
        use tokio::{io::duplex, time::timeout};

        struct FixtureIdentity(Slot, u8);
        impl KeyStore for FixtureIdentity {
            fn read(&self, slot: Slot) -> Result<Option<KeyValue>, KeyStoreError> {
                Ok((slot == self.0).then(|| KeyValue::new([self.1; 32])))
            }

            fn add(&self, _: Slot, _: &KeyValue) -> Result<Add, KeyStoreError> {
                panic!("fixture keys are preloaded")
            }
        }

        let (mut supervisor, selection) = fixture();
        let now = Instant::now();
        assert!(
            owner(&mut supervisor, WifiOwnerRequest::Enable { selection }, now)
                .endpoint
                .is_some()
        );
        let keys = FixtureIdentity(Slot::HostStatic, 1);
        let identity = Arc::new(load_or_create_identity(&keys, Slot::HostStatic).unwrap());
        let peer = SocketAddr::new(Ipv4Addr::new(192, 168, 42, 2).into(), PORT);
        let (phone_stream, host_stream) = duplex(256);
        let admitted = supervisor
            .admit_connection(Ok((host_stream, peer)), now)
            .unwrap();
        supervisor
            .active
            .as_mut()
            .unwrap()
            .connections
            .start(admitted, identity.clone());

        let phone =
            PhoneConnection::over_test_stream(phone_stream, FixtureIdentity(Slot::PhoneStatic, 2));
        let mut state = phone.subscribe();
        let fingerprint = timeout(Duration::from_secs(2), async {
            let state = state
                .wait_for(|state| !matches!(state, ConnectionState::Connecting))
                .await
                .unwrap();
            let ConnectionState::PairingPending { fingerprint } = &*state else {
                panic!("expected only pairing status, got {state:?}");
            };
            fingerprint.clone()
        })
        .await
        .unwrap();
        assert_eq!(
            owner(&mut supervisor, WifiOwnerRequest::Status {}, now).pairing_fingerprint,
            Some(fingerprint),
        );

        let (other_phone, other_host) = duplex(256);
        supervisor
            .active
            .as_mut()
            .unwrap()
            .connections
            .start(other_host, identity);
        let other =
            PhoneConnection::over_test_stream(other_phone, FixtureIdentity(Slot::PhoneStatic, 3));
        let mut other_state = other.subscribe();
        let other_state = timeout(
            Duration::from_secs(2),
            other_state.wait_for(|state| !matches!(state, ConnectionState::Connecting)),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(*other_state, ConnectionState::Reconnect);
        assert!(matches!(
            phone.status(),
            ConnectionState::PairingPending { .. }
        ));

        let disabled = owner(&mut supervisor, WifiOwnerRequest::Disable {}, now);
        assert!(disabled.endpoint.is_none());
        assert!(disabled.pairing_fingerprint.is_none());
        let disconnected = timeout(
            Duration::from_secs(2),
            state.wait_for(|state| !matches!(state, ConnectionState::PairingPending { .. })),
        )
        .await
        .unwrap()
        .unwrap();
        assert_eq!(*disconnected, ConnectionState::Reconnect);
    }

    #[test]
    fn w4_listener_owner_round_trip() {
        let (mut supervisor, selection) = fixture();
        let now = Instant::now();
        let observations = supervisor.platform.observations.clone();
        let selected_interface = supervisor.platform.interfaces[0].clone();
        let alternate = WifiAddress {
            interface: "en0".into(),
            index: selection.index + 1,
            ..selection.clone()
        };
        supervisor.platform.interfaces.push(InterfaceAddress {
            selection: alternate.clone(),
            netmask: selected_interface.netmask,
        });
        let status = owner(&mut supervisor, WifiOwnerRequest::Status {}, now);
        assert_eq!(status.candidates, [alternate.clone(), selection.clone()]);
        assert_eq!(status.endpoint, None);
        assert_eq!(status.issue, None);
        assert!(observations.borrow().binds.is_empty());

        for _ in 0..2 {
            let status = owner(
                &mut supervisor,
                WifiOwnerRequest::Enable {
                    selection: selection.clone(),
                },
                now,
            );
            assert_eq!(
                status.endpoint,
                Some(SocketAddrV4::new(selection.address, PORT))
            );
            assert_eq!(status.issue, None);
        }
        let status = owner(
            &mut supervisor,
            WifiOwnerRequest::Enable {
                selection: alternate,
            },
            now,
        );
        assert_eq!(
            status.endpoint,
            Some(SocketAddrV4::new(selection.address, PORT))
        );
        assert_eq!(status.issue, Some(WifiListenerIssue::AlreadyEnabled));
        assert_eq!(observations.borrow().binds, [selected_interface]);
        assert!(observations.borrow().closes.is_empty());

        let status = owner(&mut supervisor, WifiOwnerRequest::Disable {}, now);
        assert_eq!(status.endpoint, None);
        assert_eq!(status.issue, None);
        assert_eq!(observations.borrow().closes, ["listener"]);
        assert!(supervisor.active.is_none());
    }

    #[test]
    fn w4_listener_interface_and_shutdown() {
        let (mut supervisor, selection) = fixture();
        let now = Instant::now();
        let observations = supervisor.platform.observations.clone();
        let netmask = supervisor.platform.interfaces[0].netmask;
        for (address, netmask) in [
            (Ipv4Addr::UNSPECIFIED, netmask),
            (Ipv4Addr::new(203, 0, 113, 18), netmask),
            (Ipv4Addr::new(192, 168, 42, 255), netmask),
            (
                Ipv4Addr::new(192, 168, 42, 20),
                Ipv4Addr::new(255, 0, 255, 0),
            ),
        ] {
            let unavailable = WifiAddress {
                address,
                ..selection.clone()
            };
            supervisor.platform.interfaces.push(InterfaceAddress {
                selection: unavailable.clone(),
                netmask,
            });
            let status = owner(
                &mut supervisor,
                WifiOwnerRequest::Enable {
                    selection: unavailable,
                },
                now,
            );
            assert_eq!(
                status.candidates.as_slice(),
                std::slice::from_ref(&selection)
            );
            assert_eq!(status.issue, Some(WifiListenerIssue::AddressUnavailable));
            assert_eq!(status.endpoint, None);
            supervisor.platform.interfaces.pop();
        }
        let status = owner(
            &mut supervisor,
            WifiOwnerRequest::Enable {
                selection: WifiAddress {
                    index: selection.index + 1,
                    ..selection.clone()
                },
            },
            now,
        );
        assert_eq!(status.issue, Some(WifiListenerIssue::AddressUnavailable));
        assert_eq!(status.endpoint, None);
        assert!(observations.borrow().binds.is_empty());

        supervisor.platform.fail_bind = true;
        let enable = || WifiOwnerRequest::Enable {
            selection: selection.clone(),
        };
        let status = owner(&mut supervisor, enable(), now);
        assert_eq!(status.issue, Some(WifiListenerIssue::BindFailed));
        assert_eq!(status.endpoint, None);
        supervisor.platform.fail_bind = false;
        assert!(owner(&mut supervisor, enable(), now).endpoint.is_some());

        let listener = &supervisor.active.as_ref().unwrap().listener;
        let off_link = listener.accept("off-link", Ipv4Addr::new(192, 168, 43, 2));
        let peer = Ipv4Addr::new(192, 168, 42, 2);
        let on_link = listener.accept("on-link", peer);
        assert!(supervisor.admit_connection(Ok(off_link), now).is_none());
        let admitted = supervisor.admit_connection(Ok(on_link), now).unwrap();
        assert_eq!(observations.borrow().closes, ["off-link"]);
        drop(admitted);

        let interface = supervisor.platform.interfaces.pop().unwrap();
        supervisor.revalidate(now + REVALIDATE_INTERVAL);
        assert!(supervisor.active.is_none());
        assert_eq!(
            observations.borrow().closes,
            ["off-link", "on-link", "listener"]
        );
        let status = owner(
            &mut supervisor,
            WifiOwnerRequest::Status {},
            now + REVALIDATE_INTERVAL,
        );
        assert_eq!(status.issue, Some(WifiListenerIssue::InterfaceLost));
        assert_eq!(status.endpoint, None);
        assert!(status.candidates.is_empty());

        supervisor.platform.interfaces.push(interface);
        let restored_at = now + 2 * REVALIDATE_INTERVAL;
        let status = owner(&mut supervisor, WifiOwnerRequest::Status {}, restored_at);
        assert_eq!(status.endpoint, None);
        assert!(
            owner(&mut supervisor, enable(), restored_at)
                .endpoint
                .is_some()
        );
        supervisor.platform.interfaces[0].selection.index += 1;
        let stale = supervisor
            .active
            .as_ref()
            .unwrap()
            .listener
            .accept("stale", peer);
        assert!(
            supervisor
                .admit_connection(Ok(stale), restored_at)
                .is_none()
        );
        assert_eq!(
            observations.borrow().closes,
            ["off-link", "on-link", "listener", "listener", "stale"]
        );
        let status = owner(&mut supervisor, WifiOwnerRequest::Disable {}, restored_at);
        assert_eq!(status.endpoint, None);
        assert_eq!(status.issue, None);
    }
}
