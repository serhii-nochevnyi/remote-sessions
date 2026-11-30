//! Local-only P0 runtime adapter. Network transport is absent; local input requires an exclusive lease.
mod catalog;
pub mod engine;
pub mod model;
pub mod ownership;
pub mod product_launch;
#[cfg(test)]
mod w1_create_tests;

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
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWriteExt, BufReader},
    net::{UnixListener, UnixStream},
    sync::{Mutex, Semaphore},
    task::JoinSet,
};

pub use catalog::{initialize_catalog, product_catalog_directory};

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
        if let Ok(meta) = fs::symlink_metadata(&socket) {
            ensure!(
                meta.file_type().is_socket() && meta.uid() == geteuid().as_raw(),
                "refusing to replace a non-socket agent path"
            );
            fs::remove_file(&socket)?;
        }
        Ok(Self {
            _file: file,
            socket,
        })
    }
}
impl Drop for AgentLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket);
    }
}

async fn read_frame<R: AsyncRead + Unpin>(stream: &mut R, limit: usize) -> Result<Vec<u8>> {
    let mut frame = Vec::new();
    let mut reader = BufReader::new(stream.take((limit + 1) as u64));
    tokio::time::timeout(IO_TIMEOUT, reader.read_until(b'\n', &mut frame))
        .await
        .context("IPC read timeout")??;
    ensure!(
        frame.len() <= limit && frame.last() == Some(&b'\n'),
        "IPC frame is incomplete or exceeds limit"
    );
    Ok(frame)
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
    validate_directory(directory)?;
    let stream = tokio::time::timeout(
        IO_TIMEOUT,
        UnixStream::connect(directory.join("agent.sock")),
    )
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
        let check_in = installed::CheckIn::activate(&directory, &catalog, &tmux, &registration)?;
        let guard = Arc::new(AgentLock::acquire(&directory)?);
        let lane = start_catalog_worker(
            &guard,
            move || product_catalog_directory(&catalog),
            ServiceProfiles::new(service_path.as_deref()),
        );
        return serve_local_with_check_in(
            Engine::new(tmux, directory.join("tmux.sock")),
            guard,
            Some(lane),
            Some(Arc::new(check_in)),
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

#[cfg(all(target_os = "macos", debug_assertions))]
#[doc(hidden)]
pub async fn seed_history_fixture(
    directory: &Path,
    tmux: &Path,
    catalog: &Path,
    workspace: &Path,
    profile: model::ProviderProfile,
) -> Result<(model::Runtime, model::TerminalTarget)> {
    if !catalog.exists() {
        catalog::provision_history_fixture(catalog)
            .map_err(|issue| anyhow::anyhow!("fixture catalog: {issue:?}"))?;
    }
    Engine::new(tmux.to_owned(), directory.join("tmux.sock"))
        .seed_history_fixture(catalog, workspace, profile)
        .await
}

#[cfg(all(target_os = "macos", debug_assertions))]
#[doc(hidden)]
pub async fn serve_history_fixture(
    directory: PathBuf,
    tmux: PathBuf,
    catalog: PathBuf,
    original_scope: Option<PathBuf>,
    original: bool,
) -> Result<()> {
    if !catalog.exists() {
        ensure!(!original, "Original host requires a populated v3 fixture");
        catalog::provision(&catalog)
            .map_err(|issue| anyhow::anyhow!("fixture catalog: {issue:?}"))?;
    }
    let guard = Arc::new(AgentLock::acquire(&directory)?);
    let lane = CatalogLane::start_with(
        catalog_directory_with_guard(Arc::clone(&guard), move || Ok(catalog)),
        ServiceProfiles::new(None),
        move |dir| {
            catalog::Catalog::open_version(dir, if original { 3 } else { catalog::SCHEMA_VERSION })
        },
        || {},
    );
    let mut engine = Engine::new(tmux, directory.join("tmux.sock"));
    engine.history_fixture = original_scope;
    serve_local(engine, guard, Some(lane)).await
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

async fn dispatch(
    bytes: &[u8],
    engine: &Engine,
    creations: &Mutex<()>,
    catalog: Option<&CatalogLane>,
) -> Result<Vec<u8>> {
    let envelope = serde_json::from_slice::<serde_json::Value>(bytes)?;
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
        let request = serde_json::from_slice(bytes)?;
        let reply = w1_history::dispatch(engine, request, catalog).await;
        return Ok(serde_json::to_vec(&reply)?);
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
                        reply: engine.desktop_session(lane, request).await,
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
    )
    .await
}

async fn serve_local_with_check_in(
    engine: Engine,
    guard: Arc<AgentLock>,
    catalog: Option<CatalogLane>,
    #[cfg(target_os = "macos")] check_in: Option<Arc<installed::CheckIn>>,
) -> Result<()> {
    let listener = UnixListener::bind(&guard.socket)?;
    fs::set_permissions(&guard.socket, fs::Permissions::from_mode(0o600))?;
    let engine = Arc::new(engine);
    let creations = Arc::new(Mutex::new(()));
    let permits = Arc::new(Semaphore::new(16));
    let mut jobs = JoinSet::new();
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    let shutdown = Arc::new(tokio::sync::Notify::new());
    eprintln!("local runtime spike listening; remote execution disabled");
    loop {
        tokio::select! {
            _ = term.recv() => break,
            _ = tokio::signal::ctrl_c() => break,
            _ = shutdown.notified() => break,
            Some(_) = jobs.join_next(), if !jobs.is_empty() => {},
            accepted = accept_local(
                &listener,
                #[cfg(target_os = "macos")]
                check_in.as_deref(),
            ) => {
                let (mut stream, _registration_socket) = accepted?;
                if !stream.peer_cred().is_ok_and(|peer| peer.uid() == geteuid().as_raw()) { continue; }
                let Ok(permit) = permits.clone().try_acquire_owned() else { continue; };
                let engine = engine.clone();
                let creations = creations.clone();
                let catalog = catalog.clone();
                #[cfg(target_os = "macos")]
                let check_in = check_in.clone();
                #[cfg(target_os = "macos")]
                let shutdown = shutdown.clone();
                jobs.spawn(async move {
                    let _permit = permit;
                    let result: Result<Vec<u8>> = async {
                        let bytes = read_frame(&mut stream, REQUEST_LIMIT).await?;
                        #[cfg(target_os = "macos")]
                        if let Some(check_in) = check_in
                            && (_registration_socket || installed::is_request(&bytes))
                        {
                            return check_in
                                .respond(&mut stream, &bytes, _registration_socket, &creations, &shutdown)
                                .await;
                        }
                        dispatch(&bytes, &engine, &creations, catalog.as_ref()).await
                    }.await;
                    if result.as_ref().is_ok_and(Vec::is_empty) {
                        return;
                    }
                    let response = result.or_else(|error| serde_json::to_vec(&Response::Error { message: error.to_string() }));
                    if let Ok(mut bytes) = response && bytes.len() < RESPONSE_LIMIT {
                        bytes.push(b'\n');
                        let _ = tokio::time::timeout(IO_TIMEOUT, stream.write_all(&bytes)).await;
                    }
                });
            }
        }
    }
    jobs.abort_all();
    while jobs.join_next().await.is_some() {}
    // Deliberately no tmux/session stop: the separate service owns all runtimes.
    drop(listener);
    drop(catalog);
    drop(guard);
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
pub mod w1_history {
    use super::*;
    use crate::{
        catalog::{ExitEvidence, Operation, history_workspace, w1_history_snapshot},
        installed::{
            account, agent_connection, exchange_on_connection, file_identity, nofollow_options,
            process_identity, process_working_directory,
        },
        model::{
            HistoryObservation, HistoryOrigin, HistoryOwnerObservation, HistoryRow,
            LocalFileIdentity, Runtime, TerminalTarget,
        },
    };
    use anyhow::bail;
    use serde::Deserialize;
    use std::io::Read;
    use tokio::time::timeout;
    use uuid::Uuid;

    const MANIFEST_LIMIT: u64 = 65_536;
    const PROBE_TIMEOUT: Duration = Duration::from_millis(2200);

    #[derive(Deserialize)]
    struct SourceRecord {
        id: String,
        fixture: bool,
        state_dir: PathBuf,
        catalog_dir: PathBuf,
        tmux: PathBuf,
        targets: Vec<String>,
        startup_argv: JobArguments,
        catalog_provision_argv: Vec<PathBuf>,
        catalog_startup: String,
        state_identity: [u64; 2],
        catalog_identity: [u64; 2],
    }

    #[derive(Serialize, Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    struct JobArguments {
        tmux: Vec<PathBuf>,
        agent: Vec<PathBuf>,
    }

    #[derive(Serialize, Deserialize, PartialEq, Eq)]
    #[serde(deny_unknown_fields)]
    struct SourcePin {
        id: String,
        record: PathBuf,
        record_file: LocalFileIdentity,
        catalog: [LocalFileIdentity; 3],
        provision: Uuid,
        state: LocalFileIdentity,
        agent_socket: LocalFileIdentity,
        tmux_socket: LocalFileIdentity,
        helper: LocalFileIdentity,
        tmux: LocalFileIdentity,
        tmux_binary: PathBuf,
        agent_job: LocalFileIdentity,
        tmux_job: LocalFileIdentity,
        agent_pid: u32,
        agent_birth: u64,
        tmux_pid: u32,
        tmux_birth: u64,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    struct Reference {
        source: SourcePin,
        key: Uuid,
        evidence: ExitEvidence,
        target: TerminalTarget,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub struct Route {
        reference: Reference,
        #[cfg(debug_assertions)]
        fixture: Option<PathBuf>,
    }

    impl Route {
        pub fn directory(&self) -> PathBuf {
            let root = Path::new("/private/tmp");
            #[cfg(debug_assertions)]
            let root = self.fixture.as_deref().unwrap_or(root);
            root.join(format!("rs-w1-{}", self.reference.source.id))
        }

        pub fn tmux(&self) -> &Path {
            &self.reference.source.tmux_binary
        }

        pub fn target(&self) -> &TerminalTarget {
            &self.reference.target
        }

        pub async fn open_terminal(&self, view_id: Uuid) -> Result<Response> {
            self.terminal_request(&Request::OpenTerminal {
                runtime_id: self.target().runtime_id,
                view_id,
            })
            .await
        }

        pub async fn terminal_request(&self, request: &Request) -> Result<Response> {
            let mut stream = timeout(PROBE_TIMEOUT, self.connection()).await??;
            timeout(PROBE_TIMEOUT, exchange_on_connection(&mut stream, request)).await?
        }

        pub async fn check_peer(&self) -> Result<()> {
            timeout(PROBE_TIMEOUT, self.connection()).await??;
            Ok(())
        }

        async fn connection(&self) -> Result<UnixStream> {
            let source = source_record(
                &self.reference.source.record,
                #[cfg(debug_assertions)]
                self.fixture.as_deref(),
            )?;
            let pin = &self.reference.source;
            source.check_files(pin)?;
            ensure!(
                crate::catalog::installed_catalog_identity(&source.catalog)?
                    == (pin.catalog, pin.provision),
                "W1 catalog identity changed"
            );
            let tmux = UnixStream::connect(source.state.join("tmux.sock")).await?;
            verify_process(
                &tmux,
                source.uid,
                &source.tmux,
                Some((pin.tmux_pid, pin.tmux_birth)),
            )?;
            drop(tmux);
            let stream = agent_connection(&source.state).await?;
            verify_process(
                &stream,
                source.uid,
                &source.helper,
                Some((pin.agent_pid, pin.agent_birth)),
            )?;
            source.check_files(pin)?;
            Ok(stream)
        }
    }

    struct Source {
        record: PathBuf,
        record_identity: LocalFileIdentity,
        uid: u32,
        id: String,
        state: PathBuf,
        catalog: PathBuf,
        tmux: PathBuf,
        state_identity: LocalFileIdentity,
        catalog_identity: LocalFileIdentity,
        jobs: JobArguments,
        helper: PathBuf,
        #[cfg(debug_assertions)]
        fixture: bool,
        targets: Vec<String>,
    }

    fn private(path: &Path, uid: u32, mode: u32) -> Result<fs::Metadata> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.uid() == uid && meta.mode() & 0o7777 == mode,
            "Unsafe W1 path"
        );
        Ok(meta)
    }

    fn read_manifest(path: &Path, uid: u32) -> Result<(SourceRecord, LocalFileIdentity)> {
        ensure!(
            path.is_absolute() && path.canonicalize()? == path,
            "Invalid W1 source record path"
        );
        let expected = private(path, uid, 0o600)?;
        ensure!(
            expected.is_file() && expected.nlink() == 1,
            "Invalid W1 source record"
        );
        let file = nofollow_options().read(true).open(path)?;
        let meta = file.metadata()?;
        ensure!(
            file_identity(&meta) == file_identity(&expected)
                && meta.uid() == uid
                && meta.mode() & 0o7777 == 0o600
                && meta.nlink() == 1,
            "W1 source record changed"
        );
        let mut bytes = Vec::new();
        file.take(MANIFEST_LIMIT + 1).read_to_end(&mut bytes)?;
        ensure!(
            bytes.len() as u64 <= MANIFEST_LIMIT,
            "W1 source record too large"
        );
        Ok((serde_json::from_slice(&bytes)?, file_identity(&meta)))
    }

    fn source_record(
        path: &Path,
        #[cfg(debug_assertions)] fixture: Option<&Path>,
    ) -> Result<Source> {
        let (uid, home) = account()?;
        let (record, record_identity) = read_manifest(path, uid)?;
        ensure!(
            !record.fixture
                && record.id.len() == 12
                && record
                    .id
                    .bytes()
                    .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)),
            "Invalid W1 ID"
        );
        let label = format!("dev.remotesessions.w1.{}", record.id);
        let root = Path::new("/private/tmp");
        let support = home.join("Library/Application Support");
        #[cfg(debug_assertions)]
        let (root, support) = fixture.map_or((root, support), |root| (root, root.to_owned()));
        let state = root.join(format!("rs-w1-{}", record.id));
        let catalog = support.join(&label);
        #[cfg(debug_assertions)]
        let catalog = if fixture.is_some() {
            catalog
        } else {
            product_catalog_directory(&catalog)?
        };
        #[cfg(not(debug_assertions))]
        let catalog = product_catalog_directory(&catalog)?;
        let helper = state.join("host-agent");
        #[cfg(debug_assertions)]
        let helper = if fixture.is_some() {
            std::env::current_exe()?.canonicalize()?
        } else {
            helper
        };
        let targets: Vec<_> = ["tmux", "agent"]
            .map(|job| format!("gui/{uid}/{label}.{job}"))
            .into();
        let jobs = JobArguments {
            tmux: vec![
                record.tmux.clone(),
                "-D".into(),
                "-S".into(),
                state.join("tmux.sock"),
                "-f".into(),
                state.join("tmux.conf"),
            ],
            agent: vec![
                state.join("host-agent"),
                "--state-dir".into(),
                state.clone(),
                "--tmux".into(),
                record.tmux.clone(),
                "--catalog-dir".into(),
                catalog.clone(),
                "serve".into(),
            ],
        };
        ensure!(
            record.state_dir == state
                && record.catalog_dir == catalog
                && record.targets == targets
                && record.startup_argv == jobs
                && record.catalog_provision_argv
                    == [
                        state.join("host-agent"),
                        "--catalog-dir".into(),
                        catalog.clone(),
                        "catalog-init".into()
                    ]
                && record.catalog_startup.starts_with("local catalog ready (")
                && record.tmux.is_absolute()
                && !record.tmux.starts_with(&state),
            "Invalid W1 job scope"
        );
        let directory = |path: &Path, [device, inode]: [u64; 2]| -> Result<_> {
            let meta = private(path, uid, 0o700)?;
            let expected = LocalFileIdentity { device, inode };
            ensure!(
                meta.is_dir() && path.canonicalize()? == path && file_identity(&meta) == expected,
                "W1 directory changed"
            );
            Ok(expected)
        };
        Ok(Source {
            record: path.into(),
            record_identity,
            uid,
            id: record.id,
            state_identity: directory(&state, record.state_identity)?,
            catalog_identity: directory(&catalog, record.catalog_identity)?,
            state,
            catalog,
            tmux: record.tmux.canonicalize()?,
            jobs,
            targets,
            helper,
            #[cfg(debug_assertions)]
            fixture: fixture.is_some(),
        })
    }

    fn socket(path: &Path, uid: u32, modes: &[u32]) -> Result<LocalFileIdentity> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.uid() == uid
                && meta.file_type().is_socket()
                && modes.contains(&(meta.mode() & 0o7777)),
            "Invalid W1 socket"
        );
        Ok(file_identity(&meta))
    }

    fn executable(path: &Path, uid: u32, staged: bool) -> Result<LocalFileIdentity> {
        let meta = fs::symlink_metadata(path)?;
        ensure!(
            meta.is_file()
                && (meta.uid() == uid || (!staged && meta.uid() == 0))
                && meta.mode() & 0o7022 == 0
                && meta.mode() & 0o100 != 0
                && (!staged || meta.nlink() == 1),
            "Invalid W1 executable"
        );
        Ok(file_identity(&meta))
    }

    fn job_file(path: &Path, uid: u32) -> Result<LocalFileIdentity> {
        let meta = private(path, uid, 0o600)?;
        ensure!(
            meta.is_file() && meta.nlink() == 1 && meta.len() <= MANIFEST_LIMIT,
            "Invalid W1 job definition"
        );
        Ok(file_identity(&meta))
    }

    fn verify_process(
        stream: &UnixStream,
        uid: u32,
        executable: &Path,
        expected: Option<(u32, u64)>,
    ) -> Result<(u32, u64)> {
        let cred = stream.peer_cred()?;
        let pid = cred
            .pid()
            .and_then(|pid| u32::try_from(pid).ok())
            .filter(|pid| *pid > 0)
            .context("Missing W1 peer PID")?;
        ensure!(cred.uid() == uid, "Unexpected W1 peer UID");
        let process = process_identity(pid)?;
        ensure!(
            process.executable == executable
                && expected.is_none_or(|pin| pin == (pid, process.birth)),
            "W1 peer identity changed"
        );
        Ok((pid, process.birth))
    }

    impl Source {
        fn check_files(&self, pin: &SourcePin) -> Result<()> {
            ensure!(
                self.id == pin.id
                    && self.record_identity == pin.record_file
                    && self.state_identity == pin.state
                    && self.catalog_identity == pin.catalog[0]
                    && self.tmux == pin.tmux_binary
                    && socket(&self.state.join("agent.sock"), self.uid, &[0o600])?
                        == pin.agent_socket
                    && socket(&self.state.join("tmux.sock"), self.uid, &[0o600, 0o700])?
                        == pin.tmux_socket
                    && executable(&self.helper, self.uid, true)? == pin.helper
                    && executable(&self.tmux, self.uid, false)? == pin.tmux
                    && job_file(&self.state.join("agent.plist"), self.uid)? == pin.agent_job
                    && job_file(&self.state.join("tmux.plist"), self.uid)? == pin.tmux_job,
                "W1 source identity changed"
            );
            Ok(())
        }

        async fn sample(
            &self,
            expected: Option<&SourcePin>,
        ) -> Result<(SourcePin, Vec<Runtime>, Vec<Operation>)> {
            if let Some(expected) = expected {
                self.check_files(expected)?;
            }
            let agent_socket = socket(&self.state.join("agent.sock"), self.uid, &[0o600])?;
            let tmux_socket = socket(&self.state.join("tmux.sock"), self.uid, &[0o600, 0o700])?;
            let helper = &self.helper;
            let helper_file = executable(helper, self.uid, true)?;
            let tmux_file = executable(&self.tmux, self.uid, false)?;
            let agent_job = job_file(&self.state.join("agent.plist"), self.uid)?;
            let tmux_job = job_file(&self.state.join("tmux.plist"), self.uid)?;
            let mut health = agent_connection(&self.state)
                .await
                .context("W1 health connection")?;
            let mut list = agent_connection(&self.state)
                .await
                .context("W1 inventory connection")?;
            let agent = verify_process(
                &health,
                self.uid,
                helper,
                expected.map(|pin| (pin.agent_pid, pin.agent_birth)),
            )
            .context("W1 health peer identity")?;
            verify_process(&list, self.uid, helper, Some(agent))
                .context("W1 inventory peer identity")?;
            #[cfg(debug_assertions)]
            let check_cwd = !self.fixture;
            #[cfg(not(debug_assertions))]
            let check_cwd = true;
            if check_cwd {
                ensure!(
                    process_working_directory(agent.0)? == self.state_identity,
                    "W1 agent scope changed"
                );
            }
            let tmux = UnixStream::connect(self.state.join("tmux.sock"))
                .await
                .context("W1 tmux peer connection")?;
            let server = verify_process(
                &tmux,
                self.uid,
                &self.tmux,
                expected.map(|pin| (pin.tmux_pid, pin.tmux_birth)),
            )
            .context("W1 tmux peer identity")?;
            drop(tmux);
            let response: Response = exchange_on_connection(&mut health, &Request::Health {})
                .await
                .context("W1 health request")?;
            ensure!(
                matches!(response, Response::Health { agent_pid, remote_execution_enabled: false } if agent_pid == agent.0),
                "W1 health peer mismatch"
            );
            let response: Response = exchange_on_connection(&mut list, &Request::List {})
                .await
                .context("W1 inventory request")?;
            let Response::Runtimes { runtimes } = response else {
                bail!("W1 inventory unavailable");
            };
            ensure!(runtimes.len() <= 16, "W1 inventory exceeds managed limit");
            let ids: Vec<_> = runtimes.iter().map(|runtime| runtime.runtime_id).collect();
            let directory = self.catalog.clone();
            let ((catalog, provision), operations) =
                tokio::task::spawn_blocking(move || w1_history_snapshot(&directory, &ids))
                    .await
                    .context("W1 catalog snapshot task")?
                    .context("W1 catalog snapshot")?;
            let pin = SourcePin {
                id: self.id.clone(),
                record: self.record.clone(),
                record_file: self.record_identity,
                catalog,
                provision,
                state: self.state_identity,
                agent_socket,
                tmux_socket,
                helper: helper_file,
                tmux: tmux_file,
                tmux_binary: self.tmux.clone(),
                agent_job,
                tmux_job,
                agent_pid: agent.0,
                agent_birth: agent.1,
                tmux_pid: server.0,
                tmux_birth: server.1,
            };
            self.check_files(&pin)?;
            ensure!(
                expected.is_none_or(|expected| expected == &pin),
                "W1 source changed"
            );
            let final_peer = agent_connection(&self.state)
                .await
                .context("W1 final agent connection")?;
            verify_process(&final_peer, self.uid, helper, Some(agent))
                .context("W1 final agent peer identity")?;
            Ok((pin, runtimes, operations))
        }

        async fn check_jobs(&self, pin: &SourcePin) -> Result<()> {
            #[cfg(debug_assertions)]
            if self.fixture {
                return self.check_files(pin);
            }
            for (index, name, arguments, pid) in [
                (0, "tmux", &self.jobs.tmux, pin.tmux_pid),
                (1, "agent", &self.jobs.agent, pin.agent_pid),
            ] {
                let target = &self.targets[index];
                let output = tokio::process::Command::new("/bin/launchctl")
                    .kill_on_drop(true)
                    .args(["print", target])
                    .output()
                    .await?;
                ensure!(
                    output.status.success()
                        && output.stderr.is_empty()
                        && output.stdout.len() <= 65_536,
                    "W1 job unavailable"
                );
                let plist = self.state.join(format!("{name}.plist"));
                let text = std::str::from_utf8(&output.stdout)?;
                check_loaded_job(text, target, &plist, &self.state, arguments, pid)?;
            }
            self.check_files(pin)
        }
    }

    fn check_loaded_job(
        text: &str,
        target: &str,
        plist: &Path,
        directory: &Path,
        arguments: &[PathBuf],
        pid: u32,
    ) -> Result<()> {
        let mut lines = text.trim_end().lines();
        ensure!(
            lines.next() == Some(&format!("{target} = {{")) && lines.next_back() == Some("}"),
            "Unexpected W1 launch domain"
        );
        let first = lines
            .clone()
            .next()
            .context("W1 job definition is missing")?;
        let indent = &first[..first.len() - first.trim_start_matches([' ', '\t']).len()];
        ensure!(!indent.is_empty(), "Missing W1 job scope");
        let top = lines
            .clone()
            .filter_map(|line| line.strip_prefix(indent))
            .filter(|line| !line.starts_with([' ', '\t']));
        for (key, expected) in [
            ("path = ", plist.display().to_string()),
            ("program = ", arguments[0].display().to_string()),
            ("working directory = ", directory.display().to_string()),
            ("pid = ", pid.to_string()),
        ] {
            ensure!(
                top.clone()
                    .filter_map(|line| line.strip_prefix(key))
                    .eq([expected.as_str()]),
                "W1 loaded job scope changed"
            );
        }
        ensure!(
            top.clone().filter(|line| *line == "arguments = {").count() == 1,
            "Missing W1 job argv"
        );
        let start = format!("{indent}arguments = {{");
        let end = format!("{indent}}}");
        let mut block = lines.skip_while(|line| *line != start).skip(1);
        for path in arguments {
            let line = block.next().context("Missing W1 job argument")?;
            let value = line
                .strip_prefix(indent)
                .context("Invalid W1 job argument")?;
            ensure!(
                value.starts_with([' ', '\t'])
                    && Path::new(value.trim_start_matches([' ', '\t'])) == path,
                "W1 loaded job argument changed"
            );
        }
        ensure!(block.next() == Some(&end), "Unexpected W1 job arguments");
        Ok(())
    }

    async fn corroborate(
        source: &Source,
        pin: &SourcePin,
        runtime: &Runtime,
        operation: &Operation,
    ) -> Result<Option<TerminalTarget>> {
        let evidence = operation
            .exit_evidence()
            .context("W1 operation is unsettled")?;
        ensure!(
            (runtime.session_id, runtime.runtime_id)
                == (operation.session_id, operation.runtime_id)
                && runtime.operation_id == Some(operation.id)
                && runtime.workspace_id == Some(operation.workspace_id)
                && runtime.tmux_name == operation.target
                && runtime.pane_id == evidence.pane.pane
                && (runtime.pane_pid == Some(evidence.pane.pid)
                    || (runtime.exited && runtime.pane_pid.is_none()))
                && operation.generation.pid == pin.tmux_pid,
            "W1 inventory does not match the settled operation"
        );
        let engine = Engine::new(source.tmux.clone(), source.state.join("tmux.sock"));
        let terminal = engine
            .w1_history_terminal(operation, runtime.exited)
            .await
            .context("W1 terminal custody proof")?;
        source.check_files(pin)?;
        Ok(terminal)
    }

    pub(super) enum Observation {
        Running {
            owner: HistoryOwnerObservation,
            route: Box<Route>,
        },
        Exited,
    }

    pub(super) async fn observe(
        _engine: &Engine,
        row: &HistoryRow,
        pin: &str,
    ) -> Result<Observation> {
        let reference: Reference = serde_json::from_str(pin)?;
        let source = source_record(
            &reference.source.record,
            #[cfg(debug_assertions)]
            _engine.history_fixture.as_deref(),
        )?;
        let (_, runtimes, operations) = source.sample(Some(&reference.source)).await?;
        let operation = operations
            .iter()
            .find(|op| {
                op.key == reference.key
                    && op.session_id == row.session_id
                    && Some(op.runtime_id) == row.runtime_id
                    && Some(op.id) == row.operation_id
                    && Some(op.workspace_id) == row.workspace_id
            })
            .context("W1 operation changed")?;
        ensure!(
            operation.exit_evidence().as_ref() == Some(&reference.evidence),
            "W1 operation pin changed"
        );
        let mut runtime = runtimes
            .into_iter()
            .find(|runtime| runtime.runtime_id == operation.runtime_id)
            .context("W1 runtime unavailable")?;
        let Some(target) = corroborate(&source, &reference.source, &runtime, operation).await?
        else {
            return Ok(Observation::Exited);
        };
        ensure!(target == reference.target, "W1 target changed");
        runtime.command = operation.profile.executable_name().into();
        runtime.tmux_name.clear();
        let owner = HistoryOwnerObservation {
            agent_pid: reference.source.agent_pid,
            runtime,
        };
        let route = Box::new(Route {
            reference,
            #[cfg(debug_assertions)]
            fixture: _engine.history_fixture.clone(),
        });
        Ok(Observation::Running { owner, route })
    }

    async fn enroll(_engine: &Engine, catalog: &CatalogLane, path: &Path) -> Result<usize> {
        let source = source_record(
            path,
            #[cfg(debug_assertions)]
            _engine.history_fixture.as_deref(),
        )?;
        let (pin, runtimes, operations) = source.sample(None).await?;
        source.check_jobs(&pin).await?;
        let mut references = Vec::new();
        for operation in operations {
            let Some(runtime) = runtimes
                .iter()
                .find(|runtime| runtime.runtime_id == operation.runtime_id)
            else {
                continue;
            };
            let Ok(Some(target)) = corroborate(&source, &pin, runtime, &operation).await else {
                continue;
            };
            let row = HistoryRow {
                session_id: operation.session_id,
                runtime_id: Some(operation.runtime_id),
                workspace_id: Some(operation.workspace_id),
                workspace_label: history_workspace(&operation.locator),
                provider: Some(operation.profile),
                display_name: None,
                title_revision: 0,
                origin: HistoryOrigin::EnrolledW1,
                observation: HistoryObservation::Unavailable,
                operation_id: Some(operation.id),
                original_owner: None,
                can_stop: false,
                unresolved_stop: None,
            };
            let reference = serde_json::json!({
                "source": &pin, "key": operation.key, "evidence": operation.exit_evidence(), "target": target,
            });
            references.push((row, serde_json::to_string(&reference)?));
        }
        ensure!(!references.is_empty(), "No verified W1 Sessions");
        let result = catalog
            .run(move |db, _| {
                let mut count = 0;
                for (row, reference) in references {
                    if db.save_history_reference(&row, &reference)? {
                        count += 1;
                    }
                }
                Ok(count)
            })
            .await
            .map_err(|issue| anyhow::anyhow!("W1 history store unavailable ({issue:?})"))?;
        ensure!(
            result > 0,
            "W1 source or Session identity conflicts with history"
        );
        Ok(result)
    }

    #[derive(Serialize, Deserialize)]
    #[serde(deny_unknown_fields)]
    pub(super) struct Message {
        w1_history: NativeRequest,
    }

    #[derive(Serialize, Deserialize)]
    #[serde(tag = "op", rename_all = "snake_case", deny_unknown_fields)]
    enum NativeRequest {
        Enroll { record: PathBuf },
        Route { session_id: Uuid, runtime_id: Uuid },
    }

    #[derive(Serialize, Deserialize)]
    #[serde(tag = "result", rename_all = "snake_case", deny_unknown_fields)]
    pub(super) enum NativeReply {
        Enrolled { count: usize },
        Route { route: Box<Route> },
        Unavailable {},
    }

    pub(super) async fn dispatch(
        engine: &Engine,
        message: Message,
        catalog: Option<&CatalogLane>,
    ) -> NativeReply {
        let Some(catalog) = catalog else {
            return NativeReply::Unavailable {};
        };
        let result = timeout(PROBE_TIMEOUT, async {
            match message.w1_history {
                NativeRequest::Enroll { record } => enroll(engine, catalog, &record)
                    .await
                    .map(|count| NativeReply::Enrolled { count }),
                NativeRequest::Route {
                    session_id,
                    runtime_id,
                } => {
                    let record = catalog
                        .run(move |db, _| db.legacy_history(session_id))
                        .await
                        .map_err(|_| anyhow::anyhow!("W1 history unavailable"))?
                        .context("W1 Session is not enrolled")?;
                    ensure!(
                        record.row.origin == HistoryOrigin::EnrolledW1
                            && record.row.runtime_id == Some(runtime_id),
                        "W1 history identity changed"
                    );
                    match observe(
                        engine,
                        &record.row,
                        record.pin.as_deref().context("Missing W1 route")?,
                    )
                    .await?
                    {
                        Observation::Running { route, .. } => Ok(NativeReply::Route { route }),
                        Observation::Exited => bail!("Original W1 runtime exited"),
                    }
                }
            }
        })
        .await;
        result
            .ok()
            .and_then(Result::ok)
            .unwrap_or(NativeReply::Unavailable {})
    }

    #[cfg(debug_assertions)]
    #[doc(hidden)]
    pub mod fixture {
        use super::*;
        use std::os::unix::fs::DirBuilderExt;
        use tokio::task::JoinHandle;

        pub struct Tmux {
            pub directory: PathBuf,
            pub binary: PathBuf,
        }

        impl Tmux {
            pub fn start(directory: PathBuf) -> Result<Self> {
                fs::DirBuilder::new().mode(0o700).create(&directory)?;
                let binary = find_executable("tmux")
                    .context("Fixture requires tmux 3.8")?
                    .canonicalize()?;
                let config = directory.join("tmux.conf");
                fs::write(&config, include_bytes!("../../../config/tmux.conf"))?;
                let tmux = Self { directory, binary };
                tmux.run(&[
                    "-f",
                    config.to_str().unwrap(),
                    "new-session",
                    "-d",
                    "-s",
                    "canary",
                    "--",
                    "/bin/sleep",
                    "120",
                ])?;
                fs::set_permissions(
                    tmux.directory.join("tmux.sock"),
                    fs::Permissions::from_mode(0o600),
                )?;
                ensure!(
                    tmux.run(&["display-message", "-p", "#{version}"])?.trim() == "3.8",
                    "Fixture requires tmux 3.8"
                );
                Ok(tmux)
            }

            pub fn run(&self, args: &[&str]) -> Result<String> {
                let output = std::process::Command::new(&self.binary)
                    .arg("-S")
                    .arg(self.directory.join("tmux.sock"))
                    .args(args)
                    .env_remove("TMUX")
                    .output()?;
                ensure!(
                    output.status.success(),
                    "fixture tmux failed: {}",
                    String::from_utf8_lossy(&output.stderr)
                );
                Ok(String::from_utf8(output.stdout)?)
            }

            pub async fn serve(
                &self,
                catalog: PathBuf,
                scope: Option<PathBuf>,
                original: bool,
            ) -> Result<Agent> {
                let job = tokio::spawn(serve_history_fixture(
                    self.directory.clone(),
                    self.binary.clone(),
                    catalog,
                    scope,
                    original,
                ));
                let mut agent = Agent {
                    job,
                    socket: self.directory.join("agent.sock"),
                };
                timeout(Duration::from_secs(3), async {
                    loop {
                        if agent.job.is_finished() {
                            return match (&mut agent.job).await {
                                Ok(Err(error)) => Err(error).context("fixture host startup failed"),
                                Err(error) => Err(error).context("fixture host task failed"),
                                Ok(Ok(())) => bail!("fixture host exited before startup"),
                            };
                        }
                        if matches!(
                            request(&self.directory, &Request::Health {}).await,
                            Ok(Response::Health { .. })
                        ) {
                            return Ok(());
                        }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await??;
                Ok(agent)
            }
        }

        impl Drop for Tmux {
            fn drop(&mut self) {
                let _ = self.run(&["kill-server"]);
            }
        }

        pub struct Agent {
            job: JoinHandle<Result<()>>,
            socket: PathBuf,
        }

        impl Agent {
            pub async fn stop(mut self) {
                self.job.abort();
                let _ = (&mut self.job).await;
                timeout(Duration::from_secs(3), async {
                    while self.socket.exists() {
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                })
                .await
                .expect("Fixture host did not release its socket");
            }
        }

        impl Drop for Agent {
            fn drop(&mut self) {
                self.job.abort();
            }
        }

        pub fn source(tmx: &Tmux, root: &Path, catalog: &Path, id: &str) -> Result<PathBuf> {
            let (uid, _) = account()?;
            let label = format!("dev.remotesessions.w1.{id}");
            let state = &tmx.directory;
            let st = file_identity(&state.metadata()?);
            let db = file_identity(&catalog.metadata()?);
            let jobs = JobArguments {
                tmux: vec![
                    tmx.binary.clone(),
                    "-D".into(),
                    "-S".into(),
                    state.join("tmux.sock"),
                    "-f".into(),
                    state.join("tmux.conf"),
                ],
                agent: vec![
                    state.join("host-agent"),
                    "--state-dir".into(),
                    state.clone(),
                    "--tmux".into(),
                    tmx.binary.clone(),
                    "--catalog-dir".into(),
                    catalog.into(),
                    "serve".into(),
                ],
            };
            let provision: [PathBuf; 4] = [
                state.join("host-agent"),
                "--catalog-dir".into(),
                catalog.into(),
                "catalog-init".into(),
            ];
            let manifest = serde_json::json!({
                "id": id, "fixture": false, "state_dir": state, "catalog_dir": catalog, "tmux": tmx.binary,
                "targets": [format!("gui/{uid}/{label}.tmux"), format!("gui/{uid}/{label}.agent")],
                "startup_argv": jobs, "catalog_provision_argv": provision, "catalog_startup": "local catalog ready (fixture)",
                "state_identity": [st.device, st.inode], "catalog_identity": [db.device, db.inode],
            });
            for job in ["agent", "tmux"] {
                OpenOptions::new()
                    .create_new(true)
                    .write(true)
                    .mode(0o600)
                    .open(state.join(format!("{job}.plist")))?;
            }
            let record = root.join("record.json");
            let file = OpenOptions::new()
                .create_new(true)
                .write(true)
                .mode(0o600)
                .open(&record)?;
            serde_json::to_writer(file, &manifest)?;
            Ok(record)
        }
    }

    pub async fn enroll_source(directory: &Path, record: PathBuf) -> Result<usize> {
        let reply: NativeReply = exchange(
            directory,
            &Message {
                w1_history: NativeRequest::Enroll { record },
            },
        )
        .await?;
        match reply {
            NativeReply::Enrolled { count } => Ok(count),
            _ => bail!("W1 source could not be verified"),
        }
    }

    pub async fn resolve_route(
        directory: &Path,
        session_id: Uuid,
        runtime_id: Uuid,
    ) -> Result<Route> {
        let reply: NativeReply = exchange(
            directory,
            &Message {
                w1_history: NativeRequest::Route {
                    session_id,
                    runtime_id,
                },
            },
        )
        .await?;
        match reply {
            NativeReply::Route { route } if route.target().runtime_id == runtime_id => Ok(*route),
            _ => bail!("Original W1 runtime is unavailable"),
        }
    }
}

#[cfg(target_os = "macos")]
pub mod installed {
    use super::*;
    pub use crate::catalog::installed_catalog_identity;
    use crate::model::{
        InstalledAgentIdentity, InstalledAgentMessage, InstalledAgentReply, InstalledAgentRequest,
        LocalFileIdentity,
    };
    use nix::libc;
    use std::{
        ffi::{CStr, CString, OsStr},
        io,
        os::{fd::FromRawFd, unix::ffi::OsStrExt},
        sync::atomic::{AtomicBool, Ordering},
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
    ) -> Result<()> {
        let guard = Arc::new(AgentLock::acquire(&run)?);
        let lane = start_catalog_worker(
            &guard,
            move || Ok(catalog),
            ServiceProfiles::new(Some(&service_path)),
        );
        listener.set_nonblocking(true)?;
        let check_in = CheckIn {
            listener: UnixListener::from_std(listener)?,
            identity,
            restarting: AtomicBool::new(false),
        };
        serve_local_with_check_in(
            Engine::new(tmux, run.join("tmux.sock")),
            guard,
            Some(lane),
            Some(Arc::new(check_in)),
        )
        .await
    }

    pub(super) struct CheckIn {
        pub(super) listener: UnixListener,
        identity: InstalledAgentIdentity,
        restarting: AtomicBool,
    }

    impl CheckIn {
        pub(super) fn activate(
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
            ensure!(
                listener.local_addr()?.as_pathname() == Some(endpoint.as_path()),
                "Launchd returned an unexpected socket endpoint"
            );
            let metadata = fs::symlink_metadata(endpoint)?;
            ensure!(
                metadata.file_type().is_socket()
                    && metadata.uid() == uid
                    && metadata.mode() & 0o777 == 0o600,
                "Launchd registration socket is not private"
            );
            listener.set_nonblocking(true)?;
            Ok(Self {
                listener: UnixListener::from_std(listener)?,
                identity: InstalledAgentIdentity {
                    registration,
                    instance: Uuid::new_v4(),
                    pid,
                    birth: process.birth,
                    support: file_identity(&support_meta),
                    run: file_identity(&fs::symlink_metadata(run)?),
                    helper: file_identity(&helper),
                    tmux: file_identity(&tmux_identity),
                },
                restarting: AtomicBool::new(false),
            })
        }

        pub(super) async fn respond(
            &self,
            stream: &mut UnixStream,
            bytes: &[u8],
            registration_socket: bool,
            creations: &Mutex<()>,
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
            let creation_guard = if expected == identity {
                tokio::time::timeout(IO_TIMEOUT, creations.lock())
                    .await
                    .ok()
            } else {
                None
            };
            let restart = creation_guard.is_some() && !self.restarting.swap(true, Ordering::AcqRel);
            let reply = if restart {
                Reply::Restarting { identity }
            } else {
                Reply::Refused {}
            };
            let frame = write(reply)?;
            let _ = tokio::time::timeout(IO_TIMEOUT, stream.write_all(&frame)).await;
            if restart {
                shutdown.notify_one();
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
    async fn w3_installed_catalog_readiness() {
        let temp = tempfile::Builder::new()
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in("/tmp")
            .unwrap();
        let run = temp.path().canonicalize().unwrap();
        let catalog = run.join("catalog");
        catalog::provision(&catalog).unwrap();
        let agent = tokio::spawn(serve_with_catalog_directory(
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
                assert!(!agent.is_finished());
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let db = catalog.join("catalog.sqlite3");
        let original = fs::read(&db).unwrap();
        let provision = fs::read(catalog.join("catalog.provision")).unwrap();
        assert_eq!(
            product_request(&run, &ProductRequest::CatalogReadiness {})
                .await
                .unwrap(),
            ProductResponse::Ready {}
        );
        assert_eq!(fs::read(&db).unwrap(), original);
        let moved = catalog.join("retained.sqlite3");
        fs::rename(&db, &moved).unwrap();
        assert_eq!(
            product_request(&run, &ProductRequest::CatalogReadiness {})
                .await
                .unwrap(),
            ProductResponse::Blocked {
                issue: ProductIssue::CatalogMissing
            }
        );
        assert!(matches!(
            request(&run, &Request::Health {}).await.unwrap(),
            Response::Health {
                remote_execution_enabled: false,
                ..
            }
        ));
        assert!(!db.exists());
        assert_eq!(fs::read(moved).unwrap(), original);
        assert_eq!(
            fs::read(catalog.join("catalog.provision")).unwrap(),
            provision
        );
        agent.abort();
        let _ = agent.await;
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

#[cfg(all(test, target_os = "macos", debug_assertions))]
mod history_tests {
    use super::*;
    use model::{
        DesktopSessionReply, DesktopSessionRequest, HistoryObservation, HistoryOrigin, HistoryRow,
        ProviderProfile, Runtime, StopDisposition, StopIdentity, StopOperation,
    };
    use uuid::Uuid;
    use w1_history::fixture::{self, Tmux};

    fn history_tempdir() -> tempfile::TempDir {
        let parent = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../.t");
        fs::create_dir_all(&parent).unwrap();
        tempfile::Builder::new()
            .prefix("r")
            .tempdir_in(parent)
            .unwrap()
    }

    async fn rows(directory: &Path) -> Vec<HistoryRow> {
        let response =
            session_request(directory, DesktopSessionRequest::History { cursor: None }).await;
        let DesktopSessionReply::History {
            rows,
            next_cursor: None,
        } = response
        else {
            panic!("unexpected history response: {response:?}");
        };
        rows
    }

    async fn session_request(
        directory: &Path,
        request: DesktopSessionRequest,
    ) -> DesktopSessionReply {
        let response = product_request(directory, &ProductRequest::DesktopSession { request })
            .await
            .unwrap();
        let ProductResponse::DesktopSession { reply } = response else {
            panic!("unexpected product response: {response:?}");
        };
        reply
    }

    async fn seed(tmux: &Tmux, catalog: &Path, root: &Path, profile: ProviderProfile) -> Runtime {
        seed_history_fixture(&tmux.directory, &tmux.binary, catalog, root, profile)
            .await
            .unwrap()
            .0
    }

    fn stop_identity(runtime: &Runtime) -> StopIdentity {
        StopIdentity {
            session_id: runtime.session_id,
            runtime_id: runtime.runtime_id,
            mutation_id: Uuid::new_v4(),
        }
    }

    fn stop_request(identity: StopIdentity, submit: bool) -> DesktopSessionRequest {
        let StopIdentity {
            session_id,
            runtime_id: expected_runtime_id,
            mutation_id,
        } = identity;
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

    async fn assert_stop(
        tmux: &Tmux,
        identity: StopIdentity,
        submit: bool,
        disposition: StopDisposition,
    ) {
        assert_eq!(
            session_request(&tmux.directory, stop_request(identity, submit)).await,
            DesktopSessionReply::Stop {
                operation: StopOperation {
                    identity,
                    disposition
                }
            },
        );
    }

    #[tokio::test]
    async fn w3_rename_session() {
        let temporary = history_tempdir();
        let root = temporary.path().canonicalize().unwrap();
        let tmux = Tmux::start(root.join("w3")).unwrap();
        let catalog = root.join("catalog");
        let original = seed(&tmux, &catalog, &root, ProviderProfile::ClaudeCode).await;
        let other = seed(&tmux, &catalog, &root, ProviderProfile::Codex).await;
        let job = tmux.serve(catalog.clone(), None, false).await.unwrap();
        let long_title = format!("{}я", "🗂".repeat(119));
        let session_id = original.session_id;
        let first = Uuid::new_v4();
        let next = Uuid::new_v4();
        let rename = |session_id, mutation_id, expected_title_revision, display_name: &str| {
            session_request(
                &tmux.directory,
                DesktopSessionRequest::Rename {
                    session_id,
                    mutation_id,
                    expected_title_revision,
                    display_name: display_name.into(),
                },
            )
        };
        let initial = rows(&tmux.directory).await;
        for _ in 0..2 {
            assert_eq!(
                rename(session_id, first, 0, &format!("  {long_title}  ")).await,
                DesktopSessionReply::Renamed {
                    session_id,
                    display_name: long_title.clone(),
                    title_revision: 1
                }
            );
        }
        let history = rows(&tmux.directory).await;
        let titled = history
            .iter()
            .find(|row| row.session_id == session_id)
            .unwrap();
        assert_eq!(titled.display_name.as_deref(), Some(long_title.as_str()));
        assert_eq!(titled.title_revision, 1);
        assert_eq!(
            rename(session_id, first, 0, "Conflicting name").await,
            DesktopSessionReply::RenameConflict {
                session_id,
                display_name: Some(long_title),
                title_revision: 1
            }
        );
        assert_eq!(
            rename(other.session_id, first, 0, "Conflicting session").await,
            DesktopSessionReply::RenameConflict {
                session_id: other.session_id,
                display_name: None,
                title_revision: 0
            }
        );
        assert_eq!(
            rename(session_id, next, 1, "Підготовка PR").await,
            DesktopSessionReply::Renamed {
                session_id,
                display_name: "Підготовка PR".into(),
                title_revision: 2
            }
        );
        assert_eq!(
            rename(session_id, first, 0, "Stale name").await,
            DesktopSessionReply::RenameConflict {
                session_id,
                display_name: Some("Підготовка PR".into()),
                title_revision: 2
            }
        );
        assert_eq!(
            rename(Uuid::new_v4(), Uuid::new_v4(), 0, "Unknown").await,
            DesktopSessionReply::SessionNotFound {}
        );
        let oversized = "🗂".repeat(121);
        for invalid in [
            "    ",
            "\ttrimmed control",
            "internal\u{0085}control",
            &oversized,
        ] {
            assert_eq!(
                rename(session_id, Uuid::new_v4(), 2, invalid).await,
                DesktopSessionReply::Blocked {
                    issue: ProductIssue::InvalidRequest
                }
            );
        }
        job.stop().await;
        let _restarted = tmux.serve(catalog, None, false).await.unwrap();
        let mut saved = rows(&tmux.directory).await;
        let renamed = saved
            .iter_mut()
            .find(|row| row.session_id == session_id)
            .unwrap();
        assert_eq!(renamed.runtime_id, Some(original.runtime_id));
        assert_eq!(renamed.observation, HistoryObservation::Running);
        assert_eq!(
            renamed.display_name.take().as_deref(),
            Some("Підготовка PR")
        );
        assert_eq!(std::mem::replace(&mut renamed.title_revision, 0), 2);
        assert_eq!(initial, saved);
    }

    #[tokio::test]
    async fn w3_stop() {
        let temporary = history_tempdir();
        let root = temporary.path().canonicalize().unwrap();
        let mut tmux = Tmux::start(root.join("w3")).unwrap();
        let catalog = root.join("catalog");
        let target = seed(&tmux, &catalog, &root, ProviderProfile::ClaudeCode).await;
        let survivor = seed(&tmux, &catalog, &root, ProviderProfile::Codex).await;
        let changed = seed(&tmux, &catalog, &root, ProviderProfile::Codex).await;
        let ambiguous = seed(&tmux, &catalog, &root, ProviderProfile::Codex).await;
        let target_stop = stop_identity(&target);
        let ambiguous_stop = stop_identity(&ambiguous);
        let still_running = stop_identity(&survivor);
        let wrapper = root.join("tmux-fixture");
        std::os::unix::fs::symlink(&tmux.binary, root.join("tmux-fixture.real")).unwrap();
        fs::write(
            &wrapper,
            format!(
                r#"#!/bin/sh
case "$*" in
    *'rs-stop-{} ; kill-session'*)
        printf 'guarded-kill\n' >> "$0.calls"
        "$0.real" "$@" || exit $?
        : > "$0.awaiting-proof"
        exit 0 ;;
    *'list-sessions -F #{{session_id}} #{{session_name}}'*)
        if [ -f "$0.awaiting-proof" ]; then
            rm "$0.awaiting-proof"
            exit 23
        fi ;;
    *'rs-stop-{} ; kill-session'*)
        printf 'lost-kill\n' >> "$0.calls"
        "$0.real" "$@" >/dev/null
        exit 23 ;;
    *'rs-stop-{} ; kill-session'*)
        printf 'lost-before-kill\n' >> "$0.calls"
        exit 23 ;;
esac
exec "$0.real" "$@"
"#,
                target_stop.mutation_id, ambiguous_stop.mutation_id, still_running.mutation_id,
            ),
        )
        .unwrap();
        fs::set_permissions(&wrapper, fs::Permissions::from_mode(0o700)).unwrap();
        tmux.binary = wrapper;
        let job = tmux.serve(catalog.clone(), None, false).await.unwrap();
        let history = rows(&tmux.directory).await;
        assert!(history.iter().all(|row| row.can_stop));
        assert!(matches!(
            session_request(
                &tmux.directory,
                DesktopSessionRequest::Rename {
                    session_id: target.session_id,
                    mutation_id: Uuid::new_v4(),
                    expected_title_revision: 0,
                    display_name: "Keep this title".into(),
                }
            )
            .await,
            DesktopSessionReply::Renamed { .. }
        ));
        assert_stop(&tmux, target_stop, false, StopDisposition::Absent).await;
        assert_stop(
            &tmux,
            StopIdentity {
                runtime_id: survivor.runtime_id,
                mutation_id: Uuid::new_v4(),
                ..target_stop
            },
            true,
            StopDisposition::Refused,
        )
        .await;
        tmux.run(&[
            "respawn-pane",
            "-k",
            "-t",
            &changed.pane_id,
            "--",
            "/bin/sleep",
            "120",
        ])
        .unwrap();
        assert_stop(
            &tmux,
            stop_identity(&changed),
            true,
            StopDisposition::Refused,
        )
        .await;
        let changed_target = format!("={}", changed.tmux_name);
        tmux.run(&["has-session", "-t", &changed_target]).unwrap();

        // Leave the initiating peer available for authentication and discard its unread
        // acknowledgement after a separate connection sees durable completion.
        let mut stream = connect_agent(&tmux.directory).await.unwrap();
        let mut frame = serde_json::to_vec(&ProductEnvelope {
            product: ProductRequest::DesktopSession {
                request: stop_request(target_stop, true),
            },
        })
        .unwrap();
        frame.push(b'\n');
        stream.write_all(&frame).await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                let response =
                    session_request(&tmux.directory, stop_request(target_stop, false)).await;
                if response
                    == (DesktopSessionReply::Stop {
                        operation: StopOperation {
                            identity: target_stop,
                            disposition: StopDisposition::Stopped,
                        },
                    })
                {
                    break;
                }
                assert!(
                    matches!(
                        response,
                        DesktopSessionReply::Stop {
                            operation: StopOperation {
                                disposition: StopDisposition::Unknown | StopDisposition::Absent,
                                ..
                            }
                        }
                    ),
                    "{response:?}"
                );
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        drop(stream);
        assert_stop(&tmux, target_stop, true, StopDisposition::Stopped).await;
        assert_stop(
            &tmux,
            StopIdentity {
                mutation_id: target_stop.mutation_id,
                ..stop_identity(&survivor)
            },
            true,
            StopDisposition::Conflict,
        )
        .await;

        assert_stop(&tmux, ambiguous_stop, true, StopDisposition::Unknown).await;
        assert_stop(
            &tmux,
            StopIdentity {
                mutation_id: Uuid::new_v4(),
                ..ambiguous_stop
            },
            true,
            StopDisposition::Conflict,
        )
        .await;
        assert_stop(&tmux, still_running, true, StopDisposition::Unknown).await;
        assert_stop(&tmux, still_running, false, StopDisposition::StillRunning).await;
        assert_stop(&tmux, still_running, true, StopDisposition::StillRunning).await;
        job.stop().await;
        let _restarted = tmux.serve(catalog, None, false).await.unwrap();
        assert_stop(&tmux, target_stop, false, StopDisposition::Stopped).await;
        assert_stop(&tmux, ambiguous_stop, true, StopDisposition::Unknown).await;
        assert_stop(&tmux, ambiguous_stop, false, StopDisposition::Unknown).await;

        let listed = rows(&tmux.directory).await;
        let stopped = listed
            .iter()
            .find(|row| row.session_id == target.session_id)
            .unwrap();
        assert_eq!(stopped.runtime_id, Some(target.runtime_id));
        assert_eq!(stopped.display_name.as_deref(), Some("Keep this title"));
        assert_eq!(stopped.observation, HistoryObservation::ConfirmedExited);
        assert_eq!(stopped.unresolved_stop, None);
        let unknown = listed
            .iter()
            .find(|row| row.session_id == ambiguous.session_id)
            .unwrap();
        assert_eq!(unknown.observation, HistoryObservation::Unavailable);
        assert_eq!(
            unknown.unresolved_stop,
            Some(StopOperation {
                identity: ambiguous_stop,
                disposition: StopDisposition::Unknown
            })
        );
        assert!(
            listed
                .iter()
                .any(|row| row.session_id == survivor.session_id
                    && row.observation == HistoryObservation::Running)
        );
        tmux.run(&["has-session", "-t", &format!("={}", survivor.tmux_name)])
            .unwrap();
        assert!(
            tmux.run(&["has-session", "-t", &format!("={}", target.tmux_name)])
                .is_err()
        );
        assert!(
            tmux.run(&["has-session", "-t", &format!("={}", ambiguous.tmux_name)])
                .is_err()
        );
        assert_eq!(
            fs::read_to_string(root.join("tmux-fixture.calls")).unwrap(),
            "guarded-kill\nlost-kill\nlost-before-kill\n"
        );
    }

    #[tokio::test]
    async fn w3_history_lifecycle() {
        let temporary = history_tempdir();
        let root = temporary.path().canonicalize().unwrap();
        let w3 = Tmux::start(root.join("w3")).unwrap();
        let catalog = root.join("catalog");
        let (local, exact) = seed_history_fixture(
            &w3.directory,
            &w3.binary,
            &catalog,
            &root,
            ProviderProfile::ClaudeCode,
        )
        .await
        .unwrap();
        let job = w3
            .serve(catalog.clone(), Some(root.clone()), false)
            .await
            .unwrap();
        assert_eq!(
            rows(&w3.directory).await[0].observation,
            HistoryObservation::Running
        );

        let legacy_session = uuid::Uuid::new_v4();
        let legacy_runtime = uuid::Uuid::new_v4();
        let name = model::tmux_name(legacy_session, legacy_runtime);
        w3.run(&["new-session", "-d", "-s", &name, "--", "/bin/sleep", "120"])
            .unwrap();
        let listed = rows(&w3.directory).await;
        let legacy = listed
            .iter()
            .find(|r| r.session_id == legacy_session)
            .unwrap();
        assert_eq!(legacy.runtime_id, Some(legacy_runtime));
        assert_eq!(legacy.origin, HistoryOrigin::Legacy);
        assert_eq!(legacy.observation, HistoryObservation::Running);
        assert_eq!(
            (legacy.provider, legacy.workspace_id, legacy.operation_id),
            (None, None, None)
        );
        w3.run(&[
            "respawn-pane",
            "-k",
            "-t",
            &format!("={name}:0.0"),
            "--",
            "/bin/sleep",
            "120",
        ])
        .unwrap();
        assert!(
            rows(&w3.directory)
                .await
                .iter()
                .any(|row| row.session_id == legacy_session
                    && row.runtime_id == Some(legacy_runtime)
                    && row.observation == HistoryObservation::Unavailable)
        );

        let id = "0123456789ab";
        let original = Tmux::start(root.join(format!("rs-w1-{id}"))).unwrap();
        let original_catalog = root.join(format!("dev.remotesessions.w1.{id}"));
        let (old, old_target) = seed_history_fixture(
            &original.directory,
            &original.binary,
            &original_catalog,
            &root,
            ProviderProfile::Codex,
        )
        .await
        .unwrap();
        let source = fixture::source(&original, &root, &original_catalog, id).unwrap();
        let _old_agent = original
            .serve(original_catalog.clone(), None, true)
            .await
            .unwrap();
        let original_bytes = fs::read(original_catalog.join("catalog.sqlite3")).unwrap();
        assert_eq!(
            w1_history::enroll_source(&w3.directory, source.clone())
                .await
                .unwrap(),
            1
        );
        assert_eq!(
            w1_history::enroll_source(&w3.directory, source.clone())
                .await
                .unwrap(),
            1
        );
        let history = rows(&w3.directory).await;
        let enrolled = history
            .iter()
            .find(|r| r.session_id == old.session_id)
            .unwrap();
        assert_eq!(enrolled.runtime_id, Some(old.runtime_id));
        assert_eq!(enrolled.origin, HistoryOrigin::EnrolledW1);
        assert_eq!(enrolled.operation_id, old.operation_id);
        assert_eq!(enrolled.observation, HistoryObservation::Running);
        let route = w1_history::resolve_route(&w3.directory, old.session_id, old.runtime_id)
            .await
            .unwrap();
        assert_eq!(route.target(), &old_target);
        assert_eq!(
            fs::read(original_catalog.join("catalog.sqlite3")).unwrap(),
            original_bytes
        );

        w3.run(&["send-keys", "-t", &exact.pane, "Enter"]).unwrap();
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                let history = rows(&w3.directory).await;
                if history.iter().any(|r| {
                    r.session_id == local.session_id
                        && r.observation == HistoryObservation::ConfirmedExited
                }) {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(15)).await;
            }
        })
        .await
        .unwrap();
        fs::remove_file(source).unwrap();
        job.stop().await;
        w3.run(&["kill-server"]).unwrap();
        let _restarted = w3.serve(catalog, Some(root), false).await.unwrap();
        let history = rows(&w3.directory).await;
        for (id, runtime, observation) in [
            (
                local.session_id,
                local.runtime_id,
                HistoryObservation::ConfirmedExited,
            ),
            (
                legacy_session,
                legacy_runtime,
                HistoryObservation::Unavailable,
            ),
            (
                old.session_id,
                old.runtime_id,
                HistoryObservation::Unavailable,
            ),
        ] {
            assert!(history.iter().any(|r| r.session_id == id
                && r.runtime_id == Some(runtime)
                && r.observation == observation));
        }
        assert!(
            w1_history::resolve_route(&w3.directory, old.session_id, old.runtime_id)
                .await
                .is_err()
        );
    }
}
