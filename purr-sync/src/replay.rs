//! Sync replay — applies remote events/snapshots to local state.
//!
//! Download path:
//! 1. Apply newer snapshots before tail events.
//! 2. Apply events in any order using base-version checks.
//! 3. Defer events that can't apply yet.
//! 4. Retry deferred events after each batch.
//! 5. Mark needs_full_resync if unresolved gaps past threshold.

use crate::error::SyncResult;
use crate::event::ItemEvent;
use crate::projector;
use crate::snapshot::ItemSnapshot;
use crate::store::{ProjectionEntry, ProjectionState, SyncStore};
use crate::types::{
    ApplyResult, DownloadBatchOutcome, ForkPlan, FullResyncResult, IgnoreReason, ItemAggregate,
    ItemEventPayload, DEFERRED_EVENT_MAX_AGE_SECS, FLAG_NEEDS_FULL_RESYNC,
    FULL_RESYNC_ESCALATION_INTERVAL_SECS, SYNC_SCHEMA_VERSION,
};
use r2d2::Pool;
use r2d2_sqlite::SqliteConnectionManager;
use std::collections::{BTreeSet, HashMap};
use time::OffsetDateTime;

/// Maximum deferred event retries before marking full resync needed.
const MAX_DEFERRED_RETRY_ROUNDS: usize = 3;

/// Result of applying a batch of remote changes.
#[derive(Debug, Default)]
pub struct BatchApplyResult {
    pub events_applied: usize,
    pub events_ignored: usize,
    pub events_deferred: usize,
    pub events_forked: usize,
    pub snapshots_applied: usize,
    pub needs_full_resync: bool,
    /// Count of items whose aggregate genuinely changed (an event Applied or
    /// Forked) but which failed to materialize into the read model.
    ///
    /// These block the zone change token: the sync layer has accepted state the
    /// read model does not reflect, so re-delivering the batch is the only way
    /// to heal it. Set by the FFI layer, not by replay itself.
    pub materialization_failures: usize,
    /// Count of items whose aggregate did NOT change in this batch (every event
    /// for them was Ignored or Deferred) but whose opportunistic read-model heal
    /// failed anyway.
    ///
    /// These are recorded for diagnostics only and deliberately do NOT block the
    /// token: the batch delivered nothing new for those items, so replaying it
    /// forever cannot fix them and would wedge the whole zone behind one
    /// permanently bad row. Set by the FFI layer, not by replay itself.
    pub unchanged_materialization_failures: usize,
    /// Item IDs whose aggregate changed in this batch (Applied or Forked
    /// outcomes). Only these need the read model re-materialized; re-writing
    /// items that only saw Ignored/Deferred events is wasted work and turns an
    /// unrelated bad row into a token-blocking failure.
    pub changed_item_ids: BTreeSet<String>,
    /// Item IDs that appeared in the batch but whose aggregate did not change.
    /// Materializing these is an optional heal, never a correctness requirement.
    pub unchanged_item_ids: BTreeSet<String>,
    /// How many deferred events were dropped this batch for exceeding
    /// `DEFERRED_EVENT_MAX_AGE_SECS`. Reported rather than silently swallowed:
    /// a non-zero value means remote changes were lost and only a full resync
    /// can recover them.
    pub deferred_events_aged_out: usize,
    /// True when deferred events remain but the full-resync escalation was
    /// suppressed by the rate limiter. Diagnostic only.
    pub full_resync_escalation_throttled: bool,
    /// Global item IDs of items that were forked (caller should create new items).
    pub fork_plans: Vec<(String, ForkPlan)>,
}

impl BatchApplyResult {
    /// Record the per-event outcome for an item so the FFI layer knows whether
    /// materializing that item is required (Applied/Forked) or merely
    /// opportunistic (Ignored/Deferred).
    fn note_item_outcome(&mut self, item_id: &str, changed: bool) {
        if changed {
            self.unchanged_item_ids.remove(item_id);
            self.changed_item_ids.insert(item_id.to_string());
        } else if !self.changed_item_ids.contains(item_id) {
            self.unchanged_item_ids.insert(item_id.to_string());
        }
    }

