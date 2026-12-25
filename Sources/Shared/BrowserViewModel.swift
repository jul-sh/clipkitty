import ClipKittyCore
import ClipKittyRust
import Foundation
import Observation
import os.signpost

private let poi = OSLog(subsystem: "com.eviljuliette.clipkitty", category: .pointsOfInterest)

public enum BrowserSuspensionWork: Sendable {
    case quiescent
    case awaiting(Task<Void, Never>)
}

/// A superseded task can finish after its replacement has started. Only the
/// current task owns the slot and can clear it.
@MainActor
private final class TaskSlot {
    private var current: (id: UUID, task: Task<Void, Never>)?

    func replace(_ work: @escaping @MainActor () async -> Void) {
        cancel()
        let id = UUID()
        let task = Task { [weak self] in
            defer {
                if self?.current?.id == id { self?.current = nil }
            }
            guard !Task.isCancelled else { return }
            await work()
        }
        current = (id, task)
    }

    func cancel() {
        current?.task.cancel()
        current = nil
    }
}

/// Keep one payload per item whether it came from prefetch, selection or
/// highlight resolution. A bounded window limits retention during navigation.
private struct PreviewCache {
    private let capacity = 32
    private var payloads: [PreviewPayload] = []

    subscript(itemId: String) -> PreviewPayload? {
        payloads.first { $0.item.itemMetadata.itemId == itemId }
    }

    mutating func insert(_ payload: PreviewPayload) {
        remove(payload.item.itemMetadata.itemId)
        if payloads.count == capacity { payloads.removeFirst() }
        payloads.append(payload)
    }

    mutating func remove(_ itemId: String) {
        payloads.removeAll { $0.item.itemMetadata.itemId == itemId }
    }
}

@MainActor
@Observable
public final class BrowserViewModel {
    private let client: BrowserStoreClient
    private let filterCatalog: BrowserFilterCatalog
    private let initialFilter: BrowserFilterKind
    private let shouldGenerateLinkPreviews: @MainActor () -> Bool
    private let onSelect: (String, ClipboardContent) -> Void
    private let onCopyOnly: (String, ClipboardContent) -> Void
    private let onDismiss: () -> Void
    private let showSnackbarNotification: (NotificationRequest) -> Void
    private let dismissSnackbarNotification: () -> Void
    /// How long a pending delete stays undoable before committing; injectable
    /// so tests don't have to wait out the real undo window.
    private let deleteCommitDelay: TimeInterval
    /// How long the user must pause typing before a new filter suggestion
    /// surfaces; injectable so tests don't race the real delay.
    private let pendingFilterSurfaceDelay: TimeInterval

    private struct SearchContext: Equatable {
        let request: SearchRequest
        let targetContentRevision: Int

        enum Attempt { case initial, retry }
        var attempt: Attempt = .initial
    }

    private enum SearchExecution {
        case idle
        case debouncing(
            token: UUID,
            context: SearchContext,
            task: Task<Void, Never>
        )
        case running(
            token: UUID,
            context: SearchContext,
            operation: BrowserSearchOperation,
            observer: Task<Void, Never>,
            spinner: Task<Void, Never>
        )

        var context: SearchContext? {
            switch self {
            case .idle:
                return nil
            case let .debouncing(_, context, _), let .running(_, context, _, _, _):
                return context
            }
        }

        mutating func cancel() {
            switch self {
            case .idle:
                break
            case let .debouncing(_, _, task):
                task.cancel()
            case let .running(_, _, operation, observer, spinner):
                operation.cancel()
                observer.cancel()
                spinner.cancel()
            }
            self = .idle
        }
    }

    private enum TextSaveFollowUp {
        case showSavedNotification
        case performSelectionAction(action: @MainActor () -> Void)
    }

    private enum MutationExecution {
        case idle
        case pendingDelete(id: UUID, timer: Task<Void, Never>)
        case running(id: UUID, precedingDeletes: [String], task: Task<Void, Never>)
    }

    private enum MutationAdmission {
        case blocked
        case ready(afterDeleting: [String])
    }

    private enum TextSaveCompletion {
        /// Persistence succeeded and the saved draft is still the active edit.
        case readyForFollowUp
        /// Persistence succeeded, but a newer edit or explicit discard won.
        case persisted
        /// The matching transaction failed and restored its optimistic state.
        case failed
        /// Another state already superseded this transaction.
        case superseded
    }

    private struct PreviewRequest: Equatable {
        let token = UUID()
        let itemId: String
        let searchRequest: SearchRequest
    }

    private struct PreviewExecution {
        let request: PreviewRequest
        var load: Task<Void, Never>?
        var prefetch: Task<Void, Never>?
        var spinner: Task<Void, Never>?
        #if ENABLE_LINK_PREVIEWS
            var metadata: Task<Void, Never>?
        #endif

        func cancel() {
            load?.cancel()
            prefetch?.cancel()
            spinner?.cancel()
            #if ENABLE_LINK_PREVIEWS
                metadata?.cancel()
            #endif
        }
    }

    @ObservationIgnored private var searchExecution: SearchExecution = .idle
    @ObservationIgnored private var previewExecution: PreviewExecution?
    @ObservationIgnored private var previewCache = PreviewCache()
    @ObservationIgnored private var matchedExcerptTasks: [String: Task<Void, Never>] = [:]
    @ObservationIgnored private var pendingMatchedExcerptItemIds: Set<String> = []
    private let pendingFilterSurface = TaskSlot()
    private let itemAction = TaskSlot()
    @ObservationIgnored private var mutationExecution: MutationExecution = .idle
    @ObservationIgnored private var queryGeneration = 0
    @ObservationIgnored private var selectionGeneration = 0
    @ObservationIgnored private var latestKnownContentRevision = 0
    @ObservationIgnored private var lastLoadedContentRevision: Int?

    public private(set) var contentState: BrowserContentState = .idle(request: SearchRequest(text: "", filter: .all))
    public private(set) var selectionState: SelectionState = .none
    public private(set) var overlayState: OverlayState = .none
    public private(set) var pendingFilterState: PendingFilterState = .none
    public private(set) var mutationState: MutationState = .idle
    public private(set) var editSession: PreviewEditSession = .inactive
    public private(set) var resolvedMatchedExcerptsByItemId: [String: MatchedExcerpt] = [:]
    public private(set) var hasUserNavigated = false
    public private(set) var itemIds: [String] = []
    public private(set) var displayRows: [DisplayRow] = []
    private var itemIndexById: [String: Int] = [:]

    public init(
        client: BrowserStoreClient,
        filterCatalog: BrowserFilterCatalog = BrowserFilterCatalog(includesFileItems: false),
        initialFilter: BrowserFilterKind = .all,
        shouldGenerateLinkPreviews: @escaping @MainActor () -> Bool,
        onSelect: @escaping (String, ClipboardContent) -> Void,
        onCopyOnly: @escaping (String, ClipboardContent) -> Void,
        onDismiss: @escaping () -> Void,
        showSnackbarNotification: @escaping (NotificationRequest) -> Void = { _ in },
        dismissSnackbarNotification: @escaping () -> Void = {},
        deleteCommitDelay: TimeInterval = NotificationKind.undoWindow,
        pendingFilterSurfaceDelay: TimeInterval = 0.1
    ) {
        self.client = client
        self.filterCatalog = filterCatalog
        self.initialFilter = initialFilter
        self.shouldGenerateLinkPreviews = shouldGenerateLinkPreviews
        self.onSelect = onSelect
        self.onCopyOnly = onCopyOnly
        self.onDismiss = onDismiss
        self.showSnackbarNotification = showSnackbarNotification
        self.dismissSnackbarNotification = dismissSnackbarNotification
        self.deleteCommitDelay = deleteCommitDelay
        self.pendingFilterSurfaceDelay = pendingFilterSurfaceDelay
    }

    public var searchText: String {
        contentState.request.text
    }

    /// The catalog descriptor for the active filter, or nil when browsing
    /// unfiltered. Drives the applied chip in the search bar.
    public var appliedFilterDescriptor: BrowserFilterDescriptor? {
        filterCatalog.appliedDescriptor(for: contentState.request.filter)
    }

    /// The semantic kind of the active filter; `.all` when unfiltered.
    public var activeFilterKind: BrowserFilterKind {
        appliedFilterDescriptor?.kind ?? .all
    }

    /// Filters the user can select on this platform, in display order.
    public var selectableFilters: [BrowserFilterDescriptor] {
        filterCatalog.selectableFilters
    }

    public func filterDescriptor(for kind: BrowserFilterKind) -> BrowserFilterDescriptor {
        filterCatalog.descriptor(for: kind)
    }

    public var pendingFilterSuggestion: TypedFilterSuggestion? {
        pendingFilterState.suggestion
    }

    /// What Enter and row-only shortcuts currently address. The chip owns the
    /// keyboard only while the user has arrowed up onto it — or while the
    /// result list is empty, where Enter would otherwise be inert.
    public var keyboardTarget: BrowserKeyboardTarget {
        if case let .suggested(suggestion, keyboardTarget: .suggestion) = pendingFilterState {
            return .pendingFilterChip(suggestion)
        }
        return .results
    }

    /// The keyboard target a suggestion receives when no explicit user choice
    /// applies: with rows to select the chip is opt-in; over an empty list
    /// Enter would be inert, so the chip takes the keyboard. Only a LOADED
    /// empty list grants the chip — while a search is still running the
    /// outcome is unknown, and ``applySearchResponse`` promotes the chip if
    /// the load comes up empty.
    private var restingPendingFilterKeyboardTarget: PendingFilterKeyboardTarget {
        if case .loaded = contentState, itemIds.isEmpty {
            return .suggestion
        }
        return .results
    }

    public func indexOfItem(_ itemId: String?) -> Int? {
        guard let itemId else { return nil }
        return itemIndexById[itemId]
    }

    public var selection: SelectionState {
        selectionState
    }

    public var selectedItemId: String? {
        selection.itemId
    }

    public var selectedItemState: SelectedItemState? {
        selection.selectedItem
    }

    public var selectedItem: ClipboardItem? {
        selectedItemState?.item
    }

    public var previewDecoration: PreviewDecoration? {
        selectedItemState?.previewState.decoration
    }

    public var selectedIndex: Int? {
        guard let selectedItemId else { return nil }
        return itemIndexById[selectedItemId]
    }

