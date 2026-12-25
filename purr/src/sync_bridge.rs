//! Bridge between store mutations and the sync event system.
//!
//! Local events, their projections, and the corresponding read-model writes
//! use the same transaction.
//!
//! This entire module is compiled only when the `sync` feature is enabled.

use purr_sync::event::ItemEvent;
use purr_sync::projector;
use purr_sync::snapshot::ItemSnapshot;
use purr_sync::store::{ProjectionState, SyncStore};
use purr_sync::types::{
    ApplyResult, FileSnapshotEntry, ItemAggregate, ItemEventPayload, ItemSnapshotData,
    LinkMetadataSnapshot, TypeSpecificData, VersionVector,
};

use crate::interface::{ClipKittyError, ClipboardContent, LinkMetadataState};
use crate::models::StoredItem;
use rusqlite::Transaction;

// ═══════════════════════════════════════════════════════════════════════════════
// Snapshot builders — convert local types to sync transport types
// ═══════════════════════════════════════════════════════════════════════════════

/// Build an ItemSnapshotData from a StoredItem for sync transport.
pub(crate) fn snapshot_from_stored_item(item: &StoredItem) -> ItemSnapshotData {
    snapshot_from_stored_item_with_bookmark(item, false)
}

/// Build an ItemSnapshotData from a StoredItem, carrying bookmark state when the
/// caller is reconstructing a full local aggregate rather than an insert event.
pub(crate) fn snapshot_from_stored_item_with_bookmark(
    item: &StoredItem,
    is_bookmarked: bool,
) -> ItemSnapshotData {
    let type_specific = match &item.content {
        ClipboardContent::Text { value } => TypeSpecificData::Text {
            value: value.clone(),
        },
        ClipboardContent::Color { value } => TypeSpecificData::Color {
            value: value.clone(),
        },
        ClipboardContent::Link {
            url,
            metadata_state,
        } => TypeSpecificData::Link {
            url: url.clone(),
            metadata: match metadata_state {
                LinkMetadataState::Pending => None,
                LinkMetadataState::Loaded { .. } | LinkMetadataState::Failed => {
                    Some(link_metadata_snapshot(metadata_state))
                }
            },
        },
        ClipboardContent::Image {
            data,
            description,
            is_animated,
        } => TypeSpecificData::Image {
            data_base64: base64_encode(data),
            description: description.clone(),
            is_animated: *is_animated,
        },
        ClipboardContent::File {
            display_name,
            files,
        } => TypeSpecificData::File {
            display_name: display_name.clone(),
            files: files
                .iter()
                .map(|f| FileSnapshotEntry {
                    path: f.path.clone(),
                    filename: f.filename.clone(),
                    file_size: f.file_size,
                    uti: f.uti.clone(),
                    bookmark_data_base64: base64_encode(&f.bookmark_data),
                    file_status: f.file_status.to_database_str(),
                })
                .collect(),
        },
    };

    let thumbnail_base64 = match &item.content {
        ClipboardContent::File { .. } => None,
        _ => item.thumbnail_bytes().map(base64_encode),
    };

    ItemSnapshotData {
        content_type: item.content.database_type().to_string(),
        content_text: item.content.text_content().to_string(),
        content_hash: item.content_hash.clone(),
        source_app: item.source_app.clone(),
        source_app_bundle_id: item.source_app_bundle_id.clone(),
        timestamp_unix: item.timestamp_unix,
        is_bookmarked,
        thumbnail_base64,
        color_rgba: item.color_rgba,
        type_specific,
    }
}

/// Convert resolved link metadata into a sync transport snapshot.
pub(crate) fn link_metadata_snapshot(state: &LinkMetadataState) -> LinkMetadataSnapshot {
    let (title, description, image_data) = state.as_database_fields();
    LinkMetadataSnapshot {
        title: title.map(str::to_owned),
        description: description.map(str::to_owned),
        image_data_base64: image_data.map(base64_encode),
    }
}

fn base64_encode(data: &[u8]) -> String {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD.encode(data)
}

fn base64_decode(s: &str) -> Result<Vec<u8>, String> {
    use base64::Engine;
    base64::engine::general_purpose::STANDARD
        .decode(s)
        .map_err(|e| format!("base64 decode error: {e}"))
}

