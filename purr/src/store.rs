//! ClipboardStore - Thin UniFFI-facing facade over search/save services.

use crate::database::{Database, DatabaseTransferFetchOutcome, TransferFetchLimits, Untagged};
use crate::indexer::{IndexInspection, Indexer};
use crate::interface::{
    ClipKittyError, ClipboardItem, ItemQueryFilter, ItemTag, ListPresentationProfile,
    MatchedExcerptRequest, MatchedExcerptResolution, NewFileInput, PreviewPayload, SearchOutcome,
    SearchResult, StoreBootstrapPlan, TransferFetchOutcome,
};
use crate::interface::{IndexMaintenanceOutcome, LinkMetadataState};
use crate::models::StoredItem;
#[cfg(feature = "sync")]
use crate::sync_bridge::{snapshot_from_stored_item_with_bookmark, SyncEmitter};
use crate::{match_presentation, save_service, search_service};
use purr_sync::store::SyncStore;
use purr_sync::types::IndexQueueEntry;
use rusqlite::Transaction;

use once_cell::sync::Lazy;
use parking_lot::{Condvar, Mutex};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Once};
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

const LOCAL_INDEX_BATCH: u32 = 64;
const MAXIMUM_TRANSFER_ITEM_COUNT: usize = 50;
const MAXIMUM_TRANSFER_TEXT_BYTE_COUNT: u64 = 10 * 1024 * 1024;
const MAXIMUM_TRANSFER_IMAGE_BYTE_COUNT: u64 = 50 * 1024 * 1024;
const MAXIMUM_TRANSFER_AGGREGATE_BYTE_COUNT: u64 = 50 * 1024 * 1024;

const TRANSFER_FETCH_LIMITS: TransferFetchLimits = TransferFetchLimits {
    maximum_item_count: MAXIMUM_TRANSFER_ITEM_COUNT,
    maximum_text_byte_count: MAXIMUM_TRANSFER_TEXT_BYTE_COUNT,
    maximum_image_byte_count: MAXIMUM_TRANSFER_IMAGE_BYTE_COUNT,
    maximum_aggregate_byte_count: MAXIMUM_TRANSFER_AGGREGATE_BYTE_COUNT,
};

/// Process-owned runtime for store work that must not be abandoned with a caller executor.
static STORE_RUNTIME: Lazy<tokio::runtime::Runtime> = Lazy::new(|| {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .expect("Failed to create store tokio runtime")
});

static RAYON_INIT: Once = Once::new();

enum StoreLifecycle {
    Active {
        operations: usize,
        active_search: Option<CancellationToken>,
    },
    Sealed {
        operations: usize,
    },
    Draining {
        operations: usize,
    },
    Suspended,
}

enum SuspensionStart {
    Leader,
    AlreadySuspended,
}

struct StoreAdmission {
    lifecycle: Mutex<StoreLifecycle>,
    changed: Condvar,
}

impl StoreAdmission {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            lifecycle: Mutex::new(StoreLifecycle::Active {
                operations: 0,
                active_search: None,
            }),
            changed: Condvar::new(),
        })
    }

    fn admit(self: &Arc<Self>) -> Result<StoreOperationPermit, ClipKittyError> {
        let mut lifecycle = self.lifecycle.lock();
        match &mut *lifecycle {
            StoreLifecycle::Active { operations, .. } => {
                *operations = operations.checked_add(1).ok_or_else(|| {
                    ClipKittyError::DataInconsistency(
                        "store operation count overflowed".to_string(),
                    )
                })?;
                Ok(StoreOperationPermit {
                    admission: Arc::clone(self),
                })
            }
            StoreLifecycle::Sealed { .. }
            | StoreLifecycle::Draining { .. }
            | StoreLifecycle::Suspended => Err(ClipKittyError::StoreSuspended),
        }
    }

    fn admit_search(
        self: &Arc<Self>,
        token: CancellationToken,
    ) -> Result<StoreOperationPermit, ClipKittyError> {
        let mut lifecycle = self.lifecycle.lock();
        match &mut *lifecycle {
            StoreLifecycle::Active {
                operations,
                active_search,
            } => {
                *operations = operations.checked_add(1).ok_or_else(|| {
                    ClipKittyError::DataInconsistency(
                        "store operation count overflowed".to_string(),
                    )
                })?;
                if let Some(previous) = active_search.replace(token) {
                    previous.cancel();
                }
                Ok(StoreOperationPermit {
                    admission: Arc::clone(self),
                })
            }
            StoreLifecycle::Sealed { .. }
            | StoreLifecycle::Draining { .. }
            | StoreLifecycle::Suspended => Err(ClipKittyError::StoreSuspended),
        }
    }

    fn seal_for_suspension(&self) {
        let mut lifecycle = self.lifecycle.lock();
        let operations = match &mut *lifecycle {
            StoreLifecycle::Active {
                operations,
                active_search,
            } => {
                if let Some(token) = active_search.take() {
                    token.cancel();
                }
                Some(*operations)
            }
            StoreLifecycle::Sealed { .. }
            | StoreLifecycle::Draining { .. }
            | StoreLifecycle::Suspended => None,
        };
        if let Some(operations) = operations {
            *lifecycle = StoreLifecycle::Sealed { operations };
            self.changed.notify_all();
        }
    }

    fn claim_suspension(&self) -> SuspensionStart {
        let mut lifecycle = self.lifecycle.lock();
        loop {
            match &mut *lifecycle {
                StoreLifecycle::Active {
                    operations,
                    active_search,
                } => {
                    let operations = *operations;
                    if let Some(token) = active_search.take() {
                        token.cancel();
                    }
                    *lifecycle = StoreLifecycle::Draining { operations };
                    return SuspensionStart::Leader;
                }
                StoreLifecycle::Sealed { operations } => {
                    let operations = *operations;
                    *lifecycle = StoreLifecycle::Draining { operations };
                    return SuspensionStart::Leader;
                }
                StoreLifecycle::Draining { .. } => self.changed.wait(&mut lifecycle),
                StoreLifecycle::Suspended => return SuspensionStart::AlreadySuspended,
            }
        }
    }

    fn wait_for_operations(&self) {
        let mut lifecycle = self.lifecycle.lock();
        loop {
            match &*lifecycle {
                StoreLifecycle::Draining { operations: 0 } => return,
                StoreLifecycle::Draining { .. } => self.changed.wait(&mut lifecycle),
                StoreLifecycle::Active { .. }
                | StoreLifecycle::Sealed { .. }
                | StoreLifecycle::Suspended => {
                    unreachable!("only the suspension leader can wait for store operations")
                }
            }
        }
    }

    fn finish_suspension(&self) {
        let mut lifecycle = self.lifecycle.lock();
        match &*lifecycle {
            StoreLifecycle::Draining { operations: 0 } => {
                *lifecycle = StoreLifecycle::Suspended;
                self.changed.notify_all();
            }
            StoreLifecycle::Active { .. }
            | StoreLifecycle::Sealed { .. }
            | StoreLifecycle::Draining { .. }
            | StoreLifecycle::Suspended => {
                unreachable!("store suspension can finish only after its operations drain")
            }
        }
    }

    fn release_operation(&self) {
        let mut lifecycle = self.lifecycle.lock();
        match &mut *lifecycle {
            StoreLifecycle::Active { operations, .. } | StoreLifecycle::Draining { operations } => {
                *operations = operations
                    .checked_sub(1)
                    .expect("store operation permit released exactly once");
                self.changed.notify_all();
            }
            StoreLifecycle::Sealed { operations } => {
                *operations = operations
                    .checked_sub(1)
                    .expect("store operation permit released exactly once");
                self.changed.notify_all();
            }
            StoreLifecycle::Suspended => {
                unreachable!("a suspended store cannot retain an operation permit")
            }
        }
    }
}

struct StoreOperationPermit {
    admission: Arc<StoreAdmission>,
}

impl Drop for StoreOperationPermit {
    fn drop(&mut self) {
        self.admission.release_operation();
    }
}

fn init_rayon() {
    RAYON_INIT.call_once(|| {
        let num_threads = std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(4);
        let rayon_threads = num_threads.saturating_sub(2).max(1);

        let _ = rayon::ThreadPoolBuilder::new()
            .num_threads(rayon_threads)
            .thread_name(|i| format!("clipkitty-rayon-{}", i))
            .start_handler(|_| {
                use thread_priority::*;
                let _ = set_current_thread_priority(ThreadPriority::Min);
            })
            .build_global();
    });
}

#[derive(uniffi::Object)]
pub struct ClipboardStore {
    admission: Arc<StoreAdmission>,
    /// Orders local mutations, remote materialization and index maintenance.
    mutation: Mutex<()>,
    db: Arc<Database>,
    indexer: Arc<Indexer>,
    analysis_cache: Arc<match_presentation::HighlightAnalysisCache>,
    #[cfg(feature = "sync")]
    sync_emitter: SyncEmitter,
}