    public var itemCount: Int {
        itemIds.count
    }

    public var mutationFailureMessage: String? {
        guard case let .failed(failure) = mutationState else { return nil }
        return failure.message
    }

    /// How many items the store holds for the displayed request, which can be
    /// more than `itemCount` because browse results are capped. `nil` until a
    /// response has been displayed.
    public var totalCount: Int? {
        currentResponse?.totalCount
    }

    /// Re-run the request whose search failed. A failure is otherwise
    /// terminal: nothing resubmits it until the query text changes.
    public func retryFailedSearch() {
        guard case let .failed(request, _, _) = contentState else { return }
        submitSearch(request: request, targetContentRevision: latestKnownContentRevision)
    }

    public func onAppear(initialSearchQuery: String, contentRevision: Int = 0) {
        latestKnownContentRevision = max(latestKnownContentRevision, contentRevision)
        switch contentState {
        case .idle:
            startInitialSearch(initialSearchQuery: initialSearchQuery)
        case let .suspended(request, _):
            submitSearch(request: request, targetContentRevision: latestKnownContentRevision)
        case .loading, .loaded, .failed:
            break
        }
    }

    public func handleDisplayReset(initialSearchQuery: String, contentRevision: Int = 0) {
        if case .suspended = contentState { return }
        flushPendingDelete()
        cancelInFlightWork()
        latestKnownContentRevision = max(latestKnownContentRevision, contentRevision)
        lastLoadedContentRevision = nil
        hasUserNavigated = false
        overlayState = .none
        resetMutationStateUnlessInFlight()
        if case .saving = mutationState {
            // The save task still owns this draft. Its completion will either
            // settle it or restore it after a failure.
        } else {
            editSession = .inactive
        }
        // Clear selection so the fresh search lands on the top item rather
        // than carrying the prior highlight across a hide/show cycle.
        setDisplayedSelection(.none)
        // Preserve displayed content so the fresh search can enter `.loading(previous:)`
        // instead of flashing the empty state while the new results are loading.
        startInitialSearch(initialSearchQuery: initialSearchQuery)
    }

    @discardableResult
    public func prepareForSuspension() -> BrowserSuspensionWork {
        // Close the read side before flushing pending writes. A write that
        // finishes during suspension must never start a search on this store.
        contentState = .suspended(request: contentState.request, previous: displayedContent)
        lastLoadedContentRevision = nil
        flushPendingDelete()
        cancelInFlightWork()
        previewCache = PreviewCache()
        dismissSnackbarNotification()
        overlayState = .none
        resetMutationStateUnlessInFlight()
        hasUserNavigated = false
        // A stale user-chosen `.suggestion` keyboard target must not survive a
        // hide/show cycle; the suggestion itself stays valid for the request.
        if case let .suggested(suggestion, _) = pendingFilterState {
            pendingFilterState = .suggested(suggestion, keyboardTarget: restingPendingFilterKeyboardTarget)
        }
        switch mutationExecution {
        case .idle:
            return .quiescent
        case let .pendingDelete(_, task), let .running(_, _, task):
            return .awaiting(task)
        }
    }

    /// Commits any still-pending delete immediately. Called when the UI is
    /// about to reset or suspend, so an optimistic delete is never dropped on
    /// the floor with the item silently resurrecting later.
    private func flushPendingDelete() {
        guard case let .pendingDelete(_, task) = mutationExecution else { return }
        task.cancel()
        commitPendingDelete()
    }

    /// In-flight persistence must survive display resets. Each completion
    /// validates its transaction identity before changing observable state.
    private func resetMutationStateUnlessInFlight() {
        switch mutationState {
        case .saving, .deleting(.committing), .tagging, .clearing:
            break
        case .idle, .deleting(.pending), .failed:
            mutationState = .idle
        }
    }

    public func handleContentRevisionChange(_ contentRevision: Int, isPanelVisible: Bool) {
        latestKnownContentRevision = max(latestKnownContentRevision, contentRevision)
        guard !isPanelVisible else { return }
        refreshCurrentRequestIfStale()
    }

    public func handlePanelVisibilityChange(
        _ isPanelVisible: Bool,
        initialSearchQuery: String = "",
        contentRevision: Int = 0
    ) {
        latestKnownContentRevision = max(latestKnownContentRevision, contentRevision)
        guard isPanelVisible else { return }
        switch contentState {
        case .idle, .suspended:
            onAppear(initialSearchQuery: initialSearchQuery, contentRevision: latestKnownContentRevision)
        case .loading, .loaded, .failed:
            refreshCurrentRequestIfStale()
        }
    }

    public func dismiss() {
        onDismiss()
    }

    public func updateSearchText(_ value: String) {
        submitSearch(text: value, filter: contentState.request.filter)
    }

    /// Applies a filter directly (e.g. from the iOS filter picker), keeping
    /// the current search text.
    public func applyFilter(_ kind: BrowserFilterKind) {
        submitSearch(text: searchText, filter: filterCatalog.descriptor(for: kind).queryFilter)
    }

    /// Commits the pending typed-filter suggestion: the trigger token is
    /// consumed, the rest of the query is preserved, and the filter activates.
    public func applyPendingFilterSuggestion() {
        guard case let .suggested(suggestion, _) = pendingFilterState else { return }
        submitSearch(
            text: suggestion.remainingSearchText,
            filter: filterCatalog.descriptor(for: suggestion.kind).queryFilter
        )
    }

    /// Removes the applied filter chip, restoring unfiltered search with the
    /// current text untouched.
    public func clearAppliedFilter() {
        guard contentState.request.filter != .all else { return }
        submitSearch(text: searchText, filter: .all)
    }

    public func openActionsOverlay(highlight: MenuHighlightState) {
        overlayState = .actions(highlight)
    }

    public func closeOverlay() {
        overlayState = .none
    }

    public func dismissMutationFailure() {
        guard case .failed = mutationState else { return }
        mutationState = .idle
    }

    public func setActionsOverlayState(_ highlight: MenuHighlightState) {
        overlayState = .actions(highlight)
    }

    public func moveSelection(by offset: Int) {
        if case let .suggested(suggestion, keyboardTarget) = pendingFilterState {
            switch keyboardTarget {
            case .suggestion:
                // The chip sits above the list: Up stays put, Down hands the
                // keyboard to the FIRST row — a nonzero selection preserved
                // across the query transition must not swallow the handoff.
                guard offset > 0, !itemIds.isEmpty else { return }
                pendingFilterState = .suggested(suggestion, keyboardTarget: .results)
                hasUserNavigated = true
                if selectedIndex != 0, let firstItemId = itemIds.first {
                    select(itemId: firstItemId, origin: .keyboard)
                }
                return
            case .results:
                // Up from the first row (or from an empty list) moves the
                // keyboard onto the chip; anywhere else Up is row navigation.
                if offset < 0, selectedIndex == 0 || selectedIndex == nil {
                    pendingFilterState = .suggested(suggestion, keyboardTarget: .suggestion)
                    // Reaching the chip is user navigation, so it earns the
                    // accent — an automatic grant over an empty list does not.
                    hasUserNavigated = true
                    return
                }
            }
        }

        hasUserNavigated = true
        guard let currentIndex = selectedIndex else {
            if let firstItemId = itemIds.first {
                select(itemId: firstItemId, origin: .keyboard)
            }
            return
        }
        let newIndex = max(0, min(itemCount - 1, currentIndex + offset))
        guard let itemId = itemIdentifier(at: newIndex) else { return }
        select(itemId: itemId, origin: .keyboard)
    }

    public func select(itemId: String, origin: SelectionOrigin) {
        if case .suspended = contentState { return }
        let signpostID = OSSignpostID(log: poi)
        os_signpost(.begin, log: poi, name: "select", signpostID: signpostID, "itemId=%{public}s origin=%{public}s", itemId, String(describing: origin))
        defer { os_signpost(.end, log: poi, name: "select", signpostID: signpostID) }

        // An explicit row pick (click or keyboard) hands the keyboard back to
        // the results; the chip must not keep Enter after the user addressed
        // a specific row.
        switch origin {
        case .click, .keyboard:
            if case let .suggested(suggestion, keyboardTarget: .suggestion) = pendingFilterState {
                pendingFilterState = .suggested(suggestion, keyboardTarget: .results)
            }
        case .automatic:
            break
        }

        switch editSession {
        case let .focused(focusedId) where focusedId != itemId:
            editSession = .inactive
        case let .dirty(dirtyId, draft) where dirtyId != itemId:
            editSession = .suspendedDirty(itemId: dirtyId, draft: draft)
        case let .suspendedDirty(dirtyId, draft) where dirtyId == itemId:
            editSession = .dirty(itemId: dirtyId, draft: draft)
        default:
            break
        }
        // Don't set .loading here — loadSelectedItem() resolves from cache synchronously
        // on the common path (arrow key navigation), so .loading would be immediately
        // overwritten by .selected, causing a redundant SwiftUI view graph invalidation.
        // On cache misses, loadSelectedItem() sets .loading itself before going async.
        loadSelectedItem(itemId: itemId, origin: origin)
    }

    public func confirmSelection() {
        itemAction.cancel()
        switch keyboardTarget {
        case .pendingFilterChip:
            applyPendingFilterSuggestion()
        case .results:
            guard let item = selectedItem else { return }
            performSelectedItemAction(item, handler: onSelect)
        }
    }

    public func confirmItem(itemId: String) {
        performItemAction(itemId: itemId, handler: onSelect)
    }

    public func copyOnlySelection() {
        itemAction.cancel()
        guard let item = selectedItem else { return }
        performSelectedItemAction(item, handler: onCopyOnly)
    }

    public func copyOnlyItem(itemId: String) {
        performItemAction(itemId: itemId, handler: onCopyOnly)
    }

    /// Routes actions on the selected row through persistence when that row
    /// owns an unsaved draft. The callback is then part of the save
    /// transaction and cannot paste or dismiss the browser until persistence
    /// succeeds. A draft owned by another row blocks the action rather than
    /// being silently discarded by the resulting display reset.
    private func performSelectedItemAction(
        _ item: ClipboardItem,
        handler: @escaping (String, ClipboardContent) -> Void
    ) {
        if case .suspended = contentState { return }
        let itemId = item.itemMetadata.itemId
        switch editSession {
        case let .dirty(dirtyItemId, draft) where dirtyItemId == itemId:
            beginCurrentEditSave(followUp: .performSelectionAction {
                handler(itemId, .text(value: draft))
            })
        case .dirty, .suspendedDirty:
            return
        case .inactive, .focused:
            handler(itemId, item.content)
        }
    }

