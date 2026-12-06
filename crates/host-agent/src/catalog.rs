use crate::{
    StopGuard,
    model::{
        DesktopSessionResponse, HISTORY_PAGE_LIMIT, HistoryObservation, HistoryOrigin, HistoryStop,
        HistoryStopStatus, LaunchOutcome, ProductIssue, ProductRequest, ProductResponse,
        ProviderProfile, RenameRejection, SessionHistoryRow, StopIdentity, StopStatus,
        TerminalTarget, WorkspaceDisplay, tmux_name,
    },
    product_launch::{PreparedLaunch, ServiceProfiles, WorkspaceIdentity, resolve_workspace},
};
use anyhow::{Context, Result as AnyResult, ensure};
use nix::{libc, unistd::geteuid};
use rusqlite::{
    Connection, OpenFlags, OptionalExtension, Transaction, TransactionBehavior, ffi, params,
};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    sync::{mpsc, oneshot},
    time::{Instant as AsyncInstant, timeout_at},
};
use uuid::Uuid;

#[cfg(any(test, debug_assertions))]
use std::time::Instant;
#[cfg(test)]
use std::{
    cell::RefCell,
    sync::atomic::{AtomicUsize, Ordering},
};

const APPLICATION_ID: i32 = 0x5253_4341;
const SCHEMA_VERSION: i32 = 6;
const BUSY_TIMEOUT_MS: u32 = 100;
const PRODUCT_TIMEOUT: Duration = Duration::from_secs(2);
const DB: &str = "catalog.sqlite3";
const RECORD: &str = "catalog.provision";
const LOCK: &str = "catalog.lock";
const SIDECARS: [&str; 3] = [
    "catalog.sqlite3-journal",
    "catalog.sqlite3-wal",
    "catalog.sqlite3-shm",
];

const META_SCHEMA: &str = "CREATE TABLE catalog_meta (singleton INTEGER PRIMARY KEY CHECK (singleton = 1), provision TEXT NOT NULL) STRICT";
const WORKSPACE_SCHEMA: &str = "CREATE TABLE workspaces (
    id TEXT PRIMARY KEY NOT NULL,
    locator TEXT NOT NULL,
    canonical TEXT NOT NULL,
    device BLOB NOT NULL CHECK (length(device) = 8),
    inode BLOB NOT NULL CHECK (length(inode) = 8),
    UNIQUE (locator, canonical, device, inode)
) STRICT";
const SESSION_SCHEMA: &str = "CREATE TABLE sessions (
    id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id)
) STRICT";
const ATTEMPT_SCHEMA: &str = "CREATE TABLE runtime_attempts (
    id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL UNIQUE REFERENCES sessions(id),
    target TEXT NOT NULL UNIQUE,
    nonce TEXT NOT NULL UNIQUE,
    generation TEXT NOT NULL,
    policy TEXT NOT NULL
) STRICT";
const OPERATION_SCHEMA: &str = "CREATE TABLE create_operations (
    key TEXT PRIMARY KEY NOT NULL,
    id TEXT NOT NULL UNIQUE,
    runtime_id TEXT NOT NULL UNIQUE REFERENCES runtime_attempts(id),
    profile TEXT NOT NULL,
    stage TEXT NOT NULL CHECK (stage IN ('reserved', 'marked', 'finished')),
    outcome TEXT,
    CHECK ((stage = 'finished') = (outcome IS NOT NULL))
) STRICT";

const DIAGNOSTIC_SCHEMA: &str = "CREATE TABLE diagnostic_creates (
    runtime_id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL UNIQUE,
    target TEXT NOT NULL UNIQUE,
    nonce TEXT NOT NULL UNIQUE,
    generation TEXT NOT NULL,
    pane TEXT
) STRICT";

const SESSION_V4_SCHEMA: &str = "CREATE TABLE sessions (
    id TEXT PRIMARY KEY NOT NULL,
    workspace_id TEXT NOT NULL REFERENCES workspaces(id)
, display_name TEXT) STRICT";
const ATTEMPT_V4_SCHEMA: &str = "CREATE TABLE runtime_attempts (
    id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL UNIQUE REFERENCES sessions(id),
    target TEXT NOT NULL UNIQUE,
    nonce TEXT NOT NULL UNIQUE,
    generation TEXT NOT NULL,
    policy TEXT NOT NULL
, confirmed_exit TEXT) STRICT";
const LEGACY_HISTORY_SCHEMA: &str = "CREATE TABLE legacy_history (
    session_id TEXT PRIMARY KEY NOT NULL,
    runtime_id TEXT NOT NULL UNIQUE,
    workspace_id TEXT,
    workspace_label TEXT,
    profile TEXT,
    display_name TEXT,
    origin TEXT NOT NULL CHECK (origin IN ('legacy_managed', 'enrolled_w1')),
    proof TEXT NOT NULL,
    confirmed_exit INTEGER,
    CHECK (confirmed_exit IS NULL OR confirmed_exit > 0)
) STRICT";
const TITLE_REVISION_COLUMN: &str =
    "title_revision INTEGER NOT NULL DEFAULT 0 CHECK (title_revision BETWEEN 0 AND 4294967295)";
const TITLE_MUTATION_COLUMN: &str = "display_name_mutation_id TEXT";
const STOP_SCHEMA: &str = "CREATE TABLE stop_operations (
    mutation_id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    witness TEXT,
    disposition TEXT NOT NULL CHECK (disposition IN ('armed', 'settled', 'witnessed', 'stopped', 'not_stopped', 'refused', 'already_exited', 'conflict')),
    CHECK (witness IS NOT NULL OR disposition IN ('refused', 'already_exited', 'conflict'))
) STRICT";
const STOP_RUNTIME_INDEX: &str = "CREATE UNIQUE INDEX stop_runtime ON stop_operations (runtime_id)
    WHERE disposition IN ('armed', 'settled', 'witnessed', 'stopped')";
const WIFI_PEER_SCHEMA: &str = "CREATE TABLE wifi_peers (
    public_key BLOB PRIMARY KEY NOT NULL CHECK (length(public_key) = 32),
    device_id TEXT NOT NULL UNIQUE,
    revoked INTEGER NOT NULL CHECK (revoked IN (0, 1)),
    created_at INTEGER NOT NULL,
    last_seen_at INTEGER NOT NULL
) STRICT";
const WIFI_ACTIVE_PEER_INDEX: &str =
    "CREATE UNIQUE INDEX wifi_active_peer ON wifi_peers (revoked) WHERE revoked = 0";

type CatalogResult<T> = Result<T, ProductIssue>;
type Identity = (u64, u64);

#[cfg(test)]
thread_local! {
    static OPEN_ATTEMPTS: RefCell<Option<OpenAttemptTap>> = const { RefCell::new(None) };
}

#[cfg(test)]
struct OpenAttemptTap {
    path: PathBuf,
    count: Arc<AtomicUsize>,
}

#[cfg(test)]
struct OpenAttemptScope(Option<OpenAttemptTap>);

#[cfg(test)]
impl OpenAttemptScope {
    fn install(tap: OpenAttemptTap) -> Self {
        Self(OPEN_ATTEMPTS.replace(Some(tap)))
    }
}

#[cfg(test)]
impl Drop for OpenAttemptScope {
    fn drop(&mut self) {
        OPEN_ATTEMPTS.set(self.0.take());
    }
}

fn storage_error(error: io::Error) -> ProductIssue {
    match error.kind() {
        io::ErrorKind::NotFound => ProductIssue::CatalogMissing,
        _ => ProductIssue::CatalogUnavailable,
    }
}

fn database_error(error: rusqlite::Error) -> ProductIssue {
    match error.sqlite_error_code() {
        Some(rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked) => {
            ProductIssue::CatalogBusy
        }
        _ => ProductIssue::CatalogUnavailable,
    }
}

fn identity(metadata: &fs::Metadata) -> Identity {
    (metadata.dev(), metadata.ino())
}

fn private_directory(dir: &Path) -> CatalogResult<Identity> {
    let metadata = fs::symlink_metadata(dir).map_err(storage_error)?;
    if !dir.is_absolute()
        || !metadata.is_dir()
        || metadata.uid() != geteuid().as_raw()
        || metadata.mode() & 0o7777 != 0o700
        || fs::canonicalize(dir).map_err(storage_error)? != dir
    {
        return Err(ProductIssue::CatalogUnsafe);
    }
    Ok(identity(&metadata))
}

fn private_file(metadata: &fs::Metadata) -> CatalogResult<Identity> {
    if !is_private_file(metadata, geteuid().as_raw()) {
        return Err(ProductIssue::CatalogUnsafe);
    }
    Ok(identity(metadata))
}

fn is_private_file(metadata: &fs::Metadata, owner: u32) -> bool {
    metadata.is_file()
        && metadata.uid() == owner
        && metadata.mode() & 0o7777 == 0o600
        && metadata.nlink() == 1
}

fn absent(path: &Path) -> CatalogResult<bool> {
    match fs::symlink_metadata(path) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
        Err(error) => Err(storage_error(error)),
        Ok(_) => Ok(false),
    }
}

fn require_no_sidecars(dir: &Path) -> CatalogResult<()> {
    for name in SIDECARS {
        if !absent(&dir.join(name))? {
            return Err(ProductIssue::CatalogUnavailable);
        }
    }
    Ok(())
}

fn file_options() -> OpenOptions {
    let mut options = OpenOptions::new();
    options
        .mode(0o600)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    options
}

struct CatalogLock {
    file: File,
    dir: PathBuf,
    identity: Identity,
}

impl CatalogLock {
    fn acquire(dir: &Path, initializing: bool) -> CatalogResult<Self> {
        Self::open(dir, initializing, true)
    }

    fn open(dir: &Path, initializing: bool, writable: bool) -> CatalogResult<Self> {
        let identity = private_directory(dir)?;
        let path = dir.join(LOCK);
        if !initializing {
            private_file(&fs::symlink_metadata(&path).map_err(storage_error)?)?;
        }
        let file = file_options()
            .read(true)
            .write(writable)
            .create_new(initializing)
            .open(path)
            .map_err(|error| match error.kind() {
                io::ErrorKind::AlreadyExists => ProductIssue::CatalogUnsafe,
                _ => storage_error(error),
            })?;
        private_file(&file.metadata().map_err(storage_error)?)?;
        file.try_lock().map_err(|error| match error {
            std::fs::TryLockError::WouldBlock => ProductIssue::CatalogBusy,
            std::fs::TryLockError::Error(error) => storage_error(error),
        })?;
        let lock = Self {
            file,
            dir: dir.to_owned(),
            identity,
        };
        lock.validate()?;
        Ok(lock)
    }

    fn validate(&self) -> CatalogResult<()> {
        let on_disk = fs::symlink_metadata(self.dir.join(LOCK)).map_err(storage_error)?;
        if private_file(&on_disk)? != identity(&self.file.metadata().map_err(storage_error)?)
            || private_directory(&self.dir)? != self.identity
        {
            return Err(ProductIssue::CatalogUnsafe);
        }
        Ok(())
    }
}

struct CatalogFiles {
    db: Identity,
    record: Identity,
}

impl CatalogFiles {
    fn inspect(dir: &Path) -> CatalogResult<Self> {
        require_no_sidecars(dir)?;
        Self::inspect_files(dir)
    }

    fn inspect_files(dir: &Path) -> CatalogResult<Self> {
        let db = fs::symlink_metadata(dir.join(DB)).map_err(storage_error)?;
        let record = fs::symlink_metadata(dir.join(RECORD)).map_err(storage_error)?;
        Ok(Self {
            db: private_file(&db)?,
            record: private_file(&record)?,
        })
    }

    fn verify_identity(&self, dir: &Path) -> CatalogResult<()> {
        require_no_sidecars(dir)?;
        self.verify_file_identities(dir)
    }

    fn verify_file_identities(&self, dir: &Path) -> CatalogResult<()> {
        let current = Self::inspect_files(dir)?;
        if self.db != current.db || self.record != current.record {
            return Err(ProductIssue::CatalogUnsafe);
        }
        Ok(())
    }

    fn verify(&self, dir: &Path, db: &Connection) -> CatalogResult<()> {
        self.verify_identity(dir)?;
        catalog_header(db).map(drop)
    }

    #[cfg(target_os = "macos")]
    fn open_verified(&self, dir: &Path) -> CatalogResult<()> {
        let db = open_catalog_reader(dir)?;
        self.verify(dir, &db)
    }

    fn provision_id(&self, dir: &Path) -> CatalogResult<Uuid> {
        let file = file_options()
            .read(true)
            .open(dir.join(RECORD))
            .map_err(storage_error)?;
        if private_file(&file.metadata().map_err(storage_error)?)? != self.record {
            return Err(ProductIssue::CatalogUnsafe);
        }
        let mut bytes = Vec::new();
        file.take(37)
            .read_to_end(&mut bytes)
            .map_err(storage_error)?;
        Uuid::try_parse_ascii(&bytes).map_err(|_| ProductIssue::CatalogUnsafe)
    }

    fn read_only(&self, dir: &Path) -> CatalogResult<(Connection, fs::Metadata)> {
        let path = dir.join(DB);
        let before = fs::symlink_metadata(&path).map_err(storage_error)?;
        if private_file(&before)? != self.db {
            return Err(ProductIssue::CatalogUnsafe);
        }
        let db = open_catalog_reader(dir)?;
        self.verify_identity(dir)?;
        if catalog_header(&db)?[18..20] != [1, 1] {
            return Err(ProductIssue::CatalogUnsafe);
        }
        db.busy_timeout(Duration::from_millis(u64::from(BUSY_TIMEOUT_MS)))
            .map_err(database_error)?;
        db.execute_batch("PRAGMA trusted_schema=OFF; PRAGMA temp_store=MEMORY;")
            .map_err(database_error)?;
        Ok((db, before))
    }
}