#[derive(uniffi::Object)]
pub struct SearchOperation {
    token: CancellationToken,
    completion: watch::Receiver<Option<Result<SearchOutcome, ClipKittyError>>>,
}

impl Drop for SearchOperation {
    fn drop(&mut self) {
        self.token.cancel();
    }
}

impl ClipboardStore {
    #[cfg(test)]
    pub(crate) fn new_in_memory() -> Result<Self, ClipKittyError> {
        init_rayon();
        let database = Arc::new(Database::open_in_memory().map_err(ClipKittyError::from)?);
        let indexer = Indexer::new_in_memory()?;
        #[cfg(feature = "sync")]
        let sync_emitter = SyncEmitter::new();

        Ok(Self {
            admission: StoreAdmission::new(),
            mutation: Mutex::new(()),
            db: database,
            indexer: Arc::new(indexer),
            analysis_cache: Arc::new(match_presentation::HighlightAnalysisCache::default()),
            #[cfg(feature = "sync")]
            sync_emitter,
        })
    }

    /// Expose database reference for integration tests.
    #[cfg(test)]
    pub fn db_for_test(&self) -> &Database {
        &self.db
    }

    fn runtime_handle(&self) -> tokio::runtime::Handle {
        // Search work must outlive the caller's executor so its admission
        // permit cannot disappear while a spawn_blocking body still owns DB
        // or index resources. The process runtime is drained by store suspension.
        STORE_RUNTIME.handle().clone()
    }

    fn index_path_for_database(path: &Path) -> PathBuf {
        let index_dir = format!("tantivy_index_{}", crate::indexer::INDEX_VERSION);
        path.parent()
            .map(|parent| parent.join(&index_dir))
            .unwrap_or_else(|| PathBuf::from(&index_dir))
    }

    /// Best-effort removal of index directories left behind by INDEX_VERSION
    /// bumps; failures are ignored (a stale dir only costs disk space).
    fn remove_stale_index_dirs(current_index_path: &Path) {
        let Some(parent) = current_index_path.parent() else {
            return;
        };
        let Ok(entries) = std::fs::read_dir(parent) else {
            return;
        };
        for entry in entries.flatten() {
            let is_stale_index_dir = entry
                .file_name()
                .to_str()
                .is_some_and(|name| name.starts_with("tantivy_index_v"));
            let entry_path = entry.path();
            if is_stale_index_dir && entry_path != current_index_path && entry_path.is_dir() {
                let _ = std::fs::remove_dir_all(&entry_path);
            }
        }
    }

    fn open_at_path(path: &Path) -> Result<Self, ClipKittyError> {
        let db = Arc::new(Database::open(path).map_err(ClipKittyError::from)?);
        let index_path = Self::index_path_for_database(path);
        Self::remove_stale_index_dirs(&index_path);
        let indexer = Indexer::new(&index_path)?;
        #[cfg(feature = "sync")]
        let sync_emitter = SyncEmitter::new();

        let store = Self {
            admission: StoreAdmission::new(),
            mutation: Mutex::new(()),
            db,
            indexer: Arc::new(indexer),
            analysis_cache: Arc::new(match_presentation::HighlightAnalysisCache::default()),
            #[cfg(feature = "sync")]
            sync_emitter,
        };
        // Recover committed but unindexed writes even when iCloud is off.
        // Failed batches remain durable for subsequent maintenance.
        if SyncStore::new(&store.db.pool()?).has_index_work()? {
            let _ = store.drain_index_queue(LOCAL_INDEX_BATCH, None);
        }
        Ok(store)
    }

    fn inspect_bootstrap(path: &Path) -> Result<StoreBootstrapPlan, ClipKittyError> {
        let db = Database::open(path).map_err(ClipKittyError::from)?;
        let db_count = db.count_items()?;
        let needs_rebuild = match Indexer::inspect(&Self::index_path_for_database(path))? {
            IndexInspection::Missing => db_count > 0,
            IndexInspection::RebuildRequired => true,
            // Chunked indexing means one parent item can expand to multiple index units.
            // Still rebuild if the database has content but the matching-version index is empty.
            IndexInspection::Ready { doc_count } => (db_count == 0) != (doc_count == 0),
        };

        if needs_rebuild {
            return Ok(StoreBootstrapPlan::RebuildIndex);
        }

        Ok(StoreBootstrapPlan::Ready)
    }

    /// The mutation lock is held by the caller. A transaction cannot escape
    /// this closure, so even single-connection stores release it before drain.
    fn transaction<T>(
        &self,
        f: impl FnOnce(&Transaction<'_>) -> Result<T, ClipKittyError>,
    ) -> Result<T, ClipKittyError> {
        let mut conn = self.db.get_conn()?;
        let tx = conn.transaction_with_behavior(rusqlite::TransactionBehavior::Immediate)?;
        let result = f(&tx)?;
        tx.commit()?;
        Ok(result)
    }

    fn mutate<T>(
        &self,
        f: impl FnOnce(&mut save_service::Mutation<'_>) -> Result<T, ClipKittyError>,
    ) -> Result<T, ClipKittyError> {
        self.mutate_then(f, |_| Ok(()))
    }

    fn mutate_then<T>(
        &self,
        f: impl FnOnce(&mut save_service::Mutation<'_>) -> Result<T, ClipKittyError>,
        after_commit: impl FnOnce(&T) -> Result<(), ClipKittyError>,
    ) -> Result<T, ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();
        let (result, priority_item) = self.transaction(|tx| {
            let mut mutation = save_service::Mutation {
                tx,
                priority_item: None,
                #[cfg(feature = "sync")]
                sync: &self.sync_emitter,
            };
            Ok((f(&mut mutation)?, mutation.priority_item))
        })?;
        // SQLite is authoritative. Returning an indexing error after commit
        // would invite a duplicate write. A failed drain leaves the queue intact.
        let _ = self.drain_index_queue(LOCAL_INDEX_BATCH, priority_item.as_deref());
        after_commit(&result)?;
        Ok(result)
    }

    fn drain_index_queue(
        &self,
        limit: u32,
        priority_item: Option<&str>,
    ) -> Result<IndexMaintenanceOutcome, ClipKittyError> {
        // Hold the SQLite writer reservation while applying and acknowledging
        // a batch. Another handle cannot replace a key between those steps.
        // A crash after Tantivy commits simply replays idempotent operations.
        self.transaction(|tx| {
            let entries = SyncStore::fetch_index_queue_on(tx, limit as usize, priority_item)?;
            let processed = entries.len() as u64;
            if !entries.is_empty() {
                self.indexer
                    .write_batch(|batch| -> Result<(), ClipKittyError> {
                        for entry in &entries {
                            match entry {
                                IndexQueueEntry::Reset => batch.delete_all_documents()?,
                                IndexQueueEntry::Upsert { item_id } => {
                                    match Database::index_document(tx, item_id)? {
                                        Some((text, timestamp)) => {
                                            batch.add_document(item_id, &text, timestamp)?
                                        }
                                        None => batch.delete_document(item_id)?,
                                    }
                                }
                                IndexQueueEntry::Delete { item_id } => {
                                    batch.delete_document(item_id)?
                                }
                            }
                        }
                        Ok(())
                    })?;
                SyncStore::acknowledge_index_batch(tx, &entries)?;
            }
            match SyncStore::count_index_queue_on(tx)? {
                0 => Ok(IndexMaintenanceOutcome::Completed { processed }),
                remaining => Ok(IndexMaintenanceOutcome::MoreRemaining {
                    processed,
                    remaining: remaining as u64,
                }),
            }
        })
    }

    fn begin_search_operation(
        &self,
        query: String,
        filter: ItemQueryFilter,
        presentation: ListPresentationProfile,
    ) -> Arc<SearchOperation> {
        let token = CancellationToken::new();
        let (finish, completion) = watch::channel(None);
        let operation = Arc::new(SearchOperation {
            token: token.clone(),
            completion,
        });
        let permit = match self.admission.admit_search(token.clone()) {
            Ok(permit) => permit,
            Err(error) => {
                let _ = finish.send(Some(Err(error)));
                return operation;
            }
        };

        let db = Arc::clone(&self.db);
        let indexer = Arc::clone(&self.indexer);
        let cache = Arc::clone(&self.analysis_cache);
        let runtime = self.runtime_handle();

        let runtime_clone = runtime.clone();
        runtime.spawn(async move {
            let _permit = permit;
            let result = search_service::execute_search(
                search_service::SearchContext {
                    db,
                    indexer,
                    cache,
                    runtime: runtime_clone,
                    token: token.clone(),
                    presentation,
                },
                query,
                filter,
            )
            .await;

            let terminal = match result {
                Ok(result) => Ok(SearchOutcome::Success { result }),
                Err(ClipKittyError::Cancelled) => Ok(SearchOutcome::Cancelled),
                Err(error) => Err(error),
            };
            let _ = finish.send(Some(terminal));
        });

        operation
    }
}

#[uniffi::export]
impl ClipboardStore {
    #[uniffi::constructor]
    pub fn new(db_path: String) -> Result<Self, ClipKittyError> {
        init_rayon();
        Self::open_at_path(&PathBuf::from(db_path))
    }

    pub fn rebuild_index(&self) -> Result<(), ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();
        self.transaction(|tx| Ok(Database::queue_full_rebuild(tx)?))?;
        self.drain_index_queue(u32::MAX, None)?;
        Ok(())
    }

    pub fn prepare_for_suspend(&self) {
        self.begin_suspend();
        match self.admission.claim_suspension() {
            SuspensionStart::Leader => {}
            SuspensionStart::AlreadySuspended => return,
        }
        self.admission.wait_for_operations();
        let _ = self.indexer.prepare_for_suspend();
        self.analysis_cache.clear();
        self.db.close_for_suspend();
        self.admission.finish_suspension();
    }

    /// Synchronously reject new work and cancel the active search. The slower
    /// drain remains in `prepare_for_suspend`, which callers can run off-thread.
    pub fn begin_suspend(&self) {
        self.admission.seal_for_suspension();
    }

    pub fn start_search(
        &self,
        query: String,
        filter: ItemQueryFilter,
        presentation: ListPresentationProfile,
    ) -> Arc<SearchOperation> {
        self.begin_search_operation(query, filter, presentation)
    }

    /// Format an excerpt for a given presentation profile.
    /// Exposed to Swift so optimistic edit updates don't need local truncation rules.
    pub fn format_excerpt(&self, content: String, presentation: ListPresentationProfile) -> String {
        crate::search::format_excerpt(&content, presentation)
    }
}

#[uniffi::export]
pub fn inspect_store_bootstrap(db_path: String) -> Result<StoreBootstrapPlan, ClipKittyError> {
    init_rayon();
    ClipboardStore::inspect_bootstrap(&PathBuf::from(db_path))
}

#[uniffi::export]
impl ClipboardStore {
    pub fn database_size(&self) -> i64 {
        let Ok(_permit) = self.admission.admit() else {
            return 0;
        };
        self.db.database_size().unwrap_or(0)
    }