    public func loadMatchedExcerptsForItems(_ ids: [String]) {
        if case .suspended = contentState { return }
        guard displayedContent != nil else { return }
        let request = contentState.request

        let uniqueIds = Array(Set(ids)).sorted()
        guard !uniqueIds.isEmpty else { return }

        let excerptRequests = uniqueIds
            .filter { !pendingMatchedExcerptItemIds.contains($0) }
            .compactMap { deferredMatchedExcerptRequest(for: $0) }
        guard !excerptRequests.isEmpty else { return }

        let generation = queryGeneration
        let requestSignature = excerptRequests
            .map { "\($0.itemId)|\($0.query)|\($0.contentHash)|\($0.presentationProfile)" }
            .joined(separator: ",")
        let key = "\(generation)|\(requestSignature)"
        guard matchedExcerptTasks[key] == nil else { return }
        let pendingItemIds = excerptRequests.map { $0.itemId }
        pendingMatchedExcerptItemIds.formUnion(pendingItemIds)

        matchedExcerptTasks[key] = Task { [weak self] in
            guard let self else { return }
            let results = await self.client.resolveMatchedExcerpts(requests: excerptRequests)
            await MainActor.run {
                defer {
                    self.matchedExcerptTasks[key] = nil
                    if self.queryGeneration == generation {
                        self.pendingMatchedExcerptItemIds.subtract(pendingItemIds)
                    }
                }
                guard !Task.isCancelled else { return }
                guard self.queryGeneration == generation,
                      self.contentState.request == request
                else {
                    return
                }

                var updates: [String: MatchedExcerpt] = [:]
                for result in results {
                    switch result {
                    case let .ready(itemId, excerpt):
                        guard self.indexOfItem(itemId) != nil else { continue }
                        guard self.deferredMatchedExcerptRequest(for: itemId) != nil else { continue }
                        updates[itemId] = excerpt
                    case .unavailable:
                        continue
                    }
                }

                guard !updates.isEmpty else { return }
                self.resolvedMatchedExcerptsByItemId.merge(updates) { existing, _ in existing }
                self.rebuildDisplayedRows()
            }
        }
    }

    public func deleteSelectedItem() {
        guard let itemId = selectedItemId else { return }
        deleteItem(itemId: itemId)
    }

    @discardableResult
    public func deleteItem(itemId: String) -> Bool {
        deleteItems(itemIds: [itemId])
    }

    /// Starts one undoable delete transaction for the supplied item IDs.
    /// IDs are de-duplicated without changing their order so persistence and
    /// tests observe the same deterministic sequence the caller supplied.
    @discardableResult
    public func deleteItems(itemIds: [String]) -> Bool {
        if case .suspended = contentState { return false }
        var seenItemIds = Set<String>()
        let uniqueItemIds = itemIds.filter { itemId in
            !itemId.isEmpty && seenItemIds.insert(itemId).inserted
        }
        guard !uniqueItemIds.isEmpty else { return false }

        switch mutationState {
        case var .deleting(.pending(prev)):
            let alreadyPendingItemIds = Set(prev.deletedItemIds)
            let newItemIds = uniqueItemIds.filter { !alreadyPendingItemIds.contains($0) }
            guard !newItemIds.isEmpty else { return false }
            prev.deletedItemIds.append(contentsOf: newItemIds)
            mutationState = .deleting(.pending(prev))
            applyOptimisticDelete(itemIds: newItemIds)
            showDeleteUndoNotification(count: prev.deletedItemIds.count)
            scheduleDeleteCommit()
            return true
        case .idle, .failed:
            break
        case .saving, .deleting(.committing), .tagging, .clearing:
            return false
        }

        let contentSnapshot = displayedContent
        let selectionSnapshot = selectionState
        let transaction = DeleteTransaction(
            deletedItemIds: uniqueItemIds,
            contentSnapshot: contentSnapshot,
            selectionSnapshot: selectionSnapshot,
            queryGeneration: queryGeneration
        )
        mutationState = .deleting(.pending(transaction))

        applyOptimisticDelete(itemIds: uniqueItemIds)
        showDeleteUndoNotification(count: uniqueItemIds.count)
        scheduleDeleteCommit()
        return true
    }

    private func scheduleDeleteCommit() {
        if case let .pendingDelete(_, task) = mutationExecution { task.cancel() }
        guard case let .deleting(.pending(transaction)) = mutationState else { return }
        let id = transaction.id
        let delay = deleteCommitDelay
        mutationExecution = .pendingDelete(id: id, timer: Task { [weak self] in
            try? await Task.sleep(for: .seconds(delay))
            guard !Task.isCancelled, let self,
                  case let .pendingDelete(current, _) = self.mutationExecution, current == id
            else { return }
            self.commitPendingDelete()
        })
    }

    public func undoPendingDelete() {
        guard case let .deleting(.pending(transaction)) = mutationState else { return }
        if case let .pendingDelete(_, task) = mutationExecution { task.cancel() }
        mutationExecution = .idle
        dismissSnackbarNotification()
        mutationState = .idle
        if queryGeneration == transaction.queryGeneration,
           let contentSnapshot = transaction.contentSnapshot
        {
            contentState = .loaded(contentSnapshot)
            rebuildDisplayedRows()
            setDisplayedSelection(transaction.selectionSnapshot)
            syncPreviewPayloadCacheToDisplayedState()
            reconcileEditSessionWithSelection()
        }
        refreshCurrentRequestAfterMutation()
    }

    /// A new write ends the undo window. Run both writes in the same task
    /// so suspension can join them and no intermediate search sees stale rows.
    private func admitMutation() -> MutationAdmission {
        if case .suspended = contentState { return .blocked }
        switch mutationState {
        case .idle, .failed:
            return .ready(afterDeleting: [])
        case let .deleting(.pending(transaction)):
            if case let .pendingDelete(_, timer) = mutationExecution { timer.cancel() }
            dismissSnackbarNotification()
            return .ready(afterDeleting: transaction.deletedItemIds)
        case .saving, .deleting(.committing), .tagging, .clearing:
            return .blocked
        }
    }

    public func clearAll() {
        guard case let .ready(deletes) = admitMutation() else { return }

        editSession = .inactive
        cancelPreviewWork()
        let transaction = ClearTransaction()
        mutationState = .clearing(transaction)

        let request = contentState.request
        setDisplayedSelection(.none)
        contentState = .loaded(LoadedBrowserContent(
            response: BrowserSearchResponse(
                request: request,
                items: [],
                firstPreviewPayload: nil,
                totalCount: 0
            )
        ))
        resolvedMatchedExcerptsByItemId.removeAll()
        rebuildDisplayedRows()
        previewCache = PreviewCache()

        runMutation(id: transaction.id, afterDeleting: deletes) { client in
            await client.clear()
        } complete: { model, result in
            switch result {
            case .success:
                model.mutationState = .idle
                model.refreshCurrentRequestAfterMutation()
            case let .failure(error):
                model.mutationState = .failed(ActionFailure(message: error.localizedDescription))
                model.refreshCurrentRequestAfterMutation(discardSelectedPayload: true)
            }
        }
    }

    /// Suspension joins the write even if the view disappears. Only the
    /// operation that installed the task may commit its completion.
    private func runMutation<Output>(
        id: UUID,
        afterDeleting deletes: [String] = [],
        work: @escaping @MainActor (BrowserStoreClient) async -> Output,
        complete: @escaping @MainActor (BrowserViewModel, Output) -> Void
    ) {
        mutationExecution = .running(id: id, precedingDeletes: deletes, task: Task { [weak self, client] in
            let deleteFailure = await Self.persistDeletes(deletes, client: client)
            let result = await work(client)
            guard let self, case let .running(current, _, _) = self.mutationExecution,
                  current == id else { return }
            self.mutationExecution = .idle
            complete(self, result)
            if let deleteFailure, case .idle = self.mutationState {
                self.mutationState = .failed(deleteFailure)
            }
        })
    }

    public func addTagToSelectedItem(_ tag: ItemTag) {
        guard let itemId = selectedItemId else { return }
        mutateItemTag(itemId: itemId, tag: tag, shouldInclude: true)
    }

    public func removeTagFromSelectedItem(_ tag: ItemTag) {
        guard let itemId = selectedItemId else { return }
        mutateItemTag(itemId: itemId, tag: tag, shouldInclude: false)
    }

    public func addTag(_ tag: ItemTag, toItem itemId: String) {
        mutateItemTag(itemId: itemId, tag: tag, shouldInclude: true)
    }

    public func removeTag(_ tag: ItemTag, fromItem itemId: String) {
        mutateItemTag(itemId: itemId, tag: tag, shouldInclude: false)
    }

    public func effectiveContent(for item: ClipboardItem) -> ClipboardContent {
        guard case .text = item.content else { return item.content }

        switch editSession {
        case let .dirty(dirtyId, draft) where dirtyId == item.itemMetadata.itemId:
            return .text(value: draft)
        case let .suspendedDirty(dirtyId, draft) where dirtyId == item.itemMetadata.itemId:
            return .text(value: draft)
        case .inactive, .focused, .dirty, .suspendedDirty:
            return item.content
        }
    }

    public func onTextEdit(
        _ newText: String,
        for itemId: String,
        originalContent: ClipboardContent
    ) {
        guard case let .text(originalText) = originalContent else { return }

        switch editSession {
        case let .dirty(dirtyId, _) where dirtyId != itemId,
             let .suspendedDirty(dirtyId, _) where dirtyId != itemId:
            // Only one draft may exist at a time. The owner must be saved or
            // discarded before another item's preview can enter edit mode.
            return
        case .inactive, .focused, .dirty, .suspendedDirty:
            break
        }

        if case let .saving(transaction) = mutationState,
           transaction.itemId == itemId
        {
            // Until the write settles, its draft is the prospective persisted
            // baseline. Keep an equal value dirty so failure can still return
            // that unsaved text to the user; a different value is a newer edit
            // that the older completion must not discard.
            editSession = .dirty(itemId: itemId, draft: newText)
            return
        }

        if newText == originalText {
            // Text matches original — drop back to focused (not dirty)
            editSession = .focused(itemId: itemId)
        } else {
            editSession = .dirty(itemId: itemId, draft: newText)
        }
    }

