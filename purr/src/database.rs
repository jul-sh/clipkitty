//! SQLite database layer for clipboard storage
//!
//! Normalized schema: base `items` table + type-specific child tables.
//! Uses r2d2 connection pooling to allow concurrent reads without mutex blocking.

use crate::interface::{
    BaselineExcerpt, ClipboardContent, ClipboardItem, FileEntry, FilePreviewSnapshot, FileStatus,
    FileTextPreviewSnapshot, ItemIcon, ItemMatch, ItemMetadata, ItemQueryFilter, ItemTag,
    LinkMetadataState, ListPresentationProfile, TransferFetchRejection,
};
use crate::models::StoredItem;
use crate::search::{generate_preview_for_profile, SNIPPET_CONTEXT_CHARS};
use parking_lot::RwLock;
use r2d2::{Pool, PooledConnection};
use r2d2_sqlite::SqliteConnectionManager;
use rusqlite::params;
use std::collections::{HashMap, HashSet};
use std::fmt::Write;
use std::path::Path;
use thiserror::Error;
use time::{
    format_description::BorrowedFormatItem, macros::format_description, OffsetDateTime,
    PrimitiveDateTime, UtcOffset,
};

#[derive(Error, Debug)]
pub enum DatabaseError {
    #[error("SQLite error: {0}")]
    Sqlite(#[from] rusqlite::Error),
    #[error("Database not initialized")]
    NotInitialized,
    #[error("Database is suspended")]
    Suspended,
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("Connection pool error: {0}")]
    Pool(#[from] r2d2::Error),
    #[error("Operation interrupted")]
    Interrupted,
    #[error("Database inconsistency: {0}")]
    InconsistentData(String),
}

pub type DatabaseResult<T> = Result<T, DatabaseError>;

impl From<purr_sync::SyncError> for DatabaseError {
    fn from(e: purr_sync::SyncError) -> Self {
        match e {
            purr_sync::SyncError::Sqlite(e) => DatabaseError::Sqlite(e),
            purr_sync::SyncError::Pool(e) => DatabaseError::Pool(e),
            purr_sync::SyncError::InconsistentData(msg) => DatabaseError::InconsistentData(msg),
        }
    }
}

const SEARCH_METADATA_PREFIX_CHARS: usize = SNIPPET_CONTEXT_CHARS * 4;
const BROWSE_METADATA_PREFIX_CHARS: usize = SNIPPET_CONTEXT_CHARS * 8;
const DATABASE_POOL_SIZE: u32 = 8;
/// Bound parameters per batched `DELETE ... WHERE id IN (...)`; SQLite's
/// default `SQLITE_MAX_VARIABLE_NUMBER` is far higher, so this is comfortable.
const DELETE_BATCH_SIZE: usize = 512;
const GENERATED_ITEM_ID_SQL: &str = r#"lower(
    hex(randomblob(4)) || '-' ||
    hex(randomblob(2)) || '-4' ||
    substr(hex(randomblob(2)),2) || '-' ||
    substr('89ab', abs(random()) % 4 + 1, 1) ||
    substr(hex(randomblob(2)),2) || '-' ||
    hex(randomblob(6))
)"#;

/// Resource ceilings applied before full clipboard payloads are materialized.
#[derive(Debug, Clone, Copy)]
pub(crate) struct TransferFetchLimits {
    pub(crate) maximum_item_count: usize,
    pub(crate) maximum_text_byte_count: u64,
    pub(crate) maximum_image_byte_count: u64,
    pub(crate) maximum_aggregate_byte_count: u64,
}

pub(crate) enum DatabaseTransferFetchOutcome {
    Accepted(Vec<ClipboardItem>),
    Rejected(TransferFetchRejection),
}

#[derive(Debug, Clone, Copy)]
struct TransferPayloadFootprint {
    text_byte_count: u64,
    image_byte_count: u64,
}

/// Intermediate row with raw content prefix; excerpt formatting is deferred to caller.
struct RawRowMetadata {
    item_metadata: ItemMetadata,
    content_prefix: String,
}

#[derive(Debug, Clone)]
pub(crate) struct RowMetadata {
    pub(crate) item_metadata: ItemMetadata,
    pub(crate) baseline_excerpt: BaselineExcerpt,
}

/// Intermediate row for search metadata; excerpt formatting is deferred to caller.
struct RawSearchRowMetadata {
    content_hash: String,
    db_type: String,
    row_metadata: RawRowMetadata,
}

struct FileEntryRow {
    path: String,
    filename: String,
    file_size: u64,
    uti: String,
    bookmark_data: Vec<u8>,
    file_status: FileStatus,
    preview_kind: String,
    preview_reason: Option<String>,
    preview_text: Option<String>,
    preview_data: Option<Vec<u8>>,
    preview_truncated: bool,
}

#[derive(Debug, Clone)]
pub(crate) struct SearchRowMetadata {
    pub(crate) content_hash: String,
    pub(crate) db_type: String,
    pub(crate) row_metadata: RowMetadata,
}

/// A value whose [`ItemMetadata`] still has an empty `tags` list.
///
/// Row-fetch SQL does not join `item_tags`, so every metadata-bearing value it
/// produces starts untagged and needs a second pass. That pass used to be a
/// bare function call each caller had to remember; wrapping the value makes it
/// unskippable — the inner value is unreachable until [`Untagged::hydrate`]
/// fills the tags in.
#[must_use = "metadata is untagged until `hydrate` runs"]
pub(crate) struct Untagged<T>(T);

impl<T: HasItemMetadata> Untagged<T> {
    pub(crate) fn new(value: T) -> Self {
        Self(value)
    }

    /// Load tags from `db` and release the inner value.
    pub(crate) fn hydrate(mut self, db: &Database) -> DatabaseResult<T> {
        hydrate_item_metadata_tags(db, self.0.item_metadata_mut())?;
        Ok(self.0)
    }
}

/// Values carrying [`ItemMetadata`] that tag hydration can reach.
pub(crate) trait HasItemMetadata {
    fn item_metadata_mut(&mut self) -> impl Iterator<Item = &mut ItemMetadata>;
}

impl HasItemMetadata for ItemMetadata {
    fn item_metadata_mut(&mut self) -> impl Iterator<Item = &mut ItemMetadata> {
        std::iter::once(self)
    }
}

impl<T: HasItemMetadata> HasItemMetadata for Vec<T> {
    fn item_metadata_mut(&mut self) -> impl Iterator<Item = &mut ItemMetadata> {
        self.iter_mut().flat_map(T::item_metadata_mut)
    }
}

impl HasItemMetadata for RowMetadata {
    fn item_metadata_mut(&mut self) -> impl Iterator<Item = &mut ItemMetadata> {
        std::iter::once(&mut self.item_metadata)
    }
}

impl HasItemMetadata for ItemMatch {
    fn item_metadata_mut(&mut self) -> impl Iterator<Item = &mut ItemMetadata> {
        std::iter::once(&mut self.item_metadata)
    }
}

impl HasItemMetadata for ClipboardItem {
    fn item_metadata_mut(&mut self) -> impl Iterator<Item = &mut ItemMetadata> {
        std::iter::once(&mut self.item_metadata)
    }
}

fn hydrate_item_metadata_tags<'a>(
    db: &Database,
    metadata: impl IntoIterator<Item = &'a mut ItemMetadata>,
) -> DatabaseResult<()> {
    let metadata: Vec<_> = metadata.into_iter().collect();
    if metadata.is_empty() {
        return Ok(());
    }
    let item_ids: Vec<_> = metadata.iter().map(|item| item.item_id.clone()).collect();
    let tags_by_id = db.get_tags_for_item_ids(&item_ids)?;
    for item in metadata {
        item.tags = tags_by_id.get(&item.item_id).cloned().unwrap_or_default();
    }
    Ok(())
}

/// Construct predicates and bind their parameters together. The first
/// predicate always starts a WHERE clause, including a tag-only filter.
#[derive(Default)]
struct ItemPredicates {
    sql: String,
    params: Vec<rusqlite::types::Value>,
}

impl ItemPredicates {
    fn new(filter: ItemQueryFilter) -> Self {
        let mut predicates = Self::default();
        match filter {
            ItemQueryFilter::All => {}
            ItemQueryFilter::Tagged { tag } => predicates.push(
                "id IN (SELECT itemId FROM item_tags WHERE tag = ?)",
                [tag.database_str().to_owned().into()],
            ),
            ItemQueryFilter::ContentType { content_type } => {
                if let Some(types) = content_type.database_types() {
                    let placeholders = vec!["?"; types.len()].join(",");
                    predicates.push(
                        &format!("contentType IN ({placeholders})"),
                        types.iter().map(|t| t.to_string().into()),
                    );
                }
            }
        }
        predicates
    }

    fn push(&mut self, clause: &str, params: impl IntoIterator<Item = rusqlite::types::Value>) {
        self.sql.push_str(if self.sql.is_empty() {
            "WHERE "
        } else {
            " AND "
        });
        self.sql.push_str(clause);
        self.params.extend(params);
    }
}

const DB_TIMESTAMP_SECONDS: &[BorrowedFormatItem<'_>] =
    format_description!("[year]-[month]-[day] [hour]:[minute]:[second]");
const DB_TIMESTAMP: &[BorrowedFormatItem<'_>] =
    format_description!("[year]-[month]-[day] [hour]:[minute]:[second][optional [.[subsecond]]]");

fn parse_db_timestamp(timestamp_str: &str) -> OffsetDateTime {
    PrimitiveDateTime::parse(timestamp_str, DB_TIMESTAMP)
        .map(PrimitiveDateTime::assume_utc)
        .unwrap_or_else(|_| OffsetDateTime::now_utc())
}

/// Encode UTC timestamps in the existing SQLite text format.
pub fn format_db_timestamp(timestamp: OffsetDateTime) -> String {
    let timestamp = timestamp.to_offset(UtcOffset::UTC);
    let mut value = timestamp
        .format(DB_TIMESTAMP_SECONDS)
        .expect("the format uses only components present in OffsetDateTime");
    let nanos = timestamp.nanosecond();
    if nanos != 0 {
        // Keep the fractional precision already used by existing databases.
        let (fraction, width) = if nanos % 1_000_000 == 0 {
            (nanos / 1_000_000, 3)
        } else if nanos % 1_000 == 0 {
            (nanos / 1_000, 6)
        } else {
            (nanos, 9)
        };
        write!(value, ".{fraction:0width$}").expect("writing to a String cannot fail");
    }
    value
}

fn table_column_not_null(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
) -> DatabaseResult<bool> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            let not_null: i64 = row.get(3)?;
            return Ok(not_null != 0);
        }
    }
    Ok(false)
}