    pub fn save_text(
        &self,
        text: String,
        source_app: Option<String>,
        source_app_bundle_id: Option<String>,
    ) -> Result<String, ClipKittyError> {
        self.mutate(|mutation| {
            mutation.save(StoredItem::new_text(text, source_app, source_app_bundle_id))
        })
    }

    pub async fn search(
        &self,
        query: String,
        presentation: ListPresentationProfile,
    ) -> Result<SearchResult, ClipKittyError> {
        match self
            .begin_search_operation(query, ItemQueryFilter::All, presentation)
            .await_result()
            .await?
        {
            SearchOutcome::Success { result } => Ok(result),
            SearchOutcome::Cancelled => Err(ClipKittyError::Cancelled),
        }
    }

    pub async fn search_filtered(
        &self,
        query: String,
        filter: ItemQueryFilter,
        presentation: ListPresentationProfile,
    ) -> Result<SearchResult, ClipKittyError> {
        match self
            .begin_search_operation(query, filter, presentation)
            .await_result()
            .await?
        {
            SearchOutcome::Success { result } => Ok(result),
            SearchOutcome::Cancelled => Err(ClipKittyError::Cancelled),
        }
    }

    pub fn fetch_by_ids(
        &self,
        item_ids: Vec<String>,
    ) -> Result<Vec<ClipboardItem>, ClipKittyError> {
        let _permit = self.admission.admit()?;
        let stored_items = self.db.fetch_items_by_item_ids(&item_ids)?;
        let items: Vec<ClipboardItem> = stored_items
            .into_iter()
            .map(|item| item.to_clipboard_item())
            .collect();
        Ok(Untagged::new(items).hydrate(&self.db)?)
    }

    /// Fetch a bounded, all-or-nothing set of clips for an outbound transfer.
    ///
    /// The database first validates item count, uniqueness, existence, and UTF-8
    /// text/image byte sizes without reading full payload columns. Only an
    /// accepted request is hydrated, in stable requested order, using a
    /// transfer-light projection that omits thumbnails and unused child data.
    pub fn fetch_items_for_transfer(
        &self,
        item_ids: Vec<String>,
    ) -> Result<TransferFetchOutcome, ClipKittyError> {
        let _permit = self.admission.admit()?;
        let outcome = self
            .db
            .fetch_items_for_transfer(&item_ids, TRANSFER_FETCH_LIMITS)?;
        let items = match outcome {
            DatabaseTransferFetchOutcome::Accepted(items) => items,
            DatabaseTransferFetchOutcome::Rejected(reason) => {
                return Ok(TransferFetchOutcome::Rejected { reason });
            }
        };
        Ok(TransferFetchOutcome::Success { items })
    }

    pub fn resolve_matched_excerpts(
        &self,
        requests: Vec<MatchedExcerptRequest>,
    ) -> Result<Vec<MatchedExcerptResolution>, ClipKittyError> {
        let _permit = self.admission.admit()?;
        search_service::resolve_matched_excerpts(&self.db, &self.analysis_cache, requests)
    }

    pub fn load_preview_payload(
        &self,
        item_id: String,
        query: String,
    ) -> Result<Option<PreviewPayload>, ClipKittyError> {
        let _permit = self.admission.admit()?;
        search_service::load_preview_payload(&self.db, &self.analysis_cache, item_id, query)
    }

    pub fn save_files(
        &self,
        files: Vec<NewFileInput>,
        source_app: Option<String>,
        source_app_bundle_id: Option<String>,
    ) -> Result<String, ClipKittyError> {
        self.mutate(|mutation| {
            if files.is_empty() {
                return Err(ClipKittyError::InvalidInput("No files provided".into()));
            }
            mutation.save(StoredItem::new_files(
                files,
                source_app,
                source_app_bundle_id,
            ))
        })
    }

    pub fn save_image(
        &self,
        image_data: Vec<u8>,
        thumbnail: Option<Vec<u8>>,
        source_app: Option<String>,
        source_app_bundle_id: Option<String>,
        is_animated: bool,
    ) -> Result<String, ClipKittyError> {
        self.mutate(|mutation| {
            if image_data.is_empty() {
                return Err(ClipKittyError::InvalidInput("Empty image data".into()));
            }
            mutation.save(StoredItem::new_image_with_thumbnail(
                image_data,
                thumbnail,
                source_app,
                source_app_bundle_id,
                is_animated,
            ))
        })
    }

    pub fn update_link_metadata(
        &self,
        item_id: String,
        state: LinkMetadataState,
    ) -> Result<(), ClipKittyError> {
        self.mutate(|mutation| mutation.update_link_metadata(&item_id, state))
    }

    pub fn update_image_description(
        &self,
        item_id: String,
        description: String,
    ) -> Result<(), ClipKittyError> {
        self.mutate(|mutation| mutation.update_image_description(&item_id, &description))?;
        self.analysis_cache.remove(&item_id);
        Ok(())
    }

    pub fn update_text_item(&self, item_id: String, text: String) -> Result<(), ClipKittyError> {
        self.mutate(|mutation| mutation.update_text(&item_id, text))?;
        self.analysis_cache.remove(&item_id);
        Ok(())
    }

    pub fn update_timestamp(&self, item_id: String) -> Result<(), ClipKittyError> {
        self.mutate(|mutation| mutation.touch(&item_id))
    }

    pub fn add_tag(&self, item_id: String, tag: ItemTag) -> Result<(), ClipKittyError> {
        self.mutate(|mutation| mutation.add_tag(&item_id, tag))
    }

    pub fn remove_tag(&self, item_id: String, tag: ItemTag) -> Result<(), ClipKittyError> {
        self.mutate(|mutation| mutation.remove_tag(&item_id, tag))
    }

    pub fn delete_item(&self, item_id: String) -> Result<(), ClipKittyError> {
        self.mutate_then(
            |mutation| mutation.delete(item_id.clone()),
            |_| {
                self.analysis_cache.remove(&item_id);
                let _ = self.db.reclaim_unused_space();
                Ok(())
            },
        )
    }

    pub fn clear(&self) -> Result<(), ClipKittyError> {
        self.mutate_then(
            |mutation| mutation.clear(),
            |_| {
                self.analysis_cache.clear();
                self.db.vacuum_after_clear()?;
                Ok(())
            },
        )
    }