/// Reconstruct a StoredItem from an ItemSnapshotData (reverse of snapshot_from_stored_item).
/// Used to materialize remote sync changes into the local items table.
pub(crate) fn stored_item_from_snapshot(
    item_id: String,
    snapshot: &purr_sync::types::ItemSnapshotData,
) -> Result<crate::models::StoredItem, String> {
    use crate::interface::{
        ClipboardContent, FileEntry, FilePreviewSnapshot, FileStatus, LinkMetadataState,
    };

    let content = match &snapshot.type_specific {
        purr_sync::types::TypeSpecificData::Text { value } => ClipboardContent::Text {
            value: value.clone(),
        },
        purr_sync::types::TypeSpecificData::Color { value } => ClipboardContent::Color {
            value: value.clone(),
        },
        purr_sync::types::TypeSpecificData::Link { url, metadata } => {
            let metadata_state = match metadata {
                Some(meta) => {
                    let image_data = meta
                        .image_data_base64
                        .as_deref()
                        .filter(|s| !s.is_empty())
                        .map(base64_decode)
                        .transpose()?;
                    LinkMetadataState::from_database(
                        meta.title.as_deref(),
                        meta.description.as_deref(),
                        image_data,
                    )?
                }
                None => LinkMetadataState::Pending,
            };
            ClipboardContent::Link {
                url: url.clone(),
                metadata_state,
            }
        }
        purr_sync::types::TypeSpecificData::Image {
            data_base64,
            description,
            is_animated,
        } => ClipboardContent::Image {
            data: base64_decode(data_base64)?,
            description: description.clone(),
            is_animated: *is_animated,
        },
        purr_sync::types::TypeSpecificData::File {
            display_name,
            files,
        } => {
            let entries = files
                .iter()
                .map(|f| {
                    Ok(FileEntry {
                        path: f.path.clone(),
                        filename: f.filename.clone(),
                        file_size: f.file_size,
                        uti: f.uti.clone(),
                        bookmark_data: base64_decode(&f.bookmark_data_base64)?,
                        file_status: FileStatus::from_database_str(&f.file_status),
                        preview: FilePreviewSnapshot::not_captured(),
                    })
                })
                .collect::<Result<Vec<_>, String>>()?;
            ClipboardContent::File {
                display_name: display_name.clone(),
                files: entries,
            }
        }
    };

    let thumbnail = match &content {
        // Legacy checkpoints can have an absent or stale thumbnail after a
        // metadata update. Keep the typed link payload authoritative.
        ClipboardContent::File { .. } | ClipboardContent::Link { .. } => None,
        _ => snapshot
            .thumbnail_base64
            .as_deref()
            .filter(|s| !s.is_empty())
            .map(base64_decode)
            .transpose()?,
    };

    Ok(crate::models::StoredItem {
        id: None,
        item_id,
        content,
        content_hash: snapshot.content_hash.clone(),
        timestamp_unix: snapshot.timestamp_unix,
        source_app: snapshot.source_app.clone(),
        source_app_bundle_id: snapshot.source_app_bundle_id.clone(),
        thumbnail,
        color_rgba: snapshot.color_rgba,
    })
}

pub(crate) struct SyncEmitter {
    device_id: parking_lot::Mutex<String>,
}

impl SyncEmitter {
    pub fn new() -> Self {
        Self {
            device_id: parking_lot::Mutex::new("local".to_string()),
        }
    }

    pub fn set_device_id(&self, device_id: String) {
        *self.device_id.lock() = device_id;
    }

    pub fn create(
        &self,
        tx: &Transaction<'_>,
        item_id: &str,
        snapshot: ItemSnapshotData,
    ) -> Result<(), ClipKittyError> {
        self.append(tx, item_id, ItemEventPayload::ItemCreated { snapshot })
    }

    pub fn update(
        &self,
        tx: &Transaction<'_>,
        item_id: &str,
        payload: impl FnOnce(VersionVector) -> ItemEventPayload,
    ) -> Result<(), ClipKittyError> {
        let Some(projection) = SyncStore::fetch_projection_on_connection(tx, item_id)? else {
            // Older local-only items have never participated in sync.
            return Ok(());
        };
        match projection.state {
            ProjectionState::Materialized { versions } => {
                self.append(tx, item_id, payload(versions))
            }
            ProjectionState::PendingMaterialization { .. } => {
                Err(ClipKittyError::DataInconsistency(format!(
                    "global item `{item_id}` is pending materialization for a local mutation"
                )))
            }
            ProjectionState::Tombstoned { .. } => Err(ClipKittyError::DataInconsistency(format!(
                "global item `{item_id}` is tombstoned for a local mutation"
            ))),
        }
    }

    fn append(
        &self,
        tx: &Transaction<'_>,
        item_id: &str,
        payload: ItemEventPayload,
    ) -> Result<(), ClipKittyError> {
        let event = ItemEvent::new_local(item_id.to_string(), &self.device_id.lock(), payload);
        let current = SyncStore::fetch_snapshot_on_connection(tx, item_id)?;
        let delta =
            match projector::apply_event(current.as_ref().map(|s| &s.aggregate), &event.payload) {
                ApplyResult::Applied(delta) => delta,
                ApplyResult::Ignored(reason) => {
                    return Err(ClipKittyError::DataInconsistency(format!(
                        "local sync event `{}` was ignored: {reason:?}",
                        event.payload_type()
                    )))
                }
                ApplyResult::Deferred(reason) => {
                    return Err(ClipKittyError::DataInconsistency(format!(
                        "local sync event `{}` was deferred: {reason:?}",
                        event.payload_type()
                    )))
                }
                ApplyResult::Forked(plan) => {
                    return Err(ClipKittyError::DataInconsistency(format!(
                        "local sync event `{}` unexpectedly forked: {}",
                        event.payload_type(),
                        plan.reason
                    )))
                }
            };

        let event_id = SyncStore::record_local_event_on_connection(tx, &event)?;
        let projection = match &delta.new_aggregate {
            ItemAggregate::Live(live) => ProjectionState::Materialized {
                versions: live.versions,
            },
            ItemAggregate::Tombstoned(tomb) => ProjectionState::Tombstoned {
                versions: tomb.versions,
            },
        };
        let snapshot = ItemSnapshot::compacted(
            item_id.to_owned(),
            current.map_or(0, |s| s.snapshot_revision),
            event_id,
            delta.new_aggregate,
        );
        SyncStore::upsert_snapshot_on_connection(tx, &snapshot)?;
        SyncStore::upsert_projection_on_connection(tx, item_id, &projection)?;
        Ok(())
    }
}
