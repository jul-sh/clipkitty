import ClipKittyCore
import ClipKittyRust
import ClipKittyStore
import Foundation

@MainActor
public final class PreviewLoader {
    private let repository: ClipboardRepository
    #if ENABLE_LINK_PREVIEWS
        private let linkMetadataFetcher: LinkMetadataFetcher
        /// Keep the cooldown across iOS foreground sessions without retaining clipboard URLs.
        private static var retryDeadlines: [String: ContinuousClock.Instant] = [:]
    #endif

    #if ENABLE_LINK_PREVIEWS
        public init(
            repository: ClipboardRepository,
            linkMetadataFetcher: LinkMetadataFetcher? = nil
        ) {
            self.repository = repository
            self.linkMetadataFetcher = linkMetadataFetcher ?? LinkMetadataFetcher()
        }
    #else
        public init(repository: ClipboardRepository) {
            self.repository = repository
        }
    #endif

    public func fetchItem(id: String) async -> ClipboardItem? {
        await repository.fetchItem(id: id)
    }

    #if ENABLE_LINK_PREVIEWS
        public func refreshLinkMetadata(url: String, itemId: String) async -> ClipboardItem? {
            guard !Task.isCancelled else { return nil }
            if let deadline = Self.retryDeadlines[itemId], deadline > .now { return nil }
            let result = await linkMetadataFetcher.fetchMetadata(for: url)
            guard !Task.isCancelled else { return nil }
            let state: LinkMetadataState
            switch result {
            case let .loaded(payload):
                Self.retryDeadlines.removeValue(forKey: itemId)
                state = .loaded(payload: payload)
            case .unavailable:
                Self.deferRetry(itemId: itemId)
                state = .failed
            case .retryable:
                Self.deferRetry(itemId: itemId)
                return nil
            }
            let update = await repository.updateLinkMetadata(itemId: itemId, state: state)
            guard case .success = update, !Task.isCancelled else { return nil }
            return await repository.fetchItem(id: itemId)
        }

        private static func deferRetry(itemId: String) {
            let now = ContinuousClock.now
            retryDeadlines = retryDeadlines.filter { $0.value > now }
            retryDeadlines[itemId] = now + .seconds(300)
        }
    #endif
}