    pub fn prune_to_size(&self, max_bytes: i64, keep_ratio: f64) -> Result<u64, ClipKittyError> {
        self.mutate_then(
            |mutation| mutation.prune(max_bytes, keep_ratio),
            |&deleted| {
                if deleted > 0 {
                    self.analysis_cache.clear();
                    let _ = self.db.reclaim_unused_space();
                }
                Ok(())
            },
        )
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Sync internals — not exposed via FFI
// ═══════════════════════════════════════════════════════════════════════════════

#[cfg(feature = "sync")]
impl ClipboardStore {
    fn materialize_forked_snapshot(
        &self,
        snapshot: &purr_sync::types::ItemSnapshotData,
    ) -> Result<String, ClipKittyError> {
        use crate::sync_bridge::stored_item_from_snapshot;

        let fork_item_id = uuid::Uuid::new_v4().to_string();
        let item = stored_item_from_snapshot(fork_item_id.clone(), snapshot)
            .map_err(ClipKittyError::InvalidInput)?;
        self.transaction(|tx| {
            let row_id = Database::insert_item_on(tx, &item)?;
            if snapshot.is_bookmarked {
                Database::add_tag_on(tx, row_id, ItemTag::Bookmark)?;
            }
            self.sync_emitter
                .create(tx, &fork_item_id, snapshot.clone())?;
            SyncStore::enqueue_index_entry(
                tx,
                &IndexQueueEntry::Upsert {
                    item_id: fork_item_id.clone(),
                },
            )?;
            Ok(fork_item_id)
        })
    }

    /// Materialization, projection acknowledgement and index work must all
    /// commit together. Remote changes are drained by bounded maintenance.
    fn materialize_aggregate(
        &self,
        item_id: &str,
        aggregate: &purr_sync::types::ItemAggregate,
    ) -> Result<(), ClipKittyError> {
        use crate::sync_bridge::stored_item_from_snapshot;
        use purr_sync::store::ProjectionState;
        use purr_sync::types::ItemAggregate;

        self.transaction(|tx| {
            let existing = Database::fetch_row_id_by_item_id_on(tx, item_id)?;
            let (state, entry) = match aggregate {
                ItemAggregate::Live(live) => {
                    let item = stored_item_from_snapshot(item_id.to_string(), &live.snapshot)
                        .map_err(ClipKittyError::InvalidInput)?;
                    let id = match existing {
                        Some(id) => {
                            Database::replace_item_preserving_id(tx, id, &item)?;
                            id
                        }
                        None => Database::insert_item_on(tx, &item)?,
                    };
                    if live.snapshot.is_bookmarked {
                        Database::add_tag_on(tx, id, ItemTag::Bookmark)?;
                    } else {
                        Database::remove_tag_on(tx, id, ItemTag::Bookmark)?;
                    }
                    (
                        ProjectionState::Materialized {
                            versions: live.versions,
                        },
                        IndexQueueEntry::Upsert {
                            item_id: item_id.to_owned(),
                        },
                    )
                }
                ItemAggregate::Tombstoned(tomb) => {
                    if let Some(id) = existing {
                        Database::delete_items_on(tx, &[id])?;
                    }
                    (
                        ProjectionState::Tombstoned {
                            versions: tomb.versions,
                        },
                        IndexQueueEntry::Delete {
                            item_id: item_id.to_owned(),
                        },
                    )
                }
            };
            SyncStore::upsert_projection_on_connection(tx, item_id, &state)?;
            SyncStore::enqueue_index_entry(tx, &entry)?;
            Ok(())
        })?;
        self.analysis_cache.remove(item_id);
        Ok(())
    }

    /// Re-materialize the current sync snapshot for an item into the read model.
    ///
    /// This lets duplicate/already-applied remote records heal the read model if
    /// sync state was stored successfully but a prior materialization failed.
    fn materialize_current_sync_state(&self, item_id: &str) -> Result<(), ClipKittyError> {
        let sync = SyncStore::new(&self.db.pool()?);
        if sync.fetch_projection(item_id)?.is_none() {
            return Ok(());
        }
        let snapshot = sync.fetch_snapshot(item_id)?.ok_or_else(|| {
            ClipKittyError::DataInconsistency(format!(
                "sync projection for item `{item_id}` is missing snapshot state"
            ))
        })?;

        self.materialize_aggregate(item_id, &snapshot.aggregate)
    }

    fn local_snapshots_for_full_resync(
        &self,
    ) -> Result<Vec<purr_sync::snapshot::ItemSnapshot>, ClipKittyError> {
        use purr_sync::snapshot::ItemSnapshot;
        use purr_sync::types::{ItemAggregate, LiveItemState, VersionVector, SYNC_SCHEMA_VERSION};

        let items = self.db.fetch_all_items()?;
        let item_ids: Vec<String> = items.iter().map(|item| item.item_id.clone()).collect();
        let tags_by_item_id = self.db.get_tags_for_item_ids(&item_ids)?;
        let sync = SyncStore::new(&self.db.pool()?);

        items
            .into_iter()
            .map(|item| {
                let item_id = item.item_id.clone();
                let existing_snapshot = sync.fetch_snapshot(&item_id)?;
                let is_bookmarked = tags_by_item_id
                    .get(&item_id)
                    .map(|tags| tags.contains(&ItemTag::Bookmark))
                    .unwrap_or(false);

                let mut versions = match existing_snapshot
                    .as_ref()
                    .map(|snapshot| &snapshot.aggregate)
                {
                    Some(ItemAggregate::Live(live)) => live.versions,
                    Some(ItemAggregate::Tombstoned(_)) | None => VersionVector {
                        content: 1,
                        bookmark: if is_bookmarked { 1 } else { 0 },
                        existence: 1,
                        touch: 1,
                        metadata: 1,
                    },
                };
                if is_bookmarked && versions.bookmark == 0 {
                    versions.bookmark = 1;
                }

                let aggregate = ItemAggregate::Live(LiveItemState {
                    snapshot: snapshot_from_stored_item_with_bookmark(&item, is_bookmarked),
                    versions,
                });
                let snapshot = ItemSnapshot {
                    item_id: item_id.clone(),
                    snapshot_revision: existing_snapshot
                        .as_ref()
                        .map(|snapshot| snapshot.snapshot_revision.max(1))
                        .unwrap_or(1),
                    schema_version: SYNC_SCHEMA_VERSION,
                    covers_through_event: existing_snapshot
                        .and_then(|snapshot| snapshot.covers_through_event),
                    aggregate,
                    uploaded: false,
                    uploaded_at: None,
                };

                Ok(snapshot)
            })
            .collect()
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Sync FFI — methods exposed to Swift SyncEngine
// ═══════════════════════════════════════════════════════════════════════════════

#[cfg(feature = "sync")]
#[uniffi::export]
impl ClipboardStore {
    /// Set the device ID used for locally-originated sync events.
    /// Called by SyncEngine.start() with the stable UUID from UserDefaults.
    pub fn set_sync_device_id(&self, device_id: String) {
        let Ok(_permit) = self.admission.admit() else {
            return;
        };
        let _mutation = self.mutation.lock();
        self.sync_emitter.set_device_id(device_id);
    }

    /// Fetch pending local events that need uploading to CloudKit.
    pub fn pending_local_events(
        &self,
    ) -> Result<Vec<crate::interface::SyncEventRecord>, ClipKittyError> {
        let _permit = self.admission.admit()?;
        use crate::interface::SyncEventRecord;

        let sync = SyncStore::new(&self.db.pool()?);
        let events = sync.fetch_pending_upload_events()?;
        Ok(events
            .into_iter()
            .map(|e| {
                let payload_type = e.payload_type().to_string();
                let payload_data = e.payload_data();
                SyncEventRecord {
                    event_id: e.event_id,
                    item_id: e.item_id,
                    origin_device_id: e.origin_device_id,
                    schema_version: e.schema_version,
                    recorded_at: e.recorded_at,
                    payload_type,
                    payload_data,
                }
            })
            .collect())
    }

    /// Fetch compacted snapshots that need uploading to CloudKit.
    pub fn pending_snapshot_records(
        &self,
    ) -> Result<Vec<crate::interface::SyncSnapshotRecord>, ClipKittyError> {
        let _permit = self.admission.admit()?;
        use crate::interface::SyncSnapshotRecord;

        let sync = SyncStore::new(&self.db.pool()?);
        let snapshots = sync.fetch_pending_upload_snapshots()?;
        Ok(snapshots
            .into_iter()
            .map(|s| {
                let aggregate_data = s.aggregate_data();
                SyncSnapshotRecord {
                    item_id: s.item_id,
                    snapshot_revision: s.snapshot_revision,
                    schema_version: s.schema_version,
                    covers_through_event: s.covers_through_event,
                    aggregate_data,
                }
            })
            .collect())
    }

    /// Mark events as uploaded after CloudKit confirms receipt.
    pub fn mark_events_uploaded(&self, event_ids: Vec<String>) -> Result<(), ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();

        let sync = SyncStore::new(&self.db.pool()?);
        let refs: Vec<&str> = event_ids.iter().map(|s| s.as_str()).collect();
        sync.mark_events_uploaded(&refs)?;
        Ok(())
    }

    /// Mark a snapshot as uploaded to CloudKit.
    pub fn mark_snapshot_uploaded(&self, item_id: String) -> Result<(), ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();

        let sync = SyncStore::new(&self.db.pool()?);
        sync.mark_snapshot_uploaded(&item_id)?;
        Ok(())
    }

    /// Apply a batch of remote events and snapshots.
    /// Returns a structured outcome indicating whether it's safe to advance
    /// the CloudKit zone change token.
    pub fn apply_remote_batch(
        &self,
        event_records: Vec<crate::interface::SyncEventRecord>,
        snapshot_records: Vec<crate::interface::SyncSnapshotRecord>,
    ) -> Result<crate::interface::SyncDownloadBatchOutcome, ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();
        use crate::interface::SyncDownloadBatchOutcome;
        use purr_sync::event::ItemEvent;
        use purr_sync::replay;
        use purr_sync::snapshot::ItemSnapshot;

        // Apply snapshots first.
        let mut snapshots_applied: usize = 0;
        for record in &snapshot_records {
            let snapshot = ItemSnapshot::from_stored(
                record.item_id.clone(),
                record.snapshot_revision,
                record.schema_version,
                record.covers_through_event.clone(),
                &record.aggregate_data,
                true,
                None,
            )
            .map_err(|e| ClipKittyError::InvalidInput(e))?;

            let item_id = snapshot.item_id.clone();
            let applied = replay::apply_remote_snapshots(&self.db.pool()?, &[snapshot])?;
            self.materialize_current_sync_state(&item_id)?;
            if applied > 0 {
                snapshots_applied += 1;
            }
        }

        // Convert and apply events as a batch.
        let events: Vec<ItemEvent> = event_records
            .iter()
            .map(|r| {
                ItemEvent::from_stored(
                    r.event_id.clone(),
                    r.item_id.clone(),
                    r.origin_device_id.clone(),
                    r.schema_version,
                    r.recorded_at,
                    &r.payload_type,
                    &r.payload_data,
                )
                .map_err(|e| ClipKittyError::InvalidInput(e))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let mut batch_result = replay::apply_remote_event_batch(&self.db.pool()?, &events)?;

        // Materialize into the read model, per item and exactly once.
        //
        // Two tiers, so one permanently bad row cannot wedge the zone:
        //
        //  * `changed_item_ids` — an event for this item Applied or Forked, so
        //    the sync layer now holds state the read model does not. A failure
        //    here counts as `materialization_failures`, which forces
        //    PartialFailure and keeps Swift from advancing the zone token; the
        //    batch is re-delivered and we try again. Not advancing is the only
        //    thing that prevents data loss here.
        //
        //  * `unchanged_item_ids` — every event for this item was Ignored or
        //    Deferred, so nothing new arrived. Re-materializing is only an
        //    opportunistic heal for a read model that fell behind earlier, and a
        //    failure is recorded in `unchanged_materialization_failures` for
        //    diagnostics WITHOUT blocking the token. Replaying the same batch
        //    could never fix such a row, so blocking on it would stall every
        //    other item behind it forever.
        //
        // An item whose snapshot was materialized above is still re-materialized
        // here when a later event changed it — the snapshot pass ran before the
        // events did, so its write is stale. Unchanged items that only appeared
        // via a snapshot are skipped: that write is already current.
        let snapshot_item_ids: std::collections::HashSet<&str> = snapshot_records
            .iter()
            .map(|record| record.item_id.as_str())
            .collect();

        let changed_item_ids = std::mem::take(&mut batch_result.changed_item_ids);
        let unchanged_item_ids = std::mem::take(&mut batch_result.unchanged_item_ids);
        for (item_id, blocks_token) in changed_item_ids
            .iter()
            .map(|id| (id, true))
            .chain(unchanged_item_ids.iter().map(|id| (id, false)))
        {
            if !blocks_token && snapshot_item_ids.contains(item_id.as_str()) {
                continue;
            }
            match self.materialize_current_sync_state(item_id) {
                Ok(()) => {}
                Err(_) if blocks_token => {
                    batch_result.materialization_failures += 1;
                }
                Err(_) => {
                    batch_result.unchanged_materialization_failures += 1;
                }
            }
        }

        // Handle fork plans.
        for (_original_gid, plan) in &batch_result.fork_plans {
            let _ = self.materialize_forked_snapshot(&plan.forked_snapshot)?;
        }

        // Build the download outcome.
        let outcome = batch_result.download_outcome(snapshots_applied);
        Ok(match outcome {
            purr_sync::types::DownloadBatchOutcome::Applied {
                events_applied,
                snapshots_applied,
            } => SyncDownloadBatchOutcome::Applied {
                events_applied: events_applied as u64,
                snapshots_applied: snapshots_applied as u64,
            },
            purr_sync::types::DownloadBatchOutcome::PartialFailure {
                applied_count,
                failed_count,
                should_retry,
            } => SyncDownloadBatchOutcome::PartialFailure {
                applied_count: applied_count as u64,
                failed_count: failed_count as u64,
                should_retry,
            },
            purr_sync::types::DownloadBatchOutcome::FullResyncRequired => {
                SyncDownloadBatchOutcome::FullResyncRequired
            }
        })
    }

    /// Apply a single remote event received from CloudKit.
    ///
    /// When an event is Applied, the local items table is updated to reflect
    /// the new state so the app's read model stays in sync.
    pub fn apply_remote_event(
        &self,
        record: crate::interface::SyncEventRecord,
    ) -> Result<crate::interface::SyncApplyOutcome, ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();
        use crate::interface::SyncApplyOutcome;
        use purr_sync::event::ItemEvent;
        use purr_sync::replay;
        use purr_sync::types::{ApplyResult, IgnoreReason};

        let event = ItemEvent::from_stored(
            record.event_id,
            record.item_id.clone(),
            record.origin_device_id,
            record.schema_version,
            record.recorded_at,
            &record.payload_type,
            &record.payload_data,
        )
        .map_err(|e| ClipKittyError::InvalidInput(e))?;

        let result = replay::apply_remote_event(&self.db.pool()?, &event)?;

        match &result {
            ApplyResult::Applied(_) => {
                self.materialize_current_sync_state(&record.item_id)?;
                Ok(SyncApplyOutcome::Applied)
            }
            ApplyResult::Ignored(IgnoreReason::AlreadyApplied) => {
                self.materialize_current_sync_state(&record.item_id)?;
                Ok(SyncApplyOutcome::Ignored)
            }
            ApplyResult::Ignored(_) => Ok(SyncApplyOutcome::Ignored),
            ApplyResult::Deferred(_) => Ok(SyncApplyOutcome::Deferred),
            ApplyResult::Forked(plan) => {
                let _ = self.materialize_forked_snapshot(&plan.forked_snapshot)?;

                Ok(SyncApplyOutcome::Forked {
                    forked_snapshot_data: serde_json::to_string(&plan.forked_snapshot)
                        .unwrap_or_default(),
                })
            }
        }
    }

    /// Apply a remote snapshot received from CloudKit.
    /// Materializes the snapshot into the read model (items table + index).
    pub fn apply_remote_snapshot(
        &self,
        record: crate::interface::SyncSnapshotRecord,
    ) -> Result<bool, ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();
        use purr_sync::replay;
        use purr_sync::snapshot::ItemSnapshot;

        let snapshot = ItemSnapshot::from_stored(
            record.item_id,
            record.snapshot_revision,
            record.schema_version,
            record.covers_through_event,
            &record.aggregate_data,
            true,
            None,
        )
        .map_err(|e| ClipKittyError::InvalidInput(e))?;

        let item_id = snapshot.item_id.clone();
        let applied = replay::apply_remote_snapshots(&self.db.pool()?, &[snapshot])?;
        self.materialize_current_sync_state(&item_id)?;
        Ok(applied > 0)
    }

    /// Run compaction and retention for all items.
    pub fn run_compaction(&self) -> Result<crate::interface::CompactionResult, ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();
        use crate::interface::CompactionResult;
        use purr_sync::compactor;

        let items_compacted = compactor::compact_all(&self.db.pool()?)? as u64;
        // Old compacted events stay local until CloudKit deletion is confirmed so
        // event cleanup and dedup pruning share one authoritative handoff.
        let events_purged = 0;
        let tombstones_purged = compactor::purge_tombstone_snapshots(&self.db.pool()?)? as u64;

        Ok(CompactionResult {
            items_compacted,
            events_purged,
            tombstones_purged,
        })
    }

