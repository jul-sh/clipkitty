use crate::database::Database;
use crate::indexer::Indexer;
use crate::interface::{
    ClipKittyError, ItemTag, LinkMetadataPayload, LinkMetadataState, NewFileInput,
};
use crate::models::StoredItem;
use time::OffsetDateTime;

// ═══════════════════════════════════════════════════════════════════════════════
// Outcome types — callers use these to decide what sync events to emit.
// ═══════════════════════════════════════════════════════════════════════════════

/// Outcome of a save operation that may deduplicate.
#[allow(dead_code)]
pub(crate) enum InsertOutcome {
    /// A duplicate was found; the existing item was touched.
    Deduplicated {
        existing_id: i64,
        item_id: String,
        touched_at_unix: i64,
    },
    /// A new item was inserted.
    Inserted {
        new_id: i64,
        item_id: String,
        item: StoredItem,
    },
}

impl InsertOutcome {
    /// Return the FFI-facing item_id (empty string for dedupe, stable item_id for new).
    pub(crate) fn ffi_id(&self) -> String {
        match self {
            InsertOutcome::Deduplicated { .. } => String::new(),
            InsertOutcome::Inserted { item_id, .. } => item_id.clone(),
        }
    }
}

/// Outcome of a re-indexing operation.
pub(crate) enum ReindexOutcome {
    /// Indexing succeeded.
    Indexed,
    /// Indexing failed; the search index is now stale.
    IndexFailed,
}

/// Outcome of touching an item timestamp.
pub(crate) enum TouchOutcome {
    /// The database timestamp and search index timestamp were both updated.
    Indexed { timestamp_unix: i64 },
    /// The database timestamp was updated, but the search index is now stale.
    IndexFailed { timestamp_unix: i64 },
}

/// Resolved link metadata fields after normalization.
#[allow(dead_code)]
pub(crate) struct ResolvedLinkMetadata {
    pub title: Option<String>,
    pub description: Option<String>,
    pub image_data: Option<Vec<u8>>,
}

/// Outcome of a prune operation.
#[allow(dead_code)]
pub(crate) struct PruneOutcome {
    pub deleted_ids: Vec<String>,
    pub bytes_freed: u64,
}

// ═══════════════════════════════════════════════════════════════════════════════
// Save operations — pure local mutations (DB + indexer).
// ═══════════════════════════════════════════════════════════════════════════════

pub(crate) fn save_text(
    db: &Database,
    indexer: &Indexer,
    text: String,
    source_app: Option<String>,
    source_app_bundle_id: Option<String>,
) -> Result<InsertOutcome, ClipKittyError> {
    let item = StoredItem::new_text(text, source_app, source_app_bundle_id);
    dedupe_or_insert_and_index(db, indexer, item)
}

pub(crate) fn save_files(
    db: &Database,
    indexer: &Indexer,
    files: Vec<NewFileInput>,
    source_app: Option<String>,
    source_app_bundle_id: Option<String>,
) -> Result<InsertOutcome, ClipKittyError> {
    if files.is_empty() {
        return Err(ClipKittyError::InvalidInput("No files provided".into()));
    }
    let item = StoredItem::new_files(files, source_app, source_app_bundle_id);
    dedupe_or_insert_and_index(db, indexer, item)
}

pub(crate) fn save_image(
    db: &Database,
    indexer: &Indexer,
    image_data: Vec<u8>,
    thumbnail: Option<Vec<u8>>,
    source_app: Option<String>,
    source_app_bundle_id: Option<String>,
    is_animated: bool,
) -> Result<InsertOutcome, ClipKittyError> {
    if image_data.is_empty() {
        return Err(ClipKittyError::InvalidInput("Empty image data".into()));
    }

    let item = StoredItem::new_image_with_thumbnail(
        image_data,
        thumbnail,
        source_app,
        source_app_bundle_id,
        is_animated,
    );
    dedupe_or_insert_and_index(db, indexer, item)
}

