use crate::{
    w4_review_gate::{Gate, RuntimeReview, VerifiedGuest},
    wifi_observer::{InstalledObserver, ObserverAuthority, PeerStream, ReadState},
    wifi_pairing::{Pairing, PairingCatalogStatus, PairingStatus, respond_observer},
};
use remote_sessions_protocol::wifi_keystore::StaticIdentity;
use serde::{Deserialize, Serialize};
use std::{
    future::{Future, pending},
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    pin::Pin,
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::Duration,
};
use tokio::{
    sync::{Notify, Semaphore, mpsc, oneshot},
    task::{JoinHandle, JoinSet},
    time::{Instant, sleep_until},
};
use uuid::Uuid;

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
    Approve { handle: Uuid, fingerprint: String },
    Deny { handle: Uuid, fingerprint: String },
    Revoke { device_id: Uuid },
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WifiOwnerGeneration {
    instance: Uuid,
    revision: u64,
}

impl WifiOwnerGeneration {
    fn new(instance: Uuid, local_revision: u64, guard_retirements: u64) -> Self {
        Self {
            instance,
            // @contract: Disable, listener failure and guard retirement advance the owner revision.
            revision: local_revision + guard_retirements,
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
struct ListenerClosure {
    listener_generation: WifiOwnerGeneration,
    closed_generation: WifiOwnerGeneration,
}

struct DisabledListener {
    closure: ListenerClosure,
    guard_retirements: u64,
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
    PairingUnavailable,
    PairingNotPending,
    PhoneNotConfirmed,
    PhoneNotPaired,
}

#[derive(Debug, Deserialize, Serialize)]
pub struct WifiOwnerReply {
    pub candidates: Vec<WifiAddress>,
    pub endpoint: Option<SocketAddrV4>,
    pub issue: Option<WifiListenerIssue>,
    pub owner_generation: WifiOwnerGeneration,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    listener_closure: Option<ListenerClosure>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_fingerprint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pairing_handle: Option<Uuid>,
    #[serde(default)]
    pub pairing_phone_confirmed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub paired_phone: Option<Uuid>,
    #[serde(default)]
    pub pairing_unconfirmed: bool,
    #[serde(default)]
    pairing_catalog_confirmed: bool,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OwnerEnvelope<T> {
    pub wifi_owner: T,
}

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub(super) struct OwnerRequestEnvelope {
    pub wifi_owner: WifiOwnerRequest,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner_generation: Option<WifiOwnerGeneration>,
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
    type Stream: PeerStream;

    fn interfaces(&mut self) -> Vec<InterfaceAddress>;
    fn bind(&mut self, interface: &InterfaceAddress) -> io::Result<(Self::Listener, SocketAddrV4)>;
    fn accept(
        listener: &Self::Listener,
    ) -> impl Future<Output = io::Result<(Self::Stream, SocketAddr)>> + Send;
}

struct Generation<L> {
    interface: InterfaceAddress,
    endpoint: SocketAddrV4,
    connections: Connections,
    listener: L,
    revalidate_at: Instant,
}

#[derive(Default)]
enum DisableIngressState {
    #[default]
    Starting,
    #[cfg(target_os = "macos")]
    Bound(Arc<crate::WifiDisableEndpoint>),
    #[cfg(test)]
    Fixture,
    Failed,
}

impl DisableIngressState {
    fn is_live(&self) -> bool {
        match self {
            #[cfg(target_os = "macos")]
            Self::Bound(_) => true,
            #[cfg(test)]
            Self::Fixture => true,
            Self::Starting | Self::Failed => false,
        }
    }
}

#[derive(Default)]
struct DisableIngress {
    state: Mutex<DisableIngressState>,
    revision: AtomicU64,
    lost: Notify,
}

impl DisableIngress {
    fn open(&self, ingress: DisableIngressState) {
        let mut state = self.state.lock().unwrap();
        if matches!(*state, DisableIngressState::Starting) {
            *state = ingress;
        }
    }

    fn checked_state(&self) -> MutexGuard<'_, DisableIngressState> {
        self.check_endpoint(self.state.lock().unwrap())
    }

    fn check_endpoint<'a>(
        &self,
        state: MutexGuard<'a, DisableIngressState>,
    ) -> MutexGuard<'a, DisableIngressState> {
        #[cfg(target_os = "macos")]
        let mut state = state;
        #[cfg(target_os = "macos")]
        if let DisableIngressState::Bound(endpoint) = &*state
            && endpoint.check().is_err()
        {
            self.fail_locked(&mut state);
        }
        state
    }

    fn live(&self) -> Option<MutexGuard<'_, DisableIngressState>> {
        let state = self.checked_state();
        state.is_live().then_some(state)
    }

    fn issue(&self) -> Option<WifiListenerIssue> {
        matches!(*self.state.lock().unwrap(), DisableIngressState::Failed)
            .then_some(WifiListenerIssue::ListenerFailed)
    }

    fn revision(&self) -> u64 {
        self.revision.load(Ordering::Acquire)
    }

    fn advance_revision(&self) {
        self.revision.fetch_add(1, Ordering::AcqRel);
    }

    fn fail(&self) {
        self.fail_locked(&mut self.state.lock().unwrap());
    }

    fn fail_locked(&self, state: &mut DisableIngressState) {
        if !matches!(*state, DisableIngressState::Failed) {
            *state = DisableIngressState::Failed;
            self.advance_revision();
            self.lost.notify_one();
        }
    }
}

struct Supervisor<P: Platform> {
    platform: P,
    pairing: Arc<Pairing>,
    observer: Option<InstalledObserver>,
    active: Option<Generation<P::Listener>>,
    last_candidates: Vec<WifiAddress>,
    issue: Option<WifiListenerIssue>,
    review: Option<Arc<Gate>>,
    owner_instance: Uuid,
    disabled_listener: Option<DisabledListener>,
    disable_ingress: Arc<DisableIngress>,
    listener_retirements: Arc<AtomicU64>,
    pairing_worker: Arc<tokio::sync::Mutex<()>>,
    pairing_cleanup: Option<JoinHandle<()>>,
    #[cfg(all(test, target_os = "macos"))]
    revocation_observations: Option<mpsc::UnboundedSender<RevocationObservation>>,
}

type OwnerReply = oneshot::Sender<OwnerEnvelope<WifiOwnerReply>>;

struct OwnerCall {
    request: WifiOwnerRequest,
    listener: Option<ListenerControl>,
    disable_revision: u64,
    reply: OwnerReply,
}

#[derive(Clone)]
pub(crate) struct OwnerHandle {
    ordinary: mpsc::Sender<OwnerCall>,
    status: mpsc::Sender<OwnerCall>,
    disable: mpsc::Sender<OwnerReply>,
    disable_ingress: Arc<DisableIngress>,
    listener_retirements: Arc<AtomicU64>,
    review: Option<Arc<Gate>>,
    instance: Uuid,
}

impl OwnerHandle {
    #[cfg(target_os = "macos")]
    pub(super) fn open_disable_ingress(&self, endpoint: Arc<crate::WifiDisableEndpoint>) {
        self.disable_ingress
            .open(DisableIngressState::Bound(endpoint));
        drop(self.disable_ingress.live());
    }

    #[cfg(target_os = "macos")]
    pub(super) fn lose_disable_ingress(&self) {
        self.disable_ingress.fail();
    }

    pub(super) fn disable_revision(&self) -> u64 {
        self.disable_ingress.revision()
    }

    pub(crate) async fn call(
        &self,
        request: OwnerRequestEnvelope,
        disable_revision: u64,
    ) -> anyhow::Result<Vec<u8>> {
        use anyhow::Context;

        let listener_retirements = self.listener_retirements.load(Ordering::Acquire);
        let guard_retirements = if matches!(request.wifi_owner, WifiOwnerRequest::Enable { .. }) {
            anyhow::ensure!(
                self.disable_ingress.live().is_some(),
                "Wi-Fi owner action was interrupted"
            );
            let current_retirements = self.review.as_deref().map_or(0, Gate::retirements);
            // @invariant: Carry the retirement counts validated against the owner token to bind.
            request
                .owner_generation
                .filter(|generation| generation.instance == self.instance)
                .and_then(|generation| {
                    generation
                        .revision
                        .checked_sub(disable_revision + listener_retirements)
                })
                .filter(|&retirements| {
                    disable_revision == self.disable_revision()
                        && retirements == current_retirements
                })
                .context("Wi-Fi owner action was interrupted")?
        } else {
            0
        };
        let result = self
            .submit_at_revision(
                request.wifi_owner,
                disable_revision,
                listener_retirements,
                guard_retirements,
            )
            .await
            .context("Wi-Fi listener supervisor is unavailable")?;
        Ok(serde_json::to_vec(
            &result.await.context("Wi-Fi owner action was interrupted")?,
        )?)
    }

    #[cfg(test)]
    async fn submit(
        &self,
        request: WifiOwnerRequest,
    ) -> Option<oneshot::Receiver<OwnerEnvelope<WifiOwnerReply>>> {
        let guard_retirements = self.review.as_deref().map_or(0, Gate::retirements);
        self.submit_at_revision(
            request,
            self.disable_revision(),
            self.listener_retirements.load(Ordering::Acquire),
            guard_retirements,
        )
        .await
    }

    async fn submit_at_revision(
        &self,
        request: WifiOwnerRequest,
        disable_revision: u64,
        listener_retirements: u64,
        guard_retirements: u64,
    ) -> Option<oneshot::Receiver<OwnerEnvelope<WifiOwnerReply>>> {
        let (reply, result) = oneshot::channel();
        if matches!(request, WifiOwnerRequest::Disable {}) {
            self.disable.send(reply).await.ok()?;
        } else {
            let listener = matches!(request, WifiOwnerRequest::Enable { .. }).then(|| {
                ListenerControl::for_enable(
                    self.review.clone(),
                    listener_retirements,
                    guard_retirements,
                    self.disable_ingress.clone(),
                )
            });
            let queue = if matches!(request, WifiOwnerRequest::Status {}) {
                &self.status
            } else {
                &self.ordinary
            };
            queue
                .send(OwnerCall {
                    request,
                    listener,
                    disable_revision,
                    reply,
                })
                .await
                .ok()?;
        }
        Some(result)
    }
}

struct OwnerRequests {
    ordinary: mpsc::Receiver<OwnerCall>,
    status: mpsc::Receiver<OwnerCall>,
    disable: mpsc::Receiver<OwnerReply>,
}

fn owner_channel<P: Platform>(
    capacity: usize,
    supervisor: &Supervisor<P>,
) -> (OwnerHandle, OwnerRequests) {
    let (ordinary, ordinary_requests) = mpsc::channel(capacity);
    let (status, status_requests) = mpsc::channel(capacity);
    let (disable, disable_requests) = mpsc::channel(1);
    (
        OwnerHandle {
            ordinary,
            status,
            disable,
            disable_ingress: supervisor.disable_ingress.clone(),
            listener_retirements: supervisor.listener_retirements.clone(),
            review: supervisor.review.clone(),
            instance: supervisor.owner_instance,
        },
        OwnerRequests {
            ordinary: ordinary_requests,
            status: status_requests,
            disable: disable_requests,
        },
    )
}

#[derive(Default)]
struct OwnerOutcome {
    issue: Option<WifiListenerIssue>,
    revocation: Option<Result<Uuid, WifiListenerIssue>>,
    had_listener: bool,
}

#[derive(Debug, Eq, PartialEq, Serialize)]
struct RevocationObservation {
    approved_phone_id: String,
    disposition: &'static str,
    owner_generation: WifiOwnerGeneration,
    listener_closure: ListenerClosure,
}

impl RevocationObservation {
    fn emit(&self) {
        #[cfg(target_os = "macos")]
        {
            let event = serde_json::to_string(self).expect("fixed revocation observation fields");
            let message = std::ffi::CString::new(format!("Wi-Fi trial native revocation {event}"))
                .expect("revocation evidence contains only fixed fields");
            unsafe {
                nix::libc::syslog(nix::libc::LOG_NOTICE, c"%s".as_ptr(), message.as_ptr());
            }
        }
    }
}

impl<P: Platform> Supervisor<P> {
    fn new(platform: P, pairing: Arc<Pairing>) -> Self {
        Self {
            platform,
            pairing,
            observer: None,
            active: None,
            last_candidates: Vec::new(),
            issue: None,
            review: None,
            owner_instance: Uuid::new_v4(),
            disabled_listener: None,
            disable_ingress: Arc::default(),
            listener_retirements: Arc::new(AtomicU64::new(0)),
            pairing_worker: Arc::default(),
            pairing_cleanup: None,
            #[cfg(all(test, target_os = "macos"))]
            revocation_observations: None,
        }
    }

    fn listener_retirements(&self) -> u64 {
        self.listener_retirements.load(Ordering::Acquire)
    }

    fn owner_generation(&self) -> WifiOwnerGeneration {
        // @invariant: An endpoint is reported with the guard retirement count that admitted it.
        let guard_retirements = match &self.active {
            Some(active) => active.connections.control.guard_retirements_at_enable(),
            None => self.review.as_deref().map_or(0, Gate::retirements),
        };
        WifiOwnerGeneration::new(
            self.owner_instance,
            self.disable_ingress.revision() + self.listener_retirements(),
            guard_retirements,
        )
    }

    fn retire_review(&mut self) {
        if let Some(active) = &self.active
            && !active.connections.control.listening.current()
        {
            self.close_active();
            // @invariant: Preserve a previously recorded interface retirement reason through
            // delayed owner settlement; pairing review must not downgrade InterfaceLost.
            if self.issue != Some(WifiListenerIssue::InterfaceLost) {
                self.issue = Some(
                    self.disable_ingress
                        .issue()
                        .unwrap_or(WifiListenerIssue::PairingUnavailable),
                );
            }
        }
    }

    fn close_active(&mut self) {
        if let Some(Generation {
            mut connections,
            listener,
            ..
        }) = self.active.take()
        {
            connections.stop();
            drop(listener);
            let pairing = connections.pairing.clone();
            let control = connections.control.clone();
            let worker = self.pairing_worker.clone();
            self.pairing_cleanup = Some(tokio::spawn(async move {
                let _ =
                    run_pairing_blocking(worker, move || pairing.close_generation(&control)).await;
            }));
        }
    }

    fn retire_listener(&mut self, issue: WifiListenerIssue) {
        if self.active.is_some() {
            self.listener_retirements.fetch_add(1, Ordering::Release);
            self.close_active();
        }
        self.issue = Some(issue);
    }

    fn refresh(&mut self, now: Instant) -> Vec<InterfaceAddress> {
        let mut eligible = self.platform.interfaces();
        eligible.retain(InterfaceAddress::eligible);
        self.last_candidates.clear();
        self.last_candidates.extend(
            eligible
                .iter()
                .filter(|interface| selected_interface(&eligible, &interface.selection).is_some())
                .map(|interface| interface.selection.clone()),
        );
        self.last_candidates.sort_unstable();
        self.last_candidates.dedup();
        if let Some(active) = &mut self.active {
            if selected_interface(&eligible, &active.interface.selection) == Some(&active.interface)
            {
                active.revalidate_at = now + REVALIDATE_INTERVAL;
            } else {
                self.retire_listener(WifiListenerIssue::InterfaceLost);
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

    fn disable(&mut self) -> OwnerEnvelope<WifiOwnerReply> {
        let listener = self.active.as_ref().map(|active| {
            (
                self.owner_generation(),
                active.connections.control.guard_retirements_at_enable(),
            )
        });
        self.close_active();
        let ingress = self.disable_ingress.checked_state();
        self.issue = matches!(*ingress, DisableIngressState::Failed)
            .then_some(WifiListenerIssue::ListenerFailed);
        self.disable_ingress.advance_revision();
        let owner_generation = self.owner_generation();
        if let Some((listener_generation, guard_retirements)) = listener {
            self.disabled_listener = ingress.is_live().then_some(DisabledListener {
                closure: ListenerClosure {
                    listener_generation,
                    closed_generation: owner_generation,
                },
                guard_retirements,
            });
        }
        OwnerEnvelope {
            wifi_owner: WifiOwnerReply {
                candidates: self.last_candidates.clone(),
                endpoint: None,
                issue: self.issue,
                owner_generation,
                listener_closure: self.listener_closure().filter(|_| ingress.is_live()),
                pairing_fingerprint: None,
                pairing_handle: None,
                pairing_phone_confirmed: false,
                paired_phone: None,
                pairing_unconfirmed: false,
                pairing_catalog_confirmed: false,
            },
        }
    }

    fn listener_closure(&self) -> Option<ListenerClosure> {
        let disabled = self.disabled_listener.as_ref()?;
        let guard_retirements = self.review.as_deref().map_or(0, Gate::retirements);
        (guard_retirements == disabled.guard_retirements).then_some(disabled.closure)
    }

    fn enable(
        &mut self,
        selection: &WifiAddress,
        control: ListenerControl,
        now: Instant,
    ) -> Option<OwnerOutcome> {
        drop(self.disable_ingress.live()?);
        self.retire_review();
        let was_active = self.active.is_some();
        let eligible = self.refresh(now);
        let mut request_issue = None;
        if let Some(active) = &self.active {
            if control.guard_retirements_at_enable()
                != active.connections.control.guard_retirements_at_enable()
            {
                request_issue = Some(WifiListenerIssue::PairingUnavailable);
            } else if selection != &active.interface.selection {
                request_issue = Some(WifiListenerIssue::AlreadyEnabled);
            }
        } else if was_active {
            request_issue = Some(WifiListenerIssue::InterfaceLost);
        } else if let Some(interface) = selected_interface(&eligible, selection) {
            // @invariant: Recheck listener authority after identity loading and before bind.
            if control.listener_retirements != self.listener_retirements() {
                return None;
            }
            // @invariant: Serialize the final bind and publication with loss of priority Disable.
            let admission = &control.listening;
            let ingress = admission.submission_endpoint(self.disable_ingress.state.lock().unwrap());
            if !ingress.is_live() {
                return None;
            }
            match admission.with_current_review(now, || self.platform.bind(interface)) {
                Some(Ok((listener, endpoint)))
                    if *endpoint.ip() == selection.address && endpoint.port() != 0 =>
                {
                    let control = Arc::new(control);
                    let observer = self
                        .observer
                        .clone()
                        .map(|observer| observer.with_listener_control(control.clone()));
                    self.active = Some(Generation {
                        interface: interface.clone(),
                        endpoint,
                        connections: Connections::new(self.pairing.clone(), control, observer),
                        listener,
                        revalidate_at: now + REVALIDATE_INTERVAL,
                    });
                    self.disabled_listener = None;
                    self.issue = None;
                }
                None => request_issue = Some(WifiListenerIssue::PairingUnavailable),
                _ => self.issue = Some(WifiListenerIssue::BindFailed),
            }
        } else {
            request_issue = Some(WifiListenerIssue::AddressUnavailable);
        }
        Some(OwnerOutcome {
            issue: request_issue,
            had_listener: was_active || self.active.is_some(),
            ..OwnerOutcome::default()
        })
    }

    fn pairing_work(
        &mut self,
        request: WifiOwnerRequest,
        now: Instant,
    ) -> impl Future<Output = (OwnerOutcome, PairingCatalogStatus)> + use<P> {
        self.retire_review();
        let had_listener = self.active.is_some();
        self.refresh(now);
        let pairing = self.pairing.clone();
        let worker = self.pairing_worker.clone();
        let review = self
            .review
            .clone()
            .filter(|_| self.listener_closure().is_some());
        let control = self
            .active
            .as_ref()
            .map(|active| active.connections.control.clone());
        async move {
            let mut revocation = None;
            let approve = matches!(request, WifiOwnerRequest::Approve { .. });
            let outcome = match request {
                WifiOwnerRequest::Approve {
                    handle,
                    fingerprint,
                }
                | WifiOwnerRequest::Deny {
                    handle,
                    fingerprint,
                } => {
                    let pairing = pairing.clone();
                    run_pairing_blocking(worker, move || {
                        if control
                            .as_ref()
                            .is_some_and(|control| !control.listening.current())
                        {
                            return Err(WifiListenerIssue::PairingNotPending);
                        }
                        pairing.decide(handle, &fingerprint, approve)
                    })
                    .await
                    .unwrap_or(Err(WifiListenerIssue::PairingUnavailable))
                }
                WifiOwnerRequest::Revoke { device_id } => {
                    let _fence = match &control {
                        Some(control) => Some(control.revocation.write().await),
                        None => None,
                    };
                    revocation = Some(pairing.revoke(device_id).await);
                    Ok(())
                }
                _ => unreachable!("only pairing actions use the catalog work path"),
            };
            let catalog = pairing.catalog_status().await;
            if revocation.is_some()
                && let Some(review) = review
            {
                review.verify_guest().await;
            }
            (
                OwnerOutcome {
                    issue: outcome.err(),
                    revocation,
                    had_listener,
                },
                catalog,
            )
        }
    }

    fn finish_owner(
        &mut self,
        outcome: OwnerOutcome,
        pairing_catalog: Option<PairingCatalogStatus>,
        pairing: Option<(Arc<ListenerControl>, PairingStatus)>,
        now: Instant,
    ) -> OwnerEnvelope<WifiOwnerReply> {
        self.retire_review();
        self.refresh(now);
        if let Some(review) = &self.review
            && self.listener_closure().is_some()
        {
            review.current_retirements(now);
        }
        let ingress = self.disable_ingress.checked_state();
        let active = self.active.as_ref().filter(|_| ingress.is_live());
        let pairing = pairing
            .filter(|(control, _)| {
                active.is_some_and(|active| Arc::ptr_eq(control, &active.connections.control))
            })
            .map(|(_, pairing)| pairing)
            .unwrap_or_default();
        let listener_issue = if matches!(*ingress, DisableIngressState::Failed) {
            Some(WifiListenerIssue::ListenerFailed)
        } else if outcome.had_listener && self.issue == Some(WifiListenerIssue::InterfaceLost) {
            self.issue
        } else {
            outcome.issue.or(self.issue)
        };
        let revoke_issue = outcome.revocation.and_then(Result::err);
        let paired_phone =
            pairing_catalog.and_then(|catalog| self.pairing.current_catalog_phone(catalog));
        let pairing_catalog_confirmed = matches!(paired_phone, Some(Ok(_)));
        let paired_phone = paired_phone.unwrap_or(Ok(None));
        let pairing_unconfirmed =
            revoke_issue.is_some() || (paired_phone.is_err() && outcome.revocation.is_none());
        let issue = match (revoke_issue, listener_issue) {
            // @contract: A durable-store failure must not hide a concurrent listener retirement;
            // preserve semantic PhoneNotPaired errors for a completed revoke lookup.
            (
                Some(WifiListenerIssue::PairingUnavailable),
                Some(WifiListenerIssue::InterfaceLost),
            ) => Some(WifiListenerIssue::InterfaceLost),
            (revoke_issue, listener_issue) => revoke_issue
                .or(listener_issue)
                .or_else(|| paired_phone.as_ref().err().copied()),
        };
        OwnerEnvelope {
            wifi_owner: WifiOwnerReply {
                candidates: self.last_candidates.clone(),
                endpoint: active.map(|active| active.endpoint),
                issue,
                owner_generation: self.owner_generation(),
                listener_closure: self.listener_closure().filter(|_| ingress.is_live()),
                pairing_fingerprint: pairing.fingerprint,
                pairing_handle: pairing.handle,
                pairing_phone_confirmed: pairing.phone_confirmed,
                paired_phone: paired_phone.ok().flatten(),
                // @contract: Keep a failed/unconfirmed pairing lookup visible to
                // the owner UI; a missing UUID is not proof that the phone was
                // successfully revoked.
                pairing_unconfirmed,
                pairing_catalog_confirmed,
            },
        }
    }

    fn revocation_observation(
        &self,
        confirmed: Option<Uuid>,
        reply: &WifiOwnerReply,
    ) -> Option<RevocationObservation> {
        let peer = confirmed?;
        let listener_closure = reply.listener_closure?;
        (self.listener_closure() == Some(listener_closure)
            && self.active.is_none()
            && self.owner_generation() == reply.owner_generation
            && reply.endpoint.is_none()
            && reply.issue.is_none()
            && reply.paired_phone.is_none()
            && reply.pairing_catalog_confirmed
            && !reply.pairing_unconfirmed)
            .then(|| RevocationObservation {
                approved_phone_id: peer.simple().to_string(),
                disposition: "revoked",
                owner_generation: listener_closure.closed_generation,
                listener_closure,
            })
    }

    fn reply_at_revision(
        &mut self,
        pending: PendingOwnerReply,
        pairing_catalog: Option<PairingCatalogStatus>,
        pairing: Option<(Arc<ListenerControl>, PairingStatus)>,
        now: Instant,
    ) {
        let PendingOwnerReply {
            revision,
            reply,
            outcome,
            revocation_closure,
            ..
        } = pending;
        let confirmed = outcome.revocation.and_then(Result::ok);
        let response = self.finish_owner(outcome, pairing_catalog, pairing, now);
        let _ingress = self.disable_ingress.checked_state();
        if revision == self.disable_ingress.revision() {
            if !reply.is_closed()
                && response.wifi_owner.listener_closure == revocation_closure
                && let Some(observation) =
                    self.revocation_observation(confirmed, &response.wifi_owner)
            {
                observation.emit();
                #[cfg(all(test, target_os = "macos"))]
                if let Some(observations) = &self.revocation_observations {
                    let _ = observations.send(observation);
                }
            }
            let _ = reply.send(response);
        }
    }

    fn admit_connection<C>(
        &mut self,
        result: io::Result<(C, SocketAddr)>,
        now: Instant,
    ) -> Option<C> {
        match result {
            Ok((connection, peer)) => {
                self.retire_review();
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
                self.retire_listener(WifiListenerIssue::ListenerFailed);
                None
            }
        }
    }
}

impl<P: Platform> Drop for Supervisor<P> {
    fn drop(&mut self) {
        self.close_active();
    }
}

async fn run_pairing_blocking<T: Send + 'static>(
    worker: Arc<tokio::sync::Mutex<()>>,
    operation: impl FnOnce() -> T + Send + 'static,
) -> Option<T> {
    let permit = worker.lock_owned().await;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        operation()
    })
    .await
    .ok()
}