    /// Perform a full resync from the provided snapshots.
    /// Reconciles CloudKit's explicit live/tombstoned states with local items.
    pub fn full_resync(
        &self,
        snapshot_records: Vec<crate::interface::SyncSnapshotRecord>,
    ) -> Result<u64, ClipKittyError> {
        Ok(self
            .full_resync_with_tail(snapshot_records, Vec::new())?
            .checkpoints_applied)
    }

    /// Perform a full resync from checkpoints and tail events.
    /// Clears sync state, applies checkpoints, replays tail events,
    /// and materializes all live items into the read model.
    pub fn full_resync_with_tail(
        &self,
        snapshot_records: Vec<crate::interface::SyncSnapshotRecord>,
        tail_event_records: Vec<crate::interface::SyncEventRecord>,
    ) -> Result<crate::interface::SyncFullResyncResult, ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();
        use crate::interface::SyncFullResyncResult;
        use purr_sync::event::ItemEvent;
        use purr_sync::replay;
        use purr_sync::snapshot::ItemSnapshot;

        let sync = SyncStore::new(&self.db.pool()?);
        let mut local_bases = self.local_snapshots_for_full_resync()?;
        local_bases.extend(sync.fetch_tombstone_snapshots()?);

        let remote_snapshots: Vec<ItemSnapshot> = snapshot_records
            .into_iter()
            .map(|r| {
                ItemSnapshot::from_stored(
                    r.item_id,
                    r.snapshot_revision,
                    r.schema_version,
                    r.covers_through_event,
                    &r.aggregate_data,
                    true,
                    None,
                )
                .map_err(|e| ClipKittyError::InvalidInput(e))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let tail_events: Vec<ItemEvent> = tail_event_records
            .into_iter()
            .map(|r| {
                ItemEvent::from_stored(
                    r.event_id,
                    r.item_id,
                    r.origin_device_id,
                    r.schema_version,
                    r.recorded_at,
                    &r.payload_type,
                    &r.payload_data,
                )
                .map_err(|e| ClipKittyError::InvalidInput(e))
            })
            .collect::<Result<Vec<_>, _>>()?;

        let result = replay::full_resync_with_local_bases(
            &self.db.pool()?,
            &remote_snapshots,
            &local_bases,
            &tail_events,
        )?;

        let all_snapshots = sync.fetch_all_snapshots()?;
        for snapshot in &all_snapshots {
            self.materialize_aggregate(&snapshot.item_id, &snapshot.aggregate)?;
        }
        for (_original_item_id, plan) in &result.fork_plans {
            let _ = self.materialize_forked_snapshot(&plan.forked_snapshot)?;
        }

        Ok(SyncFullResyncResult {
            checkpoints_applied: result.checkpoints_applied as u64,
            tail_events_applied: result.tail_events_applied as u64,
            tail_events_ignored: result.tail_events_ignored as u64,
            tail_events_deferred: result.tail_events_deferred as u64,
            tail_events_forked: result.tail_events_forked as u64,
        })
    }

    /// Get the current sync device state.
    pub fn get_sync_device_state(
        &self,
        device_id: String,
    ) -> Result<crate::interface::SyncDeviceState, ClipKittyError> {
        let _permit = self.admission.admit()?;
        use crate::interface::SyncDeviceState;
        use purr_sync::types::FLAG_NEEDS_FULL_RESYNC;

        let sync = SyncStore::new(&self.db.pool()?);
        let token = sync.fetch_zone_change_token(&device_id)?;
        let needs_resync = sync.get_dirty_flag(FLAG_NEEDS_FULL_RESYNC)?;
        let index_dirty = sync.has_index_work()?;

        Ok(SyncDeviceState {
            device_id,
            zone_change_token: token,
            needs_full_resync: needs_resync,
            index_dirty,
        })
    }

    /// Update the device's zone change token after a successful fetch.
    pub fn update_zone_change_token(
        &self,
        device_id: String,
        token: Option<Vec<u8>>,
    ) -> Result<(), ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();

        let sync = SyncStore::new(&self.db.pool()?);
        // An explicit write: `None` clears the token. The coordinator relies
        // on that when the CloudKit zone is gone and the old token must not
        // be presented to a recreated zone.
        sync.set_zone_change_token(&device_id, token.as_deref())?;
        Ok(())
    }