pub(crate) fn update_link_metadata(
    db: &Database,
    item_id: i64,
    title: Option<String>,
    description: Option<String>,
    image_data: Option<Vec<u8>>,
) -> Result<ResolvedLinkMetadata, ClipKittyError> {
    let title = title.and_then(non_empty);
    let description = description.and_then(non_empty);
    let state = match (title, description, image_data) {
        (None, None, None) => LinkMetadataState::Failed,
        (None, Some(_), None) => LinkMetadataState::Failed,
        (Some(title), description, None) => LinkMetadataState::Loaded {
            payload: LinkMetadataPayload::TitleOnly { title, description },
        },
        (None, description, Some(image_data)) => LinkMetadataState::Loaded {
            payload: LinkMetadataPayload::ImageOnly {
                image_data,
                description,
            },
        },
        (Some(title), description, Some(image_data)) => LinkMetadataState::Loaded {
            payload: LinkMetadataPayload::TitleAndImage {
                title,
                image_data,
                description,
            },
        },
    };
    let (title, description, image_data) = state.to_database_fields();

    db.update_link_metadata(
        item_id,
        title.as_deref(),
        description.as_deref(),
        image_data.as_deref(),
    )?;

    Ok(ResolvedLinkMetadata {
        title,
        description,
        image_data,
    })
}

pub(crate) fn update_image_description(
    db: &Database,
    indexer: &Indexer,
    item_id: i64,
    description: String,
) -> Result<ReindexOutcome, ClipKittyError> {
    // `description` arrives already in stored form (see
    // `format_image_description`), carrying the "Image: " label the way File
    // items carry "File:". It is persisted and indexed verbatim.
    db.update_image_description(item_id, &description)?;
    if let Some(item) = get_stored_item(db, item_id)? {
        let index_result = indexer
            .add_document(&item.item_id, &description, item.timestamp_unix)
            .and_then(|_| indexer.commit());
        if index_result.is_err() {
            return Ok(ReindexOutcome::IndexFailed);
        }
    }
    Ok(ReindexOutcome::Indexed)
}

pub(crate) fn update_text_item(
    db: &Database,
    indexer: &Indexer,
    item_id: i64,
    text: String,
) -> Result<ReindexOutcome, ClipKittyError> {
    let content_hash = StoredItem::hash_string(&text);

    db.update_text_item(item_id, &text, &content_hash)?;
    if let Some(item) = get_stored_item(db, item_id)? {
        let index_result = indexer
            .add_document(&item.item_id, &text, item.timestamp_unix)
            .and_then(|_| indexer.commit());
        if index_result.is_err() {
            return Ok(ReindexOutcome::IndexFailed);
        }
    }
    Ok(ReindexOutcome::Indexed)
}

pub(crate) fn update_timestamp(
    db: &Database,
    indexer: &Indexer,
    item_id: i64,
) -> Result<TouchOutcome, ClipKittyError> {
    let now = OffsetDateTime::now_utc();
    db.update_timestamp(item_id, now)?;
    let timestamp_unix = now.unix_timestamp();

    if let Some(item) = get_stored_item(db, item_id)? {
        let index_result = indexer
            .add_document(&item.item_id, &index_text(&item), timestamp_unix)
            .and_then(|_| indexer.commit());
        if index_result.is_err() {
            return Ok(TouchOutcome::IndexFailed { timestamp_unix });
        }
    }

    Ok(TouchOutcome::Indexed { timestamp_unix })
}

pub(crate) fn add_tag(db: &Database, item_id: i64, tag: ItemTag) -> Result<(), ClipKittyError> {
    db.add_tag(item_id, tag)?;
    Ok(())
}

pub(crate) fn remove_tag(db: &Database, item_id: i64, tag: ItemTag) -> Result<(), ClipKittyError> {
    db.remove_tag(item_id, tag)?;
    Ok(())
}