    public func onEditingStateChange(_ isEditing: Bool, for itemId: String) {
        if isEditing {
            switch editSession {
            case let .dirty(dirtyId, _) where dirtyId == itemId:
                return
            case let .suspendedDirty(dirtyId, draft) where dirtyId == itemId:
                editSession = .dirty(itemId: dirtyId, draft: draft)
            case .dirty, .suspendedDirty:
                // Preserve the existing draft until its owner is selected.
                return
            case .inactive, .focused:
                editSession = .focused(itemId: itemId)
            }
        } else {
            switch editSession {
            case let .focused(focusedId) where focusedId == itemId:
                editSession = .inactive
            default:
                break
            }
        }
    }

    public func discardCurrentEdit() {
        editSession = .inactive
    }

    public func commitCurrentEdit() {
        beginCurrentEditSave(followUp: .showSavedNotification)
    }

    private func beginCurrentEditSave(followUp: TextSaveFollowUp) {
        guard case let .dirty(id, editedText) = editSession else { return }

        // A dirty draft can survive navigation to another row. Only the row
        // that owns the draft may commit it, otherwise metadata from the
        // current selection could be paired with the wrong item identifier.
        guard let selectedItemState,
              selectedItemState.item.itemMetadata.itemId == id,
              case let .ready(deletes) = admitMutation()
        else {
            return
        }

        let currentItem = selectedItemState.item
        cancelPreviewWork()
        let updatedContent = ClipboardContent.text(value: editedText)
        let updatedExcerpt = BaselineExcerpt(text: client.formatExcerpt(content: editedText))
        let updatedMetadata = currentItem.itemMetadata
        let updatedItem = ClipboardItem(itemMetadata: updatedMetadata, content: updatedContent)
        let updatedPreviewState: SelectedPreviewState = .plain

        setDisplayedSelection(.selected(SelectedItemState(
            item: updatedItem,
            origin: selectedItemState.origin,
            previewState: updatedPreviewState
        )))
        updateDisplayedResponseForItem(
            itemId: id,
            updatedMetadata: updatedMetadata,
            updatedFirstItem: updatedItem,
            updatedPresentation: .baseline(excerpt: updatedExcerpt)
        )

        // Invalidate stale decoration caches for this item
        resolvedMatchedExcerptsByItemId.removeValue(forKey: id)
        previewCache.insert(PreviewPayload(item: updatedItem, decoration: nil))

        let transaction = TextSaveTransaction(
            id: UUID(),
            itemId: id,
            draft: editedText,
            itemSnapshot: currentItem,
            queryGeneration: queryGeneration,
            selectionGeneration: selectionGeneration
        )
        mutationState = .saving(transaction)

        runMutation(id: transaction.id, afterDeleting: deletes) { client in
            await client.updateTextItem(itemId: id, text: editedText)
        } complete: { model, result in
            switch model.finishTextSave(transactionID: transaction.id, result: result) {
            case .readyForFollowUp:
                let actionContextStillCurrent = transaction.queryGeneration == model.queryGeneration
                    && transaction.selectionGeneration == model.selectionGeneration
                    && model.selectedItemId == transaction.itemId
                model.refreshCurrentRequestAfterMutation()
                if case .suspended = model.contentState { return }
                switch followUp {
                case .showSavedNotification:
                    model.showSnackbarNotification(.passive(
                        message: String(localized: "Saved"),
                        iconSystemName: "checkmark.circle.fill"
                    ))
                case let .performSelectionAction(action):
                    guard actionContextStillCurrent else { return }
                    action()
                }
            case .persisted:
                model.refreshCurrentRequestAfterMutation()
            case .failed, .superseded:
                return
            }
        }
    }

    private func finishTextSave(
        transactionID: UUID,
        result: Result<Void, ClipboardError>
    ) -> TextSaveCompletion {
        guard case let .saving(transaction) = mutationState,
              transaction.id == transactionID
        else { return .superseded }

        switch result {
        case .success:
            mutationState = .idle
            switch editSession {
            case let .dirty(itemId, draft), let .suspendedDirty(itemId, draft):
                guard itemId == transaction.itemId, draft == transaction.draft else {
                    return .persisted
                }
                editSession = .inactive
                return .readyForFollowUp
            case .inactive, .focused:
                // A different draft was authored while this save was in
                // flight (or the edit was explicitly discarded). Keep the
                // current user state and do not run a stale paste action.
                return .persisted
            }

        case let .failure(error):
            restoreSelectedItemAfterTextSaveFailure(transaction)

            // The draft stays in editSession throughout persistence. A discard
            // or a different draft created while saving takes precedence.
            reconcileEditSessionWithSelection()
            mutationState = .failed(ActionFailure(message: error.localizedDescription))
            refreshCurrentRequestAfterMutation()
            return .failed
        }
    }

    private func refreshCurrentRequestAfterMutation(discardSelectedPayload: Bool = false) {
        if case .suspended = contentState { return }
        let selectionToReload = discardSelectedPayload
            ? selectionState.itemId.flatMap { itemId in
                selectionState.origin.map { (itemId, $0) }
            }
            : nil
        cancelPreviewWork()
        if let (itemId, origin) = selectionToReload {
            setDisplayedSelection(.loading(
                itemId: itemId,
                origin: origin,
                phase: .waitingForSpinner
            ))
        }
        let request = contentState.request
        submitSearch(request: request, targetContentRevision: latestKnownContentRevision)
    }

    private func restoreSelectedItemAfterTextSaveFailure(_ transaction: TextSaveTransaction) {
        guard case let .selected(currentSelection) = selectionState,
              currentSelection.item.itemMetadata.itemId == transaction.itemId
        else { return }

        let restoredSelection = SelectedItemState(
            item: transaction.itemSnapshot,
            origin: currentSelection.origin,
            previewState: currentSelection.previewState
        )
        setDisplayedSelection(.selected(restoredSelection))
        previewCache.insert(PreviewPayload(
            item: transaction.itemSnapshot,
            decoration: currentSelection.previewState.decoration
        ))
    }

    /// Semantic browser actions (platform-independent).
    public enum BrowserAction {
        case defaultAction
        case copyOnly
        case bookmark
        case unbookmark
        case delete
    }

    public func performAction(
        _ action: BrowserAction,
        itemId: String,
        dismissOverlay: () -> Void
    ) {
        switch action {
        case .defaultAction:
            dismissOverlay()
            confirmItem(itemId: itemId)
        case .copyOnly:
            dismissOverlay()
            copyOnlyItem(itemId: itemId)
        case .bookmark:
            dismissOverlay()
            addTag(.bookmark, toItem: itemId)
        case .unbookmark:
            dismissOverlay()
            removeTag(.bookmark, fromItem: itemId)
        case .delete:
            dismissOverlay()
            deleteItem(itemId: itemId)
        }
    }

    private func refreshCurrentRequestIfStale() {
        switch contentState {
        case .idle, .suspended: return
        case .loading, .loaded, .failed: break
        }
        guard lastLoadedContentRevision != latestKnownContentRevision || displayedContent == nil else { return }
        guard searchExecution.context?.request != contentState.request ||
            searchExecution.context?.targetContentRevision != latestKnownContentRevision
        else {
            return
        }
        submitSearch(request: contentState.request, targetContentRevision: latestKnownContentRevision)
    }

    private func cancelInFlightWork() {
        searchExecution.cancel()
        cancelPreviewWork()
        matchedExcerptTasks.values.forEach { $0.cancel() }
        matchedExcerptTasks.removeAll()
        pendingMatchedExcerptItemIds.removeAll()
        pendingFilterSurface.cancel()
        itemAction.cancel()
        queryGeneration += 1
        cancelPreviewSpinner()
    }

    /// Re-derives the pending suggestion whenever a search is submitted, so
    /// the chip always reflects the request the user actually sees.
    ///
    /// A suggestion that is already visible for the same filter updates in
    /// place so the chip doesn't flicker while the trigger token grows
    /// ("ima" → "imag"), but the keyboard always returns to the results: a
    /// query change means the user is typing again, so Enter must address the
    /// first real result even if they had arrowed up onto the chip. If the new
    /// load comes up empty, ``applySearchResponse`` promotes the chip again.
    /// A NEW suggestion only
    /// surfaces after the user pauses typing for ``pendingFilterSurfaceDelay``,
    /// so intermediate prefixes mid-word don't flash the chip; it surfaces
    /// with the results keeping the keyboard — the user opts into the chip
    /// with Up from the first row — unless the list is empty, in which case
    /// the chip takes the keyboard so Return isn't inert.
    private func refreshPendingFilterState(for request: SearchRequest) {
        pendingFilterSurface.cancel()

        guard let suggestion = filterCatalog.typedSuggestion(
            searchText: request.text,
            appliedFilter: request.filter
        ) else {
            pendingFilterState = .none
            return
        }

        if case let .suggested(current, _) = pendingFilterState,
           current.kind == suggestion.kind
        {
            pendingFilterState = .suggested(suggestion, keyboardTarget: .results)
            return
        }

        pendingFilterState = .none
        let delay = pendingFilterSurfaceDelay
        pendingFilterSurface.replace { [weak self] in
            try? await Task.sleep(for: .seconds(delay))
            guard !Task.isCancelled, let self, self.contentState.request == request else { return }
            self.pendingFilterState = .suggested(
                suggestion,
                keyboardTarget: self.restingPendingFilterKeyboardTarget
            )
        }
    }

    private func startInitialSearch(initialSearchQuery: String) {
        submitSearch(
            request: SearchRequest(text: initialSearchQuery, filter: filterCatalog.descriptor(for: initialFilter).queryFilter),
            targetContentRevision: latestKnownContentRevision
        )
    }

    private func submitSearch(text rawText: String, filter: ItemQueryFilter) {
        if case .suspended = contentState { return }
        submitSearch(
            request: SearchRequest(text: rawText, filter: filter),
            targetContentRevision: latestKnownContentRevision
        )
    }