    /// Determine whether it is safe to advance the zone change token.
    ///
    /// Rule: the token advances only when every item whose aggregate actually
    /// changed in this batch also reached the read model. Failures on items that
    /// saw no change (`unchanged_materialization_failures`) are reported through
    /// the counters but never downgrade the outcome — otherwise one permanently
    /// unmaterializable row would block all unrelated progress forever.
    pub fn download_outcome(&self, snapshots_applied: usize) -> DownloadBatchOutcome {
        if self.needs_full_resync {
            return DownloadBatchOutcome::FullResyncRequired;
        }
        // A conflict fork inserts a new clip. Count it just as full resync
        // does so fork-only downloads also refresh the browser and index.
        let applied = self.events_applied + self.events_forked;
        if self.materialization_failures > 0 {
            return DownloadBatchOutcome::PartialFailure {
                applied_count: applied,
                failed_count: self.materialization_failures,
                should_retry: true,
            };
        }
        DownloadBatchOutcome::Applied {
            events_applied: applied,
            snapshots_applied,
        }
    }
}

/// Apply a batch of remote snapshots. Snapshots should be applied before events.
pub fn apply_remote_snapshots(
    pool: &Pool<SqliteConnectionManager>,
    snapshots: &[ItemSnapshot],
) -> SyncResult<usize> {
    let mut conn = pool.get()?;
    let tx = conn.transaction()?;
    let mut applied = 0;
    for snapshot in snapshots {
        let existing = SyncStore::fetch_snapshot_on_connection(&tx, &snapshot.item_id)?;
        if existing.is_none_or(|old| snapshot.snapshot_revision > old.snapshot_revision) {
            install_checkpoint(&tx, snapshot)?;
            applied += 1;
        }
    }
    tx.commit()?;
    Ok(applied)
}

/// A checkpoint only proves inclusion of the exact event ID it names. Two
/// devices can edit from the same base version in the same second. Neither
/// the timestamp nor the lexical order of UUIDs determines membership.
fn install_checkpoint(tx: &rusqlite::Transaction<'_>, snapshot: &ItemSnapshot) -> SyncResult<()> {
    let projection = projection_state_for_aggregate(
        SyncStore::fetch_projection_on_connection(tx, &snapshot.item_id)?,
        &snapshot.aggregate,
    );
    SyncStore::upsert_snapshot_on_connection(tx, snapshot)?;
    SyncStore::upsert_projection_on_connection(tx, &snapshot.item_id, &projection)?;
    if let Some(id) = snapshot.covers_through_event.as_deref() {
        SyncStore::mark_event_applied_on_connection(tx, id)?;
    }
    Ok(())
}

/// Apply a single remote event.
pub fn apply_remote_event(
    pool: &Pool<SqliteConnectionManager>,
    event: &ItemEvent,
) -> SyncResult<ApplyResult> {
    let sync = SyncStore::new(pool);

    // Dedup check.
    if let Some(reason) = sync.applied_event_reason(&event.event_id)? {
        return Ok(ApplyResult::Ignored(reason));
    }

    // Forward compatibility: reject events from incompatible future versions.
    if event.schema_version > SYNC_SCHEMA_VERSION {
        // Mark as applied so we don't re-process on every cycle.
        sync.mark_event_applied(&event.event_id)?;
        return Ok(ApplyResult::Ignored(IgnoreReason::UnsupportedVersion {
            event_version: event.schema_version,
            max_supported: SYNC_SCHEMA_VERSION,
        }));
    }

    // Unknown payload types (from newer clients within compatible version range).
    if let ItemEventPayload::Unknown { ref raw_type, .. } = event.payload {
        sync.mark_event_applied(&event.event_id)?;
        return Ok(ApplyResult::Ignored(IgnoreReason::UnknownPayload {
            raw_type: raw_type.clone(),
        }));
    }

    let snapshot = sync.fetch_snapshot(&event.item_id)?;
    // Backfill the exact marker of a checkpoint installed by an older client.
    if let Some(id) = snapshot
        .as_ref()
        .and_then(|s| s.covers_through_event.as_deref())
    {
        if id == event.event_id {
            sync.mark_event_applied(id)?;
            return Ok(ApplyResult::Ignored(IgnoreReason::AlreadyApplied));
        }
    }
    let mut result =
        projector::apply_event(snapshot.as_ref().map(|s| &s.aggregate), &event.payload);

    // Enrich fork plans with the originating item's global ID.
    if let ApplyResult::Forked(ref mut plan) = result {
        plan.forked_from = Some(event.item_id.clone());
    }

    match &result {
        ApplyResult::Applied(delta) => {
            // A failed snapshot write must leave the event retryable. Persist
            // the event, aggregate, projection and its marker together.
            let prev_rev = snapshot.map(|s| s.snapshot_revision).unwrap_or(0);
            let updated_snap = ItemSnapshot::compacted(
                event.item_id.clone(),
                prev_rev,
                event.event_id.clone(),
                delta.new_aggregate.clone(),
            );
            let mut conn = pool.get()?;
            let tx = conn.transaction()?;
            SyncStore::append_remote_event_on_connection(&tx, event)?;
            install_checkpoint(&tx, &updated_snap)?;
            tx.commit()?;
        }
        ApplyResult::Ignored(_) => {
            // Mark as applied so we don't re-process.
            sync.mark_event_applied(&event.event_id)?;
        }
        ApplyResult::Deferred(reason) => {
            sync.defer_event(event, reason)?;
        }
        ApplyResult::Forked(_) => {
            // Mark original event as applied.
            sync.append_remote_event(event)?;
            sync.mark_event_applied(&event.event_id)?;
            // Caller handles creating the forked item.
        }
    }

    Ok(result)
}

