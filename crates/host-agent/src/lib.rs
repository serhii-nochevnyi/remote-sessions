//! Runtime access is local-only, and input requires an exclusive lease.
mod catalog;
pub mod engine;
pub mod model;
pub mod ownership;
pub mod product_launch;
pub mod terminal_attachment;
#[cfg(any(target_os = "macos", test))]
mod wifi_listener;
#[cfg(any(target_os = "macos", test))]
mod wifi_observer;
#[cfg(any(target_os = "macos", test))]
mod wifi_pairing;
#[cfg(any(target_os = "macos", test))]
mod w4_review_gate {
    use serde::{Deserialize, Serialize};
    use std::{
        sync::{
            Arc, Mutex, MutexGuard,
            atomic::{AtomicU64, Ordering},
        },
        time::Duration,
    };
    use tokio::{sync::Notify, time::Instant};
    use uuid::Uuid;

    const LIFETIME: Duration = Duration::from_secs(30);
    const REFRESH_START: Duration = Duration::from_secs(10);

    #[derive(Debug, Clone, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Review {
        repository: String,
        pr: u64,
        base_ref: String,
        base: String,
        head_ref: String,
        head: String,
        tree: String,
        archive_sha256: String,
        artifact_ref: String,
        artifact_sha256: String,
    }

    #[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
    #[serde(deny_unknown_fields)]
    struct Challenge {
        nonce: [u8; 32],
        review: Review,
    }

    type Guest = [u32; 8];
    type Verify = Arc<dyn Fn() -> Option<Guest> + Send + Sync>;

    struct Pending {
        challenge: Challenge,
        deadline: Instant,
    }

    struct Connection {
        id: Uuid,
        guest: Guest,
        verify: Verify,
        pending: Option<Pending>,
        active: Option<(Instant, Instant)>, // @contract: expiry, latest start of the next refresh
    }

    #[derive(Default)]
    struct GuardState {
        connection: Option<Connection>,
    }

    pub(super) struct GuardSnapshot {
        pub(super) active: Option<Uuid>,
        pub(super) retirements: u64,
    }

    pub(super) struct Gate {
        review: Option<Review>,
        state: Mutex<GuardState>,
        verification: Mutex<()>,
        worker: Arc<tokio::sync::Mutex<()>>,
        #[cfg(all(test, target_os = "macos"))]
        before_runtime_verification: Mutex<Option<Box<dyn FnOnce() + Send>>>,
        retirements: AtomicU64,
        retired: Notify,
        clock: fn(Instant) -> Instant,
    }

    pub(super) struct RuntimeReview<'a> {
        gate: &'a Gate,
        state: MutexGuard<'a, GuardState>,
        verified: VerifiedGuest,
    }

    #[derive(Clone, Copy)]
    pub(super) struct VerifiedGuest {
        id: Uuid,
        guest: Guest,
        retirements: u64,
        expiry: Instant,
    }

    impl RuntimeReview<'_> {
        pub(super) fn current(&mut self) -> bool {
            let now = self.gate.expire(&mut self.state, Instant::now());
            now < self.verified.expiry
                && self.gate.retirements() == self.verified.retirements
                && self.state.connection.as_ref().is_some_and(|connection| {
                    connection.id == self.verified.id
                        && connection.guest == self.verified.guest
                        && connection.active.is_some()
                })
        }
    }

    impl Gate {
        fn new(review: Option<Review>) -> Self {
            Self {
                review,
                state: Mutex::new(GuardState::default()),
                verification: Mutex::new(()),
                worker: Arc::default(),
                #[cfg(all(test, target_os = "macos"))]
                before_runtime_verification: Mutex::default(),
                retirements: AtomicU64::new(0),
                retired: Notify::new(),
                clock: |_| Instant::now(),
            }
        }

        fn connect(&self, id: Uuid, verify: Verify) -> Option<()> {
            self.review.as_ref()?;
            Self::with_native_verification(|| {
                let _verification = self.verification.lock().unwrap();
                if self.state.lock().unwrap().connection.is_some() {
                    return None;
                }
                let guest = verify()?;
                self.state.lock().unwrap().connection = Some(Connection {
                    id,
                    guest,
                    verify,
                    pending: None,
                    active: None,
                });
                Some(())
            })
        }

        fn with_native_verification<T>(operation: impl FnOnce() -> T) -> T {
            if tokio::runtime::Handle::try_current().is_ok_and(|handle| {
                handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
            }) {
                tokio::task::block_in_place(operation)
            } else {
                operation()
            }
        }

        fn verified_state(
            &self,
            expected_id: Option<Uuid>,
            sample: Instant,
        ) -> Option<(MutexGuard<'_, GuardState>, Instant)> {
            Self::with_native_verification(|| self.check_guest(expected_id, sample, || {}))
        }

        fn check_guest(
            &self,
            expected_id: Option<Uuid>,
            sample: Instant,
            before_verify: impl FnOnce(),
        ) -> Option<(MutexGuard<'_, GuardState>, Instant)> {
            let _verification = self.verification.lock().unwrap();
            let (id, guest, verify) = {
                let state = self.state.lock().unwrap();
                let connection = state
                    .connection
                    .as_ref()
                    .filter(|connection| expected_id.is_none_or(|id| connection.id == id))?;
                (connection.id, connection.guest, connection.verify.clone())
            };
            before_verify();
            let same_guest = verify() == Some(guest);
            let mut state = self.state.lock().unwrap();
            let connection = state
                .connection
                .as_ref()
                .filter(|connection| connection.id == id && connection.guest == guest)?;
            // @invariant: Sample after locking and guest verification so both delays count toward expiry.
            let now = (self.clock)(sample);
            if same_guest && connection.active.is_none_or(|(expiry, _)| now < expiry) {
                return Some((state, now));
            }
            self.retire(&mut state);
            None
        }

        fn update<T>(
            &self,
            id: Uuid,
            sample: Instant,
            operation: impl FnOnce(&mut Connection, Instant) -> Option<T>,
        ) -> Option<T> {
            let (mut state, now) = self.verified_state(Some(id), sample)?;
            let result = operation(state.connection.as_mut().unwrap(), now);
            if result.is_none() {
                self.retire(&mut state);
            }
            result
        }

        fn retire(&self, state: &mut GuardState) {
            if state
                .connection
                .take()
                .is_some_and(|connection| connection.active.is_some())
            {
                // @invariant: Record verified guard loss before a successor can activate.
                self.retirements.fetch_add(1, Ordering::Release);
                self.retired.notify_one();
            }
        }

        fn challenge(
            &self,
            id: Uuid,
            now: Instant,
            random: impl FnOnce() -> [u8; 32],
        ) -> Option<Challenge> {
            self.update(id, now, |connection, now| {
                if connection.pending.is_some()
                    || connection.active.is_some_and(|(_, latest)| now >= latest)
                {
                    return None;
                }
                let challenge = Challenge {
                    nonce: random(),
                    review: self.review.clone()?,
                };
                connection.pending = Some(Pending {
                    challenge: challenge.clone(),
                    deadline: now + LIFETIME,
                });
                Some(challenge)
            })
        }

        fn admit(&self, id: Uuid, now: Instant, response: Challenge) -> Option<()> {
            self.update(id, now, |connection, now| {
                let pending = connection.pending.take()?;
                if now >= pending.deadline || response != pending.challenge {
                    return None;
                }
                connection.active = Some((pending.deadline, now + REFRESH_START));
                Some(())
            })
        }

        pub(super) fn reviewed_build(&self) -> bool {
            self.review.is_some()
        }

        pub(super) fn retirements(&self) -> u64 {
            self.retirements.load(Ordering::Acquire)
        }

        #[cfg(test)]
        pub(super) fn snapshot(&self, now: Instant) -> GuardSnapshot {
            let verified = self.verified_state(None, now);
            GuardSnapshot {
                active: verified.as_ref().and_then(|(state, _)| Self::active(state)),
                retirements: self.retirements(),
            }
        }

        pub(super) fn current_snapshot(&self, now: Instant) -> GuardSnapshot {
            let mut state = self.state.lock().unwrap();
            self.expire(&mut state, now);
            GuardSnapshot {
                active: Self::active(&state),
                retirements: self.retirements(),
            }
        }

        fn active(state: &GuardState) -> Option<Uuid> {
            let connection = state.connection.as_ref()?;
            connection.active.map(|_| connection.id)
        }

        fn expire(&self, state: &mut GuardState, sample: Instant) -> Instant {
            let now = (self.clock)(sample);
            if state
                .connection
                .as_ref()
                .and_then(|connection| connection.active)
                .is_some_and(|(expiry, _)| now >= expiry)
            {
                self.retire(state);
            }
            now
        }

        pub(super) fn current_retirements(&self, now: Instant) -> u64 {
            self.expire(&mut self.state.lock().unwrap(), now);
            self.retirements()
        }

        pub(super) async fn verify_guest(self: Arc<Self>) {
            let _ = self.verify_guest_on_worker(|| {}).await;
        }

        pub(super) async fn verify_runtime_guest(self: &Arc<Self>) -> Option<VerifiedGuest> {
            #[cfg(all(test, target_os = "macos"))]
            let before = self.before_runtime_verification.lock().unwrap().take();
            self.verify_guest_on_worker(move || {
                #[cfg(all(test, target_os = "macos"))]
                if let Some(before) = before {
                    before();
                }
            })
            .await
        }

        #[cfg(all(test, target_os = "macos"))]
        pub(super) fn before_runtime_verification(&self, before: impl FnOnce() + Send + 'static) {
            *self.before_runtime_verification.lock().unwrap() = Some(Box::new(before));
        }

        async fn verify_guest_on_worker(
            self: &Arc<Self>,
            before: impl FnOnce() + Send + 'static,
        ) -> Option<VerifiedGuest> {
            self.review.as_ref()?;
            let permit = self.worker.clone().lock_owned().await;
            let gate = self.clone();
            tokio::task::spawn_blocking(move || {
                let _permit = permit;
                let (state, _) = gate.check_guest(None, Instant::now(), before)?;
                let connection = state.connection.as_ref()?;
                Some(VerifiedGuest {
                    id: connection.id,
                    guest: connection.guest,
                    retirements: gate.retirements(),
                    expiry: connection.active?.0,
                })
            })
            .await
            .inspect_err(|_| self.retire(&mut self.state.lock().unwrap()))
            .ok()?
        }

        pub(super) fn with_current_generation<T>(
            &self,
            retirements: u64,
            now: Instant,
            admit: impl FnOnce() -> T,
        ) -> Option<T> {
            let mut state = self.state.lock().unwrap();
            self.expire(&mut state, now);
            (self.retirements() == retirements).then(admit)
        }

        pub(super) fn admit_runtime_write(
            &self,
            retirements: u64,
            verified: VerifiedGuest,
        ) -> Option<RuntimeReview<'_>> {
            let mut review = RuntimeReview {
                gate: self,
                state: self.state.lock().unwrap(),
                verified,
            };
            (verified.retirements == retirements && review.current()).then_some(review)
        }

        #[cfg(test)]
        fn current(&self, now: Instant) -> Option<Uuid> {
            self.snapshot(now).active
        }

        pub(super) async fn retired(&self) {
            self.retired.notified().await;
        }

        pub(super) fn close(&self, id: Uuid) {
            let mut state = self.state.lock().unwrap();
            if state
                .connection
                .as_ref()
                .is_some_and(|connection| connection.id == id)
            {
                self.retire(&mut state);
            }
        }
    }

    #[cfg(test)]
    pub(crate) mod tests {
        use super::*;
        use std::sync::atomic::{AtomicUsize, Ordering};

        fn fixture_review() -> Review {
            Review {
                repository: "owner/repository".into(),
                pr: 13,
                base_ref: "main".into(),
                base: "base".into(),
                head_ref: "trial".into(),
                head: "head".into(),
                tree: "tree".into(),
                archive_sha256: "archive".into(),
                artifact_ref: "sealed".into(),
                artifact_sha256: "artifact digest".into(),
            }
        }

        pub(crate) fn fixture_gate() -> Arc<Gate> {
            fixture_gate_with_clock(|sample| sample)
        }

        pub(crate) fn fixture_gate_with_clock(clock: fn(Instant) -> Instant) -> Arc<Gate> {
            let mut gate = Gate::new(Some(fixture_review()));
            gate.clock = clock;
            Arc::new(gate)
        }

        pub(crate) fn activate(gate: &Gate, id: Uuid, now: Instant) {
            activate_with_verification(gate, id, now, || {});
        }

        pub(crate) fn activate_with_verification(
            gate: &Gate,
            id: Uuid,
            now: Instant,
            before_verify: impl Fn() + Send + Sync + 'static,
        ) {
            gate.connect(
                id,
                Arc::new(move || {
                    before_verify();
                    Some([1; 8])
                }),
            )
            .unwrap();
            let challenge = gate.challenge(id, now, || [3; 32]).unwrap();
            gate.admit(id, now, challenge).unwrap();
        }

        pub(crate) fn renew(gate: &Gate, id: Uuid, now: Instant) {
            let challenge = gate.challenge(id, now, || [4; 32]).unwrap();
            gate.admit(id, now, challenge).unwrap();
        }

        pub(crate) fn expire_active_fixture(gate: &Gate) {
            let mut state = gate.state.lock().unwrap();
            state
                .connection
                .as_mut()
                .unwrap()
                .active
                .as_mut()
                .unwrap()
                .0 = Instant::now();
        }

        pub(crate) fn assert_runtime_write_locked(gate: &Gate) {
            assert!(matches!(
                gate.state.try_lock(),
                Err(std::sync::TryLockError::WouldBlock)
            ));
        }

        #[tokio::test]
        async fn w4_review_write_proof_is_bound_to_guest_generation_and_expiry() {
            static CLOCK: Mutex<Option<Instant>> = Mutex::new(None);

            let gate = fixture_gate_with_clock(|sample| CLOCK.lock().unwrap().unwrap_or(sample));
            let id = Uuid::new_v4();
            let now = Instant::now();
            activate(&gate, id, now);
            let verified = gate.verify_runtime_guest().await.unwrap();
            assert!(gate.admit_runtime_write(0, verified).is_some());
            let wrong_guest = VerifiedGuest {
                guest: [2; 8],
                ..verified
            };
            assert!(gate.admit_runtime_write(0, wrong_guest).is_none());

            renew(&gate, id, now + Duration::from_secs(1));
            let mut admission = gate.admit_runtime_write(0, verified).unwrap();
            assert!(admission.current());
            *CLOCK.lock().unwrap() = Some(verified.expiry);
            assert!(!admission.current());
            drop(admission);
            assert!(gate.admit_runtime_write(0, verified).is_none());
            assert_eq!(gate.retirements(), 0);
            let refreshed = gate.verify_runtime_guest().await.unwrap();
            assert!(gate.admit_runtime_write(0, refreshed).is_some());
            *CLOCK.lock().unwrap() = None;

            gate.close(id);
            activate(&gate, Uuid::new_v4(), Instant::now());
            assert!(gate.admit_runtime_write(1, refreshed).is_none());
            let successor = gate.verify_runtime_guest().await.unwrap();
            assert!(gate.admit_runtime_write(0, successor).is_none());
            assert!(gate.admit_runtime_write(1, successor).is_some());

            expire_active_fixture(&gate);
            assert!(gate.admit_runtime_write(1, successor).is_none());
            assert_eq!(gate.retirements(), 2);
        }

        #[tokio::test]
        async fn w4_review_guard_expiry_at_admission() {
            use crate::wifi_listener::ListenerControl;
            #[cfg(target_os = "macos")]
            use crate::{
                engine::Engine,
                wifi_observer::{InstalledObserver, ObserverAuthority},
                wifi_pairing::tests::CatalogFixture,
            };
            use std::{sync::mpsc, thread};

            let ordinary = ListenerControl::new(Some(Arc::new(Gate::new(None))));
            assert!(!ordinary.runtime_live());

            #[cfg(target_os = "macos")]
            let catalog = CatalogFixture::new().await;
            let gate = Arc::new(Gate::new(Some(fixture_review())));
            let id = Uuid::from_u128(1);
            activate(&gate, id, Instant::now());
            let listener = Arc::new(ListenerControl::new(Some(gate.clone())));
            assert!(listener.runtime_live());

            #[cfg(target_os = "macos")]
            let authority = InstalledObserver::for_listener(
                Arc::new(Engine::new("unused-tmux".into(), "unused-socket".into())),
                catalog.lane.clone(),
            )
            .with_listener_control(listener.clone());
            #[cfg(target_os = "macos")]
            {
                authority
                    .inventory(None)
                    .await
                    .expect("active reviewed guard denied Runtime inventory");
                assert!(authority.control().is_some());
            }

            thread::scope(|scope| {
                let mut state = gate.state.lock().unwrap();
                let (started, waiting) = mpsc::channel();
                let lookup_gate = gate.as_ref();
                let lookup = scope.spawn(move || {
                    let requested_at = Instant::now();
                    assert!(lookup_gate.state.try_lock().is_err());
                    started.send(requested_at).unwrap();
                    lookup_gate.current(requested_at)
                });
                let requested_at = waiting.recv_timeout(Duration::from_secs(5)).unwrap();
                let deadline = requested_at + Duration::from_millis(100);
                state
                    .connection
                    .as_mut()
                    .unwrap()
                    .active
                    .as_mut()
                    .unwrap()
                    .0 = deadline;
                while Instant::now() < deadline {
                    thread::sleep(deadline.saturating_duration_since(Instant::now()));
                }
                drop(state);
                assert_eq!(lookup.join().unwrap(), None, "expired guard admitted");
            });

            assert!(gate.state.lock().unwrap().connection.is_none());
            assert!(!listener.listening.load(Ordering::Acquire));
            #[cfg(target_os = "macos")]
            {
                let error = authority
                    .inventory(None)
                    .await
                    .err()
                    .expect("expired guard returned Runtime metadata");
                assert_eq!(error.to_string(), "Reviewed Wi-Fi listener unavailable");
                assert!(authority.control().is_none());
            }

            let replacement = Uuid::from_u128(2);
            activate(&gate, replacement, Instant::now());
            assert_eq!(gate.current(Instant::now()), Some(replacement));
            assert!(!listener.runtime_live());
            assert!(!listener.listening.load(Ordering::Acquire));
        }

        #[test]
        fn w4_review_guard_expiry_at_admission_after_guest_verification() {
            use std::{sync::OnceLock, thread};

            let gate = Gate::new(Some(fixture_review()));
            let id = Uuid::from_u128(1);
            let expiry = Arc::new(OnceLock::<Instant>::new());
            let verify: Verify = {
                let expiry = expiry.clone();
                Arc::new(move || {
                    if let Some(deadline) = expiry.get() {
                        thread::sleep(deadline.saturating_duration_since(Instant::now()));
                    }
                    Some([1; 8])
                })
            };
            gate.connect(id, verify).unwrap();
            let now = Instant::now();
            let challenge = gate.challenge(id, now, || [3; 32]).unwrap();
            assert_eq!(gate.admit(id, now, challenge), Some(()));

            let requested_at = Instant::now();
            let deadline = requested_at + Duration::from_millis(100);
            gate.state
                .lock()
                .unwrap()
                .connection
                .as_mut()
                .unwrap()
                .active = Some((deadline, deadline));
            expiry.set(deadline).unwrap();

            assert_eq!(gate.current(requested_at), None, "expired guard admitted");
            assert!(gate.state.lock().unwrap().connection.is_none());
        }

        #[tokio::test]
        async fn w4_review_gate_denies_runtime_by_default() {
            let time = Instant::now();
            let id = Uuid::from_u128(1);
            let other = Uuid::from_u128(2);
            let ordinary = Gate::new(None);
            assert!(
                ordinary
                    .connect(
                        id,
                        Arc::new(|| panic!("ordinary build verified an IPC guest"))
                    )
                    .is_none()
            );
            assert!(ordinary.current(time).is_none());
            assert!(
                ordinary
                    .challenge(id, time, || panic!("ordinary build created a challenge"))
                    .is_none()
            );
            let gate = fixture_gate();
            let expected = (
                "dev.remotesessions.w4-review-helper",
                "approved team",
                "staged CDHash",
            );
            for (identity, denied) in [
                (None, "same-UID process with unverifiable credentials"),
                (
                    Some(("other identifier", expected.1, expected.2)),
                    "wrong identifier",
                ),
                (Some((expected.0, "another team", expected.2)), "wrong team"),
                (
                    Some((expected.0, expected.1, "another CDHash")),
                    "wrong candidate",
                ),
            ] {
                let verify = Arc::new(move || (identity == Some(expected)).then_some([1; 8]));
                assert!(gate.connect(id, verify).is_none(), "{denied}");
                assert!(gate.current(time).is_none(), "{denied}");
            }
            let calls = Arc::new(AtomicUsize::new(0));
            let guest = Arc::new(AtomicUsize::new(1));
            let verifier: Verify = {
                let (calls, guest) = (calls.clone(), guest.clone());
                Arc::new(move || {
                    calls.fetch_add(1, Ordering::SeqCst);
                    let value = guest.load(Ordering::SeqCst);
                    (value > 0).then_some([value as u32; 8])
                })
            };
            gate.connect(id, verifier.clone()).unwrap();
            assert!(gate.connect(other, verifier.clone()).is_none());
            let initial = gate.challenge(id, time, || [1; 32]).unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 2);
            assert!(gate.admit(other, time, initial.clone()).is_none());
            assert_eq!(gate.admit(id, time, initial.clone()), Some(()));
            assert_eq!(calls.load(Ordering::SeqCst), 3);
            assert_eq!(gate.current(time), Some(id));
            let refresh_time = time + Duration::from_secs(8);
            let next = gate.challenge(id, refresh_time, || [2; 32]).unwrap();
            assert_eq!(calls.load(Ordering::SeqCst), 5);
            assert_eq!(gate.admit(id, refresh_time, next), Some(()));
            assert_eq!(calls.load(Ordering::SeqCst), 6);
            assert_eq!(gate.current(time + LIFETIME), Some(id));
            assert!(gate.admit(id, refresh_time, initial).is_none());
            assert!(gate.current(refresh_time).is_none());

            gate.connect(id, verifier.clone()).unwrap();
            let old_connection = gate.challenge(id, time, || [3; 32]).unwrap();
            gate.close(id);
            gate.connect(other, verifier.clone()).unwrap();
            assert!(gate.challenge(other, time, || [4; 32]).is_some());
            assert!(gate.admit(other, time, old_connection).is_none());
            assert!(gate.current(time).is_none());

            for field in [
                "base_ref",
                "head_ref",
                "base",
                "head",
                "tree",
                "archive",
                "artifact",
                "artifact_digest",
                "nonce",
            ] {
                gate.connect(id, verifier.clone()).unwrap();
                let mut changed = gate.challenge(id, time, || [4; 32]).unwrap();
                match field {
                    "base_ref" => changed.review.base_ref.push('x'),
                    "head_ref" => changed.review.head_ref.push('x'),
                    "base" => changed.review.base.push('x'),
                    "head" => changed.review.head.push('x'),
                    "tree" => changed.review.tree.push('x'),
                    "archive" => changed.review.archive_sha256.push('x'),
                    "artifact" => changed.review.artifact_ref.push('x'),
                    "artifact_digest" => changed.review.artifact_sha256.push('x'),
                    "nonce" => changed.nonce[0] ^= 1,
                    _ => unreachable!(),
                }
                assert!(gate.admit(id, time, changed).is_none(), "{field}");
                assert!(gate.current(time).is_none(), "{field}");
            }
            gate.connect(id, verifier.clone()).unwrap();
            let stale = gate.challenge(id, time, || [5; 32]).unwrap();
            assert!(gate.admit(id, time + LIFETIME, stale).is_none());
            activate(&gate, id, time);
            assert!(
                gate.challenge(id, time + REFRESH_START, || [6; 32])
                    .is_none()
            );
            activate(&gate, id, time);
            let renewal = gate.challenge(id, refresh_time, || [7; 32]).unwrap();
            assert!(
                gate.admit(id, time + LIFETIME, renewal).is_none(),
                "expired guard renewed"
            );

            gate.connect(id, verifier.clone()).unwrap();
            let before_exec = gate.challenge(id, time, || [8; 32]).unwrap();
            guest.store(2, Ordering::SeqCst);
            assert!(
                gate.admit(id, time, before_exec).is_none(),
                "changed guest on same connection"
            );
            gate.connect(other, verifier.clone()).unwrap();
            let challenge = gate.challenge(other, time, || [9; 32]).unwrap();
            gate.admit(other, time, challenge).unwrap();
            guest.store(0, Ordering::SeqCst);
            assert!(gate.current(time).is_none(), "helper process exited");

            activate(&gate, id, time);
            gate.close(id);
            assert!(gate.current(time).is_none(), "helper channel EOF");
            activate(&gate, other, time);
            gate.close(id);
            assert_eq!(
                gate.current(time),
                Some(other),
                "old connection retired a new guard"
            );

            crate::wifi_listener::tests::review_loss_only_retires_trial().await;
        }
    }

    #[cfg(target_os = "macos")]
    pub(super) mod mac {
        use super::*;
        use crate::{IO_TIMEOUT, read_frame_within};
        use anyhow::{Context, Result, ensure};
        use nix::libc;
        use std::{
            ffi::c_void,
            os::fd::{AsRawFd, FromRawFd, OwnedFd},
            ptr,
        };
        use tokio::{io::AsyncWriteExt, net::UnixStream, time::timeout};

        const STAMP: Option<&str> = option_env!("RS_W4_REVIEW_STAMP");
        const REQUIREMENT: Option<&str> = option_env!("RS_W4_HELPER_REQUIREMENT");
        const LOCAL_PEERTOKEN: libc::c_int = 0x006; // @contract: Darwin sys/un.h LOCAL_PEERTOKEN

        type Cf = *const c_void;

        #[link(name = "CoreFoundation", kind = "framework")]
        unsafe extern "C" {
            fn CFStringCreateWithBytes(
                a: Cf,
                bytes: *const u8,
                len: isize,
                encoding: u32,
                external: u8,
            ) -> Cf;
            fn CFDataCreate(a: Cf, bytes: *const u8, len: isize) -> Cf;
            fn CFDictionaryCreate(
                a: Cf,
                keys: *const Cf,
                values: *const Cf,
                count: isize,
                key_callbacks: Cf,
                value_callbacks: Cf,
            ) -> Cf;
            fn CFRelease(value: Cf);
        }

        #[link(name = "Security", kind = "framework")]
        unsafe extern "C" {
            static kSecGuestAttributeAudit: Cf;
            fn SecRequirementCreateWithString(string: Cf, flags: u32, requirement: *mut Cf) -> i32;
            fn SecCodeCopyGuestWithAttributes(
                host: Cf,
                attributes: Cf,
                flags: u32,
                guest: *mut Cf,
            ) -> i32;
            fn SecCodeCheckValidity(guest: Cf, flags: u32, requirement: Cf) -> i32;
        }

        struct OwnedCf(Cf);

        impl OwnedCf {
            fn new(value: Cf) -> Option<Self> {
                if value.is_null() {
                    return None;
                }
                Some(Self(value))
            }
        }

        impl Drop for OwnedCf {
            fn drop(&mut self) {
                unsafe { CFRelease(self.0) };
            }
        }

        fn verify_peer(fd: &OwnedFd) -> Option<Guest> {
            let requirement = REQUIREMENT?;
            let fd = fd.as_raw_fd();
            let mut peek = 0u8;
            let alive = unsafe {
                libc::recv(
                    fd,
                    (&mut peek as *mut u8).cast(),
                    1,
                    libc::MSG_PEEK | libc::MSG_DONTWAIT,
                )
            };
            if alive <= 0
                && (alive == 0
                    || std::io::Error::last_os_error().raw_os_error() != Some(libc::EAGAIN))
            {
                return None;
            }
            let mut token: Guest = [0; 8];
            let mut uid = 0;
            let mut gid = 0;
            let mut pid: libc::pid_t = 0;
            let mut token_len = size_of::<Guest>() as libc::socklen_t;
            let mut pid_len = size_of::<libc::pid_t>() as libc::socklen_t;
            unsafe {
                if libc::getpeereid(fd, &mut uid, &mut gid) != 0
                    || uid != libc::geteuid()
                    || libc::getsockopt(
                        fd,
                        0,
                        libc::LOCAL_PEERPID,
                        (&mut pid as *mut libc::pid_t).cast(),
                        &mut pid_len,
                    ) != 0
                    || pid_len as usize != size_of::<libc::pid_t>()
                    || libc::getsockopt(
                        fd,
                        0,
                        LOCAL_PEERTOKEN,
                        token.as_mut_ptr().cast(),
                        &mut token_len,
                    ) != 0
                    || token_len as usize != size_of::<Guest>()
                    || pid <= 0
                    || token[1] != uid
                    || token[2] != gid
                    || token[5] != pid as u32
                {
                    return None;
                }
                let requirement_string = OwnedCf::new(CFStringCreateWithBytes(
                    ptr::null(),
                    requirement.as_ptr(),
                    requirement.len() as isize,
                    0x0800_0100,
                    0,
                ))?;
                let mut compiled = ptr::null();
                if SecRequirementCreateWithString(requirement_string.0, 0, &mut compiled) != 0 {
                    return None;
                }
                let compiled = OwnedCf::new(compiled)?;
                let data = OwnedCf::new(CFDataCreate(
                    ptr::null(),
                    token.as_ptr().cast(),
                    size_of::<Guest>() as isize,
                ))?;
                let attrs = OwnedCf::new(CFDictionaryCreate(
                    ptr::null(),
                    &kSecGuestAttributeAudit,
                    &data.0,
                    1,
                    ptr::null(),
                    ptr::null(),
                ))?;
                let mut guest = ptr::null();
                if SecCodeCopyGuestWithAttributes(ptr::null(), attrs.0, 0, &mut guest) != 0 {
                    return None;
                }
                let guest = OwnedCf::new(guest)?;
                if SecCodeCheckValidity(guest.0, 0, compiled.0) != 0 {
                    return None;
                }
            }
            Some(token)
        }

        #[cfg(test)]
        #[test]
        fn w4_review_guard_denies_null_native_result() {
            use std::sync::atomic::AtomicBool;

            let gate = super::tests::fixture_gate();
            let id = Uuid::from_u128(1);
            let now = Instant::now();
            let return_null = Arc::new(AtomicBool::new(true));
            let verify: Verify = {
                let return_null = return_null.clone();
                Arc::new(move || {
                    let value = if return_null.load(Ordering::Relaxed) {
                        ptr::null()
                    } else {
                        unsafe { CFDataCreate(ptr::null(), [1u8].as_ptr(), 1) }
                    };
                    OwnedCf::new(value).map(|_| [1; 8])
                })
            };

            assert_eq!(gate.connect(id, verify.clone()), None);
            assert_eq!(gate.current(now), None);
            assert_eq!(gate.retirements(), 0);

            return_null.store(false, Ordering::Relaxed);
            gate.connect(id, verify).unwrap();
            let initial = gate.challenge(id, now, || [1; 32]).unwrap();
            gate.admit(id, now, initial).unwrap();
            assert_eq!(gate.current(now), Some(id));

            let refresh_time = now + Duration::from_secs(8);
            let refresh = gate.challenge(id, refresh_time, || [2; 32]).unwrap();
            return_null.store(true, Ordering::Relaxed);
            assert_eq!(gate.admit(id, refresh_time, refresh), None);
            assert_eq!(gate.current(refresh_time), None);
            assert_eq!(gate.retirements(), 1);
        }

        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        pub(crate) struct Envelope {
            w4_review: Begin,
        }

        #[derive(Deserialize)]
        #[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
        enum Begin {
            Guard {},
        }

        #[derive(Deserialize)]
        #[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
        enum Request {
            Refresh {},
            Verified {
                nonce: [u8; 32],
                review: Box<Review>,
            },
        }

        #[derive(Serialize)]
        #[serde(tag = "op", rename_all = "snake_case")]
        enum Reply {
            Challenge {
                nonce: [u8; 32],
                review: Box<Review>,
            },
            Active {},
        }

        pub(crate) fn gate() -> Arc<Gate> {
            let review = match (STAMP, REQUIREMENT) {
                (Some(stamp), Some(_)) => serde_json::from_str(stamp).ok(),
                _ => None,
            };
            Arc::new(Gate::new(review))
        }

        struct CloseOnDrop(Arc<Gate>, Uuid);

        impl Drop for CloseOnDrop {
            fn drop(&mut self) {
                self.0.close(self.1);
            }
        }

        async fn write(stream: &mut UnixStream, reply: Reply) -> Result<()> {
            let mut frame = serde_json::to_vec(&reply)?;
            frame.push(b'\n');
            timeout(IO_TIMEOUT, stream.write_all(&frame)).await??;
            Ok(())
        }

        pub(crate) async fn serve(
            stream: &mut UnixStream,
            gate: Arc<Gate>,
            envelope: Envelope,
        ) -> Result<Vec<u8>> {
            let Begin::Guard {} = envelope.w4_review;
            ensure!(
                gate.review.is_some(),
                "Reviewed Wi-Fi Runtime access is unavailable"
            );
            let fd = unsafe { libc::fcntl(stream.as_raw_fd(), libc::F_DUPFD_CLOEXEC, 0) };
            ensure!(fd >= 0, "Review peer descriptor unavailable");
            let fd = unsafe { OwnedFd::from_raw_fd(fd) };
            let id = Uuid::new_v4();
            gate.connect(id, Arc::new(move || verify_peer(&fd)))
                .context("Review helper denied")?;
            let _retire = CloseOnDrop(gate.clone(), id);
            loop {
                let now = Instant::now();
                let challenge = gate
                    .challenge(id, now, || {
                        let mut nonce = [0u8; 32];
                        unsafe { libc::arc4random_buf(nonce.as_mut_ptr().cast(), nonce.len()) };
                        nonce
                    })
                    .context("Review challenge denied")?;
                write(
                    stream,
                    Reply::Challenge {
                        nonce: challenge.nonce,
                        review: Box::new(challenge.review),
                    },
                )
                .await?;
                let response =
                    read_frame_within(stream, super::super::REQUEST_LIMIT, LIFETIME).await?;
                let Request::Verified { nonce, review } = serde_json::from_slice(&response)? else {
                    anyhow::bail!("Expected a verified review response");
                };
                gate.admit(
                    id,
                    Instant::now(),
                    Challenge {
                        nonce,
                        review: *review,
                    },
                )
                .context("Review response denied")?;
                write(stream, Reply::Active {}).await?;
                let request =
                    read_frame_within(stream, super::super::REQUEST_LIMIT, REFRESH_START).await?;
                ensure!(
                    matches!(serde_json::from_slice(&request)?, Request::Refresh {}),
                    "Expected a review refresh"
                );
            }
        }
    }
}

#[cfg(test)]
mod w1_create_tests {
    include!("w1_create_tests.rs");
    use crate::model::{
        DesktopSessionRequest, DesktopSessionResponse, HistoryObservation, RenameRejection,
        SessionHistoryRow, StopIdentity, StopStatus,
    };

    async fn desktop(fixture: &Fixture, request: DesktopSessionRequest) -> DesktopSessionResponse {
        let reply = product_request(&fixture.root, &ProductRequest::DesktopSession { request })
            .await
            .unwrap();
        let ProductResponse::DesktopSession { response } = reply else {
            panic!("desktop product request failed: {reply:?}");
        };
        response
    }

    async fn session_history(fixture: &Fixture) -> Vec<SessionHistoryRow> {
        let DesktopSessionResponse::History {
            rows,
            next_cursor: None,
        } = desktop(fixture, DesktopSessionRequest::History { cursor: None }).await
        else {
            panic!("expected a complete history page");
        };
        rows
    }