    private func submitSearch(request: SearchRequest, targetContentRevision: Int) {
        queryGeneration += 1
        hasUserNavigated = false
        refreshPendingFilterState(for: request)
        previewCache = PreviewCache()
        resolvedMatchedExcerptsByItemId.removeAll()
        searchExecution.cancel()
        matchedExcerptTasks.values.forEach { $0.cancel() }
        matchedExcerptTasks.removeAll()
        pendingMatchedExcerptItemIds.removeAll()
        cancelPreviewWork()
        cancelPreviewSpinner()

        if displayedContent?.response.request != request {
            setDisplayedSelection(selectionDuringSearchTransition(to: request))
        }
        contentState = .loading(request: request, previous: displayedContent, phase: .debouncing)
        rebuildDisplayedRows()

        scheduleSearch(
            context: SearchContext(
                request: request,
                targetContentRevision: targetContentRevision
            ),
            debounce: request.text.isEmpty ? nil : .milliseconds(50)
        )
    }

    private func scheduleSearch(
        context: SearchContext,
        debounce: Duration?
    ) {
        searchExecution.cancel()

        guard let debounce else {
            beginSearch(context: context, expectedDebounceToken: nil)
            return
        }

        let token = UUID()
        let task = Task { [weak self] in
            try? await Task.sleep(for: debounce)
            guard !Task.isCancelled else { return }
            self?.beginSearch(context: context, expectedDebounceToken: token)
        }
        searchExecution = .debouncing(token: token, context: context, task: task)
    }