    /// Fetch event IDs eligible for CloudKit deletion.
    /// Only returns events that are compacted, old, AND covered by an uploaded checkpoint.
    pub fn purgeable_cloud_event_ids(
        &self,
        max_age_days: u32,
    ) -> Result<Vec<String>, ClipKittyError> {
        let _permit = self.admission.admit()?;

        let threshold =
            time::OffsetDateTime::now_utc().unix_timestamp() - (max_age_days as i64 * 86400);
        let sync = SyncStore::new(&self.db.pool()?);
        let ids = sync.fetch_checkpoint_safe_purgeable_events(threshold)?;
        Ok(ids)
    }

    /// Delete local event records after their CloudKit counterparts have been deleted.
    pub fn purge_cloud_events(&self, event_ids: Vec<String>) -> Result<u64, ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();

        let sync = SyncStore::new(&self.db.pool()?);
        let refs: Vec<&str> = event_ids.iter().map(|s| s.as_str()).collect();
        let count = sync.delete_events_and_dedup_by_ids(&refs)?;
        Ok(count as u64)
    }
}

#[uniffi::export]
impl ClipboardStore {
    /// Enqueue every live item for derived search-index catch-up.
    pub fn enqueue_full_index_rebuild(&self) -> Result<u64, ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();
        self.transaction(|tx| Ok(Database::queue_full_rebuild(tx)?))
    }

    pub fn process_index_queue(
        &self,
        max_items: u32,
    ) -> Result<IndexMaintenanceOutcome, ClipKittyError> {
        let _permit = self.admission.admit()?;
        let _mutation = self.mutation.lock();
        self.drain_index_queue(max_items, None)
    }
}

#[uniffi::export]
impl SearchOperation {
    pub fn cancel(&self) {
        self.token.cancel();
    }

