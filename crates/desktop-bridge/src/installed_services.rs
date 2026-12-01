use anyhow::{Context, Result, bail, ensure};
use remote_sessions_host::{
    decode_local_fixture as decode, encode_local_observation as encode,
    installed::{
        BUNDLE_ID, ProcessIdentity, REGISTRATION_ENV, account, agent_connection,
        catalog_readiness_on, digest, exchange_on_connection, file_identity,
        installed_catalog_identity, nofollow_options, process_identity, process_working_directory,
        publish_new_file, startup_socket, startup_socket_name,
    },
    model::{
        InstalledAgentIdentity, InstalledAgentMessage, InstalledAgentReply, InstalledAgentRequest,
        LocalFileIdentity, ProductIssue, ProductResponse, Request, Response, RuntimeOrigin,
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
    pub tmux_server_version: Option<&'static str>,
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
            tmux_server_version: None,
            catalog_ready: false,
            catalog_issue: None,
            can_setup: false,
            can_repair: false,
            issue,
        }
    }

    pub(crate) fn ready(&self) -> bool {
        self.setup == SetupState::Complete
            && self.agent_ready
            && self.tmux_binary_ready
            && self.tmux_server_version.is_some()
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
    fn definitions(&self, scope: &Scope) -> Result<(String, String)> {
        let run = scope.run();
        let catalog = scope.catalog();
        let helper = helper_path(scope, &self.helper.digest);
        let config = config_path(scope, &self.config.digest);
        let socket = run.join("tmux.sock");
        let agent = plist(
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
        )?;
        let tmux = plist(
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
        )?;
        Ok((agent, tmux))
    }

    fn validate(&self, scope: &Scope) -> Result<()> {
        ensure!(
            scope.identities()? == (self.support, self.run)
                && !self.registration.is_nil()
                && self.socket_entry == startup_socket_name(self.registration)
                && startup_socket(&scope.run(), self.registration).file_name()
                    == Some(self.socket_basename.as_os_str())
                && valid_digest(&self.helper.digest)
                && valid_digest(&self.config.digest)
                && self.tmux.is_absolute(),
            "Stored service identity changed"
        );
        directory(&scope.root().join("helpers"), scope.uid, true)?;
        check_staged(
            scope,
            &helper_path(scope, &self.helper.digest),
            &self.helper,
            0o500,
        )?;
        check_staged(
            scope,
            &config_path(scope, &self.config.digest),
            &self.config,
            0o400,
        )?;
        let (agent, tmux) = self.definitions(scope)?;
        ensure!(
            self.agent_definition == agent && self.tmux_definition == tmux,
            "Stored service definition changed"
        );
        Ok(())
    }
}