pub(crate) fn delete_item(
    db: &Database,
    indexer: &Indexer,
    item_id: i64,
) -> Result<ReindexOutcome, ClipKittyError> {
    // Fetch the string item_id before deleting from DB (needed for index deletion).
    let string_item_id = get_stored_item(db, item_id)?.map(|item| item.item_id);
    db.delete_item(item_id)?;
    let _ = db.reclaim_unused_space();
    if let Some(sid) = string_item_id {
        // The row is already gone, so an index failure cannot be undone by
        // returning an error — it would only hide the successful delete. Report
        // it the way the update paths do so the caller marks the index dirty.
        let index_result = indexer.delete_document(&sid).and_then(|_| indexer.commit());
        if index_result.is_err() {
            return Ok(ReindexOutcome::IndexFailed);
        }
    }
    Ok(ReindexOutcome::Indexed)
}

pub(crate) fn clear(db: &Database, indexer: &Indexer) -> Result<(), ClipKittyError> {
    db.clear_all()?;
    indexer.clear()?;
    Ok(())
}

pub(crate) fn prune_to_size(
    db: &Database,
    indexer: &Indexer,
    max_bytes: i64,
    keep_ratio: f64,
) -> Result<PruneOutcome, ClipKittyError> {
    // Compute the prune set exactly once, then delete that same set from both
    // the search index and the database. Recomputing it per-store let the two
    // sides disagree about which rows were pruned.
    let prunable = db.get_prunable_ids(max_bytes, keep_ratio)?;

    for (_row_id, item_id) in &prunable {
        indexer.delete_document(item_id)?;
    }
    if !prunable.is_empty() {
        indexer.commit()?;
    }

    let row_ids: Vec<i64> = prunable.iter().map(|(row_id, _)| *row_id).collect();
    let deleted_ids: Vec<String> = prunable.into_iter().map(|(_, item_id)| item_id).collect();
    // Preserves the previous return semantics: the number of rows the prune
    // pass removed (the old `prune_to_size` returned its own planned count).
    let bytes_freed = db.delete_items_by_ids(&row_ids)? as u64;
    if bytes_freed > 0 {
        let _ = db.reclaim_unused_space();
    }
    Ok(PruneOutcome {
        deleted_ids,
        bytes_freed,
    })
}

// ═══════════════════════════════════════════════════════════════════════════════
// Internal helpers
// ═══════════════════════════════════════════════════════════════════════════════

fn dedupe_or_insert_and_index(
    db: &Database,
    indexer: &Indexer,
    item: StoredItem,
) -> Result<InsertOutcome, ClipKittyError> {
    if let Some(existing) = db.find_by_hash(&item.content_hash)? {
        if let Some(id) = existing.id {
            let now = OffsetDateTime::now_utc();
            db.update_timestamp(id, now)?;
            indexer.add_document(
                &existing.item_id,
                &index_text(&existing),
                now.unix_timestamp(),
            )?;
            indexer.commit()?;

            return Ok(InsertOutcome::Deduplicated {
                existing_id: id,
                item_id: existing.item_id.clone(),
                touched_at_unix: now.unix_timestamp(),
            });
        }
    }

    let index_text = index_text(&item);
    let stable_item_id = item.item_id.clone();
    let id = db.insert_item(&item)?;
    indexer.add_document(&item.item_id, &index_text, item.timestamp_unix)?;
    indexer.commit()?;

    Ok(InsertOutcome::Inserted {
        new_id: id,
        item_id: stable_item_id,
        item,
    })
}

fn get_stored_item(db: &Database, item_id: i64) -> Result<Option<StoredItem>, ClipKittyError> {
    Ok(db.fetch_items_by_ids(&[item_id])?.into_iter().next())
}

fn index_text(item: &StoredItem) -> String {
    item.searchable_text().into_owned()
}

fn non_empty(value: String) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_string())
}