type PairingRead =
    Pin<Box<dyn Future<Output = Option<(Arc<ListenerControl>, PairingStatus)>> + Send>>;

struct PendingOwnerReply {
    revision: u64,
    reply: OwnerReply,
    outcome: OwnerOutcome,
    revocation_closure: Option<ListenerClosure>,
    pairing: Option<PairingRead>,
    refresh_catalog: bool,
}

impl PendingOwnerReply {
    fn new<P: Platform>(
        supervisor: &Supervisor<P>,
        revision: u64,
        reply: OwnerReply,
        outcome: OwnerOutcome,
        revocation_closure: Option<ListenerClosure>,
        refresh_catalog: bool,
    ) -> Self {
        let pairing = supervisor.active.as_ref().map(|active| {
            let control = active.connections.control.clone();
            let pairing = supervisor.pairing.clone();
            let worker = supervisor.pairing_worker.clone();
            let work: PairingRead = Box::pin(async move {
                run_pairing_blocking(worker, move || {
                    control
                        .listening
                        .current()
                        .then(|| (control, pairing.status()))
                })
                .await
                .flatten()
            });
            work
        });
        Self {
            revision,
            reply,
            outcome,
            revocation_closure,
            pairing,
            refresh_catalog,
        }
    }
}

async fn wait_reply_pairing(
    reply: &mut Option<PendingOwnerReply>,
    active: bool,
) -> Option<(Arc<ListenerControl>, PairingStatus)> {
    let Some(reply) = reply else {
        return pending().await;
    };
    match &mut reply.pairing {
        Some(pairing) if active => pairing.await,
        _ => None,
    }
}

enum OwnerProgress {
    Enable(WifiAddress, ListenerControl, EnableIdentity),
    Settled(OwnerOutcome, PairingCatalogStatus),
}

enum EnableIdentity {
    Existing,
    Loaded(Option<Arc<StaticIdentity>>),
}

type OwnerWork = Pin<Box<dyn Future<Output = OwnerProgress> + Send>>;

struct InFlightOwner {
    disable_revision: u64,
    reply: OwnerReply,
    work: OwnerWork,
    revocation_closure: Option<ListenerClosure>,
}

async fn load_identity_blocking(
    capacity: &'static Semaphore,
    load: impl FnOnce() -> Option<Arc<StaticIdentity>> + Send + 'static,
) -> Option<Arc<StaticIdentity>> {
    let permit = capacity.try_acquire().ok()?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        load()
    })
    .await
    .ok()?
}

async fn supervise<
    P: Platform + 'static,
    L: Future<Output = Option<Arc<StaticIdentity>>> + Send + 'static,
>(
    mut supervisor: Supervisor<P>,
    mut requests: OwnerRequests,
    load_identity: impl Fn() -> L,
) {
    let review = supervisor.review.clone();
    let disable_ingress = supervisor.disable_ingress.clone();
    let mut identity: Option<Arc<StaticIdentity>> = None;
    let mut guest_watch = tokio::time::interval(Duration::from_millis(100));
    guest_watch.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut guest_check: Option<Pin<Box<dyn Future<Output = ()> + Send>>> = None;
    let mut in_flight: Option<InFlightOwner> = None;
    let mut owner_reply: Option<PendingOwnerReply> = None;
    let mut status_reply = None;
    let pairing = supervisor.pairing.clone();
    let read_pairing_catalog = || {
        let pairing = pairing.clone();
        Box::pin(async move { pairing.catalog_status().await })
    };
    let mut pairing_read = None;
    let mut pairing_catalog = None;
    loop {
        let active = supervisor.active.as_ref();
        let pairing_ready = supervisor.pairing_cleanup.is_none();
        tokio::select! {
            biased;
            _ = disable_ingress.lost.notified() => {
                supervisor.close_active();
                supervisor.disabled_listener = None;
                supervisor.issue = Some(WifiListenerIssue::ListenerFailed);
                in_flight = None;
                owner_reply = None;
                status_reply = None;
                pairing_read = None;
                pairing_catalog = None;
            }
            reply = requests.disable.recv() => {
                let Some(reply) = reply else { break };
                let disabled = supervisor.disable();
                let ingress = disable_ingress.checked_state();
                let keep_revocation = |closure: Option<ListenerClosure>| {
                    ingress.is_live() && closure.is_some() && disabled.wifi_owner.listener_closure == closure
                };
                if let Some(action) = &mut in_flight
                    && keep_revocation(action.revocation_closure)
                {
                    action.disable_revision = disable_ingress.revision();
                } else {
                    in_flight = None;
                }
                if let Some(action) = &mut owner_reply
                    && keep_revocation(action.revocation_closure)
                {
                    action.revision = disable_ingress.revision();
                } else {
                    owner_reply = None;
                }
                status_reply = None;
                pairing_read = None;
                pairing_catalog = None;
                let _ = reply.send(disabled);
            }
            _ = async {
                if let Some(review) = &review {
                    return review.retired().await;
                }
                pending::<()>().await
            } => supervisor.retire_review(),
            _ = guest_watch.tick(), if (active.is_some() || supervisor.listener_closure().is_some())
                && review.as_ref().is_some_and(|gate| gate.reviewed_build()) => {
                supervisor.retire_review();
                guest_check.get_or_insert_with(|| Box::pin(review.as_ref().unwrap().clone().verify_guest()));
            }
            _ = async {
                match active {
                    Some(active) => sleep_until(active.revalidate_at).await,
                    None => pending().await,
                }
            } => supervisor.revalidate(Instant::now()),
            _ = async {
                match &mut guest_check {
                    Some(check) => check.await,
                    None => pending().await,
                }
            } => {
                guest_check = None;
                supervisor.retire_review();
            }
            _ = async {
                match &mut supervisor.pairing_cleanup {
                    Some(cleanup) => { let _ = cleanup.await; }
                    None => pending().await,
                }
            } => supervisor.pairing_cleanup = None,
            pairing = wait_reply_pairing(&mut owner_reply, active.is_some()) => {
                let reply = owner_reply.take().unwrap();
                if reply.refresh_catalog {
                    pairing_read.get_or_insert_with(&read_pairing_catalog);
                }
                supervisor.reply_at_revision(reply, pairing_catalog, pairing, Instant::now());
            }
            pairing = wait_reply_pairing(&mut status_reply, active.is_some()) => {
                supervisor.reply_at_revision(status_reply.take().unwrap(), pairing_catalog, pairing, Instant::now());
                pairing_read.get_or_insert_with(&read_pairing_catalog);
            }
            progress = async {
                match &mut in_flight {
                    Some(action) if action.disable_revision == disable_ingress.revision() && pairing_ready => {
                        action.work.as_mut().await
                    }
                    _ => pending().await,
                }
            } => {
                let InFlightOwner { disable_revision: revision, reply, revocation_closure, .. } =
                    in_flight.take().unwrap();
                if revision != disable_ingress.revision() {
                    continue;
                }
                match progress {
                    OwnerProgress::Enable(selection, listener, loaded) => {
                        if reply.is_closed() {
                            continue;
                        }
                        let now = Instant::now();
                        let outcome = match loaded {
                            EnableIdentity::Existing => supervisor.enable(&selection, listener, now),
                            EnableIdentity::Loaded(Some(loaded)) => {
                                identity = Some(loaded);
                                supervisor.enable(&selection, listener, now)
                            }
                            EnableIdentity::Loaded(None) => {
                                pairing_read = None;
                                pairing_catalog = None;
                                supervisor.issue = Some(WifiListenerIssue::KeyStoreUnavailable);
                                Some(OwnerOutcome::default())
                            }
                        };
                        if let Some(outcome) = outcome {
                            owner_reply = Some(PendingOwnerReply::new(&supervisor, revision, reply, outcome, None, true));
                        }
                    }
                    OwnerProgress::Settled(outcome, catalog) => {
                        pairing_read = None;
                        pairing_catalog = Some(catalog);
                        owner_reply = Some(PendingOwnerReply::new(
                            &supervisor, revision, reply, outcome, revocation_closure, false,
                        ));
                    }
                }
            }
            catalog = async {
                match &mut pairing_read {
                    Some(read) => read.await,
                    None => pending().await,
                }
            } => {
                pairing_read = None;
                pairing_catalog = Some(catalog);
            }
            call = requests.status.recv(), if status_reply.is_none() => {
                let Some(call) = call else { break };
                if call.disable_revision != disable_ingress.revision() {
                    continue;
                }
                status_reply = Some(PendingOwnerReply::new(
                    &supervisor, call.disable_revision, call.reply, OwnerOutcome::default(), None, false,
                ));
            }
            call = requests.ordinary.recv(), if in_flight.is_none() && owner_reply.is_none() => {
                let Some(call) = call else { break };
                if call.disable_revision != disable_ingress.revision() {
                    continue;
                }
                supervisor.retire_review();
                match call.request {
                    WifiOwnerRequest::Enable { selection } => {
                        let now = Instant::now();
                        let listener = call.listener.expect("Enable must carry its listener control");
                        if call.reply.is_closed()
                            || disable_ingress.live().is_none()
                            || listener.listener_retirements != supervisor.listener_retirements()
                        {
                            continue;
                        }
                        let load = if supervisor.active.is_none() {
                            let eligible = supervisor.refresh(now);
                            if selected_interface(&eligible, &selection).is_none() {
                                let outcome = OwnerOutcome {
                                    issue: Some(WifiListenerIssue::AddressUnavailable),
                                    ..OwnerOutcome::default()
                                };
                                owner_reply = Some(PendingOwnerReply::new(
                                    &supervisor, call.disable_revision, call.reply, outcome, None, true,
                                ));
                                continue;
                            }
                            Some(load_identity())
                        } else { None };
                        let review = review.clone();
                        let work = Box::pin(async move {
                            let loaded = match load {
                                Some(load) => EnableIdentity::Loaded(load.await),
                                None => EnableIdentity::Existing,
                            };
                            if let Some(review) = review {
                                review.verify_guest().await;
                            }
                            OwnerProgress::Enable(selection, listener, loaded)
                        });
                        in_flight = Some(InFlightOwner {
                            disable_revision: call.disable_revision,
                            reply: call.reply,
                            work,
                            revocation_closure: None,
                        });
                    }
                    request => {
                        let revocation_closure = if matches!(request, WifiOwnerRequest::Revoke { .. }) {
                            supervisor.listener_closure()
                        } else {
                            None
                        };
                        let work = supervisor.pairing_work(request, Instant::now());
                        in_flight = Some(InFlightOwner {
                            disable_revision: call.disable_revision,
                            reply: call.reply,
                            work: Box::pin(async move {
                                let (outcome, catalog) = work.await;
                                OwnerProgress::Settled(outcome, catalog)
                            }),
                            revocation_closure,
                        });
                    }
                }
            }
            accepted = async {
                match active {
                    Some(active) => P::accept(&active.listener).await,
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

pub(super) struct ListenerControl {
    pub listening: ListenerAdmission,
    pub revocation: tokio::sync::RwLock<()>,
    pub submission: Arc<Mutex<()>>,
    listener_retirements: u64,
}

impl ListenerControl {
    #[cfg(test)]
    pub(super) fn new(gate: Option<Arc<Gate>>) -> Self {
        let guard_retirements = gate
            .as_deref()
            .map_or(0, |gate| gate.snapshot(Instant::now()).retirements);
        let disable_ingress = Arc::new(DisableIngress::default());
        disable_ingress.open(DisableIngressState::Fixture);
        Self::for_enable(gate, 0, guard_retirements, disable_ingress)
    }

    fn for_enable(
        gate: Option<Arc<Gate>>,
        listener_retirements: u64,
        guard_retirements: u64,
        disable_ingress: Arc<DisableIngress>,
    ) -> Self {
        let review = gate
            .filter(|gate| gate.reviewed_build())
            .map(|gate| (gate, guard_retirements));
        Self {
            listening: ListenerAdmission {
                enabled: AtomicBool::new(true),
                review,
                disable_ingress,
                #[cfg(test)]
                before_submission_endpoint_check: Mutex::default(),
            },
            revocation: tokio::sync::RwLock::new(()),
            submission: Arc::new(Mutex::new(())),
            listener_retirements,
        }
    }

    fn guard_retirements_at_enable(&self) -> u64 {
        self.listening
            .review
            .as_ref()
            .map_or(0, |(_, retirements)| *retirements)
    }

    pub(super) fn runtime_live(&self) -> bool {
        self.admission() == RuntimeAdmission::Approved
    }

    pub(super) fn admission(&self) -> RuntimeAdmission {
        self.listening.state(Ordering::Acquire)
    }

    #[cfg(test)]
    pub(super) fn before_submission_endpoint_check(&self, check: impl FnMut() + Send + 'static) {
        *self
            .listening
            .before_submission_endpoint_check
            .lock()
            .unwrap() = Some(Box::new(check));
    }
}

#[derive(Clone, Copy, Eq, PartialEq)]
pub(super) enum RuntimeAdmission {
    ReviewHold,
    Approved,
    Closed,
}

pub(super) struct ListenerAdmission {
    enabled: AtomicBool,
    review: Option<(Arc<Gate>, u64)>,
    disable_ingress: Arc<DisableIngress>,
    #[cfg(test)]
    before_submission_endpoint_check: Mutex<Option<Box<dyn FnMut() + Send>>>,
}

pub(crate) struct RuntimeSubmission<'a> {
    _ingress: MutexGuard<'a, DisableIngressState>,
}

#[derive(Clone, Copy)]
pub(crate) enum RuntimeWriteProof {
    Reviewed(VerifiedGuest),
    #[cfg(test)]
    Fixture,
}

pub(super) struct RuntimeWriteAdmission<'a> {
    review: Option<RuntimeReview<'a>>,
    _submission: RuntimeSubmission<'a>,
}

impl RuntimeWriteAdmission<'_> {
    pub(super) fn current(&mut self) -> bool {
        self.review.as_mut().is_none_or(RuntimeReview::current)
    }
}

impl ListenerAdmission {
    pub(super) fn load(&self, ordering: Ordering) -> bool {
        self.state(ordering) != RuntimeAdmission::Closed
    }

    fn state(&self, ordering: Ordering) -> RuntimeAdmission {
        let Some(_ingress) = self.disable_ingress.live() else {
            return RuntimeAdmission::Closed;
        };
        if !self.enabled.load(ordering) {
            return RuntimeAdmission::Closed;
        }
        let Some((gate, retirements)) = &self.review else {
            return RuntimeAdmission::ReviewHold;
        };
        let snapshot = gate.current_snapshot(Instant::now());
        // @invariant: A verified guard lost since Enable closes this generation even if it was never sampled.
        if snapshot.retirements != *retirements {
            RuntimeAdmission::Closed
        } else if snapshot.active.is_some() {
            RuntimeAdmission::Approved
        } else {
            RuntimeAdmission::ReviewHold
        }
    }

    pub(super) fn current(&self) -> bool {
        self.runtime_submission().is_some()
    }

    fn with_current_review<T>(&self, now: Instant, admit: impl FnOnce() -> T) -> Option<T> {
        match &self.review {
            Some((gate, retirements)) => gate.with_current_generation(*retirements, now, admit),
            None => Some(admit()),
        }
    }

    pub(crate) fn runtime_submission(&self) -> Option<RuntimeSubmission<'_>> {
        let submission = self.admit_at_ingress(self.disable_ingress.checked_state())?;
        self.with_current_review(Instant::now(), || submission)
    }

    pub(super) fn retire_peer(&self, retire: impl FnOnce()) {
        let _ingress = self.disable_ingress.state.lock().unwrap();
        retire();
    }

    pub(super) async fn verify_pairing(&self) -> bool {
        if !self.current() {
            return false;
        }
        if let Some((gate, _)) = &self.review {
            gate.clone().verify_guest().await;
        }
        self.current()
    }

    pub(super) fn pairing_submission<T>(
        &self,
        probe: impl FnOnce() -> ReadState,
        admit: impl FnOnce(ReadState) -> T,
    ) -> Option<T> {
        let ingress = self.disable_ingress.state.lock().unwrap();
        let _submission = self.admit_at_ingress(self.submission_endpoint(ingress))?;
        let read = probe();
        self.with_current_review(Instant::now(), || admit(read))
    }

    fn admit_at_ingress<'a>(
        &self,
        ingress: MutexGuard<'a, DisableIngressState>,
    ) -> Option<RuntimeSubmission<'a>> {
        if !ingress.is_live() || !self.enabled.load(Ordering::Acquire) {
            return None;
        }
        Some(RuntimeSubmission { _ingress: ingress })
    }

    pub(super) async fn verify_runtime_write(
        &self,
        require_review: bool,
    ) -> Option<RuntimeWriteProof> {
        if !self.current() {
            return None;
        }
        let Some((gate, _)) = &self.review else {
            #[cfg(test)]
            if !require_review {
                return Some(RuntimeWriteProof::Fixture);
            }
            let _ = require_review;
            return None;
        };
        let verified = gate.verify_runtime_guest().await?;
        (self.state(Ordering::Acquire) == RuntimeAdmission::Approved)
            .then_some(RuntimeWriteProof::Reviewed(verified))
    }

    pub(super) fn runtime_write_admission(
        &self,
        proof: RuntimeWriteProof,
    ) -> Option<RuntimeWriteAdmission<'_>> {
        let ingress = self.disable_ingress.state.lock().unwrap();
        let review = match (proof, &self.review) {
            (RuntimeWriteProof::Reviewed(verified), Some((gate, retirements))) => {
                Some(gate.admit_runtime_write(*retirements, verified)?)
            }
            #[cfg(test)]
            (RuntimeWriteProof::Fixture, None) => None,
            _ => return None,
        };
        let submission = self.admit_at_ingress(self.submission_endpoint(ingress))?;
        Some(RuntimeWriteAdmission {
            review,
            _submission: submission,
        })
    }

    fn submission_endpoint<'a>(
        &self,
        ingress: MutexGuard<'a, DisableIngressState>,
    ) -> MutexGuard<'a, DisableIngressState> {
        #[cfg(test)]
        if let Some(check) = self
            .before_submission_endpoint_check
            .lock()
            .unwrap()
            .as_mut()
        {
            check();
        }
        self.disable_ingress.check_endpoint(ingress)
    }
}

pub(super) struct Connections<A = InstalledObserver> {
    tasks: JoinSet<()>,
    pairing: Arc<Pairing>,
    observer: Option<A>,
    control: Arc<ListenerControl>,
}