fn open_catalog_reader(dir: &Path) -> CatalogResult<Connection> {
    Connection::open_with_flags(
        dir.join(DB),
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(database_error)
}

fn catalog_header(db: &Connection) -> CatalogResult<[u8; 20]> {
    let mut file: *mut ffi::sqlite3_file = std::ptr::null_mut();
    let mut header = [0; 20];
    // A raw descriptor close can drop this process's SQLite locks on the
    // inode. Read through SQLite's own VFS file so SQLite owns all closes.
    // SAFETY: The connection stays alive and is used only by this thread.
    // FILE_POINTER returns its borrowed main file, and xRead writes exactly
    // the requested number of bytes into the supplied buffer.
    unsafe {
        if ffi::sqlite3_file_control(
            db.handle(),
            c"main".as_ptr(),
            ffi::SQLITE_FCNTL_FILE_POINTER,
            (&raw mut file).cast(),
        ) != ffi::SQLITE_OK
        {
            return Err(ProductIssue::CatalogUnavailable);
        }
        let read = file
            .as_ref()
            .and_then(|file| file.pMethods.as_ref())
            .and_then(|methods| methods.xRead)
            .ok_or(ProductIssue::CatalogUnavailable)?;
        if read(file, header.as_mut_ptr().cast(), header.len() as i32, 0) != ffi::SQLITE_OK
            || &header[..16] != b"SQLite format 3\0"
        {
            return Err(ProductIssue::CatalogUnavailable);
        }
    }
    Ok(header)
}

pub fn product_catalog_directory(path: &Path) -> AnyResult<PathBuf> {
    let user =
        nix::unistd::User::from_uid(geteuid())?.context("catalog requires an OS user home")?;
    let support = user.dir.join("Library/Application Support");
    ensure!(
        path.starts_with(&support)
            && path != support
            && !path
                .components()
                .any(|part| part == std::path::Component::ParentDir),
        "catalog must be below the user's Application Support directory"
    );
    let parent = path
        .parent()
        .context("catalog must have an existing parent directory")?;
    ensure!(
        fs::canonicalize(parent)? == parent,
        "catalog parent must be a real directory"
    );
    #[cfg(target_os = "macos")]
    {
        let device = Path::new("/System/Volumes/Data").metadata()?.dev();
        ensure!(
            parent.metadata()?.dev() == device,
            "catalog must be on the internal macOS data volume"
        );
        match fs::symlink_metadata(path) {
            Ok(metadata) => ensure!(
                metadata.dev() == device,
                "catalog must be on the internal macOS data volume"
            ),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }
    }
    Ok(path.to_owned())
}

pub fn initialize_catalog(dir: &Path) -> AnyResult<()> {
    let dir = product_catalog_directory(dir)?;
    provision(&dir).map_err(|issue| anyhow::anyhow!("catalog initialization blocked ({issue:?})"))
}

#[cfg(target_os = "macos")]
pub fn installed_catalog_identity(
    dir: &Path,
) -> AnyResult<([crate::model::LocalFileIdentity; 3], Uuid)> {
    let inspect = || -> CatalogResult<_> {
        let directory = private_directory(dir)?;
        let files = CatalogFiles::inspect(dir)?;
        files.open_verified(dir)?;
        let provision = files.provision_id(dir)?;
        let identities = [directory, files.db, files.record]
            .map(|(device, inode)| crate::model::LocalFileIdentity { device, inode });
        Ok((identities, provision))
    };
    inspect().map_err(|issue| anyhow::anyhow!("catalog identity unavailable ({issue:?})"))
}

#[cfg(target_os = "macos")]
pub fn validate_unrecorded_installed_catalog(
    dir: &Path,
) -> AnyResult<([crate::model::LocalFileIdentity; 3], Uuid)> {
    lock_unrecorded_installed_catalog(dir)?.revalidate()
}

#[cfg(target_os = "macos")]
pub struct UnrecordedInstalledCatalog {
    lock: CatalogLock,
    files: CatalogFiles,
    provision: Uuid,
    before: fs::Metadata,
}

#[cfg(target_os = "macos")]
impl UnrecordedInstalledCatalog {
    pub fn revalidate(&self) -> AnyResult<([crate::model::LocalFileIdentity; 3], Uuid)> {
        let validate = || -> CatalogResult<_> {
            let dir = &self.lock.dir;
            self.lock.validate()?;
            self.files.open_verified(dir)?;
            let after = fs::symlink_metadata(dir.join(DB)).map_err(storage_error)?;
            let fingerprint = |meta: &fs::Metadata| {
                (
                    meta.len(),
                    meta.mtime(),
                    meta.mtime_nsec(),
                    meta.ctime(),
                    meta.ctime_nsec(),
                )
            };
            if private_file(&after)? != self.files.db
                || fingerprint(&self.before) != fingerprint(&after)
                || self.files.provision_id(dir)? != self.provision
            {
                return Err(ProductIssue::CatalogUnsafe);
            }
            require_no_sidecars(dir)?;
            Ok((
                [self.lock.identity, self.files.db, self.files.record]
                    .map(|(device, inode)| crate::model::LocalFileIdentity { device, inode }),
                self.provision,
            ))
        };
        validate().map_err(|issue| anyhow::anyhow!("catalog adoption blocked ({issue:?})"))
    }
}

#[cfg(target_os = "macos")]
pub fn lock_unrecorded_installed_catalog(dir: &Path) -> AnyResult<UnrecordedInstalledCatalog> {
    let validate = || -> CatalogResult<_> {
        let lock = CatalogLock::open(dir, false, false)?;
        let files = CatalogFiles::inspect(dir)?;
        let provision = files.provision_id(dir)?;
        let (mut db, before) = files.read_only(dir)?;
        let snapshot = db.transaction().map_err(database_error)?;
        let version = pragma::<i32>(&snapshot, "user_version")?;
        if !matches!(version, 3..=SCHEMA_VERSION) {
            return Err(ProductIssue::CatalogUnsupported);
        }
        validate_read_only_catalog(&snapshot, version, provision)?;
        let integrity: String = snapshot
            .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
            .map_err(database_error)?;
        if integrity != "ok" {
            return Err(ProductIssue::CatalogUnavailable);
        }
        snapshot.commit().map_err(database_error)?;
        db.close().map_err(|(_, error)| database_error(error))?;
        Ok(UnrecordedInstalledCatalog {
            lock,
            files,
            provision,
            before,
        })
    };
    let proof =
        validate().map_err(|issue| anyhow::anyhow!("catalog adoption blocked ({issue:?})"))?;
    proof.revalidate()?;
    Ok(proof)
}

#[cfg(all(target_os = "macos", debug_assertions))]
pub fn set_catalog_meta_provision_fixture(dir: &Path, provision: Uuid) -> AnyResult<()> {
    let db = connect(dir).map_err(|issue| anyhow::anyhow!("{issue:?}"))?;
    ensure!(
        db.execute(
            "UPDATE catalog_meta SET provision = ?1 WHERE singleton = 1",
            [provision.to_string()]
        )? == 1,
        "Expected one catalog metadata row"
    );
    db.close().map_err(|(_, error)| error)?;
    Ok(())
}

pub(crate) fn provision(dir: &Path) -> CatalogResult<()> {
    provision_version(dir, SCHEMA_VERSION)
}

fn provision_version(dir: &Path, version: i32) -> CatalogResult<()> {
    if absent(dir)? {
        DirBuilder::new()
            .mode(0o700)
            .create(dir)
            .map_err(storage_error)?;
    }
    private_directory(dir)?;
    require_no_sidecars(dir)?;
    if !absent(&dir.join(DB))? || !absent(&dir.join(RECORD))? {
        return Err(ProductIssue::CatalogUnsafe);
    }
    let _lock = CatalogLock::acquire(dir, true)?;

    let db = file_options()
        .write(true)
        .create_new(true)
        .open(dir.join(DB))
        .map_err(storage_error)?;
    private_file(&db.metadata().map_err(storage_error)?)?;
    let mut connection = connect(dir)?;
    configure(&connection)?;
    let provision_id = Uuid::new_v4();
    let transaction = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database_error)?;
    transaction
        .pragma_update(None, "application_id", APPLICATION_ID)
        .map_err(database_error)?;
    transaction
        .execute_batch(META_SCHEMA)
        .map_err(database_error)?;
    transaction
        .execute(
            "INSERT INTO catalog_meta (singleton, provision) VALUES (1, ?1)",
            [provision_id.to_string()],
        )
        .map_err(database_error)?;
    migrate_to_v1(&transaction)?;
    migrate_to_v2(&transaction)?;
    migrate_to_v3(&transaction)?;
    if version >= 4 {
        migrate_to_v4(&transaction)?;
    }
    if version >= 5 {
        migrate_to_v5(&transaction)?;
    }
    if version >= 6 {
        migrate_to_v6(&transaction)?;
    }
    validate_schema(&transaction, version)?;
    transaction.commit().map_err(database_error)?;

    let mut record = file_options()
        .write(true)
        .create_new(true)
        .open(dir.join(RECORD))
        .map_err(storage_error)?;
    private_file(&record.metadata().map_err(storage_error)?)?;
    record
        .write_all(provision_id.to_string().as_bytes())
        .map_err(storage_error)?;
    record.sync_all().map_err(storage_error)?;
    File::open(dir)
        .and_then(|file| file.sync_all())
        .map_err(storage_error)
}

fn connect(dir: &Path) -> CatalogResult<Connection> {
    let connection = Connection::open_with_flags(
        dir.join(DB),
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )
    .map_err(database_error)?;
    connection
        .busy_timeout(Duration::from_millis(u64::from(BUSY_TIMEOUT_MS)))
        .map_err(database_error)?;
    Ok(connection)
}

fn pragma<T: rusqlite::types::FromSql>(connection: &Connection, name: &str) -> CatalogResult<T> {
    connection
        .pragma_query_value(None, name, |row| row.get(0))
        .map_err(database_error)
}

fn configure(connection: &Connection) -> CatalogResult<()> {
    connection
        .pragma_update(None, "foreign_keys", true)
        .map_err(database_error)?;
    connection
        .pragma_update(None, "synchronous", "EXTRA")
        .map_err(database_error)?;
    connection
        .pragma_update(None, "trusted_schema", false)
        .map_err(database_error)?;
    #[cfg(target_os = "macos")]
    connection
        .pragma_update(None, "fullfsync", true)
        .map_err(database_error)?;
    if !pragma::<String>(connection, "journal_mode")?.eq_ignore_ascii_case("delete")
        || pragma::<i32>(connection, "synchronous")? != 3
        || pragma::<i32>(connection, "foreign_keys")? != 1
        || pragma::<i32>(connection, "trusted_schema")? != 0
        || pragma::<u32>(connection, "busy_timeout")? != BUSY_TIMEOUT_MS
        || i64::from(rusqlite::version_number()) != i64::from(rusqlite::ffi::SQLITE_VERSION_NUMBER)
    {
        return Err(ProductIssue::CatalogUnsupported);
    }
    #[cfg(target_os = "macos")]
    if pragma::<i32>(connection, "fullfsync")? != 1 {
        return Err(ProductIssue::CatalogUnsupported);
    }
    Ok(())
}

