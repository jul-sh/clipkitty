//! Local mutations. Every write uses the caller's transaction, including
//! sync emission and the durable work needed to bring Tantivy up to date.

use crate::database::Database;
use crate::interface::{ClipKittyError, ItemTag, LinkMetadataState};
use crate::models::StoredItem;
use purr_sync::store::SyncStore;
use purr_sync::types::IndexQueueEntry;
#[cfg(feature = "sync")]
use purr_sync::types::ItemEventPayload;
use rusqlite::Transaction;
use time::OffsetDateTime;

pub(crate) struct Mutation<'a> {
    // A local edit should be visible immediately even during a large rebuild.
    pub priority_item: Option<String>,
    pub tx: &'a Transaction<'a>,
    #[cfg(feature = "sync")]
    pub sync: &'a crate::sync_bridge::SyncEmitter,
}

impl Mutation<'_> {
    fn row_id(&self, item_id: &str) -> Result<i64, ClipKittyError> {
        Database::fetch_row_id_by_item_id_on(self.tx, item_id)?
            .ok_or_else(|| ClipKittyError::InvalidInput(format!("item not found: {item_id}")))
    }

    fn upsert(&mut self, item_id: &str) -> Result<(), ClipKittyError> {
        SyncStore::enqueue_index_entry(
            self.tx,
            &IndexQueueEntry::Upsert {
                item_id: item_id.to_owned(),
            },
        )?;
        self.priority_item = Some(item_id.to_owned());
        Ok(())
    }

    /// The public save API returns the empty string when an existing clip was touched.
    pub fn save(&mut self, item: StoredItem) -> Result<String, ClipKittyError> {
        if let Some((row_id, item_id)) = Database::find_by_hash_on(self.tx, &item.content_hash)? {
            self.touch_row(row_id, &item_id)?;
            return Ok(String::new());
        }

        Database::insert_item_on(self.tx, &item)?;
        #[cfg(feature = "sync")]
        self.sync.create(
            self.tx,
            &item.item_id,
            crate::sync_bridge::snapshot_from_stored_item(&item),
        )?;
        self.upsert(&item.item_id)?;
        Ok(item.item_id)
    }

    pub fn touch(&mut self, item_id: &str) -> Result<(), ClipKittyError> {
        self.touch_row(self.row_id(item_id)?, item_id)
    }

    fn touch_row(&mut self, row_id: i64, item_id: &str) -> Result<(), ClipKittyError> {
        let now = OffsetDateTime::now_utc();
        Database::update_timestamp_on(self.tx, row_id, now)?;
        #[cfg(feature = "sync")]
        self.sync
            .update(self.tx, item_id, |base| ItemEventPayload::ItemTouched {
                new_last_used_at_unix: now.unix_timestamp(),
                base_touch_version: base.touch,
            })?;
        self.upsert(item_id)
    }

    pub fn update_link_metadata(
        &self,
        item_id: &str,
        state: LinkMetadataState,
    ) -> Result<(), ClipKittyError> {
        let state = state.normalized();
        Database::update_link_metadata_on(self.tx, self.row_id(item_id)?, &state)?;
        #[cfg(feature = "sync")]
        self.sync.update(self.tx, item_id, |base| {
            ItemEventPayload::LinkMetadataUpdated {
                metadata: crate::sync_bridge::link_metadata_snapshot(&state),
                base_metadata_version: base.metadata,
            }
        })?;
        // Links are indexed by URL, independent of preview state.
        Ok(())
    }

    pub fn update_text(&mut self, item_id: &str, text: String) -> Result<(), ClipKittyError> {
        Database::update_text_item_on(self.tx, self.row_id(item_id)?, &text)?;
        #[cfg(feature = "sync")]
        self.sync
            .update(self.tx, item_id, |base| ItemEventPayload::TextEdited {
                new_text: text,
                base_content_version: base.content,
            })?;
        self.upsert(item_id)
    }

    pub fn update_image_description(
        &mut self,
        item_id: &str,
        description: &str,
    ) -> Result<(), ClipKittyError> {
        let description = crate::interface::format_image_description(description);
        Database::update_image_description_on(self.tx, self.row_id(item_id)?, &description)?;
        #[cfg(feature = "sync")]
        self.sync.update(self.tx, item_id, |base| {
            ItemEventPayload::ImageDescriptionUpdated {
                description,
                base_content_version: base.content,
            }
        })?;
        self.upsert(item_id)
    }

    pub fn add_tag(&self, item_id: &str, tag: ItemTag) -> Result<(), ClipKittyError> {
        Database::add_tag_on(self.tx, self.row_id(item_id)?, tag)?;
        #[cfg(feature = "sync")]
        self.sync
            .update(self.tx, item_id, |base| ItemEventPayload::BookmarkSet {
                base_bookmark_version: base.bookmark,
            })?;
        Ok(())
    }

    pub fn remove_tag(&self, item_id: &str, tag: ItemTag) -> Result<(), ClipKittyError> {
        Database::remove_tag_on(self.tx, self.row_id(item_id)?, tag)?;
        #[cfg(feature = "sync")]
        self.sync
            .update(self.tx, item_id, |base| ItemEventPayload::BookmarkCleared {
                base_bookmark_version: base.bookmark,
            })?;
        Ok(())
    }

    #[cfg(feature = "sync")]
    fn tombstone(&self, item_id: &str) -> Result<(), ClipKittyError> {
        self.sync
            .update(self.tx, item_id, |base| ItemEventPayload::ItemDeleted {
                base_existence_version: base.existence,
            })
    }

    pub fn delete(&self, item_id: String) -> Result<(), ClipKittyError> {
        self.delete_rows(vec![(self.row_id(&item_id)?, item_id)])?;
        Ok(())
    }

    fn delete_rows(&self, items: Vec<(i64, String)>) -> Result<u64, ClipKittyError> {
        let mut ids = Vec::with_capacity(items.len());
        for (id, item_id) in items {
            #[cfg(feature = "sync")]
            self.tombstone(&item_id)?;
            SyncStore::enqueue_index_entry(self.tx, &IndexQueueEntry::Delete { item_id })?;
            ids.push(id);
        }
        Ok(Database::delete_items_on(self.tx, &ids)? as u64)
    }

    pub fn clear(&self) -> Result<(), ClipKittyError> {
        #[cfg(feature = "sync")]
        for item_id in Database::all_item_keys(self.tx)? {
            self.tombstone(&item_id)?;
        }
        self.tx.execute("DELETE FROM items", [])?;
        SyncStore::enqueue_index_entry(self.tx, &IndexQueueEntry::Reset)?;
        Ok(())
    }

    pub fn prune(&self, max_bytes: i64, keep_ratio: f64) -> Result<u64, ClipKittyError> {
        self.delete_rows(Database::get_prunable_ids(self.tx, max_bytes, keep_ratio)?)
    }
}