/// Whether `table` exists and already has `column`.
/// Used so legacy `ALTER TABLE ADD COLUMN` steps can be guarded by
/// introspection instead of running and ignoring the resulting error.
fn table_has_column(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
) -> DatabaseResult<bool> {
    let pragma = format!("PRAGMA table_info({table})");
    let mut stmt = conn.prepare(&pragma)?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let name: String = row.get(1)?;
        if name == column {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Add `column` to `table` only when it is missing, so re-opens are no-ops
/// and a genuine failure surfaces as a real error instead of being swallowed.
fn add_column_if_missing(
    conn: &rusqlite::Connection,
    table: &str,
    column: &str,
    definition: &str,
) -> DatabaseResult<()> {
    if table_has_column(conn, table, column)? {
        return Ok(());
    }
    conn.execute(
        &format!("ALTER TABLE {table} ADD COLUMN {column} {definition}"),
        [],
    )?;
    Ok(())
}

fn repair_item_ids(conn: &rusqlite::Connection) -> DatabaseResult<()> {
    let sql = format!(
        r#"
        WITH duplicate_rows AS (
            SELECT id
            FROM (
                SELECT
                    id,
                    item_id,
                    ROW_NUMBER() OVER (PARTITION BY item_id ORDER BY id) AS ordinal
                FROM items
                WHERE item_id IS NOT NULL AND item_id != ''
            )
            WHERE ordinal > 1
        )
        UPDATE items
        SET item_id = {GENERATED_ITEM_ID_SQL}
        WHERE item_id IS NULL
           OR item_id = ''
           OR id IN (SELECT id FROM duplicate_rows);
        "#
    );
    conn.execute_batch(&sql)?;
    Ok(())
}

fn enforce_non_null_item_ids(conn: &rusqlite::Connection) -> DatabaseResult<()> {
    if table_column_not_null(conn, "items", "item_id")? {
        return Ok(());
    }

    conn.execute_batch("PRAGMA foreign_keys=OFF;")?;

    let migration_result = (|| -> DatabaseResult<()> {
        let tx = conn.unchecked_transaction()?;
        let sql = format!(
            r#"
            CREATE TABLE items_new (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                item_id TEXT NOT NULL,
                contentType TEXT NOT NULL,
                contentHash TEXT NOT NULL,
                content TEXT NOT NULL,
                timestamp TEXT NOT NULL,
                sourceApp TEXT,
                sourceAppBundleId TEXT,
                thumbnail BLOB,
                colorRgba INTEGER
            );

            INSERT INTO items_new (
                id,
                item_id,
                contentType,
                contentHash,
                content,
                timestamp,
                sourceApp,
                sourceAppBundleId,
                thumbnail,
                colorRgba
            )
            SELECT
                id,
                COALESCE(NULLIF(item_id, ''), {GENERATED_ITEM_ID_SQL}),
                contentType,
                contentHash,
                content,
                timestamp,
                sourceApp,
                sourceAppBundleId,
                thumbnail,
                colorRgba
            FROM items;

            DROP TABLE items;
            ALTER TABLE items_new RENAME TO items;

            CREATE INDEX IF NOT EXISTS idx_items_hash ON items(contentHash);
            CREATE INDEX IF NOT EXISTS idx_items_timestamp ON items(timestamp);
            CREATE INDEX IF NOT EXISTS idx_items_content_prefix ON items(content COLLATE NOCASE);
            "#
        );
        tx.execute_batch(&sql)?;
        tx.commit()?;
        Ok(())
    })();

    let restore_result = conn.execute_batch("PRAGMA foreign_keys=ON;");
    restore_result?;
    migration_result?;

    let mut stmt = conn.prepare("PRAGMA foreign_key_check")?;
    let mut rows = stmt.query([])?;
    if let Some(row) = rows.next()? {
        let table: String = row.get(0)?;
        return Err(DatabaseError::InconsistentData(format!(
            "foreign key violation after items migration in table `{table}`"
        )));
    }

    Ok(())
}

// ─────────────────────────────────────────────────────────────────────────────
// Schema migration ladder
// ─────────────────────────────────────────────────────────────────────────────

/// The schema version this build expects. Bump it and append a step to
/// [`MIGRATIONS`] whenever the on-disk shape or stored data has to change.
const SCHEMA_VERSION: i64 = 2;

struct Migration {
    step: fn(&rusqlite::Connection) -> DatabaseResult<()>,
    /// Steps that rebuild a table need `PRAGMA foreign_keys=OFF`, which SQLite
    /// ignores inside a transaction, so they drive their own transactions and
    /// must stay idempotent to survive a retry after a partial failure.
    self_transacted: bool,
}

/// Ordered ladder; `MIGRATIONS[n]` upgrades `user_version` `n` to `n + 1`.
const MIGRATIONS: [Migration; SCHEMA_VERSION as usize] = [
    Migration {
        step: migrate_0_to_1_legacy_shapes,
        self_transacted: true,
    },
    Migration {
        step: migrate_1_to_2_image_only_links,
        self_transacted: false,
    },
];

fn read_user_version(conn: &rusqlite::Connection) -> DatabaseResult<i64> {
    Ok(conn.query_row("PRAGMA user_version", [], |row| row.get(0))?)
}

fn set_user_version(conn: &rusqlite::Connection, version: i64) -> DatabaseResult<()> {
    // PRAGMA does not accept bound parameters.
    conn.execute_batch(&format!("PRAGMA user_version = {version}"))?;
    Ok(())
}

/// Walk the ladder from the database's recorded version up to [`SCHEMA_VERSION`].
///
/// A step is wrapped in a transaction together with its `user_version` bump
/// wherever SQLite allows it, so a failure leaves the database at the previous
/// version and the step is retried on the next open rather than half-applied.
/// Steps that must run outside a transaction bump the version only after they
/// have fully succeeded.
fn run_migrations(conn: &rusqlite::Connection) -> DatabaseResult<()> {
    let mut version = read_user_version(conn)?;

    if version > SCHEMA_VERSION {
        return Err(DatabaseError::InconsistentData(format!(
            "database schema version {version} is newer than this build supports ({SCHEMA_VERSION})"
        )));
    }

    while version < SCHEMA_VERSION {
        let migration = &MIGRATIONS[version as usize];
        if migration.self_transacted {
            (migration.step)(conn)?;
            set_user_version(conn, version + 1)?;
        } else {
            let tx = conn.unchecked_transaction()?;
            (migration.step)(&tx)?;
            set_user_version(&tx, version + 1)?;
            tx.commit()?;
        }
        version += 1;
    }

    Ok(())
}

/// Bring any historical database shape up to the v1 baseline.
///
/// Databases predating `user_version` are all recorded as version 0 and may be
/// at any shape between the first release and the v1 baseline, so this step has
/// to stay introspection-based and idempotent. Later steps can assume the v1
/// shape and be written as straightforward one-shot SQL.
fn migrate_0_to_1_legacy_shapes(conn: &rusqlite::Connection) -> DatabaseResult<()> {
    // Everything except the items-table rebuild is transactional.
    let tx = conn.unchecked_transaction()?;
    migrate_0_to_1_transactional_part(&tx)?;
    tx.commit()?;

    // The rebuild needs `PRAGMA foreign_keys=OFF`, which SQLite ignores inside
    // a transaction, so it runs on its own and drives its own transaction.
    enforce_non_null_item_ids(conn)?;

    conn.execute(
        "CREATE UNIQUE INDEX IF NOT EXISTS idx_items_item_id ON items(item_id)",
        [],
    )?;

    Ok(())
}

fn migrate_0_to_1_transactional_part(conn: &rusqlite::Connection) -> DatabaseResult<()> {
    // `pinned` tags became `bookmark` tags.
    conn.execute(
        "INSERT OR IGNORE INTO item_tags (itemId, tag)
         SELECT itemId, 'bookmark' FROM item_tags WHERE tag = 'pinned'",
        [],
    )?;
    conn.execute("DELETE FROM item_tags WHERE tag = 'pinned'", [])?;

    // Columns added to tables that predate them. Guarded by `PRAGMA table_info`
    // so a missing column is added exactly once and any other failure is a real
    // error rather than a silently ignored one.
    add_column_if_missing(
        conn,
        "image_items",
        "is_animated",
        "INTEGER NOT NULL DEFAULT 0",
    )?;
    add_column_if_missing(
        conn,
        "file_items",
        "previewKind",
        "TEXT NOT NULL DEFAULT 'unavailable'",
    )?;
    add_column_if_missing(
        conn,
        "file_items",
        "previewReason",
        "TEXT DEFAULT 'migrated_without_preview'",
    )?;
    add_column_if_missing(conn, "file_items", "previewText", "TEXT")?;
    add_column_if_missing(conn, "file_items", "previewData", "BLOB")?;
    add_column_if_missing(
        conn,
        "file_items",
        "previewTruncated",
        "INTEGER NOT NULL DEFAULT 0",
    )?;

    // Bake the "Image: " label into existing image descriptions so older rows
    // match the form new images are stored in (see `format_image_description`).
    // Skips the bare "Image" placeholder and any row already prefixed. The
    // description is denormalized into both `items.content` and
    // `image_items.description`, so both are updated.
    conn.execute(
        "UPDATE items SET content = 'Image: ' || content
         WHERE contentType = 'image'
           AND content <> 'Image'
           AND content NOT LIKE 'Image: %'",
        [],
    )?;
    conn.execute(
        "UPDATE image_items SET description = 'Image: ' || description
         WHERE description <> 'Image'
           AND description NOT LIKE 'Image: %'",
        [],
    )?;

    // Logical item IDs: add the column to tables that predate it and repair
    // missing/duplicate values. The caller then enforces NOT NULL + UNIQUE.
    add_column_if_missing(conn, "items", "item_id", "TEXT")?;
    repair_item_ids(conn)?;

    Ok(())
}

/// Old updates encoded an absent title as the failed-fetch sentinel even
/// when the link had an image. Leave genuine failures (no image) intact.
fn migrate_1_to_2_image_only_links(conn: &rusqlite::Connection) -> DatabaseResult<()> {
    conn.execute(
        "UPDATE link_items SET title = NULL
         WHERE title = '' AND EXISTS (
             SELECT 1 FROM items WHERE id = link_items.itemId
             AND contentType = 'link' AND thumbnail IS NOT NULL
         )",
        [],
    )?;
    Ok(())
}

/// Thread-safe database wrapper using connection pooling
///
/// Uses r2d2 connection pool for concurrent read access.
/// WAL mode enables readers to proceed without blocking each other.
enum DatabaseLifecycle {
    Open { pool: Pool<SqliteConnectionManager> },
    Suspended,
}

pub struct Database {
    lifecycle: RwLock<DatabaseLifecycle>,
}

impl Database {
    /// Open or create a database at the given path with connection pooling
    pub fn open<P: AsRef<Path>>(path: P) -> DatabaseResult<Self> {
        let manager = SqliteConnectionManager::file(path).with_init(|conn| {
            conn.execute_batch(
                "
                    PRAGMA busy_timeout=5000;
                    PRAGMA journal_mode=WAL;
                    PRAGMA synchronous=NORMAL;
                    PRAGMA foreign_keys=ON;
                    PRAGMA mmap_size=67108864;
                    PRAGMA cache_size=-32000;
                    PRAGMA secure_delete=ON;
                ",
            )?;
            #[cfg(target_os = "ios")]
            conn.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )?;
            Ok(())
        });

        let pool = Pool::builder()
            .max_size(DATABASE_POOL_SIZE)
            .min_idle(Some(DATABASE_POOL_SIZE))
            .test_on_check_out(false)
            .max_lifetime(None)
            .idle_timeout(None)
            .build(manager)?;

        let db = Self {
            lifecycle: RwLock::new(DatabaseLifecycle::Open { pool }),
        };
        db.setup_schema()?;
        Ok(db)
    }

    /// Open an in-memory database (for testing)
    pub fn open_in_memory() -> DatabaseResult<Self> {
        let manager = SqliteConnectionManager::memory().with_init(|conn| {
            conn.execute_batch(
                "
                    PRAGMA journal_mode=WAL;
                    PRAGMA synchronous=NORMAL;
                    PRAGMA foreign_keys=ON;
                ",
            )?;
            #[cfg(target_os = "ios")]
            conn.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )?;
            Ok(())
        });

        // In-memory needs single connection to maintain state
        let pool = Pool::builder()
            .max_size(1)
            .min_idle(Some(1))
            .test_on_check_out(false)
            .max_lifetime(None)
            .idle_timeout(None)
            .build(manager)?;

        let db = Self {
            lifecycle: RwLock::new(DatabaseLifecycle::Open { pool }),
        };
        db.setup_schema()?;
        Ok(db)
    }

    /// Get a connection from the pool
    pub(crate) fn get_conn(&self) -> DatabaseResult<PooledConnection<SqliteConnectionManager>> {
        Ok(self.pool()?.get()?)
    }

    /// Clone the open pool for a bounded subsystem operation.
    pub fn pool(&self) -> DatabaseResult<Pool<SqliteConnectionManager>> {
        match &*self.lifecycle.read() {
            DatabaseLifecycle::Open { pool } => Ok(pool.clone()),
            DatabaseLifecycle::Suspended => Err(DatabaseError::Suspended),
        }
    }

    /// Terminally destroy all SQLite connections after store admission drains.
    pub fn close_for_suspend(&self) {
        let pool = {
            let mut lifecycle = self.lifecycle.write();
            let prior = std::mem::replace(&mut *lifecycle, DatabaseLifecycle::Suspended);
            match prior {
                DatabaseLifecycle::Open { pool } => pool,
                DatabaseLifecycle::Suspended => return,
            }
        };
        drop(pool);
    }

    /// Set up the database schema (normalized: items + child tables)
    fn setup_schema(&self) -> DatabaseResult<()> {
        let conn = self.get_conn()?;

        // Refuse a database written by a newer build before touching it: its
        // shape may be one this build's DDL and queries would corrupt.
        let version = read_user_version(&conn)?;
        if version > SCHEMA_VERSION {
            return Err(DatabaseError::InconsistentData(format!(
                "database schema version {version} is newer than this build supports ({SCHEMA_VERSION})"
            )));
        }

        conn.execute_batch(
            r#"
            CREATE TABLE IF NOT EXISTS items (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                item_id TEXT NOT NULL,
                contentType TEXT NOT NULL,
                contentHash TEXT NOT NULL,
                content TEXT NOT NULL,
                timestamp TEXT NOT NULL,
                sourceApp TEXT,
                sourceAppBundleId TEXT,
                thumbnail BLOB,
                colorRgba INTEGER
            );

            CREATE TABLE IF NOT EXISTS text_items (
                itemId INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS image_items (
                itemId INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
                data BLOB NOT NULL,
                description TEXT NOT NULL DEFAULT 'Image',
                is_animated INTEGER NOT NULL DEFAULT 0
            );

            CREATE TABLE IF NOT EXISTS link_items (
                itemId INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
                url TEXT NOT NULL,
                title TEXT,
                description TEXT
            );

            CREATE TABLE IF NOT EXISTS file_items (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                itemId INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
                ordinal INTEGER NOT NULL DEFAULT 0,
                path TEXT NOT NULL,
                filename TEXT NOT NULL,
                fileSize INTEGER NOT NULL DEFAULT 0,
                uti TEXT NOT NULL DEFAULT 'public.item',
                bookmarkData BLOB NOT NULL,
                fileStatus TEXT NOT NULL DEFAULT 'available',
                previewKind TEXT NOT NULL DEFAULT 'unavailable',
                previewReason TEXT DEFAULT 'migrated_without_preview',
                previewText TEXT,
                previewData BLOB,
                previewTruncated INTEGER NOT NULL DEFAULT 0
            );

            CREATE INDEX IF NOT EXISTS idx_items_hash ON items(contentHash);
            CREATE INDEX IF NOT EXISTS idx_items_timestamp ON items(timestamp);
            CREATE INDEX IF NOT EXISTS idx_items_content_prefix ON items(content COLLATE NOCASE);
            CREATE INDEX IF NOT EXISTS idx_file_items_item ON file_items(itemId);

            CREATE TABLE IF NOT EXISTS item_tags (
                itemId INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
                tag TEXT NOT NULL,
                PRIMARY KEY (itemId, tag)
            );
            CREATE INDEX IF NOT EXISTS idx_item_tags_tag ON item_tags(tag);
        "#,
        )?;

        // ── Versioned migration ladder ────────────────────────────────
        // Each step runs exactly once per database and its failures are real
        // errors. `PRAGMA user_version` records how far the ladder has been
        // applied; a fresh database created by the DDL above is already at the
        // current shape, but it still walks the ladder because every step is a
        // no-op on an empty, current-shape database.
        run_migrations(&conn)?;

        // ── Sync tables (delegated to purr-sync) ──────────────────────
        #[cfg(feature = "sync")]
        {
            purr_sync::schema::setup_sync_schema(&conn)?;
            // Older versions could mark the index dirty without enqueuing
            // the failed edit. Convert that signal once, before any drain.
            let tx = conn.unchecked_transaction()?;
            if tx.execute(
                "DELETE FROM sync_dirty_flags WHERE flag_name = 'index_dirty' AND flag_value != 0",
                [],
            )? != 0
            {
                Self::queue_full_rebuild(&tx)?;
            }
            tx.commit()?;
        }
        #[cfg(not(feature = "sync"))]
        purr_sync::schema::setup_index_queue(&conn)?;

        Ok(())
    }

    /// Bytes in use, excluding SQLite pages available for reuse.
    pub fn database_size(&self) -> DatabaseResult<i64> {
        Self::database_size_on(&*self.get_conn()?)
    }

    fn database_size_on(conn: &rusqlite::Connection) -> DatabaseResult<i64> {
        Ok(conn.query_row(
            "SELECT (page_count - freelist_count) * page_size
             FROM pragma_page_count(), pragma_freelist_count(), pragma_page_size()",
            [],
            |row| row.get(0),
        )?)
    }

    /// Return a substantial amount of unused disk space to the filesystem.
    /// Small deletions can reuse their pages without rewriting the database.
    pub(crate) fn reclaim_unused_space(&self) -> DatabaseResult<()> {
        const MINIMUM_FREE_BYTES: i64 = 4 * 1024 * 1024;
        let conn = self.get_conn()?;
        let should_compact: bool = conn.query_row(
            "SELECT freelist_count * page_size >= ?1 AND freelist_count * 4 >= page_count
             FROM pragma_page_count(), pragma_freelist_count(), pragma_page_size()",
            [MINIMUM_FREE_BYTES],
            |row| row.get(0),
        )?;
        if should_compact {
            // The mutation already committed. Skip maintenance if an extension
            // or a concurrent reader would make us wait for the write or checkpoint.
            let timeout_ms: u32 = conn.query_row("PRAGMA busy_timeout", [], |row| row.get(0))?;
            conn.busy_timeout(std::time::Duration::ZERO)?;
            let compact = conn.execute_batch("VACUUM;");
            let checkpoint = conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()));
            conn.busy_timeout(std::time::Duration::from_millis(u64::from(timeout_ms)))?;
            compact?;
            checkpoint?;
        }
        Ok(())
    }

    /// Get total number of items in the database
    pub fn count_items(&self) -> DatabaseResult<u64> {
        let conn = self.get_conn()?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))?;
        Ok(count as u64)
    }

    /// Look up the stable string item_id for a given numeric row ID.
    pub fn fetch_item_id_by_row_id(&self, row_id: i64) -> DatabaseResult<Option<String>> {
        let conn = self.get_conn()?;
        let result = conn.query_row("SELECT item_id FROM items WHERE id = ?1", [row_id], |row| {
            row.get(0)
        });
        match result {
            Ok(id) => Ok(Some(id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Insert a new clipboard item using a transaction.
    /// Inserts into `items` + the appropriate child table(s).
    /// Returns the item ID.
    pub fn insert_item(&self, item: &StoredItem) -> DatabaseResult<i64> {
        let conn = self.get_conn()?;
        let tx = conn.unchecked_transaction()?;
        let id = Self::insert_item_on(&tx, item)?;
        tx.commit()?;
        Ok(id)
    }

    pub(crate) fn insert_item_on(
        tx: &rusqlite::Transaction<'_>,
        item: &StoredItem,
    ) -> DatabaseResult<i64> {
        let (timestamp_str, content_type, content_text) = Self::base_item_fields(item);

        tx.execute(
            r#"INSERT INTO items (item_id, contentType, contentHash, content, timestamp, sourceApp, sourceAppBundleId, thumbnail, colorRgba)
               VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)"#,
            params![
                item.item_id,
                content_type,
                item.content_hash,
                content_text,
                timestamp_str,
                item.source_app,
                item.source_app_bundle_id,
                item.thumbnail_bytes(),
                item.color_rgba,
            ],
        )?;
        let item_id = tx.last_insert_rowid();
        Self::write_child_rows(tx, item_id, item)?;

        Ok(item_id)
    }

    /// Replace an existing clipboard item while preserving its local row ID.
    #[cfg(feature = "sync")]
    pub(crate) fn replace_item_preserving_id(
        tx: &rusqlite::Transaction<'_>,
        item_id: i64,
        item: &StoredItem,
    ) -> DatabaseResult<()> {
        let (timestamp_str, content_type, content_text) = Self::base_item_fields(item);

        tx.execute(
            r#"UPDATE items
               SET contentType = ?1,
                   contentHash = ?2,
                   content = ?3,
                   timestamp = ?4,
                   sourceApp = ?5,
                   sourceAppBundleId = ?6,
                   thumbnail = ?7,
                   colorRgba = ?8
               WHERE id = ?9"#,
            params![
                content_type,
                item.content_hash,
                content_text,
                timestamp_str,
                item.source_app,
                item.source_app_bundle_id,
                item.thumbnail_bytes(),
                item.color_rgba,
                item_id,
            ],
        )?;

        tx.execute("DELETE FROM text_items WHERE itemId = ?1", params![item_id])?;
        tx.execute(
            "DELETE FROM image_items WHERE itemId = ?1",
            params![item_id],
        )?;
        tx.execute("DELETE FROM link_items WHERE itemId = ?1", params![item_id])?;
        tx.execute("DELETE FROM file_items WHERE itemId = ?1", params![item_id])?;
        Self::write_child_rows(tx, item_id, item)?;

        Ok(())
    }

    fn base_item_fields(item: &StoredItem) -> (String, String, String) {
        let timestamp = OffsetDateTime::from_unix_timestamp(item.timestamp_unix)
            .unwrap_or_else(|_| OffsetDateTime::now_utc());
        let timestamp_str = format_db_timestamp(timestamp);
        let content_type = item.content.database_type().to_string();
        let content_text = item.content.text_content().to_string();
        (timestamp_str, content_type, content_text)
    }

    fn write_child_rows(
        tx: &rusqlite::Transaction<'_>,
        item_id: i64,
        item: &StoredItem,
    ) -> DatabaseResult<()> {
        match &item.content {
            ClipboardContent::Text { value } | ClipboardContent::Color { value } => {
                tx.execute(
                    "INSERT INTO text_items (itemId, value) VALUES (?1, ?2)",
                    params![item_id, value],
                )?;
            }
            ClipboardContent::Image {
                data,
                description,
                is_animated,
            } => {
                tx.execute(
                    "INSERT INTO image_items (itemId, data, description, is_animated) VALUES (?1, ?2, ?3, ?4)",
                    params![item_id, data, description, *is_animated as i32],
                )?;
            }
            ClipboardContent::Link {
                url,
                metadata_state,
            } => {
                let (title, description, _) = metadata_state.as_database_fields();
                tx.execute(
                    "INSERT INTO link_items (itemId, url, title, description) VALUES (?1, ?2, ?3, ?4)",
                    params![item_id, url, title, description],
                )?;
            }
            ClipboardContent::File { files, .. } => {
                for (ordinal, file) in files.iter().enumerate() {
                    let (
                        preview_kind,
                        preview_reason,
                        preview_text,
                        preview_data,
                        preview_truncated,
                    ) = Self::file_preview_database_fields(&file.preview);
                    tx.execute(
                        r#"INSERT INTO file_items
                           (itemId, ordinal, path, filename, fileSize, uti, bookmarkData, fileStatus,
                            previewKind, previewReason, previewText, previewData, previewTruncated)
                           VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)"#,
                        params![
                            item_id,
                            ordinal as i64,
                            file.path,
                            file.filename,
                            file.file_size as i64,
                            file.uti,
                            file.bookmark_data,
                            file.file_status.to_database_str(),
                            preview_kind,
                            preview_reason,
                            preview_text,
                            preview_data,
                            preview_truncated,
                        ],
                    )?;
                }
            }
        }

        Ok(())
    }

    fn file_preview_database_fields(
        preview: &FilePreviewSnapshot,
    ) -> (
        &'static str,
        Option<String>,
        Option<&str>,
        Option<&[u8]>,
        i32,
    ) {
        match preview {
            FilePreviewSnapshot::Unavailable { reason } => (
                "unavailable",
                Some(reason.to_database_str().to_string()),
                None,
                None,
                0,
            ),
            FilePreviewSnapshot::Text { text } => match text {
                FileTextPreviewSnapshot::Complete { sample } => {
                    ("text", None, Some(sample.as_str()), None, 0)
                }
                FileTextPreviewSnapshot::Truncated { sample } => {
                    ("text", None, Some(sample.as_str()), None, 1)
                }
            },
            FilePreviewSnapshot::Image { preview_data } => {
                ("image", None, None, Some(preview_data.as_slice()), 0)
            }
        }
    }

    pub(crate) fn find_by_hash_on(
        conn: &rusqlite::Connection,
        hash: &str,
    ) -> DatabaseResult<Option<(i64, String)>> {
        use rusqlite::OptionalExtension;
        Ok(conn
            .query_row(
                "SELECT id, item_id FROM items WHERE contentHash = ?1 LIMIT 1",
                [hash],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()?)
    }

    pub(crate) fn update_timestamp_on(
        conn: &rusqlite::Connection,
        id: i64,
        timestamp: OffsetDateTime,
    ) -> DatabaseResult<()> {
        conn.execute(
            "UPDATE items SET timestamp = ?1 WHERE id = ?2",
            params![format_db_timestamp(timestamp), id],
        )?;
        Ok(())
    }

    /// Write both halves of the link metadata in the caller's mutation transaction.
    pub(crate) fn update_link_metadata_on(
        tx: &rusqlite::Transaction<'_>,
        id: i64,
        state: &LinkMetadataState,
    ) -> DatabaseResult<()> {
        let (title, description, image_data) = state.as_database_fields();
        let updated = tx.execute(
            "UPDATE items SET thumbnail = ?1 WHERE id = ?2 AND contentType = 'link'",
            params![image_data, id],
        )?;
        if updated == 0 {
            return Err(DatabaseError::InconsistentData(format!(
                "expected link item {id} when updating metadata"
            )));
        }
        let updated = tx.execute(
            "UPDATE link_items SET title = ?1, description = ?2 WHERE itemId = ?3",
            params![title, description, id],
        )?;
        if updated == 0 {
            return Err(DatabaseError::InconsistentData(format!(
                "link item {id} is missing its link_items child row"
            )));
        }
        Ok(())
    }

    pub(crate) fn update_image_description_on(
        tx: &rusqlite::Transaction<'_>,
        id: i64,
        description: &str,
    ) -> DatabaseResult<()> {
        if tx.execute(
            "UPDATE items SET content = ?1 WHERE id = ?2 AND contentType = 'image'",
            params![description, id],
        )? != 1
            || tx.execute(
                "UPDATE image_items SET description = ?1 WHERE itemId = ?2",
                params![description, id],
            )? != 1
        {
            return Err(DatabaseError::InconsistentData(format!(
                "expected image and child row for item {id}"
            )));
        }
        Ok(())
    }

    pub(crate) fn update_text_item_on(
        tx: &rusqlite::Transaction<'_>,
        id: i64,
        text: &str,
    ) -> DatabaseResult<()> {
        if tx.execute(
            "UPDATE items SET content = ?1, contentHash = ?2 WHERE id = ?3 AND contentType = 'text'",
            params![text, StoredItem::hash_string(text), id],
        )? != 1 || tx.execute(
            "UPDATE text_items SET value = ?1 WHERE itemId = ?2",
            params![text, id],
        )? != 1 {
            return Err(DatabaseError::InconsistentData(format!("expected text and child row for item {id}")));
        }
        Ok(())
    }

    /// Delete an item by ID (CASCADE handles child tables)
    pub fn delete_item(&self, id: i64) -> DatabaseResult<()> {
        let conn = self.get_conn()?;
        conn.execute("DELETE FROM items WHERE id = ?1", [id])?;
        Ok(())
    }

    /// Reclaim freed pages and truncate the WAL after a committed clear.
    pub(crate) fn vacuum_after_clear(&self) -> DatabaseResult<()> {
        let conn = self.get_conn()?;
        // VACUUM cannot run inside a transaction; execute it standalone.
        conn.execute_batch("VACUUM;")?;
        conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        Ok(())
    }

    /// Fetch lightweight item metadata for list display.
    /// No JOINs needed — `thumbnail` covers link images too.
    ///
    /// The rows come back [`Untagged`]: this projection does not join
    /// `item_tags`, so the caller must `hydrate` before the metadata is usable.
    pub(crate) fn fetch_browse_row_metadata(
        &self,
        before_timestamp: Option<OffsetDateTime>,
        limit: usize,
        filter: ItemQueryFilter,
        presentation: ListPresentationProfile,
    ) -> DatabaseResult<(Untagged<Vec<RowMetadata>>, u64)> {
        let conn = self.get_conn()?;
        let mut predicates = ItemPredicates::new(filter);
        let total_count: i64 = conn.query_row(
            &format!("SELECT COUNT(*) FROM items {}", predicates.sql),
            rusqlite::params_from_iter(&predicates.params),
            |row| row.get(0),
        )?;

        if let Some(ts) = before_timestamp {
            predicates.push("timestamp < ?", [format_db_timestamp(ts).into()]);
        }
        let sql = format!(
            r#"SELECT id, substr(ltrim(content, char(9) || char(10) || char(13) || ' '), 1, {}), contentType, timestamp, sourceApp, sourceAppBundleId, thumbnail, colorRgba, item_id
               FROM items {} ORDER BY timestamp DESC LIMIT ?"#,
            BROWSE_METADATA_PREFIX_CHARS, predicates.sql
        );
        let mut stmt = conn.prepare(&sql)?;
        predicates.params.push((limit as i64).into());
        let raw_items = stmt
            .query_map(
                rusqlite::params_from_iter(predicates.params),
                Self::row_to_raw_row_metadata,
            )?
            .collect::<Result<Vec<_>, _>>()?;

        let items = raw_items
            .into_iter()
            .map(|raw| RowMetadata {
                item_metadata: raw.item_metadata,
                baseline_excerpt: BaselineExcerpt {
                    text: generate_preview_for_profile(&raw.content_prefix, presentation),
                },
            })
            .collect();

        Ok((Untagged::new(items), total_count as u64))
    }

    /// Fetch items by IDs, preserving the order of the input IDs
    pub fn fetch_items_by_ids(&self, ids: &[i64]) -> DatabaseResult<Vec<StoredItem>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.get_conn()?;
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, contentType, contentHash, content, timestamp, sourceApp, sourceAppBundleId, thumbnail, colorRgba, item_id FROM items WHERE id IN ({})",
            placeholders
        );

        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<rusqlite::types::Value> = ids.iter().map(|&id| id.into()).collect();
        let mut items: Vec<StoredItem> = stmt
            .query_map(rusqlite::params_from_iter(params), Self::row_to_base_item)?
            .collect::<Result<Vec<_>, _>>()?;

        // Populate child content for each item
        for item in &mut items {
            if let Some(id) = item.id {
                Self::populate_child_content(&conn, item, id)?;
            }
        }

        // Re-sort to match input ID order
        let id_to_item: std::collections::HashMap<i64, StoredItem> = items
            .into_iter()
            .filter_map(|item| item.id.map(|id| (id, item)))
            .collect();

        Ok(ids
            .iter()
            .filter_map(|id| id_to_item.get(id).cloned())
            .collect())
    }

    /// Fetch lightweight search result metadata by string item_ids, preserving order.
    pub(crate) fn fetch_search_row_metadata_by_string_ids(
        &self,
        item_ids: &[&str],
        presentation: ListPresentationProfile,
    ) -> DatabaseResult<Vec<SearchRowMetadata>> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.get_conn()?;
        let placeholders = item_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            // A failed or pending edit can leave the old body in Tantivy.
            // Never display that body under a newer SQLite content hash.
            "SELECT contentHash, substr(content, 1, {}), contentType, timestamp, sourceApp, sourceAppBundleId, thumbnail, colorRgba, item_id FROM items WHERE item_id IN ({})
             AND NOT EXISTS (SELECT 1 FROM sync_index_queue WHERE queue_key = items.item_id)",
            SEARCH_METADATA_PREFIX_CHARS,
            placeholders
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<rusqlite::types::Value> = item_ids
            .iter()
            .map(|&id| rusqlite::types::Value::from(id.to_string()))
            .collect();
        let raw_items: Vec<RawSearchRowMetadata> = stmt
            .query_map(
                rusqlite::params_from_iter(params),
                Self::row_to_raw_search_row_metadata,
            )?
            .collect::<Result<Vec<_>, _>>()?;

        let items: Vec<SearchRowMetadata> = raw_items
            .into_iter()
            .map(|raw| SearchRowMetadata {
                content_hash: raw.content_hash,
                db_type: raw.db_type,
                row_metadata: RowMetadata {
                    item_metadata: raw.row_metadata.item_metadata,
                    baseline_excerpt: BaselineExcerpt {
                        text: generate_preview_for_profile(
                            &raw.row_metadata.content_prefix,
                            presentation,
                        ),
                    },
                },
            })
            .collect();

        let id_to_item: std::collections::HashMap<String, SearchRowMetadata> = items
            .into_iter()
            .map(|item| (item.row_metadata.item_metadata.item_id.clone(), item))
            .collect();

        Ok(item_ids
            .iter()
            .filter_map(|id| id_to_item.get(*id).cloned())
            .collect())
    }

    /// Resolve the set of `item_id`s matching a browser filter.
    ///
    /// Used to push browser filters *into* trigram recall instead of discarding
    /// non-matching candidates after ranking has already truncated to
    /// `MAX_RESULTS`. Returns `None` when the filter selects everything (no
    /// content-type narrowing and no tag), so callers can skip the scan
    /// entirely.
    ///
    /// The result is capped at `max_ids`; exceeding the cap also yields `None`,
    /// which degrades to the old post-filter behaviour rather than holding an
    /// unbounded id set in memory. The cap only bites for filters that select a
    /// large fraction of the history (in practice `Text`), where recall is
    /// already dominated by matching items.
    pub(crate) fn resolve_filter_item_ids(
        &self,
        filter: ItemQueryFilter,
        max_ids: usize,
    ) -> DatabaseResult<Option<HashSet<String>>> {
        let mut predicates = ItemPredicates::new(filter);
        if predicates.sql.is_empty() {
            return Ok(None);
        }

        let conn = self.get_conn()?;
        // One extra row distinguishes "exactly at the cap" from "over the cap".
        let sql = format!("SELECT item_id FROM items {} LIMIT ?", predicates.sql);
        predicates.params.push((max_ids as i64 + 1).into());

        let mut stmt = conn.prepare(&sql)?;
        let ids: HashSet<String> = stmt
            .query_map(rusqlite::params_from_iter(predicates.params), |row| {
                row.get::<_, String>(0)
            })?
            .collect::<Result<HashSet<_>, _>>()?;

        if ids.len() > max_ids {
            return Ok(None);
        }
        Ok(Some(ids))
    }

    /// Filter string item_ids by tag, returning those that have the tag.
    pub(crate) fn filter_string_ids_by_tag(
        &self,
        item_ids: &[&str],
        tag: ItemTag,
    ) -> DatabaseResult<Vec<String>> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.get_conn()?;
        let placeholders = item_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT i.item_id FROM items i INNER JOIN item_tags t ON i.id = t.itemId WHERE t.tag = ? AND i.item_id IN ({})",
            placeholders
        );
        let mut params: Vec<rusqlite::types::Value> = vec![tag.database_str().to_string().into()];
        params.extend(
            item_ids
                .iter()
                .map(|&id| rusqlite::types::Value::from(id.to_string())),
        );
        let mut stmt = conn.prepare(&sql)?;
        let result: Vec<String> = stmt
            .query_map(rusqlite::params_from_iter(params), |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(result)
    }

    /// Fetch items by IDs with SQLite C-level interrupt support.
    pub fn fetch_items_by_ids_interruptible(
        &self,
        ids: &[i64],
        token: &tokio_util::sync::CancellationToken,
        runtime: &tokio::runtime::Handle,
    ) -> DatabaseResult<Vec<StoredItem>> {
        use tokio_util::task::AbortOnDropHandle;

        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.get_conn()?;
        let interrupt_handle = conn.get_interrupt_handle();

        let token_clone = token.clone();
        let watcher = runtime.spawn(async move {
            token_clone.cancelled().await;
            interrupt_handle.interrupt();
        });
        let _abort_guard = AbortOnDropHandle::new(watcher);

        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, contentType, contentHash, content, timestamp, sourceApp, sourceAppBundleId, thumbnail, colorRgba, item_id FROM items WHERE id IN ({})",
            placeholders
        );

        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<rusqlite::types::Value> = ids.iter().map(|&id| id.into()).collect();

        let mut items: Vec<StoredItem> =
            match stmt.query_map(rusqlite::params_from_iter(params), Self::row_to_base_item) {
                Ok(rows) => rows.collect::<Result<Vec<_>, _>>()?,
                Err(rusqlite::Error::SqliteFailure(err, _))
                    if err.code == rusqlite::ffi::ErrorCode::OperationInterrupted =>
                {
                    return Err(DatabaseError::Interrupted);
                }
                Err(e) => return Err(e.into()),
            };

        // Populate child content
        for item in &mut items {
            if let Some(id) = item.id {
                Self::populate_child_content(&conn, item, id)?;
            }
        }

        // Re-sort to match input ID order
        let id_to_item: std::collections::HashMap<i64, StoredItem> = items
            .into_iter()
            .filter_map(|item| item.id.map(|id| (id, item)))
            .collect();

        if token.is_cancelled() {
            return Err(DatabaseError::Interrupted);
        }

        Ok(ids
            .iter()
            .filter_map(|id| id_to_item.get(id).cloned())
            .collect())
    }

    /// Fetch all items (for index rebuilding)
    pub fn fetch_all_items(&self) -> DatabaseResult<Vec<StoredItem>> {
        let conn = self.get_conn()?;
        let mut stmt = conn.prepare(
            "SELECT id, contentType, contentHash, content, timestamp, sourceApp, sourceAppBundleId, thumbnail, colorRgba, item_id FROM items ORDER BY timestamp DESC"
        )?;
        let mut items = stmt
            .query_map([], Self::row_to_base_item)?
            .collect::<Result<Vec<_>, _>>()?;

        // Populate child content
        for item in &mut items {
            if let Some(id) = item.id {
                Self::populate_child_content(&conn, item, id)?;
            }
        }

        Ok(items)
    }

    /// Fetch all item IDs, ordered by recency.
    pub fn fetch_all_item_ids(&self) -> DatabaseResult<Vec<i64>> {
        let conn = self.get_conn()?;
        let mut stmt = conn.prepare("SELECT id FROM items ORDER BY timestamp DESC")?;
        let ids = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<Vec<i64>, _>>()?;
        Ok(ids)
    }

    pub(crate) fn all_item_keys(conn: &rusqlite::Connection) -> DatabaseResult<Vec<String>> {
        let mut stmt = conn.prepare("SELECT item_id FROM items")?;
        let keys = stmt
            .query_map([], |row| row.get(0))?
            .collect::<Result<_, _>>()?;
        Ok(keys)
    }

    pub(crate) fn queue_full_rebuild(tx: &rusqlite::Transaction<'_>) -> DatabaseResult<u64> {
        let ids = Self::all_item_keys(tx)?;
        purr_sync::store::SyncStore::replace_index_queue_on(tx, &ids)?;
        Ok(ids.len() as u64)
    }

    /// Only the searchable columns are needed. Avoid loading image bytes,
    /// bookmarks and file previews into memory on every touch or repair.
    pub(crate) fn index_document(
        conn: &rusqlite::Connection,
        item_id: &str,
    ) -> DatabaseResult<Option<(String, i64)>> {
        use rusqlite::OptionalExtension;
        let row = conn
            .prepare_cached(
                "SELECT id, contentType, content, timestamp FROM items WHERE item_id = ?1",
            )?
            .query_row([item_id], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            })
            .optional()?;
        let Some((id, kind, mut text, timestamp)) = row else {
            return Ok(None);
        };
        if kind == "file" {
            let mut stmt = conn.prepare_cached(
                "SELECT filename, path FROM file_items WHERE itemId = ?1 ORDER BY ordinal, id",
            )?;
            let mut rows = stmt.query([id])?;
            while let Some(row) = rows.next()? {
                let filename: String = row.get(0)?;
                let path: String = row.get(1)?;
                write!(text, "\n{filename}\n{path}").unwrap();
            }
        }
        Ok(Some((
            text,
            parse_db_timestamp(&timestamp).unix_timestamp(),
        )))
    }

    pub(crate) fn get_prunable_ids(
        conn: &rusqlite::Connection,
        max_bytes: i64,
        keep_ratio: f64,
    ) -> DatabaseResult<Vec<(i64, String)>> {
        let current_size = Self::database_size_on(conn)?;
        if current_size <= max_bytes {
            return Ok(Vec::new());
        }

        let count: i64 = conn.query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))?;
        if count == 0 {
            return Ok(Vec::new());
        }

        let avg_item_size = current_size / count;
        if avg_item_size == 0 {
            return Ok(Vec::new());
        }
        let target_size = (max_bytes as f64 * keep_ratio) as i64;
        let items_to_delete =
            std::cmp::max(100, ((current_size - target_size) / avg_item_size) as usize);

        let mut stmt =
            conn.prepare("SELECT id, item_id FROM items ORDER BY timestamp ASC LIMIT ?1")?;
        let ids: Vec<(i64, String)> = stmt
            .query_map([items_to_delete as i64], |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;

        Ok(ids)
    }

    /// Delete exactly the given row IDs in one transaction (CASCADE handles children).
    /// Returns the number of rows actually deleted.
    pub fn delete_items_by_ids(&self, ids: &[i64]) -> DatabaseResult<usize> {
        if ids.is_empty() {
            return Ok(0);
        }

        let conn = self.get_conn()?;
        let tx = conn.unchecked_transaction()?;
        let deleted = Self::delete_items_on(&tx, ids)?;
        tx.commit()?;
        Ok(deleted)
    }

    pub(crate) fn delete_items_on(
        tx: &rusqlite::Transaction<'_>,
        ids: &[i64],
    ) -> DatabaseResult<usize> {
        let mut deleted = 0usize;
        // Batched to stay well under SQLite's bound-parameter limit.
        for chunk in ids.chunks(DELETE_BATCH_SIZE) {
            let placeholders = std::iter::repeat_n("?", chunk.len())
                .collect::<Vec<_>>()
                .join(",");
            let sql = format!("DELETE FROM items WHERE id IN ({})", placeholders);
            deleted += tx.execute(&sql, rusqlite::params_from_iter(chunk.iter()))?;
        }
        Ok(deleted)
    }

    /// Prefix matches for short queries, followed by a recent-item scan if needed.
    pub fn search_prefix_query(
        &self,
        query: &str,
        limit: usize,
        filter: ItemQueryFilter,
    ) -> DatabaseResult<Vec<(i64, String, i64)>> {
        let escaped = query.to_lowercase().replace('%', "\\%").replace('_', "\\_");
        let mut predicates = ItemPredicates::new(filter);
        predicates.push(
            r"content LIKE ? ESCAPE '\' COLLATE NOCASE",
            [format!("{escaped}%").into()],
        );
        self.short_query_candidates(limit, predicates)
    }

    /// Fetch recent items for short-query fallback scanning.
    pub fn fetch_recent_items_for_short_query(
        &self,
        limit: usize,
        filter: ItemQueryFilter,
    ) -> DatabaseResult<Vec<(i64, String, i64)>> {
        self.short_query_candidates(limit, ItemPredicates::new(filter))
    }

    fn short_query_candidates(
        &self,
        limit: usize,
        mut predicates: ItemPredicates,
    ) -> DatabaseResult<Vec<(i64, String, i64)>> {
        let conn = self.get_conn()?;
        let sql = format!(
            r#"SELECT id, content, CAST(strftime('%s', timestamp) AS INTEGER)
               FROM items {} ORDER BY timestamp DESC LIMIT ?"#,
            predicates.sql
        );
        let mut stmt = conn.prepare(&sql)?;
        predicates.params.push((limit as i64).into());
        let results = stmt
            .query_map(rusqlite::params_from_iter(predicates.params), |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?))
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(results)
    }

    pub fn add_tag(&self, item_id: i64, tag: ItemTag) -> DatabaseResult<()> {
        Self::add_tag_on(&*self.get_conn()?, item_id, tag)
    }

    pub(crate) fn add_tag_on(
        conn: &rusqlite::Connection,
        item_id: i64,
        tag: ItemTag,
    ) -> DatabaseResult<()> {
        conn.execute(
            "INSERT OR IGNORE INTO item_tags (itemId, tag) VALUES (?1, ?2)",
            params![item_id, tag.database_str()],
        )?;
        Ok(())
    }

    pub fn remove_tag(&self, item_id: i64, tag: ItemTag) -> DatabaseResult<()> {
        Self::remove_tag_on(&*self.get_conn()?, item_id, tag)
    }

    pub(crate) fn remove_tag_on(
        conn: &rusqlite::Connection,
        item_id: i64,
        tag: ItemTag,
    ) -> DatabaseResult<()> {
        conn.execute(
            "DELETE FROM item_tags WHERE itemId = ?1 AND tag = ?2",
            params![item_id, tag.database_str()],
        )?;
        Ok(())
    }

    pub fn get_tags_for_ids(
        &self,
        ids: &[i64],
    ) -> DatabaseResult<std::collections::HashMap<i64, Vec<ItemTag>>> {
        if ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }

        let conn = self.get_conn()?;
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT itemId, tag FROM item_tags WHERE itemId IN ({}) ORDER BY tag",
            placeholders
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<rusqlite::types::Value> = ids.iter().map(|&id| id.into()).collect();
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, String>(1)?))
        })?;

        let mut map: std::collections::HashMap<i64, Vec<ItemTag>> =
            std::collections::HashMap::new();
        for row in rows {
            let (id, tag) = row?;
            let tag = ItemTag::from_database_str(&tag).map_err(DatabaseError::InconsistentData)?;
            map.entry(id).or_default().push(tag);
        }

        Ok(map)
    }

    /// Resolve a string item_id to its numeric row ID.
    pub fn fetch_row_id_by_item_id(&self, item_id: &str) -> DatabaseResult<Option<i64>> {
        Self::fetch_row_id_by_item_id_on(&*self.get_conn()?, item_id)
    }

    pub(crate) fn fetch_row_id_by_item_id_on(
        conn: &rusqlite::Connection,
        item_id: &str,
    ) -> DatabaseResult<Option<i64>> {
        let result = conn.query_row(
            "SELECT id FROM items WHERE item_id = ?1",
            [item_id],
            |row| row.get(0),
        );
        match result {
            Ok(id) => Ok(Some(id)),
            Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
            Err(e) => Err(e.into()),
        }
    }

    /// Fetch full items by string item_ids, preserving the order of the input IDs.
    pub fn fetch_items_by_item_ids(&self, item_ids: &[String]) -> DatabaseResult<Vec<StoredItem>> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.get_conn()?;
        Self::fetch_items_by_item_ids_on_connection(&conn, item_ids)
    }

    /// Validate an outbound bulk transfer using SQL byte lengths before any full
    /// text or image payload is read into Rust memory. Accepted requests are then
    /// hydrated from the same read transaction, so validation and loading observe
    /// one database snapshot.
    pub(crate) fn fetch_items_for_transfer(
        &self,
        item_ids: &[String],
        limits: TransferFetchLimits,
    ) -> DatabaseResult<DatabaseTransferFetchOutcome> {
        if item_ids.is_empty() {
            return Ok(DatabaseTransferFetchOutcome::Accepted(Vec::new()));
        }
        if item_ids.len() > limits.maximum_item_count {
            return Ok(DatabaseTransferFetchOutcome::Rejected(
                TransferFetchRejection::TooManyItems,
            ));
        }

        let mut seen = HashSet::with_capacity(item_ids.len());
        for item_id in item_ids {
            if !seen.insert(item_id.as_str()) {
                return Ok(DatabaseTransferFetchOutcome::Rejected(
                    TransferFetchRejection::DuplicateItemId {
                        item_id: item_id.clone(),
                    },
                ));
            }
        }

        let conn = self.get_conn()?;
        let transaction = conn.unchecked_transaction()?;
        let footprints = Self::fetch_transfer_footprints(&transaction, item_ids)?;
        if let Some(rejection) = Self::validate_transfer_footprints(item_ids, &footprints, limits) {
            return Ok(DatabaseTransferFetchOutcome::Rejected(rejection));
        }

        let items = Self::fetch_transfer_items_on_connection(&transaction, item_ids)?;
        transaction.commit()?;
        Ok(DatabaseTransferFetchOutcome::Accepted(items))
    }

    fn validate_transfer_footprints(
        item_ids: &[String],
        footprints: &HashMap<String, TransferPayloadFootprint>,
        limits: TransferFetchLimits,
    ) -> Option<TransferFetchRejection> {
        let mut aggregate_byte_count = 0_u64;
        for item_id in item_ids {
            let Some(footprint) = footprints.get(item_id) else {
                return Some(TransferFetchRejection::MissingItem {
                    item_id: item_id.clone(),
                });
            };

            if footprint.text_byte_count > limits.maximum_text_byte_count {
                return Some(TransferFetchRejection::TextTooLarge {
                    item_id: item_id.clone(),
                });
            }
            if footprint.image_byte_count > limits.maximum_image_byte_count {
                return Some(TransferFetchRejection::ImageTooLarge {
                    item_id: item_id.clone(),
                });
            }

            for byte_count in [footprint.text_byte_count, footprint.image_byte_count] {
                aggregate_byte_count = match aggregate_byte_count.checked_add(byte_count) {
                    Some(total) if total <= limits.maximum_aggregate_byte_count => total,
                    _ => return Some(TransferFetchRejection::AggregateTooLarge),
                };
            }
        }
        None
    }

    fn fetch_transfer_footprints(
        conn: &rusqlite::Connection,
        item_ids: &[String],
    ) -> DatabaseResult<HashMap<String, TransferPayloadFootprint>> {
        let placeholders = item_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        // Files transfer as the first filename (or their display name when no
        // child row exists). `CAST(... AS BLOB)` makes SQLite's `length` report
        // UTF-8 bytes instead of Unicode scalar count for all textual payloads.
        let sql = format!(
            r#"SELECT i.item_id,
                      i.contentType,
                      length(CAST(
                        CASE WHEN i.contentType = 'file' THEN COALESCE(
                          (SELECT f.filename
                             FROM file_items f
                            WHERE f.itemId = i.id
                            ORDER BY f.ordinal
                            LIMIT 1),
                          i.content
                        ) ELSE i.content END
                      AS BLOB)) AS textByteCount,
                      CASE WHEN i.contentType = 'image'
                           THEN length(img.data)
                           ELSE 0
                       END AS imageByteCount
                 FROM items i
            LEFT JOIN image_items img ON img.itemId = i.id
                WHERE i.item_id IN ({})"#,
            placeholders
        );
        let params: Vec<rusqlite::types::Value> =
            item_ids.iter().map(|id| id.clone().into()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<i64>>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        })?;

        let mut footprints = HashMap::with_capacity(item_ids.len());
        for row in rows {
            let (item_id, content_type, raw_text_byte_count, raw_image_byte_count) = row?;
            let raw_text_byte_count = raw_text_byte_count.ok_or_else(|| {
                DatabaseError::InconsistentData(format!(
                    "{content_type} item {item_id} is missing its transfer text payload"
                ))
            })?;
            let raw_image_byte_count = raw_image_byte_count.ok_or_else(|| {
                DatabaseError::InconsistentData(format!(
                    "{content_type} item {item_id} is missing its transfer image payload"
                ))
            })?;
            let text_byte_count = u64::try_from(raw_text_byte_count).map_err(|_| {
                DatabaseError::InconsistentData(format!(
                    "{content_type} item {item_id} has a negative transfer text length"
                ))
            })?;
            let image_byte_count = u64::try_from(raw_image_byte_count).map_err(|_| {
                DatabaseError::InconsistentData(format!(
                    "{content_type} item {item_id} has a negative transfer image length"
                ))
            })?;
            footprints.insert(
                item_id,
                TransferPayloadFootprint {
                    text_byte_count,
                    image_byte_count,
                },
            );
        }
        Ok(footprints)
    }

    /// Hydrate only the bytes used by pasteboard/drag encoders. In particular,
    /// thumbnails, link metadata, source strings, bookmarks, paths, previews,
    /// and all file rows after the first filename never cross the FFI boundary.
    fn fetch_transfer_items_on_connection(
        conn: &rusqlite::Connection,
        item_ids: &[String],
    ) -> DatabaseResult<Vec<ClipboardItem>> {
        if item_ids.is_empty() {
            return Ok(Vec::new());
        }
        let placeholders = item_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            r#"SELECT i.item_id,
                      i.contentType,
                      CASE WHEN i.contentType = 'file' THEN COALESCE(
                        (SELECT f.filename
                           FROM file_items f
                          WHERE f.itemId = i.id
                          ORDER BY f.ordinal
                          LIMIT 1),
                        i.content
                      ) ELSE i.content END AS transferText,
                      i.colorRgba,
                      CASE WHEN i.contentType = 'image' THEN img.data ELSE NULL END,
                      CASE WHEN i.contentType = 'image' THEN img.is_animated ELSE NULL END
                 FROM items i
            LEFT JOIN image_items img ON img.itemId = i.id
                WHERE i.item_id IN ({})"#,
            placeholders
        );
        let params: Vec<rusqlite::types::Value> =
            item_ids.iter().map(|id| id.clone().into()).collect();
        let mut stmt = conn.prepare(&sql)?;
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<u32>>(3)?,
                row.get::<_, Option<Vec<u8>>>(4)?,
                row.get::<_, Option<i32>>(5)?,
            ))
        })?;

        let mut items_by_id = HashMap::with_capacity(item_ids.len());
        for row in rows {
            let (item_id, content_type, transfer_text, color_rgba, image_data, is_animated) = row?;
            let content = match content_type.as_str() {
                "color" => ClipboardContent::Color {
                    value: transfer_text,
                },
                "link" => ClipboardContent::Link {
                    url: transfer_text,
                    metadata_state: LinkMetadataState::Pending,
                },
                "image" => ClipboardContent::Image {
                    data: image_data.ok_or_else(|| {
                        DatabaseError::InconsistentData(format!(
                            "image item {item_id} is missing its image payload"
                        ))
                    })?,
                    description: transfer_text,
                    is_animated: is_animated.ok_or_else(|| {
                        DatabaseError::InconsistentData(format!(
                            "image item {item_id} is missing its animation flag"
                        ))
                    })? != 0,
                },
                "file" => ClipboardContent::File {
                    display_name: transfer_text.clone(),
                    files: vec![FileEntry {
                        path: String::new(),
                        filename: transfer_text,
                        file_size: 0,
                        uti: "public.data".to_string(),
                        bookmark_data: Vec::new(),
                        file_status: FileStatus::Available,
                        preview: FilePreviewSnapshot::not_captured(),
                    }],
                },
                _ => ClipboardContent::Text {
                    value: transfer_text,
                },
            };
            let icon = ItemIcon::from_database(&content_type, color_rgba, None);
            let item = ClipboardItem {
                item_metadata: ItemMetadata {
                    item_id: item_id.clone(),
                    icon,
                    source_app: None,
                    source_app_bundle_id: None,
                    timestamp_unix: 0,
                    tags: Vec::new(),
                },
                content,
            };
            items_by_id.insert(item_id, item);
        }

        let mut ordered_items = Vec::with_capacity(item_ids.len());
        for item_id in item_ids {
            let item = items_by_id.remove(item_id).ok_or_else(|| {
                DatabaseError::InconsistentData(format!(
                    "transfer item {item_id} disappeared inside its read transaction"
                ))
            })?;
            ordered_items.push(item);
        }
        Ok(ordered_items)
    }

    fn fetch_items_by_item_ids_on_connection(
        conn: &rusqlite::Connection,
        item_ids: &[String],
    ) -> DatabaseResult<Vec<StoredItem>> {
        let placeholders = item_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT id, contentType, contentHash, content, timestamp, sourceApp, sourceAppBundleId, thumbnail, colorRgba, item_id FROM items WHERE item_id IN ({})",
            placeholders
        );

        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<rusqlite::types::Value> =
            item_ids.iter().map(|id| id.clone().into()).collect();
        let mut items: Vec<StoredItem> = stmt
            .query_map(rusqlite::params_from_iter(params), Self::row_to_base_item)?
            .collect::<Result<Vec<_>, _>>()?;

        for item in &mut items {
            if let Some(id) = item.id {
                Self::populate_child_content(&conn, item, id)?;
            }
        }

        let id_to_item: std::collections::HashMap<String, StoredItem> = items
            .into_iter()
            .map(|item| (item.item_id.clone(), item))
            .collect();

        Ok(item_ids
            .iter()
            .filter_map(|id| id_to_item.get(id).cloned())
            .collect())
    }

    /// Get tags for items keyed by string item_id.
    pub fn get_tags_for_item_ids(
        &self,
        item_ids: &[String],
    ) -> DatabaseResult<std::collections::HashMap<String, Vec<ItemTag>>> {
        if item_ids.is_empty() {
            return Ok(std::collections::HashMap::new());
        }

        let conn = self.get_conn()?;
        let placeholders = item_ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT i.item_id, t.tag FROM item_tags t JOIN items i ON i.id = t.itemId WHERE i.item_id IN ({}) ORDER BY t.tag",
            placeholders
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<rusqlite::types::Value> =
            item_ids.iter().map(|id| id.clone().into()).collect();
        let rows = stmt.query_map(rusqlite::params_from_iter(params), |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;

        let mut map: std::collections::HashMap<String, Vec<ItemTag>> =
            std::collections::HashMap::new();
        for row in rows {
            let (id, tag) = row?;
            let tag = ItemTag::from_database_str(&tag).map_err(DatabaseError::InconsistentData)?;
            map.entry(id).or_default().push(tag);
        }

        Ok(map)
    }

    pub fn filter_ids_by_tag(&self, ids: &[i64], tag: ItemTag) -> DatabaseResult<Vec<i64>> {
        if ids.is_empty() {
            return Ok(Vec::new());
        }

        let conn = self.get_conn()?;
        let placeholders = ids.iter().map(|_| "?").collect::<Vec<_>>().join(",");
        let sql = format!(
            "SELECT itemId FROM item_tags WHERE tag = ? AND itemId IN ({})",
            placeholders
        );
        let mut params: Vec<rusqlite::types::Value> = vec![tag.database_str().to_string().into()];
        params.extend(ids.iter().map(|&id| rusqlite::types::Value::from(id)));
        let mut stmt = conn.prepare(&sql)?;
        let result: Vec<i64> = stmt
            .query_map(rusqlite::params_from_iter(params), |row| row.get(0))?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(result)
    }

    /// Read base item fields from a row (no child table data yet).
    /// Content is populated with a placeholder — call `populate_child_content` after.
    fn row_to_base_item(row: &rusqlite::Row) -> rusqlite::Result<StoredItem> {
        let id: i64 = row.get(0)?;
        let content_type: String = row.get(1)?;
        let content_hash: String = row.get(2)?;
        let content_text: String = row.get(3)?;
        let timestamp_str: String = row.get(4)?;
        let source_app: Option<String> = row.get(5)?;
        let source_app_bundle_id: Option<String> = row.get(6)?;
        let thumbnail: Option<Vec<u8>> = row.get(7)?;
        let color_rgba: Option<u32> = row.get(8)?;
        let item_id: String = row.get(9)?;

        let timestamp = parse_db_timestamp(&timestamp_str);

        // Placeholder content — will be replaced by populate_child_content
        let content = match content_type.as_str() {
            "color" => ClipboardContent::Color {
                value: content_text,
            },
            "image" => ClipboardContent::Image {
                data: Vec::new(),
                description: content_text,
                is_animated: false,
            },
            "link" => ClipboardContent::Link {
                url: content_text,
                metadata_state: LinkMetadataState::Pending,
            },
            "file" => ClipboardContent::File {
                display_name: content_text,
                files: Vec::new(),
            },
            _ => ClipboardContent::Text {
                value: content_text,
            },
        };

        Ok(StoredItem {
            id: Some(id),
            item_id,
            content,
            content_hash,
            timestamp_unix: timestamp.unix_timestamp(),
            source_app,
            source_app_bundle_id,
            thumbnail,
            color_rgba,
        })
    }

    /// Populate the child table content for a StoredItem.
    /// Must be called after `row_to_base_item` to fill in type-specific data.
    fn populate_child_content(
        conn: &rusqlite::Connection,
        item: &mut StoredItem,
        item_id: i64,
    ) -> DatabaseResult<()> {
        match &item.content {
            ClipboardContent::Image { description, .. } => {
                let description = description.clone();
                let (data, is_animated): (Vec<u8>, bool) = conn
                    .query_row(
                        "SELECT data, is_animated FROM image_items WHERE itemId = ?1",
                        [item_id],
                        |row| {
                            let data: Vec<u8> = row.get(0)?;
                            let is_animated: i32 = row.get(1)?;
                            Ok((data, is_animated != 0))
                        },
                    )
                    .map_err(|error| match error {
                        rusqlite::Error::QueryReturnedNoRows => DatabaseError::InconsistentData(
                            format!("image item {item_id} is missing its image_items child row"),
                        ),
                        other => DatabaseError::Sqlite(other),
                    })?;
                item.content = ClipboardContent::Image {
                    data,
                    description,
                    is_animated,
                };
            }
            ClipboardContent::Link { url, .. } => {
                let url = url.clone();
                let result = conn.query_row(
                    "SELECT title, description FROM link_items WHERE itemId = ?1",
                    [item_id],
                    |row| {
                        let title: Option<String> = row.get(0)?;
                        let desc: Option<String> = row.get(1)?;
                        Ok((title, desc))
                    },
                );
                let metadata_state = match result {
                    Ok((title, desc)) => LinkMetadataState::from_database(
                        title.as_deref(),
                        desc.as_deref(),
                        item.thumbnail.take(),
                    )
                    .map_err(|message| {
                        DatabaseError::InconsistentData(format!(
                            "link item {item_id} has invalid metadata state: {message}"
                        ))
                    })?,
                    Err(rusqlite::Error::QueryReturnedNoRows) => {
                        return Err(DatabaseError::InconsistentData(format!(
                            "link item {item_id} is missing its link_items child row"
                        )));
                    }
                    Err(other) => return Err(DatabaseError::Sqlite(other)),
                };
                item.content = ClipboardContent::Link {
                    url,
                    metadata_state,
                };
            }
            ClipboardContent::File { display_name, .. } => {
                let display_name = display_name.clone();
                let mut stmt = conn.prepare(
                    "SELECT path, filename, fileSize, uti, bookmarkData, fileStatus, previewKind, previewReason, previewText, previewData, previewTruncated FROM file_items WHERE itemId = ?1 ORDER BY ordinal"
                )?;
                let rows = stmt.query_map([item_id], |row| {
                    let path: String = row.get(0)?;
                    let filename: String = row.get(1)?;
                    let file_size: i64 = row.get(2)?;
                    let uti: String = row.get(3)?;
                    let bookmark_data: Vec<u8> = row.get(4)?;
                    let file_status_str: String = row.get(5)?;
                    let preview_truncated: i32 = row.get(10)?;
                    Ok(FileEntryRow {
                        path,
                        filename,
                        file_size: file_size as u64,
                        uti,
                        bookmark_data,
                        file_status: FileStatus::from_database_str(&file_status_str),
                        preview_kind: row.get(6)?,
                        preview_reason: row.get(7)?,
                        preview_text: row.get(8)?,
                        preview_data: row.get(9)?,
                        preview_truncated: preview_truncated != 0,
                    })
                })?;
                let mut files = Vec::new();
                for row in rows {
                    let row = row?;
                    let preview = FilePreviewSnapshot::from_database(
                        &row.preview_kind,
                        row.preview_reason.as_deref(),
                        row.preview_text,
                        row.preview_data,
                        row.preview_truncated,
                    )
                    .map_err(|message| {
                        DatabaseError::InconsistentData(format!(
                            "file item {item_id} has invalid preview state: {message}"
                        ))
                    })?;
                    files.push(FileEntry {
                        path: row.path,
                        filename: row.filename,
                        file_size: row.file_size,
                        uti: row.uti,
                        bookmark_data: row.bookmark_data,
                        file_status: row.file_status,
                        preview,
                    });
                }
                item.content = ClipboardContent::File {
                    display_name,
                    files,
                };
            }
            // Text, Color, Email, Phone — content_text from items is sufficient
            _ => {}
        }
        Ok(())
    }

    /// Convert a database row to raw row metadata; excerpt formatting is deferred to caller.
    fn row_to_raw_row_metadata(row: &rusqlite::Row) -> rusqlite::Result<RawRowMetadata> {
        let _id: i64 = row.get(0)?;
        let content: String = row.get(1)?;
        let content_type: Option<String> = row.get(2)?;
        let timestamp_str: String = row.get(3)?;
        let source_app: Option<String> = row.get(4)?;
        let source_app_bundle_id: Option<String> = row.get(5)?;
        let thumbnail: Option<Vec<u8>> = row.get(6)?;
        let color_rgba: Option<u32> = row.get(7)?;
        let item_id: String = row.get(8)?;

        let timestamp = parse_db_timestamp(&timestamp_str);
        let db_type = content_type.as_deref().unwrap_or("text");

        let icon = ItemIcon::from_database(db_type, color_rgba, thumbnail);

        Ok(RawRowMetadata {
            content_prefix: content,
            item_metadata: ItemMetadata {
                item_id,
                icon,
                source_app,
                source_app_bundle_id,
                timestamp_unix: timestamp.unix_timestamp(),
                tags: Vec::new(),
            },
        })
    }

    fn row_to_raw_search_row_metadata(
        row: &rusqlite::Row,
    ) -> rusqlite::Result<RawSearchRowMetadata> {
        let content_hash: String = row.get(0)?;
        let content_prefix: String = row.get(1)?;
        let db_type = row
            .get::<_, Option<String>>(2)?
            .unwrap_or_else(|| "text".to_string());
        let timestamp_str: String = row.get(3)?;
        let source_app: Option<String> = row.get(4)?;
        let source_app_bundle_id: Option<String> = row.get(5)?;
        let thumbnail: Option<Vec<u8>> = row.get(6)?;
        let color_rgba: Option<u32> = row.get(7)?;
        let item_id: String = row.get(8)?;

        let timestamp = parse_db_timestamp(&timestamp_str);
        let icon = ItemIcon::from_database(&db_type, color_rgba, thumbnail);

        Ok(RawSearchRowMetadata {
            content_hash,
            db_type,
            row_metadata: RawRowMetadata {
                content_prefix,
                item_metadata: ItemMetadata {
                    item_id,
                    icon,
                    source_app,
                    source_app_bundle_id,
                    timestamp_unix: timestamp.unix_timestamp(),
                    tags: Vec::new(),
                },
            },
        })
    }
}

