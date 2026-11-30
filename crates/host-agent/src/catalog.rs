use crate::{
    model::{
        DesktopSessionReply, HistoryObservation, HistoryOrigin, HistoryRow, LaunchOutcome,
        ProductIssue, ProductRequest, ProductResponse, ProviderProfile, StopDisposition,
        StopIdentity, StopOperation, TerminalTarget, WorkspaceDisplay, tmux_name,
    },
    product_launch::{PreparedLaunch, ServiceProfiles, WorkspaceIdentity, resolve_workspace},
};
use anyhow::{Context, Result as AnyResult, ensure};
use nix::{libc, unistd::geteuid};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::{
    fs::{self, DirBuilder, File, OpenOptions},
    io::{self, Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::Duration,
};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

#[cfg(any(test, debug_assertions))]
use std::time::Instant;
#[cfg(test)]
use std::{
    cell::RefCell,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
};

const APPLICATION_ID: i32 = 0x5253_4341;
pub(crate) const SCHEMA_VERSION: i32 = 5;
pub(crate) const HISTORY_LIMIT: usize = 8;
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

const LEGACY_HISTORY_SCHEMA: &str = "CREATE TABLE legacy_history (
    session_id TEXT PRIMARY KEY NOT NULL,
    runtime_id TEXT NOT NULL UNIQUE,
    origin TEXT NOT NULL CHECK (origin IN ('legacy', 'enrolled_w1')),
    profile TEXT,
    workspace_id TEXT,
    workspace_label TEXT,
    display_name TEXT,
    operation_id TEXT,
    confirmed_exit TEXT,
    identity_pin TEXT NOT NULL
) STRICT";

const TITLE_REVISION_COLUMN: &str =
    "title_revision INTEGER NOT NULL DEFAULT 0 CHECK (title_revision BETWEEN 0 AND 4294967295)";
const TITLE_MUTATION_COLUMN: &str = "title_mutation TEXT";
const STOP_SCHEMA: &str = "CREATE TABLE stop_operations (
    mutation_id TEXT PRIMARY KEY NOT NULL,
    session_id TEXT NOT NULL,
    runtime_id TEXT NOT NULL,
    witness TEXT,
    state TEXT NOT NULL CHECK (state IN ('submitted', 'guarded', 'stopped', 'refused', 'still_running', 'already_exited')),
    CHECK (witness IS NOT NULL OR state IN ('refused', 'already_exited'))
) STRICT";
const STOP_UNRESOLVED: &str = "CREATE UNIQUE INDEX stop_unresolved ON stop_operations (runtime_id)
    WHERE state IN ('submitted', 'guarded')";