    #[tokio::test]
    async fn w3_installed_terminal_ownership() {
        use crate::model::{INPUT_LEASE_TTL, ResizeEpoch, TerminalView};
        use std::time::Instant;

        let fixture = Fixture::new();
        let (_master, _slave, tty) = observation_pty();
        fixture.birth_device(&tty);
        let engine = fixture.engine().with_fixture_sender();
        let clock = engine.fixture_clock();
        let fixed = Instant::now();
        *clock.lock().unwrap() = Some(fixed);
        let job = fixture.serve_engine(engine, fixture.lane().await).await;
        let workspace = fixture.register().await;
        let CreateState::Confirmed { outcome, .. } =
            fixture.call(&create(Uuid::new_v4(), workspace, None)).await
        else {
            panic!("expected a live managed launch");
        };
        let runtime_id = outcome.runtime.runtime_id;
        let local = async |message| request(&fixture.root, &message).await.unwrap();
        let Response::TerminalOpened { status } = local(Request::OpenTerminal {
            runtime_id,
            view_id: Uuid::new_v4(),
        })
        .await
        else {
            panic!("expected terminal scope");
        };
        let terminal = status.terminal;
        let acquire = async || {
            let Response::TerminalControl { token, epoch } = local(Request::AcquireTerminal {
                terminal: terminal.clone(),
            })
            .await
            else {
                panic!("expected a terminal grant");
            };
            (token, epoch)
        };
        let observe = async |terminal: TerminalView, epoch| {
            local(Request::TerminalOwnership { terminal, epoch }).await
        };
        let check = async |terminal: TerminalView, epoch, held| {
            let response = observe(terminal.clone(), epoch).await;
            let wire = serde_json::to_value(response).unwrap();
            let expected = serde_json::json!({
                    "result": "terminal_ownership", "terminal": terminal, "epoch": epoch, "held": held
            });
            assert!(
                wire == expected,
                "Unexpected terminal ownership fields or values"
            );
        };
        let (token, epoch) = acquire().await;
        check(terminal.clone(), epoch, true).await;
        check(
            TerminalView {
                view_id: Uuid::new_v4(),
                ..terminal.clone()
            },
            epoch,
            false,
        )
        .await;
        check(
            terminal.clone(),
            ResizeEpoch {
                owner: Uuid::new_v4(),
                ..epoch
            },
            false,
        )
        .await;
        assert!(matches!(
            observe(
                terminal.clone(),
                ResizeEpoch {
                    agent: Uuid::new_v4(),
                    ..epoch
                }
            )
            .await,
            Response::TerminalChanged {}
        ));
        let mut changed = terminal.clone();
        changed.target.process_start += 1;
        assert!(matches!(
            observe(changed, epoch).await,
            Response::TerminalChanged {}
        ));
        let mut changed = terminal.clone();
        changed.agent_epoch = Uuid::new_v4();
        assert!(matches!(
            observe(changed, epoch).await,
            Response::TerminalChanged {}
        ));

        assert!(matches!(
            local(Request::Release { runtime_id, token }).await,
            Response::Accepted {}
        ));
        check(terminal.clone(), epoch, false).await;
        assert!(matches!(
            local(Request::TerminalStatus { terminal: terminal.clone() }).await,
            Response::TerminalStatus { status } if status.epoch == Some(epoch)
        ));

        let (_, epoch) = acquire().await;
        check(terminal.clone(), epoch, true).await;
        *clock.lock().unwrap() = Some(fixed + INPUT_LEASE_TTL);
        check(terminal.clone(), epoch, false).await;
        assert!(matches!(
            local(Request::TerminalStatus { terminal: terminal.clone() }).await,
            Response::TerminalStatus { status } if status.epoch == Some(epoch)
        ));
        fixture.set(&format!("{}.dead", outcome.runtime.tmux_name), "1\n");
        assert!(matches!(
            observe(terminal, epoch).await,
            Response::Error { .. }
        ));
        stop(job).await;
    }

    fn legacy_fixture(fixture: &Fixture, slot: u32) -> (Uuid, Uuid, String) {
        let (session, runtime) = (Uuid::new_v4(), Uuid::new_v4());
        let name = tmux_name(session, runtime);
        fixture.set(
            &format!("{name}.pane"),
            format!("${slot}|@{slot}|%{slot}|{}\n", std::process::id()),
        );
        fixture.set(&format!("{name}.dead"), "0\n");
        let names = fs::read_to_string(fixture.root.join("names")).unwrap_or_default();
        fixture.set("names", format!("{names}{name}\n"));
        (session, runtime, name)
    }

    #[tokio::test]
    async fn w3_rename_session() {
        let fixture = Fixture::new();
        let (_master, _slave, tty) = observation_pty();
        fixture.birth_device(&tty);
        let job = fixture.serve(fixture.lane().await).await;
        let workspace = fixture.register().await;
        let CreateState::Confirmed {
            outcome,
            current: PaneLiveness::Live,
            ..
        } = fixture.call(&create(Uuid::new_v4(), workspace, None)).await
        else {
            panic!("fixture did not settle its launch");
        };
        let session_id = outcome.runtime.session_id;
        let (legacy, _, _) = legacy_fixture(&fixture, 9);
        let rows = session_history(&fixture).await;
        assert_eq!(rows.len(), 2);
        let original = rows
            .iter()
            .find(|row| row.session_id == session_id)
            .unwrap()
            .clone();
        let legacy_original = rows
            .iter()
            .find(|row| row.session_id == legacy)
            .unwrap()
            .clone();
        assert_eq!(original.title_revision, 0);
        assert_eq!(legacy_original.title_revision, 0);

        let rename = |id, mutation_id, expected_title_revision, display_name| {
            DesktopSessionRequest::Rename {
                session_id: id,
                mutation_id,
                expected_title_revision,
                display_name,
            }
        };
        let mutation = Uuid::new_v4();
        let long = "🧪".repeat(120);
        let renamed = DesktopSessionResponse::Renamed {
            session_id,
            display_name: long.clone(),
            title_revision: 1,
        };
        assert_eq!(
            desktop(
                &fixture,
                rename(session_id, mutation, 0, format!(" \u{feff}{long} "))
            )
            .await,
            renamed
        );
        assert_eq!(
            desktop(&fixture, rename(session_id, mutation, 0, long.clone())).await,
            renamed
        );
        assert_eq!(
            desktop(&fixture, rename(session_id, mutation, 0, "Other".into())).await,
            DesktopSessionResponse::TitleConflict {
                session_id,
                display_name: Some(long.clone()),
                title_revision: 1
            }
        );
        assert_eq!(
            desktop(&fixture, rename(legacy, mutation, 0, "Other".into())).await,
            DesktopSessionResponse::TitleConflict {
                session_id: legacy,
                display_name: None,
                title_revision: 0
            }
        );
        for invalid in [
            " ".into(),
            "\u{feff}".into(),
            "x\n".into(),
            "a".repeat(121),
            "🧪".repeat(121),
        ] {
            assert_eq!(
                desktop(&fixture, rename(session_id, Uuid::new_v4(), 1, invalid)).await,
                DesktopSessionResponse::RenameRejected {
                    reason: RenameRejection::InvalidTitle
                }
            );
        }
        assert_eq!(
            desktop(
                &fixture,
                rename(Uuid::new_v4(), Uuid::new_v4(), 0, "Other".into())
            )
            .await,
            DesktopSessionResponse::RenameRejected {
                reason: RenameRejection::SessionUnknown
            }
        );
        let final_name = "Наступна назва";
        assert_eq!(
            desktop(
                &fixture,
                rename(session_id, Uuid::new_v4(), 1, final_name.into())
            )
            .await,
            DesktopSessionResponse::Renamed {
                session_id,
                display_name: final_name.into(),
                title_revision: 2
            }
        );
        assert_eq!(
            desktop(&fixture, rename(session_id, mutation, 0, long)).await,
            DesktopSessionResponse::TitleConflict {
                session_id,
                display_name: Some(final_name.into()),
                title_revision: 2
            }
        );
        let job = fixture.restart(job).await;
        let rows = session_history(&fixture).await;
        assert!(rows.contains(&SessionHistoryRow {
            display_name: Some(final_name.into()),
            title_revision: 2,
            ..original
        }));
        assert!(rows.contains(&legacy_original));
        assert_eq!(
            desktop(
                &fixture,
                rename(legacy, Uuid::new_v4(), 0, "Збережена сесія".into())
            )
            .await,
            DesktopSessionResponse::Renamed {
                session_id: legacy,
                display_name: "Збережена сесія".into(),
                title_revision: 1
            }
        );
        let job = fixture.restart(job).await;
        assert!(
            session_history(&fixture)
                .await
                .contains(&SessionHistoryRow {
                    display_name: Some("Збережена сесія".into()),
                    title_revision: 1,
                    ..legacy_original
                })
        );
        assert_eq!(fixture.dispatches(), 1);
        stop(job).await;
    }

    fn stop_fixture() -> Fixture {
        let fixture = Fixture::new();
        let tmux = TMUX
            .replace(
                "if test -f names; then cat names; fi\n      if test -p capacity-gate",
                r#"if test "${10-}" = '#{session_id}|#{session_name}'; then
        printf 'sample\n' >> stop-followup-samples
        test ! -f stop-followup-unavailable || exit 1
        for name in $(cat names); do
          if test -f "$name.pane"; then
            session=$(cut -d '|' -f 1 "$name.pane")
          else
            session=$(cut -d ':' -f 1 "$name.stamp")
          fi
          printf '%s|%s\n' "$session" "$name"
        done
        exit 0
      fi
      if test -f names; then cat names; fi
      if test -p capacity-gate"#,
            )
            .replace(
                "          name=${9##*kill-session -t =}",
                r#"          name=${9##*kill-session -t =}
          printf '%s\n' "$name" >> stop-invoked"#,
            )
            .replace(
                "    pane=$(cat \"$name.pane\")",
                r#"    test ! -f stop-pane-interrupted || kill -TERM "$$"
    grep -Fxq "$name" names || exit 1
    if test ! -f "$name.pane"; then
      printf 'RS_CREATE_NONCE=%s\n' "$nonce"
      test ! -f stop-pane-read-failed || exit 1
      exit 0
    fi
    pane=$(cat "$name.pane")"#,
            )
            .replace(
                "if test -f reject-stop; then exit 0; fi",
                r#"if test -f reject-stop; then
            if test "$#" -eq 10; then printf '%s\n' "$9" | awk '{print "rs-rejected-" $6}'; fi
            exit 0
          fi
          if test -f stop-intact; then exit 0; fi
          printf '%s\n' "$name" >> stop-dispatched
          test ! -f stop-reply-lost-before-effect || exit 1
          if test -f stop-witness-before-effect; then
            printf '%s\n' "$9" | awk '{print $6}'
            exit 0
          fi"#,
            )
            .replace(
                r#"printf '%s\n' "$9" | awk '{print $6}' ;;"#,
                r#"test ! -f stop-witness-lost || exit 1
          printf '%s\n' "$9" | awk '{print $6}' ;;"#,
            );
        tests::fixture_program(&fixture.root.join("tmux"), &tmux);
        let tty = fs::read_to_string(fixture.root.join("tty")).unwrap();
        fixture.birth_device(&tty);
        fixture
    }

    fn stop_request(operation: StopIdentity, submit: bool) -> DesktopSessionRequest {
        let StopIdentity {
            session_id,
            runtime_id: expected_runtime_id,
            mutation_id,
        } = operation;
        if submit {
            DesktopSessionRequest::Stop {
                session_id,
                expected_runtime_id,
                mutation_id,
            }
        } else {
            DesktopSessionRequest::StopStatus {
                session_id,
                expected_runtime_id,
                mutation_id,
            }
        }
    }

    #[tokio::test]
    async fn w3_exact_history_exit_uses_only_the_issued_attempt() {
        let fixture = stop_fixture();
        let catalog = fixture.lane().await;
        let engine = fixture.engine();
        let ProductResponse::WorkspaceRegistered { workspace } = catalog
            .call(ProductRequest::RegisterWorkspace {
                locator: fixture.workspace.to_str().unwrap().into(),
            })
            .await
        else {
            panic!("expected managed workspace");
        };
        let workspace_id = workspace.workspace_id;
        let CreateState::Confirmed { outcome, .. } = engine
            .create(
                &catalog,
                Uuid::new_v4(),
                workspace_id,
                model::ProviderProfile::Codex,
                None,
            )
            .await
        else {
            panic!("expected managed launch");
        };
        let runtime = outcome.runtime;
        let local = async |message| engine.handle(message, Some(&catalog)).await;
        let Response::TerminalOpened { status } = local(Request::OpenTerminal {
            runtime_id: runtime.runtime_id,
            view_id: Uuid::new_v4(),
        })
        .await
        .unwrap() else {
            panic!("expected the original terminal scope");
        };
        let operation_id = runtime.operation_id.unwrap();
        let session_id = runtime.session_id;
        let terminal = status.terminal;
        let observe = |terminal| Request::ExactHistoryExit {
            terminal,
            session_id,
            operation_id,
            workspace_id,
            budget_ms: 1000,
        };
        assert!(local(observe(terminal.clone())).await.is_err());
        let operation = StopIdentity {
            session_id,
            runtime_id: runtime.runtime_id,
            mutation_id: Uuid::new_v4(),
        };
        assert_eq!(
            engine
                .desktop_session(&catalog, stop_request(operation, true))
                .await,
            DesktopSessionResponse::Stop {
                operation,
                status: StopStatus::Stopped
            }
        );
        let (unrelated, _, name) = legacy_fixture(&fixture, 11);
        assert!(matches!(
            engine.desktop_session(&catalog, DesktopSessionRequest::History { cursor: None }).await,
            DesktopSessionResponse::History { rows, .. }
                if rows.iter().any(|row| row.session_id == unrelated && row.can_stop)
        ));
        let tmux_path = fixture.root.join("tmux");
        let tmux = fs::read_to_string(&tmux_path).unwrap();
        let probe = "        if test \"$#\" = 24; then\n";
        assert_eq!(tmux.matches(probe).count(), 1);
        let gate = r#"        if test "$#" = 24 && test -f "$name.history-stall"; then
          touch history-stalled
          exec /bin/sleep 20
        fi
"#;
        tests::fixture_program(
            &tmux_path,
            &tmux.replacen(probe, &format!("{gate}{probe}"), 1),
        );
        fixture.set(&format!("{name}.history-stall"), "");
        fixture.set("slow-discovery", "");
        assert!(matches!(
            tokio::time::timeout(Duration::from_secs(1), local(observe(terminal.clone())))
                .await.expect("exact proof waited for unrelated History"),
            Ok(Response::ExactHistoryExit {
                terminal: proved, session_id: session, operation_id: issued,
                workspace_id: workspace, stop_operation: Some(stop),
            }) if proved == terminal && session == session_id && issued == operation_id
                && workspace == workspace_id && stop.operation == operation
                && stop.status == model::HistoryStopStatus::Stopped
        ));
        assert!(!fixture.root.join("history-stalled").exists());
        let mut changed = terminal.clone();
        changed.target.generation = Uuid::new_v4();
        assert!(matches!(
            local(observe(changed)).await,
            Ok(Response::TerminalChanged {})
        ));
        let mut changed = terminal.clone();
        changed.agent_epoch = Uuid::new_v4();
        assert!(matches!(
            local(observe(changed)).await,
            Ok(Response::TerminalChanged {})
        ));

        for (alias_session, alias_runtime) in [
            (session_id, Uuid::new_v4()),
            (Uuid::new_v4(), runtime.runtime_id),
        ] {
            let db = rusqlite::Connection::open(fixture.catalog.join("catalog.sqlite3")).unwrap();
            db.execute(
                "INSERT INTO legacy_history (session_id, runtime_id, origin, proof)
                 VALUES (?1, ?2, 'legacy_managed', '{}')",
                rusqlite::params![alias_session.to_string(), alias_runtime.to_string()],
            )
            .unwrap();
            assert!(matches!(
                local(observe(terminal.clone())).await,
                Err(error) if error.to_string() == "Terminal History missing or ambiguous"
            ));
            db.execute(
                "DELETE FROM legacy_history WHERE session_id = ?1",
                [alias_session.to_string()],
            )
            .unwrap();
        }
        for (alias_session, alias_runtime) in [
            (session_id, Uuid::new_v4()),
            (Uuid::new_v4(), runtime.runtime_id),
        ] {
            let db = rusqlite::Connection::open(fixture.catalog.join("catalog.sqlite3")).unwrap();
            db.execute(
                "INSERT INTO diagnostic_creates (session_id, runtime_id, target, nonce, generation)
                 VALUES (?1, ?2, ?3, ?4, '{}')",
                rusqlite::params![
                    alias_session.to_string(),
                    alias_runtime.to_string(),
                    tmux_name(alias_session, alias_runtime),
                    Uuid::new_v4().to_string(),
                ],
            )
            .unwrap();
            assert!(matches!(
                local(observe(terminal.clone())).await,
                Err(error) if error.to_string() == "Terminal History missing or ambiguous"
            ));
            db.execute(
                "DELETE FROM diagnostic_creates WHERE runtime_id = ?1",
                [alias_runtime.to_string()],
            )
            .unwrap();
        }
    }

    #[tokio::test]
    async fn w3_stop() {
        let fixture = stop_fixture();
        let lane = fixture.lane().await;
        let job = fixture.serve(lane.clone()).await;
        let workspace = fixture.register().await;
        let CreateState::Confirmed {
            outcome,
            current: PaneLiveness::Live,
            ..
        } = fixture.call(&create(Uuid::new_v4(), workspace, None)).await
        else {
            panic!("fixture did not settle its launch");
        };
        let (session, runtime, target) = (
            outcome.runtime.session_id,
            outcome.runtime.runtime_id,
            outcome.runtime.tmux_name,
        );
        let (other_session, other_runtime, other_target) = legacy_fixture(&fixture, 8);
        let rows = session_history(&fixture).await;
        assert_eq!(rows.len(), 2);
        assert!(rows.iter().all(|row| row.can_stop));
        lane.run(move |db, _| {
            let proof = db.history_exact(other_session)?.unwrap().legacy.unwrap();
            let catalog::LegacyHistoryProof::Local {
                generation,
                terminal,
            } = &proof
            else {
                panic!("expected local legacy history");
            };
            let unstamped = catalog::LegacyHistoryProof::Local {
                generation: catalog::ServerGeneration {
                    token: Uuid::nil(),
                    ..*generation
                },
                terminal: model::TerminalTarget {
                    generation: Uuid::nil(),
                    ..terminal.clone()
                },
            };
            assert!(db.stamp_legacy_history(other_session, &unstamped, &proof)?);
            Ok(())
        })
        .await
        .unwrap();
        drop(lane);
        assert!(matches!(
            desktop(
                &fixture,
                DesktopSessionRequest::Rename {
                    session_id: session,
                    mutation_id: Uuid::new_v4(),
                    expected_title_revision: 0,
                    display_name: "Target".into(),
                }
            )
            .await,
            DesktopSessionResponse::Renamed { .. }
        ));
        let identity = |session_id, runtime_id| StopIdentity {
            session_id,
            runtime_id,
            mutation_id: Uuid::new_v4(),
        };
        let check = async |operation: StopIdentity, submit, status| {
            assert_eq!(
                desktop(&fixture, stop_request(operation, submit)).await,
                DesktopSessionResponse::Stop { operation, status }
            );
        };
        let wrong_runtime = identity(session, other_runtime);
        check(wrong_runtime, true, StopStatus::Refused).await;
        let changed_pane = identity(session, runtime);
        let pane_file = format!("{target}.pane");
        let pane = fs::read(fixture.root.join(&pane_file)).unwrap();
        fixture.set(&pane_file, format!("$1|@1|%7|{}\n", std::process::id()));
        check(changed_pane, true, StopStatus::Refused).await;
        fixture.set(&pane_file, &pane);
        check(changed_pane, true, StopStatus::Refused).await;

        let refused = identity(session, runtime);
        fixture.set("reject-stop", "");
        check(refused, true, StopStatus::Refused).await;
        fs::remove_file(fixture.root.join("reject-stop")).unwrap();
        check(refused, false, StopStatus::Refused).await;
        let intact = identity(session, runtime);
        fixture.set("stop-intact", "");
        fixture.set("stop-followup-unavailable", "");
        check(intact, true, StopStatus::Unconfirmed).await;
        let pending_observation = || async {
            let rows = session_history(&fixture).await;
            let row = rows.iter().find(|row| row.session_id == session).unwrap();
            assert_eq!(row.runtime_id, Some(runtime));
            assert_eq!(row.operation_id, outcome.runtime.operation_id);
            assert_eq!(
                row.stop_operation,
                Some(model::HistoryStop {
                    operation: intact,
                    status: model::HistoryStopStatus::Unconfirmed,
                })
            );
            assert!(!row.can_stop);
            assert!(rows.iter().any(|peer| peer.session_id == other_session
                && peer.runtime_id == Some(other_runtime)
                && peer.observation == HistoryObservation::Running
                && peer.can_stop));
            row.observation
        };
        assert_eq!(pending_observation().await, HistoryObservation::Running);
        fs::remove_file(fixture.root.join("stop-followup-unavailable")).unwrap();
        fixture.set(&pane_file, format!("$1|@1|%7|{}\n", std::process::id()));
        assert_eq!(pending_observation().await, HistoryObservation::Unavailable);
        fixture.set(&pane_file, pane);
        assert!(session_history(&fixture).await.iter().any(|row| {
            row.session_id == session
                && row.runtime_id == Some(runtime)
                && row.stop_operation.is_none()
                && row.observation == HistoryObservation::Running
                && row.can_stop
        }));
        check(intact, false, StopStatus::NotStopped).await;
        fs::remove_file(fixture.root.join("stop-intact")).unwrap();
        assert!(!fixture.root.join("stopped").exists());

        let accepted = identity(session, runtime);
        fixture.set("stop-followup-unavailable", "");
        check(accepted, true, StopStatus::Unconfirmed).await;
        let pending = session_history(&fixture)
            .await
            .into_iter()
            .find(|row| row.session_id == session)
            .unwrap();
        assert_eq!(pending.observation, HistoryObservation::Unavailable);
        assert_eq!(pending.stop_operation.unwrap().operation, accepted);
        assert!(!pending.can_stop);
        let concurrent = identity(session, runtime);
        check(concurrent, true, StopStatus::Conflict).await;
        check(
            StopIdentity {
                runtime_id: other_runtime,
                ..accepted
            },
            false,
            StopStatus::Conflict,
        )
        .await;
        assert_eq!(
            fs::read_to_string(fixture.root.join("names")).unwrap(),
            format!("{other_target}\n")
        );

        let job = fixture.restart(job).await;
        fs::remove_file(fixture.root.join("stop-followup-unavailable")).unwrap();
        fixture.set("replacement-server", "");
        check(accepted, false, StopStatus::Unconfirmed).await;
        fs::remove_file(fixture.root.join("replacement-server")).unwrap();
        let rows = session_history(&fixture).await;
        assert!(rows.iter().any(|row| {
            row.session_id == session
                && row.stop_operation.is_some_and(|stop| {
                    stop.operation == accepted && stop.status == model::HistoryStopStatus::Stopped
                })
        }));
        check(accepted, false, StopStatus::Stopped).await;
        check(accepted, true, StopStatus::Stopped).await;
        check(identity(session, runtime), true, StopStatus::AlreadyExited).await;
        check(concurrent, true, StopStatus::Conflict).await;
        let rows = session_history(&fixture).await;
        assert_eq!(rows.len(), 2);
        let stopped = rows.iter().find(|row| row.session_id == session).unwrap();
        assert_eq!(stopped.runtime_id, Some(runtime));
        assert_eq!(stopped.operation_id, outcome.runtime.operation_id);
        assert_eq!(stopped.observation, HistoryObservation::ConfirmedExited);
        assert_eq!(stopped.display_name.as_deref(), Some("Target"));
        assert_eq!(
            stopped.stop_operation,
            Some(model::HistoryStop {
                operation: accepted,
                status: model::HistoryStopStatus::Stopped
            })
        );
        assert!(rows.iter().any(|row| row.session_id == other_session
            && row.runtime_id == Some(other_runtime)
            && row.observation == HistoryObservation::Running
            && row.can_stop));
        assert_eq!(
            fs::read_to_string(fixture.root.join("stopped")).unwrap(),
            format!("{target}\n")
        );

        let uncertain = identity(other_session, other_runtime);
        fixture.set("stop-witness-lost", "");
        check(uncertain, true, StopStatus::Unconfirmed).await;
        fs::remove_file(fixture.root.join("stop-witness-lost")).unwrap();
        let job = fixture.restart(job).await;
        check(uncertain, false, StopStatus::Unconfirmed).await;
        check(uncertain, true, StopStatus::Unconfirmed).await;
        let rows = session_history(&fixture).await;
        assert!(rows.iter().any(|row| {
            row.session_id == other_session
                && row.runtime_id == Some(other_runtime)
                && row.observation == HistoryObservation::Unavailable
                && row.stop_operation
                    == Some(model::HistoryStop {
                        operation: uncertain,
                        status: model::HistoryStopStatus::Unconfirmed,
                    })
                && !row.can_stop
        }));
        assert_eq!(
            fs::read_to_string(fixture.root.join("stopped")).unwrap(),
            format!("{target}\n{other_target}\n")
        );
        assert_eq!(
            fs::read_to_string(fixture.root.join("stop-dispatched")).unwrap(),
            format!("{target}\n{other_target}\n")
        );
        stop(job).await;
        legacy_history_with_unconfirmed_stop_exit(ExitProjection::StopStatus).await;
        #[cfg(target_os = "macos")]
        {
            stop_before_dispatch_deadline().await;
            stop_during_repair(RepairStopCase::TemporaryContention).await;
            stop_during_repair(RepairStopCase::DeadlineExhausted).await;
            stop_during_repair(RepairStopCase::QueuedExpired).await;
            stop_during_repair(RepairStopCase::TransactionCommit).await;
            stop_during_repair(RepairStopCase::TransactionRollback).await;
            stop_during_repair(RepairStopCase::LostReply).await;
            stop_during_repair(RepairStopCase::DrainExpiry).await;
            println!("w3_stop: macOS Repair drain expiry regression passed");
        }
    }

    #[cfg(target_os = "macos")]
    async fn stop_before_dispatch_deadline() {
        use tokio::{sync::Notify, time::timeout};

        let fixture = stop_fixture();
        let lane = fixture.lane().await;
        let seed = fixture.serve(lane.clone()).await;
        let workspace = fixture.register().await;
        let CreateState::Confirmed { outcome, .. } =
            fixture.call(&create(Uuid::new_v4(), workspace, None)).await
        else {
            panic!("fixture did not settle its launch");
        };
        let runtime = outcome.runtime;
        let (session_id, runtime_id, target) =
            (runtime.session_id, runtime.runtime_id, runtime.tmux_name);
        stop(seed).await;
        let armed = Arc::new(Notify::new());
        let proceed = Arc::new(Notify::new());
        let proved = Arc::new(Notify::new());
        let dispatch = Arc::new(Notify::new());
        let conclusive_reply = Arc::new(engine::StopReplyPause::default());
        let mut engine = fixture.engine();
        engine.stop_after_arm = Some((armed.clone(), proceed.clone()));
        engine.stop_after_target_proof = Some((proved.clone(), dispatch.clone()));
        engine.stop_after_reply = Some(conclusive_reply.clone());
        let runtime_lane = engine.hold_runtime_lane_fixture(runtime_id).await;
        let job = fixture.serve_engine(engine, lane.clone()).await;
        assert!(session_history(&fixture).await[0].can_stop);

        let submit = async |operation| {
            let mut peer = connect_agent(&fixture.root).await.unwrap();
            let mut request = serde_json::to_vec(&ProductEnvelope {
                product: ProductRequest::DesktopSession {
                    request: stop_request(operation, true),
                },
            })
            .unwrap();
            request.push(b'\n');
            timeout(IO_TIMEOUT, peer.write_all(&request))
                .await
                .unwrap()
                .unwrap();
            let mut response = Vec::new();
            timeout(
                IO_TIMEOUT * 2,
                BufReader::new(peer).read_until(b'\n', &mut response),
            )
            .await
            .expect("Stop did not return after its pre-effect deadline")
            .unwrap();
            serde_json::from_slice::<ProductEnvelope<ProductResponse>>(&response)
                .unwrap()
                .product
        };
        let identity = || StopIdentity {
            session_id,
            runtime_id,
            mutation_id: Uuid::new_v4(),
        };
        let queued = identity();
        assert_eq!(
            submit(queued).await,
            ProductResponse::DesktopSession {
                response: DesktopSessionResponse::Blocked {
                    issue: ProductIssue::PendingUnavailable,
                },
            }
        );
        assert!(
            lane.run(move |db, _| db.stop_record(queued.mutation_id))
                .await
                .unwrap()
                .is_none()
        );
        drop(runtime_lane);
        assert!(!fixture.root.join("stop-invoked").exists());

        let pane_file = format!("{target}.pane");
        let original_pane = fs::read(fixture.root.join(&pane_file)).unwrap();
        let tmux = fixture.root.join("tmux");
        let paused_tmux = tmux.with_extension("paused");
        #[derive(Clone, Copy)]
        enum DispatchCase {
            Expired,
            PaneChanged,
            GuardChanged,
            SpawnFailed,
            Normal,
        }
        for case in [
            DispatchCase::Expired,
            DispatchCase::PaneChanged,
            DispatchCase::GuardChanged,
            DispatchCase::SpawnFailed,
            DispatchCase::Normal,
        ] {
            let operation = identity();
            let reply = submit(operation);
            tokio::pin!(reply);
            tokio::select! {
                result = &mut reply => panic!("Stop returned before its journal pause: {result:?}"),
                result = timeout(IO_TIMEOUT, armed.notified()) => result.unwrap(),
            }
            let expired_after = tokio::time::Instant::now() + IO_TIMEOUT;
            match case {
                DispatchCase::PaneChanged => {
                    fixture.set(&pane_file, format!("$1|@1|%999|{}\n", std::process::id()));
                }
                DispatchCase::GuardChanged => {
                    fixture.set("epoch", format!("{}:{}", Uuid::new_v4(), Uuid::new_v4()));
                }
                _ => {}
            }
            proceed.notify_one();
            if matches!(
                case,
                DispatchCase::Expired | DispatchCase::SpawnFailed | DispatchCase::Normal
            ) {
                tokio::select! {
                    result = &mut reply => panic!("Stop returned before its final target proof: {result:?}"),
                    result = timeout(IO_TIMEOUT, proved.notified()) => result.unwrap(),
                }
                match case {
                    DispatchCase::SpawnFailed => {
                        fs::rename(&tmux, &paused_tmux).unwrap();
                        dispatch.notify_one();
                    }
                    DispatchCase::Normal => {
                        dispatch.notify_one();
                        tokio::select! {
                            result = &mut reply => panic!("Stop returned before its reply pause: {result:?}"),
                            result = timeout(IO_TIMEOUT, conclusive_reply.observed.notified()) => result.unwrap(),
                        }
                        tokio::time::sleep_until(expired_after).await;
                        conclusive_reply.proceed.notify_one();
                    }
                    _ => {}
                }
            }
            let status = if matches!(case, DispatchCase::Normal) {
                StopStatus::Stopped
            } else {
                StopStatus::Refused
            };
            assert_eq!(
                reply.await,
                ProductResponse::DesktopSession {
                    response: DesktopSessionResponse::Stop { operation, status },
                }
            );
            assert_eq!(
                desktop(&fixture, stop_request(operation, false)).await,
                DesktopSessionResponse::Stop { operation, status },
            );
            match case {
                DispatchCase::PaneChanged => fixture.set(&pane_file, &original_pane),
                DispatchCase::GuardChanged => {
                    fs::remove_file(fixture.root.join("epoch")).unwrap();
                }
                DispatchCase::SpawnFailed => {
                    fs::rename(&paused_tmux, &tmux).unwrap();
                }
                _ => {}
            }
            if status == StopStatus::Refused {
                assert!(!fixture.root.join("stop-invoked").exists());
                assert!(session_history(&fixture).await[0].can_stop);
            }
        }
        assert_eq!(
            fs::read_to_string(fixture.root.join("stop-invoked")).unwrap(),
            format!("{target}\n")
        );
        stop(job).await;
    }

    #[cfg(target_os = "macos")]
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RepairStopCase {
        TemporaryContention,
        DeadlineExhausted,
        QueuedExpired,
        TransactionCommit,
        TransactionRollback,
        LostReply,
        DrainExpiry,
    }