impl<A: ObserverAuthority + Clone> Connections<A> {
    pub(super) fn new(
        pairing: Arc<Pairing>,
        control: Arc<ListenerControl>,
        observer: Option<A>,
    ) -> Self {
        Self {
            tasks: JoinSet::new(),
            pairing,
            observer,
            control,
        }
    }

    pub(super) fn start<S: PeerStream>(&mut self, stream: S, identity: Arc<StaticIdentity>) {
        while self.tasks.try_join_next().is_some() {}
        if self.tasks.len() >= 2 || !self.control.listening.current() {
            return;
        }
        // @invariant: Serialize peer admission with loss of priority Disable.
        let Some(_ingress) = self.control.listening.runtime_submission() else {
            return;
        };
        let pairing = self.pairing.clone();
        let observer = self.observer.clone();
        let control = self.control.clone();
        self.tasks.spawn(async move {
            let _ = respond_observer(stream, &identity, pairing, control, observer).await;
        });
    }
}

impl<A> Drop for Connections<A> {
    fn drop(&mut self) {
        if self.stop() {
            self.pairing.close_generation(&self.control);
        }
    }
}

impl<A> Connections<A> {
    fn stop(&mut self) -> bool {
        let listening = &self.control.listening;
        let _ingress = listening.disable_ingress.state.lock().unwrap();
        let was_enabled = listening.enabled.swap(false, Ordering::AcqRel);
        self.tasks.abort_all();
        was_enabled
    }
}

#[cfg(target_os = "macos")]
pub(super) use macos::OwnerListener;

#[cfg(target_os = "macos")]
mod macos {
    use super::*;
    use nix::libc;
    use remote_sessions_protocol::wifi_keystore::{
        Add, AppleKeyStore, KeyStore, KeyStoreError, KeyValue, Slot, load_or_create_identity,
    };
    use std::{
        collections::HashMap,
        ffi::{CStr, c_void},
        mem::size_of_val,
        os::fd::AsRawFd,
        ptr::{null, null_mut},
    };
    use tokio::{
        net::{TcpListener, TcpSocket, TcpStream},
        task::JoinHandle,
    };

    static HOST_IDENTITY_CAPACITY: Semaphore = Semaphore::const_new(1);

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
        type Stream = TcpStream;

        async fn accept(listener: &TcpListener) -> io::Result<(TcpStream, SocketAddr)> {
            listener.accept().await
        }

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

    pub(crate) struct OwnerListener {
        sender: OwnerHandle,
        task: JoinHandle<()>,
        review: Arc<Gate>,
    }

    impl OwnerListener {
        #[cfg(test)]
        pub(super) fn for_fixture(
            sender: OwnerHandle,
            task: JoinHandle<()>,
            review: Arc<Gate>,
        ) -> Self {
            Self {
                sender,
                task,
                review,
            }
        }

        pub(crate) fn start(
            catalog: crate::catalog::CatalogLane,
            engine: Arc<crate::engine::Engine>,
        ) -> Self {
            let observer = InstalledObserver::for_listener(engine, catalog.clone());
            let review = crate::w4_review_gate::mac::gate();
            let mut supervisor = Supervisor::new(
                MacWifi,
                Arc::new(Pairing::new(crate::catalog::WifiPeerStore::Installed(
                    catalog,
                ))),
            );
            supervisor.observer = Some(observer);
            supervisor.review = Some(review.clone());
            let (sender, receiver) = owner_channel(16, &supervisor);
            let pairing = supervisor.pairing.clone();
            Self {
                sender,
                task: tokio::spawn(supervise(supervisor, receiver, move || {
                    load_identity(pairing.clone())
                })),
                review,
            }
        }

        pub(crate) fn review_gate(&self) -> Arc<Gate> {
            self.review.clone()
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

    pub(super) fn keychain_denial_event(
        pairing: &Pairing,
        catalog: PairingCatalogStatus,
    ) -> &'static CStr {
        match pairing.catalog_phone_present(catalog) {
            Some(false) => c"Wi-Fi trial host-static native Keychain read: AccessDenied (catalog=no_approved_phone)",
            Some(true) => c"Wi-Fi trial host-static native Keychain read: AccessDenied (catalog=approved_phone_present)",
            None => c"Wi-Fi trial host-static native Keychain read: AccessDenied (catalog=unconfirmed)",
        }
    }

    struct HostIdentityStore {
        keys: AppleKeyStore,
        pairing: Arc<Pairing>,
        catalog: PairingCatalogStatus,
    }

    impl KeyStore for HostIdentityStore {
        fn read(&self, slot: Slot) -> Result<Option<KeyValue>, KeyStoreError> {
            let result = self.keys.read(slot);
            if slot == Slot::HostStatic && matches!(result, Err(KeyStoreError::AccessDenied)) {
                let event = keychain_denial_event(&self.pairing, self.catalog);
                unsafe {
                    libc::syslog(libc::LOG_NOTICE, c"%s".as_ptr(), event.as_ptr());
                }
            }
            result
        }

        fn add(&self, slot: Slot, value: &KeyValue) -> Result<Add, KeyStoreError> {
            self.keys.add(slot, value)
        }
    }