// The lifecycle lock and r2d2 pool are both `Send + Sync`, so `Database`
// auto-derives those guarantees without an unsafe implementation.

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::NamedTempFile;

    fn transfer_limits(
        maximum_item_count: usize,
        maximum_text_byte_count: u64,
        maximum_image_byte_count: u64,
        maximum_aggregate_byte_count: u64,
    ) -> TransferFetchLimits {
        TransferFetchLimits {
            maximum_item_count,
            maximum_text_byte_count,
            maximum_image_byte_count,
            maximum_aggregate_byte_count,
        }
    }

    fn insert_text(db: &Database, value: &str) -> String {
        let item = StoredItem::new_text(value.to_string(), None, None);
        let item_id = item.item_id.clone();
        db.insert_item(&item).unwrap();
        item_id
    }

    #[test]
    fn transfer_fetch_hydrates_only_after_preflight_and_preserves_requested_order() {
        let db = Database::open_in_memory().unwrap();
        let first_id = insert_text(&db, "first");
        let second_id = insert_text(&db, "second");
        let requested = vec![second_id.clone(), first_id.clone()];

        let outcome = db
            .fetch_items_for_transfer(&requested, transfer_limits(50, 10, 50, 50))
            .unwrap();
        let DatabaseTransferFetchOutcome::Accepted(items) = outcome else {
            panic!("expected accepted transfer fetch");
        };

        assert_eq!(
            items
                .iter()
                .map(|item| item.item_metadata.item_id.as_str())
                .collect::<Vec<_>>(),
            [second_id.as_str(), first_id.as_str()]
        );
    }

    #[test]
    fn transfer_fetch_rejects_duplicate_missing_and_excess_item_ids_atomically() {
        let db = Database::open_in_memory().unwrap();
        let item_id = insert_text(&db, "present");
        let limits = transfer_limits(2, 100, 100, 100);

        let duplicate = db
            .fetch_items_for_transfer(&[item_id.clone(), item_id.clone()], limits)
            .unwrap();
        assert!(matches!(
            duplicate,
            DatabaseTransferFetchOutcome::Rejected(TransferFetchRejection::DuplicateItemId { .. })
        ));

        let missing = db
            .fetch_items_for_transfer(&[item_id.clone(), "missing".to_string()], limits)
            .unwrap();
        assert!(matches!(
            missing,
            DatabaseTransferFetchOutcome::Rejected(TransferFetchRejection::MissingItem { item_id })
                if item_id == "missing"
        ));

        let too_many = db
            .fetch_items_for_transfer(
                &[item_id, "missing-1".to_string(), "missing-2".to_string()],
                limits,
            )
            .unwrap();
        assert!(matches!(
            too_many,
            DatabaseTransferFetchOutcome::Rejected(TransferFetchRejection::TooManyItems)
        ));
    }

    #[test]
    fn transfer_fetch_rejects_oversized_text_before_attempting_to_hydrate_it() {
        let db = Database::open_in_memory().unwrap();
        let item_id = insert_text(&db, "safe");
        let conn = db.get_conn().unwrap();
        // Invalid UTF-8 would make `row_to_base_item` fail if the full `content`
        // column were read. Its byte length can still be rejected safely first.
        conn.execute(
            "UPDATE items SET content = X'FFFFFFFF' WHERE item_id = ?1",
            [&item_id],
        )
        .unwrap();
        drop(conn);

        let outcome = db
            .fetch_items_for_transfer(
                std::slice::from_ref(&item_id),
                transfer_limits(50, 3, 50, 50),
            )
            .unwrap();
        assert!(matches!(
            outcome,
            DatabaseTransferFetchOutcome::Rejected(TransferFetchRejection::TextTooLarge {
                item_id: rejected_id
            }) if rejected_id == item_id
        ));
    }

    #[test]
    fn transfer_fetch_applies_image_and_aggregate_limits() {
        let db = Database::open_in_memory().unwrap();
        let image = StoredItem::new_image_with_thumbnail(
            vec![1, 2, 3, 4],
            Some(vec![9; 100]),
            None,
            None,
            false,
        );
        let image_id = image.item_id.clone();
        db.insert_item(&image).unwrap();

        let accepted = db
            .fetch_items_for_transfer(
                std::slice::from_ref(&image_id),
                transfer_limits(50, 100, 100, 9),
            )
            .unwrap();
        let DatabaseTransferFetchOutcome::Accepted(items) = accepted else {
            panic!("thumbnail bytes must not enter the transfer projection");
        };
        assert!(matches!(
            items[0].item_metadata.icon,
            ItemIcon::Symbol {
                icon_type: crate::interface::IconType::Image
            }
        ));

        let oversized_image = db
            .fetch_items_for_transfer(
                std::slice::from_ref(&image_id),
                transfer_limits(50, 100, 3, 100),
            )
            .unwrap();
        assert!(matches!(
            oversized_image,
            DatabaseTransferFetchOutcome::Rejected(TransferFetchRejection::ImageTooLarge { .. })
        ));

        let text_id = insert_text(&db, "ab");
        let aggregate = db
            .fetch_items_for_transfer(&[image_id, text_id], transfer_limits(50, 100, 100, 5))
            .unwrap();
        assert!(matches!(
            aggregate,
            DatabaseTransferFetchOutcome::Rejected(TransferFetchRejection::AggregateTooLarge)
        ));
    }

    #[test]
    fn transfer_fetch_projects_only_first_filename_not_file_child_payloads() {
        let db = Database::open_in_memory().unwrap();
        let file = StoredItem::new_files(
            vec![
                crate::interface::NewFileInput {
                    path: "/private/large-first".to_string(),
                    filename: "first.txt".to_string(),
                    file_size: 1_000_000,
                    uti: "public.text".to_string(),
                    bookmark_data: vec![7; 128],
                    preview: FilePreviewSnapshot::Image {
                        preview_data: vec![8; 128],
                    },
                },
                crate::interface::NewFileInput {
                    path: "/private/large-second".to_string(),
                    filename: "second.txt".to_string(),
                    file_size: 1_000_000,
                    uti: "public.text".to_string(),
                    bookmark_data: vec![9; 128],
                    preview: FilePreviewSnapshot::Image {
                        preview_data: vec![10; 128],
                    },
                },
            ],
            None,
            None,
        );
        let file_id = file.item_id.clone();
        db.insert_item(&file).unwrap();

        let outcome = db
            .fetch_items_for_transfer(
                std::slice::from_ref(&file_id),
                transfer_limits(50, 9, 100, 9),
            )
            .unwrap();
        let DatabaseTransferFetchOutcome::Accepted(items) = outcome else {
            panic!("only the nine-byte first filename should count");
        };
        let ClipboardContent::File { files, .. } = &items[0].content else {
            panic!("expected file transfer content");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].filename, "first.txt");
        assert!(files[0].path.is_empty());
        assert!(files[0].bookmark_data.is_empty());
        assert!(matches!(
            files[0].preview,
            FilePreviewSnapshot::Unavailable { .. }
        ));
    }

    #[test]
    fn transfer_aggregate_validation_rejects_integer_overflow() {
        let item_ids = vec!["first".to_string(), "second".to_string()];
        let footprints = HashMap::from([
            (
                item_ids[0].clone(),
                TransferPayloadFootprint {
                    text_byte_count: 0,
                    image_byte_count: u64::MAX,
                },
            ),
            (
                item_ids[1].clone(),
                TransferPayloadFootprint {
                    text_byte_count: 0,
                    image_byte_count: 1,
                },
            ),
        ]);

        assert_eq!(
            Database::validate_transfer_footprints(
                &item_ids,
                &footprints,
                transfer_limits(50, u64::MAX, u64::MAX, u64::MAX),
            ),
            Some(TransferFetchRejection::AggregateTooLarge)
        );
    }

    #[test]
    fn pool_is_eager_and_terminal_close_releases_it() {
        let file = NamedTempFile::new().unwrap();
        let db = Database::open(file.path()).unwrap();
        let pool = db.pool().unwrap();
        assert_eq!(pool.max_size(), DATABASE_POOL_SIZE);
        assert_eq!(pool.min_idle(), Some(DATABASE_POOL_SIZE));
        assert!(!pool.test_on_check_out());
        assert_eq!(pool.state().connections, DATABASE_POOL_SIZE);
        assert_eq!(pool.state().idle_connections, DATABASE_POOL_SIZE);
        let conn = db.get_conn().unwrap();

        #[cfg(target_os = "ios")]
        assert!(conn
            .db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE)
            .unwrap());
        drop(conn);
        drop(pool);

        db.close_for_suspend();
        assert!(matches!(db.pool(), Err(DatabaseError::Suspended)));
    }

    fn seed_base_item(
        db: &Database,
        content_type: &str,
        content: &str,
        thumbnail: Option<Vec<u8>>,
    ) -> i64 {
        let conn = db.get_conn().unwrap();
        let item_id = uuid::Uuid::new_v4().to_string();
        conn.execute(
            "INSERT INTO items (item_id, contentType, contentHash, content, timestamp, thumbnail) VALUES (?1, ?2, ?3, ?4, '2026-01-01 00:00:00', ?5)",
            params![item_id, content_type, format!("hash-{content_type}-{content}"), content, thumbnail],
        )
        .unwrap();
        conn.last_insert_rowid()
    }

    #[test]
    fn test_missing_image_child_row_is_inconsistency() {
        let db = Database::open_in_memory().unwrap();
        let item_id = seed_base_item(&db, "image", "Image", None);

        let result = db.fetch_items_by_ids(&[item_id]);
        assert!(matches!(
            result,
            Err(DatabaseError::InconsistentData(message))
            if message.contains("missing its image_items child row")
        ));
    }

    #[test]
    fn test_missing_link_child_row_is_inconsistency() {
        let db = Database::open_in_memory().unwrap();
        let item_id = seed_base_item(&db, "link", "https://example.com", None);

        let result = db.fetch_items_by_ids(&[item_id]);
        assert!(matches!(
            result,
            Err(DatabaseError::InconsistentData(message))
            if message.contains("missing its link_items child row")
        ));
    }

    #[test]
    fn migration_repairs_image_only_links_but_preserves_failed_fetches() {
        let file = NamedTempFile::new().unwrap();
        {
            let db = Database::open(file.path()).unwrap();
            let image = seed_base_item(&db, "link", "https://example.com/image", Some(vec![7]));
            let failed = seed_base_item(&db, "link", "https://example.com/failure", None);
            let conn = db.get_conn().unwrap();
            conn.execute(
                "INSERT INTO link_items (itemId, url, title, description)
                 SELECT id, content, '', CASE WHEN id = ?1 THEN 'Caption' END
                 FROM items WHERE id IN (?1, ?2)",
                params![image, failed],
            )
            .unwrap();
            set_user_version(&conn, 1).unwrap();
        }
        let db = Database::open(file.path()).unwrap();
        let items = db.fetch_all_items().unwrap();
        assert_eq!(items.len(), 2);
        for item in items {
            let ClipboardContent::Link {
                url,
                metadata_state,
            } = item.content
            else {
                panic!("expected link");
            };
            let expected = if url.ends_with("/image") {
                LinkMetadataState::Loaded {
                    payload: crate::interface::LinkMetadataPayload::ImageOnly {
                        image_data: vec![7],
                        description: Some("Caption".into()),
                    },
                }
            } else {
                LinkMetadataState::Failed
            };
            assert_eq!(metadata_state, expected);
        }
    }

    #[test]
    fn test_invalid_link_metadata_shape_is_inconsistency() {
        let db = Database::open_in_memory().unwrap();
        let item_id = seed_base_item(&db, "link", "https://example.com", None);
        let conn = db.get_conn().unwrap();
        conn.execute(
            "INSERT INTO link_items (itemId, url, title, description) VALUES (?1, ?2, ?3, ?4)",
            params![item_id, "https://example.com", "", "dangling"],
        )
        .unwrap();
        drop(conn);

        let result = db.fetch_items_by_ids(&[item_id]);
        match result {
            Err(DatabaseError::InconsistentData(message)) => {
                assert!(message.contains("link item"));
            }
            other => panic!("expected inconsistency error, got {other:?}"),
        }
    }

    #[test]
    fn test_fetch_browse_row_metadata_preview_handles_large_leading_whitespace() {
        let db = Database::open_in_memory().unwrap();
        let content = format!("{}Hello world", " \n\t".repeat(2_000));
        seed_base_item(&db, "text", &content, None);

        let (items, total_count) = db
            .fetch_browse_row_metadata(
                None,
                1,
                ItemQueryFilter::All,
                ListPresentationProfile::CompactRow,
            )
            .unwrap();
        let items = items.hydrate(&db).unwrap();

        assert_eq!(total_count, 1);
        assert_eq!(items.len(), 1);
        assert_eq!(
            items[0].baseline_excerpt.text,
            generate_preview_for_profile(&content, ListPresentationProfile::CompactRow)
        );
    }

    #[test]
    fn test_new_schema_requires_non_null_item_id() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.get_conn().unwrap();
        assert!(table_column_not_null(&conn, "items", "item_id").unwrap());
    }

    #[test]
    fn test_fresh_database_is_stamped_at_current_schema_version() {
        let db = Database::open_in_memory().unwrap();
        let conn = db.get_conn().unwrap();
        assert_eq!(read_user_version(&conn).unwrap(), SCHEMA_VERSION);
    }

    #[test]
    fn test_migrations_run_once_and_are_skipped_on_reopen() {
        let temp = NamedTempFile::new().unwrap();
        {
            let db = Database::open(temp.path()).unwrap();
            let conn = db.get_conn().unwrap();
            assert_eq!(read_user_version(&conn).unwrap(), SCHEMA_VERSION);
        }

        // A reopen must not re-run the ladder. Seed a row whose description
        // the 0->1 "Image: " rewrite would touch if it ran again, and assert
        // it survives untouched.
        {
            let conn = rusqlite::Connection::open(temp.path()).unwrap();
            conn.execute(
                "INSERT INTO items (item_id, contentType, contentHash, content, timestamp)
                 VALUES ('reopen-image', 'image', 'hash-reopen', 'Image: a cat', '2026-01-01 00:00:00')",
                [],
            )
            .unwrap();
        }

        let db = Database::open(temp.path()).unwrap();
        let conn = db.get_conn().unwrap();
        assert_eq!(read_user_version(&conn).unwrap(), SCHEMA_VERSION);
        let content: String = conn
            .query_row(
                "SELECT content FROM items WHERE item_id = 'reopen-image'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            content, "Image: a cat",
            "the 0->1 migration must not re-run on reopen"
        );
    }

    #[test]
    fn test_legacy_database_is_upgraded_to_current_schema_version() {
        let temp = NamedTempFile::new().unwrap();
        {
            let conn = rusqlite::Connection::open(temp.path()).unwrap();
            conn.execute_batch(
                r#"
                PRAGMA foreign_keys=ON;
                CREATE TABLE items (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    contentType TEXT NOT NULL,
                    contentHash TEXT NOT NULL,
                    content TEXT NOT NULL,
                    timestamp TEXT NOT NULL,
                    sourceApp TEXT,
                    sourceAppBundleId TEXT,
                    thumbnail BLOB,
                    colorRgba INTEGER
                );
                INSERT INTO items (id, contentType, contentHash, content, timestamp)
                VALUES (1, 'text', 'hash-legacy', 'legacy', '2026-01-01 00:00:00');
                "#,
            )
            .unwrap();
            // Legacy databases predate `user_version` and so report 0.
            assert_eq!(read_user_version(&conn).unwrap(), 0);
        }

        let db = Database::open(temp.path()).unwrap();
        let conn = db.get_conn().unwrap();
        assert_eq!(read_user_version(&conn).unwrap(), SCHEMA_VERSION);
        assert!(table_column_not_null(&conn, "items", "item_id").unwrap());
    }

    #[test]
    fn test_database_from_the_future_is_rejected() {
        let temp = NamedTempFile::new().unwrap();
        {
            let conn = rusqlite::Connection::open(temp.path()).unwrap();
            conn.execute_batch(&format!("PRAGMA user_version = {}", SCHEMA_VERSION + 1))
                .unwrap();
        }

        match Database::open(temp.path()).err() {
            Some(DatabaseError::InconsistentData(message)) => {
                assert!(message.contains("newer than this build supports"));
            }
            other => panic!("expected a future-version rejection, got {other:?}"),
        }
    }

    #[test]
    fn test_delete_items_by_ids_deletes_exactly_the_given_rows() {
        let db = Database::open_in_memory().unwrap();
        let keep = seed_base_item(&db, "text", "keep me", None);
        let drop_a = seed_base_item(&db, "text", "drop a", None);
        let drop_b = seed_base_item(&db, "text", "drop b", None);

        let deleted = db.delete_items_by_ids(&[drop_a, drop_b]).unwrap();
        assert_eq!(deleted, 2);

        let remaining = db.fetch_all_item_ids().unwrap();
        assert_eq!(remaining, vec![keep]);

        // Empty input is a no-op, not an error.
        assert_eq!(db.delete_items_by_ids(&[]).unwrap(), 0);
    }

    #[test]
    fn sqlite_timestamps_preserve_existing_fractional_precision() {
        for (text, nanosecond) in [
            ("2026-03-28 17:44:11", 0),
            ("2026-03-28 17:44:11.003", 3_000_000),
            ("2026-03-28 17:44:11.003100", 3_100_000),
            ("2026-03-28 17:44:11.003100045", 3_100_045),
        ] {
            let timestamp = parse_db_timestamp(text);
            assert_eq!(timestamp.unix_timestamp(), 1_774_719_851);
            assert_eq!(timestamp.nanosecond(), nanosecond);
            assert_eq!(format_db_timestamp(timestamp), text);
        }
    }

    #[test]
    fn test_deleted_image_pages_stop_counting_and_can_be_reclaimed() {
        let temp = NamedTempFile::new().unwrap();
        let db = Database::open(temp.path()).unwrap();
        let keep = seed_base_item(&db, "text", "keep me", None);
        let baseline = db.database_size().unwrap();
        let image_bytes = 5 * 1024 * 1024;
        let image =
            StoredItem::new_image_with_thumbnail(vec![1; image_bytes], None, None, None, false);
        let id = db.insert_item(&image).unwrap();
        assert!(db.database_size().unwrap() >= baseline + image_bytes as i64);
        db.get_conn()
            .unwrap()
            .execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
        let allocated = temp.as_file().metadata().unwrap().len();

        db.delete_item(id).unwrap();
        assert!(db.database_size().unwrap() < baseline + 64 * 1024);
        assert_eq!(temp.as_file().metadata().unwrap().len(), allocated);
        db.reclaim_unused_space().unwrap();
        assert!(temp.as_file().metadata().unwrap().len() < allocated);
        assert_eq!(db.fetch_all_item_ids().unwrap(), vec![keep]);
    }

    #[test]
    fn test_legacy_items_table_without_item_id_is_migrated() {
        let temp = NamedTempFile::new().unwrap();
        {
            let conn = rusqlite::Connection::open(temp.path()).unwrap();
            conn.execute_batch(
                r#"
                PRAGMA foreign_keys=ON;
                CREATE TABLE items (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    contentType TEXT NOT NULL,
                    contentHash TEXT NOT NULL,
                    content TEXT NOT NULL,
                    timestamp TEXT NOT NULL,
                    sourceApp TEXT,
                    sourceAppBundleId TEXT,
                    thumbnail BLOB,
                    colorRgba INTEGER
                );
                CREATE TABLE text_items (
                    itemId INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
                    value TEXT NOT NULL
                );
                INSERT INTO items (id, contentType, contentHash, content, timestamp)
                VALUES (1, 'text', 'hash-text-legacy', 'legacy text', '2026-01-01 00:00:00');
                INSERT INTO text_items (itemId, value) VALUES (1, 'legacy text');
                "#,
            )
            .unwrap();
        }

        let db = Database::open(temp.path()).unwrap();
        let conn = db.get_conn().unwrap();
        assert!(table_column_not_null(&conn, "items", "item_id").unwrap());

        let item_ids: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT item_id FROM items ORDER BY id")
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        drop(conn);

        assert_eq!(item_ids.len(), 1);
        assert!(!item_ids[0].is_empty());
        let items = db.fetch_items_by_item_ids(&item_ids).unwrap();
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].content.text_content(), "legacy text");
    }

    #[test]
    fn test_legacy_image_descriptions_are_prefixed() {
        let temp = NamedTempFile::new().unwrap();
        {
            let conn = rusqlite::Connection::open(temp.path()).unwrap();
            conn.execute_batch(
                r#"
                PRAGMA foreign_keys=ON;
                CREATE TABLE items (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    contentType TEXT NOT NULL,
                    contentHash TEXT NOT NULL,
                    content TEXT NOT NULL,
                    timestamp TEXT NOT NULL,
                    sourceApp TEXT,
                    sourceAppBundleId TEXT,
                    thumbnail BLOB,
                    colorRgba INTEGER
                );
                CREATE TABLE image_items (
                    itemId INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
                    data BLOB NOT NULL,
                    description TEXT NOT NULL DEFAULT 'Image'
                );
                -- A titled image (gets the prefix), an untitled one (left bare),
                -- and one already prefixed (must not be doubled).
                INSERT INTO items (id, contentType, contentHash, content, timestamp) VALUES
                    (1, 'image', 'hash-titled', 'a red bicycle', '2026-01-01 00:00:00'),
                    (2, 'image', 'hash-untitled', 'Image', '2026-01-01 00:00:01'),
                    (3, 'image', 'hash-prefixed', 'Image: a cat', '2026-01-01 00:00:02');
                INSERT INTO image_items (itemId, data, description) VALUES
                    (1, X'89504E47', 'a red bicycle'),
                    (2, X'89504E47', 'Image'),
                    (3, X'89504E47', 'Image: a cat');
                "#,
            )
            .unwrap();
        }

        let db = Database::open(temp.path()).unwrap();
        let conn = db.get_conn().unwrap();

        let content = |id: i64| -> String {
            conn.query_row("SELECT content FROM items WHERE id = ?1", [id], |r| {
                r.get(0)
            })
            .unwrap()
        };
        let description = |id: i64| -> String {
            conn.query_row(
                "SELECT description FROM image_items WHERE itemId = ?1",
                [id],
                |r| r.get(0),
            )
            .unwrap()
        };

        assert_eq!(content(1), "Image: a red bicycle");
        assert_eq!(description(1), "Image: a red bicycle");
        assert_eq!(content(2), "Image");
        assert_eq!(description(2), "Image");
        assert_eq!(content(3), "Image: a cat");
        assert_eq!(description(3), "Image: a cat");
    }

    #[test]
    fn test_pinned_item_tags_are_migrated_to_bookmarks() {
        let temp = NamedTempFile::new().unwrap();
        {
            let conn = rusqlite::Connection::open(temp.path()).unwrap();
            conn.execute_batch(
                r#"
                PRAGMA foreign_keys=ON;
                CREATE TABLE items (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    item_id TEXT NOT NULL UNIQUE,
                    contentType TEXT NOT NULL,
                    contentHash TEXT NOT NULL,
                    content TEXT NOT NULL,
                    timestamp TEXT NOT NULL,
                    sourceApp TEXT,
                    sourceAppBundleId TEXT,
                    thumbnail BLOB,
                    colorRgba INTEGER
                );
                CREATE TABLE text_items (
                    itemId INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
                    value TEXT NOT NULL
                );
                CREATE TABLE item_tags (
                    itemId INTEGER NOT NULL REFERENCES items(id) ON DELETE CASCADE,
                    tag TEXT NOT NULL,
                    PRIMARY KEY (itemId, tag)
                );
                INSERT INTO items (id, item_id, contentType, contentHash, content, timestamp)
                VALUES (1, 'tagged-item', 'text', 'hash-text-tagged', 'tagged text', '2026-01-01 00:00:00');
                INSERT INTO text_items (itemId, value) VALUES (1, 'tagged text');
                INSERT INTO item_tags (itemId, tag) VALUES (1, 'pinned');
                "#,
            )
            .unwrap();
        }

        let db = Database::open(temp.path()).unwrap();
        let conn = db.get_conn().unwrap();
        let tags = {
            let mut stmt = conn
                .prepare("SELECT tag FROM item_tags WHERE itemId = 1 ORDER BY tag")
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<Vec<String>, _>>()
                .unwrap()
        };
        drop(conn);

        assert_eq!(tags, vec!["bookmark".to_string()]);
        assert_eq!(
            db.filter_ids_by_tag(&[1], ItemTag::Bookmark).unwrap(),
            vec![1]
        );
        assert_eq!(
            db.get_tags_for_ids(&[1]).unwrap().get(&1).cloned(),
            Some(vec![ItemTag::Bookmark])
        );
    }

    #[test]
    fn test_nullable_and_duplicate_item_ids_are_repaired() {
        let temp = NamedTempFile::new().unwrap();
        {
            let conn = rusqlite::Connection::open(temp.path()).unwrap();
            conn.execute_batch(
                r#"
                PRAGMA foreign_keys=ON;
                CREATE TABLE items (
                    id INTEGER PRIMARY KEY AUTOINCREMENT,
                    item_id TEXT,
                    contentType TEXT NOT NULL,
                    contentHash TEXT NOT NULL,
                    content TEXT NOT NULL,
                    timestamp TEXT NOT NULL,
                    sourceApp TEXT,
                    sourceAppBundleId TEXT,
                    thumbnail BLOB,
                    colorRgba INTEGER
                );
                CREATE TABLE text_items (
                    itemId INTEGER PRIMARY KEY REFERENCES items(id) ON DELETE CASCADE,
                    value TEXT NOT NULL
                );
                INSERT INTO items (id, item_id, contentType, contentHash, content, timestamp)
                VALUES
                    (1, 'duplicate-id', 'text', 'hash-1', 'first', '2026-01-01 00:00:00'),
                    (2, 'duplicate-id', 'text', 'hash-2', 'second', '2026-01-01 00:00:01'),
                    (3, NULL, 'text', 'hash-3', 'third', '2026-01-01 00:00:02');
                INSERT INTO text_items (itemId, value)
                VALUES (1, 'first'), (2, 'second'), (3, 'third');
                "#,
            )
            .unwrap();
        }

        let db = Database::open(temp.path()).unwrap();
        let conn = db.get_conn().unwrap();
        assert!(table_column_not_null(&conn, "items", "item_id").unwrap());

        let item_ids: Vec<String> = {
            let mut stmt = conn
                .prepare("SELECT item_id FROM items ORDER BY id")
                .unwrap();
            stmt.query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<Vec<_>, _>>()
                .unwrap()
        };
        drop(conn);

        assert_eq!(item_ids.len(), 3);
        assert_eq!(
            item_ids
                .iter()
                .cloned()
                .collect::<std::collections::HashSet<_>>()
                .len(),
            3
        );
        assert!(item_ids.iter().all(|item_id| !item_id.is_empty()));

        let items = db.fetch_items_by_item_ids(&item_ids).unwrap();
        assert_eq!(items.len(), 3);
    }
}