    pub async fn await_result(&self) -> Result<SearchOutcome, ClipKittyError> {
        // Each waiter tracks its own observed version. A completion between
        // reading the value and awaiting changed() is delivered immediately.
        let mut completion = self.completion.clone();
        loop {
            if let Some(result) = completion.borrow_and_update().as_ref() {
                return result.clone();
            }
            completion.changed().await.map_err(|_| {
                ClipKittyError::IndexError("Search worker exited without a result".into())
            })?;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::models::StoredItem;

    fn insert_indexed_text_with_timestamp(
        store: &ClipboardStore,
        content: &str,
        timestamp_unix: i64,
    ) -> StoredItem {
        let mut item = StoredItem::new_text(content.to_string(), None, None);
        item.timestamp_unix = timestamp_unix;
        let row_id = store.db.insert_item(&item).unwrap();
        item.id = Some(row_id);
        store
            .indexer
            .add_document(&item.item_id, item.content.text_content(), timestamp_unix)
            .unwrap();
        item
    }

    #[test]
    fn index_version_v8_dir_name() {
        // Pins the v8 migration trigger ("Image: " prefix baked into image
        // descriptions): a revert of INDEX_VERSION would silently reuse an index
        // built from the un-prefixed descriptions.
        let path = ClipboardStore::index_path_for_database(Path::new("/tmp/clipkitty/test.db"));
        assert!(
            path.ends_with("tantivy_index_v8"),
            "expected v8 index dir, got {path:?}"
        );
    }

    #[test]
    fn open_at_path_sweeps_stale_index_dirs() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("test.db");
        let stale_dir = temp.path().join("tantivy_index_v6");
        std::fs::create_dir_all(&stale_dir).unwrap();

        let _store = ClipboardStore::open_at_path(&db_path).unwrap();

        assert!(!stale_dir.exists(), "stale v6 index dir should be removed");
        assert!(ClipboardStore::index_path_for_database(&db_path).exists());
    }

    #[test]
    fn test_round_trip_save_and_fetch() {
        let store = ClipboardStore::new_in_memory().unwrap();
        let id = store.save_text("hello world".into(), None, None).unwrap();
        assert!(!id.is_empty());

        let items = store.fetch_by_ids(vec![id]).unwrap();
        assert_eq!(items.len(), 1);
    }

    #[test]
    fn bounded_transfer_fetch_is_ordered_and_rejects_partial_requests() {
        let store = ClipboardStore::new_in_memory().unwrap();
        let first_id = store.save_text("first".into(), None, None).unwrap();
        let second_id = store.save_text("second".into(), None, None).unwrap();

        let outcome = store
            .fetch_items_for_transfer(vec![second_id.clone(), first_id.clone()])
            .unwrap();
        let TransferFetchOutcome::Success { items } = outcome else {
            panic!("expected successful bounded transfer fetch");
        };
        assert_eq!(
            items
                .iter()
                .map(|item| item.item_metadata.item_id.as_str())
                .collect::<Vec<_>>(),
            [second_id.as_str(), first_id.as_str()]
        );

        assert!(matches!(
            store.fetch_items_for_transfer(vec![first_id.clone(), first_id]),
            Ok(TransferFetchOutcome::Rejected {
                reason: crate::interface::TransferFetchRejection::DuplicateItemId { .. }
            })
        ));
        assert!(matches!(
            store.fetch_items_for_transfer(vec![second_id, "missing".to_string()]),
            Ok(TransferFetchOutcome::Rejected {
                reason: crate::interface::TransferFetchRejection::MissingItem { .. }
            })
        ));

        let too_many_ids = (0..=MAXIMUM_TRANSFER_ITEM_COUNT)
            .map(|index| format!("missing-{index}"))
            .collect();
        assert!(matches!(
            store.fetch_items_for_transfer(too_many_ids),
            Ok(TransferFetchOutcome::Rejected {
                reason: crate::interface::TransferFetchRejection::TooManyItems
            })
        ));
    }

    #[test]
    fn test_dedup_returns_empty_string() {
        let store = ClipboardStore::new_in_memory().unwrap();
        let id = store.save_text("hello world".into(), None, None).unwrap();
        assert!(!id.is_empty());

        let dup = store.save_text("hello world".into(), None, None).unwrap();
        assert!(dup.is_empty());
    }

    #[test]
    fn suspension_waits_for_admitted_work_and_is_terminal() {
        let store = Arc::new(ClipboardStore::new_in_memory().unwrap());
        let permit = store.admission.admit().unwrap();
        let (finished_tx, finished_rx) = std::sync::mpsc::channel();
        let suspending_store = Arc::clone(&store);

        let suspending_thread = std::thread::spawn(move || {
            suspending_store.prepare_for_suspend();
            finished_tx.send(()).unwrap();
        });

        while !matches!(
            &*store.admission.lifecycle.lock(),
            StoreLifecycle::Draining { .. }
        ) {
            std::thread::yield_now();
        }
        assert!(matches!(
            finished_rx.try_recv(),
            Err(std::sync::mpsc::TryRecvError::Empty)
        ));

        drop(permit);
        finished_rx.recv().unwrap();
        suspending_thread.join().unwrap();

        assert_eq!(
            store.save_text("too late".into(), None, None),
            Err(ClipKittyError::StoreSuspended)
        );
        store.prepare_for_suspend();
    }

    #[test]
    fn suspension_transition_cancels_the_admitted_search_atomically() {
        let admission = StoreAdmission::new();
        let token = CancellationToken::new();
        let permit = admission.admit_search(token.clone()).unwrap();

        admission.seal_for_suspension();
        assert!(token.is_cancelled());
        assert!(matches!(
            admission.claim_suspension(),
            SuspensionStart::Leader
        ));

        drop(permit);
        admission.wait_for_operations();
        admission.finish_suspension();
    }

    #[tokio::test]
    async fn search_completion_reaches_waiting_and_late_observers() {
        let (finish, completion) = watch::channel(None);
        let operation = SearchOperation {
            token: CancellationToken::new(),
            completion,
        };
        let result = Ok(SearchOutcome::Cancelled);
        tokio::time::timeout(std::time::Duration::from_secs(2), async {
            // Poll both observers before publishing, then close the channel.
            let (first, second, ()) = tokio::join!(
                biased;
                operation.await_result(),
                operation.await_result(),
                async {
                    finish.send(Some(result.clone())).unwrap();
                    drop(finish);
                },
            );
            assert_eq!(first, result);
            assert_eq!(second, result);
            assert_eq!(operation.await_result().await, result);
        })
        .await
        .expect("a search observer missed completion");
    }

    #[tokio::test]
    async fn abandoned_search_wakes_observers_with_an_error() {
        let (finish, completion) = watch::channel(None);
        let operation = SearchOperation {
            token: CancellationToken::new(),
            completion,
        };
        let (outcome, ()) = tokio::join!(
            biased;
            tokio::time::timeout(std::time::Duration::from_secs(2), operation.await_result()),
            async { drop(finish) },
        );
        assert!(matches!(
            outcome.unwrap(),
            Err(ClipKittyError::IndexError(_))
        ));
    }

    #[tokio::test]
    async fn bookmark_search_filters_prefix_and_contains_matches() {
        let store = ClipboardStore::new_in_memory().unwrap();
        let prefix = store.save_text("example".into(), None, None).unwrap();
        let contains = store.save_text("next".into(), None, None).unwrap();
        store.add_tag(prefix.clone(), ItemTag::Bookmark).unwrap();
        store.add_tag(contains.clone(), ItemTag::Bookmark).unwrap();
        store.save_text("extra".into(), None, None).unwrap();
        store.save_text("text".into(), None, None).unwrap();

        for query in ["e", "ex", "^ex"] {
            let result = store
                .search_filtered(
                    query.into(),
                    ItemQueryFilter::Tagged {
                        tag: ItemTag::Bookmark,
                    },
                    ListPresentationProfile::CompactRow,
                )
                .await
                .unwrap();
            let ids: Vec<_> = result
                .matches
                .iter()
                .map(|m| &m.item_metadata.item_id)
                .collect();
            if query == "^ex" {
                assert_eq!(ids, [&prefix]);
            } else {
                assert_eq!(ids, [&prefix, &contains]);
            }
        }
    }

    #[tokio::test]
    async fn browser_filters_apply_to_browse_short_and_trigram_queries() {
        use crate::interface::ContentTypeFilter;

        let store = ClipboardStore::new_in_memory().unwrap();
        let text = store.save_text("needle".into(), None, None).unwrap();
        let link = store
            .save_text("https://needle.example.com".into(), None, None)
            .unwrap();
        store.add_tag(link.clone(), ItemTag::Bookmark).unwrap();

        for (filter, expected) in [
            (
                ItemQueryFilter::ContentType {
                    content_type: ContentTypeFilter::Text,
                },
                text,
            ),
            (
                ItemQueryFilter::Tagged {
                    tag: ItemTag::Bookmark,
                },
                link,
            ),
        ] {
            for query in ["", "ne", "needle"] {
                let result = store
                    .search_filtered(query.into(), filter, ListPresentationProfile::CompactRow)
                    .await
                    .unwrap();
                assert_eq!(result.total_count, 1, "{filter:?}, {query:?}");
                assert_eq!(result.matches[0].item_metadata.item_id, expected);
            }
        }
    }

    #[tokio::test]
    async fn suspended_store_rejects_new_searches() {
        let store = ClipboardStore::new_in_memory().unwrap();
        store.prepare_for_suspend();

        let operation = store.start_search(
            "too late".to_string(),
            ItemQueryFilter::All,
            ListPresentationProfile::CompactRow,
        );
        assert_eq!(
            operation.await_result().await,
            Err(ClipKittyError::StoreSuspended)
        );
    }

    #[test]
    fn suspended_store_releases_database_and_index_for_same_path_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let db_path = temp.path().join("reopen.db");
        let store = ClipboardStore::open_at_path(&db_path).unwrap();
        let item_id = store
            .save_text("survives terminal suspension".into(), None, None)
            .unwrap();

        store.prepare_for_suspend();
        assert!(matches!(
            store.db.pool(),
            Err(crate::database::DatabaseError::Suspended)
        ));

        let reopened = ClipboardStore::open_at_path(&db_path).unwrap();
        assert_eq!(reopened.fetch_by_ids(vec![item_id]).unwrap().len(), 1);
        reopened.prepare_for_suspend();
    }