    async fn load_identity(pairing: Arc<Pairing>) -> Option<Arc<StaticIdentity>> {
        let catalog = pairing.catalog_status().await;
        load_identity_blocking(&HOST_IDENTITY_CAPACITY, move || {
            let store = HostIdentityStore {
                keys: AppleKeyStore::new().ok()?,
                pairing,
                catalog,
            };
            load_or_create_identity(&store, Slot::HostStatic)
                .ok()
                .map(Arc::new)
        })
        .await
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use remote_sessions_protocol::wifi_keystore::{
        Add, KeyStore, KeyStoreError, KeyValue, Slot, load_or_create_identity,
    };
    use std::{
        cell::{Cell, RefCell},
        rc::Rc,
    };

    const PORT: u16 = 49152;

    struct FixtureIdentity(Slot, u8);

    impl KeyStore for FixtureIdentity {
        fn read(&self, slot: Slot) -> Result<Option<KeyValue>, KeyStoreError> {
            Ok((slot == self.0).then(|| KeyValue::new([self.1; 32])))
        }

        fn add(&self, _: Slot, _: &KeyValue) -> Result<Add, KeyStoreError> {
            panic!("fixture keys are preloaded")
        }
    }

    #[derive(Default)]
    struct Observations {
        binds: Vec<InterfaceAddress>,
        closes: Vec<&'static str>,
        interface_reads_after_close: usize,
    }

    struct FakeSocket {
        name: &'static str,
        observations: Rc<RefCell<Observations>>,
        peers: Option<tokio::sync::Mutex<mpsc::UnboundedReceiver<tokio::io::DuplexStream>>>,
    }

    impl FakeSocket {
        fn accept(&self, name: &'static str, peer: Ipv4Addr) -> (Self, SocketAddr) {
            let connection = Self {
                name,
                observations: self.observations.clone(),
                peers: None,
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
        interface_lost: Rc<Cell<bool>>,
        observations: Rc<RefCell<Observations>>,
        fail_bind: bool,
        peers: Option<mpsc::UnboundedReceiver<tokio::io::DuplexStream>>,
    }

    impl Platform for FakePlatform {
        type Listener = FakeSocket;
        type Stream = tokio::io::DuplexStream;

        fn interfaces(&mut self) -> Vec<InterfaceAddress> {
            let mut observations = self.observations.borrow_mut();
            if observations.closes.contains(&"listener") {
                observations.interface_reads_after_close += 1;
            }
            if self.interface_lost.get() {
                Vec::new()
            } else {
                self.interfaces.clone()
            }
        }

        fn accept(
            listener: &FakeSocket,
        ) -> impl Future<Output = io::Result<(Self::Stream, SocketAddr)>> + Send {
            let peers = listener.peers.as_ref();
            async move {
                if let Some(peers) = peers
                    && let Some(stream) = peers.lock().await.recv().await
                {
                    return Ok((stream, SocketAddr::from(([192, 168, 42, 19], 55000))));
                }
                pending().await
            }
        }

        fn bind(&mut self, interface: &InterfaceAddress) -> io::Result<(FakeSocket, SocketAddrV4)> {
            self.observations.borrow_mut().binds.push(interface.clone());
            if self.fail_bind {
                return Err(io::Error::other("bind failed"));
            }
            let mut socket = self.socket("listener");
            socket.peers = self.peers.take().map(tokio::sync::Mutex::new);
            Ok((socket, SocketAddrV4::new(interface.selection.address, PORT)))
        }
    }

    impl FakePlatform {
        fn socket(&self, name: &'static str) -> FakeSocket {
            FakeSocket {
                name,
                observations: self.observations.clone(),
                peers: None,
            }
        }
    }

    fn fixture() -> (Supervisor<FakePlatform>, WifiAddress) {
        let (supervisor, selection) = closed_ingress_fixture();
        supervisor
            .disable_ingress
            .open(DisableIngressState::Fixture);
        (supervisor, selection)
    }

    fn closed_ingress_fixture() -> (Supervisor<FakePlatform>, WifiAddress) {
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
            interface_lost: Rc::default(),
            observations: Rc::default(),
            fail_bind: false,
            peers: None,
        };
        (
            Supervisor::new(
                platform,
                Arc::new(Pairing::new(crate::catalog::WifiPeerStore::memory())),
            ),
            selection,
        )
    }

    async fn owner(
        supervisor: &mut Supervisor<FakePlatform>,
        request: WifiOwnerRequest,
        now: Instant,
    ) -> WifiOwnerReply {
        let frame = serde_json::to_vec(&OwnerEnvelope {
            wifi_owner: request,
        })
        .unwrap();
        let request: OwnerEnvelope<_> = serde_json::from_slice(&frame).unwrap();
        let (outcome, pairing_catalog) = match request.wifi_owner {
            WifiOwnerRequest::Disable {} => return supervisor.disable().wifi_owner,
            WifiOwnerRequest::Status {} => (
                OwnerOutcome::default(),
                supervisor.pairing.catalog_status().await,
            ),
            WifiOwnerRequest::Enable { selection } => {
                let guard_retirements = supervisor
                    .review
                    .as_deref()
                    .map_or(0, |gate| gate.snapshot(Instant::now()).retirements);
                let control = ListenerControl::for_enable(
                    supervisor.review.clone(),
                    supervisor.listener_retirements(),
                    guard_retirements,
                    supervisor.disable_ingress.clone(),
                );
                let outcome = supervisor.enable(&selection, control, now).unwrap();
                (outcome, supervisor.pairing.catalog_status().await)
            }
            action => supervisor.pairing_work(action, now).await,
        };
        let pairing = supervisor.active.as_ref().map(|active| {
            (
                active.connections.control.clone(),
                supervisor.pairing.status(),
            )
        });
        supervisor
            .finish_owner(outcome, Some(pairing_catalog), pairing, now)
            .wifi_owner
    }

    async fn assert_retirement_invalidates_enable(issue: WifiListenerIssue) {
        let (mut supervisor, selection) = fixture();
        let now = Instant::now();
        let enable = || WifiOwnerRequest::Enable {
            selection: selection.clone(),
        };
        let enabled = owner(&mut supervisor, enable(), now).await;
        let endpoint = Some(SocketAddrV4::new(selection.address, PORT));
        assert_eq!(enabled.endpoint, endpoint);
        let retired_control = ListenerControl::new(None);
        let observations = supervisor.platform.observations.clone();
        let (requests, receiver) = owner_channel(1, &supervisor);
        let disable_revision = requests.disable_revision();
        let queued = requests.submit(enable()).await.unwrap();

        let recovered_at = now + REVALIDATE_INTERVAL;
        match issue {
            WifiListenerIssue::InterfaceLost => {
                supervisor.platform.interface_lost.set(true);
                supervisor.revalidate(recovered_at);
                supervisor.platform.interface_lost.set(false);
            }
            WifiListenerIssue::ListenerFailed => {
                let accepted = Err::<(tokio::io::DuplexStream, SocketAddr), _>(io::Error::other(
                    "fixture accept failure",
                ));
                assert!(
                    supervisor
                        .admit_connection(accepted, recovered_at)
                        .is_none()
                );
            }
            _ => unreachable!("fixture requires a listener failure"),
        }

        assert!(supervisor.active.is_none());
        assert_eq!(observations.borrow().closes, ["listener"]);
        assert!(
            supervisor
                .enable(&selection, retired_control, recovered_at)
                .is_none()
        );
        assert_eq!(observations.borrow().binds.len(), 1);

        let keys = FixtureIdentity(Slot::HostStatic, 1);
        let identity = Arc::new(load_or_create_identity(&keys, Slot::HostStatic).unwrap());
        let exercise = async {
            assert!(queued.await.is_err());
            let enable_at = async |generation| {
                requests
                    .call(
                        OwnerRequestEnvelope {
                            wifi_owner: enable(),
                            owner_generation: Some(generation),
                        },
                        disable_revision,
                    )
                    .await
            };
            let delayed = enable_at(enabled.owner_generation).await.unwrap_err();
            assert_eq!(delayed.to_string(), "Wi-Fi owner action was interrupted");
            let current = requests
                .submit(WifiOwnerRequest::Status {})
                .await
                .unwrap()
                .await
                .unwrap()
                .wifi_owner;
            assert_eq!(current.endpoint, None);
            assert_eq!(current.issue, Some(issue));
            assert_eq!(current.candidates, std::slice::from_ref(&selection));
            assert_eq!(
                current.owner_generation,
                WifiOwnerGeneration {
                    revision: enabled.owner_generation.revision + 1,
                    ..enabled.owner_generation
                }
            );
            assert_eq!(requests.disable_revision(), disable_revision);
            assert_eq!(observations.borrow().binds.len(), 1);

            let fresh = enable_at(current.owner_generation).await.unwrap();
            let fresh: OwnerEnvelope<WifiOwnerReply> = serde_json::from_slice(&fresh).unwrap();
            assert_eq!(fresh.wifi_owner.endpoint, endpoint);
            assert_eq!(fresh.wifi_owner.issue, None);
            assert_eq!(fresh.wifi_owner.owner_generation, current.owner_generation);
            assert_eq!(observations.borrow().binds.len(), 2);
            drop(requests);
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(
                supervise(supervisor, receiver, || std::future::ready(Some(
                    identity.clone()
                ))),
                exercise
            );
        })
        .await
        .expect("listener retirement fixture timed out");
    }

    #[tokio::test]
    async fn w4_listener_interface_loss_invalidates_enable() {
        assert_retirement_invalidates_enable(WifiListenerIssue::InterfaceLost).await;
    }

    #[tokio::test]
    async fn w4_listener_accept_failure_invalidates_enable() {
        assert_retirement_invalidates_enable(WifiListenerIssue::ListenerFailed).await;
    }

    #[tokio::test]
    async fn w4_listener_rechecks_review_after_disable_endpoint_validation() {
        use crate::w4_review_gate::tests::{activate, fixture_gate_with_clock};

        static EXPIRED: AtomicBool = AtomicBool::new(false);

        for expires_at_endpoint in [false, true] {
            EXPIRED.store(false, Ordering::SeqCst);
            let gate = fixture_gate_with_clock(|sample| {
                if EXPIRED.load(Ordering::SeqCst) {
                    sample + Duration::from_secs(31)
                } else {
                    sample
                }
            });
            let now = Instant::now();
            activate(&gate, Uuid::new_v4(), now);
            let (mut supervisor, selection) = fixture();
            supervisor.review = Some(gate.clone());
            let control = ListenerControl::for_enable(
                Some(gate.clone()),
                0,
                0,
                supervisor.disable_ingress.clone(),
            );
            control.before_submission_endpoint_check(move || {
                EXPIRED.store(expires_at_endpoint, Ordering::SeqCst);
            });

            let outcome = supervisor.enable(&selection, control, now).unwrap();

            assert_eq!(supervisor.active.is_some(), !expires_at_endpoint);
            assert_eq!(
                supervisor.platform.observations.borrow().binds.len(),
                usize::from(!expires_at_endpoint)
            );
            assert_eq!(
                outcome.issue,
                expires_at_endpoint.then_some(WifiListenerIssue::PairingUnavailable)
            );
            assert_eq!(gate.retirements(), u64::from(expires_at_endpoint));
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_listener_status_independent_of_catalog_latency() {
        use crate::wifi_observer::tests::fixture_host_identity;
        use crate::wifi_pairing::tests::CatalogFixture;
        use tokio::{
            net::{TcpListener, TcpSocket, TcpStream},
            time::timeout,
        };

        struct LoopbackPlatform {
            interface: FakePlatform,
            bound_endpoint: Rc<Cell<Option<SocketAddrV4>>>,
        }

        impl Platform for LoopbackPlatform {
            type Listener = TcpListener;
            type Stream = TcpStream;

            fn interfaces(&mut self) -> Vec<InterfaceAddress> {
                self.interface.interfaces()
            }

            fn bind(
                &mut self,
                interface: &InterfaceAddress,
            ) -> io::Result<(TcpListener, SocketAddrV4)> {
                let socket = TcpSocket::new_v4()?;
                socket.bind((Ipv4Addr::LOCALHOST, 0).into())?;
                let listener = socket.listen(8)?;
                let SocketAddr::V4(loopback) = listener.local_addr()? else {
                    return Err(io::Error::other("expected an IPv4 listener"));
                };
                self.bound_endpoint.set(Some(loopback));
                let endpoint = SocketAddrV4::new(interface.selection.address, loopback.port());
                self.interface
                    .observations
                    .borrow_mut()
                    .binds
                    .push(interface.clone());
                Ok((listener, endpoint))
            }

            async fn accept(listener: &TcpListener) -> io::Result<(TcpStream, SocketAddr)> {
                listener.accept().await
            }
        }

        timeout(Duration::from_secs(8), async {
            let catalog = CatalogFixture::new().await;
            let (mut fixture, selection) = fixture();
            let observations = fixture.platform.observations.clone();
            let bound_endpoint = Rc::new(Cell::new(None));
            let platform = LoopbackPlatform {
                interface: FakePlatform {
                    interfaces: std::mem::take(&mut fixture.platform.interfaces),
                    interface_lost: fixture.platform.interface_lost.clone(),
                    observations: observations.clone(),
                    fail_bind: false,
                    peers: None,
                },
                bound_endpoint: bound_endpoint.clone(),
            };
            let supervisor = Supervisor::new(platform, catalog.pairing.clone());
            supervisor
                .disable_ingress
                .open(DisableIngressState::Fixture);
            let (requests, receiver) = owner_channel(1, &supervisor);
            let host = fixture_host_identity();
            let identity_available = Cell::new(true);
            let exercise = async {
                let release = catalog.lane.hold_stop_worker_fixture(2).await;
                let request = async |action| {
                    requests
                        .submit(action)
                        .await
                        .unwrap()
                        .await
                        .unwrap()
                        .wifi_owner
                };
                let revision = requests.disable_revision();
                let enable = || WifiOwnerRequest::Enable {
                    selection: selection.clone(),
                };
                let closed = request(WifiOwnerRequest::Status {}).await;
                assert_eq!(closed.endpoint, None);
                assert_eq!(closed.issue, None);
                assert_eq!(closed.paired_phone, None);
                assert!(!closed.pairing_catalog_confirmed);
                assert!(bound_endpoint.get().is_none());

                let enabled = request(enable()).await;
                let loopback = bound_endpoint.get().expect("fixture bound a real socket");
                let endpoint = enabled
                    .endpoint
                    .expect("Enable reported the bound endpoint");
                assert_eq!(
                    endpoint,
                    SocketAddrV4::new(selection.address, loopback.port())
                );
                assert_eq!(enabled.issue, None);
                assert_eq!(enabled.paired_phone, None);
                drop(TcpStream::connect(loopback).await.unwrap());

                let mut revoke = requests
                    .submit(WifiOwnerRequest::Revoke {
                        device_id: catalog.previous,
                    })
                    .await
                    .unwrap();
                while !catalog.lane.fixture_queue_full() {
                    tokio::task::yield_now().await;
                }
                let status = request(WifiOwnerRequest::Status {}).await;
                assert_eq!(status.endpoint, Some(endpoint));
                assert_eq!(status.issue, None);
                assert!(!status.pairing_catalog_confirmed);
                assert!(catalog.lane.fixture_queue_full());

                let disabled = request(WifiOwnerRequest::Disable {}).await;
                assert_eq!(disabled.endpoint, None);
                assert_eq!(disabled.issue, None);
                assert!(disabled.listener_closure.is_some());
                assert!(!disabled.pairing_catalog_confirmed);
                assert!(matches!(
                    revoke.try_recv(),
                    Err(oneshot::error::TryRecvError::Closed)
                ));
                assert_eq!(
                    TcpStream::connect(loopback).await.unwrap_err().kind(),
                    io::ErrorKind::ConnectionRefused
                );
                assert_eq!(requests.disable_revision(), revision + 1);
                for stale in [enable(), WifiOwnerRequest::Status {}] {
                    assert!(
                        requests
                            .submit_at_revision(stale, revision, 0, 0)
                            .await
                            .unwrap()
                            .await
                            .is_err()
                    );
                }
                let closed = request(WifiOwnerRequest::Status {}).await;
                assert_eq!(closed.endpoint, None);
                assert_eq!(closed.issue, None);
                assert_eq!(closed.listener_closure, disabled.listener_closure);
                assert!(!closed.pairing_catalog_confirmed);
                assert_eq!(observations.borrow().binds.len(), 1);
                assert!(catalog.lane.fixture_queue_full());

                release.send(()).unwrap();
                loop {
                    let status = request(WifiOwnerRequest::Status {}).await;
                    assert_eq!(status.endpoint, None);
                    if status.paired_phone == Some(catalog.previous) {
                        assert!(status.pairing_catalog_confirmed);
                        break;
                    }
                    tokio::task::yield_now().await;
                }

                let revoked = request(WifiOwnerRequest::Revoke {
                    device_id: catalog.previous,
                })
                .await;
                assert_eq!(revoked.issue, None);
                assert_eq!(revoked.paired_phone, None);
                assert!(revoked.pairing_catalog_confirmed);

                let release = catalog.lane.hold_stop_worker_fixture(2).await;
                identity_available.set(false);
                for action in [enable(), WifiOwnerRequest::Status {}] {
                    let denied = request(action).await;
                    assert_eq!(denied.endpoint, None);
                    assert_eq!(denied.issue, Some(WifiListenerIssue::KeyStoreUnavailable));
                    assert_eq!(denied.paired_phone, None);
                    assert!(!denied.pairing_catalog_confirmed);
                    assert_eq!(denied.listener_closure, disabled.listener_closure);
                }
                release.send(()).unwrap();
                loop {
                    let status = request(WifiOwnerRequest::Status {}).await;
                    assert_eq!(status.endpoint, None);
                    assert_eq!(status.issue, Some(WifiListenerIssue::KeyStoreUnavailable));
                    assert_eq!(status.paired_phone, None);
                    if status.pairing_catalog_confirmed {
                        assert!(!status.pairing_unconfirmed);
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                drop(requests);
            };
            tokio::join!(
                supervise(supervisor, receiver, || {
                    std::future::ready(identity_available.get().then(|| host.clone()))
                }),
                exercise
            );
        })
        .await
        .expect("listener status fixture timed out");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_keychain_denial_catalog_evidence() {
        use crate::wifi_pairing::tests::CatalogFixture;

        let catalog = CatalogFixture::new().await;
        let pairing = &catalog.pairing;
        let (mut supervisor, selection) = fixture();
        supervisor.pairing = pairing.clone();
        let (requests, receiver) = owner_channel(1, &supervisor);
        let events = Arc::new(Mutex::new(Vec::new()));
        let load = || {
            let pairing = pairing.clone();
            let events = events.clone();
            async move {
                let snapshot = pairing.catalog_status().await;
                events
                    .lock()
                    .unwrap()
                    .push(macos::keychain_denial_event(&pairing, snapshot));
                None
            }
        };
        let exercise = async {
            let enable = || WifiOwnerRequest::Enable {
                selection: selection.clone(),
            };
            let request = async |action| {
                requests
                    .submit(action)
                    .await
                    .unwrap()
                    .await
                    .unwrap()
                    .wifi_owner
            };
            let approved = pairing.catalog_status().await;
            let (paused, release) = pairing.block_catalog_status_fixture();
            let mut denied = requests.submit(enable()).await.unwrap();
            paused.await.unwrap();
            let status = request(WifiOwnerRequest::Status {}).await;
            assert_eq!(status.endpoint, None);
            assert!(!status.pairing_catalog_confirmed);
            assert!(matches!(
                denied.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            release.send(()).unwrap();
            let denied = denied.await.unwrap().wifi_owner;
            assert_eq!(denied.issue, Some(WifiListenerIssue::KeyStoreUnavailable));
            assert_eq!(denied.endpoint, None);

            let revoked = request(WifiOwnerRequest::Revoke {
                device_id: catalog.previous,
            })
            .await;
            assert!(revoked.pairing_catalog_confirmed);
            let status = request(WifiOwnerRequest::Status {}).await;
            assert!(status.pairing_catalog_confirmed);
            assert_eq!(status.paired_phone, None);
            assert!(
                events.lock().unwrap()[0]
                    .to_bytes()
                    .ends_with(b"(catalog=approved_phone_present)")
            );
            assert!(
                macos::keychain_denial_event(pairing, approved)
                    .to_bytes()
                    .ends_with(b"(catalog=unconfirmed)")
            );

            assert_eq!(
                request(enable()).await.issue,
                Some(WifiListenerIssue::KeyStoreUnavailable)
            );
            assert!(
                events.lock().unwrap()[1]
                    .to_bytes()
                    .ends_with(b"(catalog=no_approved_phone)")
            );
            drop(requests);
        };
        tokio::time::timeout(Duration::from_secs(8), async {
            tokio::join!(supervise(supervisor, receiver, load), exercise);
        })
        .await
        .expect("Keychain denial catalog fixture timed out");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_listener_status_rejects_pairing_lookup_from_before_approval() {
        use crate::{
            wifi_observer::tests::{fixture_host_identity, fixture_phone},
            wifi_pairing::{ActivationPoint, tests::CatalogFixture},
        };
        use remote_sessions_protocol::wifi_wire::{Message, PinStatus};

        tokio::time::timeout(Duration::from_secs(8), async {
            let catalog = CatalogFixture::new().await;
            let pairing = &catalog.pairing;
            let (mut supervisor, selection) = fixture();
            supervisor.pairing = pairing.clone();
            let (peers, accepted) = mpsc::unbounded_channel();
            supervisor.platform.peers = Some(accepted);
            let (requests, receiver) = owner_channel(1, &supervisor);
            let host = fixture_host_identity();
            let exercise = async {
                let request = async |action| {
                    requests
                        .submit(action)
                        .await
                        .unwrap()
                        .await
                        .unwrap()
                        .wifi_owner
                };
                let status = async || request(WifiOwnerRequest::Status {}).await;
                let endpoint = Some(SocketAddrV4::new(selection.address, PORT));
                assert_eq!(
                    request(WifiOwnerRequest::Enable { selection })
                        .await
                        .endpoint,
                    endpoint
                );
                let revoked = request(WifiOwnerRequest::Revoke {
                    device_id: catalog.previous,
                })
                .await;
                assert_eq!(revoked.issue, None);
                assert!(revoked.pairing_catalog_confirmed);
                assert_eq!(revoked.paired_phone, None);

                let (phone_stream, host_stream) = tokio::io::duplex(256);
                peers.send(host_stream).unwrap();
                let mut phone = fixture_phone(phone_stream, PinStatus::NeedsHostPin).await;
                assert_eq!(
                    phone.next_pairing_message().await,
                    Ok(Message::PairingPending)
                );
                phone.send(Message::PhoneConfirmed).await.unwrap();
                assert_eq!(
                    phone.next_pairing_message().await,
                    Ok(Message::PairingPending)
                );
                let pending = status().await;
                assert!(pending.pairing_phone_confirmed);
                let approved = request(WifiOwnerRequest::Approve {
                    handle: pending.pairing_handle.unwrap(),
                    fingerprint: phone.fingerprint(),
                })
                .await;
                assert_eq!(approved.issue, None);
                phone
                    .send(Message::PhoneHello(PinStatus::NeedsHostPin))
                    .await
                    .unwrap();
                assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));

                let (old_read, release_old) = pairing.block_catalog_status_fixture();
                let before = status().await;
                assert_eq!(before.endpoint, endpoint);
                assert_eq!(before.issue, None);
                assert_eq!(before.paired_phone, None);
                assert!(before.pairing_catalog_confirmed);
                old_read.await.unwrap();

                let (commit, release_commit) =
                    pairing.block_activation_fixture(ActivationPoint::AfterAdmission);
                phone.send(Message::PinStored).await.unwrap();
                commit.await.unwrap();
                let committing = status().await;
                assert_eq!(committing.endpoint, endpoint);
                assert_eq!(committing.issue, None);
                assert_eq!(committing.paired_phone, None);
                assert!(!committing.pairing_catalog_confirmed);

                release_commit.send(()).unwrap();
                assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
                let approved_phone = pairing.paired_phone().await.unwrap().unwrap();
                let release_catalog = catalog.lane.hold_stop_worker_fixture(1).await;
                release_old.send(()).unwrap();
                let _ = status().await;
                while !catalog.lane.fixture_queue_full() {
                    tokio::task::yield_now().await;
                }
                let replacing = status().await;
                assert_eq!(replacing.endpoint, endpoint);
                assert_eq!(replacing.issue, None);
                assert_eq!(replacing.paired_phone, None);
                assert!(!replacing.pairing_catalog_confirmed);

                release_catalog.send(()).unwrap();
                loop {
                    let current = status().await;
                    assert_eq!(current.endpoint, endpoint);
                    if current.pairing_catalog_confirmed {
                        assert_eq!(current.issue, None);
                        assert_eq!(current.paired_phone, Some(approved_phone));
                        break;
                    }
                    tokio::task::yield_now().await;
                }
                drop(requests);
            };
            tokio::join!(
                supervise(supervisor, receiver, || std::future::ready(Some(
                    host.clone()
                ))),
                exercise
            );
        })
        .await
        .expect("pairing status fixture timed out");
    }

    #[tokio::test]
    async fn w4_listener_expiry_retires_views_while_revoke_is_blocked() {
        let (mut supervisor, selection) = fixture();
        assert!(
            owner(
                &mut supervisor,
                WifiOwnerRequest::Enable { selection },
                Instant::now()
            )
            .await
            .endpoint
            .is_some()
        );
        let connections = &mut supervisor.active.as_mut().unwrap().connections;
        let control = connections.control.clone();
        let (view, view_retired) = oneshot::channel::<()>();
        connections.tasks.spawn(async move {
            let _view = view;
            pending::<()>().await;
        });
        let interface_lost = supervisor.platform.interface_lost.clone();
        let observations = supervisor.platform.observations.clone();
        let (requests, receiver) = owner_channel(1, &supervisor);
        let operation = async {
            let permit = control.revocation.read().await;
            let mut result = requests
                .submit(WifiOwnerRequest::Revoke {
                    device_id: Uuid::new_v4(),
                })
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(1), async {
                while control.revocation.try_read().is_ok() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("revoke waiting for the writer permit");
            interface_lost.set(true);

            assert!(
                tokio::time::timeout(REVALIDATE_INTERVAL + Duration::from_secs(1), view_retired)
                    .await
                    .expect("View retired on the interface timer")
                    .is_err()
            );
            assert!(observations.borrow().closes.contains(&"listener"));
            assert!(!control.listening.load(Ordering::Acquire));
            assert!(matches!(
                result.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));

            drop(permit);
            let reply = tokio::time::timeout(Duration::from_secs(1), result)
                .await
                .expect("revoke settled after release")
                .unwrap()
                .wifi_owner;
            assert_eq!(reply.endpoint, None);
            assert_eq!(reply.issue, Some(WifiListenerIssue::PhoneNotPaired));
            assert!(reply.pairing_unconfirmed);
            assert!(reply.candidates.is_empty());
            drop(requests);
        };
        tokio::join!(
            supervise(supervisor, receiver, || async { None }),
            operation
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_listener_expiry_during_durable_revoke_commit() {
        use crate::{
            catalog::{WifiPeerStore, wifi_peers},
            wifi_pairing::tests::CatalogFixture,
        };

        let catalog = CatalogFixture::new().await;
        let device_id = catalog.previous;
        let (committing, commit_blocked) = oneshot::channel();
        let (release_commit, release) = std::sync::mpsc::channel();
        WifiPeerStore::Installed(catalog.lane.clone())
            .run(move |db, _| {
                let mut committing = Some(committing);
                db.busy_handler(Some(move |_| {
                    committing.take().is_some_and(|committing| {
                        committing.send(()).is_ok()
                            && release.recv_timeout(Duration::from_secs(6)).is_ok()
                    })
                }))
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        let (mut supervisor, selection) = fixture();
        supervisor.pairing = catalog.pairing.clone();
        let enabled = owner(
            &mut supervisor,
            WifiOwnerRequest::Enable { selection },
            Instant::now(),
        )
        .await;
        assert!(enabled.endpoint.is_some());
        assert_eq!(enabled.paired_phone, Some(device_id));

        let mut reader = rusqlite::Connection::open(&catalog.db_path).unwrap();
        let read = reader.transaction().unwrap();
        assert_eq!(wifi_peers::active(&read).unwrap(), Some(device_id));
        let connections = &mut supervisor.active.as_mut().unwrap().connections;
        let control = connections.control.clone();
        let (view, view_retired) = oneshot::channel::<()>();
        connections.tasks.spawn(async move {
            let _view = view;
            pending::<()>().await;
        });
        let interface_lost = supervisor.platform.interface_lost.clone();
        let (requests, receiver) = owner_channel(1, &supervisor);
        let operation = async {
            let mut result = requests
                .submit(WifiOwnerRequest::Revoke { device_id })
                .await
                .unwrap();
            tokio::time::timeout(Duration::from_secs(1), commit_blocked)
                .await
                .unwrap()
                .unwrap();
            interface_lost.set(true);
            tokio::time::timeout(Duration::from_secs(1), async {
                let status = requests.submit(WifiOwnerRequest::Status {}).await.unwrap();
                let status = status.await.unwrap().wifi_owner;
                assert_eq!(status.endpoint, None);
                assert_eq!(status.issue, Some(WifiListenerIssue::InterfaceLost));
                assert!(view_retired.await.is_err());
            })
            .await
            .expect("listener and View retired while the commit was blocked");
            assert!(!control.listening.load(Ordering::Acquire));
            assert!(matches!(
                result.try_recv(),
                Err(oneshot::error::TryRecvError::Empty)
            ));
            read.commit().unwrap();
            release_commit.send(()).unwrap();

            let reply = tokio::time::timeout(Duration::from_secs(1), result)
                .await
                .unwrap()
                .unwrap()
                .wifi_owner;
            assert_eq!(reply.endpoint, None);
            assert_eq!(reply.issue, Some(WifiListenerIssue::InterfaceLost));
            assert_eq!(reply.paired_phone, None);
            assert!(!reply.pairing_unconfirmed);
            assert!(reply.pairing_catalog_confirmed);
            drop(requests);
        };
        tokio::join!(
            supervise(supervisor, receiver, || async { None }),
            operation
        );
        assert_eq!(wifi_peers::active(&reader).unwrap(), None);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_enable_order_fenced_across_disable() {
        use crate::{
            AgentLock, RESPONSE_LIMIT, WIFI_DISABLE_SOCKET,
            catalog::WifiPeerStore,
            connect_agent, connect_agent_socket,
            engine::Engine,
            model::Response,
            read_frame, serve_local_with_check_in,
            w4_review_gate::tests::{activate, fixture_gate},
            wifi_observer::tests::fixture_host_identity,
            wifi_owner_request,
            wifi_pairing::tests::CatalogFixture,
        };
        use std::{fs, os::unix::fs::PermissionsExt};
        use tokio::{io::AsyncWriteExt, task::LocalSet, time::timeout};

        let exercise = async {
            let catalog = CatalogFixture::new().await;
            let store = WifiPeerStore::Installed(catalog.lane.clone());
            store
                .run(|db, _| {
                    db.execute_batch(
                        "INSERT INTO workspaces (id, locator, canonical, device, inode)
                         VALUES ('workspace', '/workspace', '/workspace', zeroblob(8), zeroblob(8));
                         INSERT INTO sessions (id, workspace_id) VALUES ('session', 'workspace');
                         INSERT INTO runtime_attempts (id, session_id, target, nonce, generation, policy)
                         VALUES ('runtime', 'session', 'target', 'nonce', '{}', '{}');",
                    )
                    .unwrap();
                    Ok(())
                })
                .await
                .unwrap();

            let run = tempfile::tempdir_in("/tmp").unwrap();
            let directory = run.path().canonicalize().unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            let guard = Arc::new(AgentLock::acquire(&directory).unwrap());
            let engine = Engine::new("unused-tmux".into(), directory.join("tmux.sock"));
            let (mut supervisor, selection) = closed_ingress_fixture();
            let observations = supervisor.platform.observations.clone();
            supervisor.pairing = catalog.pairing.clone();
            let gate = fixture_gate();
            let guard_id = Uuid::new_v4();
            activate(&gate, guard_id, Instant::now());
            supervisor.review = Some(gate.clone());
            let (sender, receiver) = owner_channel(4, &supervisor);
            let host = fixture_host_identity();
            let task = tokio::task::spawn_local(supervise(supervisor, receiver, move || {
                std::future::ready(Some(host.clone()))
            }));
            let wifi = OwnerListener::for_fixture(sender, task, gate.clone());
            let server = tokio::spawn(serve_local_with_check_in(
                engine,
                guard,
                Some(catalog.lane.clone()),
                None,
                Some(wifi),
            ));
            while !directory.join("agent.sock").exists() {
                tokio::task::yield_now().await;
            }

            let enable = || WifiOwnerRequest::Enable {
                selection: selection.clone(),
            };
            let before = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                .await
                .unwrap();
            assert_eq!(before.endpoint, None);

            let delayed_request = OwnerRequestEnvelope {
                wifi_owner: enable(),
                owner_generation: Some(before.owner_generation),
            };
            let mut enable_frame = serde_json::to_vec(&delayed_request).unwrap();
            enable_frame.push(b'\n');
            let (release_delayed, wait_delayed) = oneshot::channel();
            let delayed_directory = directory.clone();
            let delayed = tokio::spawn(async move {
                wait_delayed.await.unwrap();
                crate::exchange::<_, Response>(&delayed_directory, &delayed_request).await
            });

            let mut late_reply = connect_agent(&directory).await.unwrap();
            late_reply.write_all(&enable_frame).await.unwrap();
            late_reply.readable().await.unwrap();
            assert_eq!(observations.borrow().binds.len(), 1);
            let mut lost = connect_agent_socket(&directory, WIFI_DISABLE_SOCKET)
                .await
                .unwrap();
            lost.write_all(b"{\"wifi_owner\":{\"op\":\"disable\"}}\n")
                .await
                .unwrap();
            lost.readable().await.unwrap();
            drop(lost);
            let disabled = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                .await
                .unwrap();
            assert_eq!(disabled.endpoint, None);
            assert_eq!(disabled.issue, None);
            assert_eq!(
                disabled.owner_generation.instance,
                before.owner_generation.instance
            );
            assert_eq!(
                disabled.owner_generation.revision,
                before.owner_generation.revision + 1
            );
            assert_eq!(observations.borrow().closes, ["listener"]);
            let closure = ListenerClosure {
                listener_generation: before.owner_generation,
                closed_generation: disabled.owner_generation,
            };
            assert_eq!(disabled.listener_closure, Some(closure));
            let retry = wifi_owner_request(&directory, WifiOwnerRequest::Disable {}, None)
                .await
                .unwrap();
            assert_eq!(retry.endpoint, None);
            assert_eq!(retry.issue, None);
            assert_eq!(retry.listener_closure, Some(closure));
            assert_eq!(
                retry.owner_generation.revision,
                disabled.owner_generation.revision + 1
            );
            assert_eq!(observations.borrow().closes, ["listener"]);
            release_delayed.send(()).unwrap();

            let old = read_frame(&mut late_reply, RESPONSE_LIMIT).await.unwrap();
            let old: OwnerEnvelope<WifiOwnerReply> = serde_json::from_slice(&old).unwrap();
            let endpoint = Some(SocketAddrV4::new(selection.address, PORT));
            assert_eq!(old.wifi_owner.endpoint, endpoint);
            assert_eq!(old.wifi_owner.issue, None);
            assert_eq!(old.wifi_owner.owner_generation, before.owner_generation);
            assert!(matches!(
                delayed.await.unwrap().unwrap(),
                Response::Error { message } if message == "Wi-Fi owner action was interrupted"
            ));
            let closed = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                .await
                .unwrap();
            assert_eq!(closed.endpoint, None);
            assert_eq!(closed.owner_generation, retry.owner_generation);
            assert_eq!(closed.listener_closure, Some(closure));
            assert!(
                wifi_owner_request(&directory, enable(), Some(disabled.owner_generation))
                    .await
                    .is_err()
            );
            assert_eq!(observations.borrow().binds.len(), 1);

            let revoked = wifi_owner_request(
                &directory,
                WifiOwnerRequest::Revoke {
                    device_id: catalog.previous,
                },
                None,
            )
            .await
            .unwrap();
            assert_eq!(revoked.issue, None);
            assert!(!revoked.pairing_unconfirmed);
            assert_eq!(revoked.paired_phone, None);
            assert_eq!(revoked.listener_closure, Some(closure));
            let retry = wifi_owner_request(&directory, WifiOwnerRequest::Disable {}, None)
                .await
                .unwrap();
            assert_eq!(retry.listener_closure, Some(closure));

            let fresh = wifi_owner_request(&directory, enable(), Some(retry.owner_generation))
                .await
                .unwrap();
            assert_eq!(fresh.endpoint, endpoint);
            assert_eq!(fresh.issue, None);
            assert_eq!(fresh.owner_generation, retry.owner_generation);
            assert_eq!(fresh.listener_closure, None);
            assert_eq!(observations.borrow().binds.len(), 2);
            let current = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                .await
                .unwrap();
            assert_eq!(current.endpoint, fresh.endpoint);
            assert_eq!(current.issue, None);
            assert_eq!(current.owner_generation, fresh.owner_generation);
            let replacement_closure =
                wifi_owner_request(&directory, WifiOwnerRequest::Disable {}, None)
                    .await
                    .unwrap();
            assert_eq!(
                replacement_closure.listener_closure,
                Some(ListenerClosure {
                    listener_generation: fresh.owner_generation,
                    closed_generation: replacement_closure.owner_generation,
                })
            );
            gate.close(guard_id);
            activate(&gate, Uuid::new_v4(), Instant::now());
            let replaced_guard = wifi_owner_request(&directory, WifiOwnerRequest::Disable {}, None)
                .await
                .unwrap();
            assert_eq!(replaced_guard.listener_closure, None);
            assert!(
                wifi_owner_request(
                    &directory,
                    enable(),
                    Some(replacement_closure.owner_generation)
                )
                .await
                .is_err()
            );
            assert_eq!(observations.borrow().closes, ["listener", "listener"]);
            store
                .run(|db, _| {
                    let state = db
                        .query_row(
                            "SELECT s.id, r.id, r.target, r.confirmed_exit
                             FROM sessions s JOIN runtime_attempts r ON r.session_id = s.id",
                            [],
                            |row| {
                                Ok((
                                    row.get::<_, String>(0)?,
                                    row.get::<_, String>(1)?,
                                    row.get::<_, String>(2)?,
                                    row.get::<_, Option<String>>(3)?,
                                ))
                            },
                        )
                        .unwrap();
                    assert_eq!(
                        state,
                        (
                            "session".to_owned(),
                            "runtime".to_owned(),
                            "target".to_owned(),
                            None
                        )
                    );
                    Ok(())
                })
                .await
                .unwrap();
            server.abort();
            assert!(server.await.unwrap_err().is_cancelled());
        };
        timeout(Duration::from_secs(8), LocalSet::new().run_until(exercise))
            .await
            .expect("delayed Wi-Fi owner IPC fixture timed out");
    }

    #[cfg(target_os = "macos")]
    struct OwnerIpcFixture {
        server: tokio::task::JoinHandle<anyhow::Result<()>>,
        handle: OwnerHandle,
        selection: WifiAddress,
        observations: Rc<RefCell<Observations>>,
        peers: mpsc::UnboundedSender<tokio::io::DuplexStream>,
    }

    #[cfg(target_os = "macos")]
    impl OwnerIpcFixture {
        async fn start(
            directory: &std::path::Path,
            guard: Arc<crate::AgentLock>,
            catalog: &crate::wifi_pairing::tests::CatalogFixture,
        ) -> Self {
            use crate::{
                LOCAL_REQUEST_SLOTS,
                engine::Engine,
                serve_local_with_check_in,
                w4_review_gate::tests::{activate, fixture_gate},
                wifi_observer::tests::fixture_host_identity,
            };

            let engine = Arc::new(Engine::new(
                "unused-tmux".into(),
                directory.join("tmux.sock"),
            ));
            let (mut supervisor, selection) = closed_ingress_fixture();
            let gate = fixture_gate();
            activate(&gate, Uuid::new_v4(), Instant::now());
            supervisor.pairing = catalog.pairing.clone();
            supervisor.review = Some(gate.clone());
            supervisor.observer = Some(InstalledObserver::for_listener(
                engine.clone(),
                catalog.lane.clone(),
            ));
            let (peers, accepted) = mpsc::unbounded_channel();
            supervisor.platform.peers = Some(accepted);
            let observations = supervisor.platform.observations.clone();
            let (handle, receiver) = owner_channel(LOCAL_REQUEST_SLOTS, &supervisor);
            let host = fixture_host_identity();
            let task = tokio::task::spawn_local(supervise(supervisor, receiver, move || {
                std::future::ready(Some(host.clone()))
            }));
            let wifi = OwnerListener::for_fixture(handle.clone(), task, gate);
            let mut server = tokio::spawn(serve_local_with_check_in(
                engine,
                guard,
                Some(catalog.lane.clone()),
                None,
                Some(wifi),
            ));
            while !directory.join("agent.sock").exists() {
                tokio::select! {
                    result = &mut server => panic!("Wi-Fi owner IPC fixture stopped during startup: {result:?}"),
                    _ = tokio::task::yield_now() => {},
                }
            }
            Self {
                server,
                handle,
                selection,
                observations,
                peers,
            }
        }

        fn enable(&self, generation: WifiOwnerGeneration) -> OwnerRequestEnvelope {
            OwnerRequestEnvelope {
                wifi_owner: WifiOwnerRequest::Enable {
                    selection: self.selection.clone(),
                },
                owner_generation: Some(generation),
            }
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_owner_disable_ingress_startup_failure() {
        use crate::{
            AgentLock, WIFI_DISABLE_SOCKET,
            model::{ProductRequest, ProductResponse, Response},
            product_request, wifi_owner_request,
            wifi_pairing::tests::CatalogFixture,
        };
        use std::{fs, os::unix::fs::PermissionsExt};
        use tokio::{net::UnixListener, task::LocalSet, time::timeout};

        let exercise = async {
            let run = tempfile::tempdir_in("/tmp").unwrap();
            let directory = run.path().canonicalize().unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            let guard = Arc::new(AgentLock::acquire(&directory).unwrap());
            let occupied = UnixListener::bind(directory.join(WIFI_DISABLE_SOCKET)).unwrap();
            let catalog = CatalogFixture::new().await;
            let fixture = OwnerIpcFixture::start(&directory, guard, &catalog).await;
            let status = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                .await
                .unwrap();
            assert_eq!(status.endpoint, None);
            assert_eq!(status.issue, Some(WifiListenerIssue::ListenerFailed));
            assert_eq!(status.owner_generation.revision, 1);
            let reply: Response =
                crate::exchange(&directory, &fixture.enable(status.owner_generation))
                    .await
                    .unwrap();
            assert!(
                matches!(reply, Response::Error { message } if message == "Wi-Fi owner action was interrupted")
            );
            assert!(fixture.observations.borrow().binds.is_empty());
            assert!(directory.join(WIFI_DISABLE_SOCKET).exists());
            assert!(matches!(
                product_request(&directory, &ProductRequest::CatalogReadiness {})
                    .await
                    .unwrap(),
                ProductResponse::Ready {}
            ));
            drop(occupied);
            fixture.server.abort();
            assert!(fixture.server.await.unwrap_err().is_cancelled());
        };
        timeout(Duration::from_secs(8), LocalSet::new().run_until(exercise))
            .await
            .expect("Disable ingress startup failure fixture timed out");
    }

    #[tokio::test]
    async fn w4_owner_enable_retries_are_bounded_by_running_identity_load() {
        static CAPACITY: Semaphore = Semaphore::const_new(1);

        let (supervisor, selection) = fixture();
        let observations = supervisor.platform.observations.clone();
        let (handle, requests) = owner_channel(1, &supervisor);
        let started = Arc::new(Notify::new());
        let loads = Arc::new(AtomicU64::new(0));
        let (release, wait_for_release) = std::sync::mpsc::channel();
        let wait_for_release = Cell::new(Some(wait_for_release));
        let load = || {
            let started = started.clone();
            let loads = loads.clone();
            let wait_for_release = wait_for_release.take();
            load_identity_blocking(&CAPACITY, move || {
                loads.fetch_add(1, Ordering::Relaxed);
                if let Some(wait_for_release) = wait_for_release {
                    started.notify_one();
                    wait_for_release.recv().ok()?;
                }
                let keys = FixtureIdentity(Slot::HostStatic, 1);
                load_or_create_identity(&keys, Slot::HostStatic)
                    .ok()
                    .map(Arc::new)
            })
        };
        let exercise = async {
            let enable = || WifiOwnerRequest::Enable {
                selection: selection.clone(),
            };
            let request = async |action| {
                handle
                    .submit(action)
                    .await
                    .unwrap()
                    .await
                    .unwrap()
                    .wifi_owner
            };

            let interrupted = handle.submit(enable()).await.unwrap();
            started.notified().await;
            assert_eq!(request(WifiOwnerRequest::Status {}).await.endpoint, None);
            assert_eq!(request(WifiOwnerRequest::Disable {}).await.endpoint, None);
            assert!(interrupted.await.is_err());

            for _ in 0..3 {
                let busy = request(enable()).await;
                assert_eq!(busy.endpoint, None);
                assert_eq!(busy.issue, Some(WifiListenerIssue::KeyStoreUnavailable));
                assert_eq!(loads.load(Ordering::Relaxed), 1);
                assert_eq!(request(WifiOwnerRequest::Status {}).await.endpoint, None);
                assert_eq!(request(WifiOwnerRequest::Disable {}).await.endpoint, None);
                assert!(observations.borrow().binds.is_empty());
            }

            release.send(()).unwrap();
            drop(release);
            drop(CAPACITY.acquire().await.unwrap());
            assert_eq!(request(WifiOwnerRequest::Status {}).await.endpoint, None);
            assert!(observations.borrow().binds.is_empty());

            let enabled = request(enable()).await;
            assert_eq!(
                enabled.endpoint,
                Some(SocketAddrV4::new(selection.address, PORT))
            );
            assert_eq!(enabled.issue, None);
            assert_eq!(loads.load(Ordering::Relaxed), 2);
            assert_eq!(observations.borrow().binds.len(), 1);
            drop(handle);
        };
        tokio::time::timeout(Duration::from_secs(5), async {
            tokio::join!(supervise(supervisor, requests, load), exercise);
        })
        .await
        .expect("Enable retry identity fixture timed out");
    }

    #[tokio::test]
    async fn w4_owner_disable_ingress_fences_pending_identity() {
        let (supervisor, selection) = fixture();
        let ingress = supervisor.disable_ingress.clone();
        let observations = supervisor.platform.observations.clone();
        let (handle, requests) = owner_channel(1, &supervisor);
        let keys = FixtureIdentity(Slot::HostStatic, 1);
        let identity = Arc::new(load_or_create_identity(&keys, Slot::HostStatic).unwrap());
        let loading = Arc::new(Notify::new());
        let loaded = Arc::new(Notify::new());
        let exercise = async {
            let enable = handle
                .submit(WifiOwnerRequest::Enable { selection })
                .await
                .unwrap();
            loading.notified().await;
            ingress.fail();
            ingress.open(DisableIngressState::Fixture);
            loaded.notify_one();
            assert!(enable.await.is_err());
            assert!(ingress.live().is_none());
            assert_eq!(handle.disable_revision(), 1);
            assert!(observations.borrow().binds.is_empty());
            drop(handle);
        };
        let load = || {
            let identity = identity.clone();
            let loading = loading.clone();
            let loaded = loaded.clone();
            async move {
                loading.notify_one();
                loaded.notified().await;
                Some(identity)
            }
        };
        tokio::time::timeout(Duration::from_secs(2), async {
            tokio::join!(supervise(supervisor, requests, load), exercise);
        })
        .await
        .expect("Disable ingress identity fixture timed out");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_owner_disable_ingress_terminal_failure() {
        exercise_disable_ingress_loss(DisableIngressLoss::AcceptFailure).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_runtime_admission_observes_disable_ingress_loss_during_review() {
        use crate::{
            AgentLock, WIFI_DISABLE_SOCKET,
            model::{Request, Response},
            request,
            w4_review_gate::tests::{activate_with_verification, fixture_gate},
            wifi_owner_request,
            wifi_pairing::tests::CatalogFixture,
        };
        use std::{fs, os::unix::fs::PermissionsExt, sync::mpsc as fixture_channel};
        use tokio::{task::LocalSet, time::timeout};

        timeout(
            Duration::from_secs(8),
            LocalSet::new().run_until(async {
                let run = tempfile::tempdir_in("/tmp").unwrap();
                let directory = run.path().canonicalize().unwrap();
                fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
                let guard = Arc::new(AgentLock::acquire(&directory).unwrap());
                let (fail, failed) = oneshot::channel();
                *guard.wifi_disable_accept_failure.lock().unwrap() = Some(failed);
                let catalog = CatalogFixture::new().await;
                let fixture = OwnerIpcFixture::start(&directory, guard, &catalog).await;
                let initial = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                    .await
                    .unwrap();
                let enable = fixture.enable(initial.owner_generation);
                assert!(
                    wifi_owner_request(&directory, enable.wifi_owner, enable.owner_generation)
                        .await
                        .unwrap()
                        .endpoint
                        .is_some()
                );

                let gate = fixture_gate();
                let (verifying, verification_started) = oneshot::channel();
                let before_verify = Arc::new(Mutex::new(
                    None::<(oneshot::Sender<()>, fixture_channel::Receiver<()>)>,
                ));
                let (resume, resumed) = fixture_channel::channel();
                activate_with_verification(&gate, Uuid::new_v4(), Instant::now(), {
                    let before_verify = before_verify.clone();
                    move || {
                        if let Some((verifying, resumed)) = before_verify.lock().unwrap().take() {
                            verifying.send(()).unwrap();
                            resumed.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                    }
                });
                let control = ListenerControl::for_enable(
                    Some(gate),
                    0,
                    0,
                    fixture.handle.disable_ingress.clone(),
                );
                assert!(control.runtime_live());
                *before_verify.lock().unwrap() = Some((verifying, resumed));
                let admission =
                    tokio::spawn(async move { control.listening.verify_runtime_write(true).await });
                verification_started.await.unwrap();

                let revision = fixture.handle.disable_revision();
                fail.send(()).unwrap();
                while directory.join(WIFI_DISABLE_SOCKET).exists() {
                    tokio::task::yield_now().await;
                }
                assert_eq!(fixture.handle.disable_revision(), revision + 1);
                assert!(matches!(
                    request(&directory, &Request::Health {}).await.unwrap(),
                    Response::Health {
                        remote_execution_enabled: false,
                        ..
                    }
                ));

                resume.send(()).unwrap();
                assert!(admission.await.unwrap().is_none());
                let status = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                    .await
                    .unwrap();
                assert_eq!(status.endpoint, None);
                assert_eq!(status.issue, Some(WifiListenerIssue::ListenerFailed));
                assert_eq!(fixture.observations.borrow().closes, ["listener"]);
                fixture.server.abort();
                assert!(fixture.server.await.unwrap_err().is_cancelled());
            }),
        )
        .await
        .expect("Disable ingress retirement blocked during review verification");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_listener_retires_before_slow_guest_verification_finishes() {
        use crate::{
            AgentLock, WIFI_DISABLE_SOCKET,
            engine::Engine,
            model::{Request, Response},
            request, serve_local_with_check_in,
            w4_review_gate::tests::{activate_with_verification, fixture_gate},
            wifi_observer::tests::{
                fixture_host_identity, listener_retirement_fixture, prepare_fixture_pin,
            },
            wifi_owner_request,
            wifi_pairing::tests::CatalogFixture,
        };
        use remote_sessions_protocol::wifi_wire::{
            Channel, Message, ObserverMessage, PinStatus, Role, WireError,
        };
        use std::{fs, os::unix::fs::PermissionsExt, sync::mpsc as fixture_channel};
        use tokio::{
            net::{TcpListener, TcpSocket, TcpStream},
            time::timeout,
        };

        struct Loopback(InterfaceAddress);

        impl Platform for Loopback {
            type Listener = TcpListener;
            type Stream = TcpStream;

            fn interfaces(&mut self) -> Vec<InterfaceAddress> {
                vec![self.0.clone()]
            }

            fn bind(
                &mut self,
                interface: &InterfaceAddress,
            ) -> io::Result<(TcpListener, SocketAddrV4)> {
                let socket = TcpSocket::new_v4()?;
                socket.bind((Ipv4Addr::LOCALHOST, 0).into())?;
                let listener = socket.listen(8)?;
                let endpoint =
                    SocketAddrV4::new(interface.selection.address, listener.local_addr()?.port());
                Ok((listener, endpoint))
            }

            async fn accept(listener: &TcpListener) -> io::Result<(TcpStream, SocketAddr)> {
                let (stream, peer) = listener.accept().await?;
                Ok((stream, SocketAddr::from(([192, 168, 42, 19], peer.port()))))
            }
        }

        for (lose_ingress, active_observer, hold_submission) in [
            (false, false, false),
            (true, false, false),
            (false, false, true),
            (true, false, true),
            (false, true, true),
            (true, true, true),
        ] {
            let exercise = async {
                let run = tempfile::tempdir_in("/tmp").unwrap();
                let directory = run.path().canonicalize().unwrap();
                fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
                let guard = Arc::new(AgentLock::acquire(&directory).unwrap());
                let (fail, failed) = oneshot::channel();
                *guard.wifi_disable_accept_failure.lock().unwrap() = Some(failed);
                let catalog = CatalogFixture::new().await;
                let gate = fixture_gate();
                let guard_id = Uuid::new_v4();
                let pause = Arc::new(Mutex::new(
                    None::<(oneshot::Sender<()>, fixture_channel::Receiver<()>)>,
                ));
                activate_with_verification(&gate, guard_id, Instant::now(), {
                    let pause = pause.clone();
                    move || {
                        let pause = pause.lock().unwrap().take();
                        if let Some((started, resumed)) = pause {
                            started.send(()).unwrap();
                            resumed.recv_timeout(Duration::from_secs(5)).unwrap();
                        }
                    }
                });
                let (fixture, selection) = closed_ingress_fixture();
                let platform = Loopback(fixture.platform.interfaces[0].clone());
                let mut supervisor = Supervisor::new(platform, catalog.pairing.clone());
                supervisor.review = Some(gate.clone());
                let engine = Arc::new(Engine::new(
                    "unused-tmux".into(),
                    directory.join("tmux.sock"),
                ));
                let observer_case = active_observer.then(|| {
                    let (observer, target, retired) =
                        listener_retirement_fixture(engine.clone(), catalog.lane.clone());
                    supervisor.observer = Some(observer);
                    (target, retired)
                });
                let control = ListenerControl::for_enable(
                    Some(gate.clone()),
                    0,
                    0,
                    supervisor.disable_ingress.clone(),
                );
                let submission = control.submission.clone();
                let (handle, receiver) = owner_channel(4, &supervisor);
                let host = fixture_host_identity();
                let task = tokio::spawn(supervise(supervisor, receiver, move || {
                    std::future::ready(Some(host.clone()))
                }));
                let wifi = OwnerListener::for_fixture(handle.clone(), task, gate.clone());
                let server = tokio::spawn(serve_local_with_check_in(
                    engine,
                    guard,
                    Some(catalog.lane.clone()),
                    None,
                    Some(wifi),
                ));
                while !directory.join("agent.sock").exists() {
                    tokio::task::yield_now().await;
                }
                let (reply, enabled) = oneshot::channel();
                assert!(
                    handle
                        .ordinary
                        .send(OwnerCall {
                            request: WifiOwnerRequest::Enable {
                                selection: selection.clone()
                            },
                            listener: Some(control),
                            disable_revision: handle.disable_revision(),
                            reply,
                        })
                        .await
                        .is_ok()
                );
                let enabled = enabled.await.unwrap().wifi_owner;
                let loopback = (Ipv4Addr::LOCALHOST, enabled.endpoint.unwrap().port());
                let peer = TcpStream::connect(loopback).await.unwrap();
                let phone_identity = load_or_create_identity(
                    &FixtureIdentity(Slot::PhoneStatic, 2),
                    Slot::PhoneStatic,
                )
                .unwrap();
                let mut phone = Channel::handshake(peer, Role::Phone, &phone_identity)
                    .await
                    .unwrap();
                phone
                    .send(Message::PhoneHello(PinStatus::NeedsHostPin))
                    .await
                    .unwrap();
                assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
                if let Some((target, _)) = &observer_case {
                    prepare_fixture_pin(&mut phone, &catalog.pairing).await;
                    phone.send(Message::PinStored).await.unwrap();
                    assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
                    assert!(phone.trial_connection_id().is_some());
                    phone
                        .send_observer(ObserverMessage::AttachObserver { target: *target })
                        .await
                        .unwrap();
                    assert!(matches!(
                        phone.next_observer_message().await,
                        Ok(ObserverMessage::ViewAttached { target: attached, .. }) if attached == *target
                    ));
                } else {
                    assert_eq!(
                        phone.next_pairing_message().await,
                        Ok(Message::PairingPending)
                    );
                }

                let (started, verifying) = oneshot::channel();
                let (resume, resumed) = fixture_channel::channel();
                let submission_check = if active_observer {
                    gate.before_runtime_verification(move || {
                        let _submission = hold_submission.then(|| submission.lock().unwrap());
                        started.send(()).unwrap();
                        let _ = resumed.recv_timeout(Duration::from_secs(5));
                    });
                    phone
                        .send_observer(ObserverMessage::ListManagedSessions { cursor: None })
                        .await
                        .unwrap();
                    None
                } else if hold_submission {
                    let gate = gate.clone();
                    Some(tokio::task::spawn_blocking(move || {
                        let _submission = submission.lock().unwrap();
                        *pause.lock().unwrap() = Some((started, resumed));
                        gate.snapshot(Instant::now()).active
                    }))
                } else {
                    *pause.lock().unwrap() = Some((started, resumed));
                    None
                };
                verifying.await.unwrap();

                let pending = timeout(
                    Duration::from_secs(2),
                    wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None),
                )
                .await
                .expect("Status must reply before verification resumes")
                .unwrap();
                assert_eq!(pending.endpoint, enabled.endpoint);
                assert_eq!(pending.owner_generation, enabled.owner_generation);
                assert_eq!(pending.pairing_handle.is_some(), !active_observer);

                let mut fail = Some(fail);
                let retire = async {
                    if lose_ingress {
                        fail.take().unwrap().send(()).unwrap();
                        while directory.join(WIFI_DISABLE_SOCKET).exists() {
                            tokio::task::yield_now().await;
                        }
                    } else {
                        let disabled =
                            wifi_owner_request(&directory, WifiOwnerRequest::Disable {}, None)
                                .await
                                .unwrap();
                        assert_eq!(disabled.endpoint, None);
                        assert_eq!(disabled.issue, None);
                        assert_eq!(
                            disabled.listener_closure.unwrap().listener_generation,
                            enabled.owner_generation
                        );
                    }
                    let status = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                        .await
                        .unwrap();
                    assert_eq!(status.endpoint, None);
                    assert_eq!(
                        status.issue,
                        lose_ingress.then_some(WifiListenerIssue::ListenerFailed)
                    );
                    assert_eq!(
                        status.owner_generation.revision,
                        enabled.owner_generation.revision + 1
                    );
                    assert_eq!(
                        TcpStream::connect(loopback).await.unwrap_err().kind(),
                        io::ErrorKind::ConnectionRefused
                    );
                    if let Some((_, retired)) = observer_case {
                        assert_eq!(phone.next_observer_message().await, Err(WireError::Closed));
                        retired.await;
                    } else {
                        assert_eq!(phone.next_pairing_message().await, Err(WireError::Closed));
                    }
                    assert!(matches!(
                        request(&directory, &Request::Health {}).await.unwrap(),
                        Response::Health {
                            remote_execution_enabled: false,
                            ..
                        }
                    ));
                    status
                };
                let status = timeout(Duration::from_secs(2), retire)
                    .await
                    .expect("listener retirement must settle before verification resumes");

                drop(fail);
                resume.send(()).unwrap();
                if let Some(check) = submission_check {
                    assert_eq!(check.await.unwrap(), Some(guard_id));
                }
                assert_eq!(gate.snapshot(Instant::now()).active, Some(guard_id));
                let settled = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                    .await
                    .unwrap();
                assert_eq!(settled.endpoint, None);
                assert_eq!(settled.owner_generation, status.owner_generation);
                assert_eq!(settled.issue, status.issue);
                assert_eq!(settled.listener_closure, status.listener_closure);
                let reopen = wifi_owner_request(
                    &directory,
                    WifiOwnerRequest::Enable { selection },
                    Some(settled.owner_generation),
                )
                .await;
                if lose_ingress {
                    assert!(reopen.is_err());
                } else {
                    let reopened = reopen.unwrap();
                    assert!(reopened.endpoint.is_some());
                    assert_eq!(reopened.issue, None);
                }
                server.abort();
                assert!(server.await.unwrap_err().is_cancelled());
            };
            timeout(Duration::from_secs(8), exercise).await.unwrap_or_else(|_| {
                panic!("retirement timed out with ingress loss {lose_ingress}, active observer {active_observer}, and submission held {hold_submission}")
            });
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_owner_disable_ingress_post_bind() {
        exercise_disable_ingress_loss(DisableIngressLoss::Unlink).await;
        exercise_disable_ingress_loss(DisableIngressLoss::Replace).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_owner_disable_ingress_saturation_retires_wifi() {
        exercise_disable_ingress_loss(DisableIngressLoss::Saturation).await;
    }

    #[cfg(target_os = "macos")]
    #[derive(Debug)]
    enum DisableIngressLoss {
        AcceptFailure,
        Unlink,
        Replace,
        Saturation,
    }

    #[cfg(target_os = "macos")]
    async fn exercise_disable_ingress_loss(loss: DisableIngressLoss) {
        use crate::{
            AgentLock, LOCAL_REQUEST_SLOTS, RESPONSE_LIMIT, WIFI_DISABLE_REQUEST_SLOTS,
            WIFI_DISABLE_SOCKET, connect_agent, connect_agent_socket,
            installed::file_identity,
            model::{Request, Response},
            read_frame, request,
            wifi_observer::tests::fixture_phone,
            wifi_owner_request,
            wifi_pairing::tests::CatalogFixture,
        };
        use remote_sessions_protocol::wifi_wire::{Message, PinStatus, WireError};
        use std::{fs, os::unix::fs::PermissionsExt};
        use tokio::{
            io::{AsyncWriteExt, duplex},
            net::UnixListener,
            task::{LocalSet, yield_now},
            time::timeout,
        };

        let exercise = async {
            let run = tempfile::tempdir_in("/tmp").unwrap();
            let directory = run.path().canonicalize().unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            let guard = Arc::new(AgentLock::acquire(&directory).unwrap());
            let fail = matches!(loss, DisableIngressLoss::AcceptFailure).then(|| {
                let (fail, failed) = oneshot::channel();
                *guard.wifi_disable_accept_failure.lock().unwrap() = Some(failed);
                fail
            });
            let catalog = CatalogFixture::new().await;
            let fixture = OwnerIpcFixture::start(&directory, guard, &catalog).await;
            let initial = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                .await
                .unwrap();
            assert_eq!(initial.endpoint, None);
            let enable = fixture.enable(initial.owner_generation);
            let enabled =
                wifi_owner_request(&directory, enable.wifi_owner, enable.owner_generation)
                    .await
                    .unwrap();
            assert_eq!(
                enabled.endpoint,
                Some(SocketAddrV4::new(fixture.selection.address, PORT))
            );
            let (phone_stream, host_stream) = duplex(256);
            fixture.peers.send(host_stream).unwrap();
            let mut phone = fixture_phone(phone_stream, PinStatus::NeedsHostPin).await;
            assert_eq!(
                phone.next_pairing_message().await,
                Ok(Message::PairingPending)
            );
            assert!(catalog.pairing.status().handle.is_some());

            let release = catalog.lane.hold_stop_worker_fixture(1).await;
            let mut revoke = connect_agent(&directory).await.unwrap();
            let mut frame = serde_json::to_vec(&OwnerEnvelope {
                wifi_owner: WifiOwnerRequest::Revoke {
                    device_id: catalog.previous,
                },
            })
            .unwrap();
            frame.push(b'\n');
            revoke.write_all(&frame).await.unwrap();
            while !catalog.lane.fixture_queue_full() {
                yield_now().await;
            }
            let stale_enable = fixture.enable(enabled.owner_generation);
            let mut queued = connect_agent(&directory).await.unwrap();
            let mut frame = serde_json::to_vec(&stale_enable).unwrap();
            frame.push(b'\n');
            queued.write_all(&frame).await.unwrap();
            while fixture.handle.ordinary.capacity() != LOCAL_REQUEST_SLOTS - 1 {
                yield_now().await;
            }

            let disable_path = directory.join(WIFI_DISABLE_SOCKET);
            let mut partial_disable = Vec::new();
            let replacement = match loss {
                DisableIngressLoss::AcceptFailure => {
                    fail.unwrap().send(()).unwrap();
                    None
                }
                DisableIngressLoss::Unlink => {
                    fs::remove_file(&disable_path).unwrap();
                    None
                }
                DisableIngressLoss::Replace => {
                    fs::rename(&disable_path, directory.join("old-wifi.sock")).unwrap();
                    let replacement = UnixListener::bind(&disable_path).unwrap();
                    fs::set_permissions(&disable_path, fs::Permissions::from_mode(0o600)).unwrap();
                    let identity = file_identity(&fs::symlink_metadata(&disable_path).unwrap());
                    Some((replacement, identity))
                }
                DisableIngressLoss::Saturation => {
                    let revision = fixture.handle.disable_revision();
                    for _ in 0..WIFI_DISABLE_REQUEST_SLOTS {
                        let mut stream = connect_agent_socket(&directory, WIFI_DISABLE_SOCKET)
                            .await
                            .unwrap();
                        stream
                            .write_all(br#"{"wifi_owner":{"op":"disable"}}"#)
                            .await
                            .unwrap();
                        partial_disable.push(stream);
                    }
                    let disable =
                        wifi_owner_request(&directory, WifiOwnerRequest::Disable {}, None);
                    assert!(
                        timeout(Duration::from_secs(2), disable)
                            .await
                            .expect("Disable must settle before incomplete frames time out")
                            .is_err()
                    );
                    assert_eq!(fixture.handle.disable_revision(), revision + 1);
                    None
                }
            };
            for mut stream in [revoke, queued] {
                let reply = read_frame(&mut stream, RESPONSE_LIMIT).await.unwrap();
                assert!(matches!(
                    serde_json::from_slice::<Response>(&reply).unwrap(),
                    Response::Error { message } if message == "Wi-Fi owner action was interrupted"
                ));
            }
            assert_eq!(phone.next_pairing_message().await, Err(WireError::Closed));
            assert!(catalog.pairing.status().handle.is_none());
            assert_eq!(fixture.observations.borrow().closes, ["listener"]);
            if let Some((_replacement, identity)) = &replacement {
                assert_eq!(
                    file_identity(&fs::symlink_metadata(&disable_path).unwrap()),
                    *identity
                );
            } else {
                assert!(!disable_path.exists());
            }

            let status = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                .await
                .unwrap();
            assert_eq!(status.endpoint, None);
            assert_eq!(status.issue, Some(WifiListenerIssue::ListenerFailed));
            assert_eq!(status.listener_closure, None);
            assert_eq!(
                status.owner_generation,
                WifiOwnerGeneration {
                    revision: enabled.owner_generation.revision + 1,
                    ..enabled.owner_generation
                }
            );
            for enable in [stale_enable, fixture.enable(status.owner_generation)] {
                let reply: Response = crate::exchange(&directory, &enable).await.unwrap();
                assert!(
                    matches!(reply, Response::Error { message } if message == "Wi-Fi owner action was interrupted")
                );
            }
            assert_eq!(fixture.observations.borrow().binds.len(), 1);
            assert!(catalog.lane.fixture_queue_full());
            assert!(matches!(
                request(&directory, &Request::Health {}).await.unwrap(),
                Response::Health {
                    remote_execution_enabled: false,
                    ..
                }
            ));
            drop(partial_disable);
            release.send(()).unwrap();
            while catalog.lane.fixture_queue_full() {
                yield_now().await;
            }
            assert_eq!(
                catalog.pairing.paired_phone().await,
                Ok(Some(catalog.previous))
            );
            fixture.server.abort();
            assert!(fixture.server.await.unwrap_err().is_cancelled());
        };
        timeout(Duration::from_secs(10), LocalSet::new().run_until(exercise))
            .await
            .unwrap_or_else(|_| panic!("Disable ingress {loss:?} fixture timed out"));
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_owner_disable_priority_under_ipc_saturation() {
        use crate::{
            AgentLock, LOCAL_REQUEST_SLOTS, REQUEST_LIMIT, RESPONSE_LIMIT, WIFI_DISABLE_SOCKET,
            connect_agent, connect_agent_socket,
            model::{ProductEnvelope, ProductResponse, Response},
            read_frame,
            wifi_observer::tests::fixture_phone,
            wifi_owner_request,
            wifi_pairing::tests::CatalogFixture,
        };
        use remote_sessions_protocol::wifi_wire::{Message, PinStatus, WireError};
        use std::{fs, os::unix::fs::PermissionsExt, path::Path};
        use tokio::{
            io::{AsyncReadExt, AsyncWriteExt, duplex},
            net::UnixStream,
            task::{LocalSet, yield_now},
            time::timeout,
        };

        async fn send(directory: &Path, frame: &[u8]) -> UnixStream {
            let mut stream = connect_agent(directory).await.unwrap();
            stream.write_all(frame).await.unwrap();
            stream.write_all(b"\n").await.unwrap();
            stream
        }

        async fn assert_closed_without_reply(mut stream: UnixStream) {
            match stream.read(&mut [0]).await {
                Ok(0) => {}
                Err(error) if error.kind() == io::ErrorKind::ConnectionReset => {}
                result => panic!("expected IPC to close without a reply, got {result:?}"),
            }
        }

        let exercise = async {
            let catalog = CatalogFixture::new().await;
            let run = tempfile::tempdir_in("/tmp").unwrap();
            let directory = run.path().canonicalize().unwrap();
            fs::set_permissions(&directory, fs::Permissions::from_mode(0o700)).unwrap();
            let guard = Arc::new(AgentLock::acquire(&directory).unwrap());
            let fixture = OwnerIpcFixture::start(&directory, guard, &catalog).await;
            let initial = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                .await
                .unwrap();
            assert_eq!(initial.endpoint, None);
            let generation = initial.owner_generation;
            let request = fixture.enable(generation);
            let enable_frame = serde_json::to_vec(&request).unwrap();
            let opened =
                wifi_owner_request(&directory, request.wifi_owner, request.owner_generation)
                    .await
                    .unwrap();
            assert_eq!(
                opened.endpoint,
                Some(SocketAddrV4::new(fixture.selection.address, PORT))
            );
            let (phone_stream, host_stream) = duplex(256);
            fixture.peers.send(host_stream).unwrap();
            let mut phone = fixture_phone(phone_stream, PinStatus::NeedsHostPin).await;
            assert_eq!(
                phone.next_pairing_message().await,
                Ok(Message::PairingPending)
            );
            assert!(catalog.pairing.status().handle.is_some());

            let ordinary = &fixture.handle.ordinary;
            let disable_metadata =
                fs::symlink_metadata(directory.join(WIFI_DISABLE_SOCKET)).unwrap();
            assert_eq!(disable_metadata.permissions().mode() & 0o777, 0o600);

            let release = catalog.lane.hold_stop_worker_fixture(2).await;
            let revoke_frame = serde_json::to_vec(&OwnerEnvelope {
                wifi_owner: WifiOwnerRequest::Revoke {
                    device_id: catalog.previous,
                },
            })
            .unwrap();
            let revoke = send(&directory, &revoke_frame).await;
            let mut product = send(&directory, br#"{"product":{"op":"catalog_readiness"}}"#).await;
            while !catalog.lane.fixture_queue_full() {
                yield_now().await;
            }
            let mut partial_enable = connect_agent(&directory).await.unwrap();
            partial_enable.write_all(&enable_frame).await.unwrap();
            let mut queued = vec![revoke];
            for _ in 0..LOCAL_REQUEST_SLOTS - 3 {
                queued.push(send(&directory, &enable_frame).await);
            }
            while ordinary.capacity() != 3 {
                yield_now().await;
            }

            for _ in 0..2 {
                let excess = UnixStream::connect(directory.join("agent.sock"))
                    .await
                    .unwrap();
                assert_closed_without_reply(excess).await;
            }

            let mut partial_disable = Vec::new();
            for frame in [b"{".as_slice(), br#"{"wifi_owner":{"op":"disable"}}"#] {
                let mut stream = connect_agent_socket(&directory, WIFI_DISABLE_SOCKET)
                    .await
                    .unwrap();
                stream.write_all(frame).await.unwrap();
                partial_disable.push(stream);
            }
            let disabled = timeout(
                Duration::from_secs(2),
                wifi_owner_request(&directory, WifiOwnerRequest::Disable {}, None),
            )
            .await
            .expect("Disable must settle before incomplete frames time out")
            .unwrap();
            assert_eq!(disabled.endpoint, None);
            assert_eq!(disabled.issue, None);
            assert_eq!(
                disabled.owner_generation,
                WifiOwnerGeneration {
                    revision: generation.revision + 1,
                    ..generation
                }
            );
            assert_eq!(fixture.observations.borrow().closes, ["listener"]);
            assert_eq!(
                disabled.listener_closure,
                Some(ListenerClosure {
                    listener_generation: opened.owner_generation,
                    closed_generation: disabled.owner_generation,
                })
            );
            for stream in partial_disable {
                assert_eq!(
                    stream.try_read(&mut [0]).unwrap_err().kind(),
                    io::ErrorKind::WouldBlock
                );
            }
            assert_eq!(phone.next_pairing_message().await, Err(WireError::Closed));
            assert!(catalog.pairing.status().handle.is_none());
            assert!(catalog.lane.fixture_queue_full());
            assert_eq!(
                product.try_read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );
            assert_eq!(
                partial_enable.try_read(&mut [0]).unwrap_err().kind(),
                io::ErrorKind::WouldBlock
            );

            partial_enable.write_all(b"\n").await.unwrap();
            queued.push(partial_enable);
            for mut stream in queued {
                let reply = read_frame(&mut stream, RESPONSE_LIMIT).await.unwrap();
                assert!(matches!(
                    serde_json::from_slice::<Response>(&reply).unwrap(),
                    Response::Error { message } if message == "Wi-Fi owner action was interrupted"
                ));
            }
            release.send(()).unwrap();
            let reply = read_frame(&mut product, RESPONSE_LIMIT).await.unwrap();
            assert_eq!(
                serde_json::from_slice::<ProductEnvelope<ProductResponse>>(&reply)
                    .unwrap()
                    .product,
                ProductResponse::Ready {}
            );
            let mut oversized = br#"{"wifi_owner":{"op":"disable"}}"#.to_vec();
            oversized.resize(REQUEST_LIMIT, b' ');
            for mut frame in [
                serde_json::to_vec(&fixture.enable(disabled.owner_generation)).unwrap(),
                br#"{"wifi_owner":{"op":"disable","extra":true}}"#.to_vec(),
                oversized,
            ] {
                frame.push(b'\n');
                let mut rejected = connect_agent_socket(&directory, WIFI_DISABLE_SOCKET)
                    .await
                    .unwrap();
                rejected.write_all(&frame).await.unwrap();
                assert_closed_without_reply(rejected).await;
            }

            let status = wifi_owner_request(&directory, WifiOwnerRequest::Status {}, None)
                .await
                .unwrap();
            assert_eq!(status.endpoint, None);
            assert_eq!(status.owner_generation, disabled.owner_generation);
            assert_eq!(fixture.observations.borrow().binds.len(), 1);
            fixture.server.abort();
            assert!(fixture.server.await.unwrap_err().is_cancelled());
            assert!(!directory.join(WIFI_DISABLE_SOCKET).exists());
        };
        timeout(Duration::from_secs(10), LocalSet::new().run_until(exercise))
            .await
            .expect("local IPC saturation fixture timed out");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_owner_disable_bypasses_blocked_store() {
        use crate::{
            engine::Engine,
            w4_review_gate::tests::{activate, fixture_gate},
            wifi_observer::tests::{fixture_host_identity, fixture_phone},
            wifi_pairing::tests::CatalogFixture,
        };
        use remote_sessions_protocol::wifi_wire::{Message, PinStatus, WireError};
        use tokio::{io::duplex, time::timeout};

        #[derive(Clone, Copy, Debug)]
        enum BlockedOwner {
            Approve,
            Revoke,
        }

        for blocked_owner in [BlockedOwner::Approve, BlockedOwner::Revoke] {
            timeout(Duration::from_secs(8), async {
                let catalog = CatalogFixture::new().await;
                let pairing = &catalog.pairing;
                let (mut supervisor, selection) = fixture();
                let successor = WifiAddress {
                    address: Ipv4Addr::new(192, 168, 42, 19),
                    ..selection.clone()
                };
                let enable = || WifiOwnerRequest::Enable {
                    selection: selection.clone(),
                };
                supervisor.pairing = pairing.clone();
                let gate = fixture_gate();
                activate(&gate, Uuid::new_v4(), Instant::now());
                supervisor.review = Some(gate);
                supervisor.observer = Some(InstalledObserver::for_listener(
                    Arc::new(Engine::new("unused-tmux".into(), "unused-socket".into())),
                    catalog.lane.clone(),
                ));
                let opened = owner(&mut supervisor, enable(), Instant::now()).await;
                assert_eq!(
                    opened.endpoint,
                    Some(SocketAddrV4::new(selection.address, PORT))
                );
                assert_eq!(
                    opened.candidates.as_slice(),
                    std::slice::from_ref(&selection)
                );
                supervisor.platform.interfaces.push(InterfaceAddress {
                    selection: successor.clone(),
                    netmask: Ipv4Addr::new(255, 255, 255, 0),
                });
                let active = supervisor.active.as_mut().unwrap();
                let control = active.connections.control.clone();
                let authority = active.connections.observer.clone().unwrap();
                assert!(authority.control().is_some());

                let host = fixture_host_identity();
                let (phone_stream, host_stream) = duplex(256);
                active.connections.start(host_stream, host.clone());
                let mut phone = fixture_phone(phone_stream, PinStatus::NeedsHostPin).await;
                assert_eq!(
                    phone.next_pairing_message().await,
                    Ok(Message::PairingPending)
                );
                phone.send(Message::PhoneConfirmed).await.unwrap();
                assert_eq!(
                    phone.next_pairing_message().await,
                    Ok(Message::PairingPending)
                );
                let pending = pairing.status();
                assert!(pending.phone_confirmed);
                let handle = pending.handle.unwrap();
                let fingerprint = phone.fingerprint();
                assert_eq!(pending.fingerprint.as_deref(), Some(fingerprint.as_str()));
                let approval = || WifiOwnerRequest::Approve {
                    handle,
                    fingerprint: fingerprint.clone(),
                };

                let observations = supervisor.platform.observations.clone();
                let (requests, receiver) = owner_channel(3, &supervisor);
                let operation = async {
                    let release = catalog.lane.hold_stop_worker_fixture(1).await;
                    let mut blocked = requests
                        .submit(match blocked_owner {
                            BlockedOwner::Approve => approval(),
                            BlockedOwner::Revoke => WifiOwnerRequest::Revoke {
                                device_id: catalog.previous,
                            },
                        })
                        .await
                        .unwrap();
                    while !catalog.lane.fixture_queue_full() {
                        tokio::task::yield_now().await;
                    }
                    if matches!(blocked_owner, BlockedOwner::Approve) {
                        phone
                            .send(Message::PhoneHello(PinStatus::NeedsHostPin))
                            .await
                            .unwrap();
                        assert_eq!(phone.next_pairing_message().await, Ok(Message::HostHello));
                    }
                    let status = requests.submit(WifiOwnerRequest::Status {}).await.unwrap();
                    assert_eq!(status.await.unwrap().wifi_owner.endpoint, opened.endpoint);
                    let queued = [
                        requests.submit(enable()).await.unwrap(),
                        requests.submit(approval()).await.unwrap(),
                        requests
                            .submit(WifiOwnerRequest::Revoke {
                                device_id: catalog.previous,
                            })
                            .await
                            .unwrap(),
                    ];
                    let mut waiting_enable = Box::pin(requests.submit(enable()));
                    tokio::select! {
                        biased;
                        _ = &mut waiting_enable => panic!("the ordinary queue should be full"),
                        _ = std::future::ready(()) => {}
                    }
                    assert!(matches!(
                        blocked.try_recv(),
                        Err(oneshot::error::TryRecvError::Empty)
                    ));
                    let disabled = requests.submit(WifiOwnerRequest::Disable {}).await.unwrap();
                    let closed = disabled.await.unwrap().wifi_owner;
                    assert!(matches!(
                        blocked.try_recv(),
                        Err(oneshot::error::TryRecvError::Closed)
                    ));
                    assert_eq!(closed.endpoint, None);
                    assert_eq!(closed.candidates, [selection.clone(), successor.clone()]);
                    assert_eq!(closed.issue, None);
                    assert_eq!(closed.pairing_handle, None);
                    assert_eq!(closed.pairing_fingerprint, None);
                    assert!(!closed.pairing_phone_confirmed);
                    assert_eq!(closed.paired_phone, None);
                    assert_eq!(observations.borrow().closes, ["listener"]);
                    assert_eq!(observations.borrow().interface_reads_after_close, 0);
                    assert!(!control.listening.load(Ordering::Acquire));
                    assert!(authority.control().is_none());
                    assert_eq!(phone.next_pairing_message().await, Err(WireError::Closed));
                    assert!(pairing.status().handle.is_none());
                    for old in queued {
                        assert!(old.await.is_err());
                    }
                    assert!(waiting_enable.await.unwrap().await.is_err());
                    assert!(catalog.lane.fixture_queue_full());
                    assert_eq!(observations.borrow().binds.len(), 1);
                    release.send(()).unwrap();
                    while catalog.lane.fixture_queue_full() {
                        tokio::task::yield_now().await;
                    }
                    catalog.lane.run(|_, _| Ok(())).await.unwrap();

                    loop {
                        let status = requests.submit(WifiOwnerRequest::Status {}).await.unwrap();
                        let status = status.await.unwrap().wifi_owner;
                        assert_eq!(status.endpoint, None);
                        assert_eq!(status.pairing_handle, None);
                        if status.paired_phone == Some(catalog.previous) {
                            break;
                        }
                        tokio::task::yield_now().await;
                    }
                    let enabled = requests
                        .submit(WifiOwnerRequest::Enable {
                            selection: successor.clone(),
                        })
                        .await
                        .unwrap();
                    let enabled = enabled.await.unwrap().wifi_owner;
                    assert_eq!(
                        enabled.endpoint,
                        Some(SocketAddrV4::new(successor.address, PORT))
                    );
                    assert_eq!(enabled.issue, None);
                    assert_eq!(enabled.pairing_handle, None);
                    assert_eq!(enabled.paired_phone, Some(catalog.previous));
                    assert_eq!(observations.borrow().binds.len(), 2);
                    assert!(!control.runtime_live());
                    assert!(authority.control().is_none());

                    let stale = requests.submit(approval()).await.unwrap();
                    let stale = stale.await.unwrap().wifi_owner;
                    assert_eq!(stale.issue, Some(WifiListenerIssue::PairingNotPending));
                    assert_eq!(stale.endpoint, enabled.endpoint);
                    assert_eq!(stale.pairing_handle, None);
                    assert_eq!(stale.paired_phone, Some(catalog.previous));
                    drop(requests);
                };
                tokio::join!(
                    supervise(supervisor, receiver, || std::future::ready(Some(
                        host.clone()
                    ))),
                    operation,
                );
            })
            .await
            .unwrap_or_else(|_| panic!("Disable fixture timed out with {blocked_owner:?} blocked"));
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_pairing_expiry_during_admitted_commit() {
        use crate::{
            engine::Engine,
            w4_review_gate::tests::{activate, fixture_gate},
            wifi_observer::tests::{fixture_host_identity, fixture_phone, prepare_fixture_pin},
            wifi_pairing::{ActivationPoint, tests::CatalogFixture},
        };
        use remote_sessions_protocol::wifi_wire::{Message, ObserverMessage, PinStatus, WireError};
        use tokio::io::{AsyncReadExt, duplex};

        tokio::time::timeout(Duration::from_secs(8), async {
            let catalog = CatalogFixture::new().await;
            let pairing = &catalog.pairing;
            let (mut supervisor, selection) = fixture();
            supervisor.pairing = pairing.clone();
            let gate = fixture_gate();
            let now = Instant::now();
            activate(&gate, Uuid::new_v4(), now);
            supervisor.review = Some(gate);
            supervisor.observer = Some(InstalledObserver::for_listener(
                Arc::new(Engine::new("unused-tmux".into(), "unused-socket".into())),
                catalog.lane.clone(),
            ));
            let enabled = owner(
                &mut supervisor,
                WifiOwnerRequest::Enable {
                    selection: selection.clone(),
                },
                now,
            )
            .await;
            assert!(enabled.endpoint.is_some());
            assert_eq!(enabled.paired_phone, Some(catalog.previous));

            let active = supervisor.active.as_mut().unwrap();
            let expires = active.revalidate_at;
            let control = active.connections.control.clone();
            let authority = active.connections.observer.clone().unwrap();
            assert!(control.runtime_live());
            assert!(authority.control().is_some());

            let host = fixture_host_identity();
            let (phone_stream, host_stream) = duplex(256);
            active.connections.start(host_stream, host.clone());
            let mut phone = fixture_phone(phone_stream, PinStatus::NeedsHostPin).await;
            prepare_fixture_pin(&mut phone, pairing).await;
            let (mut other_phone, other_host) = duplex(256);
            active.connections.start(other_host, host.clone());
            let (blocked, release) =
                pairing.block_activation_fixture(ActivationPoint::AfterAdmission);
            phone.send(Message::PinStored).await.unwrap();
            blocked.await.unwrap();

            catalog.assert_retirement_locks_free(&control);
            supervisor.platform.interface_lost.set(true);
            supervisor.revalidate(expires);
            assert!(supervisor.active.is_none());
            assert_eq!(supervisor.issue, Some(WifiListenerIssue::InterfaceLost));
            assert_eq!(
                supervisor.platform.observations.borrow().closes,
                ["listener"]
            );
            assert!(!control.listening.load(Ordering::Acquire));
            assert!(!control.runtime_live());
            assert_eq!(phone.next_pairing_message().await, Err(WireError::Closed));
            assert!(pairing.status().handle.is_none());
            assert_eq!(other_phone.read(&mut [0]).await.unwrap(), 0);
            let denied = authority
                .inventory(None)
                .await
                .err()
                .expect("retired inventory denied");
            assert_eq!(denied.to_string(), "Reviewed Wi-Fi listener unavailable");
            assert!(authority.control().is_none());

            release.send(()).unwrap();
            let approved = pairing.paired_phone().await.unwrap().unwrap();
            assert_ne!(approved, catalog.previous);
            assert!(!control.runtime_live());
            assert!(authority.control().is_none());
            assert!(pairing.status().handle.is_none());

            supervisor.platform.interface_lost.set(false);
            let enabled = owner(
                &mut supervisor,
                WifiOwnerRequest::Enable { selection },
                Instant::now(),
            )
            .await;
            assert!(enabled.endpoint.is_some());
            assert_eq!(enabled.paired_phone, Some(approved));
            let connections = &mut supervisor.active.as_mut().unwrap().connections;
            assert!(!Arc::ptr_eq(&connections.control, &control));
            let (phone_stream, host_stream) = duplex(256);
            connections.start(host_stream, host);
            let mut successor = fixture_phone(phone_stream, PinStatus::PinnedMatch).await;
            assert_eq!(
                successor.next_pairing_message().await,
                Ok(Message::HostHello)
            );
            successor
                .send_observer(ObserverMessage::ListManagedSessions { cursor: None })
                .await
                .unwrap();
            assert_eq!(
                successor.next_observer_message().await,
                Ok(ObserverMessage::SessionInventory {
                    rows: Vec::new(),
                    next_cursor: None,
                })
            );
            assert!(!control.runtime_live());
            assert!(authority.control().is_none());
        })
        .await
        .expect("interface expiry fixture timed out");
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_listener_retires_guard_before_admission() {
        use crate::{
            w4_review_gate::tests::{activate, fixture_gate},
            wifi_observer::tests::{fixture_host_identity, fixture_phone},
        };
        use remote_sessions_protocol::wifi_wire::{Message, PinStatus, WireError};
        use tokio::{io::duplex, time::timeout};

        timeout(Duration::from_secs(5), async {
            let (mut supervisor, selection) = fixture();
            let gate = fixture_gate();
            supervisor.review = Some(gate.clone());
            let enable = || WifiOwnerRequest::Enable {
                selection: selection.clone(),
            };
            let initial = owner(&mut supervisor, enable(), Instant::now()).await;
            assert!(initial.endpoint.is_some());
            let observations = supervisor.platform.observations.clone();
            let connections = &mut supervisor.active.as_mut().unwrap().connections;
            let control = connections.control.clone();
            assert!(control.admission() == RuntimeAdmission::ReviewHold);
            let host = fixture_host_identity();
            let (phone_stream, host_stream) = duplex(256);
            connections.start(host_stream, host.clone());
            let mut phone = fixture_phone(phone_stream, PinStatus::NeedsHostPin).await;
            assert_eq!(
                phone.next_pairing_message().await,
                Ok(Message::PairingPending)
            );

            let (requests, receiver) = owner_channel(1, &supervisor);
            let queued_enable = requests.submit(enable()).await.unwrap();
            let delayed_enable = serde_json::to_vec(&OwnerRequestEnvelope {
                wifi_owner: enable(),
                owner_generation: Some(initial.owner_generation),
            })
            .unwrap();
            let pause_identity_load =
                Cell::<Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>>::new(None);
            // @invariant: Activate and retire the first guard without sampling it.
            let first = Uuid::new_v4();
            activate(&gate, first, Instant::now());
            gate.close(first);
            let replacement = Uuid::new_v4();
            activate(&gate, replacement, Instant::now());

            let operation = async {
                assert_eq!(phone.next_pairing_message().await, Err(WireError::Closed));
                assert_eq!(observations.borrow().closes, ["listener"]);
                assert!(!control.runtime_live());
                let rejected = queued_enable.await.unwrap().wifi_owner;
                assert_eq!(rejected.endpoint, None);
                assert_eq!(rejected.issue, Some(WifiListenerIssue::PairingUnavailable));

                let delayed = requests
                    .call(
                        serde_json::from_slice(&delayed_enable).unwrap(),
                        requests.disable_revision(),
                    )
                    .await
                    .unwrap_err();
                assert_eq!(delayed.to_string(), "Wi-Fi owner action was interrupted");

                let enable_at = async |generation| {
                    let reply = requests
                        .call(
                            OwnerRequestEnvelope {
                                wifi_owner: enable(),
                                owner_generation: Some(generation),
                            },
                            requests.disable_revision(),
                        )
                        .await?;
                    let reply: OwnerEnvelope<WifiOwnerReply> = serde_json::from_slice(&reply)?;
                    Ok::<_, anyhow::Error>(reply.wifi_owner)
                };
                let request = async |request| {
                    requests
                        .submit(request)
                        .await
                        .unwrap()
                        .await
                        .unwrap()
                        .wifi_owner
                };
                let retired = request(WifiOwnerRequest::Status {}).await;
                assert_eq!(retired.endpoint, None);
                assert_eq!(retired.issue, Some(WifiListenerIssue::PairingUnavailable));
                assert!(retired.pairing_handle.is_none());
                assert_eq!(
                    retired.owner_generation,
                    WifiOwnerGeneration {
                        revision: initial.owner_generation.revision + 1,
                        ..initial.owner_generation
                    }
                );
                assert_eq!(observations.borrow().binds.len(), 1);

                let enabled = enable_at(retired.owner_generation).await.unwrap();
                assert_eq!(enabled.endpoint, initial.endpoint);
                assert_eq!(enabled.issue, None);
                assert_eq!(enabled.owner_generation, retired.owner_generation);
                assert_eq!(observations.borrow().binds.len(), 2);
                assert!(enable_at(initial.owner_generation).await.is_err());
                assert_eq!(observations.borrow().binds.len(), 2);

                gate.close(first);
                assert_eq!(gate.snapshot(Instant::now()).active, Some(replacement));
                assert_eq!(
                    request(WifiOwnerRequest::Status {}).await.endpoint,
                    enabled.endpoint
                );
                assert!(!control.runtime_live());
                assert_eq!(observations.borrow().closes, ["listener"]);

                let disabled = request(WifiOwnerRequest::Disable {}).await;
                assert_eq!(disabled.endpoint, None);
                assert_eq!(
                    disabled.owner_generation,
                    WifiOwnerGeneration {
                        revision: enabled.owner_generation.revision + 1,
                        ..enabled.owner_generation
                    }
                );
                assert!(enable_at(enabled.owner_generation).await.is_err());
                assert_eq!(observations.borrow().binds.len(), 2);
                assert_eq!(observations.borrow().closes, ["listener", "listener"]);
                let (started, wait_for_start) = oneshot::channel();
                let (resume, wait_for_resume) = oneshot::channel();
                pause_identity_load.set(Some((started, wait_for_resume)));
                let (interrupted, ()) = tokio::join!(enable_at(disabled.owner_generation), async {
                    wait_for_start.await.unwrap();
                    gate.close(replacement);
                    activate(&gate, Uuid::new_v4(), Instant::now());
                    resume.send(()).unwrap();
                });
                let interrupted = interrupted.unwrap();
                assert_eq!(interrupted.endpoint, None);
                assert_eq!(
                    interrupted.issue,
                    Some(WifiListenerIssue::PairingUnavailable)
                );
                assert_eq!(
                    interrupted.owner_generation,
                    WifiOwnerGeneration {
                        revision: disabled.owner_generation.revision + 1,
                        ..disabled.owner_generation
                    }
                );
                assert_eq!(observations.borrow().binds.len(), 2);

                let current = request(WifiOwnerRequest::Status {}).await;
                assert_eq!(current.owner_generation, interrupted.owner_generation);
                assert_eq!(current.endpoint, None);
                let reopened = enable_at(current.owner_generation).await.unwrap();
                assert_eq!(reopened.endpoint, enabled.endpoint);
                assert_eq!(reopened.issue, None);
                assert_eq!(reopened.owner_generation, current.owner_generation);
                assert_eq!(observations.borrow().binds.len(), 3);
                drop(requests);
            };
            tokio::join!(
                supervise(supervisor, receiver, || {
                    let pause = pause_identity_load.take();
                    let host = host.clone();
                    async move {
                        if let Some((started, resume)) = pause {
                            started.send(()).unwrap();
                            resume.await.unwrap();
                        }
                        Some(host)
                    }
                }),
                operation
            );
        })
        .await
        .expect("pre-admission guard retirement fixture timed out");
    }

    pub(crate) async fn review_loss_only_retires_trial() {
        use crate::w4_review_gate::tests::{activate, fixture_gate};
        let now = Instant::now();
        let id = Uuid::from_u128(91);
        let gate = fixture_gate();
        let (mut supervisor, selection) = fixture();
        assert!(!ListenerControl::new(None).runtime_live());
        supervisor.review = Some(gate.clone());
        let mac_local = supervisor.platform.socket("mac-local-view");
        let runtime = supervisor.platform.socket("runtime");
        let enable = |selection| WifiOwnerRequest::Enable { selection };
        assert!(
            owner(&mut supervisor, enable(selection.clone()), now)
                .await
                .endpoint
                .is_some()
        );
        let trial = &mut supervisor.active.as_mut().unwrap().connections;
        let control = trial.control.clone();
        assert!(!control.runtime_live());
        activate(&gate, id, now);
        assert!(control.runtime_live());
        struct PhoneEffect(Option<tokio::sync::oneshot::Sender<()>>);
        impl Drop for PhoneEffect {
            fn drop(&mut self) {
                let _ = self.0.take().unwrap().send(());
            }
        }
        let (view, view_retired) = tokio::sync::oneshot::channel();
        let (grant, grant_released) = tokio::sync::oneshot::channel();
        let view = PhoneEffect(Some(view));
        let grant = PhoneEffect(Some(grant));
        trial.tasks.spawn(async move {
            let _attachments = (view, grant);
            std::future::pending::<()>().await;
        });
        gate.close(id);
        assert!(!control.runtime_live());
        // @invariant: A fresh verified guard cannot revive this listener generation.
        activate(&gate, Uuid::from_u128(92), now);
        assert!(!control.runtime_live());
        supervisor.retire_review();
        assert!(
            owner(&mut supervisor, WifiOwnerRequest::Status {}, now)
                .await
                .endpoint
                .is_none()
        );
        let (view_retired, grant_released) = tokio::time::timeout(Duration::from_secs(1), async {
            tokio::join!(view_retired, grant_released)
        })
        .await
        .expect("trial cleanup completed");
        view_retired.unwrap();
        grant_released.unwrap();
        let observations = supervisor.platform.observations.borrow();
        assert!(observations.closes.contains(&"listener"));
        assert!(!observations.closes.contains(&mac_local.name));
        assert!(!observations.closes.contains(&runtime.name));
    }

    #[tokio::test]
    async fn w4_native_encrypted_connection() {
        use remote_sessions_core::wifi::{ConnectionState, PhoneConnection};
        use tokio::{io::duplex, time::timeout};

        let (mut supervisor, selection) = fixture();
        let now = Instant::now();
        assert!(
            owner(&mut supervisor, WifiOwnerRequest::Enable { selection }, now)
                .await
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
            let ConnectionState::PairingPending { fingerprint, .. } = &*state else {
                panic!("expected only pairing status, got {state:?}");
            };
            fingerprint.clone()
        })
        .await
        .unwrap();
        assert_eq!(
            owner(&mut supervisor, WifiOwnerRequest::Status {}, now)
                .await
                .pairing_fingerprint,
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

        let disabled = owner(&mut supervisor, WifiOwnerRequest::Disable {}, now).await;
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

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_pairing_repeated_disable_preserves_exact_revoke_settlement() {
        use crate::{
            catalog::WifiPeerStore,
            w4_review_gate::tests::{activate, fixture_gate},
            wifi_pairing::tests::CatalogFixture,
        };
        use tokio::time::timeout;

        #[derive(Clone, Copy, Debug, Eq, PartialEq)]
        enum Settlement {
            Confirmed,
            StillApproved,
            ClosureRetired,
        }

        for settlement in [
            Settlement::Confirmed,
            Settlement::StillApproved,
            Settlement::ClosureRetired,
        ] {
            timeout(Duration::from_secs(8), async {
                let catalog = CatalogFixture::new().await;
                let device_id = catalog.previous;
                let store = WifiPeerStore::Installed(catalog.lane.clone());
                if settlement == Settlement::StillApproved {
                    store
                        .run(|db, _| {
                            db.execute_batch(
                                "CREATE TEMP TRIGGER fixture_keep_approved
                                 AFTER UPDATE OF revoked ON wifi_peers WHEN NEW.revoked = 1 BEGIN
                                     UPDATE wifi_peers SET revoked = 0 WHERE device_id = NEW.device_id;
                                 END;",
                            )
                            .unwrap();
                            Ok(())
                        })
                        .await
                        .unwrap();
                }

                let (mut supervisor, selection) = fixture();
                supervisor.pairing = catalog.pairing.clone();
                let gate = fixture_gate();
                let guard_id = Uuid::new_v4();
                activate(&gate, guard_id, Instant::now());
                supervisor.review = Some(gate.clone());
                let (observations, mut observed) = mpsc::unbounded_channel();
                supervisor.revocation_observations = Some(observations);
                let enable = || WifiOwnerRequest::Enable {
                    selection: selection.clone(),
                };
                let enabled = owner(&mut supervisor, enable(), Instant::now()).await;
                assert!(enabled.endpoint.is_some());
                assert_eq!(enabled.paired_phone, Some(device_id));
                let platform = supervisor.platform.observations.clone();
                let (requests, receiver) = owner_channel(1, &supervisor);
                let operation = async {
                    let request = async |action| {
                        requests.submit(action).await.unwrap().await.unwrap().wifi_owner
                    };
                    let disabled = request(WifiOwnerRequest::Disable {}).await;
                    let closure = ListenerClosure {
                        listener_generation: enabled.owner_generation,
                        closed_generation: disabled.owner_generation,
                    };
                    assert_eq!(disabled.listener_closure, Some(closure));
                    let (paused, release) = catalog.pairing.block_revoke_fixture();
                    let mut revoke = requests
                        .submit(WifiOwnerRequest::Revoke { device_id })
                        .await
                        .unwrap();
                    paused.await.unwrap();
                    let readback = store
                        .run(move |db, _| {
                            Ok(db
                                .query_row(
                                    "SELECT revoked FROM wifi_peers WHERE device_id = ?1",
                                    [device_id.to_string()],
                                    |row| row.get::<_, bool>(0),
                                )
                                .unwrap())
                        })
                        .await
                        .unwrap();
                    assert_eq!(readback, settlement != Settlement::StillApproved);

                    let stale_enable = requests.submit(enable()).await.unwrap();
                    let retry = timeout(crate::IO_TIMEOUT, request(WifiOwnerRequest::Disable {}))
                        .await
                        .expect("Disable must reply while revoke settlement is paused");
                    assert_eq!(retry.endpoint, None);
                    assert_eq!(retry.issue, None);
                    assert_eq!(retry.listener_closure, Some(closure));
                    assert_eq!(
                        retry.owner_generation.revision,
                        disabled.owner_generation.revision + 1
                    );
                    assert!(matches!(
                        revoke.try_recv(),
                        Err(oneshot::error::TryRecvError::Empty)
                    ));
                    assert!(matches!(
                        observed.try_recv(),
                        Err(mpsc::error::TryRecvError::Empty)
                    ));

                    if settlement == Settlement::ClosureRetired {
                        gate.close(guard_id);
                    }
                    let last = request(WifiOwnerRequest::Disable {}).await;
                    assert_eq!(last.endpoint, None);
                    assert_eq!(
                        last.listener_closure,
                        (settlement != Settlement::ClosureRetired).then_some(closure)
                    );
                    if settlement == Settlement::ClosureRetired {
                        assert!(revoke.await.is_err());
                    } else {
                        release.send(()).unwrap();
                        let reply = revoke.await.unwrap().wifi_owner;
                        assert_eq!(reply.owner_generation, last.owner_generation);
                        assert_eq!(reply.listener_closure, Some(closure));
                        assert!(reply.pairing_catalog_confirmed);
                        if settlement == Settlement::Confirmed {
                            assert_eq!(reply.issue, None);
                            assert_eq!(reply.paired_phone, None);
                            assert!(!reply.pairing_unconfirmed);
                            assert_eq!(
                                observed.try_recv().unwrap(),
                                RevocationObservation {
                                    approved_phone_id: device_id.simple().to_string(),
                                    disposition: "revoked",
                                    owner_generation: closure.closed_generation,
                                    listener_closure: closure,
                                }
                            );
                            let retry = request(WifiOwnerRequest::Revoke { device_id }).await;
                            assert_eq!(retry.issue, Some(WifiListenerIssue::PhoneNotPaired));
                        } else {
                            assert_eq!(reply.issue, Some(WifiListenerIssue::PairingUnavailable));
                            assert_eq!(reply.paired_phone, Some(device_id));
                            assert!(reply.pairing_unconfirmed);
                        }
                    }
                    assert!(stale_enable.await.is_err());
                    assert_eq!(platform.borrow().binds.len(), 1);
                    assert!(matches!(
                        observed.try_recv(),
                        Err(mpsc::error::TryRecvError::Empty)
                    ));
                    drop(requests);
                };
                tokio::join!(
                    supervise(supervisor, receiver, || async { None }),
                    operation
                );
            })
            .await
            .unwrap_or_else(|_| panic!("revoke settlement fixture timed out for {settlement:?}"));
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w4_pairing_durable_revocation_observation() {
        use crate::{
            catalog::WifiPeerStore,
            w4_review_gate::tests::{activate, fixture_gate},
            wifi_pairing::tests::CatalogFixture,
        };
        use tokio::{task::yield_now, time::timeout};

        async fn settle_revoke(
            supervisor: &mut Supervisor<FakePlatform>,
            device_id: Uuid,
        ) -> (WifiOwnerReply, Option<RevocationObservation>) {
            let now = Instant::now();
            let (outcome, paired) = supervisor
                .pairing_work(WifiOwnerRequest::Revoke { device_id }, now)
                .await;
            let confirmed = outcome.revocation.and_then(Result::ok);
            let reply = supervisor
                .finish_owner(outcome, Some(paired), None, now)
                .wifi_owner;
            let observation = supervisor.revocation_observation(confirmed, &reply);
            (reply, observation)
        }

        let catalog = CatalogFixture::new().await;
        let store = WifiPeerStore::Installed(catalog.lane.clone());
        let (mut supervisor, selection) = fixture();
        supervisor.pairing = catalog.pairing.clone();
        let guard = fixture_gate();
        let guard_id = Uuid::new_v4();
        activate(&guard, guard_id, Instant::now());
        supervisor.review = Some(guard.clone());
        let enabled = owner(
            &mut supervisor,
            WifiOwnerRequest::Enable { selection },
            Instant::now(),
        )
        .await;
        assert!(enabled.endpoint.is_some());
        assert!(
            supervisor
                .revocation_observation(Some(catalog.previous), &enabled)
                .is_none()
        );
        let disabled = supervisor.disable().wifi_owner;
        assert_eq!(disabled.endpoint, None);
        let retry = supervisor.disable().wifi_owner;
        assert_eq!(retry.listener_closure, disabled.listener_closure);

        let (missing, observation) = settle_revoke(&mut supervisor, Uuid::new_v4()).await;
        assert_eq!(missing.issue, Some(WifiListenerIssue::PhoneNotPaired));
        assert!(missing.pairing_unconfirmed);
        assert!(observation.is_none());

        let release = catalog.lane.hold_stop_worker_fixture(1).await;
        let mut pending = Box::pin(supervisor.pairing_work(
            WifiOwnerRequest::Revoke {
                device_id: catalog.previous,
            },
            Instant::now(),
        ));
        tokio::select! {
            biased;
            _ = &mut pending => panic!("revoke settled while the catalog was held"),
            _ = std::future::ready(()) => {}
        }
        assert!(catalog.lane.fixture_queue_full());
        drop(pending);
        release.send(()).unwrap();
        timeout(crate::IO_TIMEOUT, async {
            while catalog.lane.fixture_queue_full() {
                yield_now().await;
            }
        })
        .await
        .expect("catalog fixture did not reopen its queue after cancellation");
        assert_eq!(
            catalog.pairing.paired_phone().await.unwrap(),
            Some(catalog.previous)
        );

        store
            .run(|db, _| {
                db.execute_batch(
                    "CREATE TEMP TRIGGER fixture_keep_approved AFTER UPDATE OF revoked ON wifi_peers
                     WHEN NEW.revoked = 1 BEGIN
                         UPDATE wifi_peers SET revoked = 0 WHERE device_id = NEW.device_id;
                     END;",
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        let (still_approved, observation) = settle_revoke(&mut supervisor, catalog.previous).await;
        assert_eq!(
            still_approved.issue,
            Some(WifiListenerIssue::PairingUnavailable)
        );
        assert!(still_approved.pairing_unconfirmed);
        assert_eq!(still_approved.paired_phone, Some(catalog.previous));
        assert!(observation.is_none());
        store
            .run(|db, _| {
                db.execute_batch("DROP TRIGGER fixture_keep_approved")
                    .unwrap();
                Ok(())
            })
            .await
            .unwrap();

        let (revoked, observation) = settle_revoke(&mut supervisor, catalog.previous).await;
        assert_eq!(revoked.issue, None);
        assert_eq!(revoked.endpoint, None);
        assert!(!revoked.pairing_unconfirmed);
        assert_eq!(revoked.paired_phone, None);
        assert_eq!(
            observation,
            Some(RevocationObservation {
                approved_phone_id: catalog.previous.simple().to_string(),
                disposition: "revoked",
                owner_generation: disabled.owner_generation,
                listener_closure: disabled.listener_closure.unwrap(),
            })
        );
        let id = catalog.previous.to_string();
        let readback = store
            .run(move |db, _| {
                Ok(db
                    .query_row(
                        "SELECT revoked FROM wifi_peers WHERE device_id = ?1",
                        [id],
                        |row| row.get::<_, bool>(0),
                    )
                    .unwrap())
            })
            .await
            .unwrap();
        assert!(readback);
        let (already_revoked, observation) = settle_revoke(&mut supervisor, catalog.previous).await;
        assert_eq!(
            already_revoked.issue,
            Some(WifiListenerIssue::PhoneNotPaired)
        );
        assert!(observation.is_none());

        let unavailable = CatalogFixture::new().await;
        supervisor.pairing = unavailable.pairing.clone();
        WifiPeerStore::Installed(unavailable.lane.clone())
            .run(|db, _| {
                db.execute_batch(
                    "CREATE TEMP TABLE fixture_parent (id INTEGER PRIMARY KEY);
                 CREATE TEMP TABLE fixture_child (
                     id INTEGER REFERENCES fixture_parent(id) DEFERRABLE INITIALLY DEFERRED
                 );
                 CREATE TEMP TRIGGER fixture_fail_revoke AFTER UPDATE OF revoked ON wifi_peers BEGIN
                     INSERT INTO fixture_child VALUES (1);
                 END;",
                )
                .unwrap();
                Ok(())
            })
            .await
            .unwrap();
        let (failed, observation) = settle_revoke(&mut supervisor, unavailable.previous).await;
        assert_eq!(failed.issue, Some(WifiListenerIssue::PairingUnavailable));
        assert!(failed.pairing_unconfirmed);
        assert!(observation.is_none());

        guard.close(guard_id);
        assert_ne!(supervisor.owner_generation(), revoked.owner_generation);
        assert!(
            supervisor
                .revocation_observation(Some(catalog.previous), &revoked)
                .is_none()
        );
    }

    #[tokio::test]
    async fn w4_pairing_catalog_and_revocation() {
        use remote_sessions_core::wifi::{ConnectionState, PhoneCommandError, PhoneConnection};
        use remote_sessions_protocol::{
            wifi_keystore::{
                Add, KeyStore, KeyStoreError, KeyValue, Slot, host_pin_status,
                load_or_create_identity,
            },
            wifi_wire::{Channel, Message, ObserverMessage, PinStatus, Role, WireError},
        };
        use tokio::{
            io::{DuplexStream, duplex},
            time::{sleep, timeout},
        };

        #[derive(Clone)]
        struct Keys {
            phone_static: [u8; 32],
            host_pin: Arc<Mutex<Option<KeyValue>>>,
        }

        impl KeyStore for Keys {
            fn read(&self, slot: Slot) -> Result<Option<KeyValue>, KeyStoreError> {
                Ok(match slot {
                    Slot::HostStatic => Some(KeyValue::new([1; 32])),
                    Slot::PhoneStatic => Some(KeyValue::new(self.phone_static)),
                    Slot::PinnedHost => self.host_pin.lock().unwrap().clone(),
                })
            }

            fn add(&self, slot: Slot, value: &KeyValue) -> Result<Add, KeyStoreError> {
                assert!(slot == Slot::PinnedHost);
                let mut pin = self.host_pin.lock().unwrap();
                if pin.is_some() {
                    return Ok(Add::Duplicate);
                }
                *pin = Some(value.clone());
                Ok(Add::Stored)
            }
        }

        fn start_phone(
            supervisor: &mut Supervisor<FakePlatform>,
            host: &Arc<StaticIdentity>,
        ) -> DuplexStream {
            let (phone, stream) = duplex(256);
            supervisor
                .active
                .as_mut()
                .unwrap()
                .connections
                .start(stream, host.clone());
            phone
        }

        async fn retired(supervisor: &mut Supervisor<FakePlatform>) {
            supervisor
                .active
                .as_mut()
                .unwrap()
                .connections
                .tasks
                .join_next()
                .await
                .unwrap()
                .unwrap();
        }

        async fn status(supervisor: &mut Supervisor<FakePlatform>) -> WifiOwnerReply {
            owner(supervisor, WifiOwnerRequest::Status {}, Instant::now()).await
        }

        async fn approve(
            supervisor: &mut Supervisor<FakePlatform>,
            handle: Uuid,
            fingerprint: String,
        ) -> WifiOwnerReply {
            owner(
                supervisor,
                WifiOwnerRequest::Approve {
                    handle,
                    fingerprint,
                },
                Instant::now(),
            )
            .await
        }

        async fn wait_confirmed(supervisor: &mut Supervisor<FakePlatform>) -> WifiOwnerReply {
            loop {
                let pending = status(supervisor).await;
                if pending.pairing_phone_confirmed {
                    return pending;
                }
                sleep(Duration::from_millis(1)).await;
            }
        }

        async fn native_pending(
            phone: &PhoneConnection,
        ) -> (String, remote_sessions_core::wifi::AttemptId) {
            let mut observed = phone.subscribe();
            let state = observed
                .wait_for(|state| !matches!(state, ConnectionState::Connecting))
                .await
                .unwrap();
            let ConnectionState::PairingPending {
                fingerprint,
                attempt_id,
            } = &*state
            else {
                panic!("expected pending fingerprint, got {state:?}");
            };
            (fingerprint.clone(), attempt_id.clone())
        }

        async fn native_connected(phone: &PhoneConnection) {
            let mut observed = phone.subscribe();
            let state = observed
                .wait_for(|state| {
                    matches!(
                        state,
                        ConnectionState::Connected
                            | ConnectionState::Reconnect
                            | ConnectionState::ProtocolRejected
                            | ConnectionState::KeyStoreUnavailable
                    )
                })
                .await
                .unwrap();
            assert_eq!(*state, ConnectionState::Connected);
        }

        async fn raw_channel(
            stream: DuplexStream,
            keys: &Keys,
        ) -> (Channel<DuplexStream>, PinStatus) {
            let identity = load_or_create_identity(keys, Slot::PhoneStatic).unwrap();
            let mut channel = Channel::handshake(stream, Role::Phone, &identity)
                .await
                .unwrap();
            let pin = host_pin_status(keys, channel.peer_static()).unwrap();
            channel.send(Message::PhoneHello(pin)).await.unwrap();
            (channel, pin)
        }

        async fn expect(channel: &mut Channel<DuplexStream>, message: Message) {
            assert_eq!(channel.next_pairing_message().await, Ok(message));
        }

        timeout(Duration::from_secs(8), async {
            let (mut supervisor, selection) = fixture();
            let unexpected_pin = Message::PhoneHello(PinStatus::PinnedMatch);
            assert!(
                owner(
                    &mut supervisor,
                    WifiOwnerRequest::Enable { selection },
                    Instant::now()
                )
                .await
                .endpoint
                .is_some()
            );

            let keys = Keys {
                phone_static: [2; 32],
                host_pin: Arc::default(),
            };
            let host = Arc::new(load_or_create_identity(&keys, Slot::HostStatic).unwrap());

            for premature in [unexpected_pin, Message::PinStored] {
                let (mut pending, pin) =
                    raw_channel(start_phone(&mut supervisor, &host), &keys).await;
                assert_eq!(pin, PinStatus::NeedsHostPin);
                expect(&mut pending, Message::HostHello).await;
                expect(&mut pending, Message::PairingPending).await;
                pending.send(premature).await.unwrap();
                assert_eq!(pending.next_pairing_message().await, Err(WireError::Closed));
                retired(&mut supervisor).await;
                let mac = status(&mut supervisor).await;
                assert!(mac.pairing_handle.is_none());
                assert!(mac.paired_phone.is_none());
            }

            let mut phone = PhoneConnection::over_test_stream(
                start_phone(&mut supervisor, &host),
                keys.clone(),
            );
            let (fingerprint, first_attempt) = native_pending(&phone).await;
            let pending = status(&mut supervisor).await;
            let first_handle = pending.pairing_handle.unwrap();
            assert_eq!(
                pending.pairing_fingerprint.as_deref(),
                Some(fingerprint.as_str())
            );
            assert_eq!(pending.paired_phone, None);
            assert!(!pending.pairing_phone_confirmed);
            assert_eq!(
                approve(&mut supervisor, first_handle, fingerprint.clone())
                    .await
                    .issue,
                Some(WifiListenerIssue::PhoneNotConfirmed)
            );
            assert!(keys.read(Slot::PinnedHost).unwrap().is_none());

            assert!(matches!(
                phone.confirm_fingerprint(first_attempt.clone()).await,
                Ok(ConnectionState::AwaitingMacApproval { .. })
            ));
            assert_eq!(
                phone.confirm_fingerprint(first_attempt.clone()).await,
                Err(PhoneCommandError::StaleAttempt)
            );
            let _ = wait_confirmed(&mut supervisor).await;
            assert_eq!(
                approve(&mut supervisor, first_handle, "wrong fingerprint".into())
                    .await
                    .issue,
                Some(WifiListenerIssue::PairingNotPending)
            );
            assert_eq!(
                approve(&mut supervisor, first_handle, fingerprint)
                    .await
                    .issue,
                None
            );
            native_connected(&phone).await;
            assert!(keys.read(Slot::PinnedHost).unwrap().is_some());
            let paired = status(&mut supervisor).await.paired_phone.unwrap();
            phone.disconnect().await;
            retired(&mut supervisor).await;

            let identity = load_or_create_identity(&keys, Slot::PhoneStatic).unwrap();
            let mut missing_pin_status =
                Channel::handshake(start_phone(&mut supervisor, &host), Role::Phone, &identity)
                    .await
                    .unwrap();
            missing_pin_status
                .send(Message::PhoneConfirmed)
                .await
                .unwrap();
            assert_eq!(
                missing_pin_status.next_pairing_message().await,
                Err(WireError::Closed)
            );
            retired(&mut supervisor).await;
            let mac = status(&mut supervisor).await;
            assert!(mac.pairing_handle.is_none());
            assert_eq!(mac.paired_phone, Some(paired));

            keys.host_pin.lock().unwrap().take();
            let (mut unpinned, pin) = raw_channel(start_phone(&mut supervisor, &host), &keys).await;
            assert_eq!(pin, PinStatus::NeedsHostPin);
            expect(&mut unpinned, Message::HostHello).await;
            expect(&mut unpinned, Message::PairingPending).await;
            unpinned.send(unexpected_pin).await.unwrap();
            assert_eq!(
                unpinned.next_pairing_message().await,
                Err(WireError::Closed)
            );
            retired(&mut supervisor).await;

            let (mut unpinned, pin) = raw_channel(start_phone(&mut supervisor, &host), &keys).await;
            expect(&mut unpinned, Message::HostHello).await;
            expect(&mut unpinned, Message::PairingPending).await;
            unpinned.send(Message::PhoneConfirmed).await.unwrap();
            expect(&mut unpinned, Message::PairingPending).await;
            let pending = status(&mut supervisor).await;
            let handle = pending.pairing_handle.unwrap();
            let fingerprint = unpinned.fingerprint();
            assert_ne!(first_handle, handle);
            assert_eq!(
                pending.pairing_fingerprint.as_deref(),
                Some(fingerprint.as_str())
            );
            assert_eq!(pending.paired_phone, Some(paired));
            let stale = approve(&mut supervisor, first_handle, fingerprint.clone()).await;
            assert_eq!(stale.issue, Some(WifiListenerIssue::PairingNotPending));
            assert_eq!(stale.pairing_handle, Some(handle));
            unpinned.send(Message::PhoneHello(pin)).await.unwrap();
            expect(&mut unpinned, Message::PairingPending).await;
            assert_eq!(
                approve(&mut supervisor, handle, fingerprint).await.issue,
                None
            );
            unpinned.send(Message::PhoneHello(pin)).await.unwrap();
            expect(&mut unpinned, Message::HostHello).await;
            unpinned.send(unexpected_pin).await.unwrap();
            assert_eq!(
                unpinned.next_pairing_message().await,
                Err(WireError::Closed)
            );
            retired(&mut supervisor).await;

            let (mut denied, pin) = raw_channel(start_phone(&mut supervisor, &host), &keys).await;
            expect(&mut denied, Message::HostHello).await;
            expect(&mut denied, Message::PairingPending).await;
            denied.send(Message::PhoneConfirmed).await.unwrap();
            expect(&mut denied, Message::PairingPending).await;
            let handle = status(&mut supervisor).await.pairing_handle.unwrap();
            let fingerprint = denied.fingerprint();
            assert_eq!(
                approve(&mut supervisor, handle, fingerprint.clone())
                    .await
                    .issue,
                None
            );
            denied.send(Message::PhoneHello(pin)).await.unwrap();
            expect(&mut denied, Message::HostHello).await;
            let denial = owner(
                &mut supervisor,
                WifiOwnerRequest::Deny {
                    handle,
                    fingerprint,
                },
                Instant::now(),
            )
            .await;
            assert_eq!(denial.issue, None);
            assert_eq!(denial.paired_phone, Some(paired));
            assert!(denial.pairing_handle.is_none());
            assert!(matches!(
                denied.send(Message::PinStored).await,
                Ok(()) | Err(WireError::Io | WireError::Closed)
            ));
            assert_eq!(denied.next_pairing_message().await, Err(WireError::Closed));
            retired(&mut supervisor).await;

            let mut phone = PhoneConnection::over_test_stream(
                start_phone(&mut supervisor, &host),
                keys.clone(),
            );
            let (fingerprint, recovery_attempt) = native_pending(&phone).await;
            assert_ne!(first_attempt, recovery_attempt);
            assert_eq!(
                phone.confirm_fingerprint(first_attempt).await,
                Err(PhoneCommandError::StaleAttempt)
            );
            assert!(matches!(
                phone.status(),
                ConnectionState::PairingPending { .. }
            ));
            phone.confirm_fingerprint(recovery_attempt).await.unwrap();
            let pending = wait_confirmed(&mut supervisor).await;
            assert_eq!(
                pending.pairing_fingerprint.as_deref(),
                Some(fingerprint.as_str())
            );
            assert_eq!(
                approve(
                    &mut supervisor,
                    pending.pairing_handle.unwrap(),
                    fingerprint
                )
                .await
                .issue,
                None
            );
            native_connected(&phone).await;
            assert_eq!(status(&mut supervisor).await.paired_phone, Some(paired));
            phone.disconnect().await;
            retired(&mut supervisor).await;

            let (mut pinned, pin) = raw_channel(start_phone(&mut supervisor, &host), &keys).await;
            assert_eq!(pin, PinStatus::PinnedMatch);
            expect(&mut pinned, Message::HostHello).await;
            expect(&mut pinned, Message::HostHello).await;
            assert!(status(&mut supervisor).await.pairing_handle.is_none());
            pinned
                .send_observer(ObserverMessage::ListManagedSessions { cursor: None })
                .await
                .unwrap();
            assert_eq!(
                pinned.next_observer_message().await,
                Ok(ObserverMessage::RuntimeReviewHold)
            );

            let revoked = owner(
                &mut supervisor,
                WifiOwnerRequest::Revoke { device_id: paired },
                Instant::now(),
            )
            .await;
            assert_eq!(revoked.issue, None);
            assert_eq!(revoked.paired_phone, None);
            assert_eq!(pinned.next_observer_message().await, Err(WireError::Closed));
            retired(&mut supervisor).await;

            let (mut revoked, pin) = raw_channel(start_phone(&mut supervisor, &host), &keys).await;
            assert_eq!(pin, PinStatus::PinnedMatch);
            let attempt = revoked.send(unexpected_pin).await;
            assert!(matches!(
                attempt,
                Ok(()) | Err(WireError::Io | WireError::Closed)
            ));
            assert_eq!(revoked.next_pairing_message().await, Err(WireError::Closed));
            assert!(status(&mut supervisor).await.pairing_handle.is_none());
            retired(&mut supervisor).await;

            let replacement_keys = Keys {
                phone_static: [3; 32],
                host_pin: keys.host_pin.clone(),
            };
            let mut replacement = PhoneConnection::over_test_stream(
                start_phone(&mut supervisor, &host),
                replacement_keys,
            );
            let (fingerprint, attempt) = native_pending(&replacement).await;
            let pending = status(&mut supervisor).await;
            let handle = pending.pairing_handle.unwrap();
            assert_eq!(pending.paired_phone, None);
            assert_eq!(
                pending.pairing_fingerprint.as_deref(),
                Some(fingerprint.as_str())
            );
            assert_eq!(
                approve(&mut supervisor, handle, fingerprint.clone())
                    .await
                    .issue,
                Some(WifiListenerIssue::PhoneNotConfirmed)
            );
            replacement.confirm_fingerprint(attempt).await.unwrap();
            wait_confirmed(&mut supervisor).await;
            assert_eq!(
                approve(&mut supervisor, handle, fingerprint).await.issue,
                None
            );
            native_connected(&replacement).await;
            assert_ne!(status(&mut supervisor).await.paired_phone.unwrap(), paired);
            replacement.disconnect().await;
            retired(&mut supervisor).await;
        })
        .await
        .expect("pairing and revocation fixture timed out");
    }

    #[tokio::test]
    async fn w4_listener_owner_round_trip() {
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
        let status = owner(&mut supervisor, WifiOwnerRequest::Status {}, now).await;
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
            )
            .await;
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
        )
        .await;
        assert_eq!(
            status.endpoint,
            Some(SocketAddrV4::new(selection.address, PORT))
        );
        assert_eq!(status.issue, Some(WifiListenerIssue::AlreadyEnabled));
        assert_eq!(observations.borrow().binds, [selected_interface]);
        assert!(observations.borrow().closes.is_empty());

        let status = owner(&mut supervisor, WifiOwnerRequest::Disable {}, now).await;
        assert_eq!(status.endpoint, None);
        assert_eq!(status.issue, None);
        assert_eq!(observations.borrow().closes, ["listener"]);
        assert!(supervisor.active.is_none());
    }

    #[tokio::test]
    async fn w4_listener_interface_and_shutdown() {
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
            )
            .await;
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
        )
        .await;
        assert_eq!(status.issue, Some(WifiListenerIssue::AddressUnavailable));
        assert_eq!(status.endpoint, None);
        assert!(observations.borrow().binds.is_empty());

        supervisor.platform.fail_bind = true;
        let enable = || WifiOwnerRequest::Enable {
            selection: selection.clone(),
        };
        let status = owner(&mut supervisor, enable(), now).await;
        assert_eq!(status.issue, Some(WifiListenerIssue::BindFailed));
        assert_eq!(status.endpoint, None);
        supervisor.platform.fail_bind = false;
        assert!(
            owner(&mut supervisor, enable(), now)
                .await
                .endpoint
                .is_some()
        );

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
        )
        .await;
        assert_eq!(status.issue, Some(WifiListenerIssue::InterfaceLost));
        assert_eq!(status.endpoint, None);
        assert!(status.candidates.is_empty());

        supervisor.platform.interfaces.push(interface);
        let restored_at = now + 2 * REVALIDATE_INTERVAL;
        let status = owner(&mut supervisor, WifiOwnerRequest::Status {}, restored_at).await;
        assert_eq!(status.endpoint, None);
        assert!(
            owner(&mut supervisor, enable(), restored_at)
                .await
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
        let status = owner(&mut supervisor, WifiOwnerRequest::Disable {}, restored_at).await;
        assert_eq!(status.endpoint, None);
        assert_eq!(status.issue, None);
    }
}