/// Apply a batch of remote events and retry deferred events.
pub fn apply_remote_event_batch(
    pool: &Pool<SqliteConnectionManager>,
    events: &[ItemEvent],
) -> SyncResult<BatchApplyResult> {
    apply_batch(pool, events)
}

fn apply_batch<'a>(
    pool: &Pool<SqliteConnectionManager>,
    events: impl IntoIterator<Item = &'a ItemEvent>,
) -> SyncResult<BatchApplyResult> {
    let mut result = BatchApplyResult::default();

    // Apply all new events.
    for event in events {
        match apply_remote_event(pool, event)? {
            ApplyResult::Applied(_) => {
                result.events_applied += 1;
                result.note_item_outcome(&event.item_id, true);
            }
            ApplyResult::Ignored(IgnoreReason::LocalEcho) => result.events_ignored += 1,
            ApplyResult::Ignored(_) => {
                result.events_ignored += 1;
                result.note_item_outcome(&event.item_id, false);
            }
            ApplyResult::Deferred(_) => {
                result.events_deferred += 1;
                result.note_item_outcome(&event.item_id, false);
            }
            ApplyResult::Forked(plan) => {
                result.events_forked += 1;
                result.note_item_outcome(&event.item_id, true);
                result.fork_plans.push((event.item_id.clone(), plan));
            }
        }
    }

    // Retry deferred events.
    retry_deferred_events(pool, &mut result)?;

    Ok(result)
}

/// Retry deferred events, up to MAX_DEFERRED_RETRY_ROUNDS.
fn retry_deferred_events(
    pool: &Pool<SqliteConnectionManager>,
    result: &mut BatchApplyResult,
) -> SyncResult<()> {
    let sync = SyncStore::new(pool);

    for _round in 0..MAX_DEFERRED_RETRY_ROUNDS {
        let deferred = sync.fetch_all_deferred_events()?;
        if deferred.is_empty() {
            return Ok(());
        }

        let mut progress = false;
        for event in &deferred {
            // A newer checkpoint or a redelivery can have consumed this
            // event since it was deferred. Use the same dedup path on retry.
            match apply_remote_event(pool, event)? {
                ApplyResult::Deferred(_) => continue,
                ApplyResult::Applied(_) => {
                    result.events_applied += 1;
                    result.note_item_outcome(&event.item_id, true);
                }
                ApplyResult::Ignored(IgnoreReason::LocalEcho) => result.events_ignored += 1,
                ApplyResult::Ignored(_) => {
                    result.events_ignored += 1;
                    result.note_item_outcome(&event.item_id, false);
                }
                ApplyResult::Forked(plan) => {
                    result.events_forked += 1;
                    result.note_item_outcome(&event.item_id, true);
                    result.fork_plans.push((event.item_id.clone(), plan));
                }
            }
            sync.remove_deferred_event(&event.event_id)?;
            result.events_deferred = result.events_deferred.saturating_sub(1);
            progress = true;
        }

        if !progress {
            break;
        }
    }

    // Age out deferred events that have waited longer than we are willing to.
    // Nothing can deliver their missing prerequisite as a raw event any more, so
    // holding them only keeps re-arming the escalation below.
    let age_threshold = OffsetDateTime::now_utc().unix_timestamp() - DEFERRED_EVENT_MAX_AGE_SECS;
    result.deferred_events_aged_out = sync.purge_deferred_events_before(age_threshold)?;

    // If deferred events still remain, escalate to a full resync — but at most
    // once per FULL_RESYNC_ESCALATION_INTERVAL_SECS. Without the damper this
    // fired on every sync cycle for as long as one stuck event survived.
    //
    // This governs only the deferred-driven escalation. Full resync on zone
    // token expiry is driven by Swift from the CloudKit error and never consults
    // this flag or this timestamp, so it is unaffected.
    if sync.count_deferred_events()? > 0 {
        let now = OffsetDateTime::now_utc().unix_timestamp();
        let throttled = matches!(
            sync.latest_full_resync_at()?,
            Some(last) if now.saturating_sub(last) < FULL_RESYNC_ESCALATION_INTERVAL_SECS
        );

        if throttled {
            result.full_resync_escalation_throttled = true;
        } else {
            result.needs_full_resync = true;
            sync.set_dirty_flag(FLAG_NEEDS_FULL_RESYNC, true)?;
            // Stamp the attempt now, not when the resync completes: the point is
            // to rate-limit *requests*, and a resync that never runs (offline,
            // user quit) must not let the next cycle escalate immediately.
            sync.mark_full_resync_requested()?;
        }
    }

    Ok(())
}