    #[test]
    fn failed_enqueue_rolls_back_the_item_and_sync_records() {
        let store = ClipboardStore::new_in_memory().unwrap();
        store
            .db
            .get_conn()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_enqueue BEFORE INSERT ON sync_index_queue
             BEGIN SELECT RAISE(ABORT, 'queue unavailable'); END;",
            )
            .unwrap();
        assert!(store
            .save_text("must roll back".into(), None, None)
            .is_err());
        assert_eq!(store.db.count_items().unwrap(), 0);
        assert_eq!(store.indexer.num_docs(), 0);
        let sync = SyncStore::new(&store.db.pool().unwrap());
        assert!(!sync.has_index_work().unwrap());
        #[cfg(feature = "sync")]
        {
            assert!(store.pending_local_events().unwrap().is_empty());
            assert!(sync.fetch_all_snapshots().unwrap().is_empty());
        }
    }

    #[cfg(feature = "sync")]
    #[test]
    fn failed_sync_event_keeps_the_original_clip_and_queued_rebuild() {
        let store = ClipboardStore::new_in_memory().unwrap();
        let id = store.save_text("original".into(), None, None).unwrap();
        store.add_tag(id.clone(), ItemTag::Bookmark).unwrap();
        let original = store.fetch_by_ids(vec![id.clone()]).unwrap();
        store.enqueue_full_index_rebuild().unwrap();
        let sync = SyncStore::new(&store.db.pool().unwrap());
        let queue = sync.fetch_index_queue(10).unwrap();
        store
            .db
            .get_conn()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_event BEFORE INSERT ON sync_events
             BEGIN SELECT RAISE(ABORT, 'event unavailable'); END;",
            )
            .unwrap();

        assert!(store
            .update_text_item(id.clone(), "changed".into())
            .is_err());
        assert!(store.remove_tag(id.clone(), ItemTag::Bookmark).is_err());
        assert!(store.delete_item(id.clone()).is_err());
        assert!(store.clear().is_err());
        assert_eq!(store.fetch_by_ids(vec![id]).unwrap(), original);
        assert_eq!(sync.fetch_index_queue(10).unwrap(), queue);
        assert_eq!(store.pending_local_events().unwrap().len(), 2);
    }

    #[test]
    fn wrong_kind_edits_leave_content_and_events_unchanged() {
        let store = ClipboardStore::new_in_memory().unwrap();
        let text = store.save_text("plain text".into(), None, None).unwrap();
        let image = store
            .save_image(vec![1, 2], None, None, None, false)
            .unwrap();
        let ids = vec![text.clone(), image.clone()];
        let original = store.fetch_by_ids(ids.clone()).unwrap();
        assert!(store
            .update_link_metadata(text.clone(), LinkMetadataState::Pending)
            .is_err());
        assert!(store
            .update_image_description(text, "image".into())
            .is_err());
        assert!(store.update_text_item(image, "text".into()).is_err());
        assert_eq!(store.fetch_by_ids(ids).unwrap(), original);
        #[cfg(feature = "sync")]
        assert_eq!(store.pending_local_events().unwrap().len(), 2);
    }

    #[tokio::test]
    async fn writer_contention_preserves_committed_work_across_reopen() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("locked.db");
        let store = ClipboardStore::open_at_path(&path).unwrap();
        let index =
            tantivy::Index::open_in_dir(ClipboardStore::index_path_for_database(&path)).unwrap();
        let writer: tantivy::IndexWriter = index.writer_with_num_threads(1, 20_000_000).unwrap();

        let id = store.save_text("recoverable".into(), None, None).unwrap();
        assert_eq!(store.fetch_by_ids(vec![id.clone()]).unwrap().len(), 1);
        assert_eq!(store.indexer.num_docs(), 0);
        assert!(store.process_index_queue(10).is_err());
        assert!(SyncStore::new(&store.db.pool().unwrap())
            .has_index_work()
            .unwrap());
        #[cfg(feature = "sync")]
        {
            assert!(
                store
                    .get_sync_device_state("test".into())
                    .unwrap()
                    .index_dirty
            );
            assert_eq!(store.pending_local_events().unwrap().len(), 1);
        }
        store.prepare_for_suspend();
        writer.wait_merging_threads().unwrap();
        let reopened = ClipboardStore::open_at_path(&path).unwrap();
        let result = reopened
            .search("recoverable".into(), ListPresentationProfile::CompactRow)
            .await
            .unwrap();
        assert_eq!(result.matches.len(), 1);
        assert_eq!(result.matches[0].item_metadata.item_id, id);
        assert!(!SyncStore::new(&reopened.db.pool().unwrap())
            .has_index_work()
            .unwrap());
    }

    #[test]
    fn replay_after_failed_acknowledgement_does_not_duplicate_documents() {
        let store = ClipboardStore::new_in_memory().unwrap();
        store
            .db
            .get_conn()
            .unwrap()
            .execute_batch(
                "CREATE TRIGGER reject_ack BEFORE DELETE ON sync_index_queue
             BEGIN SELECT RAISE(ABORT, 'ack unavailable'); END;",
            )
            .unwrap();
        store.save_text("committed".into(), None, None).unwrap();
        assert_eq!(store.indexer.num_docs(), 1);
        let sync = SyncStore::new(&store.db.pool().unwrap());
        assert!(sync.has_index_work().unwrap());
        store
            .db
            .get_conn()
            .unwrap()
            .execute_batch("DROP TRIGGER reject_ack;")
            .unwrap();
        store.process_index_queue(10).unwrap();
        assert!(!sync.has_index_work().unwrap());
        assert_eq!(store.indexer.num_docs(), 1);
    }

    #[tokio::test]
    async fn local_edits_are_searchable_during_and_after_a_queued_reset() {
        let store = ClipboardStore::new_in_memory().unwrap();
        let id = store.save_text("oldsecret".into(), None, None).unwrap();
        for i in 0..LOCAL_INDEX_BATCH {
            store
                .db
                .insert_item(&StoredItem::new_text(format!("older clip {i}"), None, None))
                .unwrap();
        }
        store.enqueue_full_index_rebuild().unwrap();
        store
            .db
            .get_conn()
            .unwrap()
            .execute("UPDATE sync_index_queue SET updated_at = 0", [])
            .unwrap();
        store
            .update_text_item(id.clone(), "newword".into())
            .unwrap();
        let hits = store
            .search("newword".into(), ListPresentationProfile::CompactRow)
            .await
            .unwrap();
        assert_eq!(hits.matches[0].item_metadata.item_id, id);
        assert!(store
            .search("oldsecret".into(), ListPresentationProfile::CompactRow)
            .await
            .unwrap()
            .matches
            .is_empty());
        store.enqueue_full_index_rebuild().unwrap();
        let saved = store.save_text("freshclip".into(), None, None).unwrap();
        store.process_index_queue(LOCAL_INDEX_BATCH).unwrap();
        let hits = store
            .search("freshclip".into(), ListPresentationProfile::CompactRow)
            .await
            .unwrap();
        assert_eq!(hits.matches[0].item_metadata.item_id, saved);
        assert_eq!(store.indexer.num_docs(), u64::from(LOCAL_INDEX_BATCH) + 2);
    }

    #[cfg(feature = "sync")]
    #[test]
    fn legacy_dirty_flag_without_queue_is_repaired_on_open() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("legacy.db");
        let store = ClipboardStore::open_at_path(&path).unwrap();
        store
            .db
            .insert_item(&StoredItem::new_text("unindexed".into(), None, None))
            .unwrap();
        SyncStore::new(&store.db.pool().unwrap())
            .set_dirty_flag("index_dirty", true)
            .unwrap();
        store.prepare_for_suspend();

        let reopened = ClipboardStore::open_at_path(&path).unwrap();
        assert_eq!(reopened.indexer.num_docs(), 1);
        let sync = SyncStore::new(&reopened.db.pool().unwrap());
        assert!(!sync.get_dirty_flag("index_dirty").unwrap());
        assert!(!sync.has_index_work().unwrap());
    }

    #[test]
    fn queued_full_index_rebuild_resets_stale_index_documents() {
        let store = ClipboardStore::new_in_memory().unwrap();
        let stale = insert_indexed_text_with_timestamp(&store, "stale search unit", 1000);
        store.indexer.commit().unwrap();
        assert_eq!(store.indexer.num_docs(), 1);

        store.db.delete_item(stale.id.unwrap()).unwrap();

        assert_eq!(store.enqueue_full_index_rebuild().unwrap(), 0);
        let outcome = store.process_index_queue(64).unwrap();
        assert!(matches!(
            outcome,
            crate::interface::IndexMaintenanceOutcome::Completed { processed: 1 }
        ));
        assert_eq!(store.indexer.num_docs(), 0);
    }

    #[test]
    fn queued_full_index_rebuild_processes_reset_before_live_upserts() {
        let store = ClipboardStore::new_in_memory().unwrap();
        insert_indexed_text_with_timestamp(&store, "live search unit", 1000);
        store.indexer.commit().unwrap();
        assert_eq!(store.indexer.num_docs(), 1);

        assert_eq!(store.enqueue_full_index_rebuild().unwrap(), 1);
        let reset_pass = store.process_index_queue(1).unwrap();
        assert!(matches!(
            reset_pass,
            crate::interface::IndexMaintenanceOutcome::MoreRemaining {
                processed: 1,
                remaining: 1
            }
        ));
        assert_eq!(store.indexer.num_docs(), 0);

        let upsert_pass = store.process_index_queue(1).unwrap();
        assert!(matches!(
            upsert_pass,
            crate::interface::IndexMaintenanceOutcome::Completed { processed: 1 }
        ));
        assert_eq!(store.indexer.num_docs(), 1);
    }

    #[tokio::test]
    async fn update_timestamp_refreshes_search_ranking_timestamp() {
        let store = ClipboardStore::new_in_memory().unwrap();
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        let first = insert_indexed_text_with_timestamp(&store, "this is a test 1", now - 10);
        let second = insert_indexed_text_with_timestamp(&store, "this is a test 2", now - 5);
        store.indexer.commit().unwrap();

        let initial = store
            .search(
                "this is a test".to_string(),
                ListPresentationProfile::CompactRow,
            )
            .await
            .unwrap();
        assert_eq!(initial.matches[0].item_metadata.item_id, second.item_id);

        store.update_timestamp(first.item_id.clone()).unwrap();

        let after_touch = store
            .search(
                "this is a test".to_string(),
                ListPresentationProfile::CompactRow,
            )
            .await
            .unwrap();
        assert_eq!(after_touch.matches[0].item_metadata.item_id, first.item_id);
    }

    #[tokio::test]
    async fn second_consumer_search_cancels_first_consumers_in_flight_search() {
        // Pins the single-flight search contract: starting any
        // search cancels the previous in-flight one, so each UI surface must
        // funnel interactive searches through a single owner.
        let store = ClipboardStore::new_in_memory().unwrap();
        let now = time::OffsetDateTime::now_utc().unix_timestamp();
        for i in 0..100i64 {
            insert_indexed_text_with_timestamp(&store, &format!("invoice draft {i}"), now - i);
        }
        store.indexer.commit().unwrap();

        let first = store.start_search(
            "invoice".to_string(),
            ItemQueryFilter::All,
            ListPresentationProfile::CompactRow,
        );
        let _second = store.start_search(
            String::new(),
            ItemQueryFilter::All,
            ListPresentationProfile::CompactRow,
        );

        let outcome = first.await_result().await.unwrap();
        assert_eq!(outcome, SearchOutcome::Cancelled);
    }
}