fn read_record(scope: &Scope) -> Result<Option<Record>> {
    scope.parents(false)?;
    if !exists(&scope.record())? {
        return Ok(None);
    }
    scope.identities()?;
    let (bytes, _) = read_file(&scope.record(), RECORD_LIMIT, |meta| {
        private_file(meta, scope.uid, 0o600)
    })?;
    let record: Record = decode(&bytes)?;
    record.intent.validate(scope)?;
    ensure!(
        !record.complete || record.catalog.is_some(),
        "Incomplete owned service record"
    );
    Ok(Some(record))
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

    fn launchd_listener(&self, stream: &UnixStream) -> Result<()> {
        ensure!(
            stream.peer_cred()?.uid() == 0,
            "Registration listener was not opened by launchd"
        );
        Ok(())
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

async fn check_tmux_binary(machine: &impl Machine, scope: &Scope, path: &Path) -> Result<()> {
    executable_identity(path, scope.uid)?;
    let output = machine.run(path, &[OsStr::new("-V")], scope).await?;
    ensure!(
        output_text(&output)?.trim() == "tmux 3.8",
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

async fn find_tmux(machine: &impl Machine, scope: &Scope) -> Result<PathBuf> {
    timeout(COMMAND_TIMEOUT + PROBE_TIMEOUT, async {
        for dir in std::env::split_paths(&scope.path()) {
            if let Ok(path) = dir.join("tmux").canonicalize()
                && check_tmux_binary(machine, scope, &path).await.is_ok()
            {
                return Ok(path);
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

async fn tmux_server(machine: &impl Machine, scope: &Scope, intent: &Intent) -> Result<TmuxServer> {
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
                OsStr::new("#{version}|#{pid}|#{start_time}|#{@rs_create_generation}"),
            ],
            scope,
        )
        .await?;
    let fields: Vec<_> = output_text(&output)?.trim_end().split('|').collect();
    let [version, process, start, generation] = fields.as_slice() else {
        bail!("Unrecognized dedicated tmux observation");
    };
    ensure!(
        *version == TMUX_VERSION
            && process.parse::<u32>()? == pid
            && file_identity(&fs::symlink_metadata(&socket)?) == identity
            && machine.process(pid)? == observed,
        "Dedicated tmux instance changed"
    );
    let start = start.parse::<u64>()?;
    ensure!(start > 0, "Missing dedicated tmux start time");
    let generation = if generation.is_empty() {
        None
    } else {
        Some(Uuid::parse_str(generation)?)
    };
    Ok(TmuxServer {
        pid,
        start,
        generation,
        birth: observed.birth,
        socket: identity,
    })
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

struct AgentConnection {
    identity: InstalledAgentIdentity,
    stream: UnixStream,
}

impl AgentConnection {
    async fn restart(&mut self) -> Result<InstalledAgentReply> {
        let message = InstalledAgentMessage {
            installed: InstalledAgentRequest::Restart {
                identity: self.identity,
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
) -> Result<AgentConnection> {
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
    Ok(AgentConnection { identity, stream })
}

async fn prove_agent(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
) -> Result<AgentConnection> {
    let address = startup_socket(&scope.run(), intent.registration);
    private_socket(&address, scope.uid, &[0o600])?;
    let mut proof = timeout(PROBE_TIMEOUT, UnixStream::connect(address)).await??;
    machine.launchd_listener(&proof)?;
    let registration = identify(&mut proof).await?;
    ensure!(
        jobs(machine, scope).await?.agent == Job::Loaded(Some(registration.pid)),
        "Registration is outside the fixed agent job"
    );
    observe_agent(machine, scope, intent, Some(registration)).await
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
        catalog_readiness_on(&mut stream).await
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

async fn managed_runtimes(
    machine: &impl Machine,
    scope: &Scope,
    agent: InstalledAgentIdentity,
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
    for runtime in runtimes {
        if runtime.origin != RuntimeOrigin::Managed || runtime.exited {
            continue;
        }
        let pid = runtime
            .pane_pid
            .context("Managed runtime PID unavailable")?;
        live.push(LiveRuntime {
            session: runtime.session_id,
            runtime: runtime.runtime_id,
            operation: runtime
                .operation_id
                .context("Managed operation unavailable")?,
            workspace: runtime
                .workspace_id
                .context("Managed workspace unavailable")?,
            pane: runtime.pane_id,
            pid,
            birth: machine.process(pid)?.birth,
        });
    }
    live.sort_unstable();
    Ok(live)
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
        match read_record(scope) {
            Ok(Some(record)) => self
                .observe_owned(machine, scope, &record)
                .await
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
                status.tmux_binary_ready = find_tmux(machine, scope).await.is_ok();
                status.can_setup = status.tmux_binary_ready;
                if !status.can_setup {
                    status.issue = Some(ServiceIssue::TmuxRequired);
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
    ) -> Result<ServiceStatus> {
        let intent = &record.intent;
        let agent_definition = definition_exists(scope, AGENT, &intent.agent_definition)?;
        let tmux_definition = definition_exists(scope, TMUX, &intent.tmux_definition)?;
        if record.complete {
            ensure!(
                agent_definition && tmux_definition,
                "Owned service definition missing"
            );
        }
        self.bind(scope, intent)?;
        let mut status = ServiceStatus::empty(
            if record.complete {
                SetupState::Complete
            } else {
                SetupState::Incomplete
            },
            None,
        );
        let (binary, server, agent) = tokio::join!(
            check_owned_tmux_binary(machine, scope, intent),
            tmux_server(machine, scope, intent),
            observe_agent(machine, scope, intent, None),
        );
        status.tmux_binary_ready = binary.is_ok();
        status.tmux_server_version = server.is_ok().then_some(TMUX_VERSION);
        status.agent_ready = agent.is_ok();
        let catalog_response = if let Ok(agent) = agent {
            let identity = agent.identity;
            drop(agent);
            Some(catalog_ready(machine, scope, identity).await)
        } else {
            None
        };
        let catalog = CatalogIdentity::read(&scope.catalog()).ok();
        let catalog_intact = catalog.is_some() && record.catalog == catalog;
        if let Some(response) = catalog_response {
            match response {
                Ok(()) if catalog_intact => status.catalog_ready = true,
                Ok(()) => status.catalog_issue = Some(ProductIssue::CatalogUnsafe),
                Err(issue) => status.catalog_issue = Some(issue),
            }
        }
        status.can_setup = !record.complete && status.tmux_binary_ready;
        status.can_repair = catalog_intact
            && agent_definition
            && tmux_definition
            && status.tmux_binary_ready
            && status.tmux_server_version.is_some()
            && (status.agent_ready || health_vacant(scope).await.is_ok());
        status.issue = if !record.complete {
            Some(ServiceIssue::SetupIncomplete)
        } else if !status.tmux_binary_ready {
            Some(ServiceIssue::TmuxRequired)
        } else if status.tmux_server_version.is_none() {
            Some(ServiceIssue::TmuxUnavailable)
        } else if !status.agent_ready {
            Some(ServiceIssue::AgentUnavailable)
        } else if !status.catalog_ready {
            Some(ServiceIssue::CatalogBlocked)
        } else {
            None
        };
        Ok(status)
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

    fn prepare(&self, scope: &Scope, tmux: PathBuf) -> Result<Record> {
        let sources = self.resources()?;
        let asset = |name: &str, limit, is_executable: bool| -> Result<Vec<u8>> {
            let (bytes, _) = read_file(&sources.join(name), limit, |meta| {
                meta.mode() & 0o022 == 0 && (!is_executable || meta.mode() & 0o111 != 0)
            })?;
            ensure!(!bytes.is_empty(), "Empty bundle resource");
            Ok(bytes)
        };
        let helper = asset("host-agent", HELPER_LIMIT, true)?;
        let config = asset("tmux.conf", RECORD_LIMIT, false)?;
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
        (intent.agent_definition, intent.tmux_definition) = intent.definitions(scope)?;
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
                find_tmux(machine, scope)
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
        if state.agent != Job::Absent {
            require(
                has_agent && record.catalog.is_some(),
                "No installed agent definition",
            )
            .map_err(fault(ServiceIssue::LabelOccupied))?;
            prove_agent(machine, scope, &record.intent)
                .await
                .map_err(fault(ServiceIssue::LabelOccupied))?;
        } else {
            require_agent_vacant(machine, scope, &record.intent)
                .await
                .map_err(fault(ServiceIssue::LabelOccupied))?;
        }
        if state.tmux != Job::Absent {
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
        } else {
            require(
                !exists(&scope.run().join("tmux.sock"))
                    .map_err(fault(ServiceIssue::StateUnsafe))?,
                "Unexpected dedicated tmux socket",
            )
            .map_err(fault(ServiceIssue::LabelOccupied))?;
        }

        self.prepare_catalog(machine, scope, &mut record)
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

        if state.tmux == Job::Absent {
            let _attempt = bootstrap(machine, scope, TMUX).await;
            let ready = wait_for(|| async {
                let server = tmux_server(machine, scope, &record.intent).await?;
                ensure!(
                    jobs(machine, scope).await?.tmux == Job::Loaded(Some(server.pid)),
                    "Dedicated tmux registration unavailable"
                );
                Ok(())
            })
            .await;
            if ready.is_err() {
                diagnose(machine, scope, TMUX).await;
            }
            ready.map_err(fault(ServiceIssue::TmuxUnavailable))?;
        }

        if state.agent == Job::Absent {
            require_agent_vacant(machine, scope, &record.intent)
                .await
                .map_err(fault(ServiceIssue::LabelOccupied))?;
            let _attempt = bootstrap(machine, scope, AGENT).await;
        }
        let ready = wait_for(|| prove_agent(machine, scope, &record.intent)).await;
        if ready.is_err() {
            diagnose(machine, scope, AGENT).await;
        }
        let agent = ready.map_err(fault(ServiceIssue::AgentUnavailable))?;
        let identity = agent.identity;
        drop(agent);
        catalog_ready(machine, scope, identity)
            .await
            .map_err(|issue| (ServiceIssue::CatalogBlocked, anyhow::anyhow!("{issue:?}")))?;
        let server = tmux_server(machine, scope, &record.intent)
            .await
            .map_err(fault(ServiceIssue::TmuxUnavailable))?;
        require(
            jobs(machine, scope)
                .await
                .map_err(fault(ServiceIssue::LabelOccupied))?
                .tmux
                == Job::Loaded(Some(server.pid)),
            "Dedicated tmux registration changed",
        )
        .map_err(fault(ServiceIssue::LabelOccupied))?;
        if !record.complete {
            record.complete = true;
            save_record(scope, &record, true).map_err(fault(ServiceIssue::StateUnsafe))?;
        }
        Ok(())
    }

    async fn prepare_catalog(
        &self,
        machine: &impl Machine,
        scope: &Scope,
        record: &mut Record,
    ) -> Result<()> {
        let path = machine.catalog_path(scope)?;
        if let Some(expected) = &record.catalog {
            ensure!(
                &CatalogIdentity::read(&path)? == expected,
                "Owned catalog changed"
            );
            return Ok(());
        }
        if !exists(&path)? {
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
        }
        record.catalog = Some(CatalogIdentity::read(&path)?);
        save_record(scope, record, true)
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
        let catalog =
            CatalogIdentity::read(&scope.catalog()).map_err(fault(ServiceIssue::CatalogBlocked))?;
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

        let (previous, live) = if state.agent != Job::Absent {
            let observation = observe_agent(machine, scope, intent, None)
                .await
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            let previous = observation.identity;
            drop(observation);
            let (catalog_result, runtimes) = tokio::join!(
                catalog_ready(machine, scope, previous),
                managed_runtimes(machine, scope, previous),
            );
            catalog_result
                .map_err(|issue| (ServiceIssue::CatalogBlocked, anyhow::anyhow!("{issue:?}")))?;
            let live = runtimes.map_err(fault(ServiceIssue::RepairUnverified))?;
            let mut agent = prove_agent(machine, scope, intent)
                .await
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            require(
                agent.identity == previous,
                "Installed agent changed before restart",
            )
            .map_err(fault(ServiceIssue::RepairUnverified))?;
            match agent.restart().await {
                Ok(InstalledAgentReply::Restarting { identity }) if identity == previous => {}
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
            require_agent_vacant(machine, scope, intent)
                .await
                .map_err(fault(ServiceIssue::RepairUnverified))?;
            let _attempt = bootstrap(machine, scope, AGENT).await;
            (None, Vec::new())
        };

        let verified = wait_for(|| async {
            let replacement = prove_agent(machine, scope, intent).await?.identity;
            ensure!(
                previous
                    .is_none_or(|old| old.instance != replacement.instance
                        && old.birth != replacement.birth),
                "Verified replacement agent has not appeared"
            );
            catalog_ready(machine, scope, replacement)
                .await
                .map_err(|issue| anyhow::anyhow!("{issue:?}"))?;
            Ok(replacement)
        })
        .await;
        if verified.is_err() {
            diagnose(machine, scope, AGENT).await;
        }
        let replacement = verified.map_err(fault(ServiceIssue::RepairUnverified))?;
        let unchanged = async {
            ensure!(
                tmux_server(machine, scope, intent).await? == server,
                "Dedicated tmux generation changed"
            );
            ensure!(
                CatalogIdentity::read(&scope.catalog())? == catalog,
                "Installed catalog identity changed"
            );
            let observed = managed_runtimes(machine, scope, replacement).await?;
            ensure!(
                live.iter().all(|runtime| observed.contains(runtime)),
                "A managed runtime changed during agent repair"
            );
            Ok(())
        };
        unchanged
            .await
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

async fn require_agent_vacant(
    machine: &impl Machine,
    scope: &Scope,
    intent: &Intent,
) -> Result<()> {
    ensure!(
        jobs(machine, scope).await?.agent == Job::Absent
            && !exists(&startup_socket(&scope.run(), intent.registration))?,
        "Agent registration absence is ambiguous"
    );
    health_vacant(scope).await
}

async fn health_vacant(scope: &Scope) -> Result<()> {
    let socket = scope.run().join("agent.sock");
    if exists(&socket)? {
        private_socket(&socket, scope.uid, &[0o600])?;
        match timeout(PROBE_TIMEOUT, UnixStream::connect(socket)).await? {
            Err(error) if error.kind() == io::ErrorKind::ConnectionRefused => {}
            _ => bail!("The owned health address may still be in use"),
        }
    }
    Ok(())
}

fn fresh_paths(scope: &Scope) -> Result<()> {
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
    use crate::{CreateDisposition, CreateSubmission, DesktopBridge, WorkspaceSelection};
    use remote_sessions_host::{
        installed::{provision_fixture, serve_fixture},
        model::{PaneLiveness, ProviderProfile},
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

    #[derive(Default)]
    struct Recorded {
        commands: Vec<Vec<OsString>>,
        withhold_tmux: bool,
        tmux: Option<Tmux>,
        agent_task: Option<JoinHandle<()>>,
        agent: Option<InstalledAgentIdentity>,
        helper: Option<PathBuf>,
        restarts: usize,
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
                        let state = self.observations.lock().unwrap();
                        let mut list = "PID\tStatus\tLabel\n".to_owned();
                        if let Some(tmux) = &state.tmux {
                            list.push_str(&format!("{}\t0\t{TMUX}\n", tmux.0.id()));
                        }
                        if let Some(agent) = state.agent {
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
                let ready = !self.observations.lock().unwrap().withhold_tmux;
                ensure!(
                    program == self.tmux_wrapper && ready,
                    "Fixture tmux unavailable"
                );
            }
            System.run(program, argv, scope).await
        }

        fn process(&self, pid: u32) -> Result<ProcessIdentity> {
            let observed = self.observations.lock().unwrap();
            if let Some(agent) = observed.agent
                && agent.pid == pid
            {
                return Ok(ProcessIdentity {
                    birth: agent.birth,
                    executable: observed.helper.clone().unwrap(),
                });
            }
            let mut process = process_identity(pid)?;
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

        fn launchd_listener(&self, stream: &UnixStream) -> Result<()> {
            assert_eq!(stream.peer_cred()?.uid(), account()?.0);
            Ok(())
        }
    }

    impl RecordedMachine {
        fn start_tmux(&self, socket: &Path, config: &Path) -> Result<Tmux> {
            let child = StdCommand::new(&self.actual_tmux)
                .args([
                    OsStr::new("-D"),
                    OsStr::new("-S"),
                    socket.as_os_str(),
                    OsStr::new("-f"),
                    config.as_os_str(),
                ])
                .env_remove("TMUX")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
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
args=()
for arg; do
  case "$arg" in
    'new-session -d -E '*)
      arg=$(printf '%s' "$arg" | /usr/bin/sed -E 's@"[^"]+" __managed-launch @"{}" @')
      ;;
  esac
  args+=("$arg")
done
exec {} "${{args[@]}}"
"#,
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
            bridge.installed.as_mut().unwrap().fixture = Some(FixtureContext {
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
            let WorkspaceSelection::Selected { workspace } = self
                .bridge
                .pick_workspace(Some(self.scope.home.clone()))
                .await
                .unwrap()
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
            let live = wait_for(|| self.live_runtimes()).await.unwrap();
            assert_eq!(live.len(), 1);
            assert_eq!(
                (live[0].session, live[0].runtime),
                (runtime.session_id, runtime.runtime_id)
            );
            live.into_iter().next().unwrap()
        }

        async fn live_runtimes(&self) -> Result<Vec<LiveRuntime>> {
            let agent = self.machine.observations.lock().unwrap().agent.unwrap();
            managed_runtimes(&self.machine, &self.scope, agent).await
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
    async fn w3_installed_setup_tracer() {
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
        assert!(
            fixture.machine.entries()[commands..]
                .iter()
                .all(|argv| argv[0] == record.intent.tmux.as_os_str()
                    && (argv[1] == "-V" || argv[4] == "display-message"))
        );
        assert_eq!(fs::read(fixture.scope.record()).unwrap(), before);
        Fixture::open(&relaunched, &runtime).await;

        let database = fixture.scope.catalog().join("catalog.sqlite3");
        let retained = database.with_file_name("retained.sqlite3");
        fs::rename(&database, &retained).unwrap();
        let retained_time = fs::metadata(&retained).unwrap().modified().unwrap();
        let blocked = relaunched.service_status().await;
        assert!(blocked.agent_ready && blocked.tmux_binary_ready);
        assert_eq!(blocked.tmux_server_version, Some(TMUX_VERSION));
        assert!(!blocked.catalog_ready && !blocked.ready());
        assert_eq!(blocked.issue, Some(ServiceIssue::CatalogBlocked));
        assert!(!database.exists());
        assert_eq!(
            fs::metadata(retained).unwrap().modified().unwrap(),
            retained_time
        );
    }

    #[tokio::test]
    async fn w3_installed_agent_repair() {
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
        let before = prove_agent(machine, scope, intent).await.unwrap().identity;
        let status = fixture.bridge.repair_agent().await;
        assert!(status.ready(), "{status:?}");
        let after = prove_agent(machine, scope, intent).await.unwrap().identity;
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
