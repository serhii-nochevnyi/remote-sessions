use anyhow::{Context, Result, bail, ensure};
use remote_sessions_host::{
    decode_local_fixture as decode, encode_local_observation as encode,
    installed::{
        BUNDLE_ID, ProcessIdentity, REGISTRATION_ENV, UnrecordedInstalledCatalog, account,
        agent_connection, catalog_readiness_on, digest, exchange_on_connection, file_identity,
        installed_catalog_identity, nofollow_options, process_identity, process_working_directory,
        publish_new_file, startup_socket, startup_socket_name,
    },
    model::{
        DesktopSessionRequest, DesktopSessionResponse, HistoryObservation, HistoryOrigin,
        InstalledAgentIdentity, InstalledAgentMessage, InstalledAgentReply, InstalledAgentRequest,
        LocalFileIdentity, ProductIssue, ProductRequest, ProductResponse, Request, Response,
        Runtime, RuntimeOrigin,
    },
    product_catalog_directory, validate_directory,
};
use serde::{Deserialize, Serialize};
use std::{
    ffi::{OsStr, OsString},
    fs::{self, DirBuilder, File, Metadata, OpenOptions},
    future::Future,
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, FileTypeExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    process::{Output, Stdio},
    sync::OnceLock,
    time::Duration,
};
use tokio::{
    io::AsyncReadExt,
    net::UnixStream,
    process::Command,
    time::{Instant, sleep, timeout, timeout_at},
};
use uuid::Uuid;

const AGENT: &str = "dev.remotesessions.app.host-agent";
const TMUX: &str = "dev.remotesessions.app.tmux";
const TMUX_VERSION: &str = "3.8";
const TMUX_SERVER_FORMAT: &str = "#{version}|#{pid}|#{start_time}|#{@rs_create_generation}";
const LAUNCHCTL: &str = "/bin/launchctl";
const COMMAND_TIMEOUT: Duration = Duration::from_secs(4);
const PROBE_TIMEOUT: Duration = Duration::from_secs(2);
const INVENTORY_TIMEOUT: Duration = Duration::from_secs(6);
const RECONNECT_TIMEOUT: Duration = Duration::from_secs(18);
const HELPER_LIMIT: u64 = 64 * 1024 * 1024;
const RECORD_LIMIT: u64 = 128 * 1024;
const APP_MARKER: &str = "installed-services-v1";

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ServiceIssue {
    BundleUnavailable,
    TmuxRequired,
    StateUnsafe,
    SetupIncomplete,
    LabelOccupied,
    CatalogBlocked,
    TmuxUnavailable,
    AgentUnavailable,
    RepairUnverified,
    ActionBusy,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum SetupState {
    Lab,
    Required,
    Incomplete,
    Complete,
    Blocked,
}

#[derive(Debug, Serialize)]
pub struct ServiceStatus {
    pub setup: SetupState,
    pub agent_ready: bool,
    pub tmux_binary_ready: bool,
    pub tmux_binary_version: Option<String>,
    pub tmux_server_ready: bool,
    pub tmux_server_version: Option<String>,
    pub catalog_ready: bool,
    pub catalog_issue: Option<ProductIssue>,
    pub can_setup: bool,
    pub can_repair: bool,
    pub issue: Option<ServiceIssue>,
}

impl ServiceStatus {
    pub(crate) fn lab() -> Self {
        Self::empty(SetupState::Lab, None)
    }

    fn empty(setup: SetupState, issue: Option<ServiceIssue>) -> Self {
        Self {
            setup,
            agent_ready: false,
            tmux_binary_ready: false,
            tmux_binary_version: None,
            tmux_server_ready: false,
            tmux_server_version: None,
            catalog_ready: false,
            catalog_issue: None,
            can_setup: false,
            can_repair: false,
            issue,
        }
    }

    fn observe_tmux(&mut self, binary: Option<String>, server: Option<&(String, TmuxServer)>) {
        self.tmux_binary_version = binary;
        self.tmux_binary_ready = self.tmux_binary_version.as_deref() == Some(TMUX_VERSION);
        self.tmux_server_version = server.map(|(version, _)| version.clone());
    }

    fn qualify_tmux_server(&mut self, server: Option<&(String, TmuxServer)>, job: Job) -> bool {
        self.tmux_server_ready = server.is_some_and(|(version, server)| {
            version == TMUX_VERSION && job == Job::Loaded(Some(server.pid))
        });
        self.tmux_server_ready
    }

    pub(crate) fn ready(&self) -> bool {
        self.setup == SetupState::Complete
            && self.agent_ready
            && self.tmux_binary_ready
            && self.tmux_server_ready
            && self.catalog_ready
            && self.issue.is_none()
    }
}

#[derive(Debug, Clone, Eq, PartialEq)]
pub(crate) struct BridgePaths {
    pub(crate) run: PathBuf,
    pub(crate) tmux: PathBuf,
    run_identity: LocalFileIdentity,
    registration: Uuid,
    tmux_identity: LocalFileIdentity,
}

impl BridgePaths {
    pub(crate) fn validate(&self) -> Result<()> {
        validate_directory(&self.run)?;
        ensure!(
            self.run.canonicalize()? == self.run
                && file_identity(&fs::symlink_metadata(&self.run)?) == self.run_identity,
            "Installed runtime scope changed"
        );
        Ok(())
    }

    pub(crate) fn tmux(&self) -> Result<&PathBuf> {
        let (uid, _) = account()?;
        ensure!(
            executable_identity(&self.tmux, uid)? == self.tmux_identity,
            "Installed tmux executable changed"
        );
        Ok(&self.tmux)
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct StagedFile {
    digest: String,
    identity: LocalFileIdentity,
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct CatalogIdentity {
    files: [LocalFileIdentity; 3],
    provision: Uuid,
}

impl CatalogIdentity {
    fn read(path: &Path) -> Result<Self> {
        let (files, provision) = installed_catalog_identity(path)?;
        Ok(Self { files, provision })
    }

    fn verify_at(&self, path: &Path) -> Result<()> {
        ensure!(
            Self::read(path)? == *self,
            "Installed catalog identity changed"
        );
        Ok(())
    }

    fn verify_locked(&self, proof: &UnrecordedInstalledCatalog) -> Result<()> {
        ensure!(
            proof.revalidate()? == (self.files, self.provision),
            "Installed catalog identity changed"
        );
        Ok(())
    }
}

#[derive(Debug, Eq, PartialEq)]
struct LiveCatalogRevision {
    file: LocalFileIdentity,
    size: u64,
    modified: (i64, i64),
    changed: (i64, i64),
}

impl LiveCatalogRevision {
    fn read(path: &Path) -> Result<Self> {
        let metadata = fs::symlink_metadata(path.join("catalog.sqlite3"))?;
        ensure!(metadata.is_file(), "Installed catalog path changed");
        Ok(Self {
            file: file_identity(&metadata),
            size: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
            changed: (metadata.ctime(), metadata.ctime_nsec()),
        })
    }

    fn verify_at(&self, path: &Path) -> Result<()> {
        ensure!(
            Self::read(path)? == *self,
            "Installed catalog contents changed after agent proof"
        );
        Ok(())
    }
}

#[derive(Clone, Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Intent {
    support: LocalFileIdentity,
    run: LocalFileIdentity,
    registration: Uuid,
    socket_entry: String,
    socket_basename: OsString,
    tmux: PathBuf,
    tmux_identity: LocalFileIdentity,
    helper: StagedFile,
    config: StagedFile,
    agent_definition: String,
    tmux_definition: String,
}

#[derive(Debug, Eq, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    intent: Intent,
    catalog: Option<CatalogIdentity>,
    complete: bool,
}

struct Scope {
    uid: u32,
    home: PathBuf,
    internal_device: u64,
}

impl Scope {
    fn account() -> Result<Self> {
        let (uid, home) = account()?;
        Ok(Self {
            uid,
            home,
            internal_device: fs::metadata("/System/Volumes/Data")?.dev(),
        })
    }

    fn parent(&self) -> PathBuf {
        self.home.join("Library/Application Support")
    }

    fn root(&self) -> PathBuf {
        self.parent().join(BUNDLE_ID)
    }

    fn run(&self) -> PathBuf {
        self.root().join("run")
    }

    fn catalog(&self) -> PathBuf {
        self.root().join("catalog")
    }

    fn record(&self) -> PathBuf {
        self.root().join("services.json")
    }

    fn definition(&self, label: &str) -> PathBuf {
        self.home
            .join("Library/LaunchAgents")
            .join(format!("{label}.plist"))
    }

    fn path(&self) -> OsString {
        let local = self.home.join(".local/bin");
        std::env::join_paths([
            local.as_path(),
            Path::new("/opt/homebrew/bin"),
            Path::new("/opt/homebrew/sbin"),
            Path::new("/usr/local/bin"),
            Path::new("/usr/local/sbin"),
            Path::new("/usr/bin"),
            Path::new("/bin"),
            Path::new("/usr/sbin"),
            Path::new("/sbin"),
        ])
        .expect("standard service paths and validated home")
    }

    fn validate_home(&self) -> Result<()> {
        ensure!(
            self.home.is_absolute()
                && self.home.canonicalize()? == self.home
                && !self.home.as_os_str().as_encoded_bytes().contains(&b':'),
            "Invalid account home"
        );
        directory(&self.home, self.uid, false)?;
        ensure!(
            self.run().as_os_str().len() <= 80,
            "Installed run path exceeds 80 bytes"
        );
        Ok(())
    }

    fn parents(&self, create: bool) -> Result<()> {
        self.validate_home()?;
        for path in [
            self.home.join("Library"),
            self.parent(),
            self.home.join("Library/LaunchAgents"),
        ] {
            if exists(&path)? || create {
                if create {
                    create_directory(&path, 0o700)?;
                }
                directory(&path, self.uid, false)?;
            }
        }
        Ok(())
    }

    fn prepare_root(&self) -> Result<()> {
        self.parents(true)?;
        ensure!(
            fs::metadata(self.parent())?.dev() == self.internal_device,
            "Installed services require the internal data volume"
        );
        create_directory(&self.root(), 0o700)?;
        ensure!(
            directory(&self.root(), self.uid, true)?.dev() == self.internal_device,
            "Installed support directory is outside the internal volume"
        );
        create_directory(&self.run(), 0o700)?;
        self.identities()?;
        Ok(())
    }

    fn identities(&self) -> Result<(LocalFileIdentity, LocalFileIdentity)> {
        let root = directory(&self.root(), self.uid, true)?;
        let run = directory(&self.run(), self.uid, true)?;
        ensure!(
            root.dev() == self.internal_device
                && run.dev() == root.dev()
                && self.run().canonicalize()? == self.run(),
            "Installed support or run directory changed"
        );
        validate_directory(&self.run())?;
        Ok((file_identity(&root), file_identity(&run)))
    }
}

fn exists(path: &Path) -> Result<bool> {
    match fs::symlink_metadata(path) {
        Ok(_) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
        Err(error) => Err(error.into()),
    }
}

fn directory(path: &Path, uid: u32, private: bool) -> Result<Metadata> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.is_dir()
            && meta.uid() == uid
            && if private {
                meta.mode() & 0o7777 == 0o700
            } else {
                meta.mode() & 0o022 == 0
            },
        "Unsafe service directory"
    );
    Ok(meta)
}

fn create_directory(path: &Path, mode: u32) -> Result<()> {
    match DirBuilder::new().mode(mode).create(path) {
        Ok(()) => {
            File::open(path.parent().context("No directory parent")?)?.sync_all()?;
            Ok(())
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error.into()),
    }
}

fn read_file(
    path: &Path,
    limit: u64,
    policy: impl Fn(&Metadata) -> bool,
) -> Result<(Vec<u8>, LocalFileIdentity)> {
    let expected = fs::symlink_metadata(path)?;
    ensure!(
        expected.is_file() && policy(&expected) && expected.len() <= limit,
        "Unsafe service file"
    );
    let opened = nofollow_options().read(true).open(path)?;
    let observed = opened.metadata()?;
    ensure!(
        observed.is_file()
            && policy(&observed)
            && file_identity(&expected) == file_identity(&observed),
        "Service file changed"
    );
    let mut bytes = Vec::new();
    opened.take(limit + 1).read_to_end(&mut bytes)?;
    let current = fs::symlink_metadata(path)?;
    ensure!(
        bytes.len() as u64 == observed.len()
            && file_identity(&current) == file_identity(&observed)
            && current.modified()? == observed.modified()?
            && policy(&current),
        "Service file changed while reading"
    );
    Ok((bytes, file_identity(&observed)))
}

fn private_file(meta: &Metadata, uid: u32, mode: u32) -> bool {
    meta.uid() == uid && meta.mode() & 0o7777 == mode && meta.nlink() == 1
}

fn publish(path: &Path, bytes: &[u8], mode: u32, replace: bool) -> Result<()> {
    let parent = path.parent().context("No file parent")?;
    let temporary = parent.join(format!(".rs-{}", Uuid::new_v4().simple()));
    let result = (|| -> Result<()> {
        let mut file = OpenOptions::new()
            .create_new(true)
            .write(true)
            .mode(mode)
            .open(&temporary)?;
        file.write_all(bytes)?;
        file.sync_all()?;
        if replace {
            fs::rename(&temporary, path)?;
        } else {
            publish_new_file(&temporary, path)?;
        }
        File::open(parent)?.sync_all()?;
        Ok(())
    })();
    if result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

fn setup_lock(scope: &Scope) -> Result<File> {
    let path = scope.root().join("services.lock");
    if exists(&path)? {
        let meta = fs::symlink_metadata(&path)?;
        ensure!(
            meta.is_file() && private_file(&meta, scope.uid, 0o600),
            "Unsafe service lock"
        );
    }
    let lock = nofollow_options()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(&path)?;
    let meta = lock.metadata()?;
    let path_meta = fs::symlink_metadata(&path)?;
    ensure!(
        meta.is_file()
            && path_meta.is_file()
            && private_file(&meta, scope.uid, 0o600)
            && file_identity(&meta) == file_identity(&path_meta),
        "Unsafe service lock"
    );
    lock.try_lock()
        .context("Another app is configuring the services")?;
    Ok(lock)
}

fn escaped(value: &str) -> Result<String> {
    let mut text = String::new();
    for character in value.chars() {
        match character {
            '&' => text.push_str("&amp;"),
            '<' => text.push_str("&lt;"),
            '>' => text.push_str("&gt;"),
            character if character.is_control() => bail!("Invalid character in service definition"),
            character => text.push(character),
        }
    }
    Ok(format!("<string>{text}</string>"))
}

fn plist(
    scope: &Scope,
    label: &str,
    argv: &[&OsStr],
    registration: Option<Uuid>,
) -> Result<String> {
    let path = scope.path();
    let home = escaped(scope.home.to_str().context("Unsupported home path")?)?;
    let run = scope.run();
    let wd = escaped(run.to_str().context("Unsupported run path")?)?;
    let path = escaped(path.to_str().context("Unsupported service PATH")?)?;
    let mut args = String::new();
    for arg in argv {
        args.push_str(&escaped(
            arg.to_str().context("Unsupported service argument")?,
        )?);
    }
    let registration_env = registration.map_or(String::new(), |id| {
        format!("<key>{REGISTRATION_ENV}</key><string>{id}</string>")
    });
    let sockets = if let Some(id) = registration {
        let name = startup_socket_name(id);
        let endpoint = startup_socket(&run, id);
        let address = escaped(endpoint.to_str().context("Unsupported registration path")?)?;
        let uid = scope.uid;
        format!(
            "<key>Sockets</key><dict><key>{name}</key><dict>             <key>SockType</key><string>stream</string><key>SockPathName</key>{address}             <key>SockPathOwner</key><integer>{uid}</integer><key>SockPathMode</key><integer>384</integer>             </dict></dict>"
        )
    } else {
        String::new()
    };
    Ok(format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n         <!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n         <plist version=\"1.0\"><dict><key>Label</key><string>{label}</string>         <key>ProgramArguments</key><array>{args}</array>         <key>WorkingDirectory</key>{wd}<key>RunAtLoad</key><true/><key>KeepAlive</key><true/>         <key>LimitLoadToSessionType</key><string>Aqua</string><key>Umask</key><integer>63</integer>         <key>EnvironmentVariables</key><dict><key>HOME</key>{home}<key>PATH</key>{path}{registration_env}         </dict>{sockets}</dict></plist>\n"
    ))
}

fn helper_path(scope: &Scope, digest: &str) -> PathBuf {
    scope
        .root()
        .join("helpers")
        .join(format!("host-agent-{digest}"))
}

fn config_path(scope: &Scope, digest: &str) -> PathBuf {
    scope
        .root()
        .join("helpers")
        .join(format!("tmux-{digest}.conf"))
}

fn stage(scope: &Scope, path: &Path, bytes: &[u8], sha: String, mode: u32) -> Result<StagedFile> {
    if !exists(path)? {
        publish(path, bytes, mode, false)?;
    }
    let (current, identity) = read_file(path, HELPER_LIMIT, |meta| {
        private_file(meta, scope.uid, mode)
    })?;
    ensure!(current == bytes, "Staged resource differs from the bundle");
    Ok(StagedFile {
        digest: sha,
        identity,
    })
}

fn check_staged(scope: &Scope, path: &Path, expected: &StagedFile, mode: u32) -> Result<()> {
    let (bytes, identity) = read_file(path, HELPER_LIMIT, |meta| {
        private_file(meta, scope.uid, mode)
    })?;
    ensure!(
        identity == expected.identity && digest(&bytes)? == expected.digest,
        "Staged resource changed"
    );
    Ok(())
}

fn valid_digest(sha: &str) -> bool {
    sha.len() == 64
        && sha
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

fn executable_identity(path: &Path, uid: u32) -> Result<LocalFileIdentity> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        path.is_absolute()
            && path.canonicalize()? == path
            && meta.is_file()
            && (meta.uid() == uid || meta.uid() == 0)
            && meta.mode() & 0o111 != 0
            && meta.mode() & 0o022 == 0,
        "Unsafe tmux executable"
    );
    Ok(file_identity(&meta))
}

impl Intent {
    fn agent_definition(&self, scope: &Scope) -> Result<String> {
        let run = scope.run();
        let catalog = scope.catalog();
        let helper = helper_path(scope, &self.helper.digest);
        plist(
            scope,
            AGENT,
            &[
                helper.as_os_str(),
                OsStr::new("--state-dir"),
                run.as_os_str(),
                OsStr::new("--tmux"),
                self.tmux.as_os_str(),
                OsStr::new("--catalog-dir"),
                catalog.as_os_str(),
                OsStr::new("serve"),
            ],
            Some(self.registration),
        )
    }

    fn tmux_definition(&self, scope: &Scope) -> Result<String> {
        let config = config_path(scope, &self.config.digest);
        let socket = scope.run().join("tmux.sock");
        plist(
            scope,
            TMUX,
            &[
                self.tmux.as_os_str(),
                OsStr::new("-D"),
                OsStr::new("-S"),
                socket.as_os_str(),
                OsStr::new("-f"),
                config.as_os_str(),
            ],
            None,
        )
    }

    fn validate_scope(&self, scope: &Scope) -> Result<()> {
        ensure!(
            scope.identities()? == (self.support, self.run) && self.tmux.is_absolute(),
            "Stored service scope changed"
        );
        Ok(())
    }

    fn validate_agent(&self, scope: &Scope) -> Result<()> {
        ensure!(
            !self.registration.is_nil()
                && self.socket_entry == startup_socket_name(self.registration)
                && startup_socket(&scope.run(), self.registration).file_name()
                    == Some(self.socket_basename.as_os_str())
                && valid_digest(&self.helper.digest),
            "Stored agent identity changed"
        );
        directory(&scope.root().join("helpers"), scope.uid, true)?;
        check_staged(
            scope,
            &helper_path(scope, &self.helper.digest),
            &self.helper,
            0o500,
        )?;
        ensure!(
            self.agent_definition == self.agent_definition(scope)?,
            "Stored agent definition changed"
        );
        Ok(())
    }

    fn validate_tmux(&self, scope: &Scope) -> Result<()> {
        ensure!(
            valid_digest(&self.config.digest),
            "Stored tmux config changed"
        );
        check_staged(
            scope,
            &config_path(scope, &self.config.digest),
            &self.config,
            0o400,
        )?;
        ensure!(
            self.tmux_definition == self.tmux_definition(scope)?,
            "Stored tmux definition changed"
        );
        Ok(())
    }
}

fn read_scoped_record(scope: &Scope) -> Result<Option<Record>> {
    scope.parents(false)?;
    if !exists(&scope.record())? {
        return Ok(None);
    }
    scope.identities()?;
    let (bytes, _) = read_file(&scope.record(), RECORD_LIMIT, |meta| {
        private_file(meta, scope.uid, 0o600)
    })?;
    let record: Record = decode(&bytes)?;
    record.intent.validate_scope(scope)?;
    ensure!(
        !record.complete || record.catalog.is_some(),
        "Incomplete owned service record"
    );
    Ok(Some(record))
}

fn read_record(scope: &Scope) -> Result<Option<Record>> {
    let record = read_scoped_record(scope)?;
    if let Some(record) = &record {
        record.intent.validate_agent(scope)?;
        record.intent.validate_tmux(scope)?;
    }
    Ok(record)
}

fn save_record(scope: &Scope, record: &Record, replace: bool) -> Result<()> {
    publish(&scope.record(), encode(record)?.as_bytes(), 0o600, replace)
}

fn definition_exists(scope: &Scope, label: &str, expected: &str) -> Result<bool> {
    let path = scope.definition(label);
    if !exists(&path)? {
        return Ok(false);
    }
    let (current, _) = read_file(&path, RECORD_LIMIT, |meta| {
        private_file(meta, scope.uid, 0o600)
    })?;
    ensure!(
        current == expected.as_bytes(),
        "Fixed LaunchAgent definition differs from its intent"
    );
    Ok(true)
}

fn provision_definition(scope: &Scope, label: &str, definition: &str) -> Result<()> {
    if !definition_exists(scope, label, definition)? {
        publish(
            &scope.definition(label),
            definition.as_bytes(),
            0o600,
            false,
        )?;
    }
    Ok(())
}

fn private_socket(path: &Path, uid: u32, modes: &[u32]) -> Result<()> {
    let meta = fs::symlink_metadata(path)?;
    ensure!(
        meta.file_type().is_socket() && meta.uid() == uid && modes.contains(&(meta.mode() & 0o777)),
        "Unexpected installed socket"
    );
    Ok(())
}

trait Machine: Sync {
    fn run(
        &self,
        program: &Path,
        argv: &[&OsStr],
        scope: &Scope,
    ) -> impl Future<Output = Result<Output>> + Send;

    fn process(&self, pid: u32) -> Result<ProcessIdentity> {
        process_identity(pid)
    }

    fn working_directory(&self, pid: u32) -> Result<LocalFileIdentity> {
        process_working_directory(pid)
    }

    fn catalog_path(&self, scope: &Scope) -> Result<PathBuf> {
        product_catalog_directory(&scope.catalog())
    }

    fn catalog_probe(
        &self,
        stream: &mut UnixStream,
    ) -> impl Future<Output = Result<ProductResponse>> + Send {
        catalog_readiness_on(stream)
    }

    fn launchd_listener(&self, stream: &UnixStream) -> Result<()> {
        ensure!(
            stream.peer_cred()?.uid() == 0,
            "Registration listener was not opened by launchd"
        );
        Ok(())
    }

    #[cfg(all(test, debug_assertions))]
    fn restart_acknowledged(&self) {}

    #[cfg(all(test, debug_assertions))]
    fn desktop_mutation_dispatched(&self) {}

    #[cfg(all(test, debug_assertions))]
    fn before_repair_runtime_process(
        &self,
        _scope: &Scope,
        _runtime: &LiveRuntime,
    ) -> impl Future<Output = ()> + Send {
        async {}
    }
}

struct System;