    private func beginSearch(
        context: SearchContext,
        expectedDebounceToken: UUID?
    ) {
        // A cancelled debounce can resume after a newer identical request has
        // been submitted. Its token, not request equality, owns the transition.
        switch (expectedDebounceToken, searchExecution) {
        case (nil, .idle):
            break
        case let (token?, .debouncing(currentToken, currentContext, _))
            where token == currentToken && context == currentContext:
            break
        default:
            return
        }

        let operation = client.startSearch(request: context.request)
        let token = UUID()
        contentState = .loading(
            request: context.request,
            previous: displayedContent,
            phase: .runningWaitingForSpinner
        )
        rebuildDisplayedRows()

        let observer = Task { [weak self] in
            let outcome = await operation.awaitOutcome()
            guard !Task.isCancelled else { return }
            self?.completeSearch(token: token, context: context, outcome: outcome)
        }
        let spinner = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(150))
            guard !Task.isCancelled else { return }
            self?.showSearchSpinnerIfNeeded(token: token, request: context.request)
        }
        searchExecution = .running(
            token: token,
            context: context,
            operation: operation,
            observer: observer,
            spinner: spinner
        )
    }

    private func completeSearch(
        token: UUID,
        context: SearchContext,
        outcome: BrowserSearchOutcome
    ) {
        guard case let .running(currentToken, _, _, _, spinner) = searchExecution,
              currentToken == token
        else { return }

        spinner.cancel()
        searchExecution = .idle
        applySearchOutcome(outcome, context: context)
    }

    private func applySearchOutcome(
        _ outcome: BrowserSearchOutcome,
        context: SearchContext
    ) {
        switch outcome {
        case let .success(response):
            applySearchResponse(response, targetContentRevision: context.targetContentRevision)
        case .cancelled:
            guard case let .loading(request, previous, _) = contentState else { return }
            switch context.attempt {
            case .initial:
                var retry = context
                retry.attempt = .retry
                scheduleSearch(context: retry, debounce: nil)
            case .retry:
                // Leave a terminal state with an explicit user retry. Repeated
                // cancellations must never spin on the main actor.
                contentState = .failed(
                    request: request,
                    message: String(localized: "Search was cancelled"),
                    previous: previous
                )
            }
        case let .failure(error):
            guard case let .loading(request, previous, _) = contentState else { return }
            contentState = .failed(
                request: request,
                message: error.localizedDescription,
                previous: previous
            )
            rebuildDisplayedRows()
        }
    }

    private func applySearchResponse(_ response: BrowserSearchResponse, targetContentRevision: Int) {
        guard contentState.request == response.request else { return }
        let response = responseApplyingPendingMutations(response)
        cachePreviewPayload(response.firstPreviewPayload)
        let previousRevision = lastLoadedContentRevision
        lastLoadedContentRevision = targetContentRevision

        let previousOrder = itemIds
        let previousSelection = selection
        let previousSelectedItemState = selectedItemState

        contentState = .loaded(LoadedBrowserContent(response: response))
        rebuildDisplayedRows()

        let newOrder = response.items.map { $0.itemMetadata.itemId }
        guard !newOrder.isEmpty else {
            setDisplayedSelection(.none)
            // The results came up empty after the suggestion surfaced: with
            // nothing to select, Enter would be inert, so the chip takes the
            // keyboard. Only then — with rows present the chip stays opt-in.
            if case let .suggested(suggestion, keyboardTarget: .results) = pendingFilterState {
                pendingFilterState = .suggested(suggestion, keyboardTarget: .suggestion)
            }
            reconcileEditSessionWithSelection()
            return
        }

        guard let previousSelectedItemId = previousSelection.itemId,
              let previousOrigin = previousSelection.origin
        else {
            select(itemId: newOrder[0], origin: .automatic)
            return
        }

        if !newOrder.contains(previousSelectedItemId) ||
            previousOrder.firstIndex(of: previousSelectedItemId) != newOrder.firstIndex(of: previousSelectedItemId)
        {
            let nextItemId = newOrder[0]
            setDisplayedSelection(.loading(
                itemId: nextItemId,
                origin: .automatic,
                phase: .waitingForSpinner
            ))
            loadSelectedItem(itemId: nextItemId, origin: .automatic)
            reconcileEditSessionWithSelection()
            return
        }

        // Reuse a displayed item across queries only while the store revision
        // and row metadata still match. Fresh store data wins after a mutation.
        if previousRevision == targetContentRevision,
           let previousSelectedItemState,
           let index = itemIndexById[previousSelectedItemId],
           response.items[index].itemMetadata == previousSelectedItemState.item.itemMetadata
        {
            if case .image = previousSelectedItemState.item.content {
                return
            }
            if previewCache[previousSelectedItemId] == nil {
                previewCache.insert(PreviewPayload(item: previousSelectedItemState.item, decoration: nil))
            }
        }
        loadSelectedItem(itemId: previousSelectedItemId, origin: previousOrigin)
        reconcileEditSessionWithSelection()
    }

    private func loadSelectedItem(itemId: String, origin: SelectionOrigin) {
        let signpostID = OSSignpostID(log: poi)
        os_signpost(.begin, log: poi, name: "loadSelectedItem", signpostID: signpostID, "itemId=%{public}s", itemId)
        defer { os_signpost(.end, log: poi, name: "loadSelectedItem", signpostID: signpostID) }

        let request = contentState.request
        let selectionRequest = PreviewRequest(itemId: itemId, searchRequest: request)
        cancelPreviewWork()
        previewExecution = PreviewExecution(request: selectionRequest)

        let firstPayload = contentState.firstPreviewPayload.flatMap {
            $0.item.itemMetadata.itemId == itemId ? $0 : nil
        }
        if let payload = previewCache[itemId] ?? firstPayload {
            presentPreview(payload, origin: origin, request: selectionRequest)
            return
        }

        setDisplayedSelection(.loading(
            itemId: itemId,
            origin: origin,
            phase: .waitingForSpinner
        ))
        schedulePreviewSpinner(for: selectionRequest)

        previewExecution?.load = Task { [weak self] in
            guard let self else { return }
            let item = await self.client.fetchItem(id: selectionRequest.itemId)
            guard !Task.isCancelled,
                  self.previewExecution?.request == selectionRequest,
                  self.contentState.request == selectionRequest.searchRequest,
                  case let .loading(loadingItemId, _, decorationLoadPhase) = self.selectionState,
                  loadingItemId == selectionRequest.itemId
            else { return }

            self.previewExecution?.load = nil

            guard let fetchedItem = item else {
                self.cancelPreviewSpinner()
                self.setDisplayedSelection(.failed(itemId: selectionRequest.itemId, origin: origin))
                return
            }
            guard let item = self.itemApplyingPendingMutation(fetchedItem) else {
                self.cancelPreviewWork()
                self.setDisplayedSelection(.none)
                return
            }
            self.presentPreview(
                PreviewPayload(item: item, decoration: nil),
                origin: origin,
                request: selectionRequest,
                phase: decorationLoadPhase
            )
        }
    }

    private func presentPreview(
        _ payload: PreviewPayload,
        origin: SelectionOrigin,
        request: PreviewRequest,
        phase: PreviewLoadPhase = .waitingForSpinner
    ) {
        previewCache.insert(payload)
        let selection = makeSelectedItemState(
            for: payload,
            origin: origin,
            request: request.searchRequest,
            previousDecoration: carriedPreviewDecoration(for: request.itemId),
            decorationLoadPhase: phase
        )
        setDisplayedSelection(.selected(selection))
        prefetchAdjacentItems(around: request.itemId, selectionRequest: request)
        #if ENABLE_LINK_PREVIEWS
            maybeRefreshLinkMetadata(for: payload.item, selectionRequest: request)
        #endif
        switch selection.previewState {
        case .plain, .highlighted:
            cancelPreviewSpinner()
        case .loadingDecoration:
            if case .waitingForSpinner = phase, previewExecution?.spinner == nil {
                schedulePreviewSpinner(for: request)
            }
            loadPreviewDecoration(origin: origin, selectionRequest: request)
        }
    }

    private func loadPreviewDecoration(
        origin: SelectionOrigin,
        selectionRequest: PreviewRequest
    ) {
        previewExecution?.load?.cancel()
        previewExecution?.load = Task { [weak self] in
            guard let self else { return }
            let payload = await self.client.loadPreviewPayload(
                itemId: selectionRequest.itemId,
                query: selectionRequest.searchRequest.text
            )
            guard !Task.isCancelled,
                  self.previewExecution?.request == selectionRequest,
                  self.contentState.request == selectionRequest.searchRequest,
                  self.selectedItemId == selectionRequest.itemId
            else { return }

            self.previewExecution?.load = nil

            self.cancelPreviewSpinner()
            guard let fetchedPayload = payload else {
                self.resolveSelectionWithoutPreviewDecoration(
                    itemId: selectionRequest.itemId,
                    origin: origin
                )
                return
            }
            guard let payload = self.previewPayloadApplyingPendingMutation(fetchedPayload) else {
                self.cancelPreviewWork()
                self.setDisplayedSelection(.none)
                return
            }

            self.cachePreviewPayload(payload)
            if self.previewPayloadSatisfiesDecorationRequirement(payload, for: selectionRequest.searchRequest) {
                self.setDisplayedSelection(.selected(self.makeSelectedItemState(
                    for: payload,
                    origin: origin,
                    request: selectionRequest.searchRequest,
                    previousDecoration: self.carriedPreviewDecoration(for: selectionRequest.itemId)
                )))
            } else {
                self.setDisplayedSelection(.selected(SelectedItemState(
                    item: payload.item,
                    origin: origin,
                    previewState: .plain
                )))
            }
            self.prefetchAdjacentItems(
                around: selectionRequest.itemId,
                selectionRequest: selectionRequest
            )
            #if ENABLE_LINK_PREVIEWS
                self.maybeRefreshLinkMetadata(for: payload.item, selectionRequest: selectionRequest)
            #endif
        }
    }

    #if ENABLE_LINK_PREVIEWS
        private func maybeRefreshLinkMetadata(
            for item: ClipboardItem,
            selectionRequest: PreviewRequest
        ) {
            guard case let .link(url, metadataState) = item.content,
                  shouldGenerateLinkPreviews()
            else {
                return
            }
            switch metadataState {
            case .loaded:
                return
            case .failed:
                #if os(iOS)
                    break
                #else
                    return
                #endif
            case .pending:
                break
            }

            previewExecution?.metadata?.cancel()
            previewExecution?.metadata = Task { [weak self] in
                guard let self, !Task.isCancelled, self.shouldGenerateLinkPreviews() else { return }
                let updatedItem = await self.client.fetchLinkMetadata(
                    url: url,
                    itemId: selectionRequest.itemId
                )
                guard !Task.isCancelled,
                      self.previewExecution?.request == selectionRequest,
                      self.selectedItemId == selectionRequest.itemId,
                      let updatedItem,
                      let selectedItemState = self.selectedItemState
                else { return }

                self.previewExecution?.metadata = nil

                var mergedPreviewMetadata = updatedItem.itemMetadata
                mergedPreviewMetadata.tags = selectedItemState.item.itemMetadata.tags
                let mergedPreviewItem = ClipboardItem(
                    itemMetadata: mergedPreviewMetadata,
                    content: updatedItem.content
                )
                let updatedPreviewPayload = PreviewPayload(
                    item: mergedPreviewItem,
                    decoration: self.cachedPreviewPayloadDecoration(for: selectedItemState)
                )
                self.cachePreviewPayload(updatedPreviewPayload)

                self.setDisplayedSelection(.selected(SelectedItemState(
                    item: mergedPreviewItem,
                    origin: selectedItemState.origin,
                    previewState: selectedItemState.previewState
                )))
                self.updateDisplayedResponseForItem(
                    itemId: updatedItem.itemMetadata.itemId,
                    updatedMetadata: mergedPreviewMetadata,
                    updatedFirstItem: mergedPreviewItem,
                    updatedPresentation: self.currentResponse?.items.first {
                        $0.itemMetadata.itemId == updatedItem.itemMetadata.itemId
                    }?.presentation ?? .baseline(excerpt: BaselineExcerpt(text: ""))
                )
            }
        }
    #endif

    private let prefetchRadius = 5

    private func cancelPreviewWork() {
        previewExecution?.cancel()
        previewExecution = nil
    }

    private func prefetchAdjacentItems(
        around itemId: String,
        selectionRequest: PreviewRequest
    ) {
        guard let currentIndex = indexOfItem(itemId) else { return }
        let start = max(0, currentIndex - prefetchRadius)
        let end = min(itemIds.count - 1, currentIndex + prefetchRadius)
        guard start <= end else { return }
        let idsToPrefetch = (start ... end).map { itemIds[$0] }.filter { $0 != itemId && previewCache[$0] == nil }
        guard !idsToPrefetch.isEmpty else { return }

        previewExecution?.prefetch?.cancel()
        previewExecution?.prefetch = Task { [weak self] in
            guard let self else { return }
            for itemId in idsToPrefetch {
                guard !Task.isCancelled else { return }
                guard let fetchedItem = await self.client.fetchItem(id: itemId) else { continue }
                guard !Task.isCancelled,
                      self.previewExecution?.request == selectionRequest
                else { return }
                guard let item = self.itemApplyingPendingMutation(fetchedItem) else { continue }
                if self.indexOfItem(itemId) != nil, self.previewCache[itemId] == nil {
                    self.previewCache.insert(PreviewPayload(item: item, decoration: nil))
                }
            }
            self.previewExecution?.prefetch = nil
        }
    }

    private func showSearchSpinnerIfNeeded(token: UUID, request: SearchRequest) {
        guard case let .running(currentToken, _, _, _, _) = searchExecution,
              currentToken == token,
              case let .loading(currentRequest, previous, .runningWaitingForSpinner) = contentState,
              currentRequest == request
        else {
            return
        }
        contentState = .loading(
            request: currentRequest,
            previous: previous,
            phase: .runningShowingSpinner
        )
    }

    private func cancelPreviewSpinner() {
        previewExecution?.spinner?.cancel()
        previewExecution?.spinner = nil
        setPreviewLoadPhase(.waitingForSpinner)
    }

    private func setPreviewLoadPhase(_ phase: PreviewLoadPhase) {
        switch selectionState {
        case .none, .failed:
            return
        case let .loading(itemId, origin, current):
            guard current != phase else { return }
            setDisplayedSelection(.loading(itemId: itemId, origin: origin, phase: phase))
        case let .selected(selection):
            guard case let .loadingDecoration(previous, current) = selection.previewState,
                  current != phase else { return }
            setDisplayedSelection(.selected(SelectedItemState(
                item: selection.item,
                origin: selection.origin,
                previewState: .loadingDecoration(previous: previous, phase: phase)
            )))
        }
    }

    private func schedulePreviewSpinner(for request: PreviewRequest) {
        cancelPreviewSpinner()
        previewExecution?.spinner = Task { [weak self] in
            try? await Task.sleep(for: .milliseconds(150))
            guard !Task.isCancelled, let self,
                  self.previewExecution?.request == request,
                  self.contentState.request == request.searchRequest,
                  self.selectedItemId == request.itemId
            else { return }
            self.previewExecution?.spinner = nil
            self.setPreviewLoadPhase(.showingSpinner)
        }
    }

    private func applyOptimisticDelete(itemIds: [String]) {
        let deletedItemIds = Set(itemIds)
        for itemId in deletedItemIds {
            discardEdit(for: itemId)
            resolvedMatchedExcerptsByItemId.removeValue(forKey: itemId)
            previewCache.remove(itemId)
        }

        guard let response = currentResponse else { return }
        let deletedSelectedItem = selectedItemId.map(deletedItemIds.contains) ?? false
        if deletedSelectedItem { cancelPreviewWork() }
        let nextSelection = deletedSelectedItem
            ? nextSelectionAfterDelete(deleting: deletedItemIds)
            : nil
        updateDisplayedResponse(responseHidingDeletedItems(response, deletedItemIds: itemIds))

        if let nextSelection {
            setDisplayedSelection(.loading(
                itemId: nextSelection,
                origin: .automatic,
                phase: .waitingForSpinner
            ))
            loadSelectedItem(itemId: nextSelection, origin: .automatic)
        } else if deletedSelectedItem {
            setDisplayedSelection(.none)
        }
        reconcileEditSessionWithSelection()
    }

    private func commitPendingDelete() {
        guard case let .deleting(.pending(transaction)) = mutationState else { return }
        mutationState = .deleting(.committing(transaction))
        dismissSnackbarNotification()

        runMutation(id: transaction.id) { client in
            await Self.persistDeletes(transaction.deletedItemIds, client: client)
        } complete: { model, failure in
            model.mutationState = failure.map(MutationState.failed) ?? .idle
            model.refreshCurrentRequestAfterMutation(discardSelectedPayload: failure != nil)
        }
    }

    private static func persistDeletes(_ ids: [String], client: BrowserStoreClient) async -> ActionFailure? {
        var failures: [ClipboardError] = []
        for itemId in ids {
            if case let .failure(error) = await client.delete(itemId: itemId) {
                failures.append(error)
            }
        }
        guard let error = failures.last else { return nil }
        let message = failures.count < ids.count
            ? String(localized: "Couldn’t delete \(failures.count) of \(ids.count) items")
            : error.localizedDescription
        return ActionFailure(message: message)
    }

    private func showDeleteUndoNotification(count: Int) {
        let message = count > 1
            ? String(localized: "Deleted \(count)")
            : String(localized: "Deleted")
        showSnackbarNotification(
            .actionable(
                message: message,
                iconSystemName: "trash",
                actionTitle: String(localized: "Undo"),
                action: { [weak self] in
                    self?.undoPendingDelete()
                }
            )
        )
    }

    private func nextSelectionAfterDelete(deleting deletedItemIds: Set<String>) -> String? {
        guard let currentIndex = selectedIndex else { return nil }

        if currentIndex + 1 < itemCount {
            for index in (currentIndex + 1) ..< itemCount {
                if let itemId = itemIdentifier(at: index), !deletedItemIds.contains(itemId) {
                    return itemId
                }
            }
        }

        if currentIndex > 0 {
            for index in stride(from: currentIndex - 1, through: 0, by: -1) {
                if let itemId = itemIdentifier(at: index), !deletedItemIds.contains(itemId) {
                    return itemId
                }
            }
        }
        return nil
    }

    private var displayedContent: LoadedBrowserContent? {
        contentState.displayedContent
    }

    private var currentResponse: BrowserSearchResponse? {
        displayedContent?.response
    }

    private func responseApplyingPendingMutations(_ original: BrowserSearchResponse) -> BrowserSearchResponse {
        let response: BrowserSearchResponse
        if case let .running(_, deletes, _) = mutationExecution, !deletes.isEmpty {
            response = responseHidingDeletedItems(original, deletedItemIds: deletes)
        } else {
            response = original
        }
        switch mutationState {
        case let .saving(transaction):
            return responseApplyingTextSave(response, transaction: transaction)
        case let .deleting(.pending(transaction)), let .deleting(.committing(transaction)):
            return responseHidingDeletedItems(response, deletedItemIds: transaction.deletedItemIds)
        case let .tagging(mutation):
            return responseApplyingTagMutation(
                response,
                itemIds: Set(mutation.itemIds),
                tag: mutation.tag,
                shouldInclude: mutation.shouldInclude
            )
        case .clearing:
            return BrowserSearchResponse(
                request: response.request,
                items: [],
                firstPreviewPayload: nil,
                totalCount: 0
            )
        case .idle, .failed:
            return response
        }
    }

    private func responseApplyingTextSave(
        _ response: BrowserSearchResponse,
        transaction: TextSaveTransaction
    ) -> BrowserSearchResponse {
        let updatedItems = response.items.map { itemMatch in
            guard itemMatch.itemMetadata.itemId == transaction.itemId else { return itemMatch }
            return ItemMatch(
                itemMetadata: itemMatch.itemMetadata,
                presentation: .baseline(excerpt: BaselineExcerpt(
                    text: client.formatExcerpt(content: transaction.draft)
                ))
            )
        }
        let updatedFirstPreviewPayload = response.firstPreviewPayload.map { payload in
            guard payload.item.itemMetadata.itemId == transaction.itemId else { return payload }
            return PreviewPayload(
                item: ClipboardItem(
                    itemMetadata: payload.item.itemMetadata,
                    content: .text(value: transaction.draft)
                ),
                decoration: nil
            )
        }
        return BrowserSearchResponse(
            request: response.request,
            items: updatedItems,
            firstPreviewPayload: updatedFirstPreviewPayload,
            totalCount: response.totalCount
        )
    }

    private func previewPayloadApplyingPendingMutation(
        _ payload: PreviewPayload
    ) -> PreviewPayload? {
        guard let item = itemApplyingPendingMutation(payload.item) else { return nil }
        let decoration: PreviewDecoration?
        if case let .saving(transaction) = mutationState,
           transaction.itemId == item.itemMetadata.itemId
        {
            decoration = nil
        } else {
            decoration = payload.decoration
        }
        return PreviewPayload(item: item, decoration: decoration)
    }

    private func itemApplyingPendingMutation(_ fetched: ClipboardItem) -> ClipboardItem? {
        var item = fetched
        let itemId = item.itemMetadata.itemId
        if case let .running(_, deletes, _) = mutationExecution, deletes.contains(itemId) {
            return nil
        }
        // A preview read can predate a tag write and finish after it commits.
        // The row already includes the latest tags for this query.
        if let index = itemIndexById[itemId] {
            item.itemMetadata.tags = displayRows[index].metadata.tags
        }
        switch mutationState {
        case let .saving(transaction) where transaction.itemId == itemId:
            return ClipboardItem(
                itemMetadata: item.itemMetadata,
                content: .text(value: transaction.draft)
            )
        case let .deleting(.pending(transaction)), let .deleting(.committing(transaction)):
            return transaction.deletedItemIds.contains(itemId) ? nil : item
        case let .tagging(transaction) where transaction.itemIds.contains(itemId):
            return ClipboardItem(
                itemMetadata: applyingTagMutation(
                    to: item.itemMetadata,
                    tag: transaction.tag,
                    shouldInclude: transaction.shouldInclude
                ),
                content: item.content
            )
        case .clearing:
            return nil
        case .idle, .saving, .tagging, .failed:
            return item
        }
    }

    private func responseHidingDeletedItems(_ response: BrowserSearchResponse, deletedItemIds: [String]) -> BrowserSearchResponse {
        let idSet = Set(deletedItemIds)
        let filteredItems = response.items.filter { !idSet.contains($0.itemMetadata.itemId) }
        let matchedItemCount = response.items.count - filteredItems.count
        guard matchedItemCount > 0 else { return response }

        let filteredFirstPreviewPayload: PreviewPayload? =
            if let preview = response.firstPreviewPayload,
            idSet.contains(preview.item.itemMetadata.itemId) { nil }
            else { response.firstPreviewPayload }

        return BrowserSearchResponse(
            request: response.request,
            items: filteredItems,
            firstPreviewPayload: filteredFirstPreviewPayload,
            totalCount: max(0, response.totalCount - matchedItemCount)
        )
    }

    private func mutateItemTag(itemId: String, tag: ItemTag, shouldInclude: Bool) {
        mutateItemTags(itemIds: [itemId], tag: tag, shouldInclude: shouldInclude)
    }

    /// Applies one tag change to a whole selection as a single transaction.
    ///
    /// The rows are updated in place rather than re-queried: a tag change does
    /// not reorder or refilter the feed (except under a matching tag filter,
    /// which the optimistic update handles), so restarting the search would
    /// only discard the caches and the scroll position for no gain.
    public func setTag(
        _ tag: ItemTag,
        onItems itemIds: [String],
        shouldInclude: Bool
    ) {
        guard !itemIds.isEmpty else { return }
        mutateItemTags(itemIds: itemIds, tag: tag, shouldInclude: shouldInclude)
    }

    private func mutateItemTags(itemIds: [String], tag: ItemTag, shouldInclude: Bool) {
        guard !itemIds.isEmpty, case let .ready(deletes) = admitMutation() else { return }

        let transaction = TagMutationTransaction(
            itemIds: itemIds,
            tag: tag,
            shouldInclude: shouldInclude
        )
        // A search already running when this write starts was issued against
        // pre-mutation content. `responseApplyingPendingMutations` keeps it from
        // reverting the tag while the mutation is in flight, but once the
        // mutation settles that protection is gone — so such a race requires an
        // authoritative re-query on completion. With no search in flight there
        // is nothing to fence, and the rows can stand as optimistically updated.
        let priorSearch = searchExecution.context
        mutationState = .tagging(transaction)
        applyOptimisticTagMutation(itemIds: Set(itemIds), tag: tag, shouldInclude: shouldInclude)

        runMutation(id: transaction.id, afterDeleting: deletes) { client -> Result<Void, ClipboardError> in
            for itemId in itemIds {
                let result = shouldInclude
                    ? await client.addTag(itemId: itemId, tag: tag)
                    : await client.removeTag(itemId: itemId, tag: tag)
                if case .failure = result { return result }
            }
            return .success(())
        } complete: { model, result in
            switch result {
            case .success:
                model.mutationState = .idle
                if deletes.isEmpty, priorSearch == nil, case .idle = model.searchExecution {
                    model.rebuildDisplayedRows()
                } else {
                    model.refreshCurrentRequestAfterMutation()
                }
            case let .failure(error):
                model.mutationState = .failed(ActionFailure(message: error.localizedDescription))
                model.refreshCurrentRequestAfterMutation(discardSelectedPayload: true)
            }
        }
    }

    private func applyOptimisticTagMutation(itemIds: Set<String>, tag: ItemTag, shouldInclude: Bool) {
        guard let response = currentResponse else { return }
        let updatedResponse = responseApplyingTagMutation(
            response,
            itemIds: itemIds,
            tag: tag,
            shouldInclude: shouldInclude
        )
        updateDisplayedResponse(updatedResponse)

        for itemId in itemIds {
            guard itemIndexById[itemId] != nil else {
                previewCache.remove(itemId)
                resolvedMatchedExcerptsByItemId.removeValue(forKey: itemId)
                continue
            }
            guard let cached = previewCache[itemId] else { continue }
            let updated = applyingTagMutation(to: cached.item.itemMetadata, tag: tag, shouldInclude: shouldInclude)
            previewCache.insert(PreviewPayload(
                item: ClipboardItem(itemMetadata: updated, content: cached.item.content),
                decoration: cached.decoration
            ))
        }

        guard let selectedItemId, itemIds.contains(selectedItemId) else { return }
        if itemIndexById[selectedItemId] == nil {
            cancelPreviewWork()
            setDisplayedSelection(.none)
            if let firstItemId = updatedResponse.items.first?.itemMetadata.itemId {
                select(itemId: firstItemId, origin: .automatic)
            }
        } else if let selectedItemState {
            let item = selectedItemState.item
            let metadata = applyingTagMutation(to: item.itemMetadata, tag: tag, shouldInclude: shouldInclude)
            setDisplayedSelection(.selected(SelectedItemState(
                item: ClipboardItem(itemMetadata: metadata, content: item.content),
                origin: selectedItemState.origin,
                previewState: selectedItemState.previewState
            )))
        }
        reconcileEditSessionWithSelection()
    }

    private func responseApplyingTagMutation(
        _ response: BrowserSearchResponse,
        itemIds: Set<String>,
        tag: ItemTag,
        shouldInclude: Bool
    ) -> BrowserSearchResponse {
        let updatedItems = response.items.compactMap { itemMatch -> ItemMatch? in
            let isTarget = itemIds.contains(itemMatch.itemMetadata.itemId)
            let updatedMetadata = isTarget
                ? applyingTagMutation(to: itemMatch.itemMetadata, tag: tag, shouldInclude: shouldInclude)
                : itemMatch.itemMetadata

            if case let .tagged(activeTag) = response.request.filter,
               activeTag == tag,
               !updatedMetadata.tags.contains(tag)
            {
                return nil
            }

            return ItemMatch(itemMetadata: updatedMetadata, presentation: itemMatch.presentation)
        }

        let updatedFirstPreviewPayload = response.firstPreviewPayload.flatMap { payload -> PreviewPayload? in
            let itemId = payload.item.itemMetadata.itemId
            guard itemIds.contains(itemId) else { return payload }
            let updatedMetadata = applyingTagMutation(
                to: payload.item.itemMetadata,
                tag: tag,
                shouldInclude: shouldInclude
            )
            if case let .tagged(activeTag) = response.request.filter,
               activeTag == tag,
               !updatedMetadata.tags.contains(tag)
            {
                return nil
            }
            let updatedItem = ClipboardItem(itemMetadata: updatedMetadata, content: payload.item.content)
            return PreviewPayload(item: updatedItem, decoration: payload.decoration)
        }

        return BrowserSearchResponse(
            request: response.request,
            items: updatedItems,
            firstPreviewPayload: updatedFirstPreviewPayload,
            totalCount: max(0, response.totalCount - (response.items.count - updatedItems.count))
        )
    }

    private func applyingTagMutation(
        to metadata: ItemMetadata,
        tag: ItemTag,
        shouldInclude: Bool
    ) -> ItemMetadata {
        let updatedTags: [ItemTag]
        if shouldInclude {
            updatedTags = metadata.tags.contains(tag) ? metadata.tags : metadata.tags + [tag]
        } else {
            updatedTags = metadata.tags.filter { $0 != tag }
        }

        var updated = metadata
        updated.tags = updatedTags
        return updated
    }

    private func deferredMatchedExcerptRequest(for itemId: String) -> MatchedExcerptRequest? {
        guard let index = itemIndexById[itemId], displayRows.indices.contains(index) else {
            return nil
        }
        guard resolvedMatchedExcerptsByItemId[itemId] == nil else { return nil }
        switch displayRows[index].presentation {
        case let .deferred(request, _):
            return request
        case .baseline, .matched, .unavailable:
            return nil
        }
    }

    private func makeSelectedItemState(
        for payload: PreviewPayload,
        origin: SelectionOrigin,
        request: SearchRequest,
        previousDecoration: PreviewDecoration? = nil,
        decorationLoadPhase: PreviewLoadPhase = .waitingForSpinner
    ) -> SelectedItemState {
        let previewState: SelectedPreviewState
        if let decoration = payload.decoration {
            previewState = .highlighted(decoration)
        } else if requiresPreviewDecoration(for: payload.item, request: request) {
            previewState = .loadingDecoration(
                previous: previousDecoration,
                phase: decorationLoadPhase
            )
        } else {
            previewState = .plain
        }

        return SelectedItemState(
            item: payload.item,
            origin: origin,
            previewState: previewState
        )
    }

    private func makeDecorationLoadingSelectedItemState(
        from selectedItemState: SelectedItemState,
        origin: SelectionOrigin
    ) -> SelectedItemState {
        let previousDecoration: PreviewDecoration?
        switch selectedItemState.previewState {
        case let .highlighted(decoration):
            previousDecoration = decoration
        case let .loadingDecoration(previous, .waitingForSpinner),
             let .loadingDecoration(previous, .showingSpinner):
            previousDecoration = previous
        case .plain:
            previousDecoration = nil
        }

        return SelectedItemState(
            item: selectedItemState.item,
            origin: origin,
            previewState: .loadingDecoration(
                previous: previousDecoration,
                phase: .waitingForSpinner
            )
        )
    }

    private func requiresPreviewDecoration(for item: ClipboardItem, request: SearchRequest) -> Bool {
        guard !request.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            return false
        }

        switch item.content {
        case .text, .color:
            return true
        case .image, .link, .file:
            return false
        }
    }

    private func previewPayloadSatisfiesDecorationRequirement(
        _ payload: PreviewPayload,
        for request: SearchRequest
    ) -> Bool {
        !requiresPreviewDecoration(for: payload.item, request: request) || payload.decoration != nil
    }

    private func resolveSelectionWithoutPreviewDecoration(itemId: String, origin: SelectionOrigin) {
        guard let currentSelectedItemState = selectedItemState,
              currentSelectedItemState.item.itemMetadata.itemId == itemId
        else {
            return
        }

        setDisplayedSelection(.selected(SelectedItemState(
            item: currentSelectedItemState.item,
            origin: origin,
            previewState: .plain
        )))
    }

    private func selectionDuringSearchTransition(to request: SearchRequest) -> SelectionState {
        guard displayedContent != nil else { return .none }

        switch selectionState {
        case let .selected(selectedItemState):
            guard requiresPreviewDecoration(for: selectedItemState.item, request: request) else {
                return .selected(selectedItemState)
            }

            return .selected(makeDecorationLoadingSelectedItemState(
                from: selectedItemState,
                origin: selectedItemState.origin
            ))
        case let .loading(itemId, origin, .waitingForSpinner),
             let .loading(itemId, origin, .showingSpinner):
            return .loading(
                itemId: itemId,
                origin: origin,
                phase: .waitingForSpinner
            )
        case .failed, .none:
            return selectionState
        }
    }

    private func cachePreviewPayload(_ payload: PreviewPayload?) {
        guard let payload else { return }
        previewCache.insert(payload)
    }

    private func cachedPreviewPayloadDecoration(for selectedItemState: SelectedItemState) -> PreviewDecoration? {
        switch selectedItemState.previewState {
        case let .highlighted(decoration):
            return decoration
        case .plain:
            return nil
        case .loadingDecoration(_, .waitingForSpinner),
             .loadingDecoration(_, .showingSpinner):
            return nil
        }
    }

    private func carriedPreviewDecoration(for itemId: String) -> PreviewDecoration? {
        guard let selectedItemState,
              selectedItemState.item.itemMetadata.itemId == itemId
        else {
            return nil
        }
        return previewDecoration
    }

    private func syncPreviewPayloadCacheToDisplayedState() {
        previewCache = PreviewCache()

        if let firstPreviewPayload = contentState.firstPreviewPayload {
            cachePreviewPayload(firstPreviewPayload)
        }

        if let selectedItemState {
            let payload = PreviewPayload(
                item: selectedItemState.item,
                decoration: cachedPreviewPayloadDecoration(for: selectedItemState)
            )
            cachePreviewPayload(payload)
        }
    }

    private func itemIdentifier(at index: Int) -> String? {
        guard itemIds.indices.contains(index) else { return nil }
        return itemIds[index]
    }

    private func performItemAction(
        itemId: String,
        handler: @escaping (String, ClipboardContent) -> Void
    ) {
        if case .suspended = contentState { return }
        itemAction.cancel()
        if let selectedItem, selectedItem.itemMetadata.itemId == itemId {
            performSelectedItemAction(selectedItem, handler: handler)
            return
        }

        switch editSession {
        case .dirty, .suspendedDirty:
            return
        case .inactive, .focused:
            break
        }

        if let cachedItem = previewCache[itemId]?.item {
            performSelectedItemAction(cachedItem, handler: handler)
            return
        }

        itemAction.replace { [weak self] in
            guard let self, let fetched = await self.client.fetchItem(id: itemId),
                  !Task.isCancelled, let item = self.itemApplyingPendingMutation(fetched)
            else { return }
            // Re-check edit ownership after the fetch. A draft may have
            // started while this item was loading, and that draft must
            // not be discarded by a late callback.
            self.performSelectedItemAction(item, handler: handler)
        }
    }

    private func setDisplayedSelection(_ selection: SelectionState) {
        os_signpost(.event, log: poi, name: "setDisplayedSelection", "%{public}s", selection.poiLabel)
        selectionGeneration &+= 1
        selectionState = selection
    }

    private func updateDisplayedResponse(_ response: BrowserSearchResponse) {
        updateDisplayedContent { _ in
            LoadedBrowserContent(response: response)
        }
    }

    private func updateDisplayedResponseForItem(
        itemId: String,
        updatedMetadata: ItemMetadata,
        updatedFirstItem: ClipboardItem,
        updatedPresentation: RowPresentation
    ) {
        guard let response = currentResponse else { return }
        let updatedItems = response.items.map { itemMatch in
            guard itemMatch.itemMetadata.itemId == itemId else { return itemMatch }
            // Clear stale list decoration — Rust will recompute on next search
            return ItemMatch(
                itemMetadata: updatedMetadata,
                presentation: updatedPresentation
            )
        }
        let firstPreviewPayload: PreviewPayload? = {
            guard let currentFirstPreviewPayload = response.firstPreviewPayload,
                  currentFirstPreviewPayload.item.itemMetadata.itemId == itemId
            else {
                return response.firstPreviewPayload
            }
            // Clear stale preview decoration — Rust will recompute on next load
            let updatedPayload = PreviewPayload(
                item: updatedFirstItem,
                decoration: nil
            )
            previewCache.insert(updatedPayload)
            return updatedPayload
        }()
        updateDisplayedResponse(BrowserSearchResponse(
            request: response.request,
            items: updatedItems,
            firstPreviewPayload: firstPreviewPayload,
            totalCount: response.totalCount
        ))
    }

    private func updateDisplayedContent(_ transform: (LoadedBrowserContent) -> LoadedBrowserContent) {
        switch contentState {
        case .idle:
            break
        case let .suspended(request, previous):
            contentState = .suspended(request: request, previous: previous.map(transform))
        case let .loaded(content):
            contentState = .loaded(transform(content))
        case let .loading(request, previous, phase):
            guard let previous else { return }
            contentState = .loading(request: request, previous: transform(previous), phase: phase)
        case let .failed(request, message, previous):
            guard let previous else { return }
            contentState = .failed(request: request, message: message, previous: transform(previous))
        }
        rebuildDisplayedRows()
    }

    private func rebuildDisplayedRows() {
        let items = contentState.items
        var nextItemIds: [String] = []
        nextItemIds.reserveCapacity(items.count)
        var nextIndexById: [String: Int] = [:]
        nextIndexById.reserveCapacity(items.count)
        var nextDisplayRows: [DisplayRow] = []
        nextDisplayRows.reserveCapacity(items.count)

        for (index, itemMatch) in items.enumerated() {
            let itemId = itemMatch.itemMetadata.itemId
            nextItemIds.append(itemId)
            nextIndexById[itemId] = index
            nextDisplayRows.append(DisplayRow(
                metadata: itemMatch.itemMetadata,
                presentation: presentationApplyingResolvedExcerpt(itemMatch.presentation, itemId: itemId)
            ))
        }

        if itemIds != nextItemIds {
            itemIds = nextItemIds
            itemIndexById = nextIndexById
        }
        if displayRows != nextDisplayRows {
            displayRows = nextDisplayRows
        }
    }

    private func presentationApplyingResolvedExcerpt(_ presentation: RowPresentation, itemId: String) -> RowPresentation {
        guard let excerpt = resolvedMatchedExcerptsByItemId[itemId] else { return presentation }
        switch presentation {
        case .deferred:
            return .matched(excerpt: excerpt)
        case .baseline, .matched, .unavailable:
            return presentation
        }
    }

    private func reconcileEditSessionWithSelection() {
        switch editSession {
        case let .focused(focusedId) where focusedId != selectedItemId:
            editSession = .inactive
        case let .dirty(dirtyId, draft) where selectedItemId != dirtyId:
            editSession = .suspendedDirty(itemId: dirtyId, draft: draft)
        case let .suspendedDirty(dirtyId, draft) where selectedItemId == dirtyId:
            editSession = .dirty(itemId: dirtyId, draft: draft)
        default:
            break
        }
    }

    private func discardEdit(for itemId: String) {
        switch editSession {
        case let .focused(editingItemId) where editingItemId == itemId:
            editSession = .inactive
        case let .dirty(editingItemId, _) where editingItemId == itemId:
            editSession = .inactive
        case let .suspendedDirty(editingItemId, _) where editingItemId == itemId:
            editSession = .inactive
        default:
            break
        }
    }
}
