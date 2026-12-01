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
        let check_in = CheckIn {
            listener: UnixListener::from_std(listener)?,
            identity,
            restarting: AtomicBool::new(false),
            lose_restart_reply,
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
        #[cfg(debug_assertions)]
        lose_restart_reply: bool,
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
                #[cfg(debug_assertions)]
                lose_restart_reply: false,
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
            #[cfg(debug_assertions)]
            let suppress_reply = restart && self.lose_restart_reply;
            #[cfg(not(debug_assertions))]
            let suppress_reply = false;
            if !suppress_reply {
                let frame = write(reply)?;
                let _ = tokio::time::timeout(IO_TIMEOUT, stream.write_all(&frame)).await;
            }
            if restart {
                shutdown.notify_one();
                // @invariant: Hold the creation lock until agent shutdown cancels this connection.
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