impl Machine for System {
    async fn run(&self, program: &Path, argv: &[&OsStr], scope: &Scope) -> Result<Output> {
        let mut command = Command::new(program);
        command
            .args(argv)
            .env_clear()
            .env("HOME", &scope.home)
            .env("PATH", scope.path())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let mut child = command.spawn()?;
        let stdout = child
            .stdout
            .take()
            .context("Missing service command output")?;
        timeout(COMMAND_TIMEOUT, async {
            let mut bytes = Vec::new();
            stdout
                .take(RECORD_LIMIT + 1)
                .read_to_end(&mut bytes)
                .await?;
            ensure!(
                bytes.len() as u64 <= RECORD_LIMIT,
                "Service command output exceeded limit"
            );
            Ok(Output {
                status: child.wait().await?,
                stdout: bytes,
                stderr: Vec::new(),
            })
        })
        .await?
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Job {
    Absent,
    Loaded(Option<u32>),
}

#[derive(Debug)]
struct Jobs {
    agent: Job,
    tmux: Job,
}

fn output_text(output: &Output) -> Result<&str> {
    ensure!(output.status.success(), "Service command failed");
    Ok(std::str::from_utf8(&output.stdout)?)
}

async fn jobs(machine: &impl Machine, scope: &Scope) -> Result<Jobs> {
    let launchctl = Path::new(LAUNCHCTL);
    let manager = machine
        .run(launchctl, &[OsStr::new("managername")], scope)
        .await?;
    let user = machine
        .run(launchctl, &[OsStr::new("manageruid")], scope)
        .await?;
    ensure!(
        output_text(&manager)?.trim() == "Aqua"
            && output_text(&user)?.trim().parse::<u32>()? == scope.uid,
        "Cannot establish the current GUI launchd domain"
    );
    let list = machine.run(launchctl, &[OsStr::new("list")], scope).await?;
    let mut lines = output_text(&list)?.lines();
    ensure!(
        lines
            .next()
            .is_some_and(|line| line.split_ascii_whitespace().eq(["PID", "Status", "Label"])),
        "Unrecognized launchd job list"
    );
    let mut result = Jobs {
        agent: Job::Absent,
        tmux: Job::Absent,
    };
    for line in lines {
        let fields: Vec<_> = line.split_ascii_whitespace().collect();
        let [pid, status, label] = fields.as_slice() else {
            bail!("Unrecognized launchd job list row");
        };
        status.parse::<i32>()?;
        let pid = if *pid == "-" {
            None
        } else {
            let value = pid.parse::<u32>()?;
            ensure!(value > 0, "Invalid launchd PID");
            Some(value)
        };
        let job = match *label {
            AGENT => &mut result.agent,
            TMUX => &mut result.tmux,
            _ => continue,
        };
        ensure!(*job == Job::Absent, "Ambiguous launchd label");
        *job = Job::Loaded(pid);
    }
    Ok(result)
}

async fn bootstrap(machine: &impl Machine, scope: &Scope, label: &str) -> Result<()> {
    let path = scope.definition(label);
    let domain = format!("gui/{}", scope.uid);
    let response = machine
        .run(
            Path::new(LAUNCHCTL),
            &[
                OsStr::new("bootstrap"),
                OsStr::new(&domain),
                path.as_os_str(),
            ],
            scope,
        )
        .await?;
    output_text(&response)?;
    Ok(())
}

async fn diagnose(machine: &impl Machine, scope: &Scope, label: &str) {
    let target = format!("gui/{}/{label}", scope.uid);
    let diagnostic = machine
        .run(
            Path::new(LAUNCHCTL),
            &[OsStr::new("print"), OsStr::new(&target)],
            scope,
        )
        .await;
    eprintln!(
        "launchctl print {target}: {:?}",
        diagnostic.map(|output| output.status)
    );
}

fn observed_tmux_version(version: &str) -> Result<String> {
    ensure!(
        !version.is_empty()
            && version.len() <= 32
            && version.as_bytes()[0].is_ascii_digit()
            && version
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b".-+".contains(&byte)),
        "Unrecognized tmux version"
    );
    Ok(version.to_owned())
}

async fn tmux_binary_version(machine: &impl Machine, scope: &Scope, path: &Path) -> Result<String> {
    let identity = executable_identity(path, scope.uid)?;
    let output = machine.run(path, &[OsStr::new("-V")], scope).await?;
    ensure!(
        executable_identity(path, scope.uid)? == identity,
        "tmux executable changed"
    );
    observed_tmux_version(
        output_text(&output)?
            .trim()
            .strip_prefix("tmux ")
            .context("Missing tmux version")?,
    )
}

async fn check_tmux_binary(machine: &impl Machine, scope: &Scope, path: &Path) -> Result<()> {
    ensure!(
        tmux_binary_version(machine, scope, path).await? == TMUX_VERSION,
        "Expected tmux 3.8"
    );
    Ok(())
}

fn check_owned_tmux(scope: &Scope, intent: &Intent) -> Result<()> {
    ensure!(
        executable_identity(&intent.tmux, scope.uid)? == intent.tmux_identity,
        "Installed tmux executable changed"
    );
    Ok(())
}

async fn check_owned_tmux_binary(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
) -> Result<()> {
    check_owned_tmux(scope, intent)?;
    check_tmux_binary(machine, scope, &intent.tmux).await
}

async fn find_tmux(
    machine: &impl Machine,
    scope: &Scope,
    observed: &mut Option<String>,
) -> Result<PathBuf> {
    timeout(COMMAND_TIMEOUT + PROBE_TIMEOUT, async {
        for dir in std::env::split_paths(&scope.path()) {
            if let Ok(path) = dir.join("tmux").canonicalize()
                && let Ok(version) = tmux_binary_version(machine, scope, &path).await
            {
                if version == TMUX_VERSION {
                    *observed = Some(version);
                    return Ok(path);
                }
                observed.get_or_insert(version);
            }
        }
        bail!("Qualified tmux 3.8 unavailable")
    })
    .await?
}

#[derive(Clone, Debug, Eq, PartialEq)]
struct TmuxServer {
    pid: u32,
    start: u64,
    generation: Option<Uuid>,
    birth: u64,
    socket: LocalFileIdentity,
}

impl TmuxServer {
    fn verify_endpoint(
        &self,
        machine: &impl Machine,
        scope: &Scope,
        intent: &Intent,
    ) -> Result<()> {
        check_owned_tmux(scope, intent)?;
        let socket = scope.run().join("tmux.sock");
        private_socket(&socket, scope.uid, &[0o600, 0o700])?;
        let process = machine.process(self.pid)?;
        ensure!(
            file_identity(&fs::symlink_metadata(&socket)?) == self.socket
                && process.birth == self.birth
                && process.executable == intent.tmux,
            "Dedicated tmux instance changed"
        );
        Ok(())
    }
}

async fn tmux_server(machine: &impl Machine, scope: &Scope, intent: &Intent) -> Result<TmuxServer> {
    let (version, server) = observe_tmux_server(machine, scope, intent).await?;
    ensure!(version == TMUX_VERSION, "Expected dedicated tmux 3.8");
    Ok(server)
}

async fn observe_tmux_server(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
) -> Result<(String, TmuxServer)> {
    check_owned_tmux(scope, intent)?;
    let socket = scope.run().join("tmux.sock");
    private_socket(&socket, scope.uid, &[0o600, 0o700])?;
    let identity = file_identity(&fs::symlink_metadata(&socket)?);
    let peer = timeout(PROBE_TIMEOUT, UnixStream::connect(&socket))
        .await??
        .peer_cred()?;
    let pid = peer
        .pid()
        .and_then(|pid| u32::try_from(pid).ok())
        .context("Missing tmux peer PID")?;
    ensure!(peer.uid() == scope.uid, "Unexpected tmux peer");
    let observed = machine.process(pid)?;
    ensure!(
        observed.executable == intent.tmux,
        "Unexpected tmux server executable"
    );
    let output = machine
        .run(
            &intent.tmux,
            &[
                OsStr::new("-N"),
                OsStr::new("-S"),
                socket.as_os_str(),
                OsStr::new("display-message"),
                OsStr::new("-p"),
                OsStr::new(TMUX_SERVER_FORMAT),
            ],
            scope,
        )
        .await?;
    check_owned_tmux(scope, intent)?;
    private_socket(&socket, scope.uid, &[0o600, 0o700])?;
    ensure!(
        file_identity(&fs::symlink_metadata(&socket)?) == identity
            && machine.process(pid)? == observed,
        "Dedicated tmux instance changed"
    );
    parse_tmux_server(output_text(&output)?, pid, observed.birth, identity)
}

fn parse_tmux_server(
    output: &str,
    pid: u32,
    birth: u64,
    socket: LocalFileIdentity,
) -> Result<(String, TmuxServer)> {
    let fields: Vec<_> = output.trim_end().split('|').collect();
    let [version, process, start, generation] = fields.as_slice() else {
        bail!("Unrecognized dedicated tmux observation");
    };
    ensure!(process.parse::<u32>()? == pid, "Dedicated tmux PID changed");
    let start = start.parse::<u64>()?;
    ensure!(start > 0, "Missing dedicated tmux start time");
    let generation = if generation.is_empty() {
        None
    } else {
        Some(Uuid::parse_str(generation)?)
    };
    Ok((
        observed_tmux_version(version)?,
        TmuxServer {
            pid,
            start,
            generation,
            birth,
            socket,
        },
    ))
}

fn kernel_pid(stream: &UnixStream, uid: u32) -> Result<u32> {
    let peer = stream.peer_cred()?;
    ensure!(peer.uid() == uid, "Unexpected health peer UID");
    peer.pid()
        .and_then(|pid| u32::try_from(pid).ok())
        .filter(|pid| *pid > 0)
        .context("Missing health peer PID")
}

async fn identify(stream: &mut UnixStream) -> Result<InstalledAgentIdentity> {
    let message = InstalledAgentMessage {
        installed: InstalledAgentRequest::Identify {},
    };
    let response: InstalledAgentMessage<InstalledAgentReply> =
        timeout(PROBE_TIMEOUT, exchange_on_connection(stream, &message)).await??;
    match response.installed {
        InstalledAgentReply::Identity { identity } => Ok(identity),
        _ => bail!("Installed agent identity unavailable"),
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct AgentRegistration {
    identity: InstalledAgentIdentity,
    startup_socket: LocalFileIdentity,
    health_socket: LocalFileIdentity,
}

impl AgentRegistration {
    async fn reprove(&self, machine: &impl Machine, scope: &Scope, intent: &Intent) -> Result<()> {
        ensure!(
            prove_agent(machine, scope, intent).await?.registration == *self,
            "Installed agent registration changed"
        );
        Ok(())
    }

    fn verify(
        &self,
        machine: &impl Machine,
        scope: &Scope,
        intent: &Intent,
        jobs: &Jobs,
    ) -> Result<()> {
        let identity = self.identity;
        ensure!(
            jobs.agent == Job::Loaded(Some(identity.pid)),
            "Installed agent changed at the service action"
        );
        let process = machine.process(identity.pid)?;
        ensure!(
            process.birth == identity.birth
                && process.executable == helper_path(scope, &intent.helper.digest)
                && machine.working_directory(identity.pid)? == identity.run,
            "Installed agent process changed"
        );
        ensure!(
            registration_socket_identity(scope, self.identity.registration)? == self.startup_socket
                && health_socket_identity(scope)? == Some(self.health_socket),
            "Installed agent registration sockets changed"
        );
        Ok(())
    }
}

struct AgentConnection {
    registration: AgentRegistration,
    stream: UnixStream,
}

impl AgentConnection {
    async fn restart(&mut self) -> Result<InstalledAgentReply> {
        let message = InstalledAgentMessage {
            installed: InstalledAgentRequest::Restart {
                identity: self.registration.identity,
            },
        };
        let reply: InstalledAgentMessage<InstalledAgentReply> = timeout(
            PROBE_TIMEOUT,
            exchange_on_connection(&mut self.stream, &message),
        )
        .await??;
        Ok(reply.installed)
    }
}

async fn observe_agent(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
    registration: Option<InstalledAgentIdentity>,
) -> Result<(InstalledAgentIdentity, UnixStream)> {
    let run = scope.run();
    let mut health = timeout(PROBE_TIMEOUT, agent_connection(&run)).await??;
    let pid = kernel_pid(&health, scope.uid)?;
    let observed = machine.process(pid)?;
    let helper = helper_path(scope, &intent.helper.digest);
    ensure!(
        observed.executable == helper,
        "Unexpected health executable"
    );
    check_staged(scope, &observed.executable, &intent.helper, 0o500)?;
    let response: Response = timeout(
        PROBE_TIMEOUT,
        exchange_on_connection(&mut health, &Request::Health {}),
    )
    .await??;
    ensure!(
        matches!(response, Response::Health { agent_pid, remote_execution_enabled: false } if agent_pid == pid),
        "Invalid installed health response"
    );

    let mut stream = timeout(PROBE_TIMEOUT, agent_connection(&run)).await??;
    ensure!(
        kernel_pid(&stream, scope.uid)? == pid,
        "Health peer changed"
    );
    let identity = identify(&mut stream).await?;
    ensure!(
        identity.registration == intent.registration
            && !identity.instance.is_nil()
            && identity.pid == pid
            && identity.birth == observed.birth
            && identity.support == intent.support
            && identity.run == intent.run
            && identity.helper == intent.helper.identity
            && identity.tmux == intent.tmux_identity
            && registration.is_none_or(|proof| proof == identity)
            && machine.working_directory(pid)? == intent.run
            && machine.process(pid)? == observed
            && scope.identities()? == (intent.support, intent.run),
        "Installed agent process or registration changed"
    );
    Ok((identity, stream))
}

fn registration_socket_identity(scope: &Scope, registration: Uuid) -> Result<LocalFileIdentity> {
    let address = startup_socket(&scope.run(), registration);
    private_socket(&address, scope.uid, &[0o600])?;
    Ok(file_identity(&fs::symlink_metadata(address)?))
}

async fn prove_agent(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
) -> Result<AgentConnection> {
    let address = startup_socket(&scope.run(), intent.registration);
    let startup_socket = registration_socket_identity(scope, intent.registration)?;
    let health_socket =
        health_socket_identity(scope)?.context("Missing installed health socket")?;
    let mut proof = timeout(PROBE_TIMEOUT, UnixStream::connect(address)).await??;
    machine.launchd_listener(&proof)?;
    let identity = identify(&mut proof).await?;
    let (_, stream) = observe_agent(machine, scope, intent, Some(identity)).await?;
    let current = jobs(machine, scope).await?;
    let registration = AgentRegistration {
        identity,
        startup_socket,
        health_socket,
    };
    registration.verify(machine, scope, intent, &current)?;
    Ok(AgentConnection {
        registration,
        stream,
    })
}

async fn registration_agent(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
    job: Job,
) -> Result<Option<AgentRegistration>> {
    if job == Job::Absent {
        require_agent_vacant(machine, scope, intent).await?;
        return Ok(None);
    }
    let Job::Loaded(Some(pid)) = job else {
        bail!("Agent job has no corroborated PID");
    };
    let (observed, _) = observe_agent(machine, scope, intent, None).await?;
    ensure!(observed.pid == pid, "Agent is outside the fixed job");
    let proved = prove_agent(machine, scope, intent).await?.registration;
    ensure!(proved.identity == observed, "Agent registration changed");
    Ok(Some(proved))
}

async fn connect_to_instance(
    machine: &impl Machine,
    scope: &Scope,
    agent: InstalledAgentIdentity,
) -> Result<UnixStream> {
    let stream = agent_connection(&scope.run()).await?;
    let pid = kernel_pid(&stream, scope.uid)?;
    ensure!(
        pid == agent.pid && machine.process(pid)?.birth == agent.birth,
        "Installed agent changed during observation"
    );
    Ok(stream)
}

async fn catalog_ready(
    machine: &impl Machine,
    scope: &Scope,
    agent: InstalledAgentIdentity,
) -> std::result::Result<(), ProductIssue> {
    let probe = async {
        let mut stream = connect_to_instance(machine, scope, agent).await?;
        machine.catalog_probe(&mut stream).await
    };
    match timeout(PROBE_TIMEOUT, probe).await {
        Ok(Ok(ProductResponse::Ready {})) => Ok(()),
        Ok(Ok(ProductResponse::Blocked { issue })) => Err(issue),
        _ => Err(ProductIssue::CatalogUnavailable),
    }
}

#[derive(Debug, Ord, PartialOrd, Eq, PartialEq)]
struct LiveRuntime {
    session: Uuid,
    runtime: Uuid,
    operation: Uuid,
    workspace: Uuid,
    pane: String,
    pid: u32,
    birth: u64,
}

impl LiveRuntime {
    fn shares_identity_with(&self, runtime: &Runtime) -> bool {
        self.session == runtime.session_id
            || self.runtime == runtime.runtime_id
            || Some(self.operation) == runtime.operation_id
            || self.pane == runtime.pane_id
            || (!runtime.exited && runtime.pane_pid == Some(self.pid))
    }
}

fn process_absent(pid: u32) -> bool {
    // @security: Treat ESRCH as proof that the positive PID is absent.
    const ESRCH: i32 = 3;
    unsafe extern "C" {
        fn kill(pid: i32, signal: i32) -> i32;
    }
    let Ok(pid) = i32::try_from(pid) else {
        return false;
    };
    if pid <= 0 {
        return false;
    }
    // @security: SAFETY: Signal zero only observes process existence.
    let result = unsafe { kill(pid, 0) };
    result == -1 && io::Error::last_os_error().raw_os_error() == Some(ESRCH)
}

async fn managed_runtimes(
    machine: &impl Machine,
    scope: &Scope,
    agent: InstalledAgentIdentity,
    original: &[LiveRuntime],
) -> Result<Vec<LiveRuntime>> {
    let response = timeout(INVENTORY_TIMEOUT, async {
        let mut stream = connect_to_instance(machine, scope, agent).await?;
        exchange_on_connection(&mut stream, &Request::List {}).await
    })
    .await??;
    let Response::Runtimes { runtimes } = response else {
        bail!("Current managed runtime observations unavailable");
    };
    let mut live = Vec::new();
    let mut matched = Vec::new();
    for runtime in runtimes {
        let mut originals = original
            .iter()
            .filter(|row| row.shares_identity_with(&runtime));
        let previous = originals.next();
        if let Some(row) = previous {
            ensure!(
                originals.next().is_none()
                    && !matched.contains(&row)
                    && runtime.origin == RuntimeOrigin::Managed
                    && row.session == runtime.session_id
                    && row.runtime == runtime.runtime_id
                    && Some(row.operation) == runtime.operation_id
                    && Some(row.workspace) == runtime.workspace_id
                    && row.pane == runtime.pane_id
                    && (runtime.pane_pid == Some(row.pid)
                        || (runtime.exited && runtime.pane_pid.is_none())),
                "A managed runtime changed or has conflicting inventory"
            );
            matched.push(row);
        }
        if runtime.origin != RuntimeOrigin::Managed || runtime.exited {
            continue;
        }
        let pid = runtime
            .pane_pid
            .context("Managed runtime PID unavailable")?;
        #[cfg(all(test, debug_assertions))]
        if let Some(row) = previous {
            machine.before_repair_runtime_process(scope, row).await;
        }
        // @contract: Process-identity mismatches remain distinct from absent birth data.
        let process = match machine.process(pid) {
            Ok(process) => process,
            Err(error)
                if previous.is_some()
                    && error.to_string() == "Process birth unavailable"
                    && process_absent(pid) =>
            {
                // @invariant: The replacement must independently confirm an exact exit.
                continue;
            }
            Err(error) => return Err(error),
        };
        let observed = LiveRuntime {
            session: runtime.session_id,
            runtime: runtime.runtime_id,
            operation: runtime
                .operation_id
                .context("Managed operation unavailable")?,
            workspace: runtime
                .workspace_id
                .context("Managed workspace unavailable")?,
            pane: runtime.pane_id.clone(),
            pid,
            birth: process.birth,
        };
        ensure!(
            previous.is_none_or(|row| *row == observed)
                && !live
                    .iter()
                    .any(|row: &LiveRuntime| row.shares_identity_with(&runtime)),
            "A managed runtime changed or has conflicting inventory"
        );
        live.push(observed);
    }
    live.sort_unstable();
    Ok(live)
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ProductEnvelope<T> {
    product: T,
}

async fn desktop_session_on_connection(
    stream: &mut UnixStream,
    request: DesktopSessionRequest,
) -> Result<DesktopSessionResponse> {
    let reply: ProductEnvelope<ProductResponse> = exchange_on_connection(
        stream,
        &ProductEnvelope {
            product: ProductRequest::DesktopSession { request },
        },
    )
    .await?;
    match reply.product {
        ProductResponse::DesktopSession { response } => Ok(response),
        ProductResponse::Blocked { issue } => Ok(DesktopSessionResponse::Blocked { issue }),
        _ => bail!("Unexpected installed desktop response"),
    }
}

async fn desktop_session_on_instance(
    machine: &impl Machine,
    scope: &Scope,
    agent: InstalledAgentIdentity,
    request: DesktopSessionRequest,
) -> Result<DesktopSessionResponse> {
    let mut stream = connect_to_instance(machine, scope, agent).await?;
    desktop_session_on_connection(&mut stream, request).await
}

fn history_before(session: Uuid) -> Option<String> {
    // @contract: Cursor is exclusive; nil is invalid.
    session
        .as_u128()
        .checked_sub(1)
        .filter(|value| *value != 0)
        .map(|value| Uuid::from_u128(value).simple().to_string())
}

async fn verify_exited_runtime(
    machine: &impl Machine,
    scope: &Scope,
    agent: InstalledAgentIdentity,
    runtime: &LiveRuntime,
) -> Result<()> {
    let response = desktop_session_on_instance(
        machine,
        scope,
        agent,
        DesktopSessionRequest::History {
            cursor: history_before(runtime.session),
        },
    )
    .await?;
    let rows = match response {
        DesktopSessionResponse::History { rows, .. } => rows,
        DesktopSessionResponse::Blocked { issue } => {
            bail!("Exact managed History blocked: {issue:?}")
        }
        _ => bail!("Unexpected managed History response"),
    };
    // @contract: The exclusive predecessor cursor places the exact Session first.
    let (row, later) = rows
        .split_first()
        .context("Exact managed History row missing")?;
    // @security: History must corroborate the immutable launch attempt from before Restart.
    ensure!(
        row.origin == HistoryOrigin::Managed
            && row.session_id == runtime.session
            && row.runtime_id == Some(runtime.runtime)
            && row.workspace_id == Some(runtime.workspace)
            && row.operation_id == Some(runtime.operation)
            && row.observation == HistoryObservation::ConfirmedExited
            && row.stop_operation.is_none_or(|stop| {
                stop.operation.session_id == runtime.session
                    && stop.operation.runtime_id == runtime.runtime
                    && !stop.operation.mutation_id.is_nil()
            })
            && !later.iter().any(|other| {
                other.session_id == runtime.session
                    || other.runtime_id == Some(runtime.runtime)
                    || other.operation_id == Some(runtime.operation)
            }),
        "A missing managed runtime has no exact confirmed exit in History"
    );
    Ok(())
}

#[derive(Debug, Eq, PartialEq)]
struct ServiceInstance {
    agent: AgentRegistration,
    tmux: TmuxServer,
}

#[derive(Debug, Eq, PartialEq)]
pub(crate) struct FreshAction {
    record: Record,
    instance: ServiceInstance,
    catalog_path: PathBuf,
}

impl FreshAction {
    async fn check_instance(&self, machine: &impl Machine, scope: &Scope) -> Result<()> {
        let intent = &self.record.intent;
        let agent = &self.instance.agent;
        agent.reprove(machine, scope, intent).await?;
        let current = check_running_tmux(machine, scope, intent, &self.instance.tmux).await?;
        agent.verify(machine, scope, intent, &current)
    }

    fn check_record(&self, scope: &Scope) -> Result<()> {
        let intent = &self.record.intent;
        ensure!(
            read_record(scope)?.as_ref() == Some(&self.record)
                && definition_exists(scope, AGENT, &intent.agent_definition)?
                && definition_exists(scope, TMUX, &intent.tmux_definition)?
                && self.record.catalog.as_ref()
                    == Some(&CatalogIdentity::read(&self.catalog_path)?),
            "Installed catalog or service record changed"
        );
        Ok(())
    }
}

pub struct InstalledServices {
    bundle_resources: Option<PathBuf>,
    paths: OnceLock<BridgePaths>,
    #[cfg(all(test, debug_assertions))]
    fixture: Option<tests::FixtureContext>,
}

impl InstalledServices {
    pub fn new(bundle_resources: Option<PathBuf>) -> Self {
        Self {
            bundle_resources,
            paths: OnceLock::new(),
            #[cfg(all(test, debug_assertions))]
            fixture: None,
        }
    }

    pub fn is_marked(resource_dir: &Path) -> bool {
        fs::symlink_metadata(resource_dir.join(APP_MARKER)).is_ok()
    }

    pub(crate) fn paths(&self) -> Result<&BridgePaths> {
        let paths = self
            .paths
            .get()
            .context("Очікуємо налаштування локальних служб.")?;
        paths.validate()?;
        Ok(paths)
    }

    fn bind(&self, scope: &Scope, intent: &Intent) -> Result<()> {
        let paths = BridgePaths {
            run: scope.run(),
            tmux: intent.tmux.clone(),
            run_identity: intent.run,
            tmux_identity: intent.tmux_identity,
            registration: intent.registration,
        };
        ensure!(
            self.paths.get_or_init(|| paths.clone()) == &paths,
            "Installed bridge scope changed"
        );
        Ok(())
    }

    fn resources(&self) -> Result<&Path> {
        let resources = self
            .bundle_resources
            .as_deref()
            .context("Installed app bundle unavailable")?;
        ensure!(
            resources.canonicalize()? == resources,
            "Invalid bundle resources"
        );
        let (marker, _) = read_file(&resources.join(APP_MARKER), 50, |meta| {
            meta.mode() & 0o022 == 0
        })?;
        ensure!(
            marker == b"remote-sessions installed services v1\n",
            "Installed bundle marker is invalid"
        );
        Ok(resources)
    }

    pub async fn status(&self) -> ServiceStatus {
        #[cfg(all(test, debug_assertions))]
        if let Some(fixture) = &self.fixture {
            return self.observe(&fixture.machine, &fixture.scope).await;
        }
        let Ok(scope) = Scope::account() else {
            return ServiceStatus::empty(SetupState::Blocked, Some(ServiceIssue::StateUnsafe));
        };
        self.observe(&System, &scope).await
    }

    async fn observe(&self, machine: &impl Machine, scope: &Scope) -> ServiceStatus {
        if self.resources().is_err() {
            return ServiceStatus::empty(
                SetupState::Blocked,
                Some(ServiceIssue::BundleUnavailable),
            );
        }
        match read_scoped_record(scope) {
            Ok(Some(record)) => self
                .observe_owned(machine, scope, &record, true)
                .await
                .map(|(status, _)| status)
                .unwrap_or_else(|error| {
                    eprintln!("Installed services status: {error:#}");
                    ServiceStatus::empty(SetupState::Blocked, Some(ServiceIssue::StateUnsafe))
                }),
            Ok(None) if self.paths.get().is_none() => {
                if fresh_paths(scope).is_err() {
                    return ServiceStatus::empty(
                        SetupState::Blocked,
                        Some(ServiceIssue::StateUnsafe),
                    );
                }
                if !jobs(machine, scope)
                    .await
                    .is_ok_and(|state| require_vacant(&state).is_ok())
                {
                    return ServiceStatus::empty(
                        SetupState::Blocked,
                        Some(ServiceIssue::LabelOccupied),
                    );
                }
                let mut status = ServiceStatus::empty(SetupState::Required, None);
                status.tmux_binary_ready =
                    find_tmux(machine, scope, &mut status.tmux_binary_version)
                        .await
                        .is_ok();
                status.can_setup = status.tmux_binary_ready && self.bundle_assets().is_ok();
                if status.can_setup {
                    if !jobs(machine, scope)
                        .await
                        .is_ok_and(|state| require_vacant(&state).is_ok())
                    {
                        status.setup = SetupState::Blocked;
                        status.can_setup = false;
                        status.issue = Some(ServiceIssue::LabelOccupied);
                        return status;
                    }
                    status.can_setup = fresh_paths(scope).is_ok();
                }
                if !status.can_setup {
                    status.issue = Some(if status.tmux_binary_ready {
                        ServiceIssue::StateUnsafe
                    } else {
                        ServiceIssue::TmuxRequired
                    });
                }
                status
            }
            Ok(None) => ServiceStatus::empty(SetupState::Blocked, Some(ServiceIssue::StateUnsafe)),
            Err(error) => {
                eprintln!("Installed service record: {error:#}");
                ServiceStatus::empty(SetupState::Blocked, Some(ServiceIssue::StateUnsafe))
            }
        }
    }

    async fn observe_owned(
        &self,
        machine: &impl Machine,
        scope: &Scope,
        record: &Record,
        observe_repair: bool,
    ) -> Result<(ServiceStatus, Option<ServiceInstance>)> {
        let intent = &record.intent;
        let mut status = ServiceStatus::empty(
            if record.complete {
                SetupState::Complete
            } else {
                SetupState::Incomplete
            },
            None,
        );
        let (binary, server) = tokio::join!(
            async {
                check_owned_tmux(scope, intent)?;
                tmux_binary_version(machine, scope, &intent.tmux).await
            },
            async {
                intent.validate_tmux(scope)?;
                observe_tmux_server(machine, scope, intent).await
            },
        );
        let state = jobs(machine, scope).await;
        status.observe_tmux(binary.ok(), server.as_ref().ok());
        let server = server.ok();
        let agent_intent = intent.validate_agent(scope);
        let tmux_intent = intent.validate_tmux(scope);
        if agent_intent.is_ok() && tmux_intent.is_ok() {
            self.bind(scope, intent)?;
        }
        let agent_definition =
            agent_intent.and_then(|()| definition_exists(scope, AGENT, &intent.agent_definition));
        let tmux_definition =
            tmux_intent.and_then(|()| definition_exists(scope, TMUX, &intent.tmux_definition));
        if matches!(&tmux_definition, Ok(true))
            && let Ok(state) = &state
        {
            status.qualify_tmux_server(
                server
                    .as_ref()
                    .filter(|(_, server)| server.verify_endpoint(machine, scope, intent).is_ok()),
                state.tmux,
            );
        }
        let (agent_definition, tmux_definition) = match (agent_definition, tmux_definition) {
            (Ok(agent), Ok(tmux)) if !record.complete || (agent && tmux) => (agent, tmux),
            (agent, tmux) => {
                if let Err(error) = agent.and(tmux) {
                    eprintln!("Installed service definition: {error:#}");
                }
                if observe_repair
                    && status.tmux_server_ready
                    && let Some((_, server)) = &server
                {
                    let proof = running_tmux_proof(machine, scope, intent, server).await;
                    status.tmux_server_version = proof.version;
                    status.tmux_server_ready = proof.qualified.is_ok();
                }
                status.setup = SetupState::Blocked;
                status.issue = Some(ServiceIssue::StateUnsafe);
                return Ok((status, None));
            }
        };
        let registration = async {
            let state = state?;
            let agent = registration_agent(machine, scope, intent, state.agent).await?;
            ensure!(
                agent.is_none() || agent_definition,
                "Missing owned agent definition"
            );
            Ok::<_, anyhow::Error>((state, agent))
        }
        .await;
        let Ok((state, agent)) = registration else {
            if observe_repair
                && status.tmux_server_ready
                && let Some((_, server)) = &server
            {
                status.tmux_server_ready = check_running_tmux(machine, scope, intent, server)
                    .await
                    .is_ok();
            }
            status.setup = SetupState::Blocked;
            status.issue = Some(ServiceIssue::LabelOccupied);
            return Ok((status, None));
        };
        status.agent_ready = agent.is_some();
        let path = machine.catalog_path(scope);
        let catalog_matches_record = || {
            path.as_ref()
                .ok()
                .and_then(|path| CatalogIdentity::read(path).ok())
                .is_some_and(|identity| record.catalog.as_ref() == Some(&identity))
        };
        let revision = agent.and_then(|_| {
            path.as_ref()
                .ok()
                .and_then(|path| LiveCatalogRevision::read(path).ok())
        });
        let live_catalog_current = || {
            catalog_matches_record()
                && revision
                    .as_ref()
                    .zip(path.as_ref().ok())
                    .is_some_and(|(revision, path)| revision.verify_at(path).is_ok())
        };
        let mut vacant_catalog_proof = None;
        let catalog_intact;
        if let Some(agent) = agent {
            let readiness = catalog_ready(machine, scope, agent.identity).await;
            catalog_intact = live_catalog_current();
            match readiness {
                Ok(()) if catalog_intact => status.catalog_ready = true,
                Ok(()) => status.catalog_issue = Some(ProductIssue::CatalogUnsafe),
                Err(issue) => status.catalog_issue = Some(issue),
            }
        } else if let (Ok(path), Some(catalog)) = (&path, &record.catalog) {
            vacant_catalog_proof = lock_unrecorded_catalog(path).await.ok();
            catalog_intact = vacant_catalog_proof
                .as_ref()
                .is_some_and(|proof| catalog.verify_locked(proof).is_ok());
        } else {
            catalog_intact = false;
        }
        let setup_tmux = if state.tmux == Job::Absent {
            exists(&scope.run().join("tmux.sock")).is_ok_and(|present| !present)
        } else {
            tmux_definition && record.catalog.is_some() && status.tmux_server_ready
        };
        let mut catalog_blocked = false;
        let setup_catalog = if agent.is_some() {
            catalog_blocked = !status.catalog_ready;
            status.catalog_ready
        } else if record.catalog.is_some() {
            catalog_blocked = !catalog_intact;
            catalog_intact
        } else if !record.complete && status.tmux_binary_ready && setup_tmux {
            match unrecorded_catalog(machine, scope, intent).await {
                Ok((_, proof)) => vacant_catalog_proof = proof,
                Err(_) => catalog_blocked = true,
            }
            !catalog_blocked
        } else {
            false
        };
        status.can_setup =
            !record.complete && status.tmux_binary_ready && setup_tmux && setup_catalog;
        if observe_repair
            && catalog_intact
            && agent_definition
            && tmux_definition
            && status.tmux_binary_ready
            && status.tmux_server_ready
        {
            status.can_repair = match agent {
                Some(agent) => {
                    status.catalog_ready
                        && managed_runtimes(machine, scope, agent.identity, &[])
                            .await
                            .is_ok()
                }
                None => true,
            };
        }
        if observe_repair
            && (status.agent_ready
                || status.tmux_server_ready
                || status.can_setup
                || status.can_repair)
        {
            // Recheck the services after catalog readiness and Runtime observation.
            let registration = match agent {
                Some(agent) => agent.reprove(machine, scope, intent).await.map(|()| None),
                None => require_agent_vacant(machine, scope, intent)
                    .await
                    .map(|(_, vacancy)| Some(vacancy)),
            };
            let (current, tmux_current) = if status.tmux_server_ready {
                let expected = &server.as_ref().expect("Qualified tmux server").1;
                let proof = running_tmux_proof(machine, scope, intent, expected).await;
                status.tmux_server_version = proof.version;
                (proof.jobs, proof.qualified.is_ok())
            } else {
                let current = jobs(machine, scope).await;
                let vacant = state.tmux == Job::Absent
                    && current
                        .as_ref()
                        .is_ok_and(|current| current.tmux == Job::Absent)
                    && exists(&scope.run().join("tmux.sock")).is_ok_and(|present| !present);
                (current, vacant)
            };
            status.tmux_server_ready &= tmux_current;
            let registration_current = match (registration, &current, agent) {
                (Ok(None), Ok(current), Some(agent)) => {
                    agent.verify(machine, scope, intent, current).is_ok()
                }
                (Ok(Some(vacancy)), Ok(current), None) => {
                    current.agent == Job::Absent && vacancy.revalidate(scope, intent).is_ok()
                }
                _ => false,
            };
            let record_current = (|| {
                Ok::<_, anyhow::Error>(
                    read_record(scope)?.as_ref() == Some(record)
                        && definition_exists(scope, AGENT, &intent.agent_definition)?
                            == agent_definition
                        && definition_exists(scope, TMUX, &intent.tmux_definition)?
                            == tmux_definition,
                )
            })()
            .unwrap_or(false);
            let catalog_current = if agent.is_some() {
                status.catalog_ready && live_catalog_current()
            } else {
                match (&record.catalog, &vacant_catalog_proof, &path) {
                    (Some(catalog), Some(proof), _) => catalog.verify_locked(proof).is_ok(),
                    (None, Some(proof), _) => proof.revalidate().is_ok(),
                    (None, None, Ok(path)) => exists(path).is_ok_and(|present| !present),
                    _ => false,
                }
            };
            status.agent_ready &= registration_current && record_current;
            if status.catalog_ready && !(status.agent_ready && catalog_current) {
                status.catalog_ready = false;
                status.catalog_issue = Some(if status.agent_ready {
                    ProductIssue::CatalogUnsafe
                } else {
                    ProductIssue::CatalogUnavailable
                });
            }
            let recovery_current =
                registration_current && record_current && tmux_current && catalog_current;
            status.can_setup &= recovery_current;
            status.can_repair &= recovery_current;
            catalog_blocked |= !catalog_current && registration_current && record_current;
            if !registration_current || !record_current {
                status.setup = SetupState::Blocked;
                status.issue = Some(if record_current {
                    ServiceIssue::LabelOccupied
                } else {
                    ServiceIssue::StateUnsafe
                });
                return Ok((status, None));
            }
        }
        status.issue = if !record.complete {
            Some(if catalog_blocked {
                ServiceIssue::CatalogBlocked
            } else {
                ServiceIssue::SetupIncomplete
            })
        } else if !status.tmux_binary_ready {
            Some(ServiceIssue::TmuxRequired)
        } else if !status.tmux_server_ready {
            Some(ServiceIssue::TmuxUnavailable)
        } else if !status.agent_ready {
            Some(ServiceIssue::AgentUnavailable)
        } else if !status.catalog_ready {
            Some(ServiceIssue::CatalogBlocked)
        } else {
            None
        };
        let instance = if status.ready() {
            agent
                .zip(server)
                .map(|(agent, (_, tmux))| ServiceInstance { agent, tmux })
        } else {
            None
        };
        Ok((status, instance))
    }

    async fn fresh_action_on(
        &self,
        machine: &impl Machine,
        scope: &Scope,
    ) -> std::result::Result<(FreshAction, LiveCatalogRevision), ProductIssue> {
        self.resources()
            .map_err(|_| ProductIssue::CatalogUnavailable)?;
        let record = read_record(scope)
            .map_err(|_| ProductIssue::CatalogUnsafe)?
            .ok_or(ProductIssue::CatalogUnconfigured)?;
        let catalog_path = machine
            .catalog_path(scope)
            .map_err(|_| ProductIssue::CatalogUnsafe)?;
        // The live agent owns the catalog lock. Carry the file revision across
        // its readiness observation and the final service checks.
        let revision = LiveCatalogRevision::read(&catalog_path);
        let (status, instance) = self
            .observe_owned(machine, scope, &record, false)
            .await
            .map_err(|_| ProductIssue::CatalogUnavailable)?;
        let action = FreshAction {
            record,
            instance: instance.ok_or(
                status
                    .catalog_issue
                    .unwrap_or(ProductIssue::CatalogUnavailable),
            )?,
            catalog_path,
        };
        action
            .check_instance(machine, scope)
            .await
            .map_err(|_| ProductIssue::CatalogUnavailable)?;
        action
            .check_record(scope)
            .map_err(|_| ProductIssue::CatalogUnsafe)?;
        let revision = revision.map_err(|_| ProductIssue::CatalogUnsafe)?;
        revision
            .verify_at(&action.catalog_path)
            .map_err(|_| ProductIssue::CatalogUnsafe)?;
        Ok((action, revision))
    }

    pub(crate) async fn fresh_action(&self) -> std::result::Result<FreshAction, ProductIssue> {
        #[cfg(all(test, debug_assertions))]
        if let Some(fixture) = &self.fixture {
            return self
                .fresh_action_on(&fixture.machine, &fixture.scope)
                .await
                .map(|(action, _)| action);
        }
        let scope = Scope::account().map_err(|_| ProductIssue::CatalogUnavailable)?;
        self.fresh_action_on(&System, &scope)
            .await
            .map(|(action, _)| action)
    }

    pub(super) async fn check_local_writer_admission(
        &self,
        view: &super::View,
        agent_pid: Option<u32>,
    ) -> Result<FreshAction> {
        let action = self.fresh_action().await.map_err(|issue| {
            anyhow::anyhow!("Installed terminal admission unavailable ({issue:?})")
        })?;
        ensure!(
            agent_pid.is_none_or(|pid| action.instance.agent.identity.pid == pid),
            "Installed terminal agent changed"
        );
        let paths = self.paths()?;
        ensure!(
            paths.run == view.directory
                && paths.tmux()? == &view.tmux
                && action.instance.tmux.generation == Some(view.terminal.target.generation),
            "Installed terminal tmux scope changed"
        );
        Ok(action)
    }

    pub(super) async fn open_local_terminal(
        &self,
        action: &FreshAction,
        runtime_id: Uuid,
        view_id: Uuid,
        check_observer: impl FnOnce() -> Result<()>,
    ) -> Result<Response> {
        async fn open(
            machine: &impl Machine,
            scope: &Scope,
            action: &FreshAction,
            runtime_id: Uuid,
            view_id: Uuid,
            check_observer: impl FnOnce() -> Result<()>,
        ) -> Result<Response> {
            let revision = LiveCatalogRevision::read(&action.catalog_path)?;
            let identity = action.instance.agent.identity;
            let mut stream = connect_to_instance(machine, scope, identity).await?;
            catalog_ready(machine, scope, identity)
                .await
                .map_err(|issue| {
                    anyhow::anyhow!("Installed terminal admission unavailable ({issue:?})")
                })?;
            action
                .check_instance(machine, scope)
                .await
                .context("Installed terminal registration changed before Open")?;
            action.check_record(scope)?;
            revision.verify_at(&action.catalog_path)?;
            check_observer()?;
            #[cfg(all(test, debug_assertions))]
            machine.desktop_mutation_dispatched();
            exchange_on_connection(
                &mut stream,
                &Request::OpenTerminal {
                    runtime_id,
                    view_id,
                },
            )
            .await
        }

        #[cfg(all(test, debug_assertions))]
        if let Some(fixture) = &self.fixture {
            return timeout(
                INVENTORY_TIMEOUT,
                open(
                    &fixture.machine,
                    &fixture.scope,
                    action,
                    runtime_id,
                    view_id,
                    check_observer,
                ),
            )
            .await?;
        }
        timeout(
            INVENTORY_TIMEOUT,
            open(
                &System,
                &Scope::account()?,
                action,
                runtime_id,
                view_id,
                check_observer,
            ),
        )
        .await?
    }

    pub(crate) async fn fresh_desktop_session(
        &self,
        request: DesktopSessionRequest,
    ) -> DesktopSessionResponse {
        async fn dispatch(
            services: &InstalledServices,
            machine: &impl Machine,
            scope: &Scope,
            request: DesktopSessionRequest,
        ) -> std::result::Result<DesktopSessionResponse, ProductIssue> {
            let (action, revision) = services.fresh_action_on(machine, scope).await?;
            timeout(Duration::from_secs(5), async {
                let identity = action.instance.agent.identity;
                let unavailable = |_| ProductIssue::CatalogUnavailable;
                let unsafe_catalog = |_| ProductIssue::CatalogUnsafe;
                let mut stream = connect_to_instance(machine, scope, identity)
                    .await
                    .map_err(unavailable)?;
                catalog_ready(machine, scope, identity).await?;
                action
                    .check_instance(machine, scope)
                    .await
                    .map_err(unavailable)?;
                action.check_record(scope).map_err(unsafe_catalog)?;
                revision
                    .verify_at(&action.catalog_path)
                    .map_err(unsafe_catalog)?;
                #[cfg(all(test, debug_assertions))]
                machine.desktop_mutation_dispatched();
                desktop_session_on_connection(&mut stream, request)
                    .await
                    .map_err(unavailable)
            })
            .await
            .map_err(|_| ProductIssue::CatalogUnavailable)?
        }
        let result = async {
            #[cfg(all(test, debug_assertions))]
            if let Some(fixture) = &self.fixture {
                return dispatch(self, &fixture.machine, &fixture.scope, request).await;
            }
            let scope = Scope::account().map_err(|_| ProductIssue::CatalogUnavailable)?;
            dispatch(self, &System, &scope, request).await
        }
        .await;
        result.unwrap_or_else(|issue| DesktopSessionResponse::Blocked { issue })
    }

    pub(crate) async fn resolve_history(
        &self,
        action: &FreshAction,
        session_id: Uuid,
        runtime_id: Uuid,
        check_generation: impl Fn() -> Result<()>,
    ) -> Result<Box<remote_sessions_host::w1_history::Route>> {
        async fn resolve(
            machine: &impl Machine,
            scope: &Scope,
            action: &FreshAction,
            session_id: Uuid,
            runtime_id: Uuid,
            check_generation: impl Fn() -> Result<()>,
        ) -> Result<Box<remote_sessions_host::w1_history::Route>> {
            let mut stream =
                connect_to_instance(machine, scope, action.instance.agent.identity).await?;
            action.check_instance(machine, scope).await?;
            action.check_record(scope)?;
            check_generation()?;
            let route =
                remote_sessions_host::w1_history::resolve_on(&mut stream, session_id, runtime_id)
                    .await?;
            action.check_instance(machine, scope).await?;
            action.check_record(scope)?;
            check_generation()?;
            Ok(route)
        }
        #[cfg(all(test, debug_assertions))]
        if let Some(fixture) = &self.fixture {
            return resolve(
                &fixture.machine,
                &fixture.scope,
                action,
                session_id,
                runtime_id,
                check_generation,
            )
            .await;
        }
        resolve(
            &System,
            &Scope::account()?,
            action,
            session_id,
            runtime_id,
            check_generation,
        )
        .await
    }

    pub(crate) async fn check_history_open(
        &self,
        action: &FreshAction,
        pin: &remote_sessions_host::w1_history::Route,
        session_id: Uuid,
        runtime_id: Uuid,
        check_generation: impl Fn() -> Result<()>,
    ) -> Result<()> {
        check_generation()?;
        let revision = LiveCatalogRevision::read(&action.catalog_path)?;
        let current = self
            .fresh_action()
            .await
            .map_err(|issue| anyhow::anyhow!("Installed W1 History unavailable ({issue:?})"))?;
        ensure!(current == *action, "Installed W1 History context changed");
        let current_pin = self
            .resolve_history(&current, session_id, runtime_id, &check_generation)
            .await?;
        ensure!(
            encode(current_pin.as_ref())? == encode(pin)?,
            "Original W1 reference changed"
        );
        revision.verify_at(&action.catalog_path)?;
        check_generation()
    }

    pub async fn setup(&self) -> ServiceStatus {
        self.action(false).await
    }

    pub async fn repair(&self) -> ServiceStatus {
        self.action(true).await
    }

    async fn action(&self, repair: bool) -> ServiceStatus {
        #[cfg(all(test, debug_assertions))]
        if let Some(fixture) = &self.fixture {
            return self
                .action_on(&fixture.machine, &fixture.scope, repair)
                .await;
        }
        let Ok(scope) = Scope::account() else {
            return ServiceStatus::empty(SetupState::Blocked, Some(ServiceIssue::StateUnsafe));
        };
        self.action_on(&System, &scope, repair).await
    }

    async fn action_on(
        &self,
        machine: &impl Machine,
        scope: &Scope,
        repair: bool,
    ) -> ServiceStatus {
        let result = if repair {
            self.repair_owned(machine, scope).await
        } else {
            self.setup_owned(machine, scope).await
        };
        let mut status = self.observe(machine, scope).await;
        if let Err((issue, error)) = result {
            eprintln!("Installed service action {issue:?}: {error:#}");
            status.issue = Some(issue);
            if matches!(
                issue,
                ServiceIssue::LabelOccupied | ServiceIssue::RepairUnverified
            ) {
                status.can_setup = false;
                status.can_repair = false;
            }
        }
        status
    }

    fn bundle_assets(&self) -> Result<(Vec<u8>, Vec<u8>)> {
        let sources = self.resources()?;
        let asset = |name: &str, limit, is_executable: bool| -> Result<Vec<u8>> {
            let (bytes, _) = read_file(&sources.join(name), limit, |meta| {
                meta.mode() & 0o022 == 0 && (!is_executable || meta.mode() & 0o111 != 0)
            })?;
            ensure!(!bytes.is_empty(), "Empty bundle resource");
            Ok(bytes)
        };
        Ok((
            asset("host-agent", HELPER_LIMIT, true)?,
            asset("tmux.conf", RECORD_LIMIT, false)?,
        ))
    }

    fn prepare(&self, scope: &Scope, tmux: PathBuf) -> Result<Record> {
        let (helper, config) = self.bundle_assets()?;
        let helper_digest = digest(&helper)?;
        let config_digest = digest(&config)?;
        let helpers = scope.root().join("helpers");
        create_directory(&helpers, 0o700)?;
        directory(&helpers, scope.uid, true)?;
        let helper = stage(
            scope,
            &helper_path(scope, &helper_digest),
            &helper,
            helper_digest,
            0o500,
        )?;
        let config = stage(
            scope,
            &config_path(scope, &config_digest),
            &config,
            config_digest,
            0o400,
        )?;
        let (support, run) = scope.identities()?;
        let registration = Uuid::new_v4();
        let tmux_identity = executable_identity(&tmux, scope.uid)?;
        let mut intent = Intent {
            support,
            run,
            registration,
            socket_entry: startup_socket_name(registration),
            socket_basename: startup_socket(&scope.run(), registration)
                .file_name()
                .unwrap()
                .to_owned(),
            tmux,
            tmux_identity,
            helper,
            config,
            agent_definition: String::new(),
            tmux_definition: String::new(),
        };
        intent.agent_definition = intent.agent_definition(scope)?;
        intent.tmux_definition = intent.tmux_definition(scope)?;
        let record = Record {
            intent,
            catalog: None,
            complete: false,
        };
        save_record(scope, &record, false)?;
        Ok(record)
    }

    async fn setup_owned(&self, machine: &impl Machine, scope: &Scope) -> ActionResult {
        self.resources()
            .map_err(fault(ServiceIssue::BundleUnavailable))?;
        let existing = read_record(scope).map_err(fault(ServiceIssue::StateUnsafe))?;
        let candidate = if existing.is_none() {
            fresh_paths(scope).map_err(fault(ServiceIssue::StateUnsafe))?;
            require_vacant(
                &jobs(machine, scope)
                    .await
                    .map_err(fault(ServiceIssue::LabelOccupied))?,
            )
            .map_err(fault(ServiceIssue::LabelOccupied))?;
            Some(
                find_tmux(machine, scope, &mut None)
                    .await
                    .map_err(fault(ServiceIssue::TmuxRequired))?,
            )
        } else {
            None
        };
        scope
            .prepare_root()
            .map_err(fault(ServiceIssue::StateUnsafe))?;
        let _lock = setup_lock(scope).map_err(fault(ServiceIssue::ActionBusy))?;
        let state = jobs(machine, scope)
            .await
            .map_err(fault(ServiceIssue::LabelOccupied))?;
        let mut record = match read_record(scope).map_err(fault(ServiceIssue::StateUnsafe))? {
            Some(record) => record,
            None => {
                fresh_paths(scope).map_err(fault(ServiceIssue::StateUnsafe))?;
                require_vacant(&state).map_err(fault(ServiceIssue::LabelOccupied))?;
                let tmux = candidate
                    .context("Owned service record disappeared")
                    .map_err(fault(ServiceIssue::StateUnsafe))?;
                self.prepare(scope, tmux)
                    .map_err(fault(ServiceIssue::StateUnsafe))?
            }
        };
        self.bind(scope, &record.intent)
            .map_err(fault(ServiceIssue::StateUnsafe))?;
        check_owned_tmux_binary(machine, scope, &record.intent)
            .await
            .map_err(fault(ServiceIssue::TmuxRequired))?;

        let has_agent = definition_exists(scope, AGENT, &record.intent.agent_definition)
            .map_err(fault(ServiceIssue::StateUnsafe))?;
        let has_tmux = definition_exists(scope, TMUX, &record.intent.tmux_definition)
            .map_err(fault(ServiceIssue::StateUnsafe))?;
        let agent = registration_agent(machine, scope, &record.intent, state.agent)
            .await
            .map_err(fault(ServiceIssue::LabelOccupied))?;
        let live_revision = if let Some(agent) = agent {
            require(
                has_agent && record.catalog.is_some(),
                "No installed agent definition",
            )
            .map_err(fault(ServiceIssue::LabelOccupied))?;
            let path = machine
                .catalog_path(scope)
                .map_err(fault(ServiceIssue::CatalogBlocked))?;
            require(
                record.catalog.as_ref()
                    == Some(
                        &CatalogIdentity::read(&path)
                            .map_err(fault(ServiceIssue::CatalogBlocked))?,
                    ),
                "Owned catalog changed",
            )
            .map_err(fault(ServiceIssue::CatalogBlocked))?;
            let revision =
                LiveCatalogRevision::read(&path).map_err(fault(ServiceIssue::CatalogBlocked))?;
            catalog_ready(machine, scope, agent.identity)
                .await
                .map_err(|issue| (ServiceIssue::CatalogBlocked, anyhow::anyhow!("{issue:?}")))?;
            Some(revision)
        } else {
            None
        };
        let previous_server = if state.tmux != Job::Absent {
            require(
                has_tmux && record.catalog.is_some(),
                "No installed tmux definition",
            )
            .map_err(fault(ServiceIssue::LabelOccupied))?;
            let server = tmux_server(machine, scope, &record.intent)
                .await
                .map_err(fault(ServiceIssue::LabelOccupied))?;
            require(
                state.tmux == Job::Loaded(Some(server.pid)),
                "Dedicated tmux is outside the owned label",
            )
            .map_err(fault(ServiceIssue::LabelOccupied))?;
            Some(server)
        } else {
            require(
                !exists(&scope.run().join("tmux.sock"))
                    .map_err(fault(ServiceIssue::StateUnsafe))?,
                "Unexpected dedicated tmux socket",
            )
            .map_err(fault(ServiceIssue::LabelOccupied))?;
            None
        };

        let (catalog_path, catalog, mut catalog_proof) = self
            .prepare_catalog(machine, scope, &mut record, agent.is_none())
            .await
            .map_err(fault(ServiceIssue::CatalogBlocked))?;
        if record.complete {
            require(
                state.agent != Job::Absent && state.tmux != Job::Absent,
                "Explicit repair or Recheck required",
            )
            .map_err(fault(ServiceIssue::AgentUnavailable))?;
        }
        provision_definition(scope, TMUX, &record.intent.tmux_definition)
            .map_err(fault(ServiceIssue::StateUnsafe))?;
        provision_definition(scope, AGENT, &record.intent.agent_definition)
            .map_err(fault(ServiceIssue::StateUnsafe))?;

        let verify_record = |proof: Option<&UnrecordedInstalledCatalog>| -> ActionResult {
            self.check_action_record(scope, &record)
                .map_err(fault(ServiceIssue::StateUnsafe))?;
            match proof {
                Some(proof) => catalog.verify_locked(proof),
                None => catalog.verify_at(&catalog_path),
            }
            .map_err(fault(ServiceIssue::CatalogBlocked))
        };
        let server = if let Some(server) = previous_server {
            server
        } else {
            let (current, vacancy) = if let Some(agent) = agent {
                agent
                    .reprove(machine, scope, &record.intent)
                    .await
                    .map_err(fault(ServiceIssue::LabelOccupied))?;
                (
                    jobs(machine, scope)
                        .await
                        .map_err(fault(ServiceIssue::LabelOccupied))?,
                    None,
                )
            } else {
                let (current, vacancy) = require_agent_vacant(machine, scope, &record.intent)
                    .await
                    .map_err(fault(ServiceIssue::LabelOccupied))?;
                (current, Some(vacancy))
            };
            verify_record(catalog_proof.as_ref())?;
            if let Some(revision) = &live_revision {
                revision
                    .verify_at(&catalog_path)
                    .map_err(fault(ServiceIssue::CatalogBlocked))?;
            }
            if let Some(vacancy) = vacancy {
                vacancy
                    .revalidate(scope, &record.intent)
                    .map_err(fault(ServiceIssue::LabelOccupied))?;
            }
            if let Some(agent) = agent {
                agent
                    .verify(machine, scope, &record.intent, &current)
                    .map_err(fault(ServiceIssue::LabelOccupied))?;
            }
            require(
                current.agent == state.agent
                    && current.tmux == Job::Absent
                    && !exists(&scope.run().join("tmux.sock"))
                        .map_err(fault(ServiceIssue::StateUnsafe))?,
                "Dedicated tmux vacancy changed",
            )
            .map_err(fault(ServiceIssue::LabelOccupied))?;
            let _attempt = bootstrap(machine, scope, TMUX).await;
            let ready = wait_for(|| async {
                let server = tmux_server(machine, scope, &record.intent).await?;
                ensure!(
                    jobs(machine, scope).await?.tmux == Job::Loaded(Some(server.pid)),
                    "Dedicated tmux registration unavailable"
                );
                server.verify_endpoint(machine, scope, &record.intent)?;
                Ok(server)
            })
            .await;
            if ready.is_err() {
                diagnose(machine, scope, TMUX).await;
            }
            ready.map_err(fault(ServiceIssue::TmuxUnavailable))?
        };

        if state.agent == Job::Absent {
            let (current, vacancy) = require_agent_vacant(machine, scope, &record.intent)
                .await
                .map_err(fault(ServiceIssue::LabelOccupied))?;
            let current = verify_running_tmux(machine, scope, &record.intent, &server, &current)
                .await
                .map_err(fault(ServiceIssue::TmuxUnavailable))?;
            require(
                current.agent == Job::Absent,
                "Agent registration absence is ambiguous",
            )
            .map_err(fault(ServiceIssue::LabelOccupied))?;
            verify_record(catalog_proof.as_ref())?;
            vacancy
                .revalidate(scope, &record.intent)
                .map_err(fault(ServiceIssue::LabelOccupied))?;
            // The new agent takes the same exclusive catalog lock during startup.
            drop(catalog_proof.take());
            let _attempt = bootstrap(machine, scope, AGENT).await;
        }
        let ready = wait_for(|| prove_agent(machine, scope, &record.intent)).await;
        if ready.is_err() {
            diagnose(machine, scope, AGENT).await;
        }
        let ready = ready
            .map_err(fault(ServiceIssue::AgentUnavailable))?
            .registration;
        require(
            agent.is_none_or(|agent| agent == ready),
            "Installed agent changed during Setup",
        )
        .map_err(fault(ServiceIssue::LabelOccupied))?;
        let revision = LiveCatalogRevision::read(&catalog_path)
            .map_err(fault(ServiceIssue::CatalogBlocked))?;
        catalog_ready(machine, scope, ready.identity)
            .await
            .map_err(|issue| (ServiceIssue::CatalogBlocked, anyhow::anyhow!("{issue:?}")))?;
        ready
            .reprove(machine, scope, &record.intent)
            .await
            .map_err(fault(ServiceIssue::LabelOccupied))?;
        let current = check_running_tmux(machine, scope, &record.intent, &server)
            .await
            .map_err(fault(ServiceIssue::TmuxUnavailable))?;
        verify_record(None)?;
        revision
            .verify_at(&catalog_path)
            .map_err(fault(ServiceIssue::CatalogBlocked))?;
        ready
            .verify(machine, scope, &record.intent, &current)
            .map_err(fault(ServiceIssue::LabelOccupied))?;
        if !record.complete {
            record.complete = true;
            save_record(scope, &record, true).map_err(fault(ServiceIssue::StateUnsafe))?;
        }
        Ok(())
    }

    fn check_action_record(&self, scope: &Scope, record: &Record) -> Result<()> {
        let intent = &record.intent;
        self.bind(scope, intent)?;
        check_owned_tmux(scope, intent)?;
        ensure!(
            read_record(scope)?.as_ref() == Some(record)
                && definition_exists(scope, AGENT, &intent.agent_definition)?
                && definition_exists(scope, TMUX, &intent.tmux_definition)?,
            "Installed service record or definitions changed"
        );
        Ok(())
    }

    async fn prepare_catalog(
        &self,
        machine: &impl Machine,
        scope: &Scope,
        record: &mut Record,
        agent_vacant: bool,
    ) -> Result<(PathBuf, CatalogIdentity, Option<UnrecordedInstalledCatalog>)> {
        if let Some(expected) = &record.catalog {
            let path = machine.catalog_path(scope)?;
            let proof = if agent_vacant {
                let proof = lock_unrecorded_catalog(&path).await?;
                expected.verify_locked(&proof)?;
                Some(proof)
            } else {
                expected.verify_at(&path)?;
                None
            };
            return Ok((path, expected.clone(), proof));
        }
        let (path, adopted) = unrecorded_catalog(machine, scope, &record.intent).await?;
        let proof = if let Some(proof) = adopted {
            proof
        } else {
            let helper = helper_path(scope, &record.intent.helper.digest);
            let output = machine
                .run(
                    &helper,
                    &[
                        OsStr::new("--catalog-dir"),
                        path.as_os_str(),
                        OsStr::new("catalog-init"),
                    ],
                    scope,
                )
                .await?;
            output_text(&output)?;
            lock_unrecorded_catalog(&path).await?
        };
        require_catalog_vacancy(machine, scope, &record.intent).await?;
        ensure!(
            read_record(scope)?.as_ref() == Some(record),
            "Setup record changed"
        );
        let (files, provision) = proof.revalidate()?;
        let identity = CatalogIdentity { files, provision };
        record.catalog = Some(identity.clone());
        save_record(scope, record, true)?;
        Ok((path, identity, Some(proof)))
    }

    async fn repair_owned(&self, machine: &impl Machine, scope: &Scope) -> ActionResult {
        self.resources()
            .map_err(fault(ServiceIssue::BundleUnavailable))?;
        scope
            .parents(false)
            .map_err(fault(ServiceIssue::StateUnsafe))?;
        scope
            .identities()
            .map_err(fault(ServiceIssue::StateUnsafe))?;
        let _lock = setup_lock(scope).map_err(fault(ServiceIssue::ActionBusy))?;
        let mut record = read_record(scope)
            .map_err(fault(ServiceIssue::StateUnsafe))?
            .context("No owned services")
            .map_err(fault(ServiceIssue::RepairUnverified))?;
        let intent = &record.intent;
        self.bind(scope, intent)
            .map_err(fault(ServiceIssue::StateUnsafe))?;
        let catalog_path = machine
            .catalog_path(scope)
            .map_err(fault(ServiceIssue::CatalogBlocked))?;
        let catalog =
            CatalogIdentity::read(&catalog_path).map_err(fault(ServiceIssue::CatalogBlocked))?;
        require(
            record.catalog.as_ref() == Some(&catalog),
            "Owned catalog changed",
        )
        .map_err(fault(ServiceIssue::CatalogBlocked))?;
        let has_agent = definition_exists(scope, AGENT, &intent.agent_definition)
            .map_err(fault(ServiceIssue::StateUnsafe))?;
        let has_tmux = definition_exists(scope, TMUX, &intent.tmux_definition)
            .map_err(fault(ServiceIssue::StateUnsafe))?;
        require(has_agent && has_tmux, "Stored service definition missing")
            .map_err(fault(ServiceIssue::RepairUnverified))?;
        check_owned_tmux_binary(machine, scope, intent)
            .await
            .map_err(fault(ServiceIssue::TmuxRequired))?;
        let state = jobs(machine, scope)
            .await
            .map_err(fault(ServiceIssue::RepairUnverified))?;
        let server = tmux_server(machine, scope, intent)
            .await
            .map_err(fault(ServiceIssue::TmuxUnavailable))?;
        require(
            state.tmux == Job::Loaded(Some(server.pid)),
            "Dedicated tmux registration changed",
        )
        .map_err(fault(ServiceIssue::RepairUnverified))?;

        let verify_dependencies = || async {
            let current = check_running_tmux(machine, scope, intent, &server).await?;
            catalog.verify_at(&catalog_path)?;
            self.check_action_record(scope, &record)?;
            Ok::<_, anyhow::Error>(current)
        };

        let (previous, live) = if state.agent != Job::Absent {
            let previous = registration_agent(machine, scope, intent, state.agent)
                .await
                .and_then(|identity| identity.context("Missing live agent"))
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            let revision = LiveCatalogRevision::read(&catalog_path)
                .map_err(fault(ServiceIssue::CatalogBlocked))?;
            let (catalog_result, runtimes) = tokio::join!(
                catalog_ready(machine, scope, previous.identity),
                managed_runtimes(machine, scope, previous.identity, &[]),
            );
            catalog_result
                .map_err(|issue| (ServiceIssue::CatalogBlocked, anyhow::anyhow!("{issue:?}")))?;
            let live = runtimes.map_err(fault(ServiceIssue::RepairUnverified))?;
            let mut agent = prove_agent(machine, scope, intent)
                .await
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            require(
                agent.registration == previous,
                "Installed agent changed before restart",
            )
            .map_err(fault(ServiceIssue::RepairUnverified))?;
            let current = verify_dependencies()
                .await
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            previous
                .verify(machine, scope, intent, &current)
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            revision
                .verify_at(&catalog_path)
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            match agent.restart().await {
                Ok(InstalledAgentReply::Restarting { identity })
                    if identity == previous.identity =>
                {
                    #[cfg(all(test, debug_assertions))]
                    machine.restart_acknowledged();
                }
                Ok(_) => {
                    return Err((
                        ServiceIssue::RepairUnverified,
                        anyhow::anyhow!("Unexpected restart reply from the verified agent"),
                    ));
                }
                Err(error) => eprintln!("Installed agent restart acknowledgement: {error:#}"),
            }
            (Some(previous), live)
        } else {
            let proof = lock_unrecorded_catalog(&catalog_path)
                .await
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            let (current, vacancy) = require_agent_vacant(machine, scope, intent)
                .await
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            let current = verify_running_tmux(machine, scope, intent, &server, &current)
                .await
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            require(
                current.agent == Job::Absent,
                "Agent registration absence is ambiguous",
            )
            .map_err(fault(ServiceIssue::RepairUnverified))?;
            self.check_action_record(scope, &record)
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            catalog
                .verify_locked(&proof)
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            vacancy
                .revalidate(scope, intent)
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            drop(proof);
            let _attempt = bootstrap(machine, scope, AGENT).await;
            (None, Vec::new())
        };

        let verified = wait_for(|| async {
            let replacement = prove_agent(machine, scope, intent).await?.registration;
            let identity = replacement.identity;
            ensure!(
                previous.is_none_or(|old| old.identity.instance != identity.instance
                    && old.identity.birth != identity.birth),
                "Verified replacement agent has not appeared"
            );
            catalog_ready(machine, scope, identity)
                .await
                .map_err(|issue| anyhow::anyhow!("{issue:?}"))?;
            Ok(replacement)
        })
        .await;
        if verified.is_err() {
            diagnose(machine, scope, AGENT).await;
        }
        let replacement = verified.map_err(fault(ServiceIssue::RepairUnverified))?;
        let verification = timeout(RECONNECT_TIMEOUT, async {
            verify_dependencies().await?;
            let identity = replacement.identity;
            let mut observed = managed_runtimes(machine, scope, identity, &live).await?;
            let mut exits = Vec::new();
            loop {
                for runtime in &live {
                    if observed.contains(runtime) {
                        ensure!(
                            !exits.contains(&runtime),
                            "An exited Runtime reappeared during Repair"
                        );
                    } else if !exits.contains(&runtime) {
                        verify_exited_runtime(machine, scope, identity, runtime).await?;
                        exits.push(runtime);
                    }
                }
                // Exact History exit reconciliation may write to the catalog.
                let revision = LiveCatalogRevision::read(&catalog_path)?;
                catalog_ready(machine, scope, identity)
                    .await
                    .map_err(|issue| anyhow::anyhow!("{issue:?}"))?;
                observed = managed_runtimes(machine, scope, identity, &live).await?;
                ensure!(
                    exits.iter().all(|runtime| !observed.contains(runtime)),
                    "An exited Runtime reappeared during Repair"
                );
                if live
                    .iter()
                    .any(|runtime| !observed.contains(runtime) && !exits.contains(&runtime))
                {
                    continue;
                }
                replacement.reprove(machine, scope, intent).await?;
                let current = verify_dependencies().await?;
                replacement.verify(machine, scope, intent, &current)?;
                revision.verify_at(&catalog_path)?;
                // A surviving peer may disappear while proving the replacement.
                // Reconcile it under the same deadline, or refuse a changed birth.
                let mut missing = false;
                for runtime in live.iter().filter(|runtime| observed.contains(runtime)) {
                    match machine.process(runtime.pid) {
                        Ok(process) => {
                            ensure!(process.birth == runtime.birth, "A managed runtime changed")
                        }
                        Err(_) if process_absent(runtime.pid) => missing = true,
                        Err(error) => return Err(error),
                    }
                }
                if !missing {
                    return Ok(());
                }
                observed = managed_runtimes(machine, scope, identity, &live).await?;
            }
        });
        verification
            .await
            .context("Installed repair verification deadline")
            .and_then(|result| result)
            .map_err(fault(ServiceIssue::RepairUnverified))?;
        if !record.complete {
            record.complete = true;
            save_record(scope, &record, true).map_err(fault(ServiceIssue::StateUnsafe))?;
        }
        Ok(())
    }
}

type ActionResult = std::result::Result<(), (ServiceIssue, anyhow::Error)>;

fn fault(issue: ServiceIssue) -> impl FnOnce(anyhow::Error) -> (ServiceIssue, anyhow::Error) {
    move |error| (issue, error)
}

fn require(condition: bool, description: &str) -> Result<()> {
    ensure!(condition, "{description}");
    Ok(())
}

fn require_vacant(state: &Jobs) -> Result<()> {
    ensure!(
        state.agent == Job::Absent && state.tmux == Job::Absent,
        "A fixed service label is occupied"
    );
    Ok(())
}

async fn check_running_tmux(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
    expected: &TmuxServer,
) -> Result<Jobs> {
    let current = jobs(machine, scope).await?;
    verify_running_tmux(machine, scope, intent, expected, &current).await
}

async fn verify_running_tmux(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
    expected: &TmuxServer,
    current: &Jobs,
) -> Result<Jobs> {
    ensure!(
        current.tmux == Job::Loaded(Some(expected.pid)),
        "Dedicated tmux registration changed"
    );
    let proof = running_tmux_proof(machine, scope, intent, expected).await;
    proof.qualified?;
    proof.jobs
}

struct RunningTmuxProof {
    jobs: Result<Jobs>,
    version: Option<String>,
    qualified: Result<()>,
}

async fn running_tmux_proof(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
    expected: &TmuxServer,
) -> RunningTmuxProof {
    let before = observe_tmux_server(machine, scope, intent).await;
    let current = jobs(machine, scope).await;
    // Sample generation on both sides of the launchd query. Endpoint checks
    // alone cannot detect an in-place generation change during that query.
    let after = observe_tmux_server(machine, scope, intent).await;
    let version = after
        .as_ref()
        .ok()
        .or(before.as_ref().ok())
        .map(|(version, _)| version.clone());
    let qualified = (|| {
        ensure!(
            current
                .as_ref()
                .is_ok_and(|jobs| jobs.tmux == Job::Loaded(Some(expected.pid))),
            "Dedicated tmux registration changed"
        );
        for observed in [before, after] {
            let (version, server) = observed?;
            ensure!(version == TMUX_VERSION, "Expected dedicated tmux 3.8");
            ensure!(server == *expected, "Dedicated tmux generation changed");
        }
        expected.verify_endpoint(machine, scope, intent)?;
        ensure!(
            definition_exists(scope, TMUX, &intent.tmux_definition)?,
            "Missing owned tmux definition"
        );
        Ok(())
    })();
    RunningTmuxProof {
        jobs: current,
        version,
        qualified,
    }
}

async fn require_catalog_vacancy(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
) -> Result<()> {
    let (_, vacancy) = require_agent_vacant(machine, scope, intent).await?;
    require_vacant(&jobs(machine, scope).await?)?;
    vacancy.revalidate(scope, intent)?;
    ensure!(
        !exists(&scope.run().join("tmux.sock"))?,
        "Unexpected dedicated tmux socket"
    );
    Ok(())
}

async fn unrecorded_catalog(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
) -> Result<(PathBuf, Option<UnrecordedInstalledCatalog>)> {
    require_catalog_vacancy(machine, scope, intent).await?;
    let path = machine.catalog_path(scope)?;
    let identity = if exists(&path)? {
        Some(lock_unrecorded_catalog(&path).await?)
    } else {
        None
    };
    Ok((path, identity))
}

async fn lock_unrecorded_catalog(path: &Path) -> Result<UnrecordedInstalledCatalog> {
    let path = path.to_owned();
    tokio::task::spawn_blocking(move || {
        remote_sessions_host::installed::lock_unrecorded_installed_catalog(&path)
    })
    .await?
}

async fn require_agent_vacant(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
) -> Result<(Jobs, AgentVacancy)> {
    let socket = scope.run().join("agent.sock");
    let health = health_socket_identity(scope)?;
    if health.is_some() {
        match timeout(PROBE_TIMEOUT, UnixStream::connect(socket)).await? {
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {}
            _ => bail!("The owned health address may still be in use"),
        }
    }
    let vacancy = AgentVacancy(health);
    let current = jobs(machine, scope).await?;
    ensure!(
        current.agent == Job::Absent,
        "Agent registration absence is ambiguous"
    );
    vacancy.revalidate(scope, intent)?;
    Ok((current, vacancy))
}

struct AgentVacancy(Option<LocalFileIdentity>);

impl AgentVacancy {
    fn revalidate(&self, scope: &Scope, intent: &Intent) -> Result<()> {
        ensure!(
            !exists(&startup_socket(&scope.run(), intent.registration))?
                && health_socket_identity(scope)? == self.0,
            "Agent registration absence is ambiguous"
        );
        Ok(())
    }
}

fn health_socket_identity(scope: &Scope) -> Result<Option<LocalFileIdentity>> {
    let socket = scope.run().join("agent.sock");
    if !exists(&socket)? {
        return Ok(None);
    }
    private_socket(&socket, scope.uid, &[0o600])?;
    Ok(Some(file_identity(&fs::symlink_metadata(socket)?)))
}

fn fresh_paths(scope: &Scope) -> Result<()> {
    scope.parents(false)?;
    for path in [
        scope.home.clone(),
        scope.home.join("Library"),
        scope.parent(),
        scope.root(),
    ] {
        if exists(&path)? {
            ensure!(
                fs::symlink_metadata(&path)?.dev() == scope.internal_device,
                "Setup path is outside the internal volume"
            );
        }
    }
    for path in [
        scope.definition(AGENT),
        scope.definition(TMUX),
        scope.catalog(),
        scope.run().join("agent.sock"),
        scope.run().join("tmux.sock"),
    ] {
        ensure!(
            !exists(&path)?,
            "Existing product state lacks an ownership record"
        );
    }
    if exists(&scope.root())? {
        directory(&scope.root(), scope.uid, true)?;
    }
    if exists(&scope.run())? {
        scope.identities()?;
    }
    Ok(())
}

async fn wait_for<T, F: Future<Output = Result<T>>>(mut probe: impl FnMut() -> F) -> Result<T> {
    let deadline = Instant::now() + RECONNECT_TIMEOUT;
    loop {
        let outcome = timeout_at(deadline, probe())
            .await
            .context("Service readiness deadline")?;
        if outcome.is_ok()
            || deadline.saturating_duration_since(Instant::now()) <= Duration::from_millis(100)
        {
            return outcome;
        }
        sleep(Duration::from_millis(100)).await;
    }
}

#[cfg(all(test, debug_assertions))]
mod tests {
    use super::*;
    use crate::{
        CreateDisposition, CreateSubmission, DesktopBridge, GridAcknowledgement,
        TerminalInventoryBinding, TerminalObserverOwner, TerminalObserverUpgrade,
        TerminalRestoration, WorkspaceSelection,
    };
    use remote_sessions_host::{
        installed::{provision_fixture, serve_fixture},
        model::{
            HistoryStop, HistoryStopStatus, PaneLiveness, ProviderProfile, SessionHistoryRow,
            StopIdentity, StopStatus, tmux_name,
        },
        product_launch::managed_launch_argument,
    };
    use std::{
        os::unix::{fs::PermissionsExt, process::ExitStatusExt},
        process::{Child, Command as StdCommand},
        sync::{Arc, Mutex},
    };
    use tokio::{
        io::{AsyncBufReadExt, AsyncWriteExt, BufReader},
        net::UnixListener,
        sync::oneshot,
        task::JoinHandle,
    };

    struct TempHome(PathBuf);

    impl Drop for TempHome {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    struct Tmux(Child);

    impl Drop for Tmux {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    async fn exit_fixture_provider(tmux: &Path, run: &Path, pane: &str, pid: u32) {
        let signal = Command::new("/bin/kill")
            .args(["-TERM", &pid.to_string()])
            .output()
            .await
            .unwrap();
        output_text(&signal).unwrap();
        wait_for(|| async {
            let output = Command::new(tmux)
                .arg("-N")
                .arg("-S")
                .arg(run.join("tmux.sock"))
                .args(["display-message", "-p", "-t", pane, "#{pane_dead}"])
                .output()
                .await?;
            ensure!(
                output_text(&output)?.trim() == "1",
                "Fixture pane still live"
            );
            Ok(())
        })
        .await
        .unwrap();
    }

    struct StopDrainProbe {
        target_pid: u32,
        inventoried_target: bool,
        acknowledged: oneshot::Sender<bool>,
    }

    #[derive(Clone, Copy)]
    enum StopDuringRepair {
        Stopped,
        IndependentExit,
        LostReply,
        ExitAfterList,
        RemovePaneAfterList,
    }

    #[derive(Clone, Copy)]
    enum RepairProcessGap {
        Exit,
        RemovePane,
        ChangedBirth,
    }

    #[derive(Clone, Copy)]
    enum ProbeServiceChange {
        TmuxBirth,
        TmuxGeneration,
        TmuxJob,
        AgentJob,
        AgentRegistration,
    }

    #[derive(Clone, Copy)]
    enum TmuxProofDrift {
        Generation,
        Birth,
        Socket,
    }

    enum CatalogProbeDrift {
        Provision(PathBuf),
        AgentRegistration(PathBuf),
        TmuxGeneration,
    }

    enum ServerProbeDrift {
        AgentJob,
        TmuxJob,
        RegistrationSocket(PathBuf),
        TmuxDefinition { conflicting: bool },
    }

    #[derive(Default)]
    struct Recorded {
        commands: Vec<Vec<OsString>>,
        withhold_tmux: bool,
        binary_version: Option<&'static str>,
        withhold_registration_proof: bool,
        fault_catalog_probe: bool,
        fault_catalog_on_probe: Option<usize>,
        remove_pane_on_catalog_probe: Option<(usize, PathBuf, String)>,
        drift_after_catalog_probe: Option<(usize, CatalogProbeDrift)>,
        desktop_mutations: usize,
        change_service_on_probe: Option<ProbeServiceChange>,
        changed_tmux_generation: Option<Uuid>,
        hide_agent_job: bool,
        clear_catalog_journal_on_probe: Option<PathBuf>,
        replace_catalog_on_probe: Option<PathBuf>,
        replace_catalog_on_job_list: Option<usize>,
        append_catalog_on_job_list: Option<usize>,
        change_catalog_on_job_list: Option<usize>,
        change_tmux_on_job_list: Option<(usize, TmuxProofDrift)>,
        lose_registration_on_job_list: Option<(usize, PathBuf)>,
        drift_after_server_probe: Option<(usize, ServerProbeDrift)>,
        agent_without_health: bool,
        tmux: Option<Tmux>,
        tmux_job_override: Option<Job>,
        agent_task: Option<JoinHandle<()>>,
        agent: Option<InstalledAgentIdentity>,
        helper: Option<PathBuf>,
        restarts: usize,
        restart_acks: usize,
        stop_drain_probe: Option<StopDrainProbe>,
        exit_on_restart: Option<(String, u32)>,
        repair_process_gap: Option<(usize, u32, RepairProcessGap)>,
        changed_birth: Option<(usize, u32)>,
    }

    impl Drop for Recorded {
        fn drop(&mut self) {
            if let Some(agent) = &self.agent_task {
                agent.abort();
            }
        }
    }

    #[derive(Clone)]
    pub(super) struct RecordedMachine {
        observations: Arc<Mutex<Recorded>>,
        actual_tmux: PathBuf,
        tmux_wrapper: PathBuf,
        lose_bootstrap_reply: bool,
    }

    pub(super) struct FixtureContext {
        pub(super) scope: Scope,
        pub(super) machine: RecordedMachine,
    }

    struct Fixture {
        bridge: DesktopBridge,
        machine: RecordedMachine,
        scope: Scope,
        _home: TempHome,
    }

    fn write_executable(path: &Path, content: &str) {
        fs::write(path, content).unwrap();
        fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
    }

    fn out(stdout: impl AsRef<str>, success: bool) -> Output {
        Output {
            status: std::process::ExitStatus::from_raw(if success { 0 } else { 5 << 8 }),
            stdout: stdout.as_ref().as_bytes().to_vec(),
            stderr: Vec::new(),
        }
    }

    impl RecordedMachine {
        fn entries(&self) -> Vec<Vec<OsString>> {
            self.observations.lock().unwrap().commands.clone()
        }

        fn bootstrap_entries(&self) -> Vec<Vec<OsString>> {
            self.entries()
                .into_iter()
                .filter(|argv| argv.get(1).is_some_and(|value| value == "bootstrap"))
                .collect()
        }

        fn start_agent(&self, scope: &Scope, record: &Record) -> Result<()> {
            let intent = &record.intent;
            let endpoint = startup_socket(&scope.run(), intent.registration);
            let listener = std::os::unix::net::UnixListener::bind(&endpoint)?;
            fs::set_permissions(endpoint, fs::Permissions::from_mode(0o600))?;
            let observations = Arc::downgrade(&self.observations);
            let mut identity = InstalledAgentIdentity {
                registration: intent.registration,
                instance: Uuid::new_v4(),
                pid: std::process::id(),
                birth: 10,
                support: intent.support,
                run: intent.run,
                helper: intent.helper.identity,
                tmux: intent.tmux_identity,
            };
            let mut shared = self.observations.lock().unwrap();
            shared.agent = Some(identity);
            shared.helper = Some(helper_path(scope, &intent.helper.digest));
            let run = scope.run();
            let tmux = intent.tmux.clone();
            let catalog = scope.catalog();
            let actual_tmux = self.actual_tmux.clone();
            let path = scope.path();
            let lose_restart_reply = self.lose_bootstrap_reply;
            shared.agent_task = Some(tokio::spawn(async move {
                loop {
                    let serving = serve_fixture(
                        run.clone(),
                        tmux.clone(),
                        catalog.clone(),
                        path.clone(),
                        listener.try_clone().unwrap(),
                        identity,
                        lose_restart_reply,
                    )
                    .await;
                    serving.unwrap();
                    sleep(Duration::from_millis(75)).await;
                    let Some(observations) = observations.upgrade() else {
                        break;
                    };
                    let exit_on_restart = observations.lock().unwrap().exit_on_restart.take();
                    if let Some((pane, pid)) = exit_on_restart {
                        exit_fixture_provider(&actual_tmux, &run, &pane, pid).await;
                    }
                    let mut observed = observations.lock().unwrap();
                    observed.restarts += 1;
                    identity.birth += 1;
                    identity.instance = Uuid::new_v4();
                    observed.agent = Some(identity);
                }
            }));
            Ok(())
        }
    }

    fn replace_catalog(path: &Path) -> Result<()> {
        fs::rename(path, path.with_file_name("retained-catalog"))?;
        fs::rename(path.with_file_name("replacement-catalog"), path)?;
        Ok(())
    }

    impl Machine for RecordedMachine {
        async fn run(&self, program: &Path, argv: &[&OsStr], scope: &Scope) -> Result<Output> {
            self.observations.lock().unwrap().commands.push(
                std::iter::once(program.as_os_str())
                    .chain(argv.iter().copied())
                    .map(OsStr::to_owned)
                    .collect(),
            );
            if program == Path::new(LAUNCHCTL) {
                let arg = |index: usize| argv.get(index).and_then(|arg| arg.to_str()).unwrap_or("");
                return match arg(0) {
                    "managername" => Ok(out("Aqua\n", true)),
                    "manageruid" => Ok(out(format!("{}\n", scope.uid), true)),
                    "print" => Ok(out("diagnostic only", false)),
                    "list" => {
                        let mut state = self.observations.lock().unwrap();
                        if let Some((_, socket)) =
                            state
                                .lose_registration_on_job_list
                                .take_if(|(remaining, _)| {
                                    *remaining -= 1;
                                    *remaining == 0
                                })
                        {
                            fs::rename(&socket, socket.with_extension("parked"))?;
                        }
                        if let Some(remaining) = &mut state.replace_catalog_on_job_list {
                            *remaining -= 1;
                            if *remaining == 0 {
                                state.replace_catalog_on_job_list = None;
                                replace_catalog(&scope.catalog())?;
                            }
                        }
                        if let Some(remaining) = &mut state.append_catalog_on_job_list {
                            *remaining -= 1;
                            if *remaining == 0 {
                                state.append_catalog_on_job_list = None;
                                let mut db = fs::OpenOptions::new()
                                    .append(true)
                                    .open(scope.catalog().join("catalog.sqlite3"))?;
                                std::io::Write::write_all(&mut db, b"changed after validation")?;
                            }
                        }
                        if let Some(remaining) = &mut state.change_catalog_on_job_list {
                            *remaining -= 1;
                            if *remaining == 0 {
                                state.change_catalog_on_job_list = None;
                                let catalog = scope.catalog();
                                let lock = File::open(catalog.join("catalog.lock"))?;
                                assert!(matches!(
                                    lock.try_lock(),
                                    Err(fs::TryLockError::WouldBlock)
                                ));
                                remote_sessions_host::installed::set_catalog_meta_provision_fixture(
                                    &catalog,
                                    Uuid::new_v4(),
                                )?;
                            }
                        }
                        if let Some((remaining, drift)) = &mut state.change_tmux_on_job_list {
                            *remaining -= 1;
                            if *remaining == 0 {
                                let drift = *drift;
                                state.change_tmux_on_job_list = None;
                                match drift {
                                    TmuxProofDrift::Generation => {
                                        state.changed_tmux_generation = Some(Uuid::new_v4());
                                    }
                                    TmuxProofDrift::Birth => {
                                        let pid = state.tmux.as_ref().unwrap().0.id();
                                        state.changed_birth = Some((state.restarts, pid));
                                    }
                                    TmuxProofDrift::Socket => {
                                        let socket = scope.run().join("tmux.sock");
                                        fs::rename(&socket, socket.with_extension("parked"))?;
                                    }
                                }
                            }
                        }
                        let mut list = "PID\tStatus\tLabel\n".to_owned();
                        let tmux_job = state.tmux_job_override.unwrap_or_else(|| {
                            state
                                .tmux
                                .as_ref()
                                .map_or(Job::Absent, |tmux| Job::Loaded(Some(tmux.0.id())))
                        });
                        if let Job::Loaded(pid) = tmux_job {
                            let pid = pid.map_or("-".to_owned(), |pid| pid.to_string());
                            list.push_str(&format!("{pid}\t0\t{TMUX}\n"));
                        }
                        if state.agent_without_health {
                            list.push_str(&format!("{}\t0\t{AGENT}\n", std::process::id()));
                        } else if let Some(agent) = state.agent.filter(|_| !state.hide_agent_job) {
                            list.push_str(&format!("{}\t0\t{AGENT}\n", agent.pid));
                        }
                        Ok(out(list, true))
                    }
                    "bootstrap" => {
                        ensure!(
                            arg(1) == format!("gui/{}", scope.uid),
                            "Fixture observed a different domain"
                        );
                        let record = read_record(scope)?
                            .context("Ownership was not recorded before bootstrap")?;
                        ensure!(
                            record.catalog.is_some(),
                            "Catalog was not recorded before bootstrap"
                        );
                        ensure!(
                            definition_exists(scope, AGENT, &record.intent.agent_definition)?
                                && definition_exists(scope, TMUX, &record.intent.tmux_definition)?,
                            "Service definitions were not published before bootstrap"
                        );
                        if Path::new(arg(2)) == scope.definition(TMUX) {
                            let child = self.start_tmux(
                                scope,
                                &scope.run().join("tmux.sock"),
                                &config_path(scope, &record.intent.config.digest),
                            )?;
                            self.observations.lock().unwrap().tmux = Some(child);
                            Ok(out("", true))
                        } else if Path::new(arg(2)) == scope.definition(AGENT) {
                            self.start_agent(scope, &record)?;
                            Ok(out("", !self.lose_bootstrap_reply))
                        } else {
                            bail!("Unexpected registration path");
                        }
                    }
                    _ => bail!("Unexpected launchctl command"),
                };
            }
            if argv.last() == Some(&OsStr::new("catalog-init")) {
                ensure!(
                    argv == [
                        OsStr::new("--catalog-dir"),
                        scope.catalog().as_os_str(),
                        OsStr::new("catalog-init")
                    ],
                    "Unexpected catalog provisioning arguments"
                );
                let record =
                    read_record(scope)?.context("Catalog initialization before recorded intent")?;
                ensure!(
                    program == helper_path(scope, &record.intent.helper.digest),
                    "Wrong staged helper"
                );
                provision_fixture(&scope.catalog())?;
                return Ok(out("", true));
            }
            if argv == [OsStr::new("-V")] {
                let observed = self.observations.lock().unwrap();
                ensure!(
                    program == self.tmux_wrapper && !observed.withhold_tmux,
                    "Fixture tmux unavailable"
                );
                if let Some(version) = observed.binary_version {
                    return Ok(out(format!("tmux {version}\n"), true));
                }
            }
            let generation = self.observations.lock().unwrap().changed_tmux_generation;
            if let Some(generation) = generation
                && let Some((format, args)) = argv.split_last()
                && *format == OsStr::new(TMUX_SERVER_FORMAT)
            {
                let format = format!("#{{version}}|#{{pid}}|#{{start_time}}|{generation}");
                let mut args = args.to_vec();
                args.push(OsStr::new(&format));
                return System.run(program, &args, scope).await;
            }
            let output = System.run(program, argv, scope).await?;
            if argv.last() == Some(&OsStr::new(TMUX_SERVER_FORMAT)) {
                let mut state = self.observations.lock().unwrap();
                if let Some((_, drift)) =
                    state.drift_after_server_probe.take_if(|(remaining, _)| {
                        *remaining -= 1;
                        *remaining == 0
                    })
                {
                    ensure!(output.status.success(), "Fixture server probe failed");
                    match drift {
                        ServerProbeDrift::AgentJob => state.hide_agent_job = true,
                        ServerProbeDrift::TmuxJob => state.tmux_job_override = Some(Job::Absent),
                        ServerProbeDrift::RegistrationSocket(socket) => {
                            fs::rename(&socket, socket.with_extension("parked"))?;
                        }
                        ServerProbeDrift::TmuxDefinition { conflicting } => {
                            let definition = scope.definition(TMUX);
                            fs::rename(&definition, definition.with_extension("parked"))?;
                            if conflicting {
                                fs::write(&definition, b"unowned definition")?;
                            }
                        }
                    }
                }
            }
            Ok(output)
        }

        fn process(&self, pid: u32) -> Result<ProcessIdentity> {
            let mut observed = self.observations.lock().unwrap();
            if let Some(agent) = observed.agent
                && agent.pid == pid
            {
                return Ok(ProcessIdentity {
                    birth: agent.birth,
                    executable: observed.helper.clone().unwrap(),
                });
            }
            let mut process = process_identity(pid)?;
            if let Some(probe) = &mut observed.stop_drain_probe
                && probe.target_pid == pid
            {
                probe.inventoried_target = true;
            }
            if observed.changed_birth == Some((observed.restarts, pid)) {
                process.birth += 1;
            }
            if observed
                .tmux
                .as_ref()
                .is_some_and(|tmux| tmux.0.id() == pid)
            {
                ensure!(
                    process.executable == self.actual_tmux,
                    "Fixture tmux executable changed"
                );
                process.executable = self.tmux_wrapper.clone();
            }
            Ok(process)
        }

        async fn before_repair_runtime_process(&self, scope: &Scope, runtime: &LiveRuntime) {
            let gap = {
                let mut observed = self.observations.lock().unwrap();
                if observed
                    .repair_process_gap
                    .is_some_and(|(restart, pid, _)| {
                        restart == observed.restarts && pid == runtime.pid
                    })
                {
                    observed.repair_process_gap.take()
                } else {
                    None
                }
            };
            let Some((restart, pid, gap)) = gap else {
                return;
            };
            if matches!(gap, RepairProcessGap::ChangedBirth) {
                self.observations.lock().unwrap().changed_birth = Some((restart, pid));
                return;
            }
            exit_fixture_provider(&self.actual_tmux, &scope.run(), &runtime.pane, pid).await;
            if matches!(gap, RepairProcessGap::RemovePane) {
                let output = Command::new(&self.actual_tmux)
                    .arg("-N")
                    .arg("-S")
                    .arg(scope.run().join("tmux.sock"))
                    .args([
                        "kill-session",
                        "-t",
                        &format!("={}", tmux_name(runtime.session, runtime.runtime)),
                    ])
                    .output()
                    .await
                    .unwrap();
                output_text(&output).unwrap();
            }
            timeout(PROBE_TIMEOUT, async {
                while !process_absent(pid) {
                    sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .expect("Fixture process did not disappear after replacement List");
        }

        fn catalog_path(&self, scope: &Scope) -> Result<PathBuf> {
            Ok(scope.catalog())
        }

        fn working_directory(&self, pid: u32) -> Result<LocalFileIdentity> {
            self.observations
                .lock()
                .unwrap()
                .agent
                .filter(|agent| agent.pid == pid)
                .map(|agent| agent.run)
                .context("No recorded agent working directory")
        }

        async fn catalog_probe(&self, stream: &mut UnixStream) -> Result<ProductResponse> {
            let (journal, replacement, remove_pane) = {
                let mut observed = self.observations.lock().unwrap();
                if let Some(remaining) = &mut observed.fault_catalog_on_probe {
                    *remaining -= 1;
                    if *remaining == 0 {
                        observed.fault_catalog_on_probe = None;
                        observed.fault_catalog_probe = true;
                    }
                }
                if observed.fault_catalog_probe {
                    return Ok(ProductResponse::Blocked {
                        issue: ProductIssue::CatalogUnavailable,
                    });
                }
                match observed.change_service_on_probe.take() {
                    Some(ProbeServiceChange::TmuxBirth) => {
                        observed.changed_birth =
                            Some((observed.restarts, observed.tmux.as_ref().unwrap().0.id()));
                    }
                    Some(ProbeServiceChange::TmuxGeneration) => {
                        observed.changed_tmux_generation = Some(Uuid::new_v4());
                    }
                    Some(ProbeServiceChange::TmuxJob) => {
                        observed.tmux_job_override = Some(Job::Absent)
                    }
                    Some(ProbeServiceChange::AgentJob) => observed.hide_agent_job = true,
                    Some(ProbeServiceChange::AgentRegistration) => {
                        observed.withhold_registration_proof = true;
                    }
                    None => {}
                }
                (
                    observed.clear_catalog_journal_on_probe.take(),
                    observed.replace_catalog_on_probe.take(),
                    observed
                        .remove_pane_on_catalog_probe
                        .take_if(|(remaining, _, _)| {
                            *remaining -= 1;
                            *remaining == 0
                        }),
                )
            };
            if let Some(journal) = journal {
                fs::remove_file(journal)?;
            }
            let response = catalog_readiness_on(stream).await?;
            if let Some(path) = replacement {
                replace_catalog(&path)?;
            }
            if let Some((_, socket, target)) = remove_pane {
                let output = Command::new(&self.actual_tmux)
                    .arg("-N")
                    .arg("-S")
                    .arg(socket)
                    .args(["kill-session", "-t", &target])
                    .output()
                    .await?;
                output_text(&output)?;
            }
            let mut observed = self.observations.lock().unwrap();
            if let Some((_, drift)) =
                observed
                    .drift_after_catalog_probe
                    .take_if(|(remaining, _)| {
                        *remaining -= 1;
                        *remaining == 0
                    })
            {
                assert!(matches!(response, ProductResponse::Ready {}));
                match drift {
                    CatalogProbeDrift::Provision(path) => {
                        remote_sessions_host::installed::set_catalog_meta_provision_fixture(
                            &path,
                            Uuid::new_v4(),
                        )?;
                    }
                    CatalogProbeDrift::AgentRegistration(socket) => {
                        fs::rename(&socket, socket.with_extension("parked"))?;
                    }
                    CatalogProbeDrift::TmuxGeneration => {
                        observed.changed_tmux_generation = Some(Uuid::new_v4());
                    }
                }
            }
            Ok(response)
        }

        fn desktop_mutation_dispatched(&self) {
            self.observations.lock().unwrap().desktop_mutations += 1;
        }

        fn launchd_listener(&self, stream: &UnixStream) -> Result<()> {
            ensure!(
                !self
                    .observations
                    .lock()
                    .unwrap()
                    .withhold_registration_proof,
                "Fixture registration listener unverified"
            );
            assert_eq!(stream.peer_cred()?.uid(), account()?.0);
            Ok(())
        }

        fn restart_acknowledged(&self) {
            let mut observed = self.observations.lock().unwrap();
            observed.restart_acks += 1;
            if let Some(probe) = observed.stop_drain_probe.take() {
                probe
                    .acknowledged
                    .send(probe.inventoried_target)
                    .expect("Repair fixture dropped its Stop drain probe");
            }
        }
    }

    impl RecordedMachine {
        fn start_tmux(&self, scope: &Scope, socket: &Path, config: &Path) -> Result<Tmux> {
            let child = StdCommand::new(&self.actual_tmux)
                .args([
                    OsStr::new("-D"),
                    OsStr::new("-S"),
                    socket.as_os_str(),
                    OsStr::new("-f"),
                    config.as_os_str(),
                ])
                .current_dir(scope.run())
                .env_clear()
                .env("HOME", &scope.home)
                .env("PATH", scope.path())
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::inherit())
                .spawn()?;
            Ok(Tmux(child))
        }
    }

    impl Fixture {
        fn new(lose_bootstrap_reply: bool) -> Self {
            let home = PathBuf::from(format!(
                "/private/tmp/w3-{}",
                &Uuid::new_v4().simple().to_string()[..8]
            ));
            create_directory(&home, 0o700).unwrap();
            let account = account().unwrap();
            let device = fs::metadata(&home).unwrap().dev();
            let scope = Scope {
                uid: account.0,
                home: home.clone(),
                internal_device: device,
            };
            let bin = home.join(".local/bin");
            fs::create_dir_all(&bin).unwrap();
            let actual_tmux = ["/opt/homebrew/bin/tmux", "/usr/local/bin/tmux"]
                .iter()
                .filter_map(|path| Path::new(path).canonicalize().ok())
                .find(|path| {
                    StdCommand::new(path)
                        .arg("-V")
                        .output()
                        .is_ok_and(|output| {
                            output.status.success() && output.stdout == b"tmux 3.8\n"
                        })
                })
                .expect("Installed service tracer requires tmux 3.8");
            let tmux_wrapper = bin.join("tmux");
            let entrypoint = home.join("fixture-launch");
            let shell_word =
                |path: &Path| format!("'{}'", path.to_str().unwrap().replace('\'', "'\\''"));
            let test_binary = std::env::current_exe().unwrap();
            write_executable(
                &entrypoint,
                &format!(
                    "#!/bin/sh\nexport RS_W3_FIXTURE_CAPSULE=\"$1\"\nexec {} --exact installed_services::tests::w3_fixture_child --nocapture\n",
                    shell_word(&test_binary),
                ),
            );
            write_executable(
                &tmux_wrapper,
                &format!(
                    r#"#!/bin/bash
stop_gate={}
stop_mode=
args=()
for arg; do
  case "$arg" in
    'new-session -d -E '*)
      if [ -d "$stop_gate" ]; then printf 'launch\n' >> "$stop_gate/dispatched"; fi
      arg=$(printf '%s' "$arg" | /usr/bin/sed -E 's@"[^"]+" __managed-launch @"{}" @')
      ;;
    *' rs-stopped-'*' ; kill-session -t ='*)
      if [ -d "$stop_gate" ]; then
        printf 'stop\n' >> "$stop_gate/dispatched"
        while [ ! -f "$stop_gate/release" ]; do /bin/sleep 0.01; done
        stop_mode=$(/bin/cat "$stop_gate/release")
      fi
      ;;
  esac
  args+=("$arg")
done
tmux={}
if [ "$stop_mode" = skip ]; then exit 1; fi
if [ "$stop_mode" = drop ]; then
  "$tmux" "${{args[@]}}" >/dev/null
  exit 1
fi
exec "$tmux" "${{args[@]}}"
"#,
                    shell_word(&home.join("stop-gate")),
                    entrypoint.display(),
                    shell_word(&actual_tmux)
                ),
            );
            write_executable(
                &bin.join("codex"),
                "#!/bin/sh\nprintf 'installed fixture ready\\n'\nexec /bin/sleep 120\n",
            );

            let resources = home.join("Resources");
            create_directory(&resources, 0o700).unwrap();
            fs::write(
                resources.join(APP_MARKER),
                b"remote-sessions installed services v1\n",
            )
            .unwrap();
            fs::write(
                resources.join("tmux.conf"),
                include_bytes!("../../../config/tmux.conf"),
            )
            .unwrap();
            write_executable(&resources.join("host-agent"), "#!/bin/sh\nexit 1\n");

            let machine = RecordedMachine {
                observations: Arc::new(Mutex::new(Recorded::default())),
                actual_tmux,
                tmux_wrapper,
                lose_bootstrap_reply,
            };
            Self {
                bridge: Self::bridge_for(&scope, &machine),
                machine,
                scope,
                _home: TempHome(home),
            }
        }

        fn bridge_for(scope: &Scope, machine: &RecordedMachine) -> DesktopBridge {
            let mut bridge = DesktopBridge::installed(Some(scope.home.join("Resources")));
            Arc::get_mut(bridge.installed.as_mut().unwrap())
                .unwrap()
                .fixture = Some(FixtureContext {
                scope: Scope {
                    uid: scope.uid,
                    home: scope.home.clone(),
                    internal_device: scope.internal_device,
                },
                machine: machine.clone(),
            });
            bridge
        }

        async fn setup(&self) -> Record {
            let status = self.bridge.setup_services().await;
            assert!(status.ready(), "{status:?}");
            read_record(&self.scope).unwrap().unwrap()
        }

        async fn create_managed(&self) -> LiveRuntime {
            // @contract: Create without a predecessor reuses the saved operation for this workspace and profile.
            let directory = self
                .scope
                .home
                .join(format!("workspace-{}", Uuid::new_v4().simple()));
            create_directory(&directory, 0o700).unwrap();
            let WorkspaceSelection::Selected { workspace } =
                self.bridge.pick_workspace(Some(directory)).await.unwrap()
            else {
                panic!("Workspace registration failed");
            };
            let submission = self
                .bridge
                .create_session(
                    &workspace.workspace_id.to_string(),
                    ProviderProfile::Codex,
                    None,
                    None,
                )
                .await;
            let CreateSubmission::Recorded { operation } = submission else {
                panic!("{submission:?}");
            };
            let status = self
                .bridge
                .create_status(Some(&operation.reference.to_string()))
                .await;
            let [created] = status.operations.as_slice() else {
                panic!("{status:?}");
            };
            let CreateDisposition::Launched {
                runtime,
                current: PaneLiveness::Live,
                ..
            } = &created.disposition
            else {
                panic!("{created:?}");
            };
            wait_for(|| async {
                self.live_runtimes()
                    .await?
                    .into_iter()
                    .find(|live| {
                        (live.session, live.runtime) == (runtime.session_id, runtime.runtime_id)
                    })
                    .context("New managed runtime unavailable")
            })
            .await
            .unwrap()
        }

        async fn live_runtimes(&self) -> Result<Vec<LiveRuntime>> {
            let agent = self.machine.observations.lock().unwrap().agent.unwrap();
            managed_runtimes(&self.machine, &self.scope, agent, &[]).await
        }

        async fn history(
            &self,
            agent: InstalledAgentIdentity,
            cursor: Option<String>,
        ) -> Vec<SessionHistoryRow> {
            let response = desktop_session_on_instance(
                &self.machine,
                &self.scope,
                agent,
                DesktopSessionRequest::History { cursor },
            )
            .await
            .unwrap();
            let DesktopSessionResponse::History { rows, .. } = response else {
                panic!("{response:?}");
            };
            rows
        }

        async fn stop_during_repair(
            &self,
            intent: &Intent,
            target: &LiveRuntime,
            disposition: StopDuringRepair,
        ) -> (ServiceStatus, InstalledAgentIdentity, StopIdentity) {
            let expected = match disposition {
                StopDuringRepair::Stopped => StopStatus::Stopped,
                _ => StopStatus::Unconfirmed,
            };
            let before = prove_agent(&self.machine, &self.scope, intent)
                .await
                .unwrap()
                .registration
                .identity;
            let restarts = self.machine.observations.lock().unwrap().restarts;
            let commands_before = self.machine.entries().len();
            let gap = match disposition {
                StopDuringRepair::ExitAfterList => Some(RepairProcessGap::Exit),
                StopDuringRepair::RemovePaneAfterList => Some(RepairProcessGap::RemovePane),
                _ => None,
            };
            self.machine.observations.lock().unwrap().repair_process_gap =
                gap.map(|gap| (restarts + 1, target.pid, gap));
            let operation = StopIdentity {
                session_id: target.session,
                runtime_id: target.runtime,
                mutation_id: Uuid::new_v4(),
            };
            let gate = self.scope.home.join("stop-gate");
            create_directory(&gate, 0o700).unwrap();
            let dispatched = gate.join("dispatched");
            let stop = desktop_session_on_instance(
                &self.machine,
                &self.scope,
                before,
                DesktopSessionRequest::Stop {
                    session_id: operation.session_id,
                    expected_runtime_id: operation.runtime_id,
                    mutation_id: operation.mutation_id,
                },
            );
            let repair = async {
                timeout(INVENTORY_TIMEOUT, async {
                    while !dispatched.exists() {
                        sleep(Duration::from_millis(10)).await;
                    }
                })
                .await
                .expect("Host did not admit Stop and dispatch its guarded command");
                let (acknowledged, draining) = oneshot::channel();
                self.machine.observations.lock().unwrap().stop_drain_probe = Some(StopDrainProbe {
                    target_pid: target.pid,
                    inventoried_target: false,
                    acknowledged,
                });
                let release = async {
                    timeout(Duration::from_secs(1), async {
                        loop {
                            match desktop_session_on_instance(
                                &self.machine,
                                &self.scope,
                                before,
                                DesktopSessionRequest::Stop {
                                    session_id: operation.session_id,
                                    expected_runtime_id: operation.runtime_id,
                                    mutation_id: Uuid::nil(),
                                },
                            )
                            .await
                            .unwrap()
                            {
                                DesktopSessionResponse::Blocked {
                                    issue: ProductIssue::PendingUnavailable,
                                } => break,
                                DesktopSessionResponse::Blocked {
                                    issue: ProductIssue::InvalidRequest,
                                } => sleep(Duration::from_millis(5)).await,
                                other => panic!("unexpected Stop admission probe: {other:?}"),
                            }
                        }
                    })
                    .await
                    .expect("Repair did not close Stop admission");
                    assert_eq!(self.machine.observations.lock().unwrap().restarts, restarts);
                    let reply = match disposition {
                        StopDuringRepair::Stopped => "",
                        StopDuringRepair::LostReply => "drop",
                        StopDuringRepair::ExitAfterList | StopDuringRepair::RemovePaneAfterList => {
                            "skip"
                        }
                        StopDuringRepair::IndependentExit => {
                            exit_fixture_provider(
                                &self.machine.actual_tmux,
                                &self.scope.run(),
                                &target.pane,
                                target.pid,
                            )
                            .await;
                            "skip"
                        }
                    };
                    fs::write(gate.join("release-pending"), reply).unwrap();
                    fs::rename(gate.join("release-pending"), gate.join("release")).unwrap();
                    assert!(
                        timeout(INVENTORY_TIMEOUT, draining)
                            .await
                            .expect("Restart did not acknowledge Stop drain")
                            .unwrap(),
                        "Repair did not inventory the admitted Stop's target before Restart"
                    );
                };
                tokio::join!(self.bridge.repair_agent(), release).0
            };
            let (reply, status) = tokio::join!(stop, repair);
            let expected_reply = DesktopSessionResponse::Stop {
                operation,
                status: expected,
            };
            // @invariant: Restart may close the old connection after Stop settles, before its reply.
            if let Ok(reply) = reply {
                assert_eq!(reply, expected_reply);
            }
            assert_eq!(fs::read_to_string(dispatched).unwrap(), "stop\n");
            fs::remove_dir_all(gate).unwrap();
            assert!(
                self.machine
                    .observations
                    .lock()
                    .unwrap()
                    .repair_process_gap
                    .is_none()
            );
            assert!(
                self.machine.entries()[commands_before..]
                    .iter()
                    .filter(|argv| argv[0] == LAUNCHCTL)
                    .all(|argv| matches!(
                        argv[1].to_str(),
                        Some("managername" | "manageruid" | "list" | "print")
                    ))
            );

            let after = prove_agent(&self.machine, &self.scope, intent)
                .await
                .unwrap()
                .registration
                .identity;
            assert_eq!(after.registration, before.registration);
            assert_ne!(after.instance, before.instance);
            assert_ne!(after.birth, before.birth);
            assert_eq!(
                self.machine.observations.lock().unwrap().restarts,
                restarts + 1
            );
            let reply = desktop_session_on_instance(
                &self.machine,
                &self.scope,
                after,
                DesktopSessionRequest::StopStatus {
                    session_id: operation.session_id,
                    expected_runtime_id: operation.runtime_id,
                    mutation_id: operation.mutation_id,
                },
            )
            .await
            .unwrap();
            assert_eq!(reply, expected_reply);
            (status, after, operation)
        }

        async fn open(bridge: &DesktopBridge, runtime: &LiveRuntime) {
            let attached = bridge
                .attach_observer(&runtime.runtime.to_string())
                .await
                .unwrap();
            assert_eq!(
                (
                    attached.status.terminal.target.runtime_id,
                    attached.status.terminal.target.pid
                ),
                (runtime.runtime, runtime.pid)
            );
            bridge.detach(&attached.view_id);
        }

        async fn reject_writer_after_admission_change(
            &self,
            runtime: &LiveRuntime,
            tmux_generation: Option<Uuid>,
            fault_at_probe: Option<usize>,
        ) {
            let bridge = &self.bridge;
            let runtime = runtime.runtime.to_string();
            let observer = bridge.attach_observer(&runtime).await.unwrap();
            let original = bridge.view(&observer.view_id).unwrap();
            let expected = TerminalInventoryBinding::current(
                &observer.status.terminal,
                &bridge.inventory().await.unwrap(),
            )
            .unwrap();
            let candidate = bridge
                .upgrade_observer(
                    &runtime,
                    TerminalObserverUpgrade {
                        restoration: TerminalRestoration {
                            previous: observer.status.terminal.clone(),
                            agent_pid: expected.agent_pid,
                            session_id: expected.session_id,
                            operation_id: expected.operation_id,
                        },
                        owner: TerminalObserverOwner::Local,
                    },
                )
                .await
                .unwrap();
            let status = &candidate.status;
            bridge
                .acknowledge_grid(
                    &candidate.view_id,
                    GridAcknowledgement {
                        renderer_id: Uuid::new_v4(),
                        epoch: status.epoch,
                        revision: status.committed.revision,
                        size: status.committed.size,
                        focused: false,
                    },
                )
                .await
                .unwrap();

            let (requests, mut received) = tokio::sync::mpsc::unbounded_channel();
            bridge.views.lock().unwrap().writer_requests = Some(requests);
            {
                let mut observed = self.machine.observations.lock().unwrap();
                observed.fault_catalog_probe =
                    tmux_generation.is_none() && fault_at_probe.is_none();
                observed.fault_catalog_on_probe = fault_at_probe;
                observed.changed_tmux_generation = tmux_generation;
            }
            let error = bridge
                .confirm_writer(status.terminal.clone(), expected)
                .await
                .unwrap_err();
            assert_eq!(
                error.to_string(),
                if tmux_generation.is_some() {
                    "Installed terminal tmux scope changed"
                } else {
                    "Installed terminal admission unavailable (CatalogUnavailable)"
                }
            );
            assert!(bridge.view(&candidate.view_id).is_err());
            assert!(
                bridge
                    .input(
                        &candidate.view_id,
                        b"x".to_vec(),
                        &Uuid::new_v4().to_string(),
                        false
                    )
                    .await
                    .is_err()
            );
            assert!(
                bridge
                    .resize(
                        &candidate.view_id,
                        status.committed.size,
                        remote_sessions_host::model::ResizeEpoch {
                            agent: status.terminal.agent_epoch,
                            owner: Uuid::new_v4(),
                        },
                        Uuid::new_v4(),
                    )
                    .await
                    .is_err()
            );
            if fault_at_probe == Some(4) {
                let acquire: Request = decode(received.try_recv().unwrap().as_bytes()).unwrap();
                let release: Request = decode(received.try_recv().unwrap().as_bytes()).unwrap();
                assert!(
                    matches!(acquire, Request::AcquireTerminal { terminal } if terminal == status.terminal)
                );
                assert!(matches!(release, Request::Release { .. }));
            }
            assert!(matches!(
                received.try_recv(),
                Err(tokio::sync::mpsc::error::TryRecvError::Empty)
            ));
            bridge.views.lock().unwrap().writer_requests = None;

            assert!(Arc::ptr_eq(
                &original,
                &bridge.view(&observer.view_id).unwrap()
            ));
            let marker = b"output after writer confirmation failed";
            let mut tty = fs::OpenOptions::new()
                .write(true)
                .open(&original.tty)
                .unwrap();
            std::io::Write::write_all(&mut tty, marker).unwrap();
            drop(tty);
            timeout(PROBE_TIMEOUT, async {
                let mut bytes = Vec::new();
                while !bytes.windows(marker.len()).any(|window| window == marker) {
                    let chunk = bridge.read(&observer.view_id).await.unwrap();
                    assert!(!chunk.closed && !chunk.writable);
                    bytes.extend(chunk.data);
                }
            })
            .await
            .expect("Original observer lost PTY output after writer rejection");
            {
                let mut observed = self.machine.observations.lock().unwrap();
                observed.fault_catalog_probe = false;
                observed.changed_tmux_generation = None;
            }
            bridge.detach(&observer.view_id);
        }
    }

    #[test]
    fn w3_fixture_child() {
        let Some(capsule) = std::env::var_os("RS_W3_FIXTURE_CAPSULE") else {
            return;
        };
        let result =
            managed_launch_argument(&[OsString::from("__managed-launch"), capsule]).unwrap();
        panic!("Managed fixture launcher returned: {result:?}");
    }

    #[tokio::test]
    async fn w3_history_ipc_installed_admission() {
        let fixture = Fixture::new(false);
        let record = fixture.setup().await;
        let active = fixture.create_managed().await;
        let settled = fixture.create_managed().await;
        let bridge = Fixture::bridge_for(&fixture.scope, &fixture.machine);
        assert!(bridge.service_status().await.ready());
        let runtime_id = active.runtime.to_string();
        let observer = bridge.attach_observer(&runtime_id).await.unwrap();
        let w1_session = Uuid::new_v4();
        let w1_runtime = Uuid::new_v4();
        let w1_runtime_id = w1_runtime.to_string();
        let target = remote_sessions_host::model::TerminalTarget {
            runtime_id: w1_runtime,
            ..observer.status.terminal.target.clone()
        };
        let id = Uuid::new_v4();
        let wire = format!(
            r#"{{"proof":{{"kind":"w1","source_id":"{id}",
                 "source":{{"id":"fixture","state":[0,0],"catalog":[[0,0],[0,0],[0,0]],
                 "provision":"{id}","helper":[0,0],"tmux":"/original/tmux","tmux_binary":[0,0],
                 "tmux_socket":[0,0],"agent_socket":[0,0],"agent_pid":62,"agent_birth":1,"tmux_birth":1}},
                 "attempt":{{"key":"{id}","operation_id":"{id}","session_id":"{w1_session}",
                 "runtime_id":"{w1_runtime}","workspace_id":"{id}","profile":"codex","nonce":"{id}",
                 "generation":{{"pid":23,"start":1,"token":"{generation}"}},
                 "pane":{{"session":"$0","window":"@0","pane":"%0","pid":42}}}},
                 "terminal":{terminal}}}}}"#,
            generation = target.generation,
            terminal = encode(&target).unwrap(),
        );
        let pin: remote_sessions_host::w1_history::Route = decode(wire.as_bytes()).unwrap();
        remote_sessions_host::w1_history::seed_enrolled_route_fixture(
            &fixture.scope.catalog(),
            &pin,
        )
        .unwrap();
        let route = crate::HistoryRoute::new(w1_session, Box::new(pin)).unwrap();
        let installed = bridge.installed.as_ref().unwrap();
        let admission = installed.fresh_action().await.unwrap();
        installed
            .check_history_open(&admission, &route.pin, w1_session, w1_runtime, || Ok(()))
            .await
            .unwrap();
        let mutation_id = Uuid::new_v4();
        let rename = || DesktopSessionRequest::Rename {
            session_id: active.session,
            mutation_id,
            expected_title_revision: 0,
            display_name: "Verified installed title".into(),
        };
        let stop = |operation: StopIdentity| DesktopSessionRequest::Stop {
            session_id: operation.session_id,
            expected_runtime_id: operation.runtime_id,
            mutation_id: operation.mutation_id,
        };
        let status = |operation: StopIdentity| DesktopSessionRequest::StopStatus {
            session_id: operation.session_id,
            expected_runtime_id: operation.runtime_id,
            mutation_id: operation.mutation_id,
        };
        let operation = |runtime: &LiveRuntime| StopIdentity {
            session_id: runtime.session,
            runtime_id: runtime.runtime,
            mutation_id: Uuid::new_v4(),
        };
        let settled = operation(&settled);
        let active_stop = operation(&active);
        let stopped = |operation| DesktopSessionResponse::Stop {
            operation,
            status: StopStatus::Stopped,
        };
        assert_eq!(
            bridge.local_session_product(stop(settled)).await,
            stopped(settled)
        );
        let open_w1 = async || {
            bridge
                .attach_history_observer(
                    &w1_runtime_id,
                    crate::HistoryTarget {
                        session_id: w1_session,
                    },
                )
                .await
                .err()
                .expect("the fixture W1 pin has no original launchd service")
                .to_string()
        };
        assert_eq!(open_w1().await, "Invalid W1 source identity");

        let change_service = |change| {
            let mut observed = fixture.machine.observations.lock().unwrap();
            observed.changed_birth = None;
            observed.changed_tmux_generation = None;
            observed.hide_agent_job = false;
            observed.withhold_registration_proof = false;
            observed.change_service_on_probe = change;
        };
        for change in [
            ProbeServiceChange::TmuxBirth,
            ProbeServiceChange::TmuxGeneration,
            ProbeServiceChange::AgentJob,
            ProbeServiceChange::AgentRegistration,
        ] {
            for request in [rename(), stop(active_stop)] {
                change_service(Some(change));
                assert_eq!(
                    bridge.local_session_product(request).await,
                    DesktopSessionResponse::Blocked {
                        issue: ProductIssue::CatalogUnavailable
                    }
                );
            }
            change_service(Some(change));
            assert_eq!(
                open_w1().await,
                "Installed W1 History unavailable (CatalogUnavailable)"
            );
        }
        change_service(None);

        for issue in [
            ProductIssue::CatalogUnavailable,
            ProductIssue::CatalogUnsafe,
        ] {
            if issue == ProductIssue::CatalogUnavailable {
                fixture
                    .machine
                    .observations
                    .lock()
                    .unwrap()
                    .fault_catalog_probe = true;
            } else {
                let mut changed = read_record(&fixture.scope).unwrap().unwrap();
                changed.catalog.as_mut().unwrap().provision = Uuid::new_v4();
                save_record(&fixture.scope, &changed, true).unwrap();
            }
            assert_eq!(
                bridge.local_session_product(rename()).await,
                DesktopSessionResponse::Blocked { issue }
            );
            assert_eq!(
                bridge.local_session_product(stop(active_stop)).await,
                DesktopSessionResponse::Blocked { issue }
            );
            assert_eq!(
                open_w1().await,
                format!("Installed W1 History unavailable ({issue:?})")
            );
            assert!(
                installed
                    .check_history_open(&admission, &route.pin, w1_session, w1_runtime, || Ok(()))
                    .await
                    .is_err()
            );
            assert_eq!(
                route
                    .open_current(installed, w1_runtime, Uuid::new_v4(), || Ok(()))
                    .await
                    .unwrap_err()
                    .to_string(),
                format!("Installed W1 History unavailable ({issue:?})")
            );
            assert_eq!(
                bridge.local_session_product(status(settled)).await,
                stopped(settled)
            );
            assert_eq!(
                bridge.local_session_product(status(active_stop)).await,
                DesktopSessionResponse::Stop {
                    operation: active_stop,
                    status: StopStatus::Unconfirmed
                }
            );
            let marker = format!("native-read-{issue:?}");
            let output = System
                .run(
                    &record.intent.tmux,
                    &[
                        OsStr::new("-N"),
                        OsStr::new("-S"),
                        fixture.scope.run().join("tmux.sock").as_os_str(),
                        OsStr::new("send-keys"),
                        OsStr::new("-t"),
                        OsStr::new(&active.pane),
                        OsStr::new("-l"),
                        OsStr::new(&marker),
                    ],
                    &fixture.scope,
                )
                .await
                .unwrap();
            assert!(output.status.success());
            timeout(PROBE_TIMEOUT, async {
                let mut bytes = Vec::new();
                while !bytes
                    .windows(marker.len())
                    .any(|window| window == marker.as_bytes())
                {
                    let chunk = bridge.read(&observer.view_id).await.unwrap();
                    assert!(!chunk.writable && !chunk.closed);
                    bytes.extend(chunk.data);
                }
            })
            .await
            .expect("bound read-only output unavailable");

            fixture
                .machine
                .observations
                .lock()
                .unwrap()
                .fault_catalog_probe = false;
            save_record(&fixture.scope, &record, true).unwrap();
        }
        assert_eq!(
            bridge.local_session_product(rename()).await,
            DesktopSessionResponse::Renamed {
                session_id: active.session,
                display_name: "Verified installed title".into(),
                title_revision: 1,
            }
        );
        assert_eq!(
            bridge.local_session_product(stop(active_stop)).await,
            stopped(active_stop)
        );
        bridge.detach(&observer.view_id);
    }

    #[tokio::test]
    async fn w3_history_ipc_revalidates_rename_and_stop_at_dispatch() {
        use remote_sessions_host::installed::set_catalog_meta_provision_fixture;

        let fixture = Fixture::new(false);
        let record = fixture.setup().await;
        let runtime = fixture.create_managed().await;
        let catalog = fixture.scope.catalog();
        let identity = record.catalog.as_ref().unwrap();
        let registration = startup_socket(&fixture.scope.run(), record.intent.registration);
        let mutation_id = Uuid::new_v4();
        let rename = || DesktopSessionRequest::Rename {
            session_id: runtime.session,
            mutation_id,
            expected_title_revision: 0,
            display_name: "Final proof".into(),
        };
        let operation = StopIdentity {
            session_id: runtime.session,
            runtime_id: runtime.runtime,
            mutation_id: Uuid::new_v4(),
        };
        let stop = || DesktopSessionRequest::Stop {
            session_id: operation.session_id,
            expected_runtime_id: operation.runtime_id,
            mutation_id: operation.mutation_id,
        };
        for is_rename in [true, false] {
            for (drift, issue) in [
                (
                    CatalogProbeDrift::Provision(catalog.clone()),
                    ProductIssue::CatalogUnsafe,
                ),
                (
                    CatalogProbeDrift::AgentRegistration(registration.clone()),
                    ProductIssue::CatalogUnavailable,
                ),
                (
                    CatalogProbeDrift::TmuxGeneration,
                    ProductIssue::CatalogUnavailable,
                ),
            ] {
                fixture
                    .machine
                    .observations
                    .lock()
                    .unwrap()
                    .drift_after_catalog_probe = Some((2, drift));
                assert_eq!(
                    fixture
                        .bridge
                        .local_session_product(if is_rename { rename() } else { stop() })
                        .await,
                    DesktopSessionResponse::Blocked { issue },
                );
                {
                    let mut observed = fixture.machine.observations.lock().unwrap();
                    assert!(observed.drift_after_catalog_probe.is_none());
                    assert_eq!(observed.desktop_mutations, 0);
                    observed.changed_tmux_generation = None;
                }
                assert_eq!(CatalogIdentity::read(&catalog).unwrap(), *identity);
                assert_eq!(
                    fixture
                        .bridge
                        .local_session_product(DesktopSessionRequest::StopStatus {
                            session_id: operation.session_id,
                            expected_runtime_id: operation.runtime_id,
                            mutation_id: operation.mutation_id,
                        })
                        .await,
                    DesktopSessionResponse::Stop {
                        operation,
                        status: StopStatus::Unconfirmed
                    },
                );
                if registration.with_extension("parked").exists() {
                    fs::rename(registration.with_extension("parked"), &registration).unwrap();
                }
                set_catalog_meta_provision_fixture(&catalog, identity.provision).unwrap();
            }
        }
        assert!(matches!(
            fixture.bridge.local_session_product(rename()).await,
            DesktopSessionResponse::Renamed {
                title_revision: 1,
                ..
            }
        ));
        assert_eq!(
            fixture.bridge.local_session_product(stop()).await,
            DesktopSessionResponse::Stop {
                operation,
                status: StopStatus::Stopped
            },
        );
        assert_eq!(
            fixture
                .machine
                .observations
                .lock()
                .unwrap()
                .desktop_mutations,
            2
        );
    }

    #[tokio::test]
    async fn w3_agent_registration_capabilities_recheck_refuses_stale_proofs() {
        use remote_sessions_host::installed::set_catalog_meta_provision_fixture;

        let fixture = Fixture::new(false);
        let mut record = fixture.setup().await;
        record.complete = false;
        save_record(&fixture.scope, &record, true).unwrap();
        let catalog = fixture.scope.catalog();
        let identity = record.catalog.as_ref().unwrap();
        let registration = startup_socket(&fixture.scope.run(), record.intent.registration);
        let before = fixture.machine.bootstrap_entries();
        for (drift, service_issue, product_issue) in [
            (
                CatalogProbeDrift::Provision(catalog.clone()),
                ServiceIssue::CatalogBlocked,
                ProductIssue::CatalogUnsafe,
            ),
            (
                CatalogProbeDrift::AgentRegistration(registration.clone()),
                ServiceIssue::LabelOccupied,
                ProductIssue::CatalogUnavailable,
            ),
        ] {
            let record_before = fs::read(fixture.scope.record()).unwrap();
            let revision_before = LiveCatalogRevision::read(&catalog).unwrap();
            let commands_before = fixture.machine.entries().len();
            fixture
                .machine
                .observations
                .lock()
                .unwrap()
                .drift_after_catalog_probe = Some((1, drift));
            let status = fixture.bridge.service_status().await;
            // The probe deliberately changes either the catalog contents or
            // the registration socket. Recheck must leave the record alone.
            assert_eq!(fs::read(fixture.scope.record()).unwrap(), record_before);
            assert_eq!(CatalogIdentity::read(&catalog).unwrap(), *identity);
            assert_eq!(
                LiveCatalogRevision::read(&catalog).unwrap() != revision_before,
                service_issue == ServiceIssue::CatalogBlocked
            );
            assert_observational_commands(
                &fixture.machine.entries()[commands_before..],
                &record.intent.tmux,
            );
            assert!(!status.catalog_ready && !status.can_setup && !status.can_repair);
            assert_eq!(status.issue, Some(service_issue));
            assert_eq!(status.catalog_issue, Some(product_issue));
            assert_eq!(
                status.agent_ready,
                service_issue == ServiceIssue::CatalogBlocked
            );
            assert!(status.tmux_binary_ready && status.tmux_server_ready);
            assert_eq!(status.tmux_binary_version.as_deref(), Some(TMUX_VERSION));
            assert_eq!(status.tmux_server_version.as_deref(), Some(TMUX_VERSION));
            if registration.with_extension("parked").exists() {
                fs::rename(registration.with_extension("parked"), &registration).unwrap();
            }
            set_catalog_meta_provision_fixture(&catalog, identity.provision).unwrap();
        }
        assert_eq!(fixture.machine.bootstrap_entries(), before);
        let observed = fixture.machine.observations.lock().unwrap();
        assert_eq!(observed.restarts, 0);
        assert_eq!(observed.desktop_mutations, 0);
    }

    #[tokio::test]
    async fn w3_installed_setup_tracer_requires_registration_at_both_boundaries() {
        let fixture = Fixture::new(false);
        let mut record = fixture.setup().await;
        record.complete = false;
        let scope = &fixture.scope;
        let machine = &fixture.machine;
        save_record(scope, &record, true).unwrap();
        let registration = startup_socket(&scope.run(), record.intent.registration);
        let before = machine.bootstrap_entries();
        let saved = fs::read(scope.record()).unwrap();

        machine
            .observations
            .lock()
            .unwrap()
            .drift_after_server_probe = Some((
            2,
            ServerProbeDrift::RegistrationSocket(registration.clone()),
        ));
        assert_setup_action_refused(&fixture, ServiceIssue::LabelOccupied).await;
        assert!(!registration.exists());
        assert_eq!(fs::read(scope.record()).unwrap(), saved);
        assert_eq!(machine.bootstrap_entries(), before);
        fs::rename(registration.with_extension("parked"), &registration).unwrap();

        let tmux = machine.observations.lock().unwrap().tmux.take().unwrap();
        drop(tmux);
        let socket = scope.run().join("tmux.sock");
        if socket.exists() {
            fs::remove_file(&socket).unwrap();
        }
        machine
            .observations
            .lock()
            .unwrap()
            .lose_registration_on_job_list = Some((4, registration.clone()));
        assert_setup_action_refused(&fixture, ServiceIssue::LabelOccupied).await;
        assert!(!registration.exists());
        assert_eq!(fs::read(scope.record()).unwrap(), saved);
        assert_eq!(machine.bootstrap_entries(), before);
        assert!(!socket.exists());
        fs::rename(registration.with_extension("parked"), &registration).unwrap();
        assert!(fixture.setup().await.complete);
        assert_eq!(machine.bootstrap_entries().len(), before.len() + 1);
    }

    #[tokio::test]
    async fn w3_installed_services_refresh_fixed_jobs_after_server_probe() {
        let fixture = Fixture::new(false);
        let record = fixture.setup().await;
        let machine = &fixture.machine;
        let scope = &fixture.scope;
        let installed = fixture.bridge.installed.as_ref().unwrap();
        let bootstraps = machine.bootstrap_entries();
        for (drift, agent_lost) in [
            (ServerProbeDrift::TmuxJob, false),
            (ServerProbeDrift::AgentJob, true),
        ] {
            machine
                .observations
                .lock()
                .unwrap()
                .drift_after_server_probe = Some((2, drift));
            let status = observe_unchanged(&fixture, &record).await;
            assert!(!status.ready() && !status.can_setup && !status.can_repair);
            assert_eq!(status.agent_ready, !agent_lost);
            assert_eq!(status.catalog_ready, !agent_lost);
            assert_eq!(status.tmux_server_ready, agent_lost);
            assert!(status.tmux_binary_ready);
            assert_eq!(status.tmux_server_version.as_deref(), Some(TMUX_VERSION));
            let mut observed = machine.observations.lock().unwrap();
            assert!(observed.drift_after_server_probe.is_none());
            observed.tmux_job_override = None;
            observed.hide_agent_job = false;
        }

        machine
            .observations
            .lock()
            .unwrap()
            .drift_after_server_probe = Some((2, ServerProbeDrift::TmuxJob));
        assert_eq!(
            installed.fresh_action_on(machine, scope).await.unwrap_err(),
            ProductIssue::CatalogUnavailable
        );
        {
            let mut observed = machine.observations.lock().unwrap();
            assert!(observed.drift_after_server_probe.is_none());
            observed.tmux_job_override = None;
        }

        for vacant in [false, true] {
            if vacant {
                vacate_agent(&fixture, &record).await;
            }
            machine
                .observations
                .lock()
                .unwrap()
                .drift_after_server_probe = Some((2, ServerProbeDrift::TmuxJob));
            let (issue, _) = installed.repair_owned(machine, scope).await.unwrap_err();
            assert_eq!(issue, ServiceIssue::RepairUnverified);
            assert_eq!(read_record(scope).unwrap().as_ref(), Some(&record));
            assert_eq!(machine.bootstrap_entries(), bootstraps);
            let mut observed = machine.observations.lock().unwrap();
            assert!(observed.drift_after_server_probe.is_none());
            assert_eq!(observed.restarts, 0);
            assert_eq!(observed.restart_acks, 0);
            observed.tmux_job_override = None;
        }
        assert!(fixture.bridge.repair_agent().await.ready());
    }

    #[tokio::test]
    async fn w3_installed_setup_tracer() {
        let changed_bytes = Fixture::new(false);
        let pending_bytes = stage_incomplete(&changed_bytes).await;
        let catalog = changed_bytes.scope.catalog();
        provision_fixture(&catalog).unwrap();
        let original = CatalogIdentity::read(&catalog).unwrap();
        changed_bytes
            .machine
            .observations
            .lock()
            .unwrap()
            .append_catalog_on_job_list = Some(6);
        assert_eq!(
            changed_bytes.bridge.setup_services().await.issue,
            Some(ServiceIssue::CatalogBlocked)
        );
        assert_eq!(CatalogIdentity::read(&catalog).unwrap(), original);
        assert_eq!(
            read_record(&changed_bytes.scope).unwrap(),
            Some(pending_bytes)
        );
        assert!(changed_bytes.machine.bootstrap_entries().is_empty());

        let interrupted = Fixture::new(false);
        let pending = stage_incomplete(&interrupted).await;
        let catalog = interrupted.scope.catalog();
        provision_fixture(&catalog).unwrap();
        let original = CatalogIdentity::read(&catalog).unwrap();
        provision_fixture(&catalog.with_file_name("replacement-catalog")).unwrap();
        let before = fs::read(interrupted.scope.record()).unwrap();
        interrupted
            .machine
            .observations
            .lock()
            .unwrap()
            .replace_catalog_on_job_list = Some(6);
        assert_eq!(
            interrupted.bridge.setup_services().await.issue,
            Some(ServiceIssue::CatalogBlocked)
        );
        assert_ne!(CatalogIdentity::read(&catalog).unwrap(), original);
        assert_eq!(fs::read(interrupted.scope.record()).unwrap(), before);
        assert_eq!(read_record(&interrupted.scope).unwrap(), Some(pending));
        assert!(interrupted.machine.bootstrap_entries().is_empty());
        assert!(
            interrupted
                .machine
                .entries()
                .iter()
                .flatten()
                .all(|arg| arg != "catalog-init")
        );
        fs::rename(&catalog, catalog.with_file_name("replacement-catalog")).unwrap();
        fs::rename(catalog.with_file_name("retained-catalog"), &catalog).unwrap();
        assert_eq!(interrupted.setup().await.catalog, Some(original));

        let before_agent = Fixture::new(false);
        stage_incomplete(&before_agent).await;
        let catalog = before_agent.scope.catalog();
        provision_fixture(&catalog).unwrap();
        let original = CatalogIdentity::read(&catalog).unwrap();
        provision_fixture(&catalog.with_file_name("replacement-catalog")).unwrap();
        before_agent
            .machine
            .observations
            .lock()
            .unwrap()
            .replace_catalog_on_job_list = Some(9);
        assert_setup_action_refused(&before_agent, ServiceIssue::CatalogBlocked).await;
        assert_ne!(CatalogIdentity::read(&catalog).unwrap(), original);
        let recorded = read_record(&before_agent.scope).unwrap().unwrap();
        assert!(!recorded.complete);
        assert_eq!(recorded.catalog, Some(original));
        let bootstraps = before_agent.machine.bootstrap_entries();
        assert_eq!(bootstraps.len(), 1);
        assert_eq!(
            bootstraps[0][3],
            before_agent.scope.definition(TMUX).into_os_string()
        );

        let fixture = Fixture::new(false);
        fixture.machine.observations.lock().unwrap().withhold_tmux = true;
        let unavailable = fixture.bridge.service_status().await;
        assert_eq!(unavailable.setup, SetupState::Required);
        assert_eq!(unavailable.issue, Some(ServiceIssue::TmuxRequired));
        assert!(!unavailable.can_setup);
        fixture.machine.observations.lock().unwrap().withhold_tmux = false;
        let empty = fixture.bridge.service_status().await;
        assert_eq!(empty.setup, SetupState::Required);
        assert!(empty.can_setup);
        assert!(fixture.machine.bootstrap_entries().is_empty());
        assert!(!fixture.scope.root().exists());
        assert!(fixture.bridge.inventory().await.is_err());

        let record = fixture.setup().await;
        let expected = |label| {
            vec![
                OsString::from(LAUNCHCTL),
                OsString::from("bootstrap"),
                format!("gui/{}", fixture.scope.uid).into(),
                fixture.scope.definition(label).into_os_string(),
            ]
        };
        assert_eq!(
            fixture.machine.bootstrap_entries(),
            [expected(TMUX), expected(AGENT)]
        );
        assert_eq!(
            fs::symlink_metadata(fixture.scope.run()).unwrap().mode() & 0o777,
            0o700
        );
        assert!(fixture.scope.run().as_os_str().len() <= 80);
        assert!(
            record
                .intent
                .agent_definition
                .contains("<key>Sockets</key>")
        );
        assert!(
            record
                .intent
                .tmux_definition
                .contains("<string>-D</string><string>-S</string>")
        );
        assert_eq!(fixture.bridge.directory().unwrap(), &fixture.scope.run());
        assert_eq!(fixture.bridge.tmux_path().unwrap(), &record.intent.tmux);

        let runtime = fixture.create_managed().await;
        Fixture::open(&fixture.bridge, &runtime).await;
        fixture.bridge.detach_all();
        assert_eq!(
            wait_for(|| fixture.live_runtimes()).await.unwrap(),
            std::slice::from_ref(&runtime)
        );
        let commands = fixture.machine.entries().len();
        let before = fs::read(fixture.scope.record()).unwrap();
        let relaunched = Fixture::bridge_for(&fixture.scope, &fixture.machine);
        assert!(relaunched.service_status().await.ready());
        assert_observational_commands(&fixture.machine.entries()[commands..], &record.intent.tmux);
        assert_eq!(fs::read(fixture.scope.record()).unwrap(), before);
        Fixture::open(&relaunched, &runtime).await;

        let database = fixture.scope.catalog().join("catalog.sqlite3");
        let retained = database.with_file_name("retained.sqlite3");
        fs::rename(&database, &retained).unwrap();
        let retained_time = fs::metadata(&retained).unwrap().modified().unwrap();
        let blocked = relaunched.service_status().await;
        assert!(blocked.agent_ready && blocked.tmux_binary_ready);
        assert_eq!(blocked.tmux_server_version.as_deref(), Some(TMUX_VERSION));
        assert!(!blocked.catalog_ready && !blocked.ready());
        assert_eq!(blocked.issue, Some(ServiceIssue::CatalogBlocked));
        assert!(!database.exists());
        assert_eq!(
            fs::metadata(retained).unwrap().modified().unwrap(),
            retained_time
        );
    }

    async fn setup_catalog_drift(
        fixture: &Fixture,
        final_list: usize,
        bootstrap_count: usize,
    ) -> CatalogIdentity {
        use remote_sessions_host::installed::set_catalog_meta_provision_fixture;

        stage_incomplete(fixture).await;
        let scope = &fixture.scope;
        let machine = &fixture.machine;
        let catalog = scope.catalog();
        provision_fixture(&catalog).unwrap();
        let identity = CatalogIdentity::read(&catalog).unwrap();
        let revision = LiveCatalogRevision::read(&catalog).unwrap();
        machine
            .observations
            .lock()
            .unwrap()
            .change_catalog_on_job_list = Some(final_list);

        assert_setup_action_refused(fixture, ServiceIssue::CatalogBlocked).await;
        assert!(
            machine
                .observations
                .lock()
                .unwrap()
                .change_catalog_on_job_list
                .is_none()
        );
        let record = read_record(scope).unwrap().unwrap();
        assert!(!record.complete);
        assert_eq!(record.catalog.as_ref(), Some(&identity));
        assert_eq!(CatalogIdentity::read(&catalog).unwrap(), identity);
        assert!(revision.verify_at(&catalog).is_err());
        assert_eq!(machine.bootstrap_entries().len(), bootstrap_count);
        assert_setup_refused(fixture, ServiceIssue::CatalogBlocked).await;
        set_catalog_meta_provision_fixture(&catalog, identity.provision).unwrap();
        identity
    }

    #[tokio::test]
    async fn w3_installed_setup_tracer_refuses_catalog_drift_before_tmux_bootstrap() {
        let fixture = Fixture::new(false);
        setup_catalog_drift(&fixture, 7, 0).await;
        assert!(fixture.bridge.service_status().await.can_setup);
        assert!(fixture.machine.bootstrap_entries().is_empty());
    }

    #[tokio::test]
    async fn w3_installed_setup_tracer_keeps_catalog_proof_until_agent_handoff() {
        use remote_sessions_host::installed::set_catalog_meta_provision_fixture;

        let fixture = Fixture::new(false);
        let identity = setup_catalog_drift(&fixture, 9, 1).await;
        let machine = &fixture.machine;
        machine.observations.lock().unwrap().change_tmux_on_job_list =
            Some((3, TmuxProofDrift::Generation));
        assert_setup_action_refused(&fixture, ServiceIssue::TmuxUnavailable).await;
        assert_eq!(machine.bootstrap_entries().len(), 1);
        {
            let mut observed = machine.observations.lock().unwrap();
            assert!(observed.change_tmux_on_job_list.is_none());
            observed.changed_tmux_generation = None;
        }

        machine
            .observations
            .lock()
            .unwrap()
            .change_catalog_on_job_list = Some(3);
        assert_setup_action_refused(&fixture, ServiceIssue::CatalogBlocked).await;
        assert_eq!(machine.bootstrap_entries().len(), 1);
        set_catalog_meta_provision_fixture(&fixture.scope.catalog(), identity.provision).unwrap();
        assert_eq!(fixture.setup().await.catalog, Some(identity));
        assert_eq!(machine.bootstrap_entries().len(), 2);
    }

    fn assert_observational_commands(entries: &[Vec<OsString>], tmux: &Path) {
        assert!(
            entries.iter().all(|argv| {
                if argv[0] == LAUNCHCTL {
                    matches!(
                        argv[1].to_str(),
                        Some("managername" | "manageruid" | "list")
                    )
                } else {
                    argv[0] == tmux.as_os_str()
                        && (argv[1] == "-V"
                            || argv.get(4).is_some_and(|arg| arg == "display-message")
                            || argv.iter().any(|arg| {
                                arg == "list-sessions"
                                    || arg == "list-panes"
                                    || arg == "show-options"
                            }))
                }
            }),
            "{entries:?}"
        );
    }

    #[tokio::test]
    async fn w3_tmux_binary_and_server_versions_are_independent() {
        let fixture = Fixture::new(false);
        fixture.machine.observations.lock().unwrap().binary_version = Some("3.7");
        let binary = tmux_binary_version(
            &fixture.machine,
            &fixture.scope,
            &fixture.machine.tmux_wrapper,
        )
        .await
        .unwrap();
        let socket = LocalFileIdentity {
            device: 1,
            inode: 2,
        };
        for (binary, server, binary_ready, server_ready) in [
            (binary.as_str(), "3.8", false, true),
            ("3.8", "3.7", true, false),
        ] {
            let server_observation =
                parse_tmux_server(&format!("{server}|42|12|"), 42, 3, socket).unwrap();
            let mut status = ServiceStatus::empty(SetupState::Complete, None);
            status.agent_ready = true;
            status.catalog_ready = true;
            status.observe_tmux(Some(binary.to_owned()), Some(&server_observation));
            status.qualify_tmux_server(Some(&server_observation), Job::Loaded(Some(42)));
            assert_eq!(status.tmux_binary_version.as_deref(), Some(binary));
            assert_eq!(status.tmux_server_version.as_deref(), Some(server));
            assert_eq!(status.tmux_binary_ready, binary_ready);
            assert_eq!(status.tmux_server_ready, server_ready);
            assert!(!status.ready());
        }
    }

    fn catalog_snapshot(scope: &Scope) -> Option<Vec<(OsString, Vec<u8>)>> {
        let catalog = scope.catalog();
        if !catalog.exists() {
            return None;
        }
        let mut files: Vec<_> = fs::read_dir(catalog)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), fs::read(entry.path()).unwrap())
            })
            .collect();
        files.sort();
        Some(files)
    }

    async fn observe_unchanged(fixture: &Fixture, record: &Record) -> ServiceStatus {
        let before = fs::read(fixture.scope.record()).unwrap();
        let catalog = catalog_snapshot(&fixture.scope);
        let commands = fixture.machine.entries().len();
        let status = fixture.bridge.service_status().await;
        assert_eq!(
            read_scoped_record(&fixture.scope).unwrap().unwrap().catalog,
            record.catalog
        );
        assert_eq!(fs::read(fixture.scope.record()).unwrap(), before);
        assert_eq!(catalog_snapshot(&fixture.scope), catalog);
        assert_observational_commands(&fixture.machine.entries()[commands..], &record.intent.tmux);
        status
    }

    async fn stage_incomplete(fixture: &Fixture) -> Record {
        let tmux = find_tmux(&fixture.machine, &fixture.scope, &mut None)
            .await
            .unwrap();
        fixture.scope.prepare_root().unwrap();
        let _lock = setup_lock(&fixture.scope).unwrap();
        fixture
            .bridge
            .installed
            .as_ref()
            .unwrap()
            .prepare(&fixture.scope, tmux)
            .unwrap()
    }

    async fn assert_setup_action_refused(fixture: &Fixture, expected: ServiceIssue) {
        // Keep the drift injection in the action. Its diagnostic refresh also queries jobs
        // after the catalog lock is released and could consume an unreached injection.
        let (issue, error) = fixture
            .bridge
            .installed
            .as_ref()
            .unwrap()
            .setup_owned(&fixture.machine, &fixture.scope)
            .await
            .unwrap_err();
        assert_eq!(issue, expected, "{error:#}");
    }

    async fn assert_setup_refused(fixture: &Fixture, issue: ServiceIssue) {
        let record = fs::read(fixture.scope.record()).unwrap();
        let catalog = catalog_snapshot(&fixture.scope);
        let commands = fixture.machine.entries().len();
        assert_eq!(fixture.bridge.setup_services().await.issue, Some(issue));
        assert_eq!(fs::read(fixture.scope.record()).unwrap(), record);
        assert_eq!(catalog_snapshot(&fixture.scope), catalog);
        assert!(fixture.machine.entries()[commands..].iter().all(|argv| {
            !argv
                .iter()
                .any(|arg| arg == "catalog-init" || arg == "bootstrap")
        }));
    }

    async fn vacate_agent(fixture: &Fixture, record: &Record) {
        let task = {
            let mut observed = fixture.machine.observations.lock().unwrap();
            observed.agent = None;
            observed.agent_task.take().unwrap()
        };
        task.abort();
        assert!(task.await.unwrap_err().is_cancelled());
        let registration = startup_socket(&fixture.scope.run(), record.intent.registration);
        fs::remove_file(registration).unwrap();
        let health = fixture.scope.run().join("agent.sock");
        if let Err(error) = fs::remove_file(&health) {
            assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
        }
        // The aborted server closes the catalog worker's queue before that thread releases its lock.
        wait_for(|| async {
            File::open(fixture.scope.catalog().join("catalog.lock"))?.try_lock()?;
            Ok(())
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn w3_installed_agent_repair_invalid_agent_record_keeps_tmux_diagnostics() {
        let fixture = Fixture::new(false);
        let mut record = fixture.setup().await;
        let scope = &fixture.scope;
        let machine = &fixture.machine;
        let before = machine.bootstrap_entries();
        let helper = helper_path(scope, &record.intent.helper.digest);
        let contents = fs::read(&helper).unwrap();
        for invalid_definition in [true, false] {
            if invalid_definition {
                record
                    .intent
                    .agent_definition
                    .push_str("invalid recorded definition");
                save_record(scope, &record, true).unwrap();
            } else {
                record.intent.agent_definition = record.intent.agent_definition(scope).unwrap();
                save_record(scope, &record, true).unwrap();
                fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
                fs::write(&helper, b"wrong staged contents").unwrap();
                fs::set_permissions(&helper, fs::Permissions::from_mode(0o500)).unwrap();
            }
            let status = observe_unchanged(&fixture, &record).await;
            assert_eq!(status.setup, SetupState::Blocked);
            assert_eq!(status.issue, Some(ServiceIssue::StateUnsafe));
            assert!(status.tmux_binary_ready && status.tmux_server_ready);
            assert_eq!(status.tmux_binary_version.as_deref(), Some(TMUX_VERSION));
            assert_eq!(status.tmux_server_version.as_deref(), Some(TMUX_VERSION));
            assert!(!status.agent_ready && !status.catalog_ready);
            assert!(!status.can_setup && !status.can_repair);
            assert_setup_refused(&fixture, ServiceIssue::StateUnsafe).await;
            assert_eq!(
                fixture.bridge.repair_agent().await.issue,
                Some(ServiceIssue::StateUnsafe)
            );
            assert_eq!(machine.bootstrap_entries(), before);
            assert_eq!(machine.observations.lock().unwrap().restart_acks, 0);
        }
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o700)).unwrap();
        fs::write(&helper, contents).unwrap();
        fs::set_permissions(&helper, fs::Permissions::from_mode(0o500)).unwrap();
        assert!(observe_unchanged(&fixture, &record).await.ready());
    }

    #[tokio::test]
    async fn w3_agent_registration_capabilities() {
        use remote_sessions_host::installed::set_catalog_meta_provision_fixture;

        let fixture = Fixture::new(false);
        assert!(fixture.bridge.service_status().await.can_setup);
        let mut record = fixture.setup().await;
        assert!(observe_unchanged(&fixture, &record).await.can_repair);
        let bootstraps = fixture.machine.bootstrap_entries();
        let agent_definition = fixture.scope.definition(AGENT);
        let tmux_definition = fixture.scope.definition(TMUX);
        fs::remove_file(&agent_definition).unwrap();
        for conflicting in [false, true] {
            if conflicting {
                fs::write(&agent_definition, "conflicting agent definition").unwrap();
            }
            let status = observe_unchanged(&fixture, &record).await;
            assert_eq!(status.setup, SetupState::Blocked);
            assert_eq!(status.issue, Some(ServiceIssue::StateUnsafe));
            assert!(status.tmux_binary_ready && status.tmux_server_ready);
            assert_eq!(status.tmux_binary_version.as_deref(), Some(TMUX_VERSION));
            assert_eq!(status.tmux_server_version.as_deref(), Some(TMUX_VERSION));
            assert!(!status.agent_ready && !status.catalog_ready);
            assert!(!status.can_setup && !status.can_repair);
            assert_setup_refused(
                &fixture,
                if conflicting {
                    ServiceIssue::StateUnsafe
                } else {
                    ServiceIssue::LabelOccupied
                },
            )
            .await;
            assert!(fixture.bridge.repair_agent().await.issue.is_some());
        }
        let socket = fixture.scope.run().join("tmux.sock");
        let parked_socket = socket.with_file_name("parked.sock");
        fs::rename(&socket, &parked_socket).unwrap();
        let unproved = observe_unchanged(&fixture, &record).await;
        assert!(unproved.tmux_binary_ready && !unproved.tmux_server_ready);
        assert!(unproved.tmux_server_version.is_none());
        fs::rename(&parked_socket, &socket).unwrap();

        for job in [Job::Absent, Job::Loaded(None)] {
            fixture
                .machine
                .observations
                .lock()
                .unwrap()
                .tmux_job_override = Some(job);
            let unregistered = observe_unchanged(&fixture, &record).await;
            assert!(unregistered.tmux_binary_ready && !unregistered.tmux_server_ready);
            assert_eq!(
                unregistered.tmux_server_version.as_deref(),
                Some(TMUX_VERSION)
            );
        }
        fixture
            .machine
            .observations
            .lock()
            .unwrap()
            .tmux_job_override = None;
        fs::remove_file(&tmux_definition).unwrap();
        let missing = observe_unchanged(&fixture, &record).await;
        assert!(missing.tmux_binary_ready && !missing.tmux_server_ready);
        fs::write(&tmux_definition, "conflicting tmux definition").unwrap();
        let conflicting = observe_unchanged(&fixture, &record).await;
        assert!(conflicting.tmux_binary_ready && !conflicting.tmux_server_ready);
        fs::remove_file(&tmux_definition).unwrap();
        fs::remove_file(&agent_definition).unwrap();
        provision_definition(&fixture.scope, TMUX, &record.intent.tmux_definition).unwrap();
        provision_definition(&fixture.scope, AGENT, &record.intent.agent_definition).unwrap();
        assert_eq!(fixture.machine.observations.lock().unwrap().restarts, 0);
        assert_eq!(fixture.machine.bootstrap_entries(), bootstraps);

        assert!(fixture.bridge.repair_agent().await.ready());
        assert_eq!(fixture.machine.observations.lock().unwrap().restarts, 1);
        assert_eq!(fixture.machine.bootstrap_entries(), bootstraps);
        fixture.machine.observations.lock().unwrap().binary_version = Some("3.7");
        let mismatch = observe_unchanged(&fixture, &record).await;
        assert_eq!(mismatch.tmux_binary_version.as_deref(), Some("3.7"));
        assert_eq!(mismatch.tmux_server_version.as_deref(), Some(TMUX_VERSION));
        assert!(!mismatch.ready() && !mismatch.can_repair);
        fixture.machine.observations.lock().unwrap().binary_version = None;
        record.complete = false;
        save_record(&fixture.scope, &record, true).unwrap();
        let incomplete = observe_unchanged(&fixture, &record).await;
        assert!(incomplete.can_setup && incomplete.can_repair);
        fixture
            .machine
            .observations
            .lock()
            .unwrap()
            .fault_catalog_probe = true;
        let faulted = observe_unchanged(&fixture, &record).await;
        assert!(
            faulted.agent_ready
                && !faulted.catalog_ready
                && !faulted.can_setup
                && !faulted.can_repair
        );
        assert_eq!(
            record.catalog,
            Some(CatalogIdentity::read(&fixture.scope.catalog()).unwrap())
        );
        assert!(
            prove_agent(&fixture.machine, &fixture.scope, &record.intent)
                .await
                .is_ok()
        );
        fixture
            .machine
            .observations
            .lock()
            .unwrap()
            .fault_catalog_probe = false;
        record = fixture.setup().await;
        assert_eq!(fixture.machine.bootstrap_entries(), bootstraps);

        let journal = fixture.scope.catalog().join("catalog.sqlite3-journal");
        fs::write(&journal, b"in-flight catalog write").expect("stage transient SQLite journal");
        fixture
            .machine
            .observations
            .lock()
            .unwrap()
            .clear_catalog_journal_on_probe = Some(journal.clone());
        let after_catalog_write = fixture.bridge.service_status().await;
        assert!(after_catalog_write.catalog_ready && after_catalog_write.can_repair);
        assert!(!journal.exists());

        fixture
            .machine
            .observations
            .lock()
            .unwrap()
            .withhold_registration_proof = true;
        let live = observe_agent(&fixture.machine, &fixture.scope, &record.intent, None)
            .await
            .unwrap();
        let live_pid = live.0.pid;
        assert_eq!(
            jobs(&fixture.machine, &fixture.scope).await.unwrap().agent,
            Job::Loaded(Some(live_pid))
        );
        drop(live);
        let ambiguous = observe_unchanged(&fixture, &record).await;
        assert_eq!(ambiguous.issue, Some(ServiceIssue::LabelOccupied));
        assert!(ambiguous.tmux_binary_ready && ambiguous.tmux_server_ready);
        assert_eq!(ambiguous.tmux_binary_version.as_deref(), Some(TMUX_VERSION));
        assert_eq!(ambiguous.tmux_server_version.as_deref(), Some(TMUX_VERSION));
        assert!(!ambiguous.agent_ready && !ambiguous.catalog_ready);
        assert!(!ambiguous.can_setup && !ambiguous.can_repair);

        for job in [Job::Absent, Job::Loaded(Some(live_pid))] {
            fixture
                .machine
                .observations
                .lock()
                .unwrap()
                .tmux_job_override = Some(job);
            let unqualified = observe_unchanged(&fixture, &record).await;
            assert_eq!(unqualified.issue, Some(ServiceIssue::LabelOccupied));
            assert!(unqualified.tmux_binary_ready && !unqualified.tmux_server_ready);
            assert_eq!(
                unqualified.tmux_server_version.as_deref(),
                Some(TMUX_VERSION)
            );
            assert!(!unqualified.can_setup && !unqualified.can_repair);
        }
        {
            let mut observed = fixture.machine.observations.lock().unwrap();
            observed.tmux_job_override = None;
            observed.withhold_registration_proof = false;
        }
        let healthy = observe_unchanged(&fixture, &record).await;
        assert!(healthy.ready() && healthy.can_repair && !healthy.can_setup);

        for complete in [true, false] {
            vacate_agent(&fixture, &record).await;
            record.complete = complete;
            save_record(&fixture.scope, &record, true).unwrap();
            fixture
                .machine
                .observations
                .lock()
                .unwrap()
                .agent_without_health = true;
            let ambiguous = observe_unchanged(&fixture, &record).await;
            assert_eq!(ambiguous.issue, Some(ServiceIssue::LabelOccupied));
            assert!(!ambiguous.can_setup && !ambiguous.can_repair);
            fixture
                .machine
                .observations
                .lock()
                .unwrap()
                .agent_without_health = false;
            assert!(observe_unchanged(&fixture, &record).await.can_repair);
            let bootstraps = fixture.machine.bootstrap_entries().len();
            assert!(fixture.bridge.repair_agent().await.ready());
            let entries = fixture.machine.bootstrap_entries();
            assert_eq!(entries.len(), bootstraps + 1);
            assert_eq!(
                entries.last().unwrap().last().unwrap(),
                fixture.scope.definition(AGENT).as_os_str()
            );
            record = read_record(&fixture.scope).unwrap().unwrap();
            assert!(record.complete);
        }

        let valid = Fixture::new(false);
        let pending = stage_incomplete(&valid).await;
        let path = valid.scope.catalog();
        provision_fixture(&path).unwrap();
        let original = CatalogIdentity::read(&path).unwrap();
        let lock_path = path.join("catalog.lock");
        let lock = File::open(&lock_path).unwrap();
        lock.try_lock().unwrap();
        assert!(!observe_unchanged(&valid, &pending).await.can_setup);
        assert_setup_refused(&valid, ServiceIssue::CatalogBlocked).await;
        drop(lock);
        let parked = valid.scope.root().join("retained-lock");
        fs::rename(&lock_path, &parked).unwrap();
        assert!(!observe_unchanged(&valid, &pending).await.can_setup);
        assert_setup_refused(&valid, ServiceIssue::CatalogBlocked).await;
        assert!(!lock_path.exists());
        fs::rename(parked, lock_path).unwrap();
        assert!(observe_unchanged(&valid, &pending).await.can_setup);
        let completed = valid.setup().await;
        assert_eq!(completed.catalog, Some(original));
        assert!(completed.complete);
        assert!(
            !valid
                .machine
                .entries()
                .iter()
                .flatten()
                .any(|arg| arg == "catalog-init")
        );

        let mismatch = Fixture::new(false);
        let pending = stage_incomplete(&mismatch).await;
        let path = mismatch.scope.catalog();
        provision_fixture(&path).unwrap();
        let original = CatalogIdentity::read(&path).unwrap();
        let provision = fs::read(path.join("catalog.provision")).unwrap();
        set_catalog_meta_provision_fixture(&path, Uuid::new_v4()).unwrap();
        let database = fs::read(path.join("catalog.sqlite3")).unwrap();
        assert_eq!(&database[..16], b"SQLite format 3\0");
        assert_eq!(&database[18..20], &[1, 1]);
        assert_eq!(fs::read(path.join("catalog.provision")).unwrap(), provision);
        assert_eq!(CatalogIdentity::read(&path).unwrap(), original);
        for suffix in ["journal", "wal", "shm"] {
            assert!(!path.join(format!("catalog.sqlite3-{suffix}")).exists());
        }
        assert!(!observe_unchanged(&mismatch, &pending).await.can_setup);
        assert_setup_refused(&mismatch, ServiceIssue::CatalogBlocked).await;

        let occupied = Fixture::new(false);
        let pending = stage_incomplete(&occupied).await;
        provision_fixture(&occupied.scope.catalog()).unwrap();
        occupied
            .machine
            .observations
            .lock()
            .unwrap()
            .agent_without_health = true;
        assert!(!observe_unchanged(&occupied, &pending).await.can_setup);
        assert_setup_refused(&occupied, ServiceIssue::LabelOccupied).await;

        let absent = Fixture::new(false);
        let pending = stage_incomplete(&absent).await;
        assert!(observe_unchanged(&absent, &pending).await.can_setup);
        assert!(!absent.scope.catalog().exists());
        let completed = absent.setup().await;
        assert!(completed.complete && completed.catalog.is_some());
        assert_eq!(
            absent
                .machine
                .entries()
                .iter()
                .flatten()
                .filter(|arg| *arg == "catalog-init")
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn w3_installed_agent_repair_refreshes_tmux_after_final_job_query() {
        let fixture = Fixture::new(false);
        let record = fixture.setup().await;
        let scope = &fixture.scope;
        let machine = &fixture.machine;
        let installed = fixture.bridge.installed.as_ref().unwrap();
        let before = machine.bootstrap_entries();
        let socket = scope.run().join("tmux.sock");
        machine.observations.lock().unwrap().change_tmux_on_job_list =
            Some((4, TmuxProofDrift::Generation));
        assert_eq!(
            installed.fresh_action_on(machine, scope).await.unwrap_err(),
            ProductIssue::CatalogUnavailable
        );
        {
            let mut observed = machine.observations.lock().unwrap();
            assert!(observed.change_tmux_on_job_list.is_none());
            observed.changed_tmux_generation = None;
        }
        assert!(installed.fresh_action_on(machine, scope).await.is_ok());
        let catalog = scope.catalog();
        let identity = record.catalog.as_ref().unwrap();
        machine
            .observations
            .lock()
            .unwrap()
            .change_catalog_on_job_list = Some(4);
        assert_eq!(
            installed.fresh_action_on(machine, scope).await.unwrap_err(),
            ProductIssue::CatalogUnsafe
        );
        assert_eq!(CatalogIdentity::read(&catalog).unwrap(), *identity);
        remote_sessions_host::installed::set_catalog_meta_provision_fixture(
            &catalog,
            identity.provision,
        )
        .unwrap();
        assert!(installed.fresh_action_on(machine, scope).await.is_ok());

        for vacant in [false, true] {
            if vacant {
                vacate_agent(&fixture, &record).await;
            }
            for drift in [
                TmuxProofDrift::Generation,
                TmuxProofDrift::Birth,
                TmuxProofDrift::Socket,
            ] {
                {
                    let mut observed = machine.observations.lock().unwrap();
                    observed.change_tmux_on_job_list = Some((if vacant { 2 } else { 4 }, drift));
                }
                let (issue, _) = installed.repair_owned(machine, scope).await.unwrap_err();
                assert_eq!(issue, ServiceIssue::RepairUnverified);
                assert_eq!(machine.bootstrap_entries(), before);
                assert_eq!(read_record(scope).unwrap().as_ref(), Some(&record));
                let mut observed = machine.observations.lock().unwrap();
                assert!(observed.change_tmux_on_job_list.is_none());
                assert_eq!(observed.restart_acks, 0);
                assert_eq!(observed.restarts, 0);
                observed.changed_tmux_generation = None;
                observed.changed_birth = None;
                if matches!(drift, TmuxProofDrift::Socket) {
                    fs::rename(socket.with_extension("parked"), &socket).unwrap();
                }
            }
            machine
                .observations
                .lock()
                .unwrap()
                .change_catalog_on_job_list = Some(if vacant { 2 } else { 4 });
            let (issue, _) = installed.repair_owned(machine, scope).await.unwrap_err();
            assert_eq!(issue, ServiceIssue::RepairUnverified);
            assert_eq!(machine.bootstrap_entries(), before);
            assert_eq!(CatalogIdentity::read(&catalog).unwrap(), *identity);
            {
                let observed = machine.observations.lock().unwrap();
                assert!(observed.change_catalog_on_job_list.is_none());
                assert_eq!(observed.restart_acks, 0);
                assert_eq!(observed.restarts, 0);
            }
            remote_sessions_host::installed::set_catalog_meta_provision_fixture(
                &catalog,
                identity.provision,
            )
            .unwrap();
        }
        assert!(fixture.bridge.repair_agent().await.ready());
        assert_eq!(machine.bootstrap_entries().len(), before.len() + 1);
    }

    #[tokio::test]
    async fn w3_installed_agent_repair_revalidates_replacement_catalog() {
        // The second probe sees the first replacement readiness. The third
        // sees readiness again after Runtime and exact exit reconciliation.
        for (probe, expected) in [
            (2, "CatalogUnsafe"),
            (3, "Installed catalog contents changed after agent proof"),
        ] {
            // A failed readiness probe quarantines the agent's catalog lane.
            // Each drift must start with an independently healthy installation.
            let fixture = Fixture::new(false);
            let mut record = fixture.setup().await;
            let runtime = fixture.create_managed().await;
            record.complete = false;
            save_record(&fixture.scope, &record, true).unwrap();
            let machine = &fixture.machine;
            let catalog = fixture.scope.catalog();
            let identity = record.catalog.as_ref().unwrap();
            let bootstraps = machine.bootstrap_entries();
            let installed = fixture.bridge.installed.as_ref().unwrap();
            machine
                .observations
                .lock()
                .unwrap()
                .drift_after_catalog_probe =
                Some((probe, CatalogProbeDrift::Provision(catalog.clone())));
            let (issue, error) = installed
                .repair_owned(machine, &fixture.scope)
                .await
                .unwrap_err();
            assert_eq!(issue, ServiceIssue::RepairUnverified);
            assert_eq!(error.to_string(), expected);
            assert_eq!(read_record(&fixture.scope).unwrap().as_ref(), Some(&record));
            assert_eq!(CatalogIdentity::read(&catalog).unwrap(), *identity);
            let status = fixture.bridge.service_status().await;
            assert!(status.tmux_binary_ready && status.tmux_server_ready);
            assert!(!status.catalog_ready && !status.can_setup && !status.can_repair);
            assert_eq!(machine.process(runtime.pid).unwrap().birth, runtime.birth);
            assert_eq!(machine.bootstrap_entries(), bootstraps);
            let observed = machine.observations.lock().unwrap();
            assert!(observed.drift_after_catalog_probe.is_none());
            assert_eq!(observed.restarts, 1);
        }
    }

    #[tokio::test]
    async fn w3_installed_recheck_withholds_late_tmux_generation_and_definition_drift() {
        let fixture = Fixture::new(false);
        let record = fixture.setup().await;
        let before = fixture.machine.bootstrap_entries();
        let definition = fixture.scope.definition(TMUX);
        let installed = fixture.bridge.installed.as_ref().unwrap();

        fixture
            .machine
            .observations
            .lock()
            .unwrap()
            .change_tmux_on_job_list = Some((4, TmuxProofDrift::Generation));
        let status = fixture.bridge.service_status().await;
        assert!(status.agent_ready && status.catalog_ready && status.tmux_binary_ready);
        assert!(!status.tmux_server_ready && !status.ready() && !status.can_repair);
        {
            let mut observed = fixture.machine.observations.lock().unwrap();
            assert!(observed.change_tmux_on_job_list.is_none());
            observed.changed_tmux_generation = None;
        }
        for conflicting in [false, true] {
            fixture
                .machine
                .observations
                .lock()
                .unwrap()
                .drift_after_server_probe =
                Some((3, ServerProbeDrift::TmuxDefinition { conflicting }));
            let status = fixture.bridge.service_status().await;
            assert!(!status.tmux_server_ready && !status.ready() && !status.can_repair);
            assert_eq!(status.tmux_server_version.as_deref(), Some(TMUX_VERSION));
            assert_eq!(status.issue, Some(ServiceIssue::StateUnsafe));
            fs::rename(definition.with_extension("parked"), &definition).unwrap();
            assert!(fixture.bridge.service_status().await.ready());

            fixture
                .machine
                .observations
                .lock()
                .unwrap()
                .drift_after_server_probe =
                Some((3, ServerProbeDrift::TmuxDefinition { conflicting }));
            assert_eq!(
                installed
                    .repair_owned(&fixture.machine, &fixture.scope)
                    .await
                    .unwrap_err()
                    .0,
                ServiceIssue::RepairUnverified,
            );
            fs::rename(definition.with_extension("parked"), &definition).unwrap();
        }
        assert_eq!(fixture.machine.observations.lock().unwrap().restarts, 0);
        assert_eq!(fixture.machine.bootstrap_entries(), before);
        assert!(observe_unchanged(&fixture, &record).await.ready());
    }

    #[tokio::test]
    async fn w3_installed_agent_repair_reconciles_either_original_peer_after_replacement_probe() {
        for removed in [0, 1] {
            let fixture = Fixture::new(false);
            let record = fixture.setup().await;
            fixture.create_managed().await;
            fixture.create_managed().await;
            let live = fixture.live_runtimes().await.unwrap();
            assert_eq!(live.len(), 2);
            let target = &live[removed];
            let survivor = &live[1 - removed];
            let before = fixture.machine.bootstrap_entries();
            fixture
                .machine
                .observations
                .lock()
                .unwrap()
                .remove_pane_on_catalog_probe = Some((
                3,
                fixture.scope.run().join("tmux.sock"),
                format!("={}", tmux_name(target.session, target.runtime)),
            ));

            let installed = fixture.bridge.installed.as_ref().unwrap();
            let (issue, _) = installed
                .repair_owned(&fixture.machine, &fixture.scope)
                .await
                .unwrap_err();
            assert_eq!(issue, ServiceIssue::RepairUnverified);
            {
                let observed = fixture.machine.observations.lock().unwrap();
                assert!(observed.remove_pane_on_catalog_probe.is_none());
                assert_eq!(observed.restarts, 1);
            }
            assert_eq!(fixture.machine.bootstrap_entries(), before);
            assert_eq!(read_record(&fixture.scope).unwrap().as_ref(), Some(&record));
            assert_eq!(
                fixture.live_runtimes().await.unwrap().as_slice(),
                std::slice::from_ref(survivor)
            );
            Fixture::open(&fixture.bridge, survivor).await;
        }
    }

    #[tokio::test]
    async fn w3_installed_observer_upgrade_fences_registration_socket_at_open() {
        use super::super::{TerminalObserverOwner, TerminalObserverUpgrade, TerminalRestoration};

        let fixture = Fixture::new(false);
        let record = fixture.setup().await;
        let live = fixture.create_managed().await;
        let runtime_id = live.runtime.to_string();
        let observer = fixture.bridge.attach_observer(&runtime_id).await.unwrap();
        let registration = startup_socket(&fixture.scope.run(), record.intent.registration);
        let agent_pid = fixture
            .machine
            .observations
            .lock()
            .unwrap()
            .agent
            .unwrap()
            .pid;
        let upgrade = || TerminalObserverUpgrade {
            restoration: TerminalRestoration {
                previous: observer.status.terminal.clone(),
                agent_pid,
                session_id: live.session,
                operation_id: Some(live.operation),
            },
            owner: TerminalObserverOwner::Local,
        };
        let before = fixture
            .machine
            .observations
            .lock()
            .unwrap()
            .desktop_mutations;
        fixture
            .machine
            .observations
            .lock()
            .unwrap()
            .drift_after_server_probe = Some((
            5,
            ServerProbeDrift::RegistrationSocket(registration.clone()),
        ));
        let result = fixture
            .bridge
            .upgrade_observer(&runtime_id, upgrade())
            .await;
        assert!(result.err().unwrap().to_string().contains("registration"));
        assert_eq!(
            fixture
                .machine
                .observations
                .lock()
                .unwrap()
                .desktop_mutations,
            before
        );
        assert!(!registration.exists());
        assert_eq!(
            fixture
                .bridge
                .status(&observer.view_id.to_string())
                .await
                .unwrap()
                .terminal,
            observer.status.terminal
        );

        fs::rename(registration.with_extension("parked"), &registration).unwrap();
        let candidate = fixture
            .bridge
            .upgrade_observer(&runtime_id, upgrade())
            .await
            .unwrap();
        assert_ne!(candidate.view_id, observer.view_id);
        assert_eq!(
            fixture
                .machine
                .observations
                .lock()
                .unwrap()
                .desktop_mutations,
            before + 1
        );
    }

    #[tokio::test]
    async fn w3_installed_agent_repair() {
        assert_eq!(history_before(Uuid::nil()), None);
        assert_eq!(history_before(Uuid::from_u128(1)), None);
        assert_eq!(
            history_before(Uuid::from_u128(0x10)).as_deref(),
            Some("0000000000000000000000000000000f")
        );

        let fixture = Fixture::new(false);
        let record = fixture.setup().await;
        let scope = &fixture.scope;
        let machine = &fixture.machine;
        let intent = &record.intent;
        let bootstraps = machine.bootstrap_entries();
        let installed = fixture.bridge.installed.as_ref().unwrap();
        let original_agent = prove_agent(machine, scope, intent)
            .await
            .unwrap()
            .registration
            .identity;
        let catalog = scope.catalog();
        provision_fixture(&catalog.with_file_name("replacement-catalog")).unwrap();
        for (change, expected) in [
            (
                Some(ProbeServiceChange::TmuxGeneration),
                "Dedicated tmux generation changed",
            ),
            (
                Some(ProbeServiceChange::TmuxJob),
                "Dedicated tmux registration changed",
            ),
            (None, "Installed catalog identity changed"),
        ] {
            {
                let mut observed = machine.observations.lock().unwrap();
                observed.change_service_on_probe = change;
                if change.is_none() {
                    observed.replace_catalog_on_probe = Some(catalog.clone());
                }
            }
            let (issue, error) = installed.repair_owned(machine, scope).await.unwrap_err();
            assert_eq!(issue, ServiceIssue::RepairUnverified);
            assert_eq!(error.to_string(), expected);
            {
                let mut observed = machine.observations.lock().unwrap();
                assert_eq!(observed.restarts, 0);
                observed.changed_tmux_generation = None;
                observed.tmux_job_override = None;
            }
            if change.is_none() {
                fs::rename(&catalog, catalog.with_file_name("replacement-catalog")).unwrap();
                fs::rename(catalog.with_file_name("retained-catalog"), &catalog).unwrap();
            }
            assert_eq!(
                prove_agent(machine, scope, intent)
                    .await
                    .unwrap()
                    .registration
                    .identity,
                original_agent
            );
            assert_eq!(machine.bootstrap_entries(), bootstraps);
        }

        let absent = Fixture::new(false);
        let absent_record = absent.setup().await;
        vacate_agent(&absent, &absent_record).await;
        let absent_catalog = absent.scope.catalog();
        provision_fixture(&absent_catalog.with_file_name("replacement-catalog")).unwrap();
        let before = absent.machine.bootstrap_entries();
        absent
            .machine
            .observations
            .lock()
            .unwrap()
            .replace_catalog_on_job_list = Some(2);
        assert_eq!(
            absent.bridge.repair_agent().await.issue,
            Some(ServiceIssue::RepairUnverified)
        );
        assert_eq!(absent.machine.bootstrap_entries(), before);
        assert_eq!(read_record(&absent.scope).unwrap(), Some(absent_record));

        for _ in 0..3 {
            fixture.create_managed().await;
        }
        let live = fixture.live_runtimes().await.unwrap();
        let [earlier, peer, target] = live.as_slice() else {
            panic!("{live:?}");
        };
        let removed = StdCommand::new(&machine.actual_tmux)
            .args([
                OsStr::new("-N"),
                OsStr::new("-S"),
                scope.run().join("tmux.sock").as_os_str(),
            ])
            .args([
                "kill-session",
                "-t",
                &format!("={}", tmux_name(earlier.session, earlier.runtime)),
            ])
            .output()
            .unwrap();
        output_text(&removed).unwrap();
        assert_eq!(
            fixture.live_runtimes().await.unwrap().as_slice(),
            &live[1..]
        );
        let before_tmux = tmux_server(machine, scope, intent).await.unwrap();
        let before_catalog = CatalogIdentity::read(&scope.catalog()).unwrap();
        let (status, replacement, stopped) = fixture
            .stop_during_repair(intent, target, StopDuringRepair::Stopped)
            .await;
        assert!(status.ready(), "{status:?}");
        assert_eq!(
            fixture.live_runtimes().await.unwrap().as_slice(),
            std::slice::from_ref(peer)
        );
        Fixture::open(&fixture.bridge, peer).await;
        fixture
            .reject_writer_after_admission_change(peer, None, None)
            .await;
        fixture
            .reject_writer_after_admission_change(peer, Some(Uuid::new_v4()), None)
            .await;
        for probe in [2, 3, 4] {
            fixture
                .reject_writer_after_admission_change(peer, None, Some(probe))
                .await;
        }
        assert_eq!(
            tmux_server(machine, scope, intent).await.unwrap(),
            before_tmux
        );
        assert_eq!(
            CatalogIdentity::read(&scope.catalog()).unwrap(),
            before_catalog
        );
        assert_eq!(read_record(scope).unwrap().as_ref(), Some(&record));
        let all_history = fixture.history(replacement, None).await;
        assert_eq!(
            all_history
                .iter()
                .map(|row| row.session_id)
                .collect::<Vec<_>>(),
            [earlier.session, peer.session, target.session]
        );
        let exact_history = fixture
            .history(replacement, history_before(target.session))
            .await;
        let [row] = exact_history.as_slice() else {
            panic!("{exact_history:?}");
        };
        assert_eq!(row, &all_history[2]);
        assert_eq!(row.origin, HistoryOrigin::Managed);
        assert_eq!(row.session_id, target.session);
        assert_eq!(row.runtime_id, Some(target.runtime));
        assert_eq!(row.workspace_id, Some(target.workspace));
        assert_eq!(row.operation_id, Some(target.operation));
        assert_eq!(row.observation, HistoryObservation::ConfirmedExited);
        assert_eq!(
            row.stop_operation,
            Some(HistoryStop {
                operation: stopped,
                status: HistoryStopStatus::Stopped,
            })
        );

        let natural = fixture.create_managed().await;
        machine.observations.lock().unwrap().exit_on_restart =
            Some((natural.pane.clone(), natural.pid));
        let status = fixture.bridge.repair_agent().await;
        assert!(status.ready(), "{status:?}");
        let replacement = prove_agent(machine, scope, intent)
            .await
            .unwrap()
            .registration
            .identity;
        let history = fixture
            .history(replacement, history_before(natural.session))
            .await;
        assert_eq!(history[0].session_id, natural.session);
        assert_eq!(history[0].runtime_id, Some(natural.runtime));
        assert_eq!(history[0].observation, HistoryObservation::ConfirmedExited);
        assert_eq!(history[0].stop_operation, None);
        assert_eq!(
            fixture.live_runtimes().await.unwrap().as_slice(),
            std::slice::from_ref(peer)
        );
        Fixture::open(&fixture.bridge, peer).await;

        let independent = fixture.create_managed().await;
        let (status, replacement, operation) = fixture
            .stop_during_repair(intent, &independent, StopDuringRepair::IndependentExit)
            .await;
        assert!(status.ready(), "{status:?}");
        let history = fixture
            .history(replacement, history_before(independent.session))
            .await;
        assert_eq!(history[0].session_id, independent.session);
        assert_eq!(history[0].runtime_id, Some(independent.runtime));
        assert_eq!(history[0].observation, HistoryObservation::ConfirmedExited);
        assert_eq!(
            history[0].stop_operation,
            Some(HistoryStop {
                operation,
                status: HistoryStopStatus::Unconfirmed,
            })
        );
        assert_eq!(
            fixture.live_runtimes().await.unwrap().as_slice(),
            std::slice::from_ref(peer)
        );
        Fixture::open(&fixture.bridge, peer).await;

        let uncertain = fixture.create_managed().await;
        let (status, replacement, operation) = fixture
            .stop_during_repair(intent, &uncertain, StopDuringRepair::LostReply)
            .await;
        assert_eq!(status.issue, Some(ServiceIssue::RepairUnverified));
        assert!(!status.can_repair && !status.can_setup);
        assert_eq!(
            fixture.live_runtimes().await.unwrap().as_slice(),
            std::slice::from_ref(peer)
        );
        let history = fixture
            .history(replacement, history_before(uncertain.session))
            .await;
        assert_eq!(history[0].session_id, uncertain.session);
        assert_eq!(history[0].observation, HistoryObservation::Unavailable);
        assert_eq!(
            history[0].stop_operation,
            Some(HistoryStop {
                operation,
                status: HistoryStopStatus::Unconfirmed,
            })
        );

        Fixture::open(&fixture.bridge, peer).await;

        for (disposition, observation) in [
            (
                StopDuringRepair::ExitAfterList,
                HistoryObservation::ConfirmedExited,
            ),
            (
                StopDuringRepair::RemovePaneAfterList,
                HistoryObservation::Unavailable,
            ),
        ] {
            let target = fixture.create_managed().await;
            let (status, replacement, operation) = fixture
                .stop_during_repair(intent, &target, disposition)
                .await;
            if observation == HistoryObservation::ConfirmedExited {
                assert!(status.ready(), "{status:?}");
            } else {
                assert_eq!(status.issue, Some(ServiceIssue::RepairUnverified));
                assert!(!status.can_repair && !status.can_setup);
            }
            let history = fixture
                .history(replacement, history_before(target.session))
                .await;
            let row = &history[0];
            assert_eq!(row.origin, HistoryOrigin::Managed);
            assert_eq!(row.session_id, target.session);
            assert_eq!(row.runtime_id, Some(target.runtime));
            assert_eq!(row.workspace_id, Some(target.workspace));
            assert_eq!(row.operation_id, Some(target.operation));
            assert_eq!(row.observation, observation);
            assert_eq!(
                row.stop_operation,
                Some(HistoryStop {
                    operation,
                    status: HistoryStopStatus::Unconfirmed,
                })
            );
            assert_eq!(
                fixture.live_runtimes().await.unwrap().as_slice(),
                std::slice::from_ref(peer)
            );
            Fixture::open(&fixture.bridge, peer).await;
        }

        let restarts = machine.observations.lock().unwrap().restarts;
        machine.observations.lock().unwrap().repair_process_gap =
            Some((restarts + 1, peer.pid, RepairProcessGap::ChangedBirth));
        let status = fixture.bridge.repair_agent().await;
        assert_eq!(status.issue, Some(ServiceIssue::RepairUnverified));
        assert!(!status.can_repair && !status.can_setup);
        {
            let mut observed = machine.observations.lock().unwrap();
            assert_eq!(observed.restarts, restarts + 1);
            assert!(observed.repair_process_gap.is_none());
            assert_eq!(observed.changed_birth, Some((restarts + 1, peer.pid)));
            observed.changed_birth = None;
        }
        assert_eq!(
            fixture.live_runtimes().await.unwrap().as_slice(),
            std::slice::from_ref(peer)
        );
        assert_eq!(read_record(scope).unwrap().as_ref(), Some(&record));
        assert_eq!(machine.bootstrap_entries(), bootstraps);
        assert_eq!(
            tmux_server(machine, scope, intent).await.unwrap(),
            before_tmux
        );
        assert_eq!(
            CatalogIdentity::read(&scope.catalog()).unwrap(),
            before_catalog
        );

        unchanged_runtime_repair_with_lost_ack().await;
    }

    async fn unchanged_runtime_repair_with_lost_ack() {
        let fixture = Fixture::new(true);
        let mut record = fixture.setup().await;
        let bootstraps = fixture.machine.bootstrap_entries();
        assert_eq!(bootstraps.len(), 2);
        record.complete = false;
        save_record(&fixture.scope, &record, true).unwrap();
        let record = fixture.setup().await;
        assert_eq!(fixture.machine.bootstrap_entries(), bootstraps);
        let runtime = fixture.create_managed().await;
        Fixture::open(&fixture.bridge, &runtime).await;
        let scope = &fixture.scope;
        let machine = &fixture.machine;
        let intent = &record.intent;
        let independent_socket = scope.home.join("independent.sock");
        let independent = machine
            .start_tmux(
                scope,
                &independent_socket,
                &config_path(scope, &intent.config.digest),
            )
            .unwrap();
        let probe_independent = || async {
            let output = StdCommand::new(&machine.actual_tmux)
                .args([
                    OsStr::new("-N"),
                    OsStr::new("-S"),
                    independent_socket.as_os_str(),
                    OsStr::new("display-message"),
                    OsStr::new("-p"),
                    OsStr::new("#{pid}|#{version}"),
                ])
                .output()?;
            Ok(output_text(&output)?.trim_end().to_owned())
        };
        let independent_before = wait_for(probe_independent).await.unwrap();
        assert_eq!(independent_before, format!("{}|3.8", independent.0.id()));
        let independent_identity = file_identity(&fs::metadata(&independent_socket).unwrap());
        let before_catalog = fs::read(scope.catalog().join("catalog.sqlite3")).unwrap();
        let before_tmux = tmux_server(machine, scope, intent).await.unwrap();
        let before = prove_agent(machine, scope, intent)
            .await
            .unwrap()
            .registration
            .identity;
        let status = fixture.bridge.repair_agent().await;
        assert!(status.ready(), "{status:?}");
        let after = prove_agent(machine, scope, intent)
            .await
            .unwrap()
            .registration
            .identity;
        assert_eq!(after.registration, before.registration);
        assert_ne!(after.instance, before.instance);
        assert_ne!(after.birth, before.birth);
        assert_eq!(machine.observations.lock().unwrap().restarts, 1);
        assert_eq!(machine.bootstrap_entries(), bootstraps);
        assert_eq!(
            tmux_server(machine, scope, intent).await.unwrap(),
            before_tmux
        );
        assert_eq!(
            fs::read(scope.catalog().join("catalog.sqlite3")).unwrap(),
            before_catalog
        );
        fixture.bridge.detach_all();
        Fixture::open(&fixture.bridge, &runtime).await;
        assert_eq!(
            file_identity(&fs::metadata(&independent_socket).unwrap()),
            independent_identity
        );
        assert_eq!(probe_independent().await.unwrap(), independent_before);

        let address = startup_socket(&scope.run(), intent.registration);
        fs::rename(&address, scope.run().join("retained-proof")).unwrap();
        let listener = UnixListener::bind(&address).unwrap();
        fs::set_permissions(&address, fs::Permissions::from_mode(0o600)).unwrap();
        let commands_before_refusal = machine.entries().len();
        let impostor = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut line = String::new();
            BufReader::new(&mut stream)
                .read_line(&mut line)
                .await
                .unwrap();
            let response = InstalledAgentMessage {
                installed: InstalledAgentReply::Identity {
                    identity: InstalledAgentIdentity {
                        instance: Uuid::new_v4(),
                        ..after
                    },
                },
            };
            stream
                .write_all(format!("{}\n", encode(&response).unwrap()).as_bytes())
                .await
                .unwrap();
        });
        let status = fixture.bridge.repair_agent().await;
        assert_eq!(status.issue, Some(ServiceIssue::RepairUnverified));
        assert!(!status.can_repair && !status.can_setup);
        timeout(PROBE_TIMEOUT, impostor).await.unwrap().unwrap();
        assert_eq!(machine.observations.lock().unwrap().restarts, 1);
        assert!(
            machine.entries()[commands_before_refusal..]
                .iter()
                .filter(|argv| argv[0] == LAUNCHCTL)
                .all(|argv| matches!(
                    argv[1].to_str(),
                    Some("managername" | "manageruid" | "list" | "print")
                ))
        );
        assert_eq!(
            tmux_server(machine, scope, intent).await.unwrap(),
            before_tmux
        );
        assert_eq!(
            fs::read(scope.catalog().join("catalog.sqlite3")).unwrap(),
            before_catalog
        );
    }
}