fn added_column(schema: &str, column: &str) -> String {
    format!(
        "{}, {column}) STRICT",
        schema.strip_suffix(") STRICT").unwrap()
    )
}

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
        let identity = private_directory(dir)?;
        let path = dir.join(LOCK);
        if !initializing {
            private_file(&fs::symlink_metadata(&path).map_err(storage_error)?)?;
        }
        let file = file_options()
            .read(true)
            .write(true)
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
        let db = fs::symlink_metadata(dir.join(DB)).map_err(storage_error)?;
        let record = fs::symlink_metadata(dir.join(RECORD)).map_err(storage_error)?;
        Ok(Self {
            db: private_file(&db)?,
            record: private_file(&record)?,
        })
    }

    fn verify(&self, dir: &Path) -> CatalogResult<()> {
        let current = Self::inspect(dir)?;
        if self.db != current.db || self.record != current.record {
            return Err(ProductIssue::CatalogUnsafe);
        }
        let mut db = file_options()
            .read(true)
            .open(dir.join(DB))
            .map_err(storage_error)?;
        if private_file(&db.metadata().map_err(storage_error)?)? != self.db {
            return Err(ProductIssue::CatalogUnsafe);
        }
        let mut header = [0; 16];
        db.read_exact(&mut header)
            .map_err(|_| ProductIssue::CatalogUnavailable)?;
        if &header != b"SQLite format 3\0" {
            return Err(ProductIssue::CatalogUnavailable);
        }
        Ok(())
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

#[cfg(target_os = "macos")]
pub(crate) fn w1_history_snapshot(
    dir: &Path,
    runtime_ids: &[Uuid],
) -> AnyResult<(([crate::model::LocalFileIdentity; 3], Uuid), Vec<Operation>)> {
    let read = || -> CatalogResult<_> {
        let directory = private_directory(dir)?;
        let files = CatalogFiles::inspect(dir)?;
        files.verify(dir)?;
        let provision = files.provision_id(dir)?;
        let mut connection = Connection::open_with_flags(
            dir.join(DB),
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
        )
        .map_err(database_error)?;
        connection
            .busy_timeout(Duration::from_millis(u64::from(BUSY_TIMEOUT_MS)))
            .map_err(database_error)?;
        connection
            .pragma_update(None, "trusted_schema", false)
            .map_err(database_error)?;
        let snapshot = connection.transaction().map_err(database_error)?;
        if pragma::<i32>(&snapshot, "application_id")? != APPLICATION_ID
            || pragma::<i32>(&snapshot, "user_version")? != 3
            || !pragma::<String>(&snapshot, "journal_mode")?.eq_ignore_ascii_case("delete")
        {
            return Err(ProductIssue::CatalogUnsupported);
        }
        validate_schema(&snapshot, 3)?;
        let stored: String = snapshot
            .query_row(
                "SELECT provision FROM catalog_meta WHERE singleton = 1",
                [],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if Uuid::try_parse(&stored).ok() != Some(provision) {
            return Err(ProductIssue::CatalogUnsafe);
        }
        let mut operations = Vec::new();
        {
            let mut query = snapshot
                .prepare(&format!(
                    "{OPERATION_QUERY} WHERE a.id = ?1 AND o.stage = 'finished'"
                ))
                .map_err(database_error)?;
            for id in runtime_ids {
                if let Some(operation) = query
                    .query_row([id.to_string()], read_operation)
                    .optional()
                    .map_err(database_error)?
                    && operation.exit_evidence().is_some()
                {
                    operations.push(operation);
                }
            }
        }
        snapshot.commit().map_err(database_error)?;
        files.verify(dir)?;
        if private_directory(dir)? != directory || files.provision_id(dir)? != provision {
            return Err(ProductIssue::CatalogUnsafe);
        }
        let identities = [directory, files.db, files.record]
            .map(|(device, inode)| crate::model::LocalFileIdentity { device, inode });
        Ok(((identities, provision), operations))
    };
    read().map_err(|issue| anyhow::anyhow!("W1 catalog snapshot unavailable ({issue:?})"))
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
        files.verify(dir)?;
        let provision = files.provision_id(dir)?;
        let identities = [directory, files.db, files.record]
            .map(|(device, inode)| crate::model::LocalFileIdentity { device, inode });
        Ok((identities, provision))
    };
    inspect().map_err(|issue| anyhow::anyhow!("catalog identity unavailable ({issue:?})"))
}

#[cfg(all(target_os = "macos", debug_assertions))]
pub(crate) fn provision_history_fixture(dir: &Path) -> CatalogResult<()> {
    provision_version(dir, 3)
}

pub(crate) fn provision(dir: &Path) -> CatalogResult<()> {
    provision_version(dir, SCHEMA_VERSION)
}

fn provision_version(dir: &Path, target_version: i32) -> CatalogResult<()> {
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
    migrate_schema(&transaction, 0, target_version)?;
    validate_schema(&transaction, target_version)?;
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
    let mut statement = connection
        .prepare("SELECT name, sql FROM sqlite_schema WHERE name NOT GLOB 'sqlite_*' ORDER BY name")
        .map_err(database_error)?;
    let actual: Vec<(String, String)> = statement
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .map_err(database_error)?
        .collect::<rusqlite::Result<_>>()
        .map_err(database_error)?;
    let mut expected = vec![("catalog_meta", META_SCHEMA)];
    if version >= 1 {
        expected.push(("workspaces", WORKSPACE_SCHEMA));
    }
    let attempts_v4 = added_column(ATTEMPT_SCHEMA, "confirmed_exit TEXT");
    let sessions_v4 = added_column(SESSION_SCHEMA, "display_name TEXT");
    let with_title_revision = |schema: &str| {
        added_column(
            &added_column(schema, TITLE_REVISION_COLUMN),
            TITLE_MUTATION_COLUMN,
        )
    };
    let sessions_v5 = with_title_revision(&sessions_v4);
    let legacy_v5 = with_title_revision(LEGACY_HISTORY_SCHEMA);
    if version >= 2 {
        expected.extend([
            ("create_operations", OPERATION_SCHEMA),
            (
                "runtime_attempts",
                if version >= 4 {
                    &attempts_v4
                } else {
                    ATTEMPT_SCHEMA
                },
            ),
            (
                "sessions",
                if version >= 5 {
                    &sessions_v5
                } else if version >= 4 {
                    &sessions_v4
                } else {
                    SESSION_SCHEMA
                },
            ),
        ]);
    }
    if version >= 4 {
        expected.push((
            "legacy_history",
            if version >= 5 {
                &legacy_v5
            } else {
                LEGACY_HISTORY_SCHEMA
            },
        ));
    }
    if version >= 5 {
        expected.extend([
            ("stop_operations", STOP_SCHEMA),
            ("stop_unresolved", STOP_UNRESOLVED),
        ]);
    }
    if version >= 3 {
        expected.push(("diagnostic_creates", DIAGNOSTIC_SCHEMA));
    }
    expected.sort_unstable_by_key(|(name, _)| *name);
    if !actual
        .iter()
        .map(|(name, sql)| (name.as_str(), sql.as_str()))
        .eq(expected)
    {
        return Err(ProductIssue::CatalogUnsupported);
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
    for schema in [STOP_SCHEMA, STOP_UNRESOLVED] {
        connection.execute_batch(schema).map_err(database_error)?;
    }
    connection
        .pragma_update(None, "user_version", 5)
        .map_err(database_error)
}

fn migrate_schema(connection: &Connection, version: i32, target: i32) -> CatalogResult<()> {
    let migrations = [
        (1, migrate_to_v1 as fn(&Connection) -> CatalogResult<()>),
        (2, migrate_to_v2),
        (3, migrate_to_v3),
        (4, migrate_to_v4),
        (5, migrate_to_v5),
    ];
    for (next, migrate) in migrations {
        if version < next && next <= target {
            migrate(connection)?;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ExitEvidence {
    pub operation: Uuid,
    pub generation: ServerGeneration,
    pub nonce: Uuid,
    pub pane: PaneIdentity,
}

pub(crate) struct HistoryRecord {
    pub row: HistoryRow,
    pub operation: Option<Operation>,
    pub pin: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct StopWitness {
    pub server: ServerGeneration,
    pub server_birth: u64,
    pub target: TerminalTarget,
    pub fence: Option<Uuid>,
    pub history: StopHistoryTarget,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum StopHistoryTarget {
    Managed(ExitEvidence),
    Legacy(String),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum StopState {
    Submitted,
    Guarded,
    Stopped,
    Refused,
    StillRunning,
    AlreadyExited,
}

impl StopState {
    pub fn disposition(self) -> StopDisposition {
        match self {
            Self::Submitted | Self::Guarded => StopDisposition::Unknown,
            Self::Stopped => StopDisposition::Stopped,
            Self::Refused => StopDisposition::Refused,
            Self::StillRunning => StopDisposition::StillRunning,
            Self::AlreadyExited => StopDisposition::AlreadyExited,
        }
    }

    fn as_sql(self) -> &'static str {
        match self {
            Self::Submitted => "submitted",
            Self::Guarded => "guarded",
            Self::Stopped => "stopped",
            Self::Refused => "refused",
            Self::StillRunning => "still_running",
            Self::AlreadyExited => "already_exited",
        }
    }
}

#[derive(Debug)]
pub(crate) struct StopJournal {
    pub identity: StopIdentity,
    pub witness: Option<StopWitness>,
    pub state: StopState,
}

pub(crate) enum StopAdmission {
    Inserted,
    Existing(StopDisposition),
}

pub(crate) fn history_cursor(cursor: Option<String>) -> CatalogResult<Option<Uuid>> {
    cursor
        .map(|value| {
            let id = value
                .strip_prefix("h1:")
                .filter(|text| text.len() == 36)
                .and_then(|text| Uuid::parse_str(text).ok())
                .filter(|id| !id.is_nil() && format!("h1:{id}") == value);
            id.ok_or(ProductIssue::InvalidRequest)
        })
        .transpose()
}

pub(crate) fn history_text(text: Option<String>) -> Option<String> {
    text.filter(|text| {
        !text.trim().is_empty() && text.len() <= 256 && !text.chars().any(char::is_control)
    })
}

fn valid_title(text: &str) -> bool {
    !text.trim().is_empty()
        && text.len() <= 480
        && text.chars().count() <= 120
        && !text.chars().any(char::is_control)
}

fn history_title(text: Option<String>, revision: u32) -> CatalogResult<Option<String>> {
    if revision == 0 {
        return Ok(history_text(text));
    }
    if text
        .as_deref()
        .is_some_and(|text| valid_title(text) && text.trim() == text)
    {
        Ok(text)
    } else {
        Err(ProductIssue::CatalogUnavailable)
    }
}

pub(crate) fn history_workspace(locator: &str) -> Option<String> {
    history_text(
        Path::new(locator)
            .file_name()
            .and_then(|name| name.to_str())
            .map(str::to_owned),
    )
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

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum StoredOutcome {
    Failed(ProductIssue),
    Launched {
        identity: PaneIdentity,
        outcome: Box<LaunchOutcome>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum OperationStage {
    Reserved,
    Marked,
    Finished(StoredOutcome),
}

#[derive(Debug)]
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

impl Operation {
    pub(crate) fn exit_evidence(&self) -> Option<ExitEvidence> {
        let OperationStage::Finished(StoredOutcome::Launched { identity, .. }) = &self.stage else {
            return None;
        };
        Some(ExitEvidence {
            operation: self.id,
            generation: self.generation,
            nonce: self.nonce,
            pane: identity.clone(),
        })
    }
}

struct UuidText(Uuid);

impl rusqlite::types::FromSql for UuidText {
    fn column_result(value: rusqlite::types::ValueRef<'_>) -> rusqlite::types::FromSqlResult<Self> {
        Uuid::parse_str(value.as_str()?)
            .map(Self)
            .map_err(|error| rusqlite::types::FromSqlError::Other(Box::new(error)))
    }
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
}

impl Catalog {
    #[cfg(test)]
    pub(crate) fn connection_for_test(&self) -> &Connection {
        &self.connection
    }

    fn open(dir: &Path) -> CatalogResult<Self> {
        Self::open_version(dir, SCHEMA_VERSION)
    }

    pub(crate) fn open_version(dir: &Path, target_version: i32) -> CatalogResult<Self> {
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
        if !(0..=target_version).contains(&version) {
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
        files.verify(dir)?;
        if version < target_version {
            let transaction = connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(database_error)?;
            validate_schema(&transaction, version)?;
            migrate_schema(&transaction, version, target_version)?;
            validate_schema(&transaction, target_version)?;
            transaction.commit().map_err(database_error)?;
        }
        Ok(Self {
            connection,
            lock,
            files,
            provision_id,
        })
    }

    pub(crate) fn history(&self, cursor: Option<String>) -> CatalogResult<Vec<HistoryRecord>> {
        let after = history_cursor(cursor)?.map_or_else(String::new, |id| id.to_string());
        let mut query = self
            .connection
            .prepare(
                "SELECT id, 0 FROM sessions WHERE id > ?1
             UNION ALL SELECT session_id AS id, 1 FROM legacy_history WHERE session_id > ?1
             ORDER BY id LIMIT ?2",
            )
            .map_err(database_error)?;
        let ids = query
            .query_map(params![after, HISTORY_LIMIT as i64 + 1], |row| {
                Ok((uuid(row, 0)?, row.get::<_, bool>(1)?))
            })
            .map_err(database_error)?;
        let mut history = Vec::new();
        for id in ids {
            let (id, legacy) = id.map_err(database_error)?;
            if history
                .last()
                .is_some_and(|record: &HistoryRecord| record.row.session_id == id)
            {
                return Err(ProductIssue::CatalogUnavailable);
            }
            let mut record = if legacy {
                self.legacy_history(id)?
                    .ok_or(ProductIssue::CatalogUnavailable)?
            } else {
                self.managed_history(id)?
            };
            if let Some(runtime) = record.row.runtime_id {
                record.row.unresolved_stop = self
                    .connection
                    .query_row(
                        "SELECT mutation_id, session_id FROM stop_operations WHERE runtime_id = ?1
                         AND state IN ('submitted', 'guarded')",
                        [runtime.to_string()],
                        |row| Ok((uuid(row, 0)?, uuid(row, 1)?)),
                    )
                    .optional()
                    .map_err(database_error)?
                    .map(|(mutation_id, session_id)| {
                        if session_id != id || mutation_id.is_nil() {
                            return Err(ProductIssue::CatalogUnavailable);
                        }
                        Ok(StopOperation {
                            identity: StopIdentity {
                                session_id,
                                runtime_id: runtime,
                                mutation_id,
                            },
                            disposition: StopDisposition::Unknown,
                        })
                    })
                    .transpose()?;
            }
            history.push(record);
        }
        Ok(history)
    }

    fn managed_history(&self, id: Uuid) -> CatalogResult<HistoryRecord> {
        let (title, workspace, runtime_id, evidence, title_revision) = self
            .connection
            .query_row(
                "SELECT s.display_name, s.workspace_id, a.id, a.confirmed_exit, s.title_revision
             FROM sessions s LEFT JOIN runtime_attempts a ON a.session_id = s.id WHERE s.id = ?1",
                [id.to_string()],
                |row| {
                    Ok((
                        row.get::<_, Option<String>>(0)?,
                        uuid(row, 1)?,
                        row.get::<_, Option<UuidText>>(2)?.map(|id| id.0),
                        row.get::<_, Option<String>>(3)?,
                        row.get::<_, u32>(4)?,
                    ))
                },
            )
            .map_err(database_error)?;
        let operation = match runtime_id {
            Some(runtime) => self.operation_for_target(runtime, id)?,
            None => None,
        };
        let label = self
            .connection
            .query_row(
                "SELECT locator FROM workspaces WHERE id = ?1",
                [workspace.to_string()],
                |row| row.get::<_, String>(0),
            )
            .optional()
            .map_err(database_error)?
            .and_then(|locator| history_workspace(&locator));
        if let Some(text) = evidence.as_deref() {
            let expected = operation
                .as_ref()
                .and_then(Operation::exit_evidence)
                .ok_or(ProductIssue::CatalogUnavailable)?;
            if serde_json::from_str::<ExitEvidence>(text).ok().as_ref() != Some(&expected) {
                return Err(ProductIssue::CatalogUnavailable);
            }
        }
        // @invariant: A settled launch outcome can already contain confirmed exit evidence.
        let exited_at_launch = operation.as_ref().is_some_and(|operation| {
            matches!(&operation.stage,
                OperationStage::Finished(StoredOutcome::Launched { outcome, .. })
                    if outcome.runtime.exited)
        });
        let observation = if evidence.is_some() || exited_at_launch {
            HistoryObservation::ConfirmedExited
        } else {
            HistoryObservation::Unavailable
        };
        Ok(HistoryRecord {
            row: HistoryRow {
                session_id: id,
                runtime_id,
                workspace_id: Some(workspace),
                workspace_label: label,
                display_name: history_title(title, title_revision)?,
                title_revision,
                provider: operation.as_ref().map(|op| op.profile),
                operation_id: operation.as_ref().map(|op| op.id),
                origin: HistoryOrigin::Managed,
                observation,
                original_owner: None,
                can_stop: false,
                unresolved_stop: None,
            },
            operation,
            pin: None,
        })
    }

    pub(crate) fn legacy_history(&self, id: Uuid) -> CatalogResult<Option<HistoryRecord>> {
        self.connection.query_row(
            "SELECT runtime_id, origin, profile, workspace_id, workspace_label, display_name,
                    operation_id, confirmed_exit, identity_pin, title_revision FROM legacy_history WHERE session_id = ?1",
            [id.to_string()],
            |row| {
                let origin = match row.get::<_, String>(1)?.as_str() {
                    "legacy" => HistoryOrigin::Legacy,
                    "enrolled_w1" => HistoryOrigin::EnrolledW1,
                    _ => return Err(invalid(1, io::Error::other("invalid history origin"))),
                };
                let pin: String = row.get(8)?;
                let exit: Option<String> = row.get(7)?;
                let title_revision = row.get(9)?;
                if exit.as_ref().is_some_and(|exit| exit != &pin) {
                    return Err(invalid(7, io::Error::other("legacy exit identity changed")));
                }
                Ok(HistoryRecord {
                    row: HistoryRow {
                        session_id: id, runtime_id: Some(uuid(row, 0)?), origin,
                        provider: row.get::<_, Option<String>>(2)?.map(|_| decode(row, 2)).transpose()?,
                        workspace_id: row.get::<_, Option<UuidText>>(3)?.map(|id| id.0),
                        workspace_label: history_text(row.get(4)?),
                        display_name: history_title(row.get(5)?, title_revision).map_err(|_| {
                            invalid(5, io::Error::other("invalid persisted session title"))
                        })?,
                        title_revision,
                        operation_id: row.get::<_, Option<UuidText>>(6)?.map(|id| id.0),
                        observation: if exit.is_some() { HistoryObservation::ConfirmedExited } else { HistoryObservation::Unavailable },
                        original_owner: None,
                        can_stop: false,
                        unresolved_stop: None,
                    },
                    operation: None,
                    pin: Some(pin),
                })
            },
        ).optional().map_err(database_error)
    }

    pub(crate) fn rename_session(
        &mut self,
        session_id: Uuid,
        mutation_id: Uuid,
        expected_revision: u32,
        display_name: &str,
    ) -> CatalogResult<DesktopSessionReply> {
        if session_id.is_nil() || mutation_id.is_nil() || display_name.chars().any(char::is_control)
        {
            return Err(ProductIssue::InvalidRequest);
        }
        let display_name = display_name.trim();
        if !valid_title(display_name) {
            return Err(ProductIssue::InvalidRequest);
        }
        let session = session_id.to_string();
        let mutation = mutation_id.to_string();
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let mut rows = tx.prepare(
            "SELECT display_name, title_revision, title_mutation, 0 FROM sessions WHERE id = ?1
             UNION ALL SELECT display_name, title_revision, title_mutation, 1 FROM legacy_history WHERE session_id = ?1",
        ).map_err(database_error)?;
        let mut matches = rows.query([&session]).map_err(database_error)?;
        let Some(row) = matches.next().map_err(database_error)? else {
            return Ok(DesktopSessionReply::SessionNotFound {});
        };
        let (saved, revision, last, legacy): (Option<String>, u32, Option<UuidText>, bool) = (
            row.get(0).map_err(database_error)?,
            row.get(1).map_err(database_error)?,
            row.get(2).map_err(database_error)?,
            row.get(3).map_err(database_error)?,
        );
        if matches.next().map_err(database_error)?.is_some()
            || (revision == 0) != last.is_none()
            || last.as_ref().is_some_and(|last| last.0.is_nil())
        {
            return Err(ProductIssue::CatalogUnavailable);
        }
        drop(matches);
        drop(rows);
        let saved = history_title(saved, revision)?;
        let renamed = |title_revision| DesktopSessionReply::Renamed {
            session_id,
            display_name: display_name.to_owned(),
            title_revision,
        };
        if last.is_some_and(|last| last.0 == mutation_id)
            && expected_revision.checked_add(1) == Some(revision)
            && saved.as_deref() == Some(display_name)
        {
            return Ok(renamed(revision));
        }
        let used: bool = tx
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sessions WHERE title_mutation = ?1)
                 OR EXISTS(SELECT 1 FROM legacy_history WHERE title_mutation = ?1)",
                [&mutation],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        let Some(next) = revision
            .checked_add(1)
            .filter(|_| expected_revision == revision && !used)
        else {
            return Ok(DesktopSessionReply::RenameConflict {
                session_id,
                display_name: saved,
                title_revision: revision,
            });
        };
        let sql = if legacy {
            "UPDATE legacy_history SET display_name = ?1, title_revision = ?2, title_mutation = ?3
             WHERE session_id = ?4 AND title_revision = ?5"
        } else {
            "UPDATE sessions SET display_name = ?1, title_revision = ?2, title_mutation = ?3
             WHERE id = ?4 AND title_revision = ?5"
        };
        if tx
            .execute(
                sql,
                params![display_name, next, mutation, session, revision],
            )
            .map_err(database_error)?
            != 1
        {
            return Err(ProductIssue::CatalogUnavailable);
        }
        tx.commit().map_err(database_error)?;
        Ok(renamed(next))
    }

    pub(crate) fn stop_operation(&self, mutation_id: Uuid) -> CatalogResult<Option<StopJournal>> {
        Self::read_stop(&self.connection, mutation_id)
    }

    pub(crate) fn stop_pending(&self, runtime_id: Uuid) -> CatalogResult<bool> {
        Self::has_pending_stop(&self.connection, runtime_id)
    }

    fn has_pending_stop(connection: &Connection, runtime_id: Uuid) -> CatalogResult<bool> {
        connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM stop_operations WHERE runtime_id = ?1
                 AND state IN ('submitted', 'guarded'))",
                [runtime_id.to_string()],
                |row| row.get(0),
            )
            .map_err(database_error)
    }

    pub(crate) fn stop_history(
        &self,
        identity: StopIdentity,
    ) -> CatalogResult<Option<HistoryRecord>> {
        let managed: bool = self
            .connection
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM runtime_attempts WHERE session_id = ?1 AND id = ?2)",
                params![
                    identity.session_id.to_string(),
                    identity.runtime_id.to_string()
                ],
                |row| row.get(0),
            )
            .map_err(database_error)?;
        if managed {
            return self.managed_history(identity.session_id).map(Some);
        }
        Ok(self.legacy_history(identity.session_id)?.filter(|record| {
            record.row.origin == HistoryOrigin::Legacy
                && record.row.runtime_id == Some(identity.runtime_id)
        }))
    }

    fn read_stop(connection: &Connection, mutation_id: Uuid) -> CatalogResult<Option<StopJournal>> {
        connection.query_row(
            "SELECT session_id, runtime_id, witness, state FROM stop_operations WHERE mutation_id = ?1",
            [mutation_id.to_string()],
            |row| {
                let identity = StopIdentity { mutation_id, session_id: uuid(row, 0)?, runtime_id: uuid(row, 1)? };
                let state = match row.get::<_, String>(3)?.as_str() {
                    "submitted" => StopState::Submitted,
                    "guarded" => StopState::Guarded,
                    "stopped" => StopState::Stopped,
                    "refused" => StopState::Refused,
                    "still_running" => StopState::StillRunning,
                    "already_exited" => StopState::AlreadyExited,
                    _ => return Err(invalid(3, io::Error::other("invalid Stop state"))),
                };
                let witness: Option<StopWitness> = row.get::<_, Option<String>>(2)?
                    .map(|_| decode(row, 2)).transpose()?;
                if identity.session_id.is_nil() || identity.runtime_id.is_nil()
                    || witness.as_ref().is_some_and(|witness| {
                        witness.target.runtime_id != identity.runtime_id
                            || witness.target.generation != witness.server.token
                            || witness.server_birth == 0
                            || witness.fence == Some(identity.mutation_id)
                    })
                {
                    return Err(invalid(2, io::Error::other("invalid Stop witness")));
                }
                Ok(StopJournal { identity, witness, state })
            },
        ).optional().map_err(database_error)
    }

    pub(crate) fn admit_stop(
        &mut self,
        identity: StopIdentity,
        state: StopState,
        witness: Option<&StopWitness>,
    ) -> CatalogResult<StopAdmission> {
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        if let Some(saved) = Self::read_stop(&tx, identity.mutation_id)? {
            return Ok(StopAdmission::Existing(if saved.identity == identity {
                saved.state.disposition()
            } else {
                StopDisposition::Conflict
            }));
        }
        if Self::has_pending_stop(&tx, identity.runtime_id)? {
            return Ok(StopAdmission::Existing(StopDisposition::Conflict));
        }
        tx.execute(
            "INSERT INTO stop_operations (mutation_id, session_id, runtime_id, witness, state)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![
                identity.mutation_id.to_string(),
                identity.session_id.to_string(),
                identity.runtime_id.to_string(),
                witness.map(json).transpose()?,
                state.as_sql()
            ],
        )
        .map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        Ok(StopAdmission::Inserted)
    }

    pub(crate) fn advance_stop(
        &mut self,
        identity: StopIdentity,
        previous: StopState,
        next: StopState,
    ) -> CatalogResult<()> {
        if !matches!(
            (previous, next),
            (
                StopState::Submitted,
                StopState::Guarded | StopState::Refused | StopState::StillRunning
            ) | (
                StopState::Guarded,
                StopState::Stopped | StopState::StillRunning
            )
        ) {
            return Err(ProductIssue::InvalidRequest);
        }
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let saved = Self::read_stop(&tx, identity.mutation_id)?
            .filter(|saved| saved.identity == identity && saved.state == previous)
            .ok_or(ProductIssue::CatalogUnavailable)?;
        if next == StopState::Stopped {
            let witness = saved.witness.ok_or(ProductIssue::CatalogUnavailable)?;
            let session = identity.session_id.to_string();
            let runtime = identity.runtime_id.to_string();
            let written = match witness.history {
                StopHistoryTarget::Managed(evidence) => {
                    let operation = tx.query_row(
                        &format!("{OPERATION_QUERY} WHERE a.id = ?1 AND a.session_id = ?2"),
                        params![runtime, session], read_operation,
                    ).map_err(database_error)?;
                    if operation.exit_evidence().as_ref() != Some(&evidence) {
                        return Err(ProductIssue::CatalogUnavailable);
                    }
                    tx.execute(
                        "UPDATE runtime_attempts SET confirmed_exit = ?1 WHERE id = ?2 AND session_id = ?3
                         AND (confirmed_exit IS NULL OR confirmed_exit = ?1)",
                        params![json(&evidence)?, runtime, session],
                    )
                }
                StopHistoryTarget::Legacy(pin) => tx.execute(
                    "UPDATE legacy_history SET confirmed_exit = identity_pin WHERE session_id = ?1
                     AND runtime_id = ?2 AND identity_pin = ?3 AND origin = 'legacy'",
                    params![session, runtime, pin],
                ),
            }.map_err(database_error)?;
            if written != 1 {
                return Err(ProductIssue::CatalogUnavailable);
            }
        }
        tx.execute(
            "UPDATE stop_operations SET state = ?1 WHERE mutation_id = ?2",
            params![next.as_sql(), identity.mutation_id.to_string()],
        )
        .map_err(database_error)?;
        tx.commit().map_err(database_error)
    }

    pub(crate) fn save_history_reference(
        &mut self,
        row: &HistoryRow,
        pin: &str,
    ) -> CatalogResult<bool> {
        let runtime = row.runtime_id.ok_or(ProductIssue::InvalidRequest)?;
        let origin = match row.origin {
            HistoryOrigin::Legacy => "legacy",
            HistoryOrigin::EnrolledW1 => "enrolled_w1",
            HistoryOrigin::Managed => return Err(ProductIssue::InvalidRequest),
        };
        let profile = row.provider.as_ref().map(json).transpose()?;
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let existing: Option<(String, String, String)> = tx
            .query_row(
                "SELECT session_id, runtime_id, identity_pin FROM legacy_history
             WHERE session_id = ?1 OR runtime_id = ?2",
                params![row.session_id.to_string(), runtime.to_string()],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(database_error)?;
        if let Some((session_id, runtime_id, previous)) = existing {
            let same = session_id == row.session_id.to_string()
                && runtime_id == runtime.to_string()
                && previous == pin;
            if same && row.observation == HistoryObservation::ConfirmedExited {
                tx.execute(
                    "UPDATE legacy_history SET confirmed_exit = identity_pin WHERE session_id = ?1",
                    [session_id],
                )
                .map_err(database_error)?;
                tx.commit().map_err(database_error)?;
            }
            return Ok(same);
        }
        let collision: bool = tx.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE id = ?1)
                 OR EXISTS(SELECT 1 FROM runtime_attempts WHERE id = ?2)
                 OR EXISTS(SELECT 1 FROM legacy_history WHERE origin = 'enrolled_w1' AND ?3 = 'enrolled_w1'
                    AND json_extract(identity_pin, '$.source') IS NOT json_extract(?4, '$.source'))",
            params![row.session_id.to_string(), runtime.to_string(), origin, pin], |row| row.get(0),
        ).map_err(database_error)?;
        if collision {
            return Ok(false);
        }
        tx.execute(
            "INSERT INTO legacy_history (session_id, runtime_id, origin, profile, workspace_id,
                workspace_label, display_name, operation_id, confirmed_exit, identity_pin)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            params![
                row.session_id.to_string(),
                runtime.to_string(),
                origin,
                profile,
                row.workspace_id.map(|id| id.to_string()),
                row.workspace_label,
                row.display_name,
                row.operation_id.map(|id| id.to_string()),
                (row.observation == HistoryObservation::ConfirmedExited).then_some(pin),
                pin
            ],
        )
        .map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        Ok(true)
    }

    pub(crate) fn confirm_history_exit(&mut self, expected: &Operation) -> CatalogResult<bool> {
        let Some(evidence) = expected.exit_evidence() else {
            return Ok(false);
        };
        let tx = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(database_error)?;
        let operation = tx
            .query_row(
                &format!("{OPERATION_QUERY} WHERE o.key = ?1"),
                [expected.key.to_string()],
                read_operation,
            )
            .optional()
            .map_err(database_error)?;
        let Some(operation) = operation else {
            return Ok(false);
        };
        if operation.runtime_id != expected.runtime_id
            || operation.session_id != expected.session_id
            || operation.target != expected.target
            || operation.exit_evidence().as_ref() != Some(&evidence)
        {
            return Ok(false);
        }
        let evidence = json(&evidence)?;
        let written = tx
            .execute(
                "UPDATE runtime_attempts SET confirmed_exit = ?1
             WHERE id = ?2 AND session_id = ?3 AND (confirmed_exit IS NULL OR confirmed_exit = ?1)",
                params![
                    evidence,
                    expected.runtime_id.to_string(),
                    expected.session_id.to_string()
                ],
            )
            .map_err(database_error)?;
        tx.commit().map_err(database_error)?;
        Ok(written == 1)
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
        let mut query = self
            .connection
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
               AND NOT EXISTS (SELECT 1 FROM diagnostic_creates WHERE runtime_id = ?1 OR session_id = ?2)",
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
                "SELECT 1 FROM diagnostic_creates WHERE runtime_id = ?1 OR session_id = ?2",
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

    pub(crate) fn register(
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

    fn validate_files(&self) -> CatalogResult<()> {
        self.lock.validate()?;
        self.files.verify(&self.lock.dir)?;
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
                let stored: String = self
                    .connection
                    .query_row(
                        "SELECT provision FROM catalog_meta WHERE singleton = 1",
                        [],
                        |row| row.get(0),
                    )
                    .map_err(database_error)?;
                if Uuid::try_parse(&stored).ok() != Some(self.provision_id) {
                    return Err(ProductIssue::CatalogUnsafe);
                }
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

impl CatalogLane {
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

    pub(crate) fn start_with(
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
        self.submit(move |catalog, profiles, reply| {
            catalog.handle(request, profiles, || reply.is_closed())
        })
        .await
        .unwrap_or_else(|issue| ProductResponse::Blocked { issue })
    }

    pub(crate) async fn provider_readiness(&self) -> CatalogResult<DesktopSessionReply> {
        let (reply, response) = oneshot::channel();
        let job = Box::new(
            move |_: &mut CatalogResult<Catalog>, profiles: &ServiceProfiles| {
                if !reply.is_closed() {
                    let _ = reply.send(Ok(DesktopSessionReply::ProviderReadiness {
                        claude_code: profiles.readiness(ProviderProfile::ClaudeCode),
                        codex: profiles.readiness(ProviderProfile::Codex),
                    }));
                }
            },
        );
        self.enqueue(job, response).await
    }

    pub(crate) async fn run<T: Send + 'static>(
        &self,
        action: impl FnOnce(&mut Catalog, &ServiceProfiles) -> CatalogResult<T> + Send + 'static,
    ) -> CatalogResult<T> {
        self.submit(move |catalog, profiles, _| action(catalog, profiles))
            .await
    }

    async fn submit<T: Send + 'static>(
        &self,
        action: impl FnOnce(
            &mut Catalog,
            &ServiceProfiles,
            &oneshot::Sender<CatalogResult<T>>,
        ) -> CatalogResult<T>
        + Send
        + 'static,
    ) -> CatalogResult<T> {
        let (reply, response) = oneshot::channel();
        let job = Box::new(
            move |slot: &mut CatalogResult<Catalog>, profiles: &ServiceProfiles| {
                if reply.is_closed() {
                    return;
                }
                let result = match slot {
                    Ok(catalog) => catalog
                        .validate_files()
                        .and_then(|()| action(catalog, profiles, &reply))
                        .and_then(|value| {
                            if !catalog.connection.is_autocommit() {
                                return Err(ProductIssue::CatalogUnavailable);
                            }
                            catalog.validate_files()?;
                            Ok(value)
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
                let _ = reply.send(result);
            },
        );
        self.enqueue(job, response).await
    }

    async fn enqueue<T>(
        &self,
        job: Job,
        response: oneshot::Receiver<CatalogResult<T>>,
    ) -> CatalogResult<T> {
        match self.jobs.try_send(job) {
            Ok(()) => match tokio::time::timeout(PRODUCT_TIMEOUT, response).await {
                Ok(Ok(response)) => response,
                Ok(Err(_)) => Err(ProductIssue::CatalogUnavailable),
                Err(_) => Err(ProductIssue::WorkspaceCheckTimedOut),
            },
            Err(mpsc::error::TrySendError::Full(_)) => Err(ProductIssue::CatalogBusy),
            Err(mpsc::error::TrySendError::Closed(_)) => Err(ProductIssue::CatalogUnavailable),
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
        reader
            .execute_batch(
                "DROP TABLE stop_operations; DROP TABLE legacy_history; DROP TABLE diagnostic_creates; DROP TABLE create_operations;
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
        check_history_migration();
    }

    #[test]
    fn w3_history_migration() {
        check_history_migration();
    }

    #[test]
    fn w3_rename_session_v5_catalog_migration() {
        check_history_migration();
    }

    fn check_history_migration() {
        let temp =
            tempfile::tempdir().expect("create migration fixture in the test temp directory");
        let workspace = temp
            .path()
            .canonicalize()
            .expect("canonicalize migration fixture");
        let fresh_dir = workspace.join("fresh-catalog");
        provision(&fresh_dir).expect("provision a fresh v5 catalog");
        let locator = workspace.to_str().unwrap().to_owned();
        let identity = resolve_workspace(&workspace).unwrap();
        for _ in 0..2 {
            let fresh = open_fixture(&fresh_dir).expect("open freshly provisioned v5");
            assert_eq!(pragma::<i32>(&fresh.connection, "user_version").unwrap(), 5);
            validate_schema(&fresh.connection, 5).unwrap();
            assert!(fresh.history(None).unwrap().is_empty());
        }
        let dir = workspace.join("populated-catalog");
        provision_version(&dir, 3).expect("provision the original v3 schema");
        let mut opened = Catalog::open_version(&dir, 3).expect("open the original v3 schema");
        let provision = opened.provision_id;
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
        drop(opened);

        let mut reader = connect(&dir).unwrap();
        reader
            .execute_batch("DROP TABLE diagnostic_creates; PRAGMA user_version = 2;")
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
        drop(reader);

        // @invariant: A rolled-back v4 transaction leaves the populated v3 catalog unchanged.
        let mut version_three = Catalog::open_version(&dir, 3).unwrap();
        let v3_bytes = fs::read(dir.join(DB)).unwrap();
        {
            let transaction = version_three
                .connection
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .unwrap();
            migrate_to_v4(&transaction).unwrap();
            validate_schema(&transaction, 4).unwrap();
            transaction.rollback().unwrap();
        }
        assert_eq!(fs::read(dir.join(DB)).unwrap(), v3_bytes);
        validate_schema(&version_three.connection, 3).unwrap();
        assert_eq!(
            pragma::<i32>(&version_three.connection, "user_version").unwrap(),
            3
        );
        drop(version_three);

        let v4 = Catalog::open_version(&dir, 4).unwrap();
        let reference_session = Uuid::new_v4();
        let reference_runtime = Uuid::new_v4();
        let identity_pin = r#"{"source":"fixture","key":"immutable"}"#;
        v4.connection.execute(
            "INSERT INTO legacy_history (session_id, runtime_id, origin, display_name, identity_pin)
             VALUES (?1, ?2, 'enrolled_w1', 'Previous title', ?3)",
            params![reference_session.to_string(), reference_runtime.to_string(), identity_pin],
        ).unwrap();
        v4.connection
            .execute(
                "UPDATE sessions SET display_name = 'Before migration' WHERE id = ?1",
                [session_id.to_string()],
            )
            .unwrap();
        validate_schema(&v4.connection, 4).unwrap();
        drop(v4);

        for _ in 0..2 {
            let db = open_fixture(&dir).unwrap();
            assert_eq!(pragma::<i32>(&db.connection, "user_version").unwrap(), 5);
            validate_schema(&db.connection, 5).unwrap();
            assert_eq!(db.provision_id, provision);
            let rows = db.history(None).unwrap();
            assert_eq!(rows.len(), 2);
            let row = &rows
                .iter()
                .find(|record| record.row.session_id == session_id)
                .unwrap()
                .row;
            assert_eq!(row.runtime_id, Some(runtime_id));
            assert_eq!(row.operation_id, Some(operation.id));
            assert_eq!(row.observation, HistoryObservation::Unavailable);
            assert_eq!(row.title_revision, 0);
            assert_eq!(row.display_name.as_deref(), Some("Before migration"));
            assert!(row.unresolved_stop.is_none());
            let legacy = db.legacy_history(reference_session).unwrap().unwrap();
            assert_eq!(legacy.row.runtime_id, Some(reference_runtime));
            assert_eq!(legacy.row.title_revision, 0);
            assert_eq!(legacy.row.display_name.as_deref(), Some("Previous title"));
            assert_eq!(legacy.pin.as_deref(), Some(identity_pin));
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
        }
        let mut db = open_fixture(&dir).unwrap();
        assert!(matches!(
            db.rename_session(reference_session, Uuid::new_v4(), 0, "Renamed W1 reference"),
            Ok(DesktopSessionReply::Renamed {
                title_revision: 1,
                ..
            })
        ));
        for _ in 0..HISTORY_LIMIT + 1 {
            let row = HistoryRow {
                session_id: Uuid::new_v4(),
                runtime_id: Some(Uuid::new_v4()),
                workspace_id: None,
                workspace_label: None,
                display_name: None,
                title_revision: 0,
                provider: None,
                origin: HistoryOrigin::Legacy,
                observation: HistoryObservation::Unavailable,
                operation_id: None,
                original_owner: None,
                can_stop: false,
                unresolved_stop: None,
            };
            assert!(db.save_history_reference(&row, "{}").unwrap());
        }
        let first = db.history(None).unwrap();
        assert_eq!(first.len(), HISTORY_LIMIT + 1);
        let last = first[HISTORY_LIMIT - 1].row.session_id;
        let next = db.history(Some(format!("h1:{last}"))).unwrap();
        assert_eq!(next.len(), 3);
        assert!(next.iter().all(|record| record.row.session_id > last));
        assert!(db.history(Some("oversized".repeat(20))).is_err());

        let pane = PaneIdentity {
            session: "$1".into(),
            window: "@1".into(),
            pane: "%1".into(),
            pid: 20,
        };
        let outcome = StoredOutcome::Launched {
            identity: pane.clone(),
            outcome: Box::new(LaunchOutcome {
                runtime: crate::model::Runtime {
                    session_id,
                    runtime_id,
                    tmux_name: operation.target.clone(),
                    pane_id: pane.pane,
                    command: operation.profile.executable_name().into(),
                    pane_pid: None,
                    exited: true,
                    width: 80,
                    height: 24,
                    origin: crate::model::RuntimeOrigin::Managed,
                    workspace_id: Some(operation.workspace_id),
                    operation_id: Some(operation.id),
                },
                setup_issue: None,
            }),
        };
        assert!(db.finalize(operation.key, runtime_id, &outcome).unwrap());
        drop(db);
        let reopened = open_fixture(&dir).unwrap();
        let record = reopened.managed_history(session_id).unwrap();
        assert_eq!(record.row.runtime_id, Some(runtime_id));
        assert_eq!(record.row.observation, HistoryObservation::ConfirmedExited);
        let legacy = reopened.legacy_history(reference_session).unwrap().unwrap();
        assert_eq!(
            legacy.row.display_name.as_deref(),
            Some("Renamed W1 reference")
        );
        assert_eq!(legacy.row.runtime_id, Some(reference_runtime));
        assert_eq!(legacy.pin.as_deref(), Some(identity_pin));
    }

    #[test]
    fn w1_create_v0_catalog_provision_identity_survives_migration() {
        let (_temp, dir) = fixture();
        let opened = open_fixture(&dir).unwrap();
        let provision = opened.provision_id;
        drop(opened);
        let reader = connect(&dir).unwrap();
        reader
            .execute_batch(
                "DROP TABLE stop_operations; DROP TABLE legacy_history; DROP TABLE diagnostic_creates; DROP TABLE create_operations;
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