fn validate_schema(connection: &Connection, version: i32) -> CatalogResult<()> {
    let columns = format!("{TITLE_REVISION_COLUMN}, {TITLE_MUTATION_COLUMN}");
    let session_v5 = SESSION_V4_SCHEMA.replace(") STRICT", &format!(", {columns}) STRICT"));
    let legacy_v5 = LEGACY_HISTORY_SCHEMA.replace(
        "confirmed_exit INTEGER,",
        &format!("confirmed_exit INTEGER, {columns},"),
    );
    let mut expected = vec![("catalog_meta", META_SCHEMA)];
    if version >= 1 {
        expected.push(("workspaces", WORKSPACE_SCHEMA));
    }
    if version >= 2 {
        expected.extend([
            ("create_operations", OPERATION_SCHEMA),
            (
                "runtime_attempts",
                if version >= 4 {
                    ATTEMPT_V4_SCHEMA
                } else {
                    ATTEMPT_SCHEMA
                },
            ),
            (
                "sessions",
                if version >= 5 {
                    &session_v5
                } else if version == 4 {
                    SESSION_V4_SCHEMA
                } else {
                    SESSION_SCHEMA
                },
            ),
        ]);
    }
    if version >= 3 {
        expected.push(("diagnostic_creates", DIAGNOSTIC_SCHEMA));
    }
    if version >= 4 {
        expected.push((
            "legacy_history",
            if version == 4 {
                LEGACY_HISTORY_SCHEMA
            } else {
                &legacy_v5
            },
        ));
    }
    if version >= 5 {
        expected.extend([
            ("stop_operations", STOP_SCHEMA),
            ("stop_runtime", STOP_RUNTIME_INDEX),
        ]);
    }
    if version >= 6 {
        expected.extend([
            ("wifi_peers", WIFI_PEER_SCHEMA),
            ("wifi_active_peer", WIFI_ACTIVE_PEER_INDEX),
        ]);
    }
    expected.sort_unstable_by_key(|(name, _)| *name);
    let text_limit = expected.iter().map(|(_, sql)| sql.len()).max().unwrap_or(0) + 1;
    let mut statement = connection
        .prepare(
            "SELECT substr(CAST(name AS BLOB), 1, ?1), substr(CAST(sql AS BLOB), 1, ?1)
            FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' LIMIT ?2",
        )
        .map_err(database_error)?;
    let mut actual: Vec<(Vec<u8>, Vec<u8>)> = statement
        .query_map(
            params![text_limit as i64, expected.len() as i64 + 1],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .map_err(database_error)?
        .collect::<rusqlite::Result<_>>()
        .map_err(database_error)?;
    actual.sort_unstable_by(|left, right| left.0.cmp(&right.0));
    if !actual
        .iter()
        .map(|(name, sql)| (name.as_slice(), sql.as_slice()))
        .eq(expected
            .into_iter()
            .map(|(name, sql)| (name.as_bytes(), sql.as_bytes())))
    {
        return Err(ProductIssue::CatalogUnsupported);
    }
    Ok(())
}

fn validate_read_only_catalog(
    snapshot: &Connection,
    version: i32,
    expected_provision: Uuid,
) -> CatalogResult<()> {
    if pragma::<i32>(snapshot, "application_id")? != APPLICATION_ID
        || pragma::<i32>(snapshot, "user_version")? != version
        || pragma::<String>(snapshot, "journal_mode")? != "delete"
    {
        return Err(ProductIssue::CatalogUnsupported);
    }
    validate_schema(snapshot, version)?;
    let provision: Option<String> = snapshot
        .query_row(
            "SELECT provision FROM catalog_meta WHERE singleton = 1",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(database_error)?;
    if provision.as_deref().and_then(|id| Uuid::try_parse(id).ok()) != Some(expected_provision) {
        return Err(ProductIssue::CatalogUnsafe);
    }
    Ok(())
}

fn migrate_to_v1(connection: &Connection) -> CatalogResult<()> {
    connection
        .execute_batch(WORKSPACE_SCHEMA)
        .map_err(database_error)?;
    connection
        .pragma_update(None, "user_version", 1)
        .map_err(database_error)
}

fn migrate_to_v2(connection: &Connection) -> CatalogResult<()> {
    for schema in [SESSION_SCHEMA, ATTEMPT_SCHEMA, OPERATION_SCHEMA] {
        connection.execute_batch(schema).map_err(database_error)?;
    }
    connection
        .pragma_update(None, "user_version", 2)
        .map_err(database_error)
}

fn migrate_to_v3(connection: &Connection) -> CatalogResult<()> {
    connection
        .execute_batch(DIAGNOSTIC_SCHEMA)
        .map_err(database_error)?;
    connection
        .pragma_update(None, "user_version", 3)
        .map_err(database_error)
}

fn migrate_to_v4(connection: &Connection) -> CatalogResult<()> {
    connection
        .execute_batch(
            "ALTER TABLE sessions ADD COLUMN display_name TEXT;
                        ALTER TABLE runtime_attempts ADD COLUMN confirmed_exit TEXT;",
        )
        .map_err(database_error)?;
    connection
        .execute_batch(LEGACY_HISTORY_SCHEMA)
        .map_err(database_error)?;
    connection
        .pragma_update(None, "user_version", 4)
        .map_err(database_error)
}

fn migrate_to_v5(connection: &Connection) -> CatalogResult<()> {
    for table in ["sessions", "legacy_history"] {
        connection
            .execute_batch(&format!(
                "ALTER TABLE {table} ADD COLUMN {TITLE_REVISION_COLUMN};
             ALTER TABLE {table} ADD COLUMN {TITLE_MUTATION_COLUMN};"
            ))
            .map_err(database_error)?;
    }
    connection
        .execute_batch(STOP_SCHEMA)
        .map_err(database_error)?;
    connection
        .execute_batch(STOP_RUNTIME_INDEX)
        .map_err(database_error)?;
    connection
        .pragma_update(None, "user_version", 5)
        .map_err(database_error)
}

fn migrate_to_v6(connection: &Connection) -> CatalogResult<()> {
    for schema in [WIFI_PEER_SCHEMA, WIFI_ACTIVE_PEER_INDEX] {
        connection.execute_batch(schema).map_err(database_error)?;
    }
    connection
        .pragma_update(None, "user_version", 6)
        .map_err(database_error)
}

#[cfg(any(test, debug_assertions))]
fn fixture_downgrade_to_v4(connection: &Connection) -> CatalogResult<()> {
    let version = pragma::<i32>(connection, "user_version")?;
    validate_schema(connection, version)?;
    if version == 6 {
        let peers: bool = connection
            .query_row("SELECT EXISTS (SELECT 1 FROM wifi_peers)", [], |row| {
                row.get(0)
            })
            .map_err(database_error)?;
        if peers {
            return Err(ProductIssue::CatalogUnsupported);
        }
        connection
            .execute_batch("DROP TABLE wifi_peers; PRAGMA user_version = 5;")
            .map_err(database_error)?;
    }
    validate_schema(connection, 5)?;
    connection
        .execute_batch(
            "DROP TABLE stop_operations;
         ALTER TABLE sessions DROP COLUMN display_name_mutation_id;
         ALTER TABLE sessions DROP COLUMN title_revision;
         ALTER TABLE legacy_history DROP COLUMN display_name_mutation_id;
         ALTER TABLE legacy_history DROP COLUMN title_revision;
         PRAGMA user_version = 4;",
        )
        .map_err(database_error)?;
    validate_schema(connection, 4)
}

#[cfg(debug_assertions)]
pub(crate) fn fixture_restore_v3(dir: &Path) -> CatalogResult<()> {
    let mut connection = connect(dir)?;
    let tx = connection
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(database_error)?;
    fixture_downgrade_to_v4(&tx)?;
    tx.execute_batch(
        "DROP TABLE legacy_history; ALTER TABLE sessions DROP COLUMN display_name;
        ALTER TABLE runtime_attempts DROP COLUMN confirmed_exit; PRAGMA user_version = 3;",
    )
    .map_err(database_error)?;
    validate_schema(&tx, 3)?;
    tx.commit().map_err(database_error)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ServerGeneration {
    pub pid: u32,
    pub start: u64,
    pub token: Uuid,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PaneIdentity {
    pub session: String,
    pub window: String,
    pub pane: String,
    pub pid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DiagnosticCreate {
    pub session_id: Uuid,
    pub runtime_id: Uuid,
    pub target: String,
    pub nonce: Uuid,
    pub generation: ServerGeneration,
    pub pane: Option<PaneIdentity>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum StoredOutcome {
    Failed(ProductIssue),
    Launched {
        identity: PaneIdentity,
        outcome: Box<LaunchOutcome>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum OperationStage {
    Reserved,
    Marked,
    Finished(StoredOutcome),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Operation {
    pub key: Uuid,
    pub id: Uuid,
    pub workspace_id: Uuid,
    pub profile: ProviderProfile,
    pub session_id: Uuid,
    pub runtime_id: Uuid,
    pub target: String,
    pub nonce: Uuid,
    pub generation: ServerGeneration,
    pub locator: String,
    pub policy: PreparedLaunch,
    pub stage: OperationStage,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct AttemptIdentity {
    pub key: Uuid,
    pub operation_id: Uuid,
    pub session_id: Uuid,
    pub runtime_id: Uuid,
    pub workspace_id: Uuid,
    pub profile: ProviderProfile,
    pub nonce: Uuid,
    pub generation: ServerGeneration,
    pub pane: PaneIdentity,
}

impl Operation {
    pub(crate) fn launched_identity(&self) -> Option<AttemptIdentity> {
        let OperationStage::Finished(StoredOutcome::Launched { identity, .. }) = &self.stage else {
            return None;
        };
        Some(AttemptIdentity {
            key: self.key,
            operation_id: self.id,
            session_id: self.session_id,
            runtime_id: self.runtime_id,
            workspace_id: self.workspace_id,
            profile: self.profile,
            nonce: self.nonce,
            generation: self.generation,
            pane: identity.clone(),
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct W1Source {
    pub id: String,
    pub state: Identity,
    pub catalog: [Identity; 3],
    pub provision: Uuid,
    pub helper: Identity,
    pub tmux: PathBuf,
    pub tmux_binary: Identity,
    pub tmux_socket: Identity,
    pub agent_socket: Identity,
    pub agent_pid: u32,
    pub agent_birth: u64,
    pub tmux_birth: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum LegacyHistoryProof {
    Local {
        generation: ServerGeneration,
        terminal: TerminalTarget,
    },
    W1 {
        source_id: Uuid,
        source: Box<W1Source>,
        attempt: Box<AttemptIdentity>,
        terminal: TerminalTarget,
    },
}

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct ConfirmedExit {
    attempt: AttemptIdentity,
    observed_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StopWitness {
    pub agent_epoch: Uuid,
    pub generation: ServerGeneration,
    pub terminal: TerminalTarget,
    pub attempt: Option<AttemptIdentity>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopDisposition {
    Armed,
    Settled,
    Witnessed,
    Stopped,
    NotStopped,
    Refused,
    AlreadyExited,
    Conflict,
}

impl StopDisposition {
    fn as_sql(self) -> &'static str {
        match self {
            Self::Armed => "armed",
            Self::Settled => "settled",
            Self::Witnessed => "witnessed",
            Self::Stopped => "stopped",
            Self::NotStopped => "not_stopped",
            Self::Refused => "refused",
            Self::AlreadyExited => "already_exited",
            Self::Conflict => "conflict",
        }
    }

    pub(crate) fn status(self) -> StopStatus {
        match self {
            Self::Armed | Self::Settled | Self::Witnessed => StopStatus::Unconfirmed,
            Self::Stopped => StopStatus::Stopped,
            Self::NotStopped => StopStatus::NotStopped,
            Self::Refused => StopStatus::Refused,
            Self::AlreadyExited => StopStatus::AlreadyExited,
            Self::Conflict => StopStatus::Conflict,
        }
    }
}

#[derive(PartialEq, Eq)]
pub(crate) struct StopRecord {
    pub operation: StopIdentity,
    pub witness: Option<StopWitness>,
    pub disposition: StopDisposition,
}

fn read_stop(record: &rusqlite::Row<'_>) -> rusqlite::Result<StopRecord> {
    let disposition = match record.get::<_, String>(4)?.as_str() {
        "armed" => StopDisposition::Armed,
        "settled" => StopDisposition::Settled,
        "witnessed" => StopDisposition::Witnessed,
        "stopped" => StopDisposition::Stopped,
        "not_stopped" => StopDisposition::NotStopped,
        "refused" => StopDisposition::Refused,
        "already_exited" => StopDisposition::AlreadyExited,
        "conflict" => StopDisposition::Conflict,
        _ => return Err(invalid(4, io::Error::other("invalid Stop disposition"))),
    };
    Ok(StopRecord {
        operation: StopIdentity {
            mutation_id: uuid(record, 0)?,
            session_id: uuid(record, 1)?,
            runtime_id: uuid(record, 2)?,
        },
        witness: record
            .get::<_, Option<String>>(3)?
            .map(|witness| serde_json::from_str(&witness).map_err(|error| invalid(3, error)))
            .transpose()?,
        disposition,
    })
}

pub(crate) struct HistoryRecord {
    pub row: SessionHistoryRow,
    pub operation: Option<Operation>,
    pub legacy: Option<LegacyHistoryProof>,
    pub stop: Option<StopRecord>,
    stop_high_water: i64,
}

pub(crate) struct HistoryStopCursor {
    session: Uuid,
    runtime: Uuid,
    high_water: i64,
}

impl HistoryRecord {
    pub(crate) fn stop_cursor(&self) -> Option<HistoryStopCursor> {
        Some(HistoryStopCursor {
            session: self.row.session_id,
            runtime: self.row.runtime_id?,
            high_water: self.stop_high_water,
        })
    }

    pub(crate) fn same_runtime_proof(&self, current: &Self) -> bool {
        if self.row.session_id != current.row.session_id
            || self.row.runtime_id != current.row.runtime_id
            || self.row.origin != current.row.origin
            || self.operation != current.operation
        {
            return false;
        }
        match (&self.legacy, &current.legacy) {
            (
                Some(LegacyHistoryProof::Local {
                    generation,
                    terminal,
                }),
                Some(LegacyHistoryProof::Local {
                    generation: stamped,
                    terminal: current,
                }),
            ) if generation.token.is_nil() && !stamped.token.is_nil() => {
                // Initial Stop may stamp an otherwise identical legacy pane.
                *stamped
                    == (ServerGeneration {
                        token: stamped.token,
                        ..*generation
                    })
                    && *current
                        == (TerminalTarget {
                            generation: stamped.token,
                            ..terminal.clone()
                        })
            }
            (previous, current) => previous == current,
        }
    }

    pub(crate) fn has_stop_witness(&self, operation: StopIdentity, witness: &StopWitness) -> bool {
        self.stop.as_ref().is_some_and(|stop| {
            stop.operation == operation && stop.witness.as_ref() == Some(witness)
        })
    }

    pub(crate) fn matches_stop(&self, operation: StopIdentity, witness: &StopWitness) -> bool {
        let terminal = &witness.terminal;
        if self.row.session_id != operation.session_id
            || self.row.runtime_id != Some(operation.runtime_id)
            || operation.runtime_id != terminal.runtime_id
            || witness.generation.token != terminal.generation
            || terminal.generation.is_nil()
            || witness.agent_epoch.is_nil()
        {
            return false;
        }
        if let Some(attempt) = self
            .operation
            .as_ref()
            .and_then(Operation::launched_identity)
        {
            return witness.attempt.as_ref() == Some(&attempt)
                && attempt.generation == witness.generation
                && attempt.pane.session == terminal.session
                && attempt.pane.window == terminal.window
                && attempt.pane.pane == terminal.pane
                && attempt.pane.pid == terminal.pid;
        }
        witness.attempt.is_none()
            && matches!(&self.legacy, Some(LegacyHistoryProof::Local { generation, terminal: stored })
            if *generation == witness.generation && stored == terminal)
    }
}

pub(crate) struct HistoryPage {
    pub rows: Vec<HistoryRecord>,
    pub next_cursor: Option<String>,
}

fn safe_history_text(text: Option<String>) -> Option<String> {
    text.filter(|text| {
        !text.trim().is_empty()
            && text.len() <= 512
            && !text.chars().any(|ch| {
                ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
            })
    })
}

fn valid_title(title: &str) -> bool {
    !title.is_empty()
        && title.len() <= 480
        && title.chars().count() <= 120
        && !title.chars().any(|ch| {
            ch.is_control() || matches!(ch, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
        })
}

pub(crate) fn history_workspace_label(locator: &str) -> Option<String> {
    safe_history_text(Path::new(locator).file_name()?.to_str().map(str::to_owned))
}

#[cfg(target_os = "macos")]
pub(crate) fn w1_snapshot(
    dir: &Path,
    expected_catalog: [Identity; 3],
    expected_provision: Uuid,
    ids: &[Uuid],
) -> CatalogResult<(i32, Vec<Operation>)> {
    let (_, version, operations) =
        read_w1_snapshot(dir, expected_catalog, expected_provision, ids)?;
    Ok((version, operations))
}

#[cfg(target_os = "macos")]
pub(crate) fn revalidate_w1_enrollment(
    dir: &Path,
    source: &W1Source,
    expected_version: i32,
    expected: &[Operation],
) -> CatalogResult<W1CatalogSnapshot> {
    let ids = expected
        .iter()
        .map(|operation| operation.runtime_id)
        .collect::<Vec<_>>();
    let (snapshot, version, operations) =
        read_w1_snapshot(dir, source.catalog, source.provision, &ids)?;
    if version != expected_version || operations != expected {
        return Err(ProductIssue::PendingUnavailable);
    }
    Ok(snapshot)
}

#[cfg(target_os = "macos")]
pub(crate) struct W1CatalogSnapshot {
    reader: Connection,
    directory: PathBuf,
    directory_identity: Identity,
    files: CatalogFiles,
    provision: Uuid,
}

#[cfg(target_os = "macos")]
impl W1CatalogSnapshot {
    pub(crate) fn verify(&self) -> CatalogResult<()> {
        self.files.verify(&self.directory, &self.reader)?;
        if private_directory(&self.directory)? != self.directory_identity
            || self.files.provision_id(&self.directory)? != self.provision
        {
            return Err(ProductIssue::CatalogUnsafe);
        }
        Ok(())
    }
}

#[cfg(target_os = "macos")]
fn read_w1_snapshot(
    dir: &Path,
    expected_catalog: [Identity; 3],
    expected_provision: Uuid,
    ids: &[Uuid],
) -> CatalogResult<(W1CatalogSnapshot, i32, Vec<Operation>)> {
    let directory = private_directory(dir)?;
    let files = CatalogFiles::inspect(dir)?;
    if [directory, files.db, files.record] != expected_catalog
        || files.provision_id(dir)? != expected_provision
        || ids.len() > HISTORY_PAGE_LIMIT
    {
        return Err(ProductIssue::CatalogUnsafe);
    }
    let (db, _) = files.read_only(dir)?;
    db.execute_batch("BEGIN DEFERRED").map_err(database_error)?;
    let version = pragma::<i32>(&db, "user_version")?;
    if !matches!(version, 3..=SCHEMA_VERSION) {
        return Err(ProductIssue::CatalogUnsupported);
    }
    validate_read_only_catalog(&db, version, expected_provision)?;
    let operations = operations_by_runtime(&db, ids)?;
    let snapshot = W1CatalogSnapshot {
        reader: db,
        directory: dir.to_owned(),
        directory_identity: directory,
        files,
        provision: expected_provision,
    };
    snapshot.verify()?;
    let launched = operations
        .into_iter()
        .filter(|operation| operation.launched_identity().is_some())
        .collect();
    Ok((snapshot, version, launched))
}

fn operations_by_runtime(connection: &Connection, ids: &[Uuid]) -> CatalogResult<Vec<Operation>> {
    let mut query = connection
        .prepare(&format!("{OPERATION_QUERY} WHERE a.id = ?1"))
        .map_err(database_error)?;
    ids.iter()
        .filter_map(|id| {
            query
                .query_row([id.to_string()], read_operation)
                .optional()
                .transpose()
        })
        .collect::<rusqlite::Result<_>>()
        .map_err(database_error)
}

const OPERATION_QUERY: &str = "SELECT o.key, o.id, s.workspace_id, o.profile, s.id, a.id,
    a.target, a.nonce, a.generation, w.locator, a.policy, o.stage, o.outcome
    FROM runtime_attempts a LEFT JOIN create_operations o ON o.runtime_id = a.id
    LEFT JOIN sessions s ON s.id = a.session_id LEFT JOIN workspaces w ON w.id = s.workspace_id";

fn json<T: Serialize>(value: &T) -> CatalogResult<String> {
    serde_json::to_string(value).map_err(|_| ProductIssue::CatalogUnavailable)
}

fn invalid(index: usize, error: impl std::error::Error + Send + Sync + 'static) -> rusqlite::Error {
    rusqlite::Error::FromSqlConversionFailure(index, rusqlite::types::Type::Text, Box::new(error))
}

fn uuid(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<Uuid> {
    Uuid::try_parse(&row.get::<_, String>(index)?).map_err(|error| invalid(index, error))
}

fn decode<T: DeserializeOwned>(row: &rusqlite::Row<'_>, index: usize) -> rusqlite::Result<T> {
    serde_json::from_str(&row.get::<_, String>(index)?).map_err(|error| invalid(index, error))
}

fn read_target(
    row: &rusqlite::Row<'_>,
) -> rusqlite::Result<(Uuid, Uuid, String, Uuid, ServerGeneration)> {
    let runtime_id = uuid(row, 0)?;
    let session_id = uuid(row, 1)?;
    let target: String = row.get(2)?;
    let nonce = uuid(row, 3)?;
    let generation: ServerGeneration = decode(row, 4)?;
    if session_id.is_nil()
        || runtime_id.is_nil()
        || nonce.is_nil()
        || target != tmux_name(session_id, runtime_id)
        || generation.pid == 0
        || generation.start == 0
        || generation.token.is_nil()
    {
        return Err(invalid(
            2,
            io::Error::other("invalid reserved runtime identity"),
        ));
    }
    Ok((runtime_id, session_id, target, nonce, generation))
}

fn read_diagnostic(row: &rusqlite::Row<'_>) -> rusqlite::Result<DiagnosticCreate> {
    let (runtime_id, session_id, target, nonce, generation) = read_target(row)?;
    let pane = row
        .get::<_, Option<String>>(5)?
        .map(|text| serde_json::from_str::<PaneIdentity>(&text).map_err(|error| invalid(5, error)))
        .transpose()?;
    Ok(DiagnosticCreate {
        runtime_id,
        session_id,
        target,
        nonce,
        generation,
        pane,
    })
}

fn read_operation(row: &rusqlite::Row<'_>) -> rusqlite::Result<Operation> {
    let session_id = uuid(row, 4)?;
    let runtime_id = uuid(row, 5)?;
    let target: String = row.get(6)?;
    if target != tmux_name(session_id, runtime_id) {
        return Err(invalid(6, io::Error::other("invalid reserved tmux target")));
    }
    let operation = Operation {
        key: uuid(row, 0)?,
        id: uuid(row, 1)?,
        workspace_id: uuid(row, 2)?,
        profile: decode(row, 3)?,
        session_id,
        runtime_id,
        target,
        nonce: uuid(row, 7)?,
        generation: decode(row, 8)?,
        locator: row.get(9)?,
        policy: decode(row, 10)?,
        stage: match row.get::<_, String>(11)?.as_str() {
            "reserved" => OperationStage::Reserved,
            "marked" => OperationStage::Marked,
            "finished" => OperationStage::Finished(decode(row, 12)?),
            _ => return Err(invalid(11, io::Error::other("invalid launch stage"))),
        },
    };
    if let OperationStage::Finished(StoredOutcome::Launched { identity, outcome }) =
        &operation.stage
    {
        let runtime = &outcome.runtime;
        let pid_matches = match runtime.pane_pid {
            Some(pid) => pid == identity.pid,
            None => runtime.exited,
        };
        if (runtime.session_id, runtime.runtime_id) != (operation.session_id, operation.runtime_id)
            || runtime.tmux_name != operation.target
            || runtime.pane_id != identity.pane
            || identity.pid == 0
            || !pid_matches
            || runtime.workspace_id != Some(operation.workspace_id)
            || runtime.operation_id != Some(operation.id)
        {
            return Err(invalid(
                12,
                io::Error::other("outcome identity differs from reservation"),
            ));
        }
    }
    Ok(operation)
}

pub(crate) struct Catalog {
    connection: Connection,
    lock: CatalogLock,
    files: CatalogFiles,
    provision_id: Uuid,
    #[cfg(all(test, target_os = "macos"))]
    stop_before_commit: Option<(oneshot::Sender<()>, oneshot::Receiver<bool>)>,
    #[cfg(all(test, target_os = "macos"))]
    stop_before_arm_commit: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    #[cfg(all(test, target_os = "macos"))]
    stop_after_arm_commit: Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>,
    #[cfg(all(test, target_os = "macos"))]
    enrollment_before_commit: Option<(oneshot::Sender<()>, oneshot::Receiver<bool>)>,
}

impl Catalog {
    #[cfg(test)]
    pub(crate) fn connection_for_test(&self) -> &Connection {
        &self.connection
    }

    fn open(dir: &Path) -> CatalogResult<Self> {
        #[cfg(test)]
        OPEN_ATTEMPTS.with_borrow(|tap| {
            if let Some(tap) = tap
                && tap.path == dir
            {
                tap.count.fetch_add(1, Ordering::Relaxed);
            }
        });
        let lock = CatalogLock::acquire(dir, false)?;
        let files = CatalogFiles::inspect(dir)?;
        let provision_id = files.provision_id(dir)?;
        let mut connection = connect(dir)?;
        if pragma::<i32>(&connection, "application_id")? != APPLICATION_ID {
            return Err(ProductIssue::CatalogUnsupported);
        }
        let version = pragma::<i32>(&connection, "user_version")?;
        if !(0..=SCHEMA_VERSION).contains(&version) {
            return Err(ProductIssue::CatalogUnsupported);
        }
        configure(&connection)?;
        validate_schema(&connection, version)?;
        let record: String = connection
            .query_row(
                "SELECT provision FROM catalog_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if Uuid::try_parse(&record).ok() != Some(provision_id) {
            return Err(ProductIssue::CatalogUnsafe);
        }
        let quick_check: String = connection
            .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
            .map_err(database_error)?;
        if quick_check != "ok" {
            return Err(ProductIssue::CatalogUnavailable);
        }
        files.verify(dir, &connection)?;
        if version < SCHEMA_VERSION {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(database_error)?;
            validate_schema(&transaction, version)?;
            if version == 0 {
                migrate_to_v1(&transaction)?;
            }
            if version < 2 {
                migrate_to_v2(&transaction)?;
            }
            if version < 3 {
                migrate_to_v3(&transaction)?;
            }
            if version < 4 {
                migrate_to_v4(&transaction)?;
            }
            if version < 5 {
                validate_schema(&transaction, 4)?;
                migrate_to_v5(&transaction)?;
            }
            validate_schema(&transaction, 5)?;
            migrate_to_v6(&transaction)?;
            validate_schema(&transaction, SCHEMA_VERSION)?;
            transaction.commit().map_err(database_error)?;
        }
        Ok(Self {
            connection,
            lock,
            files,
            provision_id,
            #[cfg(all(test, target_os = "macos"))]
            stop_before_commit: None,
            #[cfg(all(test, target_os = "macos"))]
            stop_before_arm_commit: None,
            #[cfg(all(test, target_os = "macos"))]
            stop_after_arm_commit: None,
            #[cfg(all(test, target_os = "macos"))]
            enrollment_before_commit: None,
        })
    }

    pub(crate) fn operation(&self, key: Uuid) -> CatalogResult<Option<Operation>> {
        self.connection
            .query_row(
                &format!("{OPERATION_QUERY} WHERE o.key = ?1"),
                [key.to_string()],
                read_operation,
            )
            .optional()
            .map_err(database_error)
    }

    pub(crate) fn by_runtime(&self, ids: &[Uuid]) -> CatalogResult<Vec<Operation>> {
        operations_by_runtime(&self.connection, ids)
    }

    pub(crate) fn operation_for_target(
        &self,
        runtime_id: Uuid,
        session_id: Uuid,
    ) -> CatalogResult<Option<Operation>> {
        let mut query = self
            .connection
            .prepare(&format!(
                "{OPERATION_QUERY} WHERE a.id = ?1 OR a.session_id = ?2"
            ))
            .map_err(database_error)?;
        let mut rows = query
            .query_map(
                params![runtime_id.to_string(), session_id.to_string()],
                read_operation,
            )
            .map_err(database_error)?;
        let found = rows.next().transpose().map_err(database_error)?;
        if rows.next().is_some()
            || found.as_ref().is_some_and(|operation| {
                (operation.runtime_id, operation.session_id) != (runtime_id, session_id)
            })
        {
            return Err(ProductIssue::CreateConflict);
        }
        Ok(found)
    }

    pub(crate) fn marked_targets(
        &self,
        generation: ServerGeneration,
    ) -> CatalogResult<Vec<String>> {
        let mut query = self
            .connection
            .prepare(
                "SELECT a.id, a.session_id, a.target, a.nonce, a.generation
             FROM create_operations o LEFT JOIN runtime_attempts a ON o.runtime_id = a.id
             WHERE o.stage = 'marked'
             UNION ALL
             SELECT runtime_id, session_id, target, nonce, generation FROM diagnostic_creates
             WHERE pane IS NULL",
            )
            .map_err(database_error)?;
        query
            .query_map([], read_target)
            .map_err(database_error)?
            .filter_map(|row| match row {
                Ok((_, _, target, _, server)) if server == generation => Some(Ok(target)),
                Ok(_) => None,
                Err(error) => Some(Err(error)),
            })
            .collect::<rusqlite::Result<_>>()
            .map_err(database_error)
    }

    pub(crate) fn diagnostic(
        &self,
        runtime_id: Uuid,
        session_id: Uuid,
    ) -> CatalogResult<Option<DiagnosticCreate>> {
        let mut query = self
            .connection
            .prepare(
                "SELECT runtime_id, session_id, target, nonce, generation, pane
             FROM diagnostic_creates WHERE runtime_id = ?1 OR session_id = ?2",
            )
            .map_err(database_error)?;
        let mut rows = query
            .query_map(
                params![runtime_id.to_string(), session_id.to_string()],
                read_diagnostic,
            )
            .map_err(database_error)?;
        let found = rows.next().transpose().map_err(database_error)?;
        if rows.next().is_some() {
            return Err(ProductIssue::CreateConflict);
        }
        Ok(found)
    }

    pub(crate) fn mark_diagnostic(&mut self, mark: &DiagnosticCreate) -> CatalogResult<bool> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let changed = tx.execute(
            "INSERT INTO diagnostic_creates (runtime_id, session_id, target, nonce, generation)
             SELECT ?1, ?2, ?3, ?4, ?5
             WHERE NOT EXISTS (SELECT 1 FROM runtime_attempts WHERE id = ?1 OR session_id = ?2)
               AND NOT EXISTS (SELECT 1 FROM diagnostic_creates WHERE runtime_id = ?1 OR session_id = ?2)
               AND NOT EXISTS (SELECT 1 FROM legacy_history WHERE runtime_id = ?1 OR session_id = ?2)",
            params![mark.runtime_id.to_string(), mark.session_id.to_string(), mark.target,
                mark.nonce.to_string(), json(&mark.generation)?],
        ).map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        Ok(changed == 1)
    }

    pub(crate) fn settle_diagnostic(
        &mut self,
        mark: &DiagnosticCreate,
        pane: &PaneIdentity,
    ) -> CatalogResult<bool> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let changed = tx
            .execute(
                "UPDATE diagnostic_creates SET pane = ?6
             WHERE runtime_id = ?1 AND session_id = ?2 AND target = ?3 AND nonce = ?4
               AND generation = ?5 AND (pane IS NULL OR pane = ?6)",
                params![
                    mark.runtime_id.to_string(),
                    mark.session_id.to_string(),
                    mark.target,
                    mark.nonce.to_string(),
                    json(&mark.generation)?,
                    json(pane)?
                ],
            )
            .map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        Ok(changed == 1)
    }

    pub(crate) fn reserve(&mut self, operation: &Operation) -> CatalogResult<bool> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        if tx
            .query_row(
                "SELECT 1 FROM create_operations WHERE key = ?1",
                [operation.key.to_string()],
                |_| Ok(()),
            )
            .optional()
            .map_err(database_error)?
            .is_some()
        {
            return Ok(false);
        }
        if tx
            .query_row(
                "SELECT 1 FROM diagnostic_creates WHERE runtime_id = ?1 OR session_id = ?2
                 UNION ALL SELECT 1 FROM legacy_history WHERE runtime_id = ?1 OR session_id = ?2",
                params![
                    operation.runtime_id.to_string(),
                    operation.session_id.to_string()
                ],
                |_| Ok(()),
            )
            .optional()
            .map_err(database_error)?
            .is_some()
        {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO sessions (id, workspace_id) VALUES (?1, ?2)",
            params![
                operation.session_id.to_string(),
                operation.workspace_id.to_string()
            ],
        )
        .map_err(database_error)?;
        tx.execute(
            "INSERT INTO runtime_attempts (id, session_id, target, nonce, generation, policy)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                operation.runtime_id.to_string(),
                operation.session_id.to_string(),
                operation.target,
                operation.nonce.to_string(),
                json(&operation.generation)?,
                json(&operation.policy)?
            ],
        )
        .map_err(database_error)?;
        tx.execute(
            "INSERT INTO create_operations (key, id, runtime_id, profile, stage)
            VALUES (?1, ?2, ?3, ?4, 'reserved')",
            params![
                operation.key.to_string(),
                operation.id.to_string(),
                operation.runtime_id.to_string(),
                json(&operation.profile)?
            ],
        )
        .map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        Ok(true)
    }

    pub(crate) fn preflight(
        &self,
        id: Uuid,
        profile: ProviderProfile,
        profiles: &ServiceProfiles,
    ) -> CatalogResult<(String, PreparedLaunch)> {
        let (locator, identity) = self.workspace(id)?;
        let policy = profiles.preflight(Path::new(&locator), &identity, profile)?;
        Ok((locator, policy))
    }

    pub(crate) fn mark(&mut self, key: Uuid, runtime_id: Uuid) -> CatalogResult<bool> {
        self.advance(key, runtime_id, "reserved", "marked", None)
    }

    pub(crate) fn finalize(
        &mut self,
        key: Uuid,
        runtime_id: Uuid,
        outcome: &StoredOutcome,
    ) -> CatalogResult<bool> {
        let from = match outcome {
            StoredOutcome::Failed(_) => "reserved",
            StoredOutcome::Launched { .. } => "marked",
        };
        self.advance(key, runtime_id, from, "finished", Some(json(outcome)?))
    }

    fn advance(
        &mut self,
        key: Uuid,
        runtime_id: Uuid,
        from: &str,
        to: &str,
        outcome: Option<String>,
    ) -> CatalogResult<bool> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let changed = tx
            .execute(
                "UPDATE create_operations SET stage = ?1, outcome = ?2
             WHERE key = ?3 AND runtime_id = ?4 AND stage = ?5",
                params![to, outcome, key.to_string(), runtime_id.to_string(), from],
            )
            .map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        Ok(changed == 1)
    }

    fn register(
        &mut self,
        locator: String,
        workspace: WorkspaceIdentity,
    ) -> CatalogResult<WorkspaceDisplay> {
        let path = Path::new(&locator);
        let label = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("/")
            .to_owned();
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let device = workspace.device.to_be_bytes();
        let inode = workspace.inode.to_be_bytes();
        transaction.execute(
            "INSERT INTO workspaces (id, locator, canonical, device, inode) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT (locator, canonical, device, inode) DO NOTHING",
            params![Uuid::new_v4().to_string(), locator, workspace.canonical, device, inode],
        ).map_err(database_error)?;
        let id: String = transaction.query_row(
            "SELECT id FROM workspaces WHERE locator = ?1 AND canonical = ?2 AND device = ?3 AND inode = ?4",
            params![locator, workspace.canonical, device, inode],
            |row| row.get(0),
        ).map_err(database_error)?;
        let workspace_id = Uuid::try_parse(&id).map_err(|_| ProductIssue::CatalogUnavailable)?;
        transaction.commit().map_err(database_error)?;
        Ok(WorkspaceDisplay {
            workspace_id,
            label,
        })
    }

    fn workspace(&self, id: Uuid) -> CatalogResult<(String, WorkspaceIdentity)> {
        self.connection
            .query_row(
                "SELECT locator, canonical, device, inode FROM workspaces WHERE id = ?1",
                [id.to_string()],
                |row| {
                    Ok((
                        row.get(0)?,
                        WorkspaceIdentity {
                            canonical: row.get(1)?,
                            device: u64::from_be_bytes(row.get(2)?),
                            inode: u64::from_be_bytes(row.get(3)?),
                        },
                    ))
                },
            )
            .optional()
            .map_err(database_error)?
            .ok_or(ProductIssue::WorkspaceUnknown)
    }

    pub(crate) fn rename_session(
        &mut self,
        session_id: Uuid,
        mutation_id: Uuid,
        expected: u32,
        display_name: String,
    ) -> CatalogResult<DesktopSessionResponse> {
        if session_id.is_nil() || mutation_id.is_nil() {
            return Err(ProductIssue::InvalidRequest);
        }
        let title = display_name.trim_matches(|ch: char| ch.is_whitespace() || ch == '\u{feff}');
        if !valid_title(title) || display_name.chars().any(char::is_control) {
            return Ok(DesktopSessionResponse::RenameRejected {
                reason: RenameRejection::InvalidTitle,
            });
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        validate_read_only_catalog(&tx, SCHEMA_VERSION, self.provision_id)?;
        let session = session_id.to_string();
        let mutation = mutation_id.to_string();
        let current = tx.query_row(
            "SELECT 'sessions', display_name, title_revision, display_name_mutation_id FROM sessions WHERE id = ?1
             UNION ALL
             SELECT 'legacy_history', display_name, title_revision, display_name_mutation_id FROM legacy_history WHERE session_id = ?1",
            [&session],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, Option<String>>(1)?,
                row.get::<_, u32>(2)?, row.get::<_, Option<String>>(3)?)),
        ).optional().map_err(database_error)?;
        let Some((table, saved_title, revision, last_mutation)) = current else {
            return Ok(DesktopSessionResponse::RenameRejected {
                reason: RenameRejection::SessionUnknown,
            });
        };
        let conflict = || DesktopSessionResponse::TitleConflict {
            session_id,
            display_name: safe_history_text(saved_title.clone()),
            title_revision: revision,
        };
        let renamed = |title_revision| DesktopSessionResponse::Renamed {
            session_id,
            display_name: title.to_owned(),
            title_revision,
        };
        if last_mutation.as_deref() == Some(mutation.as_str()) {
            return Ok(
                if expected.checked_add(1) == Some(revision)
                    && saved_title.as_deref() == Some(title)
                {
                    renamed(revision)
                } else {
                    conflict()
                },
            );
        }
        let Some(next_revision) = revision.checked_add(1).filter(|_| revision == expected) else {
            return Ok(conflict());
        };
        let used = tx
            .query_row(
                "SELECT 1 FROM sessions WHERE display_name_mutation_id = ?1
             UNION ALL SELECT 1 FROM legacy_history WHERE display_name_mutation_id = ?1 LIMIT 1",
                [&mutation],
                |_| Ok(()),
            )
            .optional()
            .map_err(database_error)?
            .is_some();
        if used {
            return Ok(conflict());
        }
        let sql = match table.as_str() {
            "sessions" => "UPDATE sessions SET display_name = ?1, title_revision = ?2, display_name_mutation_id = ?3
                WHERE id = ?4 AND title_revision = ?5",
            "legacy_history" => "UPDATE legacy_history SET display_name = ?1, title_revision = ?2, display_name_mutation_id = ?3
                WHERE session_id = ?4 AND title_revision = ?5",
            _ => return Err(ProductIssue::CatalogUnavailable),
        };
        if tx
            .execute(
                sql,
                params![title, next_revision, mutation, session, expected],
            )
            .map_err(database_error)?
            != 1
        {
            return Ok(conflict());
        }
        tx.commit().map_err(database_error)?;
        Ok(renamed(next_revision))
    }

    pub(crate) fn stop_record(&self, mutation_id: Uuid) -> CatalogResult<Option<StopRecord>> {
        Self::read_stop_record(&self.connection, mutation_id)
    }

    fn read_stop_record(db: &Connection, mutation_id: Uuid) -> CatalogResult<Option<StopRecord>> {
        db.query_row(
            "SELECT mutation_id, session_id, runtime_id, witness, disposition FROM stop_operations WHERE mutation_id = ?1",
            [mutation_id.to_string()], read_stop,
        ).optional().map_err(database_error)
    }

    pub(crate) fn fresh_stop_history(
        &self,
        session_id: Uuid,
    ) -> CatalogResult<Option<HistoryRecord>> {
        let snapshot = self
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        validate_read_only_catalog(&snapshot, SCHEMA_VERSION, self.provision_id)?;
        self.history_exact(session_id)
    }

    pub(crate) fn stop_dispatch_proof(
        &self,
        operation: StopIdentity,
        witness: &StopWitness,
    ) -> CatalogResult<Connection> {
        let (reader, _) = self.files.read_only(&self.lock.dir)?;
        reader
            .execute_batch("BEGIN DEFERRED")
            .map_err(database_error)?;
        validate_read_only_catalog(&reader, SCHEMA_VERSION, self.provision_id)?;
        if !Self::read_stop_record(&reader, operation.mutation_id)?.is_some_and(|saved| {
            saved.operation == operation
                && saved.disposition == StopDisposition::Armed
                && saved.witness.as_ref() == Some(witness)
        }) {
            return Err(ProductIssue::PendingUnavailable);
        }
        Ok(reader)
    }

    pub(crate) fn record_stop(
        &mut self,
        operation: StopIdentity,
        witness: Option<StopWitness>,
        disposition: StopDisposition,
    ) -> CatalogResult<bool> {
        self.record_stop_checked(operation, witness, disposition, || false)
    }

    fn record_stop_checked(
        &mut self,
        operation: StopIdentity,
        witness: Option<StopWitness>,
        disposition: StopDisposition,
        cancelled: impl FnOnce() -> bool,
    ) -> CatalogResult<bool> {
        #[cfg(all(test, target_os = "macos"))]
        let pause = if disposition == StopDisposition::Armed {
            self.stop_before_arm_commit.take()
        } else {
            None
        };
        let tx = Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)
            .map_err(database_error)?;
        validate_read_only_catalog(&tx, SCHEMA_VERSION, self.provision_id)?;
        if let Some(witness) = &witness {
            let current = self.history_exact(operation.session_id)?;
            if !matches!(current, Some(record) if record.matches_stop(operation, witness)
                && record.row.observation != HistoryObservation::ConfirmedExited)
            {
                return Ok(false);
            }
        }
        #[cfg(all(test, target_os = "macos"))]
        if let Some((entered, release)) = pause {
            let _ = entered.send(());
            let _ = release.blocking_recv();
        }
        let abandoned = disposition == StopDisposition::Armed && cancelled();
        let disposition = if abandoned {
            StopDisposition::Refused
        } else {
            disposition
        };
        let inserted = tx.execute(
            "INSERT INTO stop_operations (mutation_id, session_id, runtime_id, witness, disposition)
             VALUES (?1, ?2, ?3, ?4, ?5) ON CONFLICT DO NOTHING",
            params![operation.mutation_id.to_string(), operation.session_id.to_string(),
                operation.runtime_id.to_string(), witness.as_ref().map(json).transpose()?,
                disposition.as_sql()],
        ).map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        if abandoned {
            self.validate_files()?;
            Err(ProductIssue::WorkspaceCheckTimedOut)
        } else {
            Ok(inserted == 1)
        }
    }

    pub(crate) fn advance_stop(
        &mut self,
        operation: StopIdentity,
        witness: &StopWitness,
        from: StopDisposition,
        to: StopDisposition,
    ) -> CatalogResult<bool> {
        use StopDisposition::{Armed, NotStopped, Refused, Settled, Stopped, Witnessed};
        if !matches!(
            (from, to),
            (Armed, Refused | Settled | Witnessed)
                | (Witnessed, Stopped | NotStopped)
                | (Settled, NotStopped)
        ) {
            return Ok(false);
        }
        let tx = Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let Some(saved) = Self::read_stop_record(&tx, operation.mutation_id)?.filter(|saved| {
            saved.operation == operation && saved.witness.as_ref() == Some(witness)
        }) else {
            return Ok(false);
        };
        if saved.disposition == to {
            return Ok(true);
        }
        if saved.disposition != from {
            return Ok(false);
        }
        // A proved refusal can settle from the exact journal even when
        // catalog drift makes the History projection unreadable.
        if (from, to) != (Armed, Refused)
            && !self
                .history_exact(operation.session_id)?
                .is_some_and(|record| {
                    record.has_stop_witness(operation, witness)
                        && (!matches!(to, Stopped | NotStopped)
                            || record.row.observation != HistoryObservation::ConfirmedExited)
                })
        {
            return Ok(false);
        }
        let changed = tx
            .execute(
                "UPDATE stop_operations SET disposition = ?1 WHERE mutation_id = ?2
             AND session_id = ?3 AND runtime_id = ?4 AND disposition = ?5",
                params![
                    to.as_sql(),
                    operation.mutation_id.to_string(),
                    operation.session_id.to_string(),
                    operation.runtime_id.to_string(),
                    from.as_sql()
                ],
            )
            .map_err(database_error)?;
        #[cfg(all(test, target_os = "macos"))]
        if changed == 1
            && let Some((entered, release)) = self.stop_before_commit.take()
        {
            let _ = entered.send(());
            if !matches!(release.blocking_recv(), Ok(true)) {
                return Ok(false);
            }
        }
        tx.commit().map_err(database_error)?;
        Ok(changed == 1)
    }

    fn history_query(comparison: &str) -> String {
        format!(
            "SELECT s.id, a.id, s.workspace_id, w.locator, s.display_name, a.confirmed_exit,
                NULL, NULL, NULL, NULL, NULL, s.title_revision,
                (SELECT COALESCE(MAX(rowid), 0) FROM stop_operations)
             FROM sessions s LEFT JOIN runtime_attempts a ON a.session_id = s.id
                LEFT JOIN workspaces w ON w.id = s.workspace_id WHERE s.id {comparison} ?1
             UNION ALL
             SELECT session_id, runtime_id, workspace_id, NULL, display_name, NULL,
                workspace_label, profile, proof, confirmed_exit, origin, title_revision,
                (SELECT COALESCE(MAX(rowid), 0) FROM stop_operations)
             FROM legacy_history WHERE session_id {comparison} ?1
             ORDER BY 1 LIMIT ?2",
        )
    }

    pub(crate) fn history_exact(&self, session_id: Uuid) -> CatalogResult<Option<HistoryRecord>> {
        self.connection
            .query_row(
                &Self::history_query("="),
                params![session_id.to_string(), 1],
                |record| self.history_record(record),
            )
            .optional()
            .map_err(database_error)
    }

    pub(crate) fn history_stop_snapshot(
        &self,
        sessions: &[HistoryStopCursor],
    ) -> CatalogResult<Vec<(Option<HistoryRecord>, bool)>> {
        let snapshot = self
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        validate_read_only_catalog(&snapshot, SCHEMA_VERSION, self.provision_id)?;
        let mut intervening = snapshot
            .prepare(
                "SELECT EXISTS(SELECT 1 FROM stop_operations WHERE rowid > ?1
             AND session_id = ?2 AND runtime_id = ?3 AND witness IS NOT NULL)",
            )
            .map_err(database_error)?;
        sessions
            .iter()
            .map(
                |&HistoryStopCursor {
                     session,
                     runtime,
                     high_water,
                 }| {
                    let current = self.history_exact(session)?;
                    // An armed Stop can finish and disappear from the active journal
                    // between samples. Stop rows are retained after settlement.
                    let intervening_stop = if current
                        .as_ref()
                        .is_some_and(|record| record.stop_high_water > high_water)
                    {
                        intervening
                            .query_row(
                                params![high_water, session.to_string(), runtime.to_string()],
                                |row| row.get(0),
                            )
                            .map_err(database_error)?
                    } else {
                        false
                    };
                    Ok((current, intervening_stop))
                },
            )
            .collect()
    }

    pub(crate) fn managed_history_exact(
        &self,
        session_id: Uuid,
        runtime_id: Uuid,
    ) -> CatalogResult<Option<HistoryRecord>> {
        // @invariant: Check both identities in one snapshot to reject collisions.
        let snapshot = self
            .connection
            .unchecked_transaction()
            .map_err(database_error)?;
        let conflicts: bool = snapshot
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_attempts WHERE id = ?2 AND session_id <> ?1)
                     OR EXISTS(SELECT 1 FROM legacy_history WHERE session_id = ?1 OR runtime_id = ?2)
                     OR EXISTS(SELECT 1 FROM diagnostic_creates WHERE session_id = ?1 OR runtime_id = ?2)",
                params![session_id.to_string(), runtime_id.to_string()],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if conflicts {
            return Ok(None);
        }
        self.history_exact(session_id)
    }

    pub(crate) fn history(&self, cursor: Option<&str>) -> CatalogResult<HistoryPage> {
        let after = match cursor {
            None => String::new(),
            Some(value) => {
                let id = Uuid::try_parse(value).map_err(|_| ProductIssue::InvalidRequest)?;
                if value.len() != 32 || id.simple().to_string() != value || id.is_nil() {
                    return Err(ProductIssue::InvalidRequest);
                }
                id.to_string()
            }
        };
        let mut statement = self
            .connection
            .prepare(&Self::history_query(">"))
            .map_err(database_error)?;
        let mut records = statement
            .query(params![after, HISTORY_PAGE_LIMIT as i64 + 1])
            .map_err(database_error)?;
        let mut rows = Vec::new();
        while let Some(record) = records.next().map_err(database_error)? {
            if rows.len() == HISTORY_PAGE_LIMIT {
                let last: &HistoryRecord = rows.last().expect("nonempty history page");
                return Ok(HistoryPage {
                    next_cursor: Some(last.row.session_id.simple().to_string()),
                    rows,
                });
            }
            rows.push(self.history_record(record).map_err(database_error)?);
        }
        Ok(HistoryPage {
            rows,
            next_cursor: None,
        })
    }

    fn history_record(&self, record: &rusqlite::Row<'_>) -> rusqlite::Result<HistoryRecord> {
        let optional_id = |index| {
            record
                .get::<_, Option<String>>(index)?
                .map(|value| Uuid::try_parse(&value).map_err(|error| invalid(index, error)))
                .transpose()
        };
        let session_id = uuid(record, 0)?;
        let runtime_id = optional_id(1)?;
        let workspace_id = optional_id(2)?.filter(|id| !id.is_nil());
        let display_name = safe_history_text(record.get(4)?);
        let mut row = SessionHistoryRow {
            session_id,
            runtime_id,
            workspace_id,
            display_name,
            title_revision: record.get(11)?,
            can_stop: false,
            stop_operation: None,
            workspace_label: None,
            provider: None,
            operation_id: None,
            origin: HistoryOrigin::Managed,
            observation: HistoryObservation::Unavailable,
            source_id: None,
            original_owner: None,
        };
        if session_id.is_nil() || runtime_id.is_some_and(|id| id.is_nil()) {
            return Err(invalid(0, io::Error::other("invalid history identity")));
        }
        let (operation, legacy) = if let Some(proof) = record.get::<_, Option<String>>(8)? {
            let proof: LegacyHistoryProof =
                serde_json::from_str(&proof).map_err(|error| invalid(8, error))?;
            row.workspace_label = safe_history_text(record.get(6)?);
            row.provider = record
                .get::<_, Option<String>>(7)?
                .map(|value| serde_json::from_str(&value).map_err(|error| invalid(7, error)))
                .transpose()?;
            let proof_runtime = match &proof {
                LegacyHistoryProof::Local { terminal, .. } => {
                    row.origin = HistoryOrigin::LegacyManaged;
                    terminal.runtime_id
                }
                LegacyHistoryProof::W1 {
                    source_id,
                    attempt,
                    terminal,
                    ..
                } => {
                    row.source_id = Some(*source_id);
                    if attempt.session_id != session_id || terminal.runtime_id != attempt.runtime_id
                    {
                        return Err(invalid(8, io::Error::other("invalid W1 history identity")));
                    }
                    row.origin = HistoryOrigin::EnrolledW1;
                    row.operation_id = Some(attempt.operation_id);
                    terminal.runtime_id
                }
            };
            let expected_origin = match row.origin {
                HistoryOrigin::LegacyManaged => "legacy_managed",
                HistoryOrigin::EnrolledW1 => "enrolled_w1",
                HistoryOrigin::Managed => unreachable!(),
            };
            if Some(proof_runtime) != runtime_id || record.get::<_, String>(10)? != expected_origin
            {
                return Err(invalid(
                    8,
                    io::Error::other("invalid legacy history identity"),
                ));
            }
            if record.get::<_, Option<i64>>(9)?.is_some() {
                row.observation = HistoryObservation::ConfirmedExited;
            }
            (None, Some(proof))
        } else {
            row.workspace_label = record
                .get::<_, Option<String>>(3)?
                .as_deref()
                .and_then(history_workspace_label);
            let operation = match runtime_id {
                Some(id) => self
                    .connection
                    .query_row(
                        &format!("{OPERATION_QUERY} WHERE a.id = ?1 AND s.id = ?2"),
                        params![id.to_string(), session_id.to_string()],
                        read_operation,
                    )
                    .optional()?,
                None => None,
            };
            if let Some(operation) = &operation {
                row.provider = Some(operation.profile);
                if let Some(attempt) = operation.launched_identity() {
                    row.operation_id = Some(attempt.operation_id);
                    if let Some(exit) = record.get::<_, Option<String>>(5)? {
                        let exit: ConfirmedExit =
                            serde_json::from_str(&exit).map_err(|error| invalid(5, error))?;
                        if exit.attempt != attempt || exit.observed_at == 0 {
                            return Err(invalid(5, io::Error::other("exit identity changed")));
                        }
                        row.observation = HistoryObservation::ConfirmedExited;
                    } else if matches!(&operation.stage, OperationStage::Finished(StoredOutcome::Launched { outcome, .. }) if outcome.runtime.exited)
                    {
                        row.observation = HistoryObservation::ConfirmedExited;
                    }
                }
            }
            (operation, None)
        };
        let mut history = HistoryRecord {
            row,
            operation,
            legacy,
            stop: None,
            stop_high_water: record.get(12)?,
        };
        if let Some(runtime_id) = runtime_id
            && let Some(stop) = self.connection.query_row(
                "SELECT mutation_id, session_id, runtime_id, witness, disposition FROM stop_operations
                 WHERE runtime_id = ?1 AND session_id = ?2 AND disposition IN ('armed', 'settled', 'witnessed', 'stopped')",
                params![runtime_id.to_string(), session_id.to_string()], read_stop,
            ).optional()?
        {
            if !stop.witness.as_ref().is_some_and(|witness| {
                !stop.operation.mutation_id.is_nil() && history.matches_stop(stop.operation, witness)
            }) {
                return Err(invalid(1, io::Error::other("Stop witness changed")));
            }
            let status = if stop.disposition == StopDisposition::Stopped {
                history.row.observation = HistoryObservation::ConfirmedExited;
                HistoryStopStatus::Stopped
            } else {
                HistoryStopStatus::Unconfirmed
            };
            history.row.stop_operation = Some(HistoryStop { operation: stop.operation, status });
            history.stop = Some(stop);
        }
        Ok(history)
    }

    pub(crate) fn confirm_history_exit(
        &mut self,
        attempt: AttemptIdentity,
        observed_at: u64,
    ) -> CatalogResult<bool> {
        if observed_at == 0 {
            return Ok(false);
        }
        let tx = self.begin_history_write()?;
        let current = tx
            .query_row(
                &format!("{OPERATION_QUERY} WHERE o.key = ?1"),
                [attempt.key.to_string()],
                read_operation,
            )
            .optional()
            .map_err(database_error)?;
        if current
            .and_then(|operation| operation.launched_identity())
            .as_ref()
            != Some(&attempt)
        {
            return Ok(false);
        }
        let id = attempt.runtime_id;
        let changed = tx.execute(
            "UPDATE runtime_attempts SET confirmed_exit = COALESCE(confirmed_exit, ?1) WHERE id = ?2",
            params![json(&ConfirmedExit { attempt, observed_at })?, id.to_string()],
        ).map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        Ok(changed == 1)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn enrolled_w1_count(&self, source: &W1Source) -> CatalogResult<usize> {
        let saved = self
            .connection
            .query_row(
                "SELECT proof FROM legacy_history WHERE origin = 'enrolled_w1' LIMIT 1",
                [],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(database_error)?;
        let Some(saved) = saved else {
            return Ok(0);
        };
        let proof = serde_json::from_str::<LegacyHistoryProof>(&saved)
            .map_err(|_| ProductIssue::CatalogUnavailable)?;
        if !matches!(proof, LegacyHistoryProof::W1 { source: stored, .. } if stored.as_ref() == source)
        {
            return Err(ProductIssue::CreateConflict);
        }
        let count: i64 = self
            .connection
            .query_row(
                "SELECT COUNT(*) FROM legacy_history WHERE origin = 'enrolled_w1'",
                [],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        usize::try_from(count).map_err(|_| ProductIssue::CatalogUnavailable)
    }

    pub(crate) fn retain_history(
        &mut self,
        rows: Vec<(SessionHistoryRow, LegacyHistoryProof)>,
    ) -> CatalogResult<usize> {
        self.retain_history_checked(rows, |_| Ok(()))
            .map(|(accepted, ())| accepted)
    }

    fn retain_history_checked<T>(
        &mut self,
        rows: Vec<(SessionHistoryRow, LegacyHistoryProof)>,
        before_commit: impl FnOnce(&Self) -> CatalogResult<T>,
    ) -> CatalogResult<(usize, T)> {
        #[cfg(all(test, target_os = "macos"))]
        let pause = self.enrollment_before_commit.take();
        let tx = self.begin_history_write()?;
        let existing_source: Option<String> = tx
            .query_row(
                "SELECT proof FROM legacy_history WHERE origin = 'enrolled_w1' LIMIT 1",
                [],
                |row| row.get(0),
            )
            .optional()
            .map_err(database_error)?;
        let existing_source = existing_source
            .map(|value| {
                serde_json::from_str::<LegacyHistoryProof>(&value)
                    .map_err(|_| ProductIssue::CatalogUnavailable)
            })
            .transpose()?;
        let source_id = match &existing_source {
            Some(LegacyHistoryProof::W1 { source_id, .. }) => *source_id,
            _ => Uuid::new_v4(),
        };
        let mut accepted = 0;
        for (row, mut proof) in rows {
            let runtime = row
                .runtime_id
                .ok_or(ProductIssue::InvalidRequest)?
                .to_string();
            let session = row.session_id.to_string();
            let origin = match &mut proof {
                LegacyHistoryProof::Local { .. } => "legacy_managed",
                LegacyHistoryProof::W1 {
                    source,
                    source_id: id,
                    ..
                } => {
                    if let Some(LegacyHistoryProof::W1 {
                        source: existing, ..
                    }) = &existing_source
                        && source != existing
                    {
                        return Err(ProductIssue::CreateConflict);
                    }
                    *id = source_id;
                    "enrolled_w1"
                }
            };
            if tx
                .query_row(
                    "SELECT 1 FROM sessions WHERE id = ?1
                 UNION ALL SELECT 1 FROM runtime_attempts WHERE id = ?2
                 UNION ALL SELECT 1 FROM diagnostic_creates WHERE session_id = ?1 OR runtime_id = ?2",
                    params![session, runtime],
                    |_| Ok(()),
                )
                .optional()
                .map_err(database_error)?
                .is_some()
            {
                continue;
            }
            let saved = tx
                .query_row(
                    "SELECT proof FROM legacy_history WHERE session_id = ?1 OR runtime_id = ?2",
                    params![session, runtime],
                    |row| row.get::<_, String>(0),
                )
                .optional()
                .map_err(database_error)?;
            if let Some(saved) = saved {
                if saved == json(&proof)? {
                    accepted += 1;
                }
                continue;
            }
            tx.execute(
                "INSERT INTO legacy_history (session_id, runtime_id, workspace_id, workspace_label, profile, origin, proof)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
                params![session, runtime, row.workspace_id.map(|id| id.to_string()), row.workspace_label,
                    row.provider.map(|profile| json(&profile)).transpose()?, origin, json(&proof)?],
            ).map_err(database_error)?;
            accepted += 1;
        }
        #[cfg(all(test, target_os = "macos"))]
        if let Some((entered, release)) = pause {
            let _ = entered.send(());
            if !matches!(release.blocking_recv(), Ok(true)) {
                return Err(ProductIssue::PendingUnavailable);
            }
        }
        let proof = before_commit(self)?;
        // SQLite owns the rollback journal until this transaction ends.
        self.validate_file_identities()?;
        tx.commit().map_err(database_error)?;
        Ok((accepted, proof))
    }

    pub(crate) fn stamp_legacy_history(
        &mut self,
        id: Uuid,
        old: &LegacyHistoryProof,
        stamped: &LegacyHistoryProof,
    ) -> CatalogResult<bool> {
        let tx = self.begin_history_write()?;
        let changed = tx.execute(
            "UPDATE legacy_history SET proof = ?1
             WHERE session_id = ?2 AND proof IN (?3, ?1) AND origin = 'legacy_managed' AND confirmed_exit IS NULL",
            params![json(stamped)?, id.to_string(), json(old)?],
        ).map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        Ok(changed == 1)
    }

    pub(crate) fn confirm_legacy_exit(
        &mut self,
        id: Uuid,
        proof: &LegacyHistoryProof,
        now: u64,
    ) -> CatalogResult<bool> {
        let now = i64::try_from(now).map_err(|_| ProductIssue::CatalogUnavailable)?;
        let tx = self.begin_history_write()?;
        let changed = tx
            .execute(
                "UPDATE legacy_history SET confirmed_exit = COALESCE(confirmed_exit, ?1)
             WHERE session_id = ?2 AND proof = ?3",
                params![now, id.to_string(), json(proof)?],
            )
            .map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        Ok(changed == 1)
    }

    fn begin_history_write(&self) -> CatalogResult<Transaction<'_>> {
        if catalog_header(&self.connection)?[18..20] != [1, 1] {
            return Err(ProductIssue::CatalogUnsupported);
        }
        let tx = Transaction::new_unchecked(&self.connection, TransactionBehavior::Immediate)
            .map_err(database_error)?;
        validate_read_only_catalog(&tx, SCHEMA_VERSION, self.provision_id)?;
        Ok(tx)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn w1_history_target(
        &self,
        session_id: Uuid,
        runtime_id: Uuid,
    ) -> CatalogResult<Option<LegacyHistoryProof>> {
        let proof = self
            .connection
            .query_row(
                "SELECT proof FROM legacy_history WHERE session_id = ?1 AND runtime_id = ?2
             AND origin = 'enrolled_w1' AND confirmed_exit IS NULL",
                params![session_id.to_string(), runtime_id.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(database_error)?;
        let Some(proof) = proof else {
            return Ok(None);
        };
        let proof: LegacyHistoryProof =
            serde_json::from_str(&proof).map_err(|_| ProductIssue::CatalogUnavailable)?;
        if !matches!(&proof, LegacyHistoryProof::W1 { source_id, attempt, terminal, .. }
            if !source_id.is_nil() && attempt.session_id == session_id && attempt.runtime_id == runtime_id
                && terminal.runtime_id == runtime_id)
        {
            return Err(ProductIssue::CatalogUnavailable);
        }
        Ok(Some(proof))
    }

    fn validate_files(&self) -> CatalogResult<()> {
        require_no_sidecars(&self.lock.dir)?;
        self.validate_file_identities()?;
        catalog_header(&self.connection).map(drop)
    }

    fn validate_file_identities(&self) -> CatalogResult<()> {
        self.lock.validate()?;
        self.files.verify_file_identities(&self.lock.dir)?;
        if self.files.provision_id(&self.lock.dir)? != self.provision_id {
            return Err(ProductIssue::CatalogUnsafe);
        }
        Ok(())
    }

    fn handle(
        &mut self,
        request: ProductRequest,
        profiles: &ServiceProfiles,
        cancelled: impl Fn() -> bool,
    ) -> CatalogResult<ProductResponse> {
        match request {
            ProductRequest::CatalogReadiness {} => {
                let (mut db, _) = self.files.read_only(&self.lock.dir)?;
                let snapshot = db.transaction().map_err(database_error)?;
                validate_read_only_catalog(&snapshot, SCHEMA_VERSION, self.provision_id)?;
                snapshot.commit().map_err(database_error)?;
                Ok(ProductResponse::Ready {})
            }
            ProductRequest::RegisterWorkspace { locator } => {
                let identity = resolve_workspace(Path::new(&locator))?;
                self.validate_files()?;
                if cancelled() {
                    return Err(ProductIssue::WorkspaceCheckTimedOut);
                }
                let workspace = self.register(locator, identity)?;
                Ok(ProductResponse::WorkspaceRegistered { workspace })
            }
            ProductRequest::WorkspaceReadiness {
                workspace_id,
                profile,
            } => {
                self.preflight(workspace_id, profile, profiles)?;
                Ok(ProductResponse::Ready {})
            }
            ProductRequest::DesktopSession { .. }
            | ProductRequest::CreateManaged { .. }
            | ProductRequest::CreateStatus { .. } => Err(ProductIssue::InvalidRequest),
        }
    }
}

type Job = Box<dyn FnOnce(&mut CatalogResult<Catalog>, &ServiceProfiles) + Send>;

#[cfg(any(test, debug_assertions))]
fn open_fixture_with_wait(
    dir: &Path,
    budget: Duration,
    mut on_contention: impl FnMut(),
) -> CatalogResult<Catalog> {
    let deadline = Instant::now() + budget;
    loop {
        let result = Catalog::open(dir);
        if !matches!(result, Err(ProductIssue::CatalogBusy)) {
            return result;
        }
        on_contention();
        let remaining = deadline.saturating_duration_since(Instant::now());
        if !remaining.is_zero() {
            std::thread::sleep(remaining.min(Duration::from_millis(5)));
        }
        if Instant::now() >= deadline {
            return result;
        }
    }
}

#[cfg(any(test, debug_assertions))]
pub(super) type FixtureBusyObserver = (PathBuf, mpsc::Sender<()>);

#[derive(Clone)]
pub(crate) struct CatalogLane {
    jobs: mpsc::Sender<Job>,
}

#[cfg(any(target_os = "macos", test))]
pub(super) enum WifiPeerStore {
    #[cfg(target_os = "macos")]
    Installed(CatalogLane),
    #[cfg(test)]
    Memory(std::sync::Mutex<Connection>),
}

#[cfg(any(target_os = "macos", test))]
impl WifiPeerStore {
    #[cfg(test)]
    pub(super) fn memory() -> Self {
        let mut db = Connection::open_in_memory().unwrap();
        let tx = db.transaction().unwrap();
        migrate_to_v6(&tx).unwrap();
        tx.commit().unwrap();
        Self::Memory(std::sync::Mutex::new(db))
    }

    pub(super) async fn run<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Connection, &dyn Fn() -> bool) -> CatalogResult<T> + Send + 'static,
    ) -> CatalogResult<T> {
        match self {
            #[cfg(target_os = "macos")]
            Self::Installed(lane) => {
                lane.submit(None, move |catalog, _, reply| {
                    action(&mut catalog.connection, &|| reply.is_closed())
                })
                .await
            }
            #[cfg(test)]
            Self::Memory(db) => action(&mut db.lock().unwrap(), &|| false),
        }
    }
}

#[cfg(any(target_os = "macos", test))]
pub(super) mod wifi_peers {
    use super::*;

    pub(crate) fn active(db: &Connection) -> CatalogResult<Option<Uuid>> {
        db.query_row(
            "SELECT device_id FROM wifi_peers WHERE revoked = 0",
            [],
            |row| uuid(row, 0),
        )
        .optional()
        .map_err(database_error)
    }

    pub(crate) fn record(db: &Connection, key: &[u8; 32]) -> CatalogResult<Option<bool>> {
        db.query_row(
            "SELECT revoked FROM wifi_peers WHERE public_key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
        .map_err(database_error)
    }

    pub(crate) fn touch(db: &Connection, key: &[u8; 32]) -> CatalogResult<bool> {
        db.execute(
            "UPDATE wifi_peers SET last_seen_at = unixepoch() WHERE public_key = ?1 AND revoked = 0",
            [key],
        )
        .map(|count| count == 1)
        .map_err(database_error)
    }

    pub(crate) fn approve(db: &Transaction<'_>, key: &[u8; 32]) -> CatalogResult<bool> {
        if record(db, key)? == Some(true) {
            return Ok(false);
        }
        db.execute(
            "UPDATE wifi_peers SET revoked = 1 WHERE revoked = 0 AND public_key != ?1",
            [key],
        )
        .map_err(database_error)?;
        db.execute(
            "INSERT INTO wifi_peers (public_key, device_id, revoked, created_at, last_seen_at)
             VALUES (?1, ?2, 0, unixepoch(), unixepoch())
             ON CONFLICT (public_key) DO UPDATE SET last_seen_at = excluded.last_seen_at",
            params![key, Uuid::new_v4().to_string()],
        )
        .map_err(database_error)?;
        Ok(true)
    }

    pub(crate) fn revoke(db: &Transaction<'_>, id: Uuid) -> CatalogResult<Option<[u8; 32]>> {
        let key = db.query_row(
            "UPDATE wifi_peers SET revoked = 1 WHERE revoked = 0 AND device_id = ?1 RETURNING public_key",
            [id.to_string()],
            |row| row.get::<_, Vec<u8>>(0),
        )
        .optional()
        .map_err(database_error)?;
        key.map(|bytes| bytes.try_into().map_err(|_| ProductIssue::CatalogUnsafe))
            .transpose()
    }

    pub(crate) fn transaction(db: &mut Connection) -> CatalogResult<Transaction<'_>> {
        db.transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)
    }

    pub(crate) fn commit(tx: Transaction<'_>) -> CatalogResult<()> {
        tx.commit().map_err(database_error)
    }
}

// Only the initial arm creates this token. Losing it before spawn is affirmative
// evidence that this exact operation never dispatched.
pub(crate) struct StopDispatch(Option<StopSettlement>);

pub(crate) struct StopSettlement {
    lane: CatalogLane,
    admitted: StopGuard,
    runtime: tokio::runtime::Handle,
    operation: StopIdentity,
    witness: StopWitness,
    prior: StopDisposition,
}

impl StopDispatch {
    pub(crate) fn dispatched(mut self) -> StopSettlement {
        self.0.take().expect("unconsumed Stop dispatch")
    }

    pub(crate) async fn abandon(mut self) -> CatalogResult<bool> {
        self.0
            .take()
            .expect("unconsumed Stop dispatch")
            .wait_for_settlement(StopDisposition::Refused)
            .await
    }
}

impl Drop for StopDispatch {
    fn drop(&mut self) {
        if let Some(abandoned) = self.0.take() {
            drop(abandoned.settle(StopDisposition::Refused));
        }
    }
}

impl StopSettlement {
    pub(crate) async fn wait_for_settlement(
        self,
        disposition: StopDisposition,
    ) -> CatalogResult<bool> {
        match tokio::time::timeout(PRODUCT_TIMEOUT, self.settle(disposition)).await {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(ProductIssue::CatalogUnavailable),
            Err(_) => Err(ProductIssue::WorkspaceCheckTimedOut),
        }
    }

    fn settle(self, disposition: StopDisposition) -> oneshot::Receiver<CatalogResult<bool>> {
        let (reply, response) = oneshot::channel();
        let Self {
            lane,
            admitted,
            runtime,
            operation,
            witness,
            prior,
        } = self;
        runtime.spawn(async move {
            // The caller can time out while the classified reply or non-dispatch
            // proof is still being persisted. Keep Repair fenced through retries.
            let result = loop {
                let (finished, attempt) = oneshot::channel();
                let witness = witness.clone();
                let guard = admitted.clone();
                let job: Job = Box::new(move |slot, _| {
                    let result = CatalogLane::with_catalog(slot, |catalog| {
                        catalog.advance_stop(operation, &witness, prior, disposition)
                    });
                    drop(guard);
                    let _ = finished.send(result);
                });
                if lane.jobs.send(job).await.is_err() {
                    break Err(ProductIssue::CatalogUnavailable);
                }
                match attempt.await {
                    Ok(Err(ProductIssue::CatalogBusy)) => {
                        tokio::time::sleep(Duration::from_millis(25)).await;
                    }
                    Ok(result) => break result,
                    Err(_) => break Err(ProductIssue::CatalogUnavailable),
                }
            };
            drop(admitted);
            let _ = reply.send(result);
        });
        response
    }
}

impl CatalogLane {
    #[cfg(all(test, target_os = "macos"))]
    pub(super) async fn pause_enrollment_commit_fixture(
        &self,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<bool>) {
        let (entered, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        self.run(move |catalog, _| {
            catalog.enrollment_before_commit = Some((entered, held));
            Ok(())
        })
        .await
        .unwrap();
        (running, release)
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) async fn pause_stop_arm_fixture(
        &self,
        after_commit: bool,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        self.run(move |catalog, _| {
            if after_commit {
                catalog.stop_after_arm_commit = Some((entered, held));
            } else {
                catalog.stop_before_arm_commit = Some((entered, held));
            }
            Ok(())
        })
        .await
        .unwrap();
        (running, release)
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) async fn pause_stop_commit_fixture(
        &self,
    ) -> (oneshot::Receiver<()>, oneshot::Sender<bool>) {
        let (entered, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        self.run(move |catalog, _| {
            catalog.stop_before_commit = Some((entered, held));
            Ok(())
        })
        .await
        .unwrap();
        (running, release)
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) async fn hold_stop_worker_fixture(&self, spare_slots: usize) -> oneshot::Sender<()> {
        let (entered, running) = oneshot::channel();
        let (release, held) = oneshot::channel();
        assert!(
            self.jobs
                .try_send(Box::new(move |_, _| {
                    let _ = entered.send(());
                    let _ = held.blocking_recv();
                }))
                .is_ok()
        );
        tokio::time::timeout(crate::IO_TIMEOUT, running)
            .await
            .expect("catalog fixture did not occupy the writer")
            .unwrap();
        for _ in 0..self.jobs.max_capacity() - spare_slots {
            assert!(self.jobs.try_send(Box::new(|_, _| {})).is_ok());
        }
        release
    }

    #[cfg(all(test, target_os = "macos"))]
    pub(super) fn fixture_queue_full(&self) -> bool {
        self.jobs.capacity() == 0
    }

    pub(crate) fn start(
        directory: impl FnOnce() -> AnyResult<PathBuf> + Send + 'static,
        profiles: ServiceProfiles,
    ) -> Self {
        Self::start_with(directory, profiles, Catalog::open, || {})
    }

    #[cfg(any(test, debug_assertions))]
    pub(super) async fn start_fixture(
        directory: impl FnOnce() -> AnyResult<PathBuf> + Send + 'static,
        profiles: ServiceProfiles,
        mut busy: Option<FixtureBusyObserver>,
    ) -> AnyResult<Self> {
        let (started, startup) = oneshot::channel();
        let lane = Self::start_with(
            directory,
            profiles,
            move |dir| {
                open_fixture_with_wait(dir, Duration::from_secs(1), || {
                    if busy.as_ref().is_some_and(|(path, _)| path == dir)
                        && let Some((_, observed)) = busy.take()
                    {
                        let _ = observed.try_send(());
                    }
                })
            },
            move || {
                let _ = started.send(());
            },
        );
        tokio::time::timeout(Duration::from_secs(2), startup)
            .await
            .context("fixture catalog worker startup timed out")?
            .context("fixture catalog worker stopped during startup")?;
        Ok(lane)
    }

    fn start_with(
        directory: impl FnOnce() -> AnyResult<PathBuf> + Send + 'static,
        profiles: ServiceProfiles,
        open: impl FnOnce(&Path) -> CatalogResult<Catalog> + Send + 'static,
        on_started: impl FnOnce() + Send + 'static,
    ) -> Self {
        let (jobs, mut queue) = mpsc::channel::<Job>(4);
        if let Err(error) = std::thread::Builder::new()
            .name("host-catalog".into())
            .spawn(move || {
                let mut catalog = directory()
                    .map_err(|error| {
                        eprintln!("local catalog configuration: {error:#}");
                        ProductIssue::CatalogUnsafe
                    })
                    .and_then(|directory| open(&directory));
                match &catalog {
                    Ok(catalog) => eprintln!(
                        "local catalog ready (SQLite {}, schema {}, DELETE, EXTRA, foreign keys on, fullfsync {}, busy timeout {} ms, device {}, owner {})",
                        rusqlite::version(), SCHEMA_VERSION, cfg!(target_os = "macos"),
                        BUSY_TIMEOUT_MS, catalog.lock.identity.0, geteuid().as_raw(),
                    ),
                    Err(issue) => eprintln!("local catalog unavailable ({issue:?})"),
                }
                on_started();
                while let Some(job) = queue.blocking_recv() {
                    job(&mut catalog, &profiles);
                }
            })
        {
            eprintln!("local catalog worker unavailable: {error}");
        }
        Self { jobs }
    }

    pub(crate) async fn call(&self, request: ProductRequest) -> ProductResponse {
        self.submit(None, move |catalog, profiles, reply| {
            catalog.handle(request, profiles, || reply.is_closed())
        })
        .await
        .unwrap_or_else(|issue| ProductResponse::Blocked { issue })
    }

    pub(crate) async fn provider_readiness(&self) -> CatalogResult<DesktopSessionResponse> {
        let (reply, response) = oneshot::channel();
        self.enqueue(
            Box::new(move |_, profiles| {
                if !reply.is_closed() {
                    let _ = reply.send(Ok(DesktopSessionResponse::ProviderReadiness {
                        claude_code: profiles.readiness(ProviderProfile::ClaudeCode),
                        codex: profiles.readiness(ProviderProfile::Codex),
                    }));
                }
            }),
            response,
            None,
        )
        .await
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Catalog, &ServiceProfiles) -> CatalogResult<T> + Send + 'static,
    ) -> CatalogResult<T> {
        self.submit(None, move |catalog, profiles, _| action(catalog, profiles))
            .await
    }

    #[cfg(target_os = "macos")]
    pub(crate) async fn run_enrollment<T>(
        &self,
        rows: Vec<(SessionHistoryRow, LegacyHistoryProof)>,
        source: W1Source,
        directory: PathBuf,
        expected: (i32, Vec<Operation>),
        recheck: impl FnOnce(&W1CatalogSnapshot) -> CatalogResult<T> + Send + 'static,
    ) -> CatalogResult<usize> {
        self.submit(None, move |catalog, _, reply| {
            // Own the source snapshot outside the destination transaction so
            // errors in its final checks keep custody through rollback too.
            let source_proof =
                revalidate_w1_enrollment(&directory, &source, expected.0, &expected.1)
                    .map_err(|_| ProductIssue::PendingUnavailable)?;
            let (_, (_peers, count)) = catalog.retain_history_checked(rows, |catalog| {
                let count = catalog.enrolled_w1_count(&source)?;
                let peers = recheck(&source_proof)?;
                source_proof.verify()?;
                if reply.is_closed() {
                    return Err(ProductIssue::WorkspaceCheckTimedOut);
                }
                Ok((peers, count))
            })?;
            Ok(count)
        })
        .await
    }

    pub(crate) async fn persist_stop_reply(
        &self,
        saved: &StopRecord,
        disposition: StopDisposition,
        admitted: &StopGuard,
    ) -> CatalogResult<bool> {
        StopSettlement {
            lane: self.clone(),
            admitted: admitted.clone(),
            runtime: tokio::runtime::Handle::current(),
            operation: saved.operation,
            witness: saved
                .witness
                .clone()
                .ok_or(ProductIssue::CatalogUnavailable)?,
            prior: saved.disposition,
        }
        .wait_for_settlement(disposition)
        .await
    }

    pub(crate) async fn arm_stop(
        &self,
        operation: StopIdentity,
        witness: StopWitness,
        admitted: &StopGuard,
        deadline: AsyncInstant,
    ) -> CatalogResult<Option<StopDispatch>> {
        let deadline = deadline.min(AsyncInstant::now() + PRODUCT_TIMEOUT);
        let lane = self.clone();
        let guard = Arc::downgrade(admitted);
        let runtime = tokio::runtime::Handle::current();
        let dispatch = self
            .submit(Some((admitted, deadline)), move |catalog, _, reply| {
                let cancelled = || reply.is_closed() || AsyncInstant::now() >= deadline;
                let admitted = guard
                    .upgrade()
                    .ok_or(ProductIssue::WorkspaceCheckTimedOut)?;
                let inserted = catalog.record_stop_checked(
                    operation,
                    Some(witness.clone()),
                    StopDisposition::Armed,
                    cancelled,
                )?;
                let dispatch = inserted.then(|| {
                    StopDispatch(Some(StopSettlement {
                        lane,
                        admitted,
                        runtime,
                        operation,
                        witness,
                        prior: StopDisposition::Armed,
                    }))
                });
                if cancelled() {
                    return Err(ProductIssue::WorkspaceCheckTimedOut);
                }
                #[cfg(all(test, target_os = "macos"))]
                if inserted && let Some((entered, release)) = catalog.stop_after_arm_commit.take() {
                    let _ = entered.send(());
                    let _ = release.blocking_recv();
                }
                Ok(dispatch)
            })
            .await?;
        if AsyncInstant::now() >= deadline {
            return Err(ProductIssue::WorkspaceCheckTimedOut);
        }
        Ok(dispatch)
    }

    pub(crate) async fn run_stop<T: Send + 'static>(
        &self,
        admitted: &StopGuard,
        deadline: AsyncInstant,
        action: impl FnOnce(&mut Catalog) -> CatalogResult<T> + Send + 'static,
    ) -> CatalogResult<T> {
        let deadline = deadline.min(AsyncInstant::now() + PRODUCT_TIMEOUT);
        self.submit(Some((admitted, deadline)), move |catalog, _, _| {
            action(catalog)
        })
        .await
    }

    async fn submit<T: Send + 'static>(
        &self,
        stop: Option<(&StopGuard, AsyncInstant)>,
        action: impl FnOnce(
            &mut Catalog,
            &ServiceProfiles,
            &oneshot::Sender<CatalogResult<T>>,
        ) -> CatalogResult<T>
        + Send
        + 'static,
    ) -> CatalogResult<T> {
        let (reply, response) = oneshot::channel();
        let admission_deadline = stop.map(|(_, deadline)| deadline);
        let stop = stop.map(|(admitted, deadline)| (Arc::downgrade(admitted), deadline));
        let job = Box::new(
            move |slot: &mut CatalogResult<Catalog>, profiles: &ServiceProfiles| {
                if reply.is_closed() {
                    return;
                }
                let mut active_stop = None;
                let result = Self::with_catalog(slot, |catalog| {
                    if let Some((admitted, deadline)) = stop {
                        let guard = admitted
                            .upgrade()
                            .filter(|_| !reply.is_closed() && AsyncInstant::now() < deadline)
                            .ok_or(ProductIssue::WorkspaceCheckTimedOut)?;
                        active_stop = Some(guard);
                    }
                    action(catalog, profiles, &reply)
                });
                // @invariant: Keep Repair fenced through transaction verification and catalog quarantine.
                drop(active_stop);
                let _ = reply.send(result);
            },
        );
        self.enqueue(job, response, admission_deadline).await
    }

    fn with_catalog<T>(
        slot: &mut CatalogResult<Catalog>,
        action: impl FnOnce(&mut Catalog) -> CatalogResult<T>,
    ) -> CatalogResult<T> {
        let result = match slot {
            Ok(catalog) => catalog.validate_files().and_then(|()| {
                let result = action(catalog);
                if !catalog.connection.is_autocommit() {
                    return Err(ProductIssue::CatalogUnavailable);
                }
                // Content compatibility can block fresh work while an exact
                // existing journal remains available to status and settlement.
                match result {
                    Ok(_) | Err(ProductIssue::CatalogUnsafe | ProductIssue::CatalogUnsupported) => {
                        catalog.validate_files()?;
                        Ok(result)
                    }
                    Err(issue) => Err(issue),
                }
            }),
            Err(issue) => Err(*issue),
        };
        if let Err(
            issue @ (ProductIssue::CatalogUnsafe
            | ProductIssue::CatalogMissing
            | ProductIssue::CatalogUnsupported
            | ProductIssue::CatalogUnavailable),
        ) = &result
        {
            *slot = Err(*issue);
        }
        result.and_then(|outcome| outcome)
    }

    async fn enqueue<T>(
        &self,
        job: Job,
        response: oneshot::Receiver<CatalogResult<T>>,
        admission_deadline: Option<AsyncInstant>,
    ) -> CatalogResult<T> {
        let deadline = if let Some(deadline) = admission_deadline {
            let permit = timeout_at(deadline, self.jobs.reserve())
                .await
                .map_err(|_| ProductIssue::CatalogBusy)?
                .map_err(|_| ProductIssue::CatalogUnavailable)?;
            if AsyncInstant::now() >= deadline {
                return Err(ProductIssue::CatalogBusy);
            }
            permit.send(job);
            deadline
        } else {
            self.jobs.try_send(job).map_err(|error| match error {
                mpsc::error::TrySendError::Full(_) => ProductIssue::CatalogBusy,
                mpsc::error::TrySendError::Closed(_) => ProductIssue::CatalogUnavailable,
            })?;
            AsyncInstant::now() + PRODUCT_TIMEOUT
        };
        match timeout_at(deadline, response).await {
            Ok(Ok(response)) => response,
            Ok(Err(_)) => Err(ProductIssue::CatalogUnavailable),
            Err(_) => Err(ProductIssue::WorkspaceCheckTimedOut),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    const DIRECT_FIXTURE_BUDGET: Duration = Duration::from_secs(3);

    fn fixture() -> (tempfile::TempDir, PathBuf) {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let dir = temp.path().canonicalize().unwrap().join("catalog");
        provision(&dir).unwrap();
        (temp, dir)
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    fn catalog_snapshot(dir: &Path) -> Vec<(std::ffi::OsString, Vec<u8>)> {
        let mut files: Vec<_> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| {
                let entry = entry.unwrap();
                (entry.file_name(), fs::read(entry.path()).unwrap())
            })
            .collect();
        files.sort();
        files
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    #[test]
    fn w3_unrecorded_installed_catalog_rejects_internal_uuid_mismatch() {
        let (_temp, dir) = fixture();
        let original = installed_catalog_identity(&dir).unwrap();
        assert_eq!(
            validate_unrecorded_installed_catalog(&dir).unwrap(),
            original
        );
        let provision = fs::read(dir.join(RECORD)).unwrap();
        set_catalog_meta_provision_fixture(&dir, Uuid::new_v4()).unwrap();
        assert_eq!(installed_catalog_identity(&dir).unwrap(), original);
        assert_eq!(fs::read(dir.join(RECORD)).unwrap(), provision);
        let before = catalog_snapshot(&dir);
        assert!(validate_unrecorded_installed_catalog(&dir).is_err());
        assert_eq!(catalog_snapshot(&dir), before);
    }

    #[cfg(all(target_os = "macos", debug_assertions))]
    #[test]
    fn w3_unrecorded_installed_catalog_accepts_supported_schema_versions() {
        for version in 3..=SCHEMA_VERSION {
            let temp = tempfile::tempdir_in("/tmp").unwrap();
            let dir = temp.path().canonicalize().unwrap().join("catalog");
            provision_version(&dir, version).unwrap();
            let expected = installed_catalog_identity(&dir).unwrap();
            let before = catalog_snapshot(&dir);
            assert_eq!(
                validate_unrecorded_installed_catalog(&dir).unwrap(),
                expected
            );
            assert_eq!(catalog_snapshot(&dir), before);
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn w3_unrecorded_installed_catalog_pins_w1_enrollment_snapshot() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let dir = temp.path().canonicalize().unwrap().join("catalog");
        provision_version(&dir, 3).unwrap();
        let (identities, provision) = installed_catalog_identity(&dir).unwrap();
        let source = W1Source {
            id: "fixture".into(),
            state: (0, 0),
            catalog: identities.map(|id| (id.device, id.inode)),
            provision,
            helper: (0, 0),
            tmux: PathBuf::new(),
            tmux_binary: (0, 0),
            tmux_socket: (0, 0),
            agent_socket: (0, 0),
            agent_pid: 0,
            agent_birth: 0,
            tmux_birth: 0,
        };
        let (version, operations) = w1_snapshot(&dir, source.catalog, provision, &[]).unwrap();
        assert_eq!(version, 3);
        let proof = revalidate_w1_enrollment(&dir, &source, version, &operations).unwrap();
        let writer = connect(&dir).unwrap();
        let replace_provision = || {
            writer
                .execute(
                    "UPDATE catalog_meta SET provision = ?1",
                    [Uuid::new_v4().to_string()],
                )
                .map_err(database_error)
        };
        assert_eq!(replace_provision(), Err(ProductIssue::CatalogBusy));
        drop(proof);
        drop(Catalog::open(&dir).unwrap());
        assert_eq!(
            installed_catalog_identity(&dir).unwrap(),
            (identities, provision)
        );
        assert_eq!(
            w1_snapshot(&dir, source.catalog, provision, &[]).unwrap(),
            (SCHEMA_VERSION, operations.clone())
        );
        assert!(matches!(
            revalidate_w1_enrollment(&dir, &source, version, &operations),
            Err(ProductIssue::PendingUnavailable)
        ));
        assert!(revalidate_w1_enrollment(&dir, &source, SCHEMA_VERSION, &operations).is_ok());
        assert_eq!(replace_provision(), Ok(1));
        assert!(matches!(
            revalidate_w1_enrollment(&dir, &source, SCHEMA_VERSION, &operations),
            Err(ProductIssue::CatalogUnsafe)
        ));
    }

    #[test]
    fn w1_readiness_persists_workspace_identity_and_checks_database_policy() {
        let (temp, dir) = fixture();
        let path = temp.path().canonicalize().unwrap().join("Project Folder");
        fs::create_dir(&path).unwrap();
        let locator = path.to_str().unwrap().to_owned();
        let mut opened = open_fixture(&dir).unwrap();
        assert_eq!(Catalog::open(&dir).err(), Some(ProductIssue::CatalogBusy));
        let connection = &opened.connection;
        assert_eq!(
            pragma::<i32>(connection, "application_id").unwrap(),
            APPLICATION_ID
        );
        assert_eq!(
            pragma::<i32>(connection, "user_version").unwrap(),
            SCHEMA_VERSION
        );
        assert_eq!(
            pragma::<String>(connection, "journal_mode").unwrap(),
            "delete"
        );
        assert_eq!(pragma::<i32>(connection, "synchronous").unwrap(), 3);
        assert_eq!(pragma::<i32>(connection, "foreign_keys").unwrap(), 1);
        assert_eq!(
            pragma::<u32>(connection, "busy_timeout").unwrap(),
            BUSY_TIMEOUT_MS
        );
        #[cfg(target_os = "macos")]
        assert_eq!(pragma::<i32>(connection, "fullfsync").unwrap(), 1);
        assert_eq!(
            i64::from(rusqlite::version_number()),
            i64::from(rusqlite::ffi::SQLITE_VERSION_NUMBER)
        );
        let identity = resolve_workspace(&path).unwrap();
        let first = opened.register(locator.clone(), identity).unwrap();
        drop(opened);

        let mut owner = Some(open_fixture(&dir).unwrap());
        let mut reopened = open_fixture_with_wait(&dir, DIRECT_FIXTURE_BUDGET, || {
            let held = owner
                .take()
                .expect("catalog was still busy after the test released it");
            release_fixture_owner(held);
        })
        .unwrap();
        assert!(
            owner.is_none(),
            "reopen did not observe real catalog contention"
        );
        let (saved_locator, saved_identity) = reopened.workspace(first.workspace_id).unwrap();
        assert_eq!(saved_locator, locator);
        assert_eq!(saved_identity, resolve_workspace(&path).unwrap());
        assert_eq!(reopened.register(locator, saved_identity).unwrap(), first);
    }

    #[tokio::test]
    async fn w1_readiness_stalled_catalog_reply_is_bounded() {
        let (jobs, mut queue) = mpsc::channel(1);
        let lane = CatalogLane { jobs };
        let request = ProductRequest::WorkspaceReadiness {
            workspace_id: Uuid::new_v4(),
            profile: crate::model::ProviderProfile::Codex,
        };
        let (response, job) = tokio::join!(lane.call(request), queue.recv());
        assert_eq!(
            response,
            ProductResponse::Blocked {
                issue: ProductIssue::WorkspaceCheckTimedOut,
            }
        );
        let mut unavailable = Err(ProductIssue::CatalogBusy);
        job.unwrap()(&mut unavailable, &ServiceProfiles::new(None));
    }

    #[test]
    fn w1_readiness_expired_registration_does_not_write() {
        let (temp, dir) = fixture();
        let mut catalog = open_fixture(&dir).unwrap();
        let (reply, response) = oneshot::channel::<()>();
        drop(response);
        let request = ProductRequest::RegisterWorkspace {
            locator: temp
                .path()
                .canonicalize()
                .unwrap()
                .into_os_string()
                .into_string()
                .unwrap(),
        };
        assert_eq!(
            catalog.handle(request, &ServiceProfiles::new(None), || reply.is_closed()),
            Err(ProductIssue::WorkspaceCheckTimedOut)
        );
        let count: i64 = catalog
            .connection
            .query_row("SELECT COUNT(*) FROM workspaces", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    fn open_fixture(dir: &Path) -> CatalogResult<Catalog> {
        open_fixture_with_wait(dir, DIRECT_FIXTURE_BUDGET, || {})
    }

    fn release_fixture_owner(owner: Catalog) {
        let Catalog {
            connection, lock, ..
        } = owner;
        drop(connection);
        lock.file.unlock().unwrap();
    }

    #[test]
    fn w1_readiness_catalog_fixture_does_not_retry_missing_storage() {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let dir = temp.path().canonicalize().unwrap().join("catalog");
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let lock = dir.join(LOCK);
        drop(
            file_options()
                .write(true)
                .create_new(true)
                .open(&lock)
                .unwrap(),
        );

        let metadata = fs::symlink_metadata(&dir).unwrap();
        assert!(metadata.is_dir());
        assert_eq!(metadata.uid(), geteuid().as_raw());
        assert_eq!(metadata.mode() & 0o7777, 0o700);
        private_file(&fs::symlink_metadata(&lock).unwrap()).unwrap();
        assert!(absent(&dir.join(DB)).unwrap() && absent(&dir.join(RECORD)).unwrap());

        let count = Arc::new(AtomicUsize::new(0));
        let mut contentions = 0;
        let result = {
            let _tap = OpenAttemptScope::install(OpenAttemptTap {
                path: dir.clone(),
                count: Arc::clone(&count),
            });
            open_fixture_with_wait(&dir, DIRECT_FIXTURE_BUDGET, || contentions += 1)
        };
        assert_eq!(result.err(), Some(ProductIssue::CatalogMissing));
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert_eq!(contentions, 0);
        assert!(absent(&dir.join(DB)).unwrap() && absent(&dir.join(RECORD)).unwrap());
    }

    #[tokio::test]
    async fn w1_readiness_production_catalog_lane_opens_once_under_contention() {
        let (temp, dir) = fixture();
        let holder = open_fixture(&dir).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let worker_count = Arc::clone(&count);
        let worker_dir = dir.clone();
        let lane = CatalogLane::start(
            move || {
                OPEN_ATTEMPTS.set(Some(OpenAttemptTap {
                    path: worker_dir.clone(),
                    count: worker_count,
                }));
                Ok(worker_dir)
            },
            ServiceProfiles::new(None),
        );
        let locator = temp
            .path()
            .canonicalize()
            .unwrap()
            .to_str()
            .unwrap()
            .to_owned();
        let register = || ProductRequest::RegisterWorkspace {
            locator: locator.clone(),
        };
        let busy = ProductResponse::Blocked {
            issue: ProductIssue::CatalogBusy,
        };
        assert_eq!(lane.call(register()).await, busy);
        assert_eq!(count.load(Ordering::Relaxed), 1);
        release_fixture_owner(holder);
        assert_eq!(lane.call(register()).await, busy);
        assert_eq!(count.load(Ordering::Relaxed), 1);

        let fixture = CatalogLane::start_fixture(move || Ok(dir), ServiceProfiles::new(None), None)
            .await
            .unwrap();
        assert!(matches!(
            fixture.call(register()).await,
            ProductResponse::WorkspaceRegistered { .. }
        ));
    }

    fn empty_locked_fixture() -> (tempfile::TempDir, PathBuf, CatalogLock) {
        let temp = tempfile::tempdir_in("/tmp").unwrap();
        let dir = temp.path().canonicalize().unwrap().join("catalog");
        DirBuilder::new().mode(0o700).create(&dir).unwrap();
        let owner = CatalogLock::acquire(&dir, true).unwrap();
        (temp, dir, owner)
    }

    #[test]
    fn w1_readiness_catalog_fault_waits_for_fixture_lock_release() {
        let (_temp, dir, owner) = empty_locked_fixture();
        assert_eq!(Catalog::open(&dir).err(), Some(ProductIssue::CatalogBusy));
        let mut observed = false;
        let result = open_fixture_with_wait(&dir, DIRECT_FIXTURE_BUDGET, || {
            assert!(!observed);
            observed = true;
            owner.file.unlock().unwrap();
        });
        assert!(observed);
        assert_eq!(result.err(), Some(ProductIssue::CatalogMissing));
        assert!(!dir.join(DB).exists() && !dir.join(RECORD).exists());

        let (_held_temp, held_dir, _held_owner) = empty_locked_fixture();
        let budget = Duration::from_millis(30);
        let start = Instant::now();
        let mut observed = false;
        let result = open_fixture_with_wait(&held_dir, budget, || observed = true);
        let elapsed = start.elapsed();
        assert!(observed);
        assert!(elapsed >= budget);
        assert!(elapsed < Duration::from_secs(2));
        assert_eq!(result.err(), Some(ProductIssue::CatalogBusy));
        assert_eq!(
            Catalog::open(&held_dir).err(),
            Some(ProductIssue::CatalogBusy)
        );
        assert!(!held_dir.join(DB).exists() && !held_dir.join(RECORD).exists());
    }

    #[test]
    fn w1_readiness_unsafe_missing_and_unsupported_catalogs_preserve_files() {
        let (temp, dir) = fixture();
        let alias = temp.path().join("alias");
        symlink(&dir, &alias).unwrap();
        assert_eq!(
            Catalog::open(&alias).err(),
            Some(ProductIssue::CatalogUnsafe)
        );
        let db = dir.join(DB);
        let metadata = fs::metadata(&db).unwrap();
        assert!(is_private_file(&metadata, metadata.uid()));
        assert!(!is_private_file(&metadata, metadata.uid().wrapping_add(1)));
        let backup = dir.join("backup");
        fs::rename(&db, &backup).unwrap();
        assert_eq!(open_fixture(&dir).err(), Some(ProductIssue::CatalogMissing));
        assert_eq!(provision(&dir), Err(ProductIssue::CatalogUnsafe));
        assert!(!db.exists());
        symlink(&backup, &db).unwrap();
        assert_eq!(open_fixture(&dir).err(), Some(ProductIssue::CatalogUnsafe));
        fs::remove_file(&db).unwrap();
        fs::rename(&backup, &db).unwrap();
        fs::set_permissions(&db, fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(open_fixture(&dir).err(), Some(ProductIssue::CatalogUnsafe));
        fs::set_permissions(&db, fs::Permissions::from_mode(0o600)).unwrap();

        let record = dir.join(RECORD);
        let saved = fs::read(&record).unwrap();
        fs::remove_file(&record).unwrap();
        assert_eq!(open_fixture(&dir).err(), Some(ProductIssue::CatalogMissing));
        let mut file = file_options()
            .create_new(true)
            .write(true)
            .open(&record)
            .unwrap();
        file.write_all(Uuid::new_v4().to_string().as_bytes())
            .unwrap();
        assert_eq!(open_fixture(&dir).err(), Some(ProductIssue::CatalogUnsafe));
        fs::write(&record, saved).unwrap();

        let journal = dir.join(SIDECARS[0]);
        fs::write(&journal, "retain rollback evidence").unwrap();
        let before = fs::read(&db).unwrap();
        assert_eq!(
            open_fixture(&dir).err(),
            Some(ProductIssue::CatalogUnavailable)
        );
        assert_eq!(
            fs::read_to_string(&journal).unwrap(),
            "retain rollback evidence"
        );
        assert_eq!(fs::read(&db).unwrap(), before);
        fs::remove_file(&journal).unwrap();

        let connection = connect(&dir).unwrap();
        connection
            .pragma_update(None, "user_version", SCHEMA_VERSION + 1)
            .unwrap();
        drop(connection);
        let before = fs::read(&db).unwrap();
        assert_eq!(
            open_fixture(&dir).err(),
            Some(ProductIssue::CatalogUnsupported)
        );
        assert_eq!(fs::read(&db).unwrap(), before);
        fs::rename(&db, &backup).unwrap();
        fs::remove_file(&record).unwrap();
        assert_eq!(open_fixture(&dir).err(), Some(ProductIssue::CatalogMissing));
        assert_eq!(provision(&dir), Err(ProductIssue::CatalogUnsafe));
        assert!(!db.exists() && !record.exists());
    }

    #[test]
    fn w1_create_migration_rollback_then_upgrade_preserves_workspace_identity() {
        let (_temp, dir) = fixture();
        let workspace = dir.parent().unwrap();
        let locator = workspace.to_str().unwrap().to_owned();
        let mut opened = open_fixture(&dir).unwrap();
        let original = opened
            .register(locator.clone(), resolve_workspace(workspace).unwrap())
            .unwrap();
        drop(opened);
        let mut reader = connect(&dir).unwrap();
        fixture_downgrade_to_v4(&reader).unwrap();
        reader
            .execute_batch(
                "DROP TABLE legacy_history; DROP TABLE diagnostic_creates; DROP TABLE create_operations;
                DROP TABLE runtime_attempts; DROP TABLE sessions; PRAGMA user_version = 1;",
            )
            .unwrap();
        let before = fs::read(dir.join(DB)).unwrap();
        let snapshot = reader.transaction().unwrap();
        assert_eq!(pragma::<i32>(&snapshot, "user_version").unwrap(), 1);
        assert_eq!(Catalog::open(&dir).err(), Some(ProductIssue::CatalogBusy));
        snapshot.rollback().unwrap();
        assert_eq!(pragma::<i32>(&reader, "user_version").unwrap(), 1);
        assert_eq!(fs::read(dir.join(DB)).unwrap(), before);
        validate_schema(&reader, 1).unwrap();
        drop(reader);
        let reopened = open_fixture(&dir).unwrap();
        assert_eq!(
            reopened.workspace(original.workspace_id).unwrap().0,
            locator
        );
        assert_eq!(
            pragma::<i32>(&reopened.connection, "user_version").unwrap(),
            SCHEMA_VERSION
        );
    }

    #[test]
    fn w1_create_v2_migration_rolls_back_and_preserves_populated_operations() {
        w3_history_migration();
    }

    #[test]
    fn w3_rename_session_catalog_migration() {
        w3_history_migration();
    }

    #[test]
    fn w3_history_migration() {
        let (temp, dir) = fixture();
        let workspace = temp.path().canonicalize().unwrap();
        let locator = workspace.to_str().unwrap().to_owned();
        let identity = resolve_workspace(&workspace).unwrap();
        let mut opened = open_fixture(&dir).unwrap();
        let saved = opened.register(locator.clone(), identity.clone()).unwrap();
        let runtime_id = Uuid::new_v4();
        let session_id = Uuid::new_v4();
        let operation = Operation {
            key: Uuid::new_v4(),
            id: Uuid::new_v4(),
            workspace_id: saved.workspace_id,
            profile: ProviderProfile::Codex,
            session_id,
            runtime_id,
            target: tmux_name(session_id, runtime_id),
            nonce: Uuid::new_v4(),
            generation: ServerGeneration {
                pid: 19,
                start: 31,
                token: Uuid::new_v4(),
            },
            locator: locator.clone(),
            policy: PreparedLaunch {
                policy_version: 1,
                workspace: identity.clone(),
                executable: workspace.join("codex"),
                path: locator.clone(),
                executable_identity: (7, 11),
            },
            stage: OperationStage::Reserved,
        };
        assert!(opened.reserve(&operation).unwrap());
        assert!(opened.mark(operation.key, runtime_id).unwrap());
        let prior_state = format!("{:?}", opened.operation(operation.key).unwrap().unwrap());
        let provision = opened.provision_id;
        let files = (opened.files.db, opened.files.record, opened.lock.identity);
        drop(opened);

        let mut reader = connect(&dir).unwrap();
        fixture_downgrade_to_v4(&reader).unwrap();
        reader
            .execute_batch(
                "DROP TABLE legacy_history; ALTER TABLE sessions DROP COLUMN display_name;
                ALTER TABLE runtime_attempts DROP COLUMN confirmed_exit;
                DROP TABLE diagnostic_creates; PRAGMA user_version = 2;",
            )
            .unwrap();
        validate_schema(&reader, 2).unwrap();
        let prior = fs::read(dir.join(DB)).unwrap();
        let snapshot = reader.transaction().unwrap();
        assert_eq!(pragma::<i32>(&snapshot, "user_version").unwrap(), 2);
        assert_eq!(Catalog::open(&dir).err(), Some(ProductIssue::CatalogBusy));
        snapshot.rollback().unwrap();
        assert_eq!(fs::read(dir.join(DB)).unwrap(), prior);
        validate_schema(&reader, 2).unwrap();
        assert_eq!(pragma::<i32>(&reader, "user_version").unwrap(), 2);
        require_no_sidecars(&dir).unwrap();
        migrate_to_v3(&reader).unwrap();
        validate_schema(&reader, 3).unwrap();
        let prior = fs::read(dir.join(DB)).unwrap();
        let snapshot = reader.transaction().unwrap();
        assert_eq!(pragma::<i32>(&snapshot, "user_version").unwrap(), 3);
        assert_eq!(Catalog::open(&dir).err(), Some(ProductIssue::CatalogBusy));
        snapshot.rollback().unwrap();
        assert_eq!(fs::read(dir.join(DB)).unwrap(), prior);
        migrate_to_v4(&reader).unwrap();
        validate_schema(&reader, 4).unwrap();
        reader
            .execute(
                "UPDATE sessions SET display_name = 'v4 title' WHERE id = ?1",
                [session_id.to_string()],
            )
            .unwrap();
        let legacy_session = Uuid::new_v4();
        let legacy_runtime = Uuid::new_v4();
        let legacy = LegacyHistoryProof::Local {
            generation: operation.generation,
            terminal: TerminalTarget {
                runtime_id: legacy_runtime,
                generation: operation.generation.token,
                session: "$1".into(),
                window: "@1".into(),
                pane: "%1".into(),
                pid: 19,
                process_start: 31,
            },
        };
        reader.execute(
            "INSERT INTO legacy_history (session_id, runtime_id, display_name, origin, proof, confirmed_exit)
             VALUES (?1, ?2, 'v4 legacy title', 'legacy_managed', ?3, 10)",
            params![legacy_session.to_string(), legacy_runtime.to_string(), json(&legacy).unwrap()],
        ).unwrap();
        drop(reader);

        for prior_version in [4, 5] {
            let db = open_fixture(&dir).unwrap();
            assert_eq!(
                pragma::<i32>(&db.connection, "user_version").unwrap(),
                SCHEMA_VERSION
            );
            validate_schema(&db.connection, SCHEMA_VERSION).unwrap();
            assert_eq!(db.provision_id, provision);
            assert_eq!((db.files.db, db.files.record, db.lock.identity), files);
            let page = db.history(None).unwrap();
            assert_eq!(page.rows.len(), 2);
            let row = &page
                .rows
                .iter()
                .find(|record| record.row.session_id == session_id)
                .unwrap()
                .row;
            assert_eq!(
                (row.session_id, row.runtime_id, row.workspace_id),
                (session_id, Some(runtime_id), Some(saved.workspace_id))
            );
            assert_eq!(row.observation, HistoryObservation::Unavailable);
            assert_eq!(row.display_name.as_deref(), Some("v4 title"));
            assert_eq!(row.title_revision, 0);
            assert!(row.operation_id.is_none() && row.stop_operation.is_none() && !row.can_stop);
            assert_eq!(
                db.workspace(saved.workspace_id).unwrap(),
                (locator.clone(), identity.clone())
            );
            assert_eq!(
                format!("{:?}", db.operation(operation.key).unwrap().unwrap()),
                prior_state
            );
            assert_eq!(
                db.marked_targets(operation.generation).unwrap(),
                std::slice::from_ref(&operation.target)
            );
            assert!(db.diagnostic(runtime_id, session_id).unwrap().is_none());
            let legacy_record = db.history_exact(legacy_session).unwrap().unwrap();
            assert_eq!(legacy_record.legacy.as_ref(), Some(&legacy));
            assert_eq!(
                legacy_record.row.display_name.as_deref(),
                Some("v4 legacy title")
            );
            assert_eq!(legacy_record.row.title_revision, 0);
            assert_eq!(
                legacy_record.row.observation,
                HistoryObservation::ConfirmedExited
            );
            if prior_version == 4 {
                // Reopen the populated catalog from the immediately preceding
                // schema as well as the older W1 history migration path.
                drop(db);
                let before_wifi = connect(&dir).unwrap();
                before_wifi
                    .execute_batch("DROP TABLE wifi_peers; PRAGMA user_version = 5;")
                    .unwrap();
                validate_schema(&before_wifi, 5).unwrap();
            }
        }
        let mut db = open_fixture(&dir).unwrap();
        let retained = db.history_exact(legacy_session).unwrap().unwrap();
        for (session_id, runtime_id) in [
            (legacy_session, Uuid::new_v4()),
            (Uuid::new_v4(), legacy_runtime),
        ] {
            let collision = Operation {
                key: Uuid::new_v4(),
                id: Uuid::new_v4(),
                session_id,
                runtime_id,
                target: tmux_name(session_id, runtime_id),
                nonce: Uuid::new_v4(),
                ..operation.clone()
            };
            assert!(!db.reserve(&collision).unwrap());
            assert!(db.operation(collision.key).unwrap().is_none());
            assert!(
                db.operation_for_target(runtime_id, session_id)
                    .unwrap()
                    .is_none()
            );
            let diagnostic = DiagnosticCreate {
                session_id,
                runtime_id,
                target: collision.target,
                nonce: collision.nonce,
                generation: collision.generation,
                pane: None,
            };
            assert!(!db.mark_diagnostic(&diagnostic).unwrap());
            assert!(db.diagnostic(runtime_id, session_id).unwrap().is_none());
        }
        let after = db.history_exact(legacy_session).unwrap().unwrap();
        assert_eq!(after.row, retained.row);
        assert_eq!(after.legacy, retained.legacy);
        let mut expected = vec![session_id, legacy_session];
        for _ in 0..HISTORY_PAGE_LIMIT {
            let session_id = Uuid::new_v4();
            let runtime_id = Uuid::new_v4();
            assert!(
                db.reserve(&Operation {
                    key: Uuid::new_v4(),
                    id: Uuid::new_v4(),
                    nonce: Uuid::new_v4(),
                    session_id,
                    runtime_id,
                    target: tmux_name(session_id, runtime_id),
                    ..operation.clone()
                })
                .unwrap()
            );
            expected.push(session_id);
        }
        let first = db.history(None).unwrap();
        assert_eq!(first.rows.len(), HISTORY_PAGE_LIMIT);
        let cursor = first.next_cursor.as_deref().expect("another page");
        let last = db.history(Some(cursor)).unwrap();
        assert_eq!(last.rows.len(), 2);
        assert!(last.next_cursor.is_none());
        expected.sort_unstable();
        assert_eq!(
            first
                .rows
                .into_iter()
                .chain(last.rows)
                .map(|row| row.row.session_id)
                .collect::<Vec<_>>(),
            expected
        );
        assert!(matches!(
            db.history(Some("x".repeat(33).as_str())),
            Err(ProductIssue::InvalidRequest)
        ));
    }

    #[test]
    fn w1_create_v0_catalog_provision_identity_survives_migration() {
        let (_temp, dir) = fixture();
        let opened = open_fixture(&dir).unwrap();
        let provision = opened.provision_id;
        drop(opened);
        let reader = connect(&dir).unwrap();
        fixture_downgrade_to_v4(&reader).unwrap();
        reader
            .execute_batch(
                "DROP TABLE legacy_history; DROP TABLE diagnostic_creates; DROP TABLE create_operations;
             DROP TABLE runtime_attempts; DROP TABLE sessions; DROP TABLE workspaces;
             PRAGMA user_version = 0;",
            )
            .unwrap();
        validate_schema(&reader, 0).unwrap();
        drop(reader);
        let reopened = open_fixture(&dir).unwrap();
        assert_eq!(reopened.provision_id, provision);
        validate_schema(&reopened.connection, SCHEMA_VERSION).unwrap();
        assert_eq!(
            pragma::<i32>(&reopened.connection, "user_version").unwrap(),
            SCHEMA_VERSION
        );
    }
}