/// Full resync from cloud checkpoints and their tail.
pub fn full_resync(
    pool: &Pool<SqliteConnectionManager>,
    checkpoints: &[ItemSnapshot],
    tail_events: &[ItemEvent],
) -> SyncResult<FullResyncResult> {
    full_resync_with_local_bases(pool, checkpoints, &[], tail_events)
}

/// Preserve local history when a checkpoint is absent or unchanged. Never
/// reuse proof of application across a replacement of the aggregate: a
/// different checkpoint may still need an edit already applied locally.
pub fn full_resync_with_local_bases(
    pool: &Pool<SqliteConnectionManager>,
    checkpoints: &[ItemSnapshot],
    local_bases: &[ItemSnapshot],
    tail_events: &[ItemEvent],
) -> SyncResult<FullResyncResult> {
    let sync = SyncStore::new(pool);
    let mut result = FullResyncResult::default();
    {
        let mut conn = pool.get()?;
        let tx = conn.transaction()?;
        SyncStore::clear_replay_bases(&tx)?;
        let replacements: HashMap<_, _> = checkpoints
            .iter()
            .map(|snapshot| (&snapshot.item_id, &snapshot.aggregate))
            .collect();
        for base in local_bases {
            if replacements
                .get(&base.item_id)
                .is_none_or(|aggregate| **aggregate == base.aggregate)
            {
                install_checkpoint(&tx, base)?;
            }
        }
        SyncStore::retain_events_for_bases(&tx)?;
        for snapshot in checkpoints {
            install_checkpoint(&tx, snapshot)?;
            result.checkpoints_applied += 1;
        }
        tx.commit()?;
    }

    // Stamp the resync before replaying the tail. The tail replay goes through
    // apply_remote_event_batch, whose own escalation check would otherwise see
    // freshly deferred events and immediately demand *another* full resync —
    // the loop this damper exists to break.
    sync.mark_full_resync_requested()?;

    // Replay oldest first to limit deferred retries on long histories.
    // Keep the delivery order for ties and never discard events by time.
    let mut ordered: Vec<_> = tail_events.iter().collect();
    ordered.sort_by_key(|event| event.recorded_at);
    let batch_result = apply_batch(pool, ordered)?;
    result.tail_events_applied += batch_result.events_applied + batch_result.events_forked;
    result.tail_events_ignored += batch_result.events_ignored;
    result.tail_events_deferred += batch_result.events_deferred;
    result.tail_events_forked += batch_result.events_forked;
    result.fork_plans.extend(batch_result.fork_plans);

    // Keep the full resync flag set when replay still has unresolved gaps.
    // Gaps that survive a resync get another chance only after the escalation
    // interval, since the marker stamped above throttles the next attempt.
    sync.set_dirty_flag(FLAG_NEEDS_FULL_RESYNC, result.tail_events_deferred > 0)?;

    Ok(result)
}

/// Full resync from snapshots only (backward-compatible wrapper).
pub fn full_resync_from_snapshots(
    pool: &Pool<SqliteConnectionManager>,
    snapshots: &[ItemSnapshot],
) -> SyncResult<usize> {
    let result = full_resync(pool, snapshots, &[])?;
    Ok(result.checkpoints_applied)
}

fn projection_state_for_aggregate(
    existing_projection: Option<ProjectionEntry>,
    aggregate: &ItemAggregate,
) -> ProjectionState {
    match aggregate {
        ItemAggregate::Live(live) => match existing_projection.map(|entry| entry.state) {
            Some(ProjectionState::Materialized { .. }) => ProjectionState::Materialized {
                versions: live.versions,
            },
            Some(ProjectionState::PendingMaterialization { .. })
            | Some(ProjectionState::Tombstoned { .. })
            | None => ProjectionState::PendingMaterialization {
                versions: live.versions,
            },
        },
        ItemAggregate::Tombstoned(tomb) => ProjectionState::Tombstoned {
            versions: tomb.versions,
        },
    }
}