    #[cfg(target_os = "macos")]
    async fn stop_during_repair(case: RepairStopCase) {
        use crate::model::{
            InstalledAgentIdentity, InstalledAgentMessage, InstalledAgentReply,
            InstalledAgentRequest, LocalFileIdentity,
        };
        use tokio::{sync::Notify, time::timeout};

        let fixture = stop_fixture();
        let armed = Arc::new(Notify::new());
        let proceed = Arc::new(Notify::new());
        let reply_lost_before_effect = case == RepairStopCase::LostReply;
        let drain_expires = case == RepairStopCase::DrainExpiry;
        let settlement_expires = matches!(
            case,
            RepairStopCase::DeadlineExhausted | RepairStopCase::QueuedExpired
        );
        let transaction_in_flight = matches!(
            case,
            RepairStopCase::TransactionCommit
                | RepairStopCase::TransactionRollback
                | RepairStopCase::DrainExpiry
        );
        let witness_committed = matches!(
            case,
            RepairStopCase::TemporaryContention
                | RepairStopCase::DeadlineExhausted
                | RepairStopCase::QueuedExpired
                | RepairStopCase::TransactionCommit
                | RepairStopCase::DrainExpiry
        );
        let after_reply =
            (!reply_lost_before_effect).then(|| Arc::new(engine::StopReplyPause::default()));
        let mut engine = fixture.engine();
        engine.stop_after_arm = Some((armed.clone(), proceed.clone()));
        engine.stop_after_reply = after_reply.clone();
        let file = LocalFileIdentity {
            device: 1,
            inode: 1,
        };
        let identity = InstalledAgentIdentity {
            registration: Uuid::new_v4(),
            instance: Uuid::new_v4(),
            pid: std::process::id(),
            birth: 1,
            support: file,
            run: file,
            helper: file,
            tmux: file,
        };
        let check_in = installed::CheckIn::new(
            UnixListener::bind(fixture.root.join("check-in.sock")).unwrap(),
            identity,
        );
        let lane = fixture.lane().await;
        let mut job = FixtureServer(tokio::spawn(serve_local_with_check_in(
            engine,
            Arc::new(AgentLock::acquire(&fixture.root).unwrap()),
            Some(lane.clone()),
            Some(Arc::new(check_in)),
            None,
        )));
        fixture.wait_listening(&job).await;
        let workspace = fixture.register().await;
        let CreateState::Confirmed { outcome, .. } =
            fixture.call(&create(Uuid::new_v4(), workspace, None)).await
        else {
            panic!("fixture did not settle its launch");
        };
        let runtime = outcome.runtime;
        let operation = StopIdentity {
            session_id: runtime.session_id,
            runtime_id: runtime.runtime_id,
            mutation_id: Uuid::new_v4(),
        };
        let dispatch_log = fixture.root.join("stop-dispatched");
        let invocation_log = fixture.root.join("stop-invoked");
        let killed = fixture.root.join("stopped");
        if reply_lost_before_effect {
            fixture.set("stop-reply-lost-before-effect", "");
        } else {
            fixture.set("stop-followup-unavailable", "");
        }
        let stop_submission = ProductRequest::DesktopSession {
            request: stop_request(operation, true),
        };
        let submit = product_request(&fixture.root, &stop_submission);
        tokio::pin!(submit);
        tokio::select! {
            result = &mut submit => panic!("Stop returned before its journal pause: {result:?}"),
            result = tokio::time::timeout(IO_TIMEOUT, armed.notified()) => result.unwrap(),
        }
        let journal = |lane: CatalogLane| async move {
            lane.run(move |db, _| Ok(db.stop_record(operation.mutation_id)?.unwrap()))
                .await
                .unwrap()
        };
        let original = journal(lane.clone()).await;
        assert_eq!(original.operation, operation);
        assert_eq!(original.disposition, catalog::StopDisposition::Armed);
        assert!(original.witness.is_some());
        assert!(!dispatch_log.exists());

        let identify = || async {
            let mut peer = connect_agent(&fixture.root).await.unwrap();
            let identified: InstalledAgentMessage<InstalledAgentReply> = exchange_on_ref(
                &mut peer,
                &InstalledAgentMessage {
                    installed: InstalledAgentRequest::Identify {},
                },
            )
            .await
            .unwrap();
            assert!(
                matches!(identified.installed, InstalledAgentReply::Identity { identity: observed } if observed == identity)
            );
            peer
        };
        let restart = move |mut peer| async move {
            let request = InstalledAgentMessage {
                installed: InstalledAgentRequest::Restart { identity },
            };
            let client_budget = Duration::from_secs(2);
            let started = tokio::time::Instant::now();
            let response: InstalledAgentMessage<InstalledAgentReply> =
                timeout(client_budget, exchange_on_ref(&mut peer, &request))
                    .await
                    .expect("Restart exceeded the native caller deadline")
                    .unwrap();
            let elapsed = started.elapsed();
            assert!(
                elapsed < client_budget,
                "Restart exceeded the native caller deadline"
            );
            (response.installed, elapsed)
        };
        let transaction = if transaction_in_flight {
            Some(lane.pause_stop_commit_fixture().await)
        } else {
            None
        };
        let mut release_catalog = if let Some(pause) = &after_reply {
            proceed.notify_one();
            tokio::time::timeout(IO_TIMEOUT, pause.observed.notified())
                .await
                .expect("Stop did not receive its guarded tmux reply");
            assert_eq!(
                fs::read_to_string(&killed).unwrap(),
                format!("{}\n", runtime.tmux_name)
            );
            if transaction_in_flight {
                None
            } else {
                let spare_slots = (case == RepairStopCase::QueuedExpired) as usize;
                let release = lane.hold_stop_worker_fixture(spare_slots).await;
                if spare_slots == 0 {
                    assert_eq!(
                        lane.call(ProductRequest::CatalogReadiness {}).await,
                        ProductResponse::Blocked {
                            issue: ProductIssue::CatalogBusy
                        }
                    );
                }
                Some(release)
            }
        } else {
            None
        };
        let wait_for_settlement = || async {
            let pause = after_reply.as_ref().unwrap();
            pause.proceed.notify_one();
            timeout(IO_TIMEOUT, pause.waiting.notified())
                .await
                .expect("Stop did not wait for catalog settlement");
        };
        if settlement_expires || transaction_in_flight {
            wait_for_settlement().await;
        }
        let release_transaction = if let Some((entered, release)) = transaction {
            timeout(IO_TIMEOUT, entered)
                .await
                .expect("Stop did not enter its settlement transaction")
                .unwrap();
            Some(release)
        } else {
            None
        };
        if case == RepairStopCase::QueuedExpired {
            timeout(IO_TIMEOUT, async {
                while !lane.fixture_queue_full() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("the queued Stop must occupy the last slot before its deadline");
        }
        if settlement_expires || transaction_in_flight {
            assert_eq!(
                submit.await.unwrap(),
                ProductResponse::DesktopSession {
                    response: DesktopSessionResponse::Stop {
                        operation,
                        status: StopStatus::Unconfirmed,
                    },
                }
            );
        }

        let later = StopIdentity {
            mutation_id: Uuid::new_v4(),
            ..operation
        };
        let admission_probe = StopIdentity {
            mutation_id: Uuid::nil(),
            ..operation
        };
        let peer = identify().await;
        let mut restarting = tokio::spawn(restart(peer));
        if !settlement_expires {
            let wait_for_closed_admission = timeout(Duration::from_secs(1), async {
                loop {
                    match desktop(&fixture, stop_request(admission_probe, true)).await {
                        DesktopSessionResponse::Blocked {
                            issue: ProductIssue::PendingUnavailable,
                        } => break,
                        DesktopSessionResponse::Blocked {
                            issue: ProductIssue::InvalidRequest,
                        } => tokio::time::sleep(Duration::from_millis(5)).await,
                        other => panic!("unexpected Stop admission probe: {other:?}"),
                    }
                }
            });
            tokio::select! {
                reply = &mut restarting => panic!("Repair replied before Stop settled: {reply:?}"),
                result = wait_for_closed_admission => {
                    result.expect("Repair did not close Stop admission");
                }
            }
            assert!(
                !restarting.is_finished(),
                "Repair replied before Stop settled"
            );
            assert!(!job.0.is_finished());
        }

        if case == RepairStopCase::TemporaryContention {
            wait_for_settlement().await;
            release_catalog.take().unwrap().send(()).unwrap();
        } else if reply_lost_before_effect {
            assert_eq!(
                journal(lane.clone()).await.disposition,
                catalog::StopDisposition::Armed
            );
            assert!(!dispatch_log.exists());
            proceed.notify_one();
        }
        if settlement_expires {
            assert!(matches!(
                restarting.await.unwrap().0,
                InstalledAgentReply::Refused {}
            ));
            assert!(!job.0.is_finished());
            release_catalog.take().unwrap().send(()).unwrap();
            assert!(
                matches!(restart(identify().await).await.0, InstalledAgentReply::Restarting { identity: observed } if observed == identity)
            );
        } else if drain_expires {
            let (reply, elapsed) = restarting.await.unwrap();
            assert!(matches!(reply, InstalledAgentReply::Refused {}));
            assert!(elapsed >= Duration::from_millis(1500));
            assert!(!job.0.is_finished());
            drop(identify().await);
            assert_eq!(
                desktop(&fixture, stop_request(admission_probe, true)).await,
                DesktopSessionResponse::Blocked {
                    issue: ProductIssue::InvalidRequest,
                },
            );
            let invalid_create = create(Uuid::nil(), workspace, None);
            assert_eq!(
                timeout(Duration::from_secs(1), fixture.call(&invalid_create))
                    .await
                    .expect("Repair did not reopen creation admission"),
                CreateState::Failed {
                    issue: ProductIssue::InvalidRequest,
                }
            );
            assert!(!job.0.is_finished());
            release_transaction.unwrap().send(true).unwrap();
            let persisted = journal(lane.clone()).await;
            assert_eq!(persisted.operation, original.operation);
            assert_eq!(persisted.witness, original.witness);
            assert_eq!(persisted.disposition, catalog::StopDisposition::Witnessed);
            for path in [&invocation_log, &dispatch_log, &killed] {
                assert_eq!(
                    fs::read_to_string(path).unwrap(),
                    format!("{}\n", runtime.tmux_name)
                );
            }
            assert!(
                matches!(restart(identify().await).await.0, InstalledAgentReply::Restarting { identity: observed } if observed == identity)
            );
        } else {
            if let Some(release) = release_transaction {
                release.send(witness_committed).unwrap();
            }
            assert!(
                matches!(restarting.await.unwrap().0, InstalledAgentReply::Restarting { identity: observed } if observed == identity)
            );
        }
        tokio::time::timeout(IO_TIMEOUT, &mut job.0)
            .await
            .expect("verified Restart did not drain the admitted Stop")
            .unwrap()
            .unwrap();
        drop(lane);
        fixture.wait_restart_released().await;
        let lane = fixture.lane().await;
        let job = fixture.serve(lane.clone()).await;
        let persisted = journal(lane).await;
        assert_eq!(persisted.operation, original.operation);
        assert_eq!(persisted.witness, original.witness);
        assert_eq!(
            persisted.disposition,
            if witness_committed {
                catalog::StopDisposition::Witnessed
            } else {
                catalog::StopDisposition::Armed
            }
        );

        if reply_lost_before_effect {
            fs::remove_file(fixture.root.join("stop-reply-lost-before-effect")).unwrap();
        } else {
            fs::remove_file(fixture.root.join("stop-followup-unavailable")).unwrap();
            if witness_committed {
                fixture.set("replacement-server", "");
            }
        }
        let history = || async {
            let rows = session_history(&fixture).await;
            let [row] = rows.as_slice() else {
                panic!("expected the original History row")
            };
            assert_eq!(row.session_id, operation.session_id);
            assert_eq!(row.runtime_id, Some(operation.runtime_id));
            assert_eq!(row.operation_id, runtime.operation_id);
            assert!(!row.can_stop);
            row.clone()
        };
        let pending = history().await;
        assert_eq!(
            pending.observation,
            if reply_lost_before_effect {
                HistoryObservation::Running
            } else {
                HistoryObservation::Unavailable
            }
        );
        assert_eq!(
            pending.stop_operation,
            Some(model::HistoryStop {
                operation,
                status: model::HistoryStopStatus::Unconfirmed
            })
        );
        if !witness_committed {
            for submit in [false, true] {
                assert_eq!(
                    desktop(&fixture, stop_request(operation, submit)).await,
                    DesktopSessionResponse::Stop {
                        operation,
                        status: StopStatus::Unconfirmed
                    },
                );
            }
            assert_eq!(
                desktop(&fixture, stop_request(later, true)).await,
                DesktopSessionResponse::Stop {
                    operation: later,
                    status: StopStatus::Conflict
                },
            );
            assert_eq!(history().await, pending);
        }
        if reply_lost_before_effect {
            let Response::Runtimes { runtimes } =
                request(&fixture.root, &Request::List {}).await.unwrap()
            else {
                panic!("expected live Runtime inventory");
            };
            assert!(runtimes.iter().any(|current| {
                current.session_id == runtime.session_id
                    && current.runtime_id == runtime.runtime_id
                    && current.operation_id == runtime.operation_id
                    && current.pane_id == runtime.pane_id
                    && !current.exited
            }));
            fixture.set("names", "");
            assert_eq!(
                history().await,
                SessionHistoryRow {
                    observation: HistoryObservation::Unavailable,
                    ..pending.clone()
                }
            );
            assert_eq!(
                desktop(&fixture, stop_request(operation, false)).await,
                DesktopSessionResponse::Stop {
                    operation,
                    status: StopStatus::Unconfirmed
                },
            );
            fixture.set("names", format!("{}\n", runtime.tmux_name));
            assert_eq!(history().await, pending);
            assert!(!killed.exists());
        } else if witness_committed {
            fs::remove_file(fixture.root.join("replacement-server")).unwrap();
            assert_eq!(
                history().await,
                SessionHistoryRow {
                    observation: HistoryObservation::ConfirmedExited,
                    stop_operation: Some(model::HistoryStop {
                        operation,
                        status: model::HistoryStopStatus::Stopped
                    }),
                    ..pending
                }
            );
            for submit in [false, true] {
                assert_eq!(
                    desktop(&fixture, stop_request(operation, submit)).await,
                    DesktopSessionResponse::Stop {
                        operation,
                        status: StopStatus::Stopped
                    },
                );
            }
        }
        if !reply_lost_before_effect {
            assert_eq!(
                fs::read_to_string(killed).unwrap(),
                format!("{}\n", runtime.tmux_name)
            );
        }
        assert_eq!(
            fs::read_to_string(dispatch_log).unwrap(),
            format!("{}\n", runtime.tmux_name)
        );
        if drain_expires {
            assert_eq!(
                fs::read_to_string(invocation_log).unwrap(),
                format!("{}\n", runtime.tmux_name)
            );
        }
        stop(job).await;
    }

    #[cfg(target_os = "macos")]
    async fn register_stop_fixture(fixture: &Fixture, lane: &CatalogLane) -> Uuid {
        let response = lane
            .call(ProductRequest::RegisterWorkspace {
                locator: fixture.workspace.to_str().unwrap().into(),
            })
            .await;
        let ProductResponse::WorkspaceRegistered { workspace } = response else {
            panic!("expected a workspace for the Stop fixture, got {response:?}");
        };
        workspace.workspace_id
    }

    #[cfg(target_os = "macos")]
    async fn create_stop_fixture_runtime(
        engine: &Engine,
        lane: &CatalogLane,
        workspace: Uuid,
    ) -> model::Runtime {
        let state = engine
            .create(
                lane,
                Uuid::new_v4(),
                workspace,
                model::ProviderProfile::Codex,
                None,
            )
            .await;
        let CreateState::Confirmed {
            outcome,
            current: PaneLiveness::Live,
            ..
        } = state
        else {
            panic!("expected a live Runtime for the Stop fixture, got {state:?}");
        };
        outcome.runtime
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w3_history_lifecycle_expired_stop_arm_settles_without_dispatch() {
        for after_commit in [false, true] {
            expired_stop_arm_settles_without_dispatch(after_commit, false).await;
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w3_stop_abandonment_retries_after_reader_contention() {
        expired_stop_arm_settles_without_dispatch(true, true).await;
        for refuse in [false, true] {
            observed_stop_retries_after_reader_contention(refuse).await;
        }
    }

    #[cfg(target_os = "macos")]
    async fn observed_stop_retries_after_reader_contention(refuse: bool) {
        use catalog::StopDisposition;
        use tokio::time::timeout;

        let fixture = stop_fixture();
        if refuse {
            fixture.set("reject-stop", "");
        }
        let lane = fixture.lane().await;
        let mut engine = fixture.engine();
        let pause = Arc::new(engine::StopReplyPause::default());
        engine.stop_after_reply = Some(pause.clone());
        let workspace = register_stop_fixture(&fixture, &lane).await;
        let runtime = create_stop_fixture_runtime(&engine, &lane, workspace).await;
        let operation = StopIdentity {
            session_id: runtime.session_id,
            runtime_id: runtime.runtime_id,
            mutation_id: Uuid::new_v4(),
        };
        let submit = engine.desktop_session(&lane, stop_request(operation, true));
        tokio::pin!(submit);
        tokio::select! {
            result = &mut submit => panic!("Stop returned before its guarded reply: {result:?}"),
            result = timeout(IO_TIMEOUT, pause.observed.notified()) => result.unwrap(),
        }

        let reader = rusqlite::Connection::open_with_flags(
            fixture.catalog.join("catalog.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .unwrap();
        reader.execute_batch("BEGIN DEFERRED").unwrap();
        let armed = || {
            reader
                .query_row(
                    "SELECT disposition FROM stop_operations WHERE mutation_id = ?1",
                    [operation.mutation_id.to_string()],
                    |row| row.get::<_, String>(0),
                )
                .unwrap()
        };
        assert_eq!(armed(), "armed");
        let (entered, commit) = lane.pause_stop_commit_fixture().await;
        pause.proceed.notify_one();
        tokio::select! {
            result = &mut submit => panic!("Stop returned before trying to settle its reply: {result:?}"),
            result = timeout(IO_TIMEOUT, entered) => result.unwrap().unwrap(),
        }
        commit.send(true).unwrap();
        assert_eq!(
            submit.await,
            DesktopSessionResponse::Stop {
                operation,
                status: StopStatus::Unconfirmed,
            }
        );
        assert_eq!(armed(), "armed");
        assert!(engine.stops.active.try_write().is_err());
        reader.execute_batch("ROLLBACK").unwrap();

        drop(
            timeout(IO_TIMEOUT, engine.stops.active.write())
                .await
                .unwrap(),
        );
        let saved = lane
            .run(move |db, _| Ok(db.stop_record(operation.mutation_id)?.unwrap()))
            .await
            .unwrap();
        assert_eq!(saved.operation, operation);
        assert!(saved.witness.is_some());
        let (disposition, status) = if refuse {
            (StopDisposition::Refused, StopStatus::Refused)
        } else {
            (StopDisposition::Witnessed, StopStatus::Stopped)
        };
        assert_eq!(saved.disposition, disposition);
        if !refuse {
            reader.execute_batch("BEGIN DEFERRED").unwrap();
            assert_eq!(armed(), "witnessed");
            let (entered, commit) = lane.pause_stop_commit_fixture().await;
            let refresh = engine.desktop_session(&lane, stop_request(operation, false));
            tokio::pin!(refresh);
            tokio::select! {
                result = &mut refresh => panic!("Stop refresh returned before final settlement: {result:?}"),
                result = timeout(IO_TIMEOUT, entered) => result.unwrap().unwrap(),
            }
            commit.send(true).unwrap();
            assert_eq!(
                refresh.await,
                DesktopSessionResponse::Stop {
                    operation,
                    status: StopStatus::Unconfirmed
                }
            );
            assert_eq!(armed(), "witnessed");
            assert!(engine.stops.active.try_write().is_err());
            reader.execute_batch("ROLLBACK").unwrap();
            drop(
                timeout(IO_TIMEOUT, engine.stops.active.write())
                    .await
                    .unwrap(),
            );
            let final_record = lane
                .run(move |db, _| Ok(db.stop_record(operation.mutation_id)?.unwrap()))
                .await
                .unwrap();
            assert_eq!(final_record.operation, operation);
            assert_eq!(final_record.witness, saved.witness);
            assert_eq!(final_record.disposition, StopDisposition::Stopped);
        }
        for submit in [false, true] {
            assert_eq!(
                engine
                    .desktop_session(&lane, stop_request(operation, submit))
                    .await,
                DesktopSessionResponse::Stop { operation, status }
            );
        }
        assert_eq!(
            fs::read_to_string(fixture.root.join("stop-invoked")).unwrap(),
            format!("{}\n", runtime.tmux_name)
        );
        assert_eq!(fixture.root.join("stopped").exists(), !refuse);
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w3_stop_and_rename_refuse_current_catalog_drift_after_readiness() {
        for (change, issue) in [
            (
                "ALTER TABLE workspaces ADD COLUMN incompatible TEXT",
                ProductIssue::CatalogUnsupported,
            ),
            (
                "UPDATE catalog_meta SET provision = '00000000-0000-0000-0000-000000000000'",
                ProductIssue::CatalogUnsafe,
            ),
        ] {
            let fixture = stop_fixture();
            let lane = fixture.lane().await;
            let engine = fixture.engine();
            let workspace = register_stop_fixture(&fixture, &lane).await;
            let runtime = create_stop_fixture_runtime(&engine, &lane, workspace).await;
            let operation = StopIdentity {
                session_id: runtime.session_id,
                runtime_id: runtime.runtime_id,
                mutation_id: Uuid::new_v4(),
            };
            assert_eq!(
                lane.call(ProductRequest::CatalogReadiness {}).await,
                ProductResponse::Ready {}
            );
            let path = fixture.catalog.join("catalog.sqlite3");
            let writer = rusqlite::Connection::open(&path).unwrap();
            writer.execute_batch(change).unwrap();
            writer.close().unwrap();
            let before = fs::read(&path).unwrap();
            for request in [
                DesktopSessionRequest::Rename {
                    session_id: runtime.session_id,
                    mutation_id: Uuid::new_v4(),
                    expected_title_revision: 0,
                    display_name: "New title".into(),
                },
                stop_request(operation, true),
            ] {
                assert_eq!(
                    engine.desktop_session(&lane, request).await,
                    DesktopSessionResponse::Blocked { issue },
                    "{change}"
                );
                assert_eq!(fs::read(&path).unwrap(), before);
            }
            assert!(
                lane.run(move |db, _| db.stop_record(operation.mutation_id))
                    .await
                    .unwrap()
                    .is_none()
            );
            assert!(!fixture.root.join("stop-dispatched").exists());
            assert!(!fixture.root.join("stop-invoked").exists());
        }
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w3_stop_revalidates_armed_dispatch_after_target_proof() {
        let fixture = stop_fixture();
        let lane = fixture.lane().await;
        let mut engine = fixture.engine();
        let observed = Arc::new(tokio::sync::Notify::new());
        let proceed = Arc::new(tokio::sync::Notify::new());
        engine.stop_after_target_proof = Some((observed.clone(), proceed.clone()));
        let workspace = register_stop_fixture(&fixture, &lane).await;
        let runtime = create_stop_fixture_runtime(&engine, &lane, workspace).await;
        let operation = StopIdentity {
            session_id: runtime.session_id,
            runtime_id: runtime.runtime_id,
            mutation_id: Uuid::new_v4(),
        };
        let submit = engine.desktop_session(&lane, stop_request(operation, true));
        tokio::pin!(submit);
        tokio::select! {
            result = &mut submit => panic!("Stop dispatched before catalog drift: {result:?}"),
            result = tokio::time::timeout(IO_TIMEOUT, observed.notified()) => result.unwrap(),
        }
        let writer = rusqlite::Connection::open(fixture.catalog.join("catalog.sqlite3")).unwrap();
        writer
            .execute_batch("ALTER TABLE sessions DROP COLUMN display_name")
            .unwrap();
        writer.close().unwrap();
        proceed.notify_one();
        assert_eq!(
            submit.await,
            DesktopSessionResponse::Blocked {
                issue: ProductIssue::CatalogUnsupported,
            }
        );
        assert_eq!(
            engine
                .desktop_session(&lane, stop_request(operation, false))
                .await,
            DesktopSessionResponse::Stop {
                operation,
                status: StopStatus::Refused,
            }
        );
        assert!(!fixture.root.join("stop-dispatched").exists());
        assert!(!fixture.root.join("stop-invoked").exists());
    }

    #[cfg(target_os = "macos")]
    async fn expired_stop_arm_settles_without_dispatch(after_commit: bool, hold_reader: bool) {
        let fixture = stop_fixture();
        let lane = fixture.lane().await;
        let engine = fixture.engine();
        let repair_fence = engine.stops.active.clone();
        let workspace = register_stop_fixture(&fixture, &lane).await;
        let runtime = create_stop_fixture_runtime(&engine, &lane, workspace).await;
        let operation = StopIdentity {
            session_id: runtime.session_id,
            runtime_id: runtime.runtime_id,
            mutation_id: Uuid::new_v4(),
        };
        let settlement = if after_commit {
            Some(lane.pause_stop_commit_fixture().await)
        } else {
            None
        };
        let (entered, release) = lane.pause_stop_arm_fixture(after_commit).await;
        let submit = engine.desktop_session(&lane, stop_request(operation, true));
        tokio::pin!(submit);
        tokio::select! {
            result = &mut submit => panic!("Stop returned before its initial write: {result:?}"),
            result = tokio::time::timeout(IO_TIMEOUT, entered) => result.unwrap().unwrap(),
        }
        let reader = if after_commit {
            let db = rusqlite::Connection::open_with_flags(
                fixture.catalog.join("catalog.sqlite3"),
                rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
            )
            .unwrap();
            if hold_reader {
                db.execute_batch("BEGIN DEFERRED").unwrap();
            }
            let disposition: String = db
                .query_row(
                    "SELECT disposition FROM stop_operations WHERE mutation_id = ?1",
                    [operation.mutation_id.to_string()],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(disposition, "armed");
            hold_reader.then_some(db)
        } else {
            None
        };
        assert_eq!(
            submit.await,
            DesktopSessionResponse::Blocked {
                issue: ProductIssue::WorkspaceCheckTimedOut
            }
        );
        assert!(repair_fence.try_write().is_err());
        release.send(()).unwrap();
        if let Some((entered, commit)) = settlement {
            tokio::time::timeout(IO_TIMEOUT, entered)
                .await
                .unwrap()
                .unwrap();
            assert!(repair_fence.try_write().is_err());
            commit.send(true).unwrap();
        }
        if let Some(reader) = reader {
            assert_eq!(
                engine
                    .desktop_session(&lane, stop_request(operation, false))
                    .await,
                DesktopSessionResponse::Stop {
                    operation,
                    status: StopStatus::Unconfirmed,
                }
            );
            assert!(repair_fence.try_write().is_err());
            reader.execute_batch("ROLLBACK").unwrap();
        }
        tokio::time::timeout(IO_TIMEOUT, async {
            loop {
                let saved = lane
                    .run(move |db, _| db.stop_record(operation.mutation_id))
                    .await
                    .unwrap();
                if saved.is_some_and(|saved| {
                    assert_eq!(saved.operation, operation);
                    saved.witness.is_some()
                        && saved.disposition == catalog::StopDisposition::Refused
                }) {
                    break;
                }
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("Abandoned Stop did not settle");
        drop(
            tokio::time::timeout(IO_TIMEOUT, repair_fence.write())
                .await
                .unwrap(),
        );
        for submit in [false, true] {
            assert_eq!(
                engine
                    .desktop_session(&lane, stop_request(operation, submit))
                    .await,
                DesktopSessionResponse::Stop {
                    operation,
                    status: StopStatus::Refused
                }
            );
        }
        assert!(!fixture.root.join("stop-dispatched").exists());
        assert!(!fixture.root.join("stop-invoked").exists());
        let DesktopSessionResponse::History {
            rows,
            next_cursor: None,
        } = engine
            .desktop_session(&lane, DesktopSessionRequest::History { cursor: None })
            .await
        else {
            panic!("expected History after abandonment");
        };
        assert_eq!(rows[0].observation, HistoryObservation::Running);
        assert!(rows[0].can_stop && rows[0].stop_operation.is_none());
    }

    #[tokio::test]
    async fn w3_history_lifecycle() {
        let fixture = Fixture::new();
        let (_master, _slave, tty) = observation_pty();
        fixture.birth_device(&tty);
        let lane = fixture.lane().await;
        let job = fixture.serve(lane.clone()).await;
        let workspace = fixture.register().await;
        let key = Uuid::new_v4();
        let CreateState::Confirmed {
            outcome,
            current: PaneLiveness::Live,
            ..
        } = fixture.call(&create(key, workspace, None)).await
        else {
            panic!("fixture did not settle its launch");
        };
        let runtime = outcome.runtime;
        let row = || async {
            let ProductResponse::DesktopSession {
                response:
                    DesktopSessionResponse::History {
                        mut rows,
                        next_cursor: None,
                    },
            } = product_request(
                &fixture.root,
                &ProductRequest::DesktopSession {
                    request: DesktopSessionRequest::History { cursor: None },
                },
            )
            .await
            .unwrap()
            else {
                panic!("catalog history unavailable");
            };
            assert_eq!(rows.len(), 1);
            let row = rows.pop().unwrap();
            assert_eq!(
                (row.session_id, row.runtime_id),
                (runtime.session_id, Some(runtime.runtime_id))
            );
            assert_eq!(row.operation_id, runtime.operation_id);
            row
        };
        assert_eq!(row().await.observation, HistoryObservation::Running);
        let operation = lane
            .run(move |db, _| db.operation(key))
            .await
            .unwrap()
            .unwrap();
        let original_target = fixture
            .engine()
            .history_live_target(&operation, &runtime)
            .await
            .unwrap();
        let before = fs::read(fixture.root.join("generation")).unwrap();
        fixture.set("generation", Uuid::new_v4().to_string());
        assert_eq!(row().await.observation, HistoryObservation::Unavailable);
        fixture.set("generation", before);
        let wrong_operation = model::Runtime {
            operation_id: Some(Uuid::new_v4()),
            ..runtime.clone()
        };
        assert!(
            fixture
                .engine()
                .history_live_target(&operation, &wrong_operation)
                .await
                .is_err()
        );

        #[cfg(all(target_os = "macos", debug_assertions))]
        {
            crate::w1_history::check_tmux_executable_fixture(&fixture.root);
            catalog::fixture_restore_v3(&fixture.catalog).unwrap();
            let (identity, provision) =
                catalog::installed_catalog_identity(&fixture.catalog).unwrap();
            let identity = identity.map(|id| (id.device, id.inode));
            let original_db = fs::read(fixture.catalog.join("catalog.sqlite3")).unwrap();
            let (version, operations) =
                catalog::w1_snapshot(&fixture.catalog, identity, provision, &[runtime.runtime_id])
                    .unwrap();
            assert_eq!(version, 3);
            assert_eq!(operations.len(), 1);
            assert_eq!(
                operations[0].launched_identity(),
                operation.launched_identity()
            );
            assert_eq!(
                fixture
                    .engine()
                    .history_live_target(&operations[0], &runtime)
                    .await
                    .unwrap(),
                original_target
            );
            assert!(
                catalog::w1_snapshot(
                    &fixture.catalog,
                    identity,
                    Uuid::new_v4(),
                    &[runtime.runtime_id]
                )
                .is_err()
            );
            assert_eq!(
                fs::read(fixture.catalog.join("catalog.sqlite3")).unwrap(),
                original_db
            );

            let history_host = Fixture::new();
            let history_lane = history_host.lane().await;
            let history_job = history_host.serve(history_lane.clone()).await;
            let attempt = operation.launched_identity().unwrap();
            let session_id = attempt.session_id;
            let runtime_id = attempt.runtime_id;
            let reference = model::SessionHistoryRow {
                session_id,
                runtime_id: Some(runtime_id),
                workspace_id: Some(operation.workspace_id),
                workspace_label: None,
                display_name: None,
                title_revision: 0,
                can_stop: false,
                stop_operation: None,
                provider: Some(operation.profile),
                operation_id: Some(operation.id),
                origin: model::HistoryOrigin::EnrolledW1,
                observation: HistoryObservation::Running,
                source_id: None,
                original_owner: None,
            };
            let proof = catalog::LegacyHistoryProof::W1 {
                source_id: Uuid::nil(),
                source: Box::new(catalog::W1Source {
                    id: "fixture".into(),
                    state: (0, 0),
                    catalog: identity,
                    provision,
                    helper: (0, 0),
                    tmux: fixture.root.join("tmux"),
                    tmux_binary: (0, 0),
                    tmux_socket: (0, 0),
                    agent_socket: (0, 0),
                    agent_pid: std::process::id(),
                    agent_birth: 1,
                    tmux_birth: 1,
                }),
                attempt: Box::new(attempt),
                terminal: original_target,
            };
            let stalled_reference = (reference.clone(), proof.clone());
            assert_eq!(
                history_lane
                    .run(move |db, _| db.retain_history(vec![(reference, proof)]))
                    .await
                    .unwrap(),
                1
            );
            drop(history_lane);
            let history_job = history_host.restart(history_job).await;
            let route = crate::w1_history::resolve(&history_host.root, session_id, runtime_id)
                .await
                .unwrap();
            assert!(route.open(Uuid::new_v4()).await.is_err());
            assert!(
                crate::w1_history::resolve(&history_host.root, session_id, Uuid::new_v4())
                    .await
                    .is_err()
            );
            let ProductResponse::DesktopSession {
                response:
                    DesktopSessionResponse::History {
                        rows,
                        next_cursor: None,
                    },
            } = product_request(
                &history_host.root,
                &ProductRequest::DesktopSession {
                    request: DesktopSessionRequest::History { cursor: None },
                },
            )
            .await
            .unwrap()
            else {
                panic!("retained W1 history is unavailable");
            };
            assert_eq!(rows.len(), 1);
            assert_eq!(
                (rows[0].session_id, rows[0].runtime_id),
                (session_id, Some(runtime_id))
            );
            assert_eq!(rows[0].origin, model::HistoryOrigin::EnrolledW1);
            assert_eq!(rows[0].observation, HistoryObservation::Unavailable);
            assert!(rows[0].original_owner.is_none());
            stop(history_job).await;
            history_with_stalled_w1_owner(stalled_reference).await;
            history_with_original_w1_agent_turnover().await;
        }
        #[cfg(not(all(target_os = "macos", debug_assertions)))]
        assert_eq!(original_target.runtime_id, runtime.runtime_id);

        drop(lane);
        #[cfg(all(target_os = "macos", debug_assertions))]
        let job = fixture.restart(job).await;
        let pane = operation.launched_identity().unwrap().pane;
        fixture.set(&format!("{}.dead", runtime.tmux_name), "1\n");
        fixture.set(
            &format!("{}.pane", runtime.tmux_name),
            format!("{}|{}|{}|\n", pane.session, pane.window, pane.pane),
        );
        assert_eq!(row().await.observation, HistoryObservation::ConfirmedExited);
        let job = fixture.restart(job).await;
        fs::remove_file(fixture.root.join("generation")).unwrap();
        assert_eq!(row().await.observation, HistoryObservation::ConfirmedExited);
        assert_eq!(fixture.dispatches(), 1);
        stop(job).await;

        let legacy = Fixture::new();
        let (session, runtime_id, name) = legacy_fixture(&legacy, 9);
        let legacy_lane = legacy.lane().await;
        let legacy_job = legacy.serve(legacy_lane.clone()).await;
        let rows = session_history(&legacy).await;
        assert_eq!(rows.len(), 1);
        let row = &rows[0];
        assert_eq!(
            (row.session_id, row.runtime_id),
            (session, Some(runtime_id))
        );
        assert_eq!(row.origin, model::HistoryOrigin::LegacyManaged);
        assert_eq!(row.observation, HistoryObservation::Running);
        assert!(row.workspace_id.is_none() && row.provider.is_none() && row.operation_id.is_none());

        legacy.set("names", "");
        fs::remove_file(legacy.root.join(format!("{name}.pane"))).unwrap();
        fs::remove_file(legacy.root.join(format!("{name}.dead"))).unwrap();
        let retained = vec![SessionHistoryRow {
            observation: HistoryObservation::Unavailable,
            can_stop: false,
            ..row.clone()
        }];
        assert_eq!(session_history(&legacy).await, retained);

        let new_runtime = Uuid::new_v4();
        let diagnostic_dispatches = legacy.root.join("diagnostic-dispatched");
        let generation_attempts = legacy.root.join("generation-attempts");
        for (session, runtime_id) in [(session, new_runtime), (Uuid::new_v4(), runtime_id)] {
            let response = request(
                &legacy.root,
                &diagnostic_create(&legacy, session, runtime_id),
            )
            .await
            .unwrap();
            assert!(
                matches!(&response, Response::Error { message }
                    if message == "session/runtime already exists; reconcile instead of retrying creation"),
                "unexpected diagnostic response for {session}/{runtime_id}: {response:?}"
            );
            assert!(
                !diagnostic_dispatches.exists(),
                "diagnostic creation dispatched for {session}/{runtime_id}"
            );
            assert!(!generation_attempts.exists());
            let reservation = legacy_lane
                .run(move |db, _| db.diagnostic(runtime_id, session))
                .await
                .unwrap();
            assert!(reservation.is_none());
            assert_eq!(session_history(&legacy).await, retained);
        }

        let generation = ServerGeneration {
            pid: 42,
            start: 100,
            token: Uuid::new_v4(),
        };
        let target = tmux_name(session, new_runtime);
        let nonce = Uuid::new_v4();
        rusqlite::Connection::open(legacy.catalog.join("catalog.sqlite3"))
            .unwrap()
            .execute(
                "INSERT INTO diagnostic_creates (session_id, runtime_id, target, nonce, generation)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
                rusqlite::params![
                    session.to_string(),
                    new_runtime.to_string(),
                    target,
                    nonce.to_string(),
                    serde_json::to_string(&generation).unwrap(),
                ],
            )
            .unwrap();
        let pid = std::process::id();
        legacy.set("generation", generation.token.to_string());
        legacy.set("names", format!("{target}\n"));
        legacy.set(&format!("{target}.pane"), format!("$10|@10|%10|{pid}\n"));
        legacy.set(&format!("{target}.dead"), "0\n");
        legacy.set(
            &format!("{target}.diagnostic"),
            format!("{nonce}:$10:@10:%10:{pid}\n"),
        );
        let response = request(
            &legacy.root,
            &diagnostic_create(&legacy, session, new_runtime),
        )
        .await
        .unwrap();
        assert!(
            matches!(&response, Response::Created { runtime }
                if (runtime.session_id, runtime.runtime_id) == (session, new_runtime)
                    && runtime.tmux_name == target && runtime.pane_id == "%10"),
            "existing diagnostic reservation failed to recover: {response:?}"
        );
        let mark = diagnostic_mark(&legacy_lane, session, new_runtime).await;
        assert_eq!(mark.nonce, nonce);
        assert_eq!(mark.generation, generation);
        assert_eq!(
            mark.pane.unwrap(),
            catalog::PaneIdentity {
                session: "$10".into(),
                window: "@10".into(),
                pane: "%10".into(),
                pid,
            }
        );
        assert!(!diagnostic_dispatches.exists());
        assert!(!generation_attempts.exists());
        assert_eq!(legacy.dispatches(), 0);
        assert_eq!(session_history(&legacy).await, retained);
        stop(legacy_job).await;

        use catalog::StopDisposition;
        for (disposition, projection) in [
            (StopDisposition::Armed, ExitProjection::StopStatus),
            (StopDisposition::Armed, ExitProjection::History),
            (StopDisposition::Settled, ExitProjection::ExactRow),
            (StopDisposition::Witnessed, ExitProjection::StopStatus),
        ] {
            history_with_unconfirmed_stop_exit(disposition, projection).await;
        }
        legacy_history_with_unconfirmed_stop_exit(ExitProjection::History).await;
        history_with_live_legacy_page().await;
    }

    enum ExitProjection {
        StopStatus,
        History,
        ExactRow,
    }

    async fn legacy_history_with_unconfirmed_stop_exit(projection: ExitProjection) {
        use catalog::StopDisposition;

        let fixture = stop_fixture();
        let generation = Uuid::new_v4().to_string();
        fixture.set("generation", &generation);
        let (session_id, runtime_id, target) = legacy_fixture(&fixture, 9);
        let lane = fixture.lane().await;
        let job = fixture.serve(lane.clone()).await;
        let rows = session_history(&fixture).await;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].origin, model::HistoryOrigin::LegacyManaged);
        assert_eq!(rows[0].observation, HistoryObservation::Running);
        assert!(rows[0].can_stop);

        let operation = StopIdentity {
            session_id,
            runtime_id,
            mutation_id: Uuid::new_v4(),
        };
        let unconfirmed = DesktopSessionResponse::Stop {
            operation,
            status: StopStatus::Unconfirmed,
        };
        fixture.set("stop-witness-before-effect", "");
        fixture.set("stop-followup-unavailable", "");
        assert_eq!(
            desktop(&fixture, stop_request(operation, true)).await,
            unconfirmed
        );
        for fault in ["stop-witness-before-effect", "stop-followup-unavailable"] {
            fs::remove_file(fixture.root.join(fault)).unwrap();
        }

        let saved = async |lane: &CatalogLane| {
            lane.run(move |db, _| {
                Ok((
                    db.history_exact(session_id)?.unwrap(),
                    db.stop_record(operation.mutation_id)?.unwrap(),
                ))
            })
            .await
            .unwrap()
        };
        let (original, journal) = saved(&lane).await;
        assert_eq!(journal.operation, operation);
        assert_eq!(journal.disposition, StopDisposition::Witnessed);
        assert_eq!(
            original.row.stop_operation,
            Some(model::HistoryStop {
                operation,
                status: model::HistoryStopStatus::Unconfirmed,
            })
        );
        assert_eq!(original.row.observation, HistoryObservation::Unavailable);
        assert!(!original.row.can_stop);

        let assert_unverified = async || {
            assert_eq!(
                desktop(&fixture, stop_request(operation, false)).await,
                unconfirmed
            );
            assert_eq!(session_history(&fixture).await, vec![original.row.clone()]);
            assert_eq!(saved(&lane).await.0.row, original.row);
        };
        let pane_file = format!("{target}.pane");
        fixture.set(&format!("{target}.dead"), "1\n");
        fixture.set(&pane_file, "$9|@99|%9|\n");
        assert_unverified().await;

        fixture.set(&pane_file, "$9|@9|%9|\n");
        fixture.set("generation", Uuid::new_v4().to_string());
        assert_unverified().await;

        fixture.set("generation", generation);
        let inventory_fault = format!("{target}.inventory-fault");
        fixture.set(&inventory_fault, "");
        assert_unverified().await;
        fs::remove_file(fixture.root.join(inventory_fault)).unwrap();

        let followup_log = fixture.root.join("stop-followup-samples");
        let followup_samples = || fs::read(&followup_log).unwrap_or_default();
        let prior_samples = followup_samples();
        let exited = SessionHistoryRow {
            observation: HistoryObservation::ConfirmedExited,
            ..original.row
        };
        match projection {
            ExitProjection::StopStatus => {
                assert_eq!(
                    desktop(&fixture, stop_request(operation, false)).await,
                    unconfirmed
                );
            }
            ExitProjection::History => {
                assert_eq!(session_history(&fixture).await, vec![exited.clone()]);
            }
            ExitProjection::ExactRow => unreachable!("legacy History has no managed attempt"),
        }
        assert_eq!(saved(&lane).await.0.row, exited);

        fixture.set("names", "");
        fs::remove_file(fixture.root.join(&pane_file)).unwrap();
        drop(lane);
        stop(job).await;
        fixture.wait_restart_released().await;
        let lane = fixture.lane().await;
        let job = fixture.serve(lane.clone()).await;
        assert_eq!(
            desktop(&fixture, stop_request(operation, false)).await,
            unconfirmed
        );
        assert_eq!(session_history(&fixture).await, vec![exited.clone()]);
        let (retained, current) = saved(&lane).await;
        assert_eq!(retained.row, exited);
        assert_eq!(retained.legacy, original.legacy);
        assert_eq!(current.operation, journal.operation);
        assert_eq!(current.disposition, journal.disposition);
        assert_eq!(current.witness, journal.witness);
        assert_eq!(followup_samples(), prior_samples);
        for log in ["stop-invoked", "stop-dispatched"] {
            assert_eq!(
                fs::read_to_string(fixture.root.join(log)).unwrap(),
                format!("{target}\n")
            );
        }
        assert!(!fixture.root.join("stopped").exists());
        stop(job).await;
    }

    async fn history_with_unconfirmed_stop_exit(
        disposition: catalog::StopDisposition,
        projection: ExitProjection,
    ) {
        use catalog::StopDisposition;

        let fixture = stop_fixture();
        let lane = fixture.lane().await;
        let job = fixture.serve(lane.clone()).await;
        let workspace = fixture.register().await;
        let CreateState::Confirmed { outcome, .. } =
            fixture.call(&create(Uuid::new_v4(), workspace, None)).await
        else {
            panic!("fixture did not settle its launch");
        };
        let runtime = outcome.runtime;
        let exact_terminal = if matches!(projection, ExitProjection::ExactRow) {
            let Response::TerminalOpened { status } = request(
                &fixture.root,
                &Request::OpenTerminal {
                    runtime_id: runtime.runtime_id,
                    view_id: Uuid::new_v4(),
                },
            )
            .await
            .unwrap() else {
                panic!("expected the original terminal scope");
            };
            Some(status.terminal)
        } else {
            None
        };
        let operation = StopIdentity {
            session_id: runtime.session_id,
            runtime_id: runtime.runtime_id,
            mutation_id: Uuid::new_v4(),
        };
        let unconfirmed = DesktopSessionResponse::Stop {
            operation,
            status: StopStatus::Unconfirmed,
        };
        let faults: &[&str] = match disposition {
            StopDisposition::Armed => &["stop-reply-lost-before-effect"],
            StopDisposition::Settled => &["stop-intact", "stop-followup-unavailable"],
            StopDisposition::Witnessed => {
                &["stop-witness-before-effect", "stop-followup-unavailable"]
            }
            _ => unreachable!("fixture requires an unconfirmed Stop"),
        };
        for fault in faults {
            fixture.set(fault, "");
        }
        assert_eq!(
            desktop(&fixture, stop_request(operation, true)).await,
            unconfirmed
        );
        for fault in faults {
            fs::remove_file(fixture.root.join(fault)).unwrap();
        }

        let saved = async |lane: &CatalogLane| {
            lane.run(move |db, _| {
                Ok((
                    db.history_exact(operation.session_id)?.unwrap(),
                    db.stop_record(operation.mutation_id)?.unwrap(),
                ))
            })
            .await
            .unwrap()
        };
        let (original, journal) = saved(&lane).await;
        assert_eq!(journal.disposition, disposition);
        assert_eq!(journal.operation, operation);
        if disposition != StopDisposition::Witnessed {
            let witness = journal.witness.clone().unwrap();
            assert!(
                !lane
                    .run(move |db, _| {
                        db.advance_stop(operation, &witness, disposition, StopDisposition::Stopped)
                    })
                    .await
                    .unwrap(),
                "the journal must require the guarded command witness before recording Stopped"
            );
        }
        let expected_stop = Some(model::HistoryStop {
            operation,
            status: model::HistoryStopStatus::Unconfirmed,
        });
        assert_eq!(original.row.stop_operation, expected_stop);
        let launch = original.operation.unwrap().launched_identity().unwrap();
        let pane = launch.pane;
        let target = &runtime.tmux_name;
        let pane_file = format!("{target}.pane");
        let stamp_file = format!("{target}.stamp");
        let stamp = fs::read(fixture.root.join(&stamp_file)).unwrap();
        fixture.set(&format!("{target}.dead"), "1\n");
        let retained_pane = format!("{}|{}|{}|\n", pane.session, pane.window, pane.pane);
        let followup_log = fixture.root.join("stop-followup-samples");
        let followup_samples = || fs::read(&followup_log).unwrap_or_default();
        let prior_samples = followup_samples();

        // @invariant: The session stays in inventory while its pane proof is missing.
        fs::remove_file(fixture.root.join(&pane_file)).unwrap();
        let assert_saved_unverified = async |reason: &str| {
            assert_eq!(
                desktop(&fixture, stop_request(operation, false)).await,
                unconfirmed,
                "{reason} changed Stop status"
            );
            let (record, stop) = saved(&lane).await;
            assert_eq!(record.row, original.row, "{reason} changed durable History");
            assert_eq!(stop.operation, journal.operation);
            assert_eq!(stop.disposition, journal.disposition);
            assert_eq!(stop.witness, journal.witness);
        };
        assert_eq!(
            session_history(&fixture).await,
            vec![original.row.clone()],
            "missing pane changed the History row"
        );
        assert_saved_unverified("missing pane").await;
        assert_eq!(
            followup_samples(),
            prior_samples,
            "a retained session without pane proof must not use the Stop absence check"
        );

        fixture.set("stop-pane-read-failed", "");
        assert_eq!(
            session_history(&fixture).await,
            vec![original.row.clone()],
            "a failed pane read after the nonce changed the History row"
        );
        assert_saved_unverified("failed pane read").await;
        assert_eq!(
            followup_samples(),
            prior_samples,
            "partial session evidence must not use the Stop absence check"
        );
        fs::remove_file(fixture.root.join("stop-pane-read-failed")).unwrap();

        if disposition == StopDisposition::Witnessed {
            fixture.set("stop-pane-interrupted", "");
            fixture.set("names", "");
            assert_eq!(
                session_history(&fixture).await,
                vec![original.row.clone()],
                "an interrupted pane read changed the History row"
            );
            assert_saved_unverified("interrupted pane read").await;
            assert_eq!(
                followup_samples(),
                prior_samples,
                "an interrupted pane read must not use the Stop absence check"
            );
            fs::remove_file(fixture.root.join("stop-pane-interrupted")).unwrap();
            fixture.set("names", format!("{target}\n"));
        }

        fixture.set(
            &pane_file,
            format!("{}|{}|%999|\n", pane.session, pane.window),
        );
        fixture.set(
            &stamp_file,
            format!("{}:{}:%999:{}\n", pane.session, pane.window, pane.pid),
        );
        assert_eq!(
            session_history(&fixture).await,
            vec![original.row.clone()],
            "conflicting retained pane changed the History row"
        );
        assert_saved_unverified("conflicting retained pane").await;
        assert_eq!(
            followup_samples(),
            prior_samples,
            "conflicting retained pane must leave the exit unverified"
        );

        fixture.set(&pane_file, &retained_pane);
        assert_eq!(
            session_history(&fixture).await,
            vec![original.row.clone()],
            "conflicting launch stamp changed the History row"
        );
        assert_saved_unverified("conflicting launch stamp").await;
        assert_eq!(
            followup_samples(),
            prior_samples,
            "conflicting launch stamp must leave the exit unverified"
        );

        fixture.set(&stamp_file, stamp);
        let exited = SessionHistoryRow {
            observation: HistoryObservation::ConfirmedExited,
            ..original.row.clone()
        };
        assert!(!exited.can_stop);
        let prior_samples = followup_samples();
        match projection {
            ExitProjection::StopStatus => {
                assert_eq!(
                    desktop(&fixture, stop_request(operation, false)).await,
                    unconfirmed
                );
                assert_eq!(saved(&lane).await.0.row, exited, "exit seen by Stop status");
            }
            ExitProjection::History => {
                assert_eq!(session_history(&fixture).await, vec![exited.clone()]);
            }
            ExitProjection::ExactRow => {
                let terminal = exact_terminal.unwrap();
                let proof = request(
                    &fixture.root,
                    &Request::ExactHistoryExit {
                        terminal: terminal.clone(),
                        session_id: operation.session_id,
                        operation_id: runtime.operation_id.unwrap(),
                        workspace_id: workspace,
                        budget_ms: 1000,
                    },
                )
                .await
                .unwrap();
                assert!(matches!(proof, Response::ExactHistoryExit {
                    terminal: proved, stop_operation, ..
                } if proved == terminal && stop_operation == expected_stop));
                let (mut exact, _) = saved(&lane).await;
                fixture
                    .engine()
                    .enrich_history_row(
                        &lane,
                        &mut exact,
                        tokio::time::Instant::now() + engine::HISTORY_PAGE_BUDGET,
                    )
                    .await;
                assert_eq!(exact.row, exited, "exact History row");
            }
        }
        fs::remove_file(fixture.root.join(&pane_file)).unwrap();
        assert_eq!(
            session_history(&fixture).await,
            vec![exited.clone()],
            "exact retained pane"
        );
        assert_eq!(
            followup_samples(),
            prior_samples,
            "exact exit must not depend on Stop reconciliation"
        );
        assert_eq!(
            saved(&lane).await.0.row,
            exited,
            "exact exit was not persisted"
        );
        assert_eq!(
            desktop(&fixture, stop_request(operation, false)).await,
            unconfirmed
        );
        stop(job).await;
        drop(lane);

        fixture.set("names", "");
        fixture.wait_restart_released().await;
        let lane = fixture.lane().await;
        let job = fixture.serve(lane.clone()).await;
        assert_eq!(
            session_history(&fixture).await,
            vec![exited.clone()],
            "exact exit after restart"
        );
        let (persisted, stop_record) = saved(&lane).await;
        assert_eq!(persisted.row, exited);
        assert_eq!(stop_record.operation, operation);
        assert_eq!(stop_record.disposition, journal.disposition);
        assert_eq!(stop_record.witness, journal.witness);
        for submit in [false, true] {
            assert_eq!(
                desktop(&fixture, stop_request(operation, submit)).await,
                unconfirmed
            );
        }
        assert_eq!(
            followup_samples(),
            prior_samples,
            "saved exit must supersede later absence as Runtime evidence"
        );
        let (after_refresh, after_stop) = saved(&lane).await;
        assert_eq!(after_refresh.row, exited);
        assert_eq!(after_stop.disposition, disposition);
        if disposition == StopDisposition::Witnessed {
            let witness = after_stop.witness.unwrap();
            assert!(
                !lane
                    .run(move |db, _| {
                        db.advance_stop(operation, &witness, disposition, StopDisposition::Stopped)
                    })
                    .await
                    .unwrap(),
                "reconciliation with stale History must respect the persisted exit"
            );
        }
        let later = StopIdentity {
            mutation_id: Uuid::new_v4(),
            ..operation
        };
        assert_eq!(
            desktop(&fixture, stop_request(later, true)).await,
            DesktopSessionResponse::Stop {
                operation: later,
                status: StopStatus::Conflict,
            },
        );
        assert_eq!(
            fs::read_to_string(fixture.root.join("stop-invoked")).unwrap(),
            format!("{target}\n")
        );
        let dispatched = fixture.root.join("stop-dispatched");
        if disposition != StopDisposition::Settled {
            assert_eq!(
                fs::read_to_string(dispatched).unwrap(),
                format!("{target}\n")
            );
        } else {
            assert!(!dispatched.exists());
        }
        assert!(!fixture.root.join("stopped").exists());
        stop(job).await;
    }

    async fn history_with_live_legacy_page() {
        let fixture = Fixture::new();
        let lane = fixture.lane().await;
        let job = fixture.serve(lane.clone()).await;
        let mut identities = Vec::new();
        let mut names = String::new();
        for slot in 10..18 {
            fixture.set("names", "");
            let (session, runtime, name) = legacy_fixture(&fixture, slot);
            let rows = session_history(&fixture).await;
            let row = rows
                .iter()
                .find(|row| row.session_id == session)
                .unwrap_or_else(|| panic!("legacy fixture slot {slot} is missing from History"));
            assert_eq!(row.runtime_id, Some(runtime), "legacy fixture slot {slot}");
            assert_eq!(
                row.observation,
                HistoryObservation::Running,
                "legacy fixture slot {slot}"
            );
            identities.push((session, runtime));
            names.push_str(&format!("{name}\n"));
        }
        fixture.set("names", names);
        identities.sort_unstable();
        let DesktopSessionResponse::History {
            rows,
            next_cursor: None,
        } = desktop(
            &fixture,
            DesktopSessionRequest::History {
                cursor: Some(Uuid::from_u128(1).simple().to_string()),
            },
        )
        .await
        else {
            panic!("expected a complete retained legacy page");
        };
        assert_eq!(rows.len(), identities.len());
        let retained_session = identities[0].0;
        for (row, (session, runtime)) in rows.iter().zip(identities) {
            assert_eq!((row.session_id, row.runtime_id), (session, Some(runtime)));
            assert_eq!(row.origin, model::HistoryOrigin::LegacyManaged);
            assert_eq!(row.observation, HistoryObservation::Running);
            assert!(row.can_stop);
        }
        let retained = lane
            .run(move |db, _| Ok(db.history_exact(retained_session)?.unwrap()))
            .await
            .unwrap();
        stop(job).await;
        history_with_stalled_legacy_discovery(retained.row, retained.legacy.unwrap()).await;
    }

    async fn history_with_stalled_legacy_discovery(
        reference: SessionHistoryRow,
        proof: catalog::LegacyHistoryProof,
    ) {
        use model::HISTORY_PAGE_LIMIT;

        let fixture = Fixture::new();
        let mut healthy = [
            (legacy_fixture(&fixture, 10), 10),
            (legacy_fixture(&fixture, 12), 12),
        ];
        healthy.sort_unstable_by_key(|((session, _, _), _)| *session);
        let (stalled, _, stalled_name) = legacy_fixture(&fixture, 11);
        let [
            ((first, first_runtime, first_name), first_pane),
            ((second, second_runtime, second_name), second_pane),
        ] = healthy;
        let mut inventory = String::new();
        let pid = std::process::id();
        inventory.push_str(&format!(
            "{second_name}\t%{second_pane}\t{pid}\t0\t100\t30\tfixture\n"
        ));
        inventory.push_str(&format!(
            "{stalled_name}\t%11\t{pid}\t0\t100\t30\tfixture\n"
        ));
        for pane in 20..20 + HISTORY_PAGE_LIMIT - 2 {
            let name = tmux_name(Uuid::new_v4(), Uuid::new_v4());
            inventory.push_str(&format!("{name}\t%{pane}\t\t0\t100\t30\tfixture\n"));
        }
        inventory.push_str(&format!(
            "{first_name}\t%{first_pane}\t{pid}\t0\t100\t30\tfixture\n"
        ));
        fixture.set("history-inventory", inventory);
        let anchor = "        if test \"$#\" = 24; then\n";
        assert_eq!(TMUX.matches(anchor).count(), 1);
        let stall = r#"        if test "$#" = 24 && test -f "$name.history-stall"; then
          printf '%s\n' "$name" > history-stalled
          exec /bin/sleep 20
        fi
"#;
        let list_panes = "  list-panes)\n";
        assert_eq!(TMUX.matches(list_panes).count(), 1);
        let inventory_override = r#"    if test "$5" = -a && test -s names; then
      cat history-inventory
      exit
    fi
"#;
        let tmux = TMUX
            .replacen(anchor, &format!("{stall}{anchor}"), 1)
            .replacen(list_panes, &format!("{list_panes}{inventory_override}"), 1);
        tests::fixture_program(&fixture.root.join("tmux"), &tmux);
        fixture.set(&format!("{stalled_name}.history-stall"), "");

        let lane = fixture.lane().await;
        let fillers: Vec<_> = (0..HISTORY_PAGE_LIMIT - 1)
            .rev()
            .map(|index| Uuid::from_u128(u128::MAX - index as u128))
            .collect();
        let seed_ids = fillers.clone();
        lane.run(move |db, _| {
            let catalog::LegacyHistoryProof::Local {
                generation,
                terminal,
            } = proof
            else {
                panic!("expected a local legacy proof");
            };
            let seed: Vec<_> = seed_ids
                .into_iter()
                .map(|session_id| {
                    let runtime_id = Uuid::new_v4();
                    let row = SessionHistoryRow {
                        session_id,
                        runtime_id: Some(runtime_id),
                        ..reference.clone()
                    };
                    let proof = catalog::LegacyHistoryProof::Local {
                        generation,
                        terminal: model::TerminalTarget {
                            runtime_id,
                            ..terminal.clone()
                        },
                    };
                    (row, proof)
                })
                .collect();
            assert_eq!(db.retain_history(seed.clone())?, seed.len());
            for (row, proof) in seed {
                assert!(db.confirm_legacy_exit(row.session_id, &proof, 1)?);
            }
            Ok(())
        })
        .await
        .unwrap();
        let job = fixture.serve(lane.clone()).await;
        let read_page = async |cursor| {
            let DesktopSessionResponse::History { rows, next_cursor } = tokio::time::timeout(
                HISTORY_RESPONSE_LIMIT,
                desktop(&fixture, DesktopSessionRequest::History { cursor }),
            )
            .await
            .expect("stalled legacy candidate exceeded the History response budget") else {
                panic!("expected a catalog History page");
            };
            (rows, next_cursor)
        };
        let order: Vec<_> = [first, second].into_iter().chain(fillers).collect();
        let (rows, cursor) = read_page(None).await;
        assert_eq!(
            fs::read_to_string(fixture.root.join("history-stalled"))
                .unwrap()
                .trim(),
            stalled_name
        );
        lane.run(move |db, _| {
            assert!(db.history_exact(stalled)?.is_none());
            for (session, runtime) in [(first, first_runtime), (second, second_runtime)] {
                let record = db
                    .history_exact(session)?
                    .unwrap_or_else(|| panic!("completed legacy proof missing for {session}"));
                assert!(matches!(
                    record.legacy,
                    Some(catalog::LegacyHistoryProof::Local { terminal, .. })
                        if terminal.runtime_id == runtime
                ));
            }
            Ok(())
        })
        .await
        .unwrap();
        assert_eq!(
            rows.iter().map(|row| row.session_id).collect::<Vec<_>>(),
            order[..HISTORY_PAGE_LIMIT]
        );
        for (row, runtime) in rows.iter().zip([first_runtime, second_runtime]) {
            assert_eq!(row.runtime_id, Some(runtime));
            assert_eq!(row.origin, model::HistoryOrigin::LegacyManaged);
            assert_eq!(row.observation, HistoryObservation::Running);
            assert!(row.can_stop);
        }
        assert_eq!(
            cursor,
            Some(order[HISTORY_PAGE_LIMIT - 1].simple().to_string())
        );
        let (continuation, end) = read_page(cursor.clone()).await;
        assert_eq!(end, None);
        assert_eq!(continuation.len(), 1);
        assert_eq!(continuation[0].session_id, order[HISTORY_PAGE_LIMIT]);
        assert_eq!(
            continuation[0].observation,
            HistoryObservation::ConfirmedExited
        );

        fixture.set("names", "");
        let (retained, next_cursor) = read_page(None).await;
        assert_eq!(next_cursor, cursor);
        assert_eq!(retained.len(), rows.len());
        for (row, previous) in retained.iter().zip(rows) {
            if [first, second].contains(&previous.session_id) {
                assert_eq!(
                    *row,
                    SessionHistoryRow {
                        observation: HistoryObservation::Unavailable,
                        can_stop: false,
                        ..previous
                    }
                );
            } else {
                assert_eq!(*row, previous);
            }
        }
        stop(job).await;
    }

    const HISTORY_RESPONSE_LIMIT: Duration =
        engine::HISTORY_PAGE_BUDGET.saturating_add(Duration::from_millis(600));

    #[cfg(all(target_os = "macos", debug_assertions))]
    async fn launch_history_runtime(fixture: &Fixture, workspace: Uuid) -> model::Runtime {
        let CreateState::Confirmed {
            outcome,
            current: PaneLiveness::Live,
            ..
        } = fixture.call(&create(Uuid::new_v4(), workspace, None)).await
        else {
            panic!("expected a live History fixture launch");
        };
        outcome.runtime
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    async fn original_w1_agent_fixture(
        fixture: &Fixture,
        count: usize,
    ) -> (crate::w1_history::LiveSourceFixture, Vec<model::Runtime>) {
        let job = fixture.serve(fixture.lane().await).await;
        let workspace = fixture.register().await;
        let mut runtimes = Vec::new();
        for _ in 0..count {
            runtimes.push(launch_history_runtime(fixture, workspace).await);
        }
        stop(job).await;
        fixture.wait_restart_released().await;
        catalog::fixture_restore_v3(&fixture.catalog).unwrap();
        let source = crate::w1_history::LiveSourceFixture::new(
            &fixture.root,
            &fixture.catalog,
            runtimes.clone(),
        );
        (source, runtimes)
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    #[tokio::test]
    async fn w3_history_open_reproves_original_route_at_dispatch_and_return() {
        use model::{
            CommittedGeometry, ObservationState, TerminalSize, TerminalStatus, TerminalView,
        };
        use tokio::{sync::Notify, time::timeout};

        let original = Fixture::new();
        let (_master, _slave, tty) = observation_pty();
        original.birth_device(&tty);
        let (source, runtimes) = original_w1_agent_fixture(&original, 1).await;
        let runtime = &runtimes[0];
        let destination = Fixture::new();
        let lane = destination.lane().await;
        assert_eq!(source.enroll(&lane).await.unwrap(), 1);
        let (session, runtime_id) = (runtime.session_id, runtime.runtime_id);
        let proof = lane
            .run(move |db, _| db.w1_history_target(session, runtime_id))
            .await
            .unwrap()
            .unwrap();
        let catalog::LegacyHistoryProof::W1 { terminal, .. } = &proof else {
            panic!("expected an original W1 terminal route");
        };
        let status = TerminalStatus {
            terminal: TerminalView {
                target: terminal.clone(),
                view_id: Uuid::nil(),
                agent_epoch: Uuid::new_v4(),
            },
            committed: CommittedGeometry {
                size: TerminalSize {
                    cols: runtime.width,
                    rows: runtime.height,
                },
                revision: 0,
                intent: None,
            },
            epoch: None,
            provider: None,
            observation: ObservationState::Observed,
        };
        let replies = source.prepare_open(status.clone());
        let generation = fs::read(original.root.join("generation")).unwrap();
        let invocation_count = || replies.requests.load(Ordering::Relaxed);
        let mut expected_requests = 0;
        for lose_agent in [true, false] {
            for during_reply in [false, true] {
                source.replace_after(0);
                let admission = Notify::new();
                let finish_admission = Notify::new();
                let opening = source.open(proof.clone(), Uuid::new_v4(), async || {
                    admission.notify_one();
                    if !during_reply {
                        finish_admission.notified().await;
                    }
                    Ok(())
                });
                tokio::pin!(opening);
                tokio::select! {
                    result = &mut opening => panic!("W1 Open returned before admission: {result:?}"),
                    result = timeout(IO_TIMEOUT, admission.notified()) => result.unwrap(),
                }
                if during_reply {
                    tokio::select! {
                        result = &mut opening => panic!("W1 Open returned before its reply: {result:?}"),
                        result = timeout(IO_TIMEOUT, replies.received.notified()) => result.unwrap(),
                    }
                    expected_requests += 1;
                }
                assert_eq!(invocation_count(), expected_requests);
                if lose_agent {
                    source.replace_peer();
                } else {
                    original.set("generation", Uuid::new_v4().to_string());
                }
                if during_reply {
                    replies.proceed.notify_one();
                } else {
                    finish_admission.notify_one();
                }
                let refusal = opening.await.unwrap_err();
                assert_eq!(
                    refusal.to_string(),
                    if lose_agent {
                        "Original W1 peer changed"
                    } else {
                        "Original W1 tmux generation changed"
                    }
                );
                assert_eq!(invocation_count(), expected_requests);
                if lose_agent {
                    source.restore(1);
                } else {
                    original.set("generation", &generation);
                }
            }
        }

        let view_id = Uuid::new_v4();
        let opening = source.open(proof, view_id, async || Ok(()));
        tokio::pin!(opening);
        tokio::select! {
            result = &mut opening => panic!("W1 Open returned before its stable reply: {result:?}"),
            result = timeout(IO_TIMEOUT, replies.received.notified()) => result.unwrap(),
        }
        replies.proceed.notify_one();
        let (directory, tmux, observed) = opening.await.unwrap();
        assert_eq!(directory, original.root);
        assert_eq!(tmux, original.root.join("tmux"));
        assert_eq!(
            observed,
            TerminalStatus {
                terminal: TerminalView {
                    view_id,
                    ..status.terminal
                },
                ..status
            }
        );
        assert_eq!(invocation_count(), expected_requests + 1);
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    #[tokio::test]
    async fn w3_history_lifecycle_queued_w1_enrollment() {
        let original = Fixture::new();
        let (_master, _slave, tty) = observation_pty();
        original.birth_device(&tty);
        let tmux = TMUX.replacen(
            "  display-message)\n",
            r#"  display-message)
    if test -f move-tmux-on-generation &&
      test "${6-}" = '#{pid}|#{start_time}|#{@rs_create_generation}'; then
      rm move-tmux-on-generation
      mv tmux.sock original-tmux.sock
    fi
"#,
            1,
        );
        tests::fixture_program(&original.root.join("tmux"), &tmux);
        let (source, runtimes) = original_w1_agent_fixture(&original, 2).await;
        let catalog_before = fs::read(original.catalog.join("catalog.sqlite3")).unwrap();
        let generation = fs::read(original.root.join("generation")).unwrap();
        let destination = Fixture::new();
        let lane = destination.lane().await;
        let session_ids = [runtimes[0].session_id, runtimes[1].session_id];

        for joined in [1, 2] {
            source.replace_after(joined);
            let err = source.enroll(&lane).await.unwrap_err();
            assert_eq!(err.to_string(), "Original W1 peer changed");
            let pinned = source.source();
            lane.run(move |db, _| {
                assert_eq!(db.enrolled_w1_count(&pinned)?, 0);
                for id in session_ids {
                    assert!(db.history_exact(id)?.is_none());
                }
                Ok(())
            })
            .await
            .unwrap();
            assert_eq!(
                fs::read(original.root.join("generation")).unwrap(),
                generation
            );
            assert_eq!(
                fs::read(original.catalog.join("catalog.sqlite3")).unwrap(),
                catalog_before
            );
            source.restore(2);
        }

        #[derive(Clone, Copy, Debug)]
        enum Drift {
            Agent,
            CatalogFile,
            CatalogProof,
            CatalogVersion,
            TmuxSocket,
            TmuxSocketDuringGeneration,
            TmuxGeneration,
            PaneExit,
            TargetGone,
        }
        let catalog_path = original.catalog.join("catalog.sqlite3");
        let saved_catalog = original.root.join("original.sqlite3");
        let tmux_path = original.root.join("tmux.sock");
        let saved_tmux = original.root.join("original-tmux.sock");
        let target = &runtimes[1].tmux_name;
        let dead = format!("{target}.dead");
        let names = fs::read_to_string(original.root.join("names")).unwrap();
        for drift in [
            Drift::Agent,
            Drift::CatalogFile,
            Drift::CatalogProof,
            Drift::CatalogVersion,
            Drift::TmuxSocket,
            Drift::TmuxSocketDuringGeneration,
            Drift::TmuxGeneration,
            Drift::PaneExit,
            Drift::TargetGone,
        ] {
            source.replace_after(0);
            let release = lane.hold_stop_worker_fixture(1).await;
            let enrollment = source.enroll(&lane);
            tokio::pin!(enrollment);
            tokio::select! {
                result = &mut enrollment => panic!("Enrollment completed before retention: {result:?}"),
                result = tokio::time::timeout(IO_TIMEOUT, async {
                    while !lane.fixture_queue_full() {
                        tokio::task::yield_now().await;
                    }
                }) => result.expect("Enrollment did not reach the catalog queue"),
            }
            let mut replacement_tmux = None;
            match drift {
                Drift::Agent => source.replace_peer(),
                Drift::CatalogFile => {
                    fs::rename(&catalog_path, &saved_catalog).unwrap();
                    fs::copy(&saved_catalog, &catalog_path).unwrap();
                }
                Drift::CatalogProof => {
                    let db = rusqlite::Connection::open(&catalog_path).unwrap();
                    assert_eq!(
                        db.execute("DELETE FROM create_operations", []).unwrap(),
                        runtimes.len()
                    );
                }
                Drift::CatalogVersion => {
                    drop(original.lane().await);
                    original.wait_catalog_released().await;
                }
                Drift::TmuxSocket => {
                    fs::rename(&tmux_path, &saved_tmux).unwrap();
                    let peer = UnixListener::bind(&tmux_path).unwrap();
                    fs::set_permissions(&tmux_path, fs::Permissions::from_mode(0o600)).unwrap();
                    replacement_tmux = Some(peer);
                }
                Drift::TmuxSocketDuringGeneration => original.set("move-tmux-on-generation", ""),
                Drift::TmuxGeneration => original.set("generation", Uuid::new_v4().to_string()),
                Drift::PaneExit => original.set(&dead, "1\n"),
                Drift::TargetGone => original.set("names", format!("{}\n", runtimes[0].tmux_name)),
            }
            release.send(()).unwrap();
            let error = enrollment.await.unwrap_err();
            assert_eq!(
                error.to_string(),
                "W1 enrollment blocked (PendingUnavailable)",
                "{drift:?}"
            );
            match drift {
                Drift::Agent => source.restore(2),
                Drift::CatalogFile => fs::rename(&saved_catalog, &catalog_path).unwrap(),
                Drift::CatalogProof | Drift::CatalogVersion => {
                    fs::write(&catalog_path, &catalog_before).unwrap()
                }
                Drift::TmuxSocket | Drift::TmuxSocketDuringGeneration => {
                    drop(replacement_tmux);
                    fs::rename(&saved_tmux, &tmux_path).unwrap();
                }
                Drift::TmuxGeneration => original.set("generation", &generation),
                Drift::PaneExit | Drift::TargetGone => {
                    assert_eq!(
                        fs::read(original.root.join("generation")).unwrap(),
                        generation
                    );
                    assert_eq!(fs::read(&catalog_path).unwrap(), catalog_before);
                    original.set(&dead, "0\n");
                    original.set("names", &names);
                }
            }
            let pinned = source.source();
            lane.run(move |db, _| {
                assert_eq!(db.enrolled_w1_count(&pinned)?, 0);
                for id in session_ids {
                    assert!(db.history_exact(id)?.is_none());
                }
                Ok(())
            })
            .await
            .unwrap();
        }

        assert_eq!(source.enroll(&lane).await.unwrap(), runtimes.len());
        let pinned = source.source();
        lane.run(move |db, _| {
            assert_eq!(db.enrolled_w1_count(&pinned)?, runtimes.len());
            for runtime in runtimes {
                let record = db.history_exact(runtime.session_id)?.unwrap();
                assert_eq!(record.row.runtime_id, Some(runtime.runtime_id));
                assert_eq!(record.row.operation_id, runtime.operation_id);
                assert!(record.row.source_id.is_some_and(|id| !id.is_nil()));
                assert!(matches!(
                    record.legacy,
                    Some(catalog::LegacyHistoryProof::W1 { source, .. }) if *source == pinned
                ));
            }
            Ok(())
        })
        .await
        .unwrap();
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    #[tokio::test]
    async fn w3_history_lifecycle_queued_w1_enrollment_holds_source_through_rollback_and_commit() {
        let original = stop_fixture();
        let original_lane = original.lane().await;
        let engine = original.engine();
        let workspace = register_stop_fixture(&original, &original_lane).await;
        let runtime = create_stop_fixture_runtime(&engine, &original_lane, workspace).await;
        let session_id = runtime.session_id;
        let record = original_lane
            .run(move |db, _| Ok(db.history_exact(session_id)?.unwrap()))
            .await
            .unwrap();
        let operation = record.operation.unwrap();
        let terminal = engine
            .history_live_target(&operation, &runtime)
            .await
            .unwrap();
        drop(original_lane);
        original.wait_catalog_released().await;
        catalog::fixture_restore_v3(&original.catalog).unwrap();
        let (files, provision) = catalog::installed_catalog_identity(&original.catalog).unwrap();
        let source = catalog::W1Source {
            id: "fixture".into(),
            state: (0, 0),
            catalog: files.map(|id| (id.device, id.inode)),
            provision,
            helper: (0, 0),
            tmux: original.root.join("tmux"),
            tmux_binary: (0, 0),
            tmux_socket: (0, 0),
            agent_socket: (0, 0),
            agent_pid: std::process::id(),
            agent_birth: 1,
            tmux_birth: 1,
        };
        let ids = [runtime.runtime_id];
        let observe = || catalog::w1_snapshot(&original.catalog, source.catalog, provision, &ids);
        let expected = observe().unwrap();
        assert_eq!(expected, (3, vec![operation.clone()]));
        let rows = vec![(
            SessionHistoryRow {
                origin: model::HistoryOrigin::EnrolledW1,
                ..record.row
            },
            catalog::LegacyHistoryProof::W1 {
                source_id: Uuid::nil(),
                source: Box::new(source.clone()),
                attempt: Box::new(operation.launched_identity().unwrap()),
                terminal: terminal.clone(),
            },
        )];
        let destination = Fixture::new();
        let lane = destination.lane().await;
        let retention_check = || {
            let handle = tokio::runtime::Handle::current();
            let engine = original.engine();
            let generation = operation.generation;
            let targets = vec![(operation.clone(), runtime.clone(), terminal.clone())];
            move |proof: &catalog::W1CatalogSnapshot| {
                handle
                    .block_on(w1_history::recheck_enrollment_targets(
                        engine, generation, targets,
                    ))
                    .map_err(|_| ProductIssue::PendingUnavailable)?;
                proof.verify()
            }
        };
        let names = fs::read(original.root.join("names")).unwrap();
        let dead = format!("{}.dead", runtime.tmux_name);
        let source_before = fs::read(original.catalog.join("catalog.sqlite3")).unwrap();
        for (change, issue) in [
            (
                "ALTER TABLE workspaces ADD COLUMN incompatible TEXT".into(),
                ProductIssue::CatalogUnsupported,
            ),
            (
                "PRAGMA journal_mode = WAL".into(),
                ProductIssue::CatalogUnsupported,
            ),
            (
                format!(
                    "UPDATE catalog_meta SET provision = '{}' WHERE singleton = 1",
                    Uuid::new_v4()
                ),
                ProductIssue::CatalogUnsafe,
            ),
        ] {
            let incompatible = Fixture::new();
            let incompatible_lane = incompatible.lane().await;
            let path = incompatible.catalog.join("catalog.sqlite3");
            let db = rusqlite::Connection::open(&path).unwrap();
            db.execute_batch(&change).unwrap();
            db.close().unwrap();
            let before = fs::read(&path).unwrap();
            assert_eq!(
                incompatible_lane
                    .run_enrollment(
                        rows.clone(),
                        source.clone(),
                        original.catalog.clone(),
                        expected.clone(),
                        |_| -> Result<(), ProductIssue> {
                            panic!("incompatible destination reached original peer reproof")
                        },
                    )
                    .await,
                Err(issue),
            );
            assert_eq!(fs::read(&path).unwrap(), before);
            assert_eq!(
                fs::read(original.catalog.join("catalog.sqlite3")).unwrap(),
                source_before
            );
            assert_eq!(observe().unwrap(), expected);
        }
        for (file, stale, live) in [
            (dead.as_str(), b"1\n".as_slice(), b"0\n".as_slice()),
            ("names", b"".as_slice(), names.as_slice()),
        ] {
            let release = lane.hold_stop_worker_fixture(1).await;
            let enrollment = lane.run_enrollment(
                rows.clone(),
                source.clone(),
                original.catalog.clone(),
                expected.clone(),
                retention_check(),
            );
            tokio::pin!(enrollment);
            tokio::select! {
                result = &mut enrollment => panic!("Enrollment bypassed its queued check: {result:?}"),
                result = tokio::time::timeout(IO_TIMEOUT, async {
                    while !lane.fixture_queue_full() {
                        tokio::task::yield_now().await;
                    }
                }) => result.unwrap(),
            }
            original.set(file, stale);
            release.send(()).unwrap();
            assert_eq!(enrollment.await, Err(ProductIssue::PendingUnavailable));
            original.set(file, live);
            let pinned = source.clone();
            lane.run(move |db, _| {
                assert!(db.history_exact(session_id)?.is_none());
                assert_eq!(db.enrolled_w1_count(&pinned)?, 0);
                Ok(())
            })
            .await
            .unwrap();
        }
        let tmux_path = original.root.join("tmux");
        let tmux = fs::read_to_string(&tmux_path).unwrap();
        let last_birth_line = r#"            "$(cat tty)" "$(option_value "$name.initializer")" "$(option_value "$name.birth")""#;
        assert_eq!(tmux.matches(last_birth_line).count(), 1);
        let turnover = tmux.replace(
            last_birth_line,
            &format!(
                "{last_birth_line}\n{}",
                r#"          if test -f generation-after-birth; then
            if test -f birth-sampled; then
              mv generation-after-birth generation
            else
              touch birth-sampled
            fi
          fi"#,
            ),
        );
        let generation = fs::read(original.root.join("generation")).unwrap();
        let replacement = Uuid::new_v4().to_string();
        tests::fixture_program(&tmux_path, &turnover);
        original.set("generation-after-birth", &replacement);
        assert_eq!(
            lane.run_enrollment(
                rows.clone(),
                source.clone(),
                original.catalog.clone(),
                expected.clone(),
                retention_check(),
            )
            .await,
            Err(ProductIssue::PendingUnavailable)
        );
        assert_eq!(
            fs::read_to_string(original.root.join("generation")).unwrap(),
            replacement
        );
        assert_eq!(
            fs::read(original.catalog.join("catalog.sqlite3")).unwrap(),
            source_before
        );
        assert_eq!(observe().unwrap(), expected);
        lane.run(move |db, _| {
            assert!(db.history_exact(session_id)?.is_none());
            Ok(())
        })
        .await
        .unwrap();
        original.set("generation", generation);
        tests::fixture_program(&tmux_path, &tmux);

        let catalog_path = original.catalog.join("catalog.sqlite3");
        let write_provision = |id| {
            let path = catalog_path.clone();
            async move {
                tokio::time::timeout(
                    IO_TIMEOUT,
                    tokio::process::Command::new("/usr/bin/sqlite3")
                        .args(["-batch", "-bail", "-cmd", ".timeout 100"])
                        .arg(path)
                        .arg(format!(
                            "UPDATE catalog_meta SET provision = '{id}' WHERE singleton = 1"
                        ))
                        .kill_on_drop(true)
                        .output(),
                )
                .await
                .unwrap()
                .unwrap()
            }
        };

        for commit in [false, true] {
            let (entered, release) = lane.pause_enrollment_commit_fixture().await;
            let enrollment = lane.run_enrollment(
                rows.clone(),
                source.clone(),
                original.catalog.clone(),
                expected.clone(),
                retention_check(),
            );
            tokio::pin!(enrollment);
            tokio::select! {
                result = &mut enrollment => panic!("Enrollment returned before its commit: {result:?}"),
                result = tokio::time::timeout(IO_TIMEOUT, entered) => result.unwrap().unwrap(),
            }
            assert_eq!(
                catalog::installed_catalog_identity(&original.catalog).unwrap(),
                (files, provision)
            );
            assert_eq!(observe().unwrap(), expected);
            let changed = Uuid::new_v4();
            let output = write_provision(changed).await;
            assert!(!output.status.success());
            assert!(
                String::from_utf8_lossy(&output.stderr).contains("database is locked"),
                "{output:?}"
            );

            release.send(commit).unwrap();
            if commit {
                assert_eq!(enrollment.await.unwrap(), 1);
            } else {
                assert_eq!(
                    enrollment.await.unwrap_err(),
                    ProductIssue::PendingUnavailable
                );
            }
            let pinned = source.clone();
            lane.run(move |db, _| {
                assert_eq!(db.history_exact(session_id)?.is_some(), commit);
                assert_eq!(db.enrolled_w1_count(&pinned)?, usize::from(commit));
                Ok(())
            })
            .await
            .unwrap();
            let output = write_provision(changed).await;
            assert!(output.status.success(), "{output:?}");
            let output = write_provision(provision).await;
            assert!(output.status.success(), "{output:?}");
        }
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    async fn history_with_original_w1_agent_turnover() {
        let original = Fixture::new();
        let (_original_master, _original_slave, tty) = observation_pty();
        original.birth_device(&tty);
        let (source, runtimes) = original_w1_agent_fixture(&original, 1).await;
        let runtime = &runtimes[0];
        let generation = fs::read(original.root.join("generation")).unwrap();
        let catalog_before = fs::read(original.catalog.join("catalog.sqlite3")).unwrap();
        let source = Arc::new(source);

        let history = Fixture::new();
        let (_history_master, _history_slave, tty) = observation_pty();
        history.birth_device(&tty);
        let lane = history.lane().await;
        assert_eq!(source.enroll(&lane).await.unwrap(), 1);
        let mut engine = history.engine();
        engine.history_live_source_fixture = Some(source.clone());
        let job = history.serve_engine(engine, lane.clone()).await;
        let workspace = history.register().await;
        let healthy = launch_history_runtime(&history, workspace).await;

        let page = || async {
            let DesktopSessionResponse::History {
                mut rows,
                next_cursor: None,
            } = tokio::time::timeout(
                HISTORY_RESPONSE_LIMIT,
                desktop(
                    &history,
                    DesktopSessionRequest::History {
                        cursor: Some(Uuid::from_u128(1).simple().to_string()),
                    },
                ),
            )
            .await
            .expect("original W1 probe exceeded the History response budget")
            else {
                panic!("expected a complete retained History page");
            };
            assert_eq!(rows.len(), 2);
            assert!(rows[0].session_id < rows[1].session_id);
            let healthy_index = rows
                .iter()
                .position(|row| row.session_id == healthy.session_id);
            assert_running_history_row(&rows.remove(healthy_index.unwrap()), &healthy);
            rows.pop().unwrap()
        };

        let running = page().await;
        let session_id = runtime.session_id;
        let record = lane
            .run(move |db, _| Ok(db.history_exact(session_id)?.unwrap()))
            .await
            .unwrap();
        let Some(catalog::LegacyHistoryProof::W1 { terminal, .. }) = record.legacy else {
            panic!("expected retained original terminal proof");
        };
        assert_eq!(running.session_id, runtime.session_id);
        assert_eq!(running.runtime_id, Some(runtime.runtime_id));
        assert_eq!(running.operation_id, runtime.operation_id);
        assert_eq!(running.origin, model::HistoryOrigin::EnrolledW1);
        assert_eq!(running.observation, HistoryObservation::Running);
        assert_eq!(
            running.original_owner,
            Some(model::HistoryOwnerObservation {
                source_id: running.source_id.unwrap(),
                agent_pid: source.source().agent_pid,
                session_id: runtime.session_id,
                runtime_id: runtime.runtime_id,
                operation_id: runtime.operation_id.unwrap(),
                workspace_id: runtime.workspace_id.unwrap(),
                pane_id: terminal.pane,
                pane_pid: terminal.pid,
                width: runtime.width,
                height: runtime.height,
            })
        );

        source.replace_after(1);
        assert_eq!(
            page().await,
            SessionHistoryRow {
                observation: HistoryObservation::Unavailable,
                original_owner: None,
                ..running.clone()
            }
        );
        assert_eq!(
            fs::read(original.root.join("generation")).unwrap(),
            generation
        );
        assert_eq!(
            fs::read(original.catalog.join("catalog.sqlite3")).unwrap(),
            catalog_before
        );
        source.restore(1);
        assert_eq!(
            page().await,
            running,
            "turnover must not persist a confirmed exit"
        );

        let mut engine = history.engine();
        engine.history_live_source_fixture = Some(source.clone());
        let pause = engine::HistoryPublishPause {
            observed: Arc::default(),
            proceed: Arc::default(),
        };
        let observed = pause.observed.clone();
        let proceed = pause.proceed.clone();
        *engine.history_before_publish.get_mut().unwrap() = Some(pause);
        source.replace_after(0);
        let pending = engine.desktop_session(
            &lane,
            DesktopSessionRequest::History {
                cursor: Some(Uuid::from_u128(1).simple().to_string()),
            },
        );
        tokio::pin!(pending);
        tokio::select! {
            result = &mut pending => panic!("History published before owner turnover: {result:?}"),
            result = tokio::time::timeout(HISTORY_RESPONSE_LIMIT, observed.notified()) => result.unwrap(),
        }
        source.replace_peer();
        proceed.notify_one();
        let DesktopSessionResponse::History { rows, next_cursor } = pending.await else {
            panic!("expected both rows after publication-time turnover");
        };
        assert_eq!(next_cursor, None);
        let mut order = [runtime.session_id, healthy.session_id];
        order.sort_unstable();
        assert_eq!(
            rows.iter().map(|row| row.session_id).collect::<Vec<_>>(),
            order
        );
        for row in rows {
            if row.session_id == healthy.session_id {
                assert_running_history_row(&row, &healthy);
            } else {
                assert_eq!(
                    row,
                    SessionHistoryRow {
                        observation: HistoryObservation::Unavailable,
                        original_owner: None,
                        ..running.clone()
                    }
                );
            }
        }
        source.restore(1);
        assert_eq!(page().await, running);
        stop(job).await;
    }

    #[cfg(target_os = "macos")]
    fn assert_running_history_row(row: &SessionHistoryRow, runtime: &model::Runtime) {
        assert_eq!(row.session_id, runtime.session_id);
        assert_eq!(row.runtime_id, Some(runtime.runtime_id));
        assert_eq!(row.operation_id, runtime.operation_id);
        assert_eq!(row.workspace_id, runtime.workspace_id);
        assert_eq!(row.origin, model::HistoryOrigin::Managed);
        assert_eq!(row.observation, HistoryObservation::Running);
        assert!(row.can_stop);
        assert_eq!(row.stop_operation, None);
        assert_eq!(row.original_owner, None);
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    async fn history_with_stalled_w1_owner(
        (reference, mut proof): (SessionHistoryRow, catalog::LegacyHistoryProof),
    ) {
        let owner = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let owner_directory = owner.path().canonicalize().unwrap();
        let path = owner_directory.join("agent.sock");
        let listener = UnixListener::bind(&path).unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
        let metadata = fs::symlink_metadata(&path).unwrap();
        let catalog::LegacyHistoryProof::W1 { source, .. } = &mut proof else {
            panic!("expected an enrolled W1 proof");
        };
        source.agent_socket = (metadata.dev(), metadata.ino());

        let fixture = Fixture::new();
        let (_master, _slave, tty) = observation_pty();
        fixture.birth_device(&tty);
        let lane = fixture.lane().await;
        let mut engine = fixture.engine();
        engine.history_owner_fixture = Some(owner_directory);
        let job = fixture.serve_engine(engine, lane.clone()).await;
        let workspace = fixture.register().await;
        let CreateState::Confirmed {
            outcome,
            current: PaneLiveness::Live,
            ..
        } = fixture.call(&create(Uuid::new_v4(), workspace, None)).await
        else {
            panic!("healthy W3 launch was not confirmed");
        };
        let healthy = outcome.runtime;

        let references = [Uuid::from_u128(1), Uuid::from_u128(2)].map(|session_id| {
            let mut proof = proof.clone();
            let catalog::LegacyHistoryProof::W1 {
                attempt, terminal, ..
            } = &mut proof
            else {
                unreachable!();
            };
            attempt.session_id = session_id;
            if session_id == Uuid::from_u128(2) {
                attempt.runtime_id = Uuid::new_v4();
                attempt.operation_id = Uuid::new_v4();
                terminal.runtime_id = attempt.runtime_id;
            }
            let row = SessionHistoryRow {
                session_id,
                runtime_id: Some(attempt.runtime_id),
                operation_id: Some(attempt.operation_id),
                ..reference.clone()
            };
            (row, proof)
        });
        let enrolled = lane
            .run(move |db, _| {
                let ids = references.each_ref().map(|(row, _)| row.session_id);
                assert_eq!(db.retain_history(Vec::from(references))?, ids.len());
                Ok(ids.map(|id| db.history_exact(id).unwrap().unwrap().row))
            })
            .await
            .unwrap();
        assert!(enrolled[0].source_id.is_some_and(|id| !id.is_nil()));
        assert_eq!(enrolled[0].source_id, enrolled[1].source_id);

        for withhold_reply in [true, false] {
            let (page_done, page_received) = tokio::sync::oneshot::channel();
            let page = async {
                let rows = session_history(&fixture).await;
                let _ = page_done.send(());
                rows
            };
            let original_owner = async {
                let (mut stream, _) = listener.accept().await.unwrap();
                let frame = read_frame(&mut stream, REQUEST_LIMIT).await.unwrap();
                assert!(matches!(
                    serde_json::from_slice::<Request>(&frame).unwrap(),
                    Request::Health {}
                ));
                let end_sample = async {
                    if withhold_reply {
                        assert_eq!(
                            stream.read(&mut [0]).await.unwrap(),
                            0,
                            "expired Health was still connected"
                        );
                    } else {
                        drop(stream);
                    }
                    page_received.await.unwrap();
                };
                tokio::select! {
                    biased;
                    _ = listener.accept() => panic!("History retried the same original owner within one page"),
                    _ = end_sample => {}
                }
            };
            let (rows, ()) = tokio::time::timeout(HISTORY_RESPONSE_LIMIT, async {
                tokio::join!(page, original_owner)
            })
            .await
            .expect("stalled original owner exceeded the History response budget");
            assert_eq!(rows.len(), 3);
            assert_eq!(rows[..2], enrolled);
            assert!(
                enrolled
                    .iter()
                    .all(|row| row.observation == HistoryObservation::Unavailable
                        && row.original_owner.is_none()
                        && !row.can_stop)
            );
            assert_running_history_row(&rows[2], &healthy);
        }
        assert_eq!(fixture.dispatches(), 1);
        stop(job).await;
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w3_history_lifecycle_late_legacy_stop_stamps_refresh_identity() {
        use tokio::{sync::Notify, time::timeout};

        let fixture = stop_fixture();
        let (session_id, runtime_id, _) = legacy_fixture(&fixture, 9);
        let operation = StopIdentity {
            session_id,
            runtime_id,
            mutation_id: Uuid::new_v4(),
        };
        let lane = fixture.lane().await;
        let armed = Arc::new(Notify::new());
        let proceed = Arc::new(Notify::new());
        let mut engine = fixture.engine();
        engine.stop_after_arm = Some((armed.clone(), proceed.clone()));
        let DesktopSessionResponse::History { rows, .. } = engine
            .desktop_session(&lane, DesktopSessionRequest::History { cursor: None })
            .await
        else {
            panic!("expected the initial legacy History row");
        };
        assert_eq!(rows.len(), 1);
        assert!(rows[0].can_stop);
        assert!(!fixture.root.join("generation").exists());

        let sampled = Arc::new(Notify::new());
        let publish = Arc::new(Notify::new());
        *engine.history_before_publish.get_mut().unwrap() = Some(engine::HistoryPublishPause {
            observed: sampled.clone(),
            proceed: publish.clone(),
        });
        fixture.set("stop-reply-lost-before-effect", "");
        let page = engine.desktop_session(
            &lane,
            DesktopSessionRequest::History {
                cursor: Some(Uuid::from_u128(1).simple().to_string()),
            },
        );
        tokio::pin!(page);
        tokio::select! {
            result = &mut page => panic!("History published before the barrier: {result:?}"),
            result = timeout(HISTORY_RESPONSE_LIMIT, sampled.notified()) => result.unwrap(),
        }
        let submit = engine.desktop_session(&lane, stop_request(operation, true));
        tokio::pin!(submit);
        tokio::select! {
            result = &mut submit => panic!("Stop returned before its journal was armed: {result:?}"),
            result = timeout(IO_TIMEOUT, armed.notified()) => result.unwrap(),
        }
        assert!(fixture.root.join("generation").exists());
        publish.notify_one();
        let DesktopSessionResponse::History {
            rows,
            next_cursor: None,
        } = page.await
        else {
            panic!("expected the legacy History row after stamping");
        };
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].observation, HistoryObservation::Unavailable);
        assert!(!rows[0].can_stop);
        assert_eq!(
            rows[0].stop_operation,
            Some(model::HistoryStop {
                operation,
                status: model::HistoryStopStatus::Unconfirmed,
            })
        );
        proceed.notify_one();
        assert_eq!(
            submit.await,
            DesktopSessionResponse::Stop {
                operation,
                status: StopStatus::Unconfirmed,
            }
        );
    }

    #[cfg(target_os = "macos")]
    #[tokio::test]
    async fn w3_history_lifecycle_late_stop_arming_preserves_pagination() {
        use crate::model::HISTORY_PAGE_LIMIT;
        use tokio::{sync::Notify, time::timeout};

        let fixture = stop_fixture();
        let armed = Arc::new(Notify::new());
        let proceed = Arc::new(Notify::new());
        let mut engine = fixture.engine();
        engine.stop_pre_effect_budget_fixture = Some(IO_TIMEOUT * 2 + HISTORY_RESPONSE_LIMIT * 5);
        engine.stop_after_arm = Some((armed.clone(), proceed.clone()));
        let sampled = Arc::new(Notify::new());
        let publish = Arc::new(Notify::new());
        *engine.history_before_publish.get_mut().unwrap() = Some(engine::HistoryPublishPause {
            observed: sampled.clone(),
            proceed: publish.clone(),
        });
        let lane = fixture.lane().await;
        let workspace = register_stop_fixture(&fixture, &lane).await;
        let mut runtimes = Vec::new();
        for _ in 0..2 {
            runtimes.push(create_stop_fixture_runtime(&engine, &lane, workspace).await);
        }
        runtimes.sort_by_key(|runtime| runtime.session_id);
        let [busy, healthy] = runtimes.as_slice() else {
            unreachable!()
        };
        let before = Uuid::from_u128(1);
        let after: Vec<_> = (0..HISTORY_PAGE_LIMIT - 1)
            .rev()
            .map(|index| Uuid::from_u128(u128::MAX - index as u128))
            .collect();
        let filler_ids: Vec<_> = std::iter::once(before)
            .chain(after.iter().copied())
            .collect();
        let busy_id = busy.session_id;
        let (target, proof) = lane
            .run(move |db, _| {
                let record = db.history_exact(busy_id)?.unwrap();
                let operation = record.operation.unwrap();
                Ok((record.row, operation))
            })
            .await
            .unwrap();
        let terminal = fixture
            .engine()
            .history_live_target(&proof, busy)
            .await
            .unwrap();
        let generation = proof.generation;
        let stop_target = terminal.clone();
        lane.run(move |db, _| {
            let fillers: Vec<_> = filler_ids
                .into_iter()
                .map(|session_id| {
                    let runtime_id = Uuid::new_v4();
                    let row = SessionHistoryRow {
                        session_id,
                        runtime_id: Some(runtime_id),
                        origin: model::HistoryOrigin::LegacyManaged,
                        ..target.clone()
                    };
                    let proof = catalog::LegacyHistoryProof::Local {
                        generation,
                        terminal: model::TerminalTarget {
                            runtime_id,
                            ..terminal.clone()
                        },
                    };
                    (row, proof)
                })
                .collect();
            assert_eq!(db.retain_history(fillers.clone())?, fillers.len());
            for (row, proof) in fillers {
                assert!(db.confirm_legacy_exit(row.session_id, &proof, 1)?);
            }
            Ok(())
        })
        .await
        .unwrap();
        let order: Vec<_> = [before, busy.session_id, healthy.session_id]
            .into_iter()
            .chain(after)
            .collect();

        let operation = StopIdentity {
            session_id: busy.session_id,
            runtime_id: busy.runtime_id,
            mutation_id: Uuid::new_v4(),
        };
        let history_request = || DesktopSessionRequest::History {
            cursor: Some(before.simple().to_string()),
        };
        let settled_page = engine.desktop_session(&lane, history_request());
        tokio::pin!(settled_page);
        tokio::select! {
            result = &mut settled_page => panic!("History published before the settlement barrier: {result:?}"),
            result = timeout(HISTORY_RESPONSE_LIMIT, sampled.notified()) => result.unwrap(),
        }
        let intervening = StopIdentity {
            mutation_id: Uuid::new_v4(),
            ..operation
        };
        let witness = catalog::StopWitness {
            agent_epoch: Uuid::new_v4(),
            generation,
            terminal: stop_target.clone(),
            attempt: proof.launched_identity(),
        };
        lane.run(move |db, _| {
            use catalog::StopDisposition::{Armed, NotStopped, Settled};
            assert!(db.record_stop(intervening, Some(witness.clone()), Armed)?);
            assert!(db.advance_stop(intervening, &witness, Armed, Settled)?);
            assert!(db.advance_stop(intervening, &witness, Settled, NotStopped)?);
            Ok(())
        })
        .await
        .unwrap();
        publish.notify_one();
        let DesktopSessionResponse::History { rows, next_cursor } = settled_page.await else {
            panic!("expected a continuation page after intervening Stop settlement");
        };
        assert_eq!(
            rows.iter().map(|row| row.session_id).collect::<Vec<_>>(),
            order[1..HISTORY_PAGE_LIMIT + 1]
        );
        assert_eq!(
            next_cursor,
            Some(order[HISTORY_PAGE_LIMIT].simple().to_string())
        );
        assert_eq!(rows[0].observation, HistoryObservation::Unavailable);
        assert!(!rows[0].can_stop);
        assert!(rows[0].stop_operation.is_none());
        assert_running_history_row(&rows[1], healthy);
        let DesktopSessionResponse::History { rows, .. } =
            engine.desktop_session(&lane, history_request()).await
        else {
            panic!("expected a fresh History page after Stop settlement");
        };
        assert_running_history_row(&rows[0], busy);

        *engine.history_before_publish.lock().unwrap() = Some(engine::HistoryPublishPause {
            observed: sampled.clone(),
            proceed: publish.clone(),
        });
        let dispatch_log = fixture.root.join("stop-dispatched");
        let stopped = fixture.root.join("stopped");
        fixture.set("stop-reply-lost-before-effect", "");
        let late_page = engine.desktop_session(&lane, history_request());
        tokio::pin!(late_page);
        tokio::select! {
            result = &mut late_page => panic!("History published before the barrier: {result:?}"),
            result = timeout(HISTORY_RESPONSE_LIMIT, sampled.notified()) => result.unwrap(),
        }
        let submission = engine.desktop_session(&lane, stop_request(operation, true));
        tokio::pin!(submission);
        tokio::select! {
            result = &mut submission => panic!("Stop returned before the armed journal barrier: {result:?}"),
            result = timeout(IO_TIMEOUT, armed.notified()) => result.unwrap(),
        }

        let journal = || async {
            lane.run(move |db, _| Ok(db.stop_record(operation.mutation_id)?.unwrap()))
                .await
                .unwrap()
        };
        let original = journal().await;
        assert_eq!(original.operation, operation);
        assert_eq!(original.disposition, catalog::StopDisposition::Armed);
        assert_eq!(original.witness.as_ref().unwrap().terminal, stop_target);

        let names = fs::read(fixture.root.join("names")).unwrap();
        fixture.set("names", format!("{}\n", healthy.tmux_name));
        publish.notify_one();
        let DesktopSessionResponse::History { rows, next_cursor } = late_page.await else {
            panic!("expected the continuation page during late Stop arming");
        };
        assert_eq!(
            rows.iter().map(|row| row.session_id).collect::<Vec<_>>(),
            order[1..HISTORY_PAGE_LIMIT + 1]
        );
        assert_eq!(
            next_cursor,
            Some(order[HISTORY_PAGE_LIMIT].simple().to_string())
        );
        assert_eq!(rows[0].observation, HistoryObservation::Unavailable);
        assert!(!rows[0].can_stop);
        assert_eq!(
            rows[0].stop_operation,
            Some(model::HistoryStop {
                operation,
                status: model::HistoryStopStatus::Unconfirmed,
            })
        );
        assert_running_history_row(&rows[1], healthy);

        let read_page = async |offset: usize| {
            let cursor = offset
                .checked_sub(1)
                .map(|previous| order[previous].simple().to_string());
            let end = (offset + HISTORY_PAGE_LIMIT).min(order.len());
            let response = timeout(
                HISTORY_RESPONSE_LIMIT,
                engine.desktop_session(&lane, DesktopSessionRequest::History { cursor }),
            )
            .await
            .unwrap_or_else(|_| panic!("History page at offset {offset} exceeded its budget"));
            let DesktopSessionResponse::History { rows, next_cursor } = response else {
                panic!(
                    "expected a History page at offset {offset} while Stop is armed: {response:?}"
                );
            };
            assert_eq!(
                rows.iter().map(|row| row.session_id).collect::<Vec<_>>(),
                order[offset..end]
            );
            assert_eq!(
                next_cursor,
                (end < order.len()).then(|| order[end - 1].simple().to_string())
            );
            assert!(
                rows.iter()
                    .filter(|row| row.session_id != busy.session_id
                        && row.session_id != healthy.session_id)
                    .all(|row| row.observation == HistoryObservation::ConfirmedExited)
            );
            if offset <= 1 {
                let blocked = &rows[1 - offset];
                assert_eq!(blocked.runtime_id, Some(busy.runtime_id));
                assert_eq!(blocked.operation_id, busy.operation_id);
                assert_eq!(blocked.observation, HistoryObservation::Unavailable);
                assert_eq!(
                    blocked.stop_operation,
                    Some(model::HistoryStop {
                        operation,
                        status: model::HistoryStopStatus::Unconfirmed,
                    })
                );
                assert!(!blocked.can_stop);
                assert_running_history_row(&rows[2 - offset], healthy);
            }
            (rows, next_cursor)
        };
        let first = read_page(0).await;
        assert_eq!(read_page(0).await, first);
        let continuation = read_page(1).await;
        assert_eq!(read_page(1).await, continuation);
        read_page(HISTORY_PAGE_LIMIT).await;
        assert!(!dispatch_log.exists());
        assert!(!stopped.exists());
        let during = journal().await;
        assert_eq!(during.operation, original.operation);
        assert_eq!(during.disposition, original.disposition);
        assert_eq!(during.witness, original.witness);

        fixture.set("names", names);
        proceed.notify_one();
        assert_eq!(
            submission.await,
            DesktopSessionResponse::Stop {
                operation,
                status: StopStatus::Unconfirmed
            }
        );
        assert_eq!(
            engine
                .desktop_session(&lane, stop_request(operation, false))
                .await,
            DesktopSessionResponse::Stop {
                operation,
                status: StopStatus::Unconfirmed
            },
        );
        let DesktopSessionResponse::History { rows, .. } = engine
            .desktop_session(&lane, DesktopSessionRequest::History { cursor: None })
            .await
        else {
            panic!("expected History after the Stop lane was released");
        };
        let row = &rows[1];
        assert_eq!(row.session_id, busy.session_id);
        assert_eq!(row.runtime_id, Some(busy.runtime_id));
        assert_eq!(row.observation, HistoryObservation::Running);
        assert_eq!(row.stop_operation, first.0[1].stop_operation);
        assert!(!row.can_stop);
        assert_running_history_row(&rows[2], healthy);
        assert_eq!(
            fs::read_to_string(dispatch_log).unwrap(),
            format!("{}\n", busy.tmux_name)
        );
        assert!(!stopped.exists());
    }
}

use anyhow::{Context, Result, ensure};
use catalog::CatalogLane;
use engine::Engine;
use model::{ProductEnvelope, ProductIssue, ProductRequest, ProductResponse, Request, Response};
#[cfg(debug_assertions)]
use model::{ResizeEpoch, TerminalTarget};
use nix::unistd::geteuid;
use product_launch::ServiceProfiles;
use serde::{Serialize, de::DeserializeOwned};
use std::{
    cell::Cell,
    fs::{self, File, OpenOptions},
    os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt, PermissionsExt},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{Mutex, OwnedRwLockReadGuard, RwLock, Semaphore},
    task::JoinSet,
};

pub use catalog::{initialize_catalog, product_catalog_directory};
#[cfg(target_os = "macos")]
pub use wifi_listener::{
    WifiAddress, WifiListenerIssue, WifiOwnerGeneration, WifiOwnerReply, WifiOwnerRequest,
};

#[doc(hidden)]
pub fn encode_local_observation(value: &impl Serialize) -> Result<String> {
    Ok(serde_json::to_string(value)?)
}

#[doc(hidden)]
pub fn decode_local_fixture<T: DeserializeOwned>(bytes: &[u8]) -> Result<T> {
    Ok(serde_json::from_slice(bytes)?)
}

const REQUEST_LIMIT: usize = 65_536;
const RESPONSE_LIMIT: usize = 1_048_576;
const IO_TIMEOUT: Duration = Duration::from_secs(5);
const LOCAL_REQUEST_SLOTS: usize = 16;
#[cfg(target_os = "macos")]
const WIFI_DISABLE_SOCKET: &str = "wifi.sock";
#[cfg(target_os = "macos")]
const WIFI_DISABLE_REQUEST_SLOTS: usize = 4;
#[cfg(target_os = "macos")]
const WIFI_DISABLE_SETTLEMENT_TIMEOUT: Duration = Duration::from_secs(1);

pub fn validate_directory(path: &Path) -> Result<()> {
    let metadata = fs::symlink_metadata(path).context("create a private state directory first")?;
    ensure!(
        path.is_absolute() && path.as_os_str().len() <= 80,
        "state directory must be absolute and at most 80 bytes for Unix sockets"
    );
    ensure!(
        metadata.is_dir() && !metadata.file_type().is_symlink(),
        "state directory must not be a symlink"
    );
    ensure!(
        metadata.uid() == geteuid().as_raw() && metadata.mode() & 0o077 == 0,
        "state directory must be owned by this user with mode 0700"
    );
    Ok(())
}

struct AgentLock {
    _file: File,
    socket: PathBuf,
    #[cfg(all(test, target_os = "macos"))]
    wifi_disable_accept_failure: std::sync::Mutex<Option<tokio::sync::oneshot::Receiver<()>>>,
}
impl AgentLock {
    fn acquire(directory: &Path) -> Result<Self> {
        validate_directory(directory)?;
        let path = directory.join("agent.lock");
        if let Ok(meta) = fs::symlink_metadata(&path) {
            ensure!(
                meta.is_file()
                    && !meta.file_type().is_symlink()
                    && meta.uid() == geteuid().as_raw(),
                "invalid agent lock file"
            );
        }
        let file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(path)?;
        file.try_lock()
            .context("another agent already owns this state directory")?;
        let socket = directory.join("agent.sock");
        remove_stale_agent_socket(&socket)?;
        Ok(Self {
            _file: file,
            socket,
            #[cfg(all(test, target_os = "macos"))]
            wifi_disable_accept_failure: std::sync::Mutex::default(),
        })
    }
}
impl Drop for AgentLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}

fn remove_stale_agent_socket(path: &Path) -> Result<()> {
    if let Ok(meta) = fs::symlink_metadata(path) {
        ensure!(
            meta.file_type().is_socket() && meta.uid() == geteuid().as_raw(),
            "refusing to replace a non-socket agent path"
        );
        fs::remove_file(path)?;
    }
    Ok(())
}

async fn read_frame<R: AsyncRead + Unpin>(stream: &mut R, limit: usize) -> Result<Vec<u8>> {
    read_frame_within(stream, limit, IO_TIMEOUT).await
}

async fn read_frame_within<R: AsyncRead + Unpin>(
    stream: &mut R,
    limit: usize,
    timeout: Duration,
) -> Result<Vec<u8>> {
    let mut frame = Vec::new();
    let mut reader = BufReader::new(stream.take((limit + 1) as u64));
    tokio::time::timeout(timeout, reader.read_until(b'\n', &mut frame))
        .await
        .context("IPC read timeout")??;
    ensure!(
        frame.len() <= limit && frame.last() == Some(&b'\n'),
        "IPC frame is incomplete or exceeds limit"
    );
    Ok(frame)
}

async fn write_local_reply(stream: &mut UnixStream, result: Result<Vec<u8>>) {
    if result.as_ref().is_ok_and(Vec::is_empty) {
        return;
    }
    let response = result.or_else(|error| {
        serde_json::to_vec(&Response::Error {
            message: error.to_string(),
        })
    });
    if let Ok(mut bytes) = response
        && bytes.len() < RESPONSE_LIMIT
    {
        bytes.push(b'\n');
        let _ = tokio::time::timeout(IO_TIMEOUT, stream.write_all(&bytes)).await;
    }
}

pub async fn request(directory: &Path, request: &Request) -> Result<Response> {
    exchange(directory, request).await
}

pub async fn product_request(
    directory: &Path,
    product: &ProductRequest,
) -> Result<ProductResponse> {
    let reply: ProductEnvelope<ProductResponse> =
        exchange(directory, &ProductEnvelope { product }).await?;
    Ok(reply.product)
}

#[cfg(target_os = "macos")]
pub async fn wifi_owner_request(
    directory: &Path,
    wifi_owner: WifiOwnerRequest,
    owner_generation: Option<WifiOwnerGeneration>,
) -> Result<WifiOwnerReply> {
    use wifi_listener::{OwnerEnvelope, OwnerRequestEnvelope};
    let stream = if matches!(wifi_owner, WifiOwnerRequest::Disable {}) {
        connect_agent_socket(directory, WIFI_DISABLE_SOCKET).await?
    } else {
        connect_agent(directory).await?
    };
    let reply: OwnerEnvelope<WifiOwnerReply> = exchange_on(
        stream,
        &OwnerRequestEnvelope {
            wifi_owner,
            owner_generation,
        },
    )
    .await?;
    Ok(reply.wifi_owner)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CreateDeliveryError {
    BeforeSend,
    Uncertain,
}

pub async fn submit_product_create(
    directory: &Path,
    product: &ProductRequest,
) -> std::result::Result<ProductResponse, CreateDeliveryError> {
    let stream = connect_agent(directory)
        .await
        .map_err(|_| CreateDeliveryError::BeforeSend)?;
    let reply: ProductEnvelope<ProductResponse> = exchange_on(stream, &ProductEnvelope { product })
        .await
        .map_err(|_| CreateDeliveryError::Uncertain)?;
    Ok(reply.product)
}

async fn connect_agent(directory: &Path) -> Result<UnixStream> {
    connect_agent_socket(directory, "agent.sock").await
}

async fn connect_agent_socket(directory: &Path, socket: &str) -> Result<UnixStream> {
    validate_directory(directory)?;
    let stream = tokio::time::timeout(IO_TIMEOUT, UnixStream::connect(directory.join(socket)))
        .await?
        .context("local agent is unavailable")?;
    ensure!(
        stream.peer_cred()?.uid() == geteuid().as_raw(),
        "unexpected agent UID"
    );
    Ok(stream)
}

async fn exchange<T: Serialize, R: DeserializeOwned>(directory: &Path, request: &T) -> Result<R> {
    exchange_on(connect_agent(directory).await?, request).await
}

async fn exchange_on<T: Serialize, R: DeserializeOwned>(
    mut stream: UnixStream,
    request: &T,
) -> Result<R> {
    exchange_on_ref(&mut stream, request).await
}

async fn exchange_on_ref<T: Serialize, R: DeserializeOwned>(
    stream: &mut UnixStream,
    request: &T,
) -> Result<R> {
    let mut bytes = serde_json::to_vec(request)?;
    bytes.push(b'\n');
    ensure!(bytes.len() <= REQUEST_LIMIT, "request too large");
    tokio::time::timeout(IO_TIMEOUT, stream.write_all(&bytes)).await??;
    let result = read_frame(stream, RESPONSE_LIMIT).await?;
    serde_json::from_slice(&result).context("invalid agent response")
}

pub async fn serve(directory: PathBuf, tmux: PathBuf) -> Result<()> {
    let guard = Arc::new(AgentLock::acquire(&directory)?);
    serve_local(Engine::new(tmux, directory.join("tmux.sock")), guard, None).await
}

#[cfg(debug_assertions)]
pub async fn serve_resize_fixture(
    directory: PathBuf,
    tmux: PathBuf,
    tmux_socket: PathBuf,
    target: TerminalTarget,
) -> Result<()> {
    let socket_directory = tmux_socket
        .parent()
        .context("Missing fixture tmux directory")?;
    ensure!(
        directory.canonicalize()? != socket_directory.canonicalize()?,
        "Resize fixture requires an isolated agent directory"
    );
    let guard = Arc::new(AgentLock::acquire(&directory)?);
    let engine = Engine::new(tmux, tmux_socket)
        .for_resize_fixture(target)
        .await?;
    serve_local(engine, guard, None).await
}

#[cfg(debug_assertions)]
#[derive(serde::Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct ResizeProbeRequest<T> {
    resize_probe: T,
    epoch: ResizeEpoch,
    attempt: uuid::Uuid,
}

#[cfg(debug_assertions)]
pub async fn request_resize_probe(
    directory: &Path,
    resize: &Request,
    epoch: ResizeEpoch,
    attempt: uuid::Uuid,
) -> Result<Response> {
    exchange(
        directory,
        &ResizeProbeRequest {
            resize_probe: resize,
            epoch,
            attempt,
        },
    )
    .await
}

#[cfg(debug_assertions)]
async fn dispatch_resize_fixture(
    bytes: &[u8],
    diagnostic: bool,
    engine: &Engine,
    target: &TerminalTarget,
) -> Result<Response> {
    if diagnostic {
        let ResizeProbeRequest {
            resize_probe:
                Request::ResizeTerminal {
                    terminal,
                    token,
                    sequence,
                    size,
                },
            epoch,
            attempt,
        } = serde_json::from_slice::<ResizeProbeRequest<Request>>(bytes)?
        else {
            anyhow::bail!("Expected a resize probe request");
        };
        ensure!(
            terminal.target == *target && !attempt.is_nil(),
            "Invalid resize probe scope"
        );
        return match engine
            .resize_terminal(terminal, token, sequence, size, None, Some(epoch))
            .await
        {
            Err(error) if error.is::<ownership::ResizeDeadlineReached>() => Ok(Response::Error {
                message: format!("resize admission expired: {attempt}"),
            }),
            result => result,
        };
    }

    let request = serde_json::from_slice::<Request>(bytes)?;
    let allowed = match &request {
        Request::Health {} => true,
        Request::OpenTerminal { runtime_id, .. }
        | Request::Release { runtime_id, .. }
        | Request::Input {
            runtime_id,
            paste: false,
            ..
        } => *runtime_id == target.runtime_id,
        Request::TerminalStatus { terminal }
        | Request::AcquireTerminal { terminal }
        | Request::ResizeTerminal { terminal, .. } => terminal.target == *target,
        _ => false,
    };
    ensure!(allowed, "Request outside the resize fixture scope");
    engine.handle(request, None).await
}

pub async fn serve_with_catalog(directory: PathBuf, tmux: PathBuf, catalog: PathBuf) -> Result<()> {
    let service_path = std::env::var_os("PATH");
    #[cfg(target_os = "macos")]
    if let Some(registration) = std::env::var_os(installed::REGISTRATION_ENV) {
        let check_in =
            installed::CheckIn::activate(&directory, &catalog, &tmux, &registration).await?;
        let guard = Arc::new(AgentLock::acquire(&directory)?);
        let lane = start_catalog_worker(
            &guard,
            move || product_catalog_directory(&catalog),
            ServiceProfiles::new(service_path.as_deref()),
        );
        let engine = Arc::new(Engine::new(tmux, directory.join("tmux.sock")));
        let wifi = wifi_listener::OwnerListener::start(lane.clone(), engine.clone());
        return serve_local_with_check_in(
            engine,
            guard,
            Some(lane),
            Some(Arc::new(check_in)),
            Some(wifi),
        )
        .await;
    }
    serve_with_catalog_directory(
        directory,
        tmux,
        move || product_catalog_directory(&catalog),
        ServiceProfiles::new(service_path.as_deref()),
    )
    .await
}

async fn serve_with_catalog_directory(
    directory: PathBuf,
    tmux: PathBuf,
    open_directory: impl FnOnce() -> Result<PathBuf> + Send + 'static,
    profiles: ServiceProfiles,
) -> Result<()> {
    let guard = Arc::new(AgentLock::acquire(&directory)?);
    let lane = start_catalog_worker(&guard, open_directory, profiles);
    serve_local(
        Engine::new(tmux, directory.join("tmux.sock")),
        guard,
        Some(lane),
    )
    .await
}

#[cfg(debug_assertions)]
#[doc(hidden)]
pub async fn serve_catalog_fixture(
    directory: PathBuf,
    tmux: PathBuf,
    catalog: PathBuf,
    service_path: &std::ffi::OsStr,
) -> Result<()> {
    serve_catalog_fixture_with(
        directory,
        tmux,
        catalog,
        service_path,
        catalog::provision,
        None,
    )
    .await
}

#[cfg(debug_assertions)]
#[doc(hidden)]
pub fn history_fixture_restore_v3(directory: &Path) -> Result<()> {
    catalog::fixture_restore_v3(directory)
        .map_err(|issue| anyhow::anyhow!("history fixture catalog: {issue:?}"))
}

#[cfg(debug_assertions)]
#[doc(hidden)]
pub async fn serve_history_upgrade_fixture(directory: PathBuf, tmux: PathBuf) -> Result<()> {
    let service_path = directory.clone();
    serve_catalog_fixture_with(
        directory.clone(),
        tmux,
        directory.join("catalog"),
        service_path.as_os_str(),
        |_| Ok(()),
        None,
    )
    .await
}

#[cfg(debug_assertions)]
async fn serve_catalog_fixture_with(
    directory: PathBuf,
    tmux: PathBuf,
    catalog: PathBuf,
    service_path: &std::ffi::OsStr,
    provision: impl FnOnce(&Path) -> Result<(), ProductIssue>,
    busy: Option<catalog::FixtureBusyObserver>,
) -> Result<()> {
    let guard = Arc::new(AgentLock::acquire(&directory)?);
    provision(&catalog).map_err(|issue| anyhow::anyhow!("fixture catalog: {issue:?}"))?;
    let lane = CatalogLane::start_fixture(
        catalog_directory_with_guard(Arc::clone(&guard), move || Ok(catalog)),
        ServiceProfiles::new(Some(service_path)),
        busy,
    )
    .await?;
    serve_local(
        Engine::new(tmux, directory.join("tmux.sock")),
        guard,
        Some(lane),
    )
    .await
}

fn start_catalog_worker(
    guard: &Arc<AgentLock>,
    open_directory: impl FnOnce() -> Result<PathBuf> + Send + 'static,
    profiles: ServiceProfiles,
) -> CatalogLane {
    CatalogLane::start(
        catalog_directory_with_guard(Arc::clone(guard), open_directory),
        profiles,
    )
}

fn catalog_directory_with_guard(
    guard: Arc<AgentLock>,
    open_directory: impl FnOnce() -> Result<PathBuf> + Send + 'static,
) -> impl FnOnce() -> Result<PathBuf> + Send + 'static {
    move || {
        thread_local! {
            static AGENT_LOCK: Cell<Option<Arc<AgentLock>>> = const { Cell::new(None) };
        }
        AGENT_LOCK.set(Some(guard));
        open_directory()
    }
}

#[cfg(target_os = "macos")]
pub mod w1_history {
    use super::*;
    use crate::{
        catalog::{self, LegacyHistoryProof, Operation, ServerGeneration, W1Source},
        installed::{
            account, agent_connection, nofollow_options, process_identity,
            process_working_directory,
        },
        model::{
            HISTORY_PAGE_LIMIT, HistoryObservation, HistoryOrigin, HistoryOwnerObservation,
            SessionHistoryRow, TerminalStatus, TerminalTarget,
        },
    };
    use serde::Deserialize;
    use std::{io::Read, process::Stdio};
    use tokio::{process::Command, time::timeout};
    use uuid::Uuid;

    const ROUTE_TIMEOUT: Duration = Duration::from_millis(3500);
    const ENROLLMENT_PEER_TIMEOUT: Duration = Duration::from_millis(250);
    const SOURCE_LIMIT: usize = 64 * 1024;
    const W1_LABEL: &str = "dev.remotesessions.w1.";
    static SOURCE_SNAPSHOTS: Semaphore = Semaphore::const_new(4);

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Message<T> {
        w1_history: T,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
    pub(crate) enum Action {
        Enroll { manifest: PathBuf },
        Resolve { session_id: Uuid, runtime_id: Uuid },
    }

    #[derive(Serialize, Deserialize)]
    #[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
    pub(crate) enum Reply {
        Enrolled { count: usize },
        Resolved { route: Box<Route> },
        Refused {},
    }

    #[derive(Deserialize)]
    struct Manifest {
        id: String,
        fixture: bool,
        state_dir: PathBuf,
        catalog_dir: PathBuf,
        tmux: PathBuf,
        targets: [String; 2],
        startup_argv: Jobs,
        state_identity: (u64, u64),
        catalog_identity: (u64, u64),
        catalog_provision_argv: Vec<PathBuf>,
    }

    #[derive(Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Jobs {
        tmux: Vec<String>,
        agent: Vec<String>,
    }

    #[derive(Clone)]
    struct Scope {
        uid: u32,
        state: PathBuf,
        catalog: PathBuf,
        id: String,
        #[cfg(test)]
        fixture_agent_executable: Option<PathBuf>,
    }

    impl Scope {
        fn for_id(id: &str) -> Result<Self> {
            ensure!(
                id.len() == 12
                    && id
                        .bytes()
                        .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b)),
                "Invalid W1 source identity"
            );
            let (uid, home) = account()?;
            Ok(Self {
                uid,
                state: fs::canonicalize("/tmp")?.join(format!("rs-w1-{id}")),
                catalog: catalog::product_catalog_directory(
                    &home
                        .join("Library/Application Support")
                        .join(format!("{W1_LABEL}{id}")),
                )?,
                id: id.into(),
                #[cfg(test)]
                fixture_agent_executable: None,
            })
        }

        fn target(&self, job: &str) -> String {
            format!("gui/{}/{W1_LABEL}{}.{job}", self.uid, self.id)
        }

        fn arguments(&self, tmux: &Path) -> Result<Jobs> {
            let path = |path: &Path| -> Result<String> {
                let text = path.to_str().context("Unsupported W1 path")?;
                ensure!(!text.chars().any(char::is_control), "Invalid W1 path");
                Ok(text.into())
            };
            let socket = self.state.join("tmux.sock");
            let config = self.state.join("tmux.conf");
            let helper = self.state.join("host-agent");
            Ok(Jobs {
                tmux: vec![
                    path(tmux)?,
                    "-D".into(),
                    "-S".into(),
                    path(&socket)?,
                    "-f".into(),
                    path(&config)?,
                ],
                agent: vec![
                    path(&helper)?,
                    "--state-dir".into(),
                    path(&self.state)?,
                    "--tmux".into(),
                    path(tmux)?,
                    "--catalog-dir".into(),
                    path(&self.catalog)?,
                    "serve".into(),
                ],
            })
        }
    }

    fn inode(metadata: &fs::Metadata) -> (u64, u64) {
        let identity = installed::file_identity(metadata);
        (identity.device, identity.inode)
    }

    fn private_metadata(path: &Path, uid: u32, modes: &[u32]) -> Result<fs::Metadata> {
        let metadata = fs::symlink_metadata(path)?;
        ensure!(
            !metadata.file_type().is_symlink()
                && metadata.uid() == uid
                && modes.contains(&(metadata.mode() & 0o7777)),
            "W1 path ownership or mode changed"
        );
        Ok(metadata)
    }

    fn executable(path: &Path, uid: u32) -> Result<(u64, u64)> {
        let metadata = fs::symlink_metadata(path)?;
        ensure!(
            path.is_absolute()
                && fs::canonicalize(path)? == path
                && metadata.is_file()
                && [0, uid].contains(&metadata.uid())
                && metadata.mode() & 0o022 == 0
                && metadata.mode() & 0o100 != 0,
            "Invalid W1 executable"
        );
        Ok(inode(&metadata))
    }

    fn tmux_executable(path: &Path, uid: u32) -> Result<(PathBuf, (u64, u64))> {
        ensure!(path.is_absolute(), "Invalid W1 tmux launch path");
        let binary = fs::canonicalize(path)?;
        let identity = executable(&binary, uid)?;
        Ok((binary, identity))
    }

    #[cfg(test)]
    pub(crate) fn check_tmux_executable_fixture(directory: &Path) {
        let uid = geteuid().as_raw();
        let installed = directory.join("tmux");
        let next = directory.join("replacement-tmux");
        fs::copy(&installed, &next).unwrap();
        let launcher = directory.join("tmux-link");
        std::os::unix::fs::symlink(&installed, &launcher).unwrap();
        let original = tmux_executable(&launcher, uid).unwrap();
        assert_eq!(original.0, installed);
        fs::remove_file(&launcher).unwrap();
        std::os::unix::fs::symlink(&next, &launcher).unwrap();
        let replacement = tmux_executable(&launcher, uid).unwrap();
        assert_eq!(replacement.0, next);
        assert_ne!(replacement.1, original.1);
    }

    fn socket(path: &Path, uid: u32, modes: &[u32]) -> Result<(u64, u64)> {
        let metadata = private_metadata(path, uid, modes)?;
        ensure!(
            metadata.file_type().is_socket(),
            "Unexpected W1 socket type"
        );
        Ok(inode(&metadata))
    }

    fn read_manifest(path: &Path, uid: u32) -> Result<Manifest> {
        let expected = private_metadata(path, uid, &[0o600])?;
        ensure!(
            path.is_absolute()
                && fs::canonicalize(path)? == path
                && expected.is_file()
                && expected.nlink() == 1,
            "Invalid W1 source record"
        );
        let file = nofollow_options().read(true).open(path)?;
        ensure!(
            inode(&file.metadata()?) == inode(&expected),
            "W1 source record changed"
        );
        let mut bytes = Vec::new();
        file.take((SOURCE_LIMIT + 1) as u64)
            .read_to_end(&mut bytes)?;
        ensure!(bytes.len() <= SOURCE_LIMIT, "W1 source record is too large");
        Ok(serde_json::from_slice(&bytes)?)
    }

    fn peer_pid(stream: &UnixStream, uid: u32) -> Result<u32> {
        let peer = stream.peer_cred()?;
        ensure!(peer.uid() == uid, "W1 socket peer UID changed");
        peer.pid()
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid != 0)
            .context("W1 socket peer PID unavailable")
    }

    async fn source_health(peer: UnixStream, expected_pid: u32) -> Result<()> {
        let health: Response = exchange_on(peer, &Request::Health {}).await?;
        ensure!(
            matches!(health, Response::Health { agent_pid, remote_execution_enabled: false }
                if agent_pid == expected_pid),
            "W1 Health identity changed"
        );
        Ok(())
    }

    async fn job_proof(scope: &Scope, job: &str, pid: u32, argv: &[String]) -> Result<()> {
        let target = scope.target(job);
        let definition = scope.state.join(format!("{job}.plist"));
        let metadata = private_metadata(&definition, scope.uid, &[0o600])?;
        ensure!(
            metadata.is_file() && metadata.nlink() == 1,
            "Unexpected W1 job definition"
        );
        let mut child = Command::new("/bin/launchctl")
            .args(["print", &target])
            .stdin(Stdio::null())
            .stderr(Stdio::null())
            .stdout(Stdio::piped())
            .kill_on_drop(true)
            .spawn()?;
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .context("Missing launchd output")?
            .take((SOURCE_LIMIT + 1) as u64)
            .read_to_end(&mut output)
            .await?;
        ensure!(
            output.len() <= SOURCE_LIMIT && child.wait().await?.success(),
            "W1 launchd job unavailable"
        );
        let text = std::str::from_utf8(&output)?;
        let mut lines = text.trim_end().lines();
        ensure!(
            lines.next() == Some(format!("{target} = {{").as_str())
                && lines.next_back() == Some("}"),
            "Unexpected W1 launchd scope"
        );
        let lines: Vec<_> = lines.collect();
        let first = lines.first().context("W1 launchd details missing")?;
        let indent = &first[..first.len() - first.trim_start_matches([' ', '\t']).len()];
        ensure!(!indent.is_empty(), "Invalid W1 launchd output");
        let fields: Vec<_> = lines
            .iter()
            .filter_map(|line| line.strip_prefix(indent))
            .filter(|field| !field.starts_with([' ', '\t']))
            .collect();
        let require_field = |key: &str, expected: &str| -> Result<()> {
            let mut matching = fields.iter().filter_map(|field| field.strip_prefix(key));
            ensure!(
                matching.next() == Some(expected) && matching.next().is_none(),
                "W1 launchd identity changed"
            );
            Ok(())
        };
        require_field(
            "path = ",
            definition.to_str().context("Invalid definition path")?,
        )?;
        require_field("program = ", &argv[0])?;
        require_field(
            "working directory = ",
            scope.state.to_str().context("Invalid W1 state path")?,
        )?;
        require_field("pid = ", &pid.to_string())?;
        let header = format!("{indent}arguments = {{");
        let close = format!("{indent}}}");
        let mut argument_lists = lines
            .iter()
            .enumerate()
            .filter(|(_, line)| **line == header);
        let start = argument_lists
            .next()
            .context("W1 launchd arguments unavailable")?
            .0
            + 1;
        ensure!(
            argument_lists.next().is_none(),
            "Repeated W1 launchd arguments"
        );
        let prefix = indent.repeat(2);
        let mut args = lines[start..].iter();
        for expected in argv {
            ensure!(
                args.next().and_then(|line| line.strip_prefix(&prefix)) == Some(expected.as_str()),
                "W1 launchd arguments changed"
            );
        }
        ensure!(
            args.next().copied() == Some(close.as_str()),
            "W1 launchd arguments changed"
        );
        Ok(())
    }

    async fn sample(scope: &Scope, tmux: &Path) -> Result<(W1Source, PathBuf)> {
        validate_directory(&scope.state)?;
        ensure!(
            fs::canonicalize(&scope.state)? == scope.state,
            "Unexpected W1 state path"
        );
        let state = inode(&private_metadata(&scope.state, scope.uid, &[0o700])?);
        let (identities, provision) = catalog::installed_catalog_identity(&scope.catalog)?;
        let catalog = identities.map(|id| (id.device, id.inode));
        let helper_path = scope.state.join("host-agent");
        let helper_metadata = fs::symlink_metadata(&helper_path)?;
        ensure!(
            helper_metadata.uid() == scope.uid && helper_metadata.nlink() == 1,
            "Invalid staged W1 helper"
        );
        let helper = executable(&helper_path, scope.uid)?;
        let (tmux_client, tmux_binary) = tmux_executable(tmux, scope.uid)?;
        let agent_path = scope.state.join("agent.sock");
        let agent_socket = socket(&agent_path, scope.uid, &[0o600])?;
        let tmux_path = scope.state.join("tmux.sock");
        let tmux_socket = socket(&tmux_path, scope.uid, &[0o600, 0o700])?;

        let peer = agent_connection(&scope.state).await?;
        let agent_pid = peer_pid(&peer, scope.uid)?;
        let agent = process_identity(agent_pid)?;
        let tmux_pid = peer_pid(&UnixStream::connect(&tmux_path).await?, scope.uid)?;
        let server = process_identity(tmux_pid)?;
        ensure!(
            agent.executable == helper_path
                && server.executable == tmux_client
                && process_working_directory(agent_pid)?
                    == (model::LocalFileIdentity {
                        device: state.0,
                        inode: state.1
                    }),
            "Unexpected W1 peer process"
        );
        tokio::try_join!(source_health(peer, agent_pid), async {
            let args = scope.arguments(tmux)?;
            tokio::try_join!(
                job_proof(scope, "agent", agent_pid, &args.agent),
                job_proof(scope, "tmux", tmux_pid, &args.tmux)
            )
        },)?;
        ensure!(
            process_identity(agent_pid)? == agent
                && process_identity(tmux_pid)? == server
                && inode(&private_metadata(&scope.state, scope.uid, &[0o700])?) == state
                && socket(&agent_path, scope.uid, &[0o600])? == agent_socket
                && socket(&tmux_path, scope.uid, &[0o600, 0o700])? == tmux_socket
                && executable(&helper_path, scope.uid)? == helper
                && tmux_executable(tmux, scope.uid)? == (tmux_client.clone(), tmux_binary),
            "W1 peer or route changed"
        );
        let source = W1Source {
            id: scope.id.clone(),
            state,
            catalog,
            provision,
            helper,
            tmux: tmux.into(),
            tmux_binary,
            tmux_socket,
            agent_socket,
            agent_pid,
            agent_birth: agent.birth,
            tmux_birth: server.birth,
        };
        Ok((source, tmux_client))
    }

    pub(crate) struct SourceObservation {
        source: W1Source,
        scope: Scope,
        owner_peer: UnixStream,
        tmux_client: PathBuf,
        runtimes: Vec<model::Runtime>,
        catalog_version: i32,
        operations: Vec<Operation>,
        #[cfg(test)]
        turnover: Option<Arc<AgentTurnover>>,
    }

    impl SourceObservation {
        async fn read(scope: Scope, source: W1Source, tmux_client: PathBuf) -> Result<Self> {
            let peer = Self::connection(&scope, &source).await?;
            let Response::Runtimes { runtimes } = exchange_on(peer, &Request::List {}).await?
            else {
                anyhow::bail!("Original host inventory unavailable");
            };
            ensure!(
                runtimes.len() <= HISTORY_PAGE_LIMIT,
                "Original host inventory exceeds bound"
            );
            let ids = runtimes
                .iter()
                .map(|runtime| runtime.runtime_id)
                .collect::<Vec<_>>();
            let catalog = scope.catalog.clone();
            let (identities, provision) = (source.catalog, source.provision);
            let permit = SOURCE_SNAPSHOTS.acquire().await?;
            let mut snapshot = JoinSet::new();
            snapshot.spawn_blocking(move || {
                // @invariant: A running SQLite read retains its permit even if its caller times out.
                let _permit = permit;
                catalog::w1_snapshot(&catalog, identities, provision, &ids)
            });
            let (catalog_version, operations) = snapshot
                .join_next()
                .await
                .context("Original catalog read missing")??
                .map_err(|issue| anyhow::anyhow!("Original catalog unavailable ({issue:?})"))?;
            let owner_peer = Self::connection(&scope, &source).await?;
            Ok(Self {
                source,
                scope,
                owner_peer,
                tmux_client,
                runtimes,
                catalog_version,
                operations,
                #[cfg(test)]
                turnover: None,
            })
        }

        async fn connection(scope: &Scope, source: &W1Source) -> Result<UnixStream> {
            let peer = agent_connection(&scope.state).await?;
            Self::verify_agent_peer(scope, source, &peer)?;
            Ok(peer)
        }

        fn verify_agent_peer(scope: &Scope, source: &W1Source, peer: &UnixStream) -> Result<()> {
            let helper = scope.state.join("host-agent");
            let expected_executable = helper.as_path();
            #[cfg(test)]
            let expected_executable = scope
                .fixture_agent_executable
                .as_deref()
                .unwrap_or(expected_executable);
            let pid = peer_pid(peer, scope.uid)?;
            let identity = process_identity(pid)?;
            ensure!(
                pid == source.agent_pid
                    && identity.birth == source.agent_birth
                    && identity.executable == expected_executable
                    && inode(&private_metadata(&scope.state, scope.uid, &[0o700])?) == source.state
                    && executable(&helper, scope.uid)? == source.helper
                    && socket(&scope.state.join("agent.sock"), scope.uid, &[0o600])?
                        == source.agent_socket,
                "Original W1 peer changed"
            );
            Ok(())
        }

        pub(crate) fn recheck_owner(&self) -> Result<()> {
            Self::verify_agent_peer(&self.scope, &self.source, &self.owner_peer)
        }

        fn engine(&self) -> Engine {
            Engine::new(self.tmux_client.clone(), self.scope.state.join("tmux.sock"))
        }

        async fn join_live(
            &self,
            operation: &Operation,
            runtime: &model::Runtime,
        ) -> Result<TerminalTarget> {
            let attempt = operation
                .launched_identity()
                .context("W1 launch is unsettled")?;
            self.check_tmux_peer(attempt.generation.pid).await?;
            let terminal = self
                .engine()
                .history_live_target(operation, runtime)
                .await?;
            self.check_tmux_peer(attempt.generation.pid).await?;
            #[cfg(test)]
            if let Some(turnover) = &self.turnover {
                turnover.after_join(&self.scope.state);
            }
            self.recheck_owner()?;
            Ok(terminal)
        }

        async fn check_tmux_peer(&self, pid: u32) -> Result<()> {
            self.tmux_connection(pid).await?;
            Ok(())
        }

        async fn tmux_connection(&self, pid: u32) -> Result<UnixStream> {
            let peer = UnixStream::connect(self.scope.state.join("tmux.sock")).await?;
            self.verify_tmux_peer(&peer, pid)?;
            Ok(peer)
        }

        fn verify_tmux_peer(&self, peer: &UnixStream, pid: u32) -> Result<()> {
            let expected_executable = self.tmux_client.as_path();
            #[cfg(test)]
            let pid = match &self.scope.fixture_agent_executable {
                Some(_) => self.source.agent_pid,
                None => pid,
            };
            #[cfg(test)]
            let expected_executable = match &self.scope.fixture_agent_executable {
                Some(executable) => executable.as_path(),
                None => expected_executable,
            };
            let identity = process_identity(pid)?;
            ensure!(
                peer_pid(peer, self.scope.uid)? == pid
                    && identity.birth == self.source.tmux_birth
                    && identity.executable == expected_executable
                    && tmux_executable(&self.source.tmux, self.scope.uid)?
                        == (self.tmux_client.clone(), self.source.tmux_binary)
                    && socket(
                        &self.scope.state.join("tmux.sock"),
                        self.scope.uid,
                        &[0o600, 0o700]
                    )? == self.source.tmux_socket,
                "Original W1 tmux peer changed"
            );
            Ok(())
        }

        async fn recheck_open_route(
            &self,
            agent: &UnixStream,
            generation: ServerGeneration,
        ) -> Result<()> {
            let tmux = self.tmux_connection(generation.pid).await?;
            ensure!(
                self.engine().generation().await? == generation,
                "Original W1 tmux generation changed"
            );
            self.verify_tmux_peer(&tmux, generation.pid)?;
            Self::verify_agent_peer(&self.scope, &self.source, agent)
        }

        fn recheck_enrollment(
            &self,
            runtime: &tokio::runtime::Handle,
            generation: ServerGeneration,
            proof: &catalog::W1CatalogSnapshot,
            targets: Vec<(Operation, model::Runtime, TerminalTarget)>,
        ) -> Result<(UnixStream, UnixStream)> {
            let deadline = tokio::time::Instant::now() + ENROLLMENT_PEER_TIMEOUT;
            let (agent, tmux) = runtime.block_on(async {
                tokio::time::timeout_at(deadline, async {
                    let agent = Self::connection(&self.scope, &self.source).await?;
                    let tmux = self.tmux_connection(generation.pid).await?;
                    recheck_enrollment_targets(self.engine(), generation, targets).await?;
                    Ok::<_, anyhow::Error>((agent, tmux))
                })
                .await?
            })?;
            proof
                .verify()
                .map_err(|issue| anyhow::anyhow!("Original catalog unavailable ({issue:?})"))?;
            Self::verify_agent_peer(&self.scope, &self.source, &agent)?;
            self.verify_tmux_peer(&tmux, generation.pid)?;
            ensure!(
                tokio::time::Instant::now() < deadline,
                "W1 enrollment proof expired"
            );
            Ok((agent, tmux))
        }

        pub(crate) async fn observe_reference(
            &self,
            proof: &LegacyHistoryProof,
        ) -> Result<Option<HistoryOwnerObservation>> {
            let LegacyHistoryProof::W1 {
                source_id,
                source,
                attempt,
                terminal,
            } = proof
            else {
                anyhow::bail!("Missing original W1 reference");
            };
            ensure!(
                source.as_ref() == &self.source && !source_id.is_nil(),
                "Original W1 source changed"
            );
            let operation = self
                .operations
                .iter()
                .find(|operation| operation.launched_identity().as_ref() == Some(attempt.as_ref()))
                .context("Original W1 catalog operation changed")?;
            let runtime = self
                .runtimes
                .iter()
                .find(|runtime| {
                    runtime.session_id == attempt.session_id
                        && runtime.runtime_id == attempt.runtime_id
                        && runtime.operation_id == Some(attempt.operation_id)
                        && runtime.workspace_id == Some(operation.workspace_id)
                        && runtime.tmux_name == operation.target
                        && runtime.pane_id == terminal.pane
                })
                .context("Original W1 inventory target changed")?;
            if runtime.exited {
                self.check_tmux_peer(attempt.generation.pid).await?;
                self.engine()
                    .history_retained_exit(operation, terminal)
                    .await?;
                self.check_tmux_peer(attempt.generation.pid).await?;
                return Ok(None);
            }
            ensure!(
                self.join_live(operation, runtime).await? == *terminal,
                "Original W1 terminal changed"
            );
            let size = model::TerminalSize {
                cols: runtime.width,
                rows: runtime.height,
            };
            ensure!(size.supported(), "Unsupported W1 terminal size");
            Ok(Some(HistoryOwnerObservation {
                source_id: *source_id,
                agent_pid: source.agent_pid,
                session_id: attempt.session_id,
                runtime_id: attempt.runtime_id,
                operation_id: attempt.operation_id,
                workspace_id: operation.workspace_id,
                pane_id: terminal.pane.clone(),
                pane_pid: terminal.pid,
                width: size.cols,
                height: size.rows,
            }))
        }
    }

    pub(super) async fn recheck_enrollment_targets(
        engine: Engine,
        generation: ServerGeneration,
        targets: Vec<(Operation, model::Runtime, TerminalTarget)>,
    ) -> Result<()> {
        ensure!(
            engine.generation().await? == generation,
            "Original W1 tmux generation changed"
        );
        let engine = Arc::new(engine);
        let mut probes = JoinSet::new();
        for (operation, runtime, original) in targets {
            let engine = engine.clone();
            probes.spawn(async move {
                ensure!(
                    engine.history_live_target(&operation, &runtime).await? == original,
                    "Original W1 terminal target changed"
                );
                Ok::<_, anyhow::Error>(())
            });
        }
        while let Some(result) = probes.join_next().await {
            result??;
        }
        ensure!(
            engine.generation().await? == generation,
            "Original W1 tmux generation changed during target reproof"
        );
        Ok(())
    }

    pub(crate) async fn observe_source(source: &W1Source) -> Result<SourceObservation> {
        let scope = Scope::for_id(&source.id)?;
        let (fresh, tmux_client) = sample(&scope, &source.tmux).await?;
        ensure!(&fresh == source, "Original W1 source has changed");
        SourceObservation::read(scope, fresh, tmux_client).await
    }

    #[cfg(test)]
    pub(crate) async fn observe_source_fixture(
        directory: &Path,
        source: &W1Source,
    ) -> Result<SourceObservation> {
        let uid = geteuid().as_raw();
        let peer = agent_connection(directory).await?;
        ensure!(
            peer_pid(&peer, uid)? == source.agent_pid
                && socket(&directory.join("agent.sock"), uid, &[0o600])? == source.agent_socket,
            "Fixture W1 socket changed"
        );
        source_health(peer, source.agent_pid).await?;
        anyhow::bail!("Fixture provides only W1 Health")
    }

    #[cfg(test)]
    #[derive(Default)]
    struct AgentTurnover {
        joins: std::sync::atomic::AtomicUsize,
        replace_at: std::sync::atomic::AtomicUsize,
        replacement: std::sync::Mutex<Option<UnixListener>>,
        #[cfg(debug_assertions)]
        open: std::sync::Mutex<Option<Arc<OpenFixture>>>,
    }

    #[cfg(all(test, debug_assertions))]
    pub(crate) struct OpenFixture {
        status: TerminalStatus,
        pub(crate) requests: std::sync::atomic::AtomicUsize,
        pub(crate) received: tokio::sync::Notify,
        pub(crate) proceed: tokio::sync::Notify,
    }

    #[cfg(test)]
    impl AgentTurnover {
        fn after_join(&self, directory: &Path) {
            use std::sync::atomic::Ordering::Relaxed;

            let joined = self.joins.fetch_add(1, Relaxed) + 1;
            if joined == self.replace_at.load(Relaxed) {
                self.replace_peer(directory);
            }
        }

        fn replace_peer(&self, directory: &Path) {
            let path = directory.join("agent.sock");
            fs::rename(&path, directory.join("original.sock")).unwrap();
            let listener = UnixListener::bind(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            *self.replacement.lock().unwrap() = Some(listener);
        }
    }

    #[cfg(test)]
    pub(crate) struct LiveSourceFixture {
        scope: Scope,
        source: W1Source,
        turnover: Arc<AgentTurnover>,
        inventory: tokio::task::JoinHandle<()>,
        tmux: tokio::task::JoinHandle<()>,
    }

    #[cfg(test)]
    impl LiveSourceFixture {
        #[cfg(debug_assertions)]
        pub(crate) fn new(
            directory: &Path,
            catalog_dir: &Path,
            runtimes: Vec<model::Runtime>,
        ) -> Self {
            let uid = geteuid().as_raw();
            let path = directory.join("agent.sock");
            let listener = UnixListener::bind(&path).unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
            let helper = directory.join("host-agent");
            fs::copy(directory.join("tmux"), &helper).unwrap();
            let agent_pid = std::process::id();
            let identity = process_identity(agent_pid).unwrap();
            let (catalog, provision) = catalog::installed_catalog_identity(catalog_dir).unwrap();
            let tmux = directory.join("tmux");
            let tmux_path = directory.join("tmux.sock");
            let tmux_listener = UnixListener::bind(&tmux_path).unwrap();
            fs::set_permissions(&tmux_path, fs::Permissions::from_mode(0o600)).unwrap();
            let source = W1Source {
                id: "fixture".into(),
                state: inode(&private_metadata(directory, uid, &[0o700]).unwrap()),
                catalog: catalog.map(|id| (id.device, id.inode)),
                provision,
                helper: executable(&helper, uid).unwrap(),
                tmux_binary: executable(&tmux, uid).unwrap(),
                tmux,
                tmux_socket: socket(&tmux_path, uid, &[0o600]).unwrap(),
                agent_socket: socket(&path, uid, &[0o600]).unwrap(),
                agent_pid,
                agent_birth: identity.birth,
                tmux_birth: identity.birth,
            };
            let mut reply = serde_json::to_vec(&Response::Runtimes { runtimes }).unwrap();
            reply.push(b'\n');
            let turnover = Arc::<AgentTurnover>::default();
            let agent = turnover.clone();
            let inventory = tokio::spawn(async move {
                let mut connections = JoinSet::new();
                loop {
                    tokio::select! {
                        accepted = listener.accept() => {
                            let (mut peer, _) = accepted.unwrap();
                            let reply = reply.clone();
                            let agent = agent.clone();
                            connections.spawn(async move {
                                if let Ok(frame) = read_frame(&mut peer, REQUEST_LIMIT).await {
                                    let reply = match serde_json::from_slice::<Request>(&frame).unwrap() {
                                        Request::List {} => reply,
                                        Request::OpenTerminal { runtime_id, view_id } => {
                                            let open = agent.open.lock().unwrap().clone().unwrap();
                                            let mut status = open.status.clone();
                                            assert_eq!(runtime_id, status.terminal.target.runtime_id);
                                            status.terminal.view_id = view_id;
                                            open.requests.fetch_add(1, Ordering::Relaxed);
                                            open.received.notify_one();
                                            open.proceed.notified().await;
                                            let mut reply = serde_json::to_vec(&Response::TerminalOpened { status }).unwrap();
                                            reply.push(b'\n');
                                            reply
                                        }
                                        request => panic!("unexpected request at the original W1 peer: {request:?}"),
                                    };
                                    peer.write_all(&reply).await.unwrap();
                                }
                            });
                        }
                        _ = connections.join_next(), if !connections.is_empty() => {}
                    }
                }
            });
            let tmux = tokio::spawn(async move {
                let mut connections = JoinSet::new();
                loop {
                    tokio::select! {
                        accepted = tmux_listener.accept() => {
                            let (mut peer, _) = accepted.unwrap();
                            connections.spawn(async move {
                                let _ = peer.read(&mut [0]).await;
                            });
                        }
                        _ = connections.join_next(), if !connections.is_empty() => {}
                    }
                }
            });
            Self {
                scope: Scope {
                    uid,
                    state: directory.into(),
                    catalog: catalog_dir.into(),
                    id: source.id.clone(),
                    fixture_agent_executable: Some(identity.executable),
                },
                source,
                turnover,
                inventory,
                tmux,
            }
        }

        pub(crate) async fn observe(&self, source: &W1Source) -> Result<SourceObservation> {
            ensure!(*source == self.source, "Fixture W1 source changed");
            let mut sample =
                SourceObservation::read(self.scope.clone(), source.clone(), source.tmux.clone())
                    .await?;
            sample.turnover = Some(self.turnover.clone());
            Ok(sample)
        }

        #[cfg(debug_assertions)]
        pub(crate) async fn enroll(&self, catalog: &CatalogLane) -> Result<usize> {
            timeout(ROUTE_TIMEOUT, async {
                retain_enrollment(self.observe(&self.source).await?, catalog).await
            })
            .await?
        }

        #[cfg(debug_assertions)]
        pub(crate) fn prepare_open(&self, status: TerminalStatus) -> Arc<OpenFixture> {
            let open = Arc::new(OpenFixture {
                status,
                requests: Default::default(),
                received: Default::default(),
                proceed: Default::default(),
            });
            *self.turnover.open.lock().unwrap() = Some(open.clone());
            open
        }

        #[cfg(debug_assertions)]
        pub(crate) async fn open(
            &self,
            proof: LegacyHistoryProof,
            view_id: Uuid,
            before_open: impl AsyncFnOnce() -> Result<()>,
        ) -> Result<(PathBuf, PathBuf, TerminalStatus)> {
            let route = Route { proof };
            timeout(ROUTE_TIMEOUT, async {
                let sample = self.observe(&self.source).await?;
                route.open_sample(sample, view_id, before_open).await
            })
            .await?
        }

        #[cfg(debug_assertions)]
        pub(crate) fn source(&self) -> W1Source {
            self.source.clone()
        }

        #[cfg(debug_assertions)]
        pub(crate) fn replace_after(&self, joins: usize) {
            use std::sync::atomic::Ordering::Relaxed;

            self.turnover.joins.store(0, Relaxed);
            self.turnover.replace_at.store(joins, Relaxed);
        }

        #[cfg(debug_assertions)]
        pub(crate) fn replace_peer(&self) {
            self.turnover.replace_peer(&self.scope.state);
        }

        #[cfg(debug_assertions)]
        pub(crate) fn restore(&self, expected_joins: usize) {
            use std::sync::atomic::Ordering::Relaxed;

            assert_eq!(self.turnover.joins.load(Relaxed), expected_joins);
            self.turnover.replace_at.store(0, Relaxed);
            let path = self.scope.state.join("agent.sock");
            assert_ne!(
                socket(&path, self.scope.uid, &[0o600]).unwrap(),
                self.source.agent_socket
            );
            drop(self.turnover.replacement.lock().unwrap().take().unwrap());
            fs::rename(self.scope.state.join("original.sock"), path).unwrap();
        }
    }

    #[cfg(test)]
    impl Drop for LiveSourceFixture {
        fn drop(&mut self) {
            self.inventory.abort();
            self.tmux.abort();
        }
    }

    async fn enroll(manifest: PathBuf, catalog: &CatalogLane) -> Result<usize> {
        let (uid, _) = account()?;
        let manifest = read_manifest(&manifest, uid)?;
        let scope = Scope::for_id(&manifest.id)?;
        let args = scope.arguments(&manifest.tmux)?;
        ensure!(
            !manifest.fixture
                && manifest.state_dir == scope.state
                && manifest.catalog_dir == scope.catalog
                && manifest.targets == [scope.target("tmux"), scope.target("agent")]
                && manifest.startup_argv.tmux == args.tmux
                && manifest.startup_argv.agent == args.agent
                && manifest.catalog_provision_argv
                    == vec![
                        scope.state.join("host-agent"),
                        PathBuf::from("--catalog-dir"),
                        scope.catalog.clone(),
                        PathBuf::from("catalog-init")
                    ],
            "Unexpected W1 source record"
        );
        let (source, tmux_client) = sample(&scope, &manifest.tmux).await?;
        ensure!(
            source.state == manifest.state_identity
                && source.catalog[0] == manifest.catalog_identity,
            "W1 source directories changed"
        );
        let sample = SourceObservation::read(scope, source, tmux_client).await?;
        retain_enrollment(sample, catalog).await
    }

    async fn retain_enrollment(sample: SourceObservation, catalog: &CatalogLane) -> Result<usize> {
        let mut rows = Vec::new();
        let mut operations = Vec::new();
        let mut targets = Vec::new();
        for operation in &sample.operations {
            let Some(attempt) = operation.launched_identity() else {
                continue;
            };
            let Some(runtime) = sample
                .runtimes
                .iter()
                .find(|runtime| runtime.runtime_id == attempt.runtime_id)
            else {
                continue;
            };
            let Ok(terminal) = sample.join_live(operation, runtime).await else {
                continue;
            };
            operations.push(operation.clone());
            targets.push((operation.clone(), runtime.clone(), terminal.clone()));
            rows.push((
                SessionHistoryRow {
                    session_id: attempt.session_id,
                    runtime_id: Some(attempt.runtime_id),
                    workspace_id: Some(operation.workspace_id),
                    workspace_label: catalog::history_workspace_label(&operation.locator),
                    provider: Some(operation.profile),
                    display_name: None,
                    title_revision: 0,
                    can_stop: false,
                    stop_operation: None,
                    operation_id: Some(attempt.operation_id),
                    origin: HistoryOrigin::EnrolledW1,
                    observation: HistoryObservation::Running,
                    source_id: None,
                    original_owner: None,
                },
                LegacyHistoryProof::W1 {
                    source_id: Uuid::nil(),
                    source: Box::new(sample.source.clone()),
                    attempt: Box::new(attempt),
                    terminal,
                },
            ));
        }
        SourceObservation::connection(&sample.scope, &sample.source).await?;
        let generation = operations
            .first()
            .context("No verified W1 session could be enrolled")?
            .generation;
        ensure!(
            operations
                .iter()
                .all(|operation| operation.generation == generation),
            "W1 catalog operations span multiple tmux generations"
        );
        let runtime = tokio::runtime::Handle::current();
        let source = sample.source.clone();
        let directory = sample.scope.catalog.clone();
        let expected = (sample.catalog_version, operations);
        let count = catalog
            .run_enrollment(rows, source, directory, expected, move |proof| {
                sample
                    .recheck_enrollment(&runtime, generation, proof, targets)
                    .map_err(|_| model::ProductIssue::PendingUnavailable)
            })
            .await
            .map_err(|issue| anyhow::anyhow!("W1 enrollment blocked ({issue:?})"))?;
        ensure!(count > 0, "No verified W1 session could be enrolled");
        Ok(count)
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Route {
        proof: LegacyHistoryProof,
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn seed_enrolled_route_fixture(directory: &Path, route: &Route) -> Result<()> {
        let LegacyHistoryProof::W1 { attempt, .. } = &route.proof else {
            anyhow::bail!("Expected a W1 enrollment fixture");
        };
        catalog::installed_catalog_identity(directory)?;
        let db = rusqlite::Connection::open_with_flags(
            directory.join("catalog.sqlite3"),
            rusqlite::OpenFlags::SQLITE_OPEN_READ_WRITE,
        )?;
        db.execute(
            "INSERT INTO legacy_history (session_id, runtime_id, workspace_id, origin, proof)
             VALUES (?1, ?2, ?3, 'enrolled_w1', ?4)",
            rusqlite::params![
                attempt.session_id.to_string(),
                attempt.runtime_id.to_string(),
                attempt.workspace_id.to_string(),
                serde_json::to_string(&route.proof)?,
            ],
        )?;
        Ok(())
    }

    impl Route {
        pub async fn open(&self, view_id: Uuid) -> Result<(PathBuf, PathBuf, TerminalStatus)> {
            self.open_checked(view_id, async || Ok(())).await
        }

        pub async fn open_checked(
            &self,
            view_id: Uuid,
            before_open: impl AsyncFnOnce() -> Result<()>,
        ) -> Result<(PathBuf, PathBuf, TerminalStatus)> {
            let LegacyHistoryProof::W1 { source, .. } = &self.proof else {
                anyhow::bail!("Unexpected W1 route");
            };
            timeout(ROUTE_TIMEOUT, async {
                let sample = observe_source(source).await?;
                self.open_sample(sample, view_id, before_open).await
            })
            .await?
        }

        async fn open_sample(
            &self,
            sample: SourceObservation,
            view_id: Uuid,
            before_open: impl AsyncFnOnce() -> Result<()>,
        ) -> Result<(PathBuf, PathBuf, TerminalStatus)> {
            let LegacyHistoryProof::W1 {
                attempt, terminal, ..
            } = &self.proof
            else {
                anyhow::bail!("Unexpected W1 route");
            };
            ensure!(
                sample.observe_reference(&self.proof).await?.is_some(),
                "Original W1 terminal is unavailable"
            );
            let peer = SourceObservation::connection(&sample.scope, &sample.source).await?;
            before_open().await?;
            sample.recheck_open_route(&peer, attempt.generation).await?;
            let status = open_verified(peer, attempt.runtime_id, view_id, terminal).await?;
            sample
                .recheck_open_route(&sample.owner_peer, attempt.generation)
                .await?;
            Ok((sample.scope.state, sample.tmux_client, status))
        }
    }

    async fn open_verified(
        peer: UnixStream,
        runtime_id: Uuid,
        view_id: Uuid,
        terminal: &TerminalTarget,
    ) -> Result<TerminalStatus> {
        let Response::TerminalOpened { status } = exchange_on(
            peer,
            &Request::OpenTerminal {
                runtime_id,
                view_id,
            },
        )
        .await?
        else {
            anyhow::bail!("Original W1 terminal attachment refused");
        };
        ensure!(
            status.terminal.target == *terminal && status.terminal.view_id == view_id,
            "Original W1 terminal attachment changed"
        );
        Ok(status)
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn open_history_fixture(
        directory: &Path,
        tmux: &Path,
        expected: &model::Runtime,
        view_id: Uuid,
    ) -> Result<(PathBuf, PathBuf, TerminalStatus)> {
        let catalog = directory.join("catalog");
        let (identities, provision) = catalog::installed_catalog_identity(&catalog)?;
        let (_, operations) = catalog::w1_snapshot(
            &catalog,
            identities.map(|id| (id.device, id.inode)),
            provision,
            &[expected.runtime_id],
        )
        .map_err(|issue| anyhow::anyhow!("Fixture W1 catalog unavailable ({issue:?})"))?;
        let original = operations
            .first()
            .context("Fixture W1 operation unavailable")?;
        let peer = agent_connection(directory).await?;
        let pid = peer_pid(&peer, geteuid().as_raw())?;
        let Response::Health {
            agent_pid,
            remote_execution_enabled: false,
        } = exchange_on(peer, &Request::Health {}).await?
        else {
            anyhow::bail!("Fixture W1 health unavailable");
        };
        ensure!(pid == agent_pid, "Fixture W1 agent changed");
        let Response::Runtimes { runtimes } = request(directory, &Request::List {}).await? else {
            anyhow::bail!("Fixture W1 inventory unavailable");
        };
        let current = runtimes
            .iter()
            .find(|row| {
                row.session_id == expected.session_id
                    && row.runtime_id == expected.runtime_id
                    && row.operation_id == expected.operation_id
            })
            .context("Fixture W1 operation mismatched")?;
        let engine = Engine::new(tmux.into(), directory.join("tmux.sock"));
        let target = engine.history_live_target(original, current).await?;
        let peer = agent_connection(directory).await?;
        ensure!(
            peer_pid(&peer, geteuid().as_raw())? == pid,
            "Fixture W1 agent changed"
        );
        let status = open_verified(peer, expected.runtime_id, view_id, &target).await?;
        Ok((directory.into(), tmux.into(), status))
    }

    pub async fn enroll_source(directory: &Path, manifest: PathBuf) -> Result<usize> {
        let reply: Message<Reply> = exchange(
            directory,
            &Message {
                w1_history: Action::Enroll { manifest },
            },
        )
        .await?;
        match reply.w1_history {
            Reply::Enrolled { count } => Ok(count),
            _ => anyhow::bail!("W1 source enrollment refused"),
        }
    }

    pub async fn resolve(
        directory: &Path,
        session_id: Uuid,
        runtime_id: Uuid,
    ) -> Result<Box<Route>> {
        resolve_on(&mut connect_agent(directory).await?, session_id, runtime_id).await
    }

    pub async fn resolve_on(
        stream: &mut UnixStream,
        session_id: Uuid,
        runtime_id: Uuid,
    ) -> Result<Box<Route>> {
        let reply: Message<Reply> = exchange_on_ref(
            stream,
            &Message {
                w1_history: Action::Resolve {
                    session_id,
                    runtime_id,
                },
            },
        )
        .await?;
        match reply.w1_history {
            Reply::Resolved { route } => Ok(route),
            _ => anyhow::bail!("Original W1 route unavailable"),
        }
    }

    pub(crate) async fn handle(bytes: &[u8], catalog: Option<&CatalogLane>) -> Result<Vec<u8>> {
        let reply = async {
            let catalog = catalog.context("W3 catalog unavailable")?;
            let envelope: Message<Action> = serde_json::from_slice(bytes)?;
            match envelope.w1_history {
                Action::Enroll { manifest } => {
                    let count = timeout(ROUTE_TIMEOUT, enroll(manifest, catalog)).await??;
                    Ok::<_, anyhow::Error>(Reply::Enrolled { count })
                }
                Action::Resolve {
                    session_id,
                    runtime_id,
                } => {
                    let proof = catalog
                        .run(move |db, _| db.w1_history_target(session_id, runtime_id))
                        .await
                        .ok()
                        .flatten()
                        .context("Original W1 reference unavailable")?;
                    Ok(Reply::Resolved {
                        route: Box::new(Route { proof }),
                    })
                }
            }
        }
        .await
        .unwrap_or(Reply::Refused {});
        Ok(serde_json::to_vec(&Message { w1_history: reply })?)
    }
}

async fn dispatch(
    bytes: &[u8],
    engine: &Engine,
    creations: &Mutex<()>,
    catalog: Option<&CatalogLane>,
) -> Result<Vec<u8>> {
    let envelope = serde_json::from_slice::<serde_json::Value>(bytes)?;
    ensure!(
        envelope.get("wifi_owner").is_none() && envelope.get("w4_review").is_none(),
        "invalid or unavailable Wi-Fi owner request"
    );
    #[cfg(debug_assertions)]
    if let Some(target) = engine.resize_fixture_target() {
        let response = dispatch_resize_fixture(
            bytes,
            envelope.get("resize_probe").is_some(),
            engine,
            target,
        )
        .await?;
        return Ok(serde_json::to_vec(&response)?);
    }
    #[cfg(target_os = "macos")]
    if envelope.get("w1_history").is_some() {
        return w1_history::handle(bytes, catalog).await;
    }
    if envelope.get("product").is_some() {
        let product = match serde_json::from_slice::<ProductEnvelope<ProductRequest>>(bytes) {
            Ok(envelope) => match (catalog, envelope.product) {
                (
                    Some(lane),
                    ProductRequest::CreateManaged {
                        key,
                        workspace_id,
                        profile,
                        reservation,
                    },
                ) => {
                    let _creation = creations.lock().await;
                    let state = engine
                        .create(lane, key, workspace_id, profile, reservation)
                        .await;
                    ProductResponse::Create { state }
                }
                (Some(lane), ProductRequest::CreateStatus { key }) => {
                    let _creation = creations.lock().await;
                    let state = engine.create_status(lane, key).await;
                    ProductResponse::Create { state }
                }
                (Some(lane), ProductRequest::DesktopSession { request }) => {
                    ProductResponse::DesktopSession {
                        response: engine.desktop_session(lane, request).await,
                    }
                }
                (Some(lane), product) => lane.call(product).await,
                (None, _) => ProductResponse::Blocked {
                    issue: ProductIssue::CatalogUnconfigured,
                },
            },
            Err(_) => ProductResponse::Blocked {
                issue: ProductIssue::InvalidRequest,
            },
        };
        return Ok(serde_json::to_vec(&ProductEnvelope { product })?);
    }
    let request = serde_json::from_slice::<Request>(bytes)?;
    let response = match request {
        Request::List {} => Response::Runtimes {
            runtimes: engine.inventory(catalog).await?,
        },
        request @ Request::Create { .. } => {
            let _creation = creations.lock().await;
            engine.handle(request, catalog).await?
        }
        request => engine.handle(request, catalog).await?,
    };
    Ok(serde_json::to_vec(&response)?)
}

async fn serve_local(
    engine: Engine,
    guard: Arc<AgentLock>,
    catalog: Option<CatalogLane>,
) -> Result<()> {
    serve_local_with_check_in(
        engine,
        guard,
        catalog,
        #[cfg(target_os = "macos")]
        None,
        #[cfg(target_os = "macos")]
        None,
    )
    .await
}

#[derive(Default)]
pub(crate) struct StopAdmission {
    closed: AtomicBool,
    active: Arc<RwLock<()>>,
}

pub(crate) type StopGuard = Arc<OwnedRwLockReadGuard<()>>;

impl StopAdmission {
    pub(crate) fn admit(&self) -> Option<StopGuard> {
        // @invariant: Register the reader before checking admission so Repair can drain accepted Stops.
        let guard = self.active.clone().try_read_owned().ok()?;
        (!self.closed.load(Ordering::Acquire)).then(|| Arc::new(guard))
    }

    #[cfg(target_os = "macos")]
    fn close(&self) -> bool {
        !self.closed.swap(true, Ordering::AcqRel)
    }
}

#[cfg(target_os = "macos")]
struct WifiDisableEndpoint {
    path: PathBuf,
    identity: model::LocalFileIdentity,
}

#[cfg(target_os = "macos")]
impl WifiDisableEndpoint {
    fn matches(&self, metadata: &fs::Metadata) -> bool {
        metadata.file_type().is_socket() && installed::file_identity(metadata) == self.identity
    }

    fn check(&self) -> std::io::Result<()> {
        let metadata = fs::symlink_metadata(&self.path)?;
        if !self.matches(&metadata)
            || metadata.uid() != geteuid().as_raw()
            || metadata.mode() & 0o777 != 0o600
        {
            return Err(std::io::Error::other("Wi-Fi Disable endpoint changed"));
        }
        Ok(())
    }

    async fn watch(&self) -> std::io::Error {
        let mut interval = tokio::time::interval(Duration::from_millis(100));
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            if let Err(error) = self.check() {
                return error;
            }
        }
    }
}

#[cfg(target_os = "macos")]
struct WifiDisableSocket {
    listener: UnixListener,
    endpoint: Arc<WifiDisableEndpoint>,
}

#[cfg(target_os = "macos")]
impl WifiDisableSocket {
    async fn bind(guard: &AgentLock) -> Result<Self> {
        let path = guard.socket.with_file_name(WIFI_DISABLE_SOCKET);
        if fs::symlink_metadata(&path)
            .is_ok_and(|meta| meta.file_type().is_socket() && meta.uid() == geteuid().as_raw())
        {
            use std::io::ErrorKind;

            match tokio::time::timeout(IO_TIMEOUT, UnixStream::connect(&path)).await? {
                Err(error) if error.kind() == ErrorKind::ConnectionRefused => {
                    remove_stale_agent_socket(&path)?;
                }
                Err(error) if error.kind() == ErrorKind::NotFound => {}
                Err(error) => return Err(error.into()),
                Ok(_) => anyhow::bail!("Wi-Fi Disable socket is already serving"),
            }
        }
        let listener = UnixListener::bind(&path)?;
        let metadata = fs::symlink_metadata(&path)?;
        ensure!(
            metadata.file_type().is_socket() && metadata.uid() == geteuid().as_raw(),
            "Wi-Fi Disable endpoint changed during bind"
        );
        let endpoint = Arc::new(WifiDisableEndpoint {
            path,
            identity: installed::file_identity(&metadata),
        });
        let socket = Self { listener, endpoint };
        fs::set_permissions(&socket.endpoint.path, fs::Permissions::from_mode(0o600))?;
        socket.endpoint.check()?;
        Ok(socket)
    }

    async fn serve(
        &self,
        owner: &wifi_listener::OwnerHandle,
        #[cfg(test)] fail_accept: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> std::io::Error {
        #[cfg(test)]
        let fail_accept = async {
            if let Some(failure) = fail_accept
                && failure.await.is_ok()
            {
                return Err(std::io::Error::other("fixture Disable accept failure"));
            }
            std::future::pending().await
        };
        #[cfg(test)]
        tokio::pin!(fail_accept);
        let mut jobs = JoinSet::new();
        loop {
            let accept = self.listener.accept();
            #[cfg(test)]
            let accept = async {
                tokio::select! {
                    biased;
                    result = &mut fail_accept => result,
                    result = accept => result,
                }
            };
            let (stream, _) = tokio::select! {
                biased;
                Some(result) = jobs.join_next() => {
                    match result {
                        Ok(Ok(())) => continue,
                        Ok(Err(error)) => return error,
                        Err(error) => return std::io::Error::other(error),
                    }
                }
                result = accept => match result {
                    Ok(connection) => connection,
                    Err(error) => return error,
                },
            };
            if !is_same_uid(&stream) {
                continue;
            }
            if jobs.len() >= WIFI_DISABLE_REQUEST_SLOTS {
                owner.lose_disable_ingress();
                return std::io::Error::other("Wi-Fi Disable ingress is saturated");
            }
            jobs.spawn(Self::respond(stream, owner.clone()));
        }
    }

    async fn respond(
        mut stream: UnixStream,
        owner: wifi_listener::OwnerHandle,
    ) -> std::io::Result<()> {
        let Ok(bytes) = read_frame(&mut stream, REQUEST_LIMIT).await else {
            return Ok(());
        };
        let Ok(
            request @ wifi_listener::OwnerRequestEnvelope {
                wifi_owner: WifiOwnerRequest::Disable {},
                ..
            },
        ) = serde_json::from_slice(&bytes)
        else {
            return Ok(());
        };
        let deadline = tokio::time::Instant::now() + WIFI_DISABLE_SETTLEMENT_TIMEOUT;
        let reply =
            tokio::time::timeout_at(deadline, owner.call(request, owner.disable_revision()))
                .await
                .map_err(|_| std::io::Error::other("Wi-Fi Disable settlement timed out"))
                .and_then(|result| result.map_err(std::io::Error::other))
                .inspect_err(|_| owner.lose_disable_ingress())?;
        let _ = tokio::time::timeout_at(deadline, write_local_reply(&mut stream, Ok(reply))).await;
        Ok(())
    }
}

#[cfg(target_os = "macos")]
impl Drop for WifiDisableSocket {
    fn drop(&mut self) {
        if fs::symlink_metadata(&self.endpoint.path)
            .is_ok_and(|metadata| self.endpoint.matches(&metadata))
        {
            let _ = fs::remove_file(&self.endpoint.path);
        }
    }
}

fn is_same_uid(stream: &UnixStream) -> bool {
    stream
        .peer_cred()
        .is_ok_and(|peer| peer.uid() == geteuid().as_raw())
}

async fn serve_local_with_check_in(
    engine: impl Into<Arc<Engine>>,
    guard: Arc<AgentLock>,
    catalog: Option<CatalogLane>,
    #[cfg(target_os = "macos")] check_in: Option<Arc<installed::CheckIn>>,
    #[cfg(target_os = "macos")] wifi: Option<wifi_listener::OwnerListener>,
) -> Result<()> {
    #[cfg(target_os = "macos")]
    let wifi_owner = wifi.as_ref().map(wifi_listener::OwnerListener::handle);
    #[cfg(target_os = "macos")]
    let wifi_disable = match wifi_owner.as_ref() {
        Some(owner) => match WifiDisableSocket::bind(&guard).await {
            Ok(socket) => Some(socket),
            Err(error) => {
                owner.lose_disable_ingress();
                eprintln!("Wi-Fi Disable socket unavailable; retiring Wi-Fi: {error:#}");
                None
            }
        },
        None => None,
    };
    let listener = UnixListener::bind(&guard.socket)?;
    fs::set_permissions(&guard.socket, fs::Permissions::from_mode(0o600))?;
    let engine = engine.into();
    let creations = Arc::new(Mutex::new(()));
    let permits = Arc::new(Semaphore::new(LOCAL_REQUEST_SLOTS));
    let mut jobs = JoinSet::new();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let shutdown = Arc::new(tokio::sync::Notify::new());
    #[cfg(target_os = "macos")]
    let review_gate = wifi.as_ref().map(wifi_listener::OwnerListener::review_gate);
    #[cfg(target_os = "macos")]
    let disable_ingress = wifi_disable.zip(wifi_owner.clone());
    #[cfg(target_os = "macos")]
    if let Some((socket, owner)) = &disable_ingress {
        owner.open_disable_ingress(socket.endpoint.clone());
    }
    #[cfg(all(test, target_os = "macos"))]
    let fail_disable_accept = guard.wifi_disable_accept_failure.lock().unwrap().take();
    let serve_disable = async move {
        #[cfg(target_os = "macos")]
        if let Some((socket, owner)) = disable_ingress {
            let error = tokio::select! {
                biased;
                error = socket.endpoint.watch() => error,
                error = socket.serve(
                    &owner,
                    #[cfg(test)]
                    fail_disable_accept,
                ) => error,
            };
            owner.lose_disable_ingress();
            drop(socket);
            eprintln!("Wi-Fi Disable socket stopped serving; retiring Wi-Fi: {error}");
        }
        std::future::pending::<()>().await;
    };
    // @invariant: Keep the installed Disable loop across ordinary accepts.
    tokio::pin!(serve_disable);
    eprintln!("local runtime spike listening; remote execution disabled");
    loop {
        tokio::select! {
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
            _ = shutdown.notified() => break,
            _ = &mut serve_disable => {},
            Some(_) = jobs.join_next(), if !jobs.is_empty() => {},
            accepted = accept_local(
                &listener,
                #[cfg(target_os = "macos")]
                check_in.as_deref(),
            ) => {
                let (mut stream, _registration_socket) = accepted?;
                if !is_same_uid(&stream) { continue; }
                let Ok(permit) = permits.clone().try_acquire_owned() else {
                    continue;
                };
                let engine = engine.clone();
                let creations = creations.clone();
                let catalog = catalog.clone();
                #[cfg(target_os = "macos")]
                let check_in = check_in.clone();
                #[cfg(target_os = "macos")]
                let shutdown = shutdown.clone();
                #[cfg(target_os = "macos")]
                let wifi_owner = wifi_owner.as_ref().map(|owner| (owner.clone(), owner.disable_revision()));
                #[cfg(target_os = "macos")]
                let review_gate = review_gate.clone();
                jobs.spawn(async move {
                    let _permit = permit;
                    let result: Result<Vec<u8>> = async {
                        let bytes = read_frame(&mut stream, REQUEST_LIMIT).await?;
                        #[cfg(target_os = "macos")]
                        if let Some(check_in) = check_in
                            && (_registration_socket || installed::is_request(&bytes))
                        {
                            return check_in
                                .respond(&mut stream, &bytes, _registration_socket, &creations, &engine.stops, &shutdown)
                                .await;
                        }
                        #[cfg(target_os = "macos")]
                        if !_registration_socket
                            && let Some(gate) = review_gate
                            && let Ok(request) = serde_json::from_slice::<w4_review_gate::mac::Envelope>(&bytes)
                        {
                            return w4_review_gate::mac::serve(&mut stream, gate, request).await;
                        }
                        #[cfg(target_os = "macos")]
                        if !_registration_socket
                            && let Some((wifi_owner, disable_revision)) = wifi_owner
                            && let Ok(request) = serde_json::from_slice::<wifi_listener::OwnerRequestEnvelope>(&bytes)
                        {
                            return wifi_owner.call(request, disable_revision).await;
                        }
                        dispatch(&bytes, &engine, &creations, catalog.as_ref()).await
                    }.await;
                    write_local_reply(&mut stream, result).await;
                });
            }
        }
    }
    #[cfg(target_os = "macos")]
    if let Some(wifi) = wifi {
        wifi.shutdown().await;
    }
    jobs.abort_all();
    while jobs.join_next().await.is_some() {}
    // @invariant: Agent shutdown leaves runtimes owned by the separate tmux service.
    drop(listener);
    drop(catalog);
    Ok(())
}

async fn accept_local(
    listener: &UnixListener,
    #[cfg(target_os = "macos")] check_in: Option<&installed::CheckIn>,
) -> std::io::Result<(UnixStream, bool)> {
    #[cfg(target_os = "macos")]
    if let Some(check_in) = check_in {
        return tokio::select! {
            result = listener.accept() => result.map(|(stream, _)| (stream, false)),
            result = check_in.listener.accept() => result.map(|(stream, _)| (stream, true)),
        };
    }
    listener.accept().await.map(|(stream, _)| (stream, false))
}

pub fn find_executable(name: &str) -> Option<PathBuf> {
    let candidate = Path::new(name);
    let executable = |path: &Path| {
        path.metadata()
            .is_ok_and(|m| m.is_file() && m.mode() & 0o111 != 0)
    };
    if candidate.is_absolute() {
        return executable(candidate).then(|| candidate.to_path_buf());
    }
    std::env::var_os("PATH").and_then(|path| {
        std::env::split_paths(&path)
            .map(|p| p.join(name))
            .find(|p| executable(p))
    })
}

#[cfg(target_os = "macos")]
pub mod installed {
    use super::*;
    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub use crate::catalog::set_catalog_meta_provision_fixture;
    pub use crate::catalog::{
        UnrecordedInstalledCatalog, installed_catalog_identity, lock_unrecorded_installed_catalog,
        validate_unrecorded_installed_catalog,
    };
    use crate::model::{
        InstalledAgentIdentity, InstalledAgentMessage, InstalledAgentReply, InstalledAgentRequest,
        LocalFileIdentity,
    };
    use nix::libc;
    use std::{
        ffi::{CStr, CString, OsStr},
        io,
        os::{fd::FromRawFd, unix::ffi::OsStrExt},
    };
    use uuid::Uuid;

    pub const REGISTRATION_ENV: &str = "RS_INSTALLED_REGISTRATION";
    pub const BUNDLE_ID: &str = "dev.remotesessions.app";

    unsafe extern "C" {
        fn launch_activate_socket(
            name: *const libc::c_char,
            descriptors: *mut *mut libc::c_int,
            count: *mut usize,
        ) -> libc::c_int;
        fn CC_SHA256(data: *const libc::c_void, len: u32, output: *mut u8) -> *mut u8;
    }

    pub fn account() -> Result<(u32, PathBuf)> {
        let uid = geteuid();
        let user = nix::unistd::User::from_uid(uid)?.context("Missing macOS account")?;
        ensure!(
            uid.as_raw() != 0 && user.dir.is_absolute(),
            "Expected a per-user macOS home"
        );
        Ok((uid.as_raw(), user.dir))
    }

    pub fn startup_socket_name(registration: Uuid) -> String {
        format!("rs-{}", registration.simple())
    }

    pub fn startup_socket(run: &Path, registration: Uuid) -> PathBuf {
        run.join(format!("p{}", &registration.simple().to_string()[..20]))
    }

    pub fn file_identity(metadata: &fs::Metadata) -> LocalFileIdentity {
        LocalFileIdentity {
            device: metadata.dev(),
            inode: metadata.ino(),
        }
    }

    pub fn nofollow_options() -> OpenOptions {
        let mut options = OpenOptions::new();
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
        options
    }

    pub fn publish_new_file(from: &Path, to: &Path) -> io::Result<()> {
        let from = CString::new(from.as_os_str().as_bytes())?;
        let to = CString::new(to.as_os_str().as_bytes())?;
        if unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub fn digest(bytes: &[u8]) -> Result<String> {
        let mut output = [0u8; 32];
        let result = unsafe {
            CC_SHA256(
                bytes.as_ptr().cast(),
                u32::try_from(bytes.len())?,
                output.as_mut_ptr(),
            )
        };
        ensure!(!result.is_null(), "SHA-256 unavailable");
        Ok(output.iter().map(|byte| format!("{byte:02x}")).collect())
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub struct ProcessIdentity {
        pub birth: u64,
        pub executable: PathBuf,
    }

    pub fn process_identity(pid: u32) -> Result<ProcessIdentity> {
        let native_pid = i32::try_from(pid)?;
        let sample = || -> Result<u64> {
            let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
            let size = std::mem::size_of::<libc::proc_bsdinfo>() as i32;
            let read = unsafe {
                libc::proc_pidinfo(
                    native_pid,
                    libc::PROC_PIDTBSDINFO,
                    0,
                    info.as_mut_ptr().cast(),
                    size,
                )
            };
            ensure!(read == size, "Process birth unavailable");
            let info = unsafe { info.assume_init() };
            ensure!(
                info.pbi_pid == pid
                    && info.pbi_uid == geteuid().as_raw()
                    && info.pbi_start_tvsec > 0,
                "Process identity changed"
            );
            Ok(info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec)
        };
        let birth = sample()?;
        let mut path = [0u8; 4096];
        let read =
            unsafe { libc::proc_pidpath(native_pid, path.as_mut_ptr().cast(), path.len() as u32) };
        ensure!(
            read > 0 && sample()? == birth,
            "Process executable unavailable"
        );
        let executable = PathBuf::from(OsStr::from_bytes(
            CStr::from_bytes_until_nul(&path)?.to_bytes(),
        ));
        ensure!(executable.is_absolute(), "Invalid process executable");
        Ok(ProcessIdentity { birth, executable })
    }

    pub fn process_working_directory(pid: u32) -> Result<LocalFileIdentity> {
        let mut info = std::mem::MaybeUninit::<libc::proc_vnodepathinfo>::uninit();
        let size = std::mem::size_of::<libc::proc_vnodepathinfo>() as i32;
        let read = unsafe {
            libc::proc_pidinfo(
                i32::try_from(pid)?,
                libc::PROC_PIDVNODEPATHINFO,
                0,
                info.as_mut_ptr().cast(),
                size,
            )
        };
        ensure!(read == size, "Process working directory unavailable");
        let cwd = unsafe { info.assume_init() }.pvi_cdir.vip_vi.vi_stat;
        Ok(LocalFileIdentity {
            device: cwd.vst_dev as u64,
            inode: cwd.vst_ino,
        })
    }

    pub async fn agent_connection(run: &Path) -> Result<UnixStream> {
        let meta = fs::symlink_metadata(run.join("agent.sock"))?;
        ensure!(
            meta.file_type().is_socket()
                && meta.uid() == geteuid().as_raw()
                && meta.mode() & 0o777 == 0o600,
            "Unexpected health socket"
        );
        connect_agent(run).await
    }

    pub async fn exchange_on_connection<T: Serialize, R: DeserializeOwned>(
        stream: &mut UnixStream,
        request: &T,
    ) -> Result<R> {
        exchange_on_ref(stream, request).await
    }

    pub async fn catalog_readiness_on(stream: &mut UnixStream) -> Result<ProductResponse> {
        let reply: ProductEnvelope<ProductResponse> = exchange_on_ref(
            stream,
            &ProductEnvelope {
                product: ProductRequest::CatalogReadiness {},
            },
        )
        .await?;
        Ok(reply.product)
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub fn provision_fixture(directory: &Path) -> Result<()> {
        crate::catalog::provision(directory).map_err(|issue| anyhow::anyhow!("{issue:?}"))
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub async fn serve_fixture(
        run: PathBuf,
        tmux: PathBuf,
        catalog: PathBuf,
        service_path: std::ffi::OsString,
        listener: std::os::unix::net::UnixListener,
        identity: InstalledAgentIdentity,
        lose_restart_reply: bool,
    ) -> Result<()> {
        let guard = Arc::new(AgentLock::acquire(&run)?);
        let lane = start_catalog_worker(
            &guard,
            move || Ok(catalog),
            ServiceProfiles::new(Some(&service_path)),
        );
        listener.set_nonblocking(true)?;
        let mut check_in = CheckIn::new(UnixListener::from_std(listener)?, identity);
        check_in.lose_restart_reply = lose_restart_reply;
        serve_local_with_check_in(
            Engine::new(tmux, run.join("tmux.sock")),
            guard,
            Some(lane),
            Some(Arc::new(check_in)),
            None,
        )
        .await
    }

    pub(super) struct CheckIn {
        pub(super) listener: UnixListener,
        identity: InstalledAgentIdentity,
        #[cfg(debug_assertions)]
        lose_restart_reply: bool,
    }

    async fn prove_registration_socket(
        listener: &UnixListener,
        endpoint: &Path,
        listener_uid: u32,
    ) -> Result<()> {
        tokio::time::timeout(Duration::from_millis(250), async {
            let probe = UnixStream::connect(endpoint).await?;
            ensure!(
                probe.peer_cred()?.uid() == listener_uid,
                "Registration socket was not opened by launchd"
            );
            loop {
                let (accepted, _) = listener.accept().await?;
                let own_probe = accepted.peer_cred().is_ok_and(|peer| {
                    peer.uid() == geteuid().as_raw()
                        && peer.pid() == Some(std::process::id() as libc::pid_t)
                });
                if own_probe {
                    return Ok(());
                }
            }
        })
        .await
        .context("Launchd returned an unexpected socket endpoint")?
    }

    #[cfg(test)]
    #[tokio::test]
    async fn registration_socket_must_reach_the_inherited_listener() -> Result<()> {
        let directory = tempfile::tempdir_in("/tmp")?;
        let endpoint = directory.path().join("endpoint");
        let listener = UnixListener::bind(&endpoint)?;
        let unrelated = UnixListener::bind(directory.path().join("unrelated"))?;
        let uid = geteuid().as_raw();
        prove_registration_socket(&listener, &endpoint, uid).await?;
        assert!(
            prove_registration_socket(&unrelated, &endpoint, uid)
                .await
                .is_err()
        );
        Ok(())
    }

    impl CheckIn {
        pub(super) fn new(listener: UnixListener, identity: InstalledAgentIdentity) -> Self {
            Self {
                listener,
                identity,
                #[cfg(debug_assertions)]
                lose_restart_reply: false,
            }
        }

        pub(super) async fn activate(
            run: &Path,
            catalog: &Path,
            tmux: &Path,
            registration: &OsStr,
        ) -> Result<Self> {
            let registration = Uuid::try_parse_ascii(registration.as_bytes())?;
            ensure!(!registration.is_nil(), "Missing installed registration");
            let (uid, home) = account()?;
            let support = home.join("Library/Application Support").join(BUNDLE_ID);
            ensure!(
                run == support.join("run")
                    && catalog == support.join("catalog")
                    && run.canonicalize()? == run
                    && std::env::current_dir()? == run,
                "Unexpected installed state scope"
            );
            validate_directory(run)?;
            let support_meta = fs::symlink_metadata(&support)?;
            ensure!(
                support_meta.is_dir()
                    && support_meta.uid() == uid
                    && support_meta.mode() & 0o7777 == 0o700
                    && support_meta.dev() == fs::metadata("/System/Volumes/Data")?.dev(),
                "Invalid installed support directory"
            );
            let pid = std::process::id();
            let process = process_identity(pid)?;
            ensure!(
                process.executable.parent() == Some(support.join("helpers").as_path()),
                "Unexpected installed executable"
            );
            let helper = fs::symlink_metadata(&process.executable)?;
            ensure!(
                helper.is_file() && helper.uid() == uid && helper.mode() & 0o777 == 0o500,
                "Invalid staged host helper"
            );
            let tmux_identity = fs::symlink_metadata(tmux)?;
            ensure!(
                tmux.is_absolute() && tmux.canonicalize()? == tmux && tmux_identity.is_file(),
                "Invalid installed tmux executable"
            );
            let name = CString::new(startup_socket_name(registration))?;
            let mut fds = std::ptr::null_mut();
            let mut count = 0usize;
            let status = unsafe { launch_activate_socket(name.as_ptr(), &mut fds, &mut count) };
            if status != 0 {
                return Err(io::Error::from_raw_os_error(status))
                    .context("Installed launchd check-in failed");
            }
            ensure!(!fds.is_null(), "Missing launchd socket descriptors");
            let listeners: Vec<_> = unsafe {
                let listeners = std::slice::from_raw_parts(fds, count)
                    .iter()
                    .map(|&fd| std::os::unix::net::UnixListener::from_raw_fd(fd))
                    .collect();
                libc::free(fds.cast());
                listeners
            };
            ensure!(listeners.len() == 1, "Unexpected launchd socket count");
            let listener = listeners
                .into_iter()
                .next()
                .context("Missing launchd listener")?;
            use std::os::fd::AsRawFd;
            ensure!(
                unsafe { libc::fcntl(listener.as_raw_fd(), libc::F_SETFD, libc::FD_CLOEXEC) } == 0,
                "Could not restrict the launchd listener to the agent"
            );
            let endpoint = startup_socket(run, registration);
            let metadata = fs::symlink_metadata(&endpoint)?;
            ensure!(
                metadata.file_type().is_socket()
                    && metadata.uid() == uid
                    && metadata.mode() & 0o777 == 0o600,
                "Launchd registration socket is not private"
            );
            listener.set_nonblocking(true)?;
            let listener = UnixListener::from_std(listener)?;
            prove_registration_socket(&listener, &endpoint, 0).await?;
            ensure!(
                file_identity(&fs::symlink_metadata(&endpoint)?) == file_identity(&metadata),
                "Launchd registration socket changed during check-in"
            );
            Ok(Self::new(
                listener,
                InstalledAgentIdentity {
                    registration,
                    instance: Uuid::new_v4(),
                    pid,
                    birth: process.birth,
                    support: file_identity(&support_meta),
                    run: file_identity(&fs::symlink_metadata(run)?),
                    helper: file_identity(&helper),
                    tmux: file_identity(&tmux_identity),
                },
            ))
        }

        pub(super) async fn respond(
            &self,
            stream: &mut UnixStream,
            bytes: &[u8],
            registration_socket: bool,
            creations: &Mutex<()>,
            stops: &StopAdmission,
            shutdown: &tokio::sync::Notify,
        ) -> Result<Vec<u8>> {
            use InstalledAgentReply as Reply;
            use InstalledAgentRequest as Command;

            let write = |reply| -> Result<Vec<u8>> {
                let mut frame = serde_json::to_vec(&InstalledAgentMessage { installed: reply })?;
                frame.push(b'\n');
                Ok(frame)
            };
            let recognized = serde_json::from_slice::<InstalledAgentMessage<Command>>(bytes)?;
            let identity = self.identity;
            if !matches!(recognized.installed, Command::Identify {}) {
                return encode_local_observation(&InstalledAgentMessage {
                    installed: Reply::Refused {},
                })
                .map(String::into_bytes);
            }
            let frame = write(Reply::Identity { identity })?;
            tokio::time::timeout(IO_TIMEOUT, stream.write_all(&frame)).await??;
            if registration_socket {
                return Ok(Vec::new());
            }
            let second = read_frame(stream, REQUEST_LIMIT).await;
            let Ok(Some(InstalledAgentMessage {
                installed: Command::Restart { identity: expected },
            })) = second
                .as_deref()
                .map(|bytes| serde_json::from_slice(bytes).ok())
            else {
                return Ok(Vec::new());
            };
            // @invariant: Keep time for the typed reply inside the native client's two-second deadline.
            let started = tokio::time::Instant::now();
            let deadline = started + Duration::from_millis(1500);
            let mut creation_guard = if expected == identity {
                tokio::time::timeout_at(deadline, creations.lock())
                    .await
                    .ok()
                    .filter(|_| tokio::time::Instant::now() < deadline)
            } else {
                None
            };
            let closed_stops = creation_guard.is_some() && stops.close();
            let settled = if closed_stops {
                tokio::time::timeout_at(deadline, stops.active.write())
                    .await
                    .ok()
                    .filter(|_| tokio::time::Instant::now() < deadline)
            } else {
                None
            };
            let restart = settled.is_some();
            let reply = if restart {
                Reply::Restarting { identity }
            } else {
                if closed_stops {
                    stops.closed.store(false, Ordering::Release);
                }
                drop(creation_guard.take());
                Reply::Refused {}
            };
            #[cfg(debug_assertions)]
            let suppress_reply = restart && self.lose_restart_reply;
            #[cfg(not(debug_assertions))]
            let suppress_reply = false;
            if !suppress_reply {
                let frame = write(reply)?;
                let reply_deadline = started + Duration::from_secs(2);
                let _ = tokio::time::timeout_at(reply_deadline, stream.write_all(&frame)).await;
            }
            if restart {
                shutdown.notify_one();
                // @invariant: Hold both guards until agent shutdown cancels this connection.
                std::future::pending::<()>().await;
            }
            Ok(Vec::new())
        }
    }

    pub(super) fn is_request(bytes: &[u8]) -> bool {
        serde_json::from_slice::<InstalledAgentMessage<serde_json::Value>>(bytes).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ProviderProfile, tmux_name};
    use std::os::unix::{ffi::OsStringExt, fs::symlink};
    use uuid::Uuid;
    #[test]
    fn only_one_agent_can_claim_a_private_directory() {
        let dir = tempfile::tempdir_in("/tmp").unwrap();
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
        let first = AgentLock::acquire(dir.path()).unwrap();
        assert!(AgentLock::acquire(dir.path()).is_err());
        drop(first);
        assert!(AgentLock::acquire(dir.path()).is_ok());
        fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o755)).unwrap();
        assert!(validate_directory(dir.path()).is_err());
    }
    #[tokio::test]
    async fn ipc_rejects_oversized_and_unterminated_frames() {
        let mut oversized = &b"123456\n"[..];
        assert!(read_frame(&mut oversized, 4).await.is_err());
        let mut partial = &b"{}"[..];
        assert!(read_frame(&mut partial, 10).await.is_err());
    }

    #[tokio::test]
    async fn w3_provider_readiness() {
        use crate::model::{DesktopSessionRequest, DesktopSessionResponse, ProviderAvailability};

        let temp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let run = temp.path().canonicalize().unwrap();
        let marker = run.join("provider-invoked");
        fixture_program(
            &run.join("claude"),
            &format!("#!/bin/sh\ntouch '{}'\n", marker.display()),
        );
        let catalog = run.join("absent-catalog");
        let guard = Arc::new(AgentLock::acquire(&run).unwrap());
        let lane = start_catalog_worker(
            &guard,
            move || Ok(catalog),
            ServiceProfiles::new(Some(run.as_os_str())),
        );
        let engine = Engine::new("/unused/tmux".into(), run.join("tmux.sock"));
        let creations = Mutex::new(());
        let expected = ProductResponse::DesktopSession {
            response: DesktopSessionResponse::ProviderReadiness {
                claude_code: ProviderAvailability::Ready,
                codex: ProviderAvailability::Missing,
            },
        };
        let request = ProductRequest::DesktopSession {
            request: DesktopSessionRequest::ProviderReadiness {},
        };
        let encoded = serde_json::to_vec(&ProductEnvelope { product: request }).unwrap();
        let reply = dispatch(&encoded, &engine, &creations, Some(&lane))
            .await
            .unwrap();
        let reply: ProductEnvelope<ProductResponse> = serde_json::from_slice(&reply).unwrap();
        assert_eq!(reply.product, expected);

        let invalid = br#"{"product":{"op":"desktop_session","request":{"op":"provider_readiness","path":"/tmp"}}}"#;
        let reply = dispatch(invalid, &engine, &creations, Some(&lane))
            .await
            .unwrap();
        let reply: ProductEnvelope<ProductResponse> = serde_json::from_slice(&reply).unwrap();
        assert_eq!(
            reply.product,
            ProductResponse::Blocked {
                issue: ProductIssue::InvalidRequest
            }
        );
        assert!(!marker.exists());
    }

    #[tokio::test]
    async fn w3_installed_catalog_readiness() {
        installed_catalog_readiness(false).await;
        installed_catalog_readiness(true).await;
    }

    async fn installed_catalog_readiness(schema_drift: bool) {
        let temp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let run = temp.path().canonicalize().unwrap();
        let catalog = run.join("catalog");
        catalog::provision(&catalog).unwrap();
        let mut agent = tokio::spawn(serve_with_catalog_directory(
            run.clone(),
            "/unused/tmux".into(),
            {
                let catalog = catalog.clone();
                move || Ok(catalog)
            },
            ServiceProfiles::new(None),
        ));
        tokio::time::timeout(Duration::from_secs(3), async {
            while !matches!(
                product_request(&run, &ProductRequest::CatalogReadiness {}).await,
                Ok(ProductResponse::Ready {})
            ) {
                if agent.is_finished() {
                    panic!("Catalog readiness agent exited: {:?}", (&mut agent).await);
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let db = catalog.join("catalog.sqlite3");
        let original = fs::read(&db).unwrap();
        let modified = fs::metadata(&db).unwrap().modified().unwrap();
        let provision = fs::read(catalog.join("catalog.provision")).unwrap();
        assert!(
            serde_json::from_slice::<ProductEnvelope<ProductRequest>>(
                br#"{"product":{"op":"catalog_readiness","catalog_dir":"/elsewhere"}}"#
            )
            .is_err()
        );
        assert_eq!(
            product_request(&run, &ProductRequest::CatalogReadiness {})
                .await
                .unwrap(),
            ProductResponse::Ready {}
        );
        assert_eq!(fs::read(&db).unwrap(), original);
        assert_eq!(fs::metadata(&db).unwrap().modified().unwrap(), modified);
        let moved = catalog.join("retained.sqlite3");
        let (blocked, retained) = if schema_drift {
            let inode = fs::metadata(&db).unwrap().ino();
            let writer = rusqlite::Connection::open(&db).unwrap();
            writer
                .execute_batch("ALTER TABLE workspaces ADD COLUMN incompatible TEXT")
                .unwrap();
            writer.close().unwrap();
            assert_eq!(fs::metadata(&db).unwrap().ino(), inode);
            (ProductIssue::CatalogUnsupported, &db)
        } else {
            fs::rename(&db, &moved).unwrap();
            (ProductIssue::CatalogMissing, &moved)
        };
        let before = fs::read(retained).unwrap();
        let modified = fs::metadata(retained).unwrap().modified().unwrap();
        assert_eq!(
            product_request(&run, &ProductRequest::CatalogReadiness {})
                .await
                .unwrap(),
            ProductResponse::Blocked { issue: blocked }
        );
        assert!(matches!(
            request(&run, &Request::Health {}).await.unwrap(),
            Response::Health {
                remote_execution_enabled: false,
                ..
            }
        ));
        assert_eq!(db.exists(), schema_drift);
        assert_eq!(fs::read(retained).unwrap(), before);
        assert_eq!(
            fs::metadata(retained).unwrap().modified().unwrap(),
            modified
        );
        assert_eq!(
            fs::read(catalog.join("catalog.provision")).unwrap(),
            provision
        );
        agent.abort();
        let _ = agent.await;
    }

    #[tokio::test]
    async fn w3_unrecorded_installed_catalog_live_readiness_rejects_in_place_drift() {
        for change in [
            "PRAGMA application_id = 0",
            "PRAGMA user_version = 4",
            "ALTER TABLE workspaces ADD COLUMN incompatible TEXT",
        ] {
            let temp = tempfile::tempdir_in("/tmp").unwrap();
            let root = temp.path().canonicalize().unwrap();
            let catalog = root.join("catalog");
            catalog::provision(&catalog).unwrap();
            let directory = catalog.clone();
            let lane =
                CatalogLane::start_fixture(move || Ok(directory), ServiceProfiles::new(None), None)
                    .await
                    .unwrap();
            let engine = Engine::new("/unused/tmux".into(), root.join("tmux.sock"));
            let creations = Mutex::new(());
            let frame = serde_json::to_vec(&ProductEnvelope {
                product: ProductRequest::CatalogReadiness {},
            })
            .unwrap();
            let readiness = || async {
                let response = dispatch(&frame, &engine, &creations, Some(&lane))
                    .await
                    .unwrap();
                serde_json::from_slice::<ProductEnvelope<ProductResponse>>(&response)
                    .unwrap()
                    .product
            };
            assert_eq!(readiness().await, ProductResponse::Ready {});

            let db = catalog.join("catalog.sqlite3");
            let inode = fs::metadata(&db).unwrap().ino();
            let writer = rusqlite::Connection::open(&db).unwrap();
            writer.execute_batch(change).unwrap();
            writer.close().unwrap();
            assert_eq!(fs::metadata(&db).unwrap().ino(), inode);
            let snapshot = || {
                let mut files = fs::read_dir(&catalog)
                    .unwrap()
                    .map(|entry| {
                        let entry = entry.unwrap();
                        (entry.file_name(), fs::read(entry.path()).unwrap())
                    })
                    .collect::<Vec<_>>();
                files.sort_unstable();
                files
            };
            let before = snapshot();
            let modified = fs::metadata(&db).unwrap().modified().unwrap();
            assert_eq!(
                readiness().await,
                ProductResponse::Blocked {
                    issue: ProductIssue::CatalogUnsupported,
                },
                "{change}"
            );
            assert_eq!(snapshot(), before);
            assert_eq!(fs::metadata(&db).unwrap().modified().unwrap(), modified);
        }
    }

    pub(super) fn fixture_program(path: &Path, script: &str) {
        fs::write(path, script).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    #[tokio::test]
    async fn w1_legacy_provenance_dispatch_checks_cli_preflight_without_mutating_pane() {
        w1_create_tests::w1_legacy_provenance_dispatch_body().await;
    }

    #[tokio::test]
    async fn configured_dispatch_fences_catalog_fault_while_catalog_free_legacy_stops_exactly() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let root = temp.path().canonicalize().unwrap();
        let catalog_dir = root.join("catalog");
        catalog::provision(&catalog_dir).unwrap();
        let lane =
            CatalogLane::start_fixture(move || Ok(catalog_dir), ServiceProfiles::new(None), None)
                .await
                .unwrap();
        let (_master, _slave, tty) = w1_create_tests::observation_pty();
        let tmux = root.join("tmux");
        fixture_program(&tmux, w1_create_tests::TMUX);
        let engine = Engine::new(tmux, root.join("tmux.sock"));
        let runtime_id = Uuid::new_v4();
        let name = tmux_name(Uuid::new_v4(), runtime_id);
        fs::write(root.join("names"), format!("{name}\n")).unwrap();
        fs::write(
            root.join(format!("{name}.pane")),
            format!("$1|@1|%1|{}\n", std::process::id()),
        )
        .unwrap();
        fs::write(root.join(format!("{name}.dead")), "0\n").unwrap();
        fs::write(root.join("tty"), tty).unwrap();

        let creations = Mutex::new(());
        let opening = serde_json::to_vec(&Request::OpenTerminal {
            runtime_id,
            view_id: Uuid::new_v4(),
        })
        .unwrap();
        let opened: Response = serde_json::from_slice(
            &dispatch(&opening, &engine, &creations, Some(&lane))
                .await
                .unwrap(),
        )
        .unwrap();
        let Response::TerminalOpened { status } = opened else {
            panic!("legacy observation failed");
        };
        assert_eq!(status.provider.unwrap().size, status.committed.size);
        assert_eq!(
            fs::read_to_string(root.join("generation-attempts"))
                .unwrap()
                .trim(),
            status.terminal.target.generation.to_string()
        );
        fs::rename(
            root.join("catalog/catalog.sqlite3"),
            root.join("retained.sqlite3"),
        )
        .unwrap();
        fs::write(root.join("trace-mutations"), "").unwrap();
        let stop = serde_json::to_vec(&Request::Stop {
            runtime_id,
            expected_pane_id: "%1".into(),
        })
        .unwrap();
        let denied = dispatch(&stop, &engine, &creations, Some(&lane))
            .await
            .unwrap_err();
        assert!(denied.to_string().contains("CatalogMissing"), "{denied:#}");
        assert!(!root.join("mutation-attempts").exists());
        let stopped: Response =
            serde_json::from_slice(&dispatch(&stop, &engine, &creations, None).await.unwrap())
                .unwrap();
        assert!(
            matches!(stopped, Response::Stopped { runtime_id: stopped } if stopped == runtime_id)
        );
        assert_eq!(
            fs::read_to_string(root.join("stopped")).unwrap(),
            format!("{name}\n")
        );
        assert!(fs::read_to_string(root.join("names")).unwrap().is_empty());
    }

    #[tokio::test]
    async fn configured_diagnostic_dispatch_keeps_retained_tuple_and_frees_slot() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let root = temp.path().canonicalize().unwrap();
        let catalog_dir = root.join("catalog");
        catalog::provision(&catalog_dir).unwrap();
        let lane =
            CatalogLane::start_fixture(move || Ok(catalog_dir), ServiceProfiles::new(None), None)
                .await
                .unwrap();
        let (_master, _slave, tty) = w1_create_tests::observation_pty();
        let tmux = root.join("tmux");
        fixture_program(&tmux, w1_create_tests::TMUX);
        let engine = Engine::new(tmux, root.join("tmux.sock"));
        let (session_id, runtime_id) = (Uuid::new_v4(), Uuid::new_v4());
        let target = tmux_name(session_id, runtime_id);
        let create = |session_id, runtime_id| Request::Create {
            session_id,
            runtime_id,
            cwd: root.clone(),
            argv: vec!["/bin/sh".into(), "-c".into(), "exit".into()],
        };
        let creations = Mutex::new(());
        let send = async |request: Request| -> Result<Response> {
            let json = serde_json::to_vec(&request)?;
            Ok(serde_json::from_slice(
                &dispatch(&json, &engine, &creations, Some(&lane)).await?,
            )?)
        };
        fs::write(root.join("diagnostic-pid"), std::process::id().to_string()).unwrap();
        fs::write(root.join("tty"), tty).unwrap();
        fs::write(root.join("diagnostic-mode"), "hidden").unwrap();
        let mut names = String::new();
        for slot in 1..=15 {
            let name = tmux_name(Uuid::new_v4(), Uuid::new_v4());
            names.push_str(&format!("{name}\n"));
            fs::write(
                root.join(format!("{name}.pane")),
                format!("${slot}|@{slot}|%{slot}|{}\n", std::process::id()),
            )
            .unwrap();
            fs::write(root.join(format!("{name}.dead")), "0\n").unwrap();
        }
        fs::write(root.join("names"), &names).unwrap();
        assert!(send(create(session_id, runtime_id)).await.is_err());
        let mark = lane
            .run(move |db, _| Ok(db.diagnostic(runtime_id, session_id)?.unwrap()))
            .await
            .unwrap();
        assert!(mark.pane.is_none());
        assert_eq!(
            mark.generation.token.to_string(),
            fs::read_to_string(root.join("generation-attempts"))
                .unwrap()
                .trim()
        );
        let (next_session, next_runtime) = (Uuid::new_v4(), Uuid::new_v4());
        let capacity = send(create(next_session, next_runtime)).await.unwrap_err();
        assert!(capacity.to_string().contains("limit is 16"), "{capacity:#}");

        let pane_path = root.join(format!("{target}.pane"));
        assert_eq!(
            fs::read_to_string(&pane_path).unwrap(),
            format!("$99|@99|%99|{}\n", std::process::id())
        );
        fs::write(&pane_path, "$99|@99|%99|\n").unwrap();
        fs::write(root.join(format!("{target}.dead")), "1\n").unwrap();
        fs::write(root.join("names"), format!("{names}{target}\n")).unwrap();
        let stop = send(Request::Stop {
            runtime_id,
            expected_pane_id: "%99".into(),
        })
        .await
        .unwrap();
        assert!(matches!(stop, Response::Stopped { runtime_id: stopped } if stopped == runtime_id));
        assert!(send(create(session_id, runtime_id)).await.is_err());
        let settled = lane
            .run(move |db, _| Ok(db.diagnostic(runtime_id, session_id)?.unwrap()))
            .await
            .unwrap();
        let pane = settled.pane.unwrap();
        assert_eq!(
            (&*pane.session, &*pane.window, &*pane.pane, pane.pid),
            ("$99", "@99", "%99", std::process::id())
        );
        assert_eq!(settled.nonce, mark.nonce);
        fs::remove_file(root.join("diagnostic-mode")).unwrap();
        fs::write(root.join("diagnostic-slot"), "100").unwrap();
        let Response::Created { runtime } = send(create(next_session, next_runtime)).await.unwrap()
        else {
            panic!("exact Stop did not release capacity");
        };
        assert_eq!(runtime.runtime_id, next_runtime);
        assert_eq!(
            fs::read_to_string(root.join("diagnostic-dispatched")).unwrap(),
            format!("{target}\n{}\n", tmux_name(next_session, next_runtime))
        );
    }

    #[tokio::test]
    async fn w1_readiness_private_ipc_preserves_inventory_and_never_launches() {
        let temp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let root = &temp.path().canonicalize().unwrap();
        let catalog_dir = root.join("catalog");
        catalog::provision(&catalog_dir).unwrap();
        let workspace = root.join("Проєкт з пробілами");
        fs::create_dir(&workspace).unwrap();
        let selected = root.join("Вибрана папка");
        symlink(&workspace, &selected).unwrap();
        let denied = root.join("denied");
        fs::create_dir(&denied).unwrap();
        fs::set_permissions(&denied, fs::Permissions::from_mode(0o000)).unwrap();
        let provider_runs = root.join("provider-ran");
        let script = format!("#!/bin/sh\ntouch '{}'\n", provider_runs.display());
        fixture_program(&root.join("claude"), &script);
        fixture_program(&root.join("node"), &script);
        fixture_program(&root.join("codex"), "#!/usr/bin/env node\n");

        let runtime_id = Uuid::new_v4();
        let name = tmux_name(Uuid::new_v4(), runtime_id);
        let tmux = root.join("tmux");
        let tmux_calls = root.join("tmux-calls");
        fixture_program(
            &tmux,
            &format!(
                "#!/bin/sh\nprintf '%s\\n' \"$4\" >> '{}'\ncase \"$4\" in\n  list-sessions) printf '%s\\n' '{name}' ;;\n  list-panes) printf '%s\\t%%1\\t41\\t0\\t100\\t30\\tcodex\\n' '{name}' ;;\n  *) exit 1 ;;\nesac\n",
                tmux_calls.display(),
            ),
        );
        let search = std::env::join_paths([Path::new("."), root]).unwrap();
        w1_create_tests::wait_lock_release(
            &catalog_dir.join("catalog.lock"),
            Duration::from_secs(3),
            || {},
        )
        .await
        .expect("catalog ownership did not release");
        let fixture_catalog = catalog_dir.clone();
        let mut server = tokio::spawn(serve_with_catalog_directory(
            root.to_owned(),
            tmux,
            move || Ok(fixture_catalog),
            ServiceProfiles::new(Some(&search)),
        ));
        tokio::time::timeout(Duration::from_secs(2), async {
            while !root.join("agent.sock").exists() {
                if server.is_finished() {
                    panic!(
                        "fixture agent exited before opening its socket: {:?}",
                        (&mut server).await
                    );
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();

        let register = |locator: &Path| ProductRequest::RegisterWorkspace {
            locator: locator.to_str().unwrap().to_owned(),
        };
        let ProductResponse::WorkspaceRegistered { workspace: display } =
            product_request(root, &register(&selected)).await.unwrap()
        else {
            panic!("registration failed")
        };
        assert_eq!(display.label, "Вибрана папка");
        assert!(!display.workspace_id.is_nil());
        let check = |profile| ProductRequest::WorkspaceReadiness {
            workspace_id: display.workspace_id,
            profile,
        };
        assert_eq!(
            product_request(root, &register(&selected)).await.unwrap(),
            ProductResponse::WorkspaceRegistered {
                workspace: model::WorkspaceDisplay {
                    workspace_id: display.workspace_id,
                    label: display.label
                },
            }
        );
        for profile in [ProviderProfile::ClaudeCode, ProviderProfile::Codex] {
            assert_eq!(
                product_request(root, &check(profile)).await.unwrap(),
                ProductResponse::Ready {}
            );
        }
        let forged = ProductRequest::WorkspaceReadiness {
            workspace_id: Uuid::new_v4(),
            profile: ProviderProfile::Codex,
        };
        assert_eq!(
            product_request(root, &forged).await.unwrap(),
            ProductResponse::Blocked {
                issue: ProductIssue::WorkspaceUnknown
            }
        );
        let malformed = serde_json::json!({"product": { "op": "workspace_readiness", "workspace_id": display.workspace_id, "profile": "shell" }});
        let reply: ProductEnvelope<ProductResponse> = exchange(root, &malformed).await.unwrap();
        assert_eq!(
            reply.product,
            ProductResponse::Blocked {
                issue: ProductIssue::InvalidRequest
            }
        );
        let injected = serde_json::json!({"product": { "op": "workspace_readiness", "workspace_id": display.workspace_id,
            "profile": "codex", "argv": ["anything"] }});
        let reply: ProductEnvelope<ProductResponse> = exchange(root, &injected).await.unwrap();
        assert_eq!(
            reply.product,
            ProductResponse::Blocked {
                issue: ProductIssue::InvalidRequest
            }
        );

        fs::remove_file(root.join("node")).unwrap();
        assert_eq!(
            product_request(root, &check(ProviderProfile::Codex))
                .await
                .unwrap(),
            ProductResponse::Blocked {
                issue: ProductIssue::InterpreterUnavailable
            }
        );
        fs::set_permissions(root.join("claude"), fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(
            product_request(root, &check(ProviderProfile::ClaudeCode))
                .await
                .unwrap(),
            ProductResponse::Blocked {
                issue: ProductIssue::ProviderNotExecutable
            }
        );
        fs::remove_file(root.join("claude")).unwrap();
        assert_eq!(
            product_request(root, &check(ProviderProfile::ClaudeCode))
                .await
                .unwrap(),
            ProductResponse::Blocked {
                issue: ProductIssue::ProviderMissing
            }
        );
        if !geteuid().is_root() {
            assert_eq!(
                product_request(root, &register(&denied)).await.unwrap(),
                ProductResponse::Blocked {
                    issue: ProductIssue::FolderAccessDenied
                }
            );
            fs::set_permissions(&workspace, fs::Permissions::from_mode(0o000)).unwrap();
            assert_eq!(
                product_request(root, &check(ProviderProfile::Codex))
                    .await
                    .unwrap(),
                ProductResponse::Blocked {
                    issue: ProductIssue::FolderAccessDenied
                }
            );
            fs::set_permissions(&workspace, fs::Permissions::from_mode(0o700)).unwrap();
        }
        fs::rename(&workspace, root.join("moved")).unwrap();
        fs::create_dir(&workspace).unwrap();
        assert_eq!(
            product_request(root, &check(ProviderProfile::Codex))
                .await
                .unwrap(),
            ProductResponse::Blocked {
                issue: ProductIssue::WorkspaceChanged
            }
        );
        fs::remove_file(&selected).unwrap();
        symlink(root.join("moved"), &selected).unwrap();
        assert_eq!(
            product_request(root, &check(ProviderProfile::Codex))
                .await
                .unwrap(),
            ProductResponse::Blocked {
                issue: ProductIssue::WorkspaceChanged
            }
        );
        let non_utf8 = root.join(std::ffi::OsString::from_vec(vec![0xff]));
        assert_eq!(
            product_launch::resolve_workspace(&non_utf8),
            Err(ProductIssue::UnsupportedPath)
        );
        assert!(!provider_runs.exists());
        assert!(!tmux_calls.exists());

        fs::rename(
            catalog_dir.join("catalog.sqlite3"),
            catalog_dir.join("retained.sqlite3"),
        )
        .unwrap();
        assert_eq!(
            product_request(root, &check(ProviderProfile::Codex))
                .await
                .unwrap(),
            ProductResponse::Blocked {
                issue: ProductIssue::CatalogMissing
            }
        );
        let Response::Runtimes { runtimes } = request(root, &Request::List {}).await.unwrap()
        else {
            panic!("inventory unavailable")
        };
        assert_eq!(runtimes[0].runtime_id, runtime_id);
        let Response::Error { message } = request(root, &Request::Attach { runtime_id })
            .await
            .unwrap()
        else {
            panic!("faulted catalog admitted a new attachment")
        };
        assert_eq!(
            message,
            "Managed terminal catalog unavailable: CatalogMissing"
        );
        assert_eq!(
            fs::read_to_string(tmux_calls).unwrap(),
            "list-sessions\nlist-panes\nlist-sessions\nlist-panes\n"
        );
        server.abort();
        assert!(server.await.unwrap_err().is_cancelled());
    }
}
