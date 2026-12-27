import AppKit
import ClipKittyContentServices
import ClipKittyCore
import ClipKittyMacPlatform
import ClipKittyRust
import ClipKittyStore
import Foundation
import ImageIO
import Observation
import os
import UniformTypeIdentifiers
#if ENABLE_APP_SHORTCUTS
    import ClipKittyShortcuts
#endif
#if ENABLE_ICLOUD_SYNC
    import ClipKittyCloudSync
#endif

// MARK: - Logging

private let logger = Logger(subsystem: Bundle.main.bundleIdentifier ?? "ClipKitty", category: "ClipboardStore")
private let maxAnimatedFrames = 50
private let maxAnimatedDuration: Double = 3.0
private let fileTextPreviewMaxBytes = 32 * 1024
private let fileTextPreviewOriginalMaxBytes: UInt64 = 1 * 1024 * 1024
private let fileImagePreviewMaxBytes = 256 * 1024
private let fileImagePreviewOriginalMaxBytes: UInt64 = 10 * 1024 * 1024
private let filePreviewImageMaxDimensions = [1024, 768, 512]
private let filePreviewImageQualities: [CGFloat] = [0.55, 0.4, 0.28]
private let rawTextPreviewExtensions: Set<String> = [
    "bash", "c", "cc", "conf", "cpp", "cs", "css", "csv", "env", "go", "h", "hpp", "html",
    "ini", "java", "js", "json", "log", "m", "md", "mm", "plist", "py", "rb", "rs", "sh",
    "sql", "swift", "toml", "ts", "tsx", "txt", "xml", "yaml", "yml",
]

private final class MissingRepositorySearchOperation: ClipboardSearchOperation {
    func cancel() {}

    func awaitOutcome() async -> RepositorySearchOutcome {
        .failure(.databaseOperationFailed(
            operation: "search",
            underlying: NSError(
                domain: "ClipKitty",
                code: 1,
                userInfo: [NSLocalizedDescriptionKey: "Database not available"]
            )
        ))
    }
}

/// Observable lifecycle state for the clipboard store.
enum StoreLifecycle: Equatable {
    case initializing
    case rebuildingIndex
    case ready
    case failed(String)
}

enum ClipboardDatabaseLocation: Equatable {
    case applicationSupport(filename: String)
    case explicit(URL)
}

@MainActor
@Observable
final class ClipboardStore {
    // MARK: - Lifecycle

    private enum State {
        case initializing
        case rebuildingIndex(completion: Task<Void, Never>, repository: ClipboardRepository)
        case ready(session: StoreSession, previewLoader: PreviewLoader)
        case failed(String)

        var lifecycle: StoreLifecycle {
            switch self {
            case .initializing:
                .initializing
            case .rebuildingIndex:
                .rebuildingIndex
            case .ready:
                .ready
            case let .failed(reason):
                .failed(reason)
            }
        }
    }

    private var state: State = .initializing

    var lifecycle: StoreLifecycle {
        state.lifecycle
    }

    // MARK: - Private State

    private enum FilePreviewCandidate {
        case image
        case text
        case unsupported
    }

    /// Increments each time the display is reset - views observe this to reset local state
    /// Uses Int which will overflow after ~2 billion increments, but this is acceptable
    /// as the counter only needs to detect changes, not maintain absolute ordering
    private(set) var displayVersion: Int = 0
    /// Increments when clipboard history content changes without implying a session reset
    private(set) var contentRevision: Int = 0
    /// Whether the floating panel is currently visible
    private(set) var isPanelVisible = false

    /// Pasteboard for clipboard operations (injected for testability)
    private let pasteboard: PasteboardProtocol
    private let pasteService: PasteService
    private let workspace: WorkspaceProtocol
    private let fileManager: FileManagerProtocol
    @ObservationIgnored private var pasteboardMonitor: PasteboardMonitor!
    #if ENABLE_ICLOUD_SYNC
        private enum SyncRuntime {
            case waitingForBootstrap(enabled: Bool)
            case disabled(store: ClipKittyRust.ClipboardStore)
            case enabled(store: ClipKittyRust.ClipboardStore, engine: SyncEngine)

            var syncEngine: SyncEngine? {
                switch self {
                case .waitingForBootstrap, .disabled:
                    return nil
                case let .enabled(_, engine):
                    return engine
                }
            }
        }

        private var syncRuntime: SyncRuntime = .waitingForBootstrap(enabled: false)

        var syncEngine: SyncEngine? {
            syncRuntime.syncEngine
        }
    #endif

    // MARK: - Initialization

    private let databaseLocation: ClipboardDatabaseLocation
    let shouldGenerateLinkPreviews: @MainActor () -> Bool

    init(
        databaseLocation: ClipboardDatabaseLocation = .applicationSupport(filename: "clipboard.sqlite"),
        pasteboard: PasteboardProtocol = NSPasteboard.general,
        workspace: WorkspaceProtocol = NSWorkspace.shared,
        fileManager: FileManagerProtocol = FileManager.default,
        shouldGenerateLinkPreviews: @escaping @MainActor () -> Bool = {
            #if ENABLE_LINK_PREVIEWS
                AppSettings.shared.generateLinkPreviews
            #else
                false
            #endif
        }
    ) {
        self.databaseLocation = databaseLocation
        self.shouldGenerateLinkPreviews = shouldGenerateLinkPreviews
        self.pasteboard = pasteboard
        pasteService = PasteService(pasteboard: pasteboard)
        self.workspace = workspace
        self.fileManager = fileManager
        pasteboardMonitor = PasteboardMonitor(
            pasteboard: pasteboard,
            workspace: workspace,
            filterConfiguration: {
                let settings = AppSettings.shared
                return PasteboardMonitor.FilterConfiguration(
                    isAppIgnored: { settings.isAppIgnored(bundleId: $0) },
                    ignoreConfidentialContent: settings.ignoreConfidentialContent,
                    ignoreTransientContent: settings.ignoreTransientContent
                )
            }
        ) { [weak self] detectedContent in
            self?.handleDetectedPasteboardContent(detectedContent)
        }
        pasteboardMonitor.onOversizedContent = { [weak self] _ in
            self?.reportOversizedClip()
        }
        startBootstrap()
    }

    /// When an oversized clip was last announced; a burst of huge copies
    /// should not produce a burst of identical toasts.
    private var lastOversizedNoticeAt: ContinuousClock.Instant?

    private func reportOversizedClip() {
        let now = ContinuousClock.now
        if let lastOversizedNoticeAt, now - lastOversizedNoticeAt < .seconds(30) { return }
        lastOversizedNoticeAt = now
        ErrorReporter.showNotification?(.passive(
            message: String(localized: "Copied item is too large to save"),
            iconSystemName: "exclamationmark.triangle.fill"
        ))
    }

    /// Current database size in bytes (cached, updated async)
    private(set) var databaseSizeBytes: Int64 = 0

    /// Refresh database size asynchronously
    func refreshDatabaseSize() {
        guard case let .ready(session, _) = state else { return }
        Task {
            let result = await session.repository.databaseSize()
            if case let .success(size) = result {
                self.databaseSizeBytes = size
            }
        }
    }

    // MARK: - Database Setup

    private func startBootstrap() {
        guard let dbPath = resolveDatabasePath() else { return }

        // Inspect the bootstrap plan synchronously so we can open the store
        // without an async hop when no rebuild is needed (the common case).
        let plan: StoreBootstrapPlan
        do {
            plan = try StoreOpener.inspect(path: dbPath)
        } catch {
            let dbError = ClipboardError.databaseInitFailed(underlying: error)
            ErrorReporter.reportCritical(dbError)
            state = .failed(dbError.localizedDescription)
            return
        }

        switch plan {
        case .ready:
            openSynchronously(dbPath: dbPath)

        case .rebuildIndex:
            openWithRebuild(dbPath: dbPath)
        }
    }

    /// Fast path: no rebuild needed — open store synchronously, just like the old code.
    private func openSynchronously(dbPath: String) {
        do {
            let session = try StoreOpener.open(
                path: dbPath,
                plan: .ready,
                repairStrategy: .rebuildImmediately
            )
            state = .ready(
                session: session,
                previewLoader: PreviewLoader(repository: session.repository)
            )
            scheduleLaunchMaintenance(session)
            #if ENABLE_ICLOUD_SYNC
                initializeSyncRuntime(with: session.store)
            #endif
        } catch {
            let dbError = ClipboardError.databaseInitFailed(underlying: error)
            ErrorReporter.reportCritical(dbError)
            state = .failed(dbError.localizedDescription)
        }
    }

    /// Slow path: rebuild index on a background thread.
    private func openWithRebuild(dbPath: String) {
        // A search submitted by the eagerly hosted panel must wait for
        // this specific open, including the index repair, to complete.
        let openingStore = DeferredStoreHandle()
        let rebuildTask = Task.detached(priority: .userInitiated) {
            try StoreOpener.open(
                path: dbPath,
                plan: .rebuildIndex,
                repairStrategy: .rebuildImmediately
            )
        }

        let completionTask = Task {
            do {
                let session = try await rebuildTask.value
                self.state = .ready(
                    session: session,
                    previewLoader: PreviewLoader(repository: session.repository)
                )
                openingStore.fulfill(session.store)
                self.scheduleLaunchMaintenance(session)
                #if ENABLE_ICLOUD_SYNC
                    self.initializeSyncRuntime(with: session.store)
                #endif
            } catch {
                let dbError = ClipboardError.databaseInitFailed(underlying: error)
                ErrorReporter.reportCritical(dbError)
                self.state = .failed(dbError.localizedDescription)
                openingStore.revoke()
            }
        }
        state = .rebuildingIndex(
            completion: completionTask,
            repository: ClipboardRepository(deferredStore: openingStore)
        )
    }

    private func resolveDatabasePath() -> String? {
        do {
            switch databaseLocation {
            case let .applicationSupport(filename):
                guard let appSupport = fileManager.urls(for: .applicationSupportDirectory, in: .userDomainMask).first else {
                    let error = ClipboardError.databaseInitFailed(underlying: NSError(domain: "ClipKitty", code: 1, userInfo: [NSLocalizedDescriptionKey: "Failed to locate application support directory"]))
                    ErrorReporter.reportCritical(error)
                    state = .failed(error.localizedDescription)
                    return nil
                }
                let appDir = appSupport.appendingPathComponent("ClipKitty", isDirectory: true)
                try fileManager.createDirectory(at: appDir, withIntermediateDirectories: true, attributes: nil)
                return appDir.appendingPathComponent(filename).path
            case let .explicit(url):
                try fileManager.createDirectory(
                    at: url.deletingLastPathComponent(),
                    withIntermediateDirectories: true,
                    attributes: nil
                )
                return url.path
            }
        } catch {
            let dbError = ClipboardError.databaseInitFailed(underlying: error)
            ErrorReporter.reportCritical(dbError)
            state = .failed(dbError.localizedDescription)
            return nil
        }
    }

    func awaitReady() async {
        guard case let .rebuildingIndex(task, _) = state else { return }
        await task.value
    }

    #if ENABLE_APP_SHORTCUTS
        func shortcutStoreAvailability() -> ClipKittyShortcutStoreAvailability {
            switch state {
            case let .ready(session, _):
                return .ready(session)
            case .initializing, .rebuildingIndex:
                return .unavailable("ClipKitty is still preparing its database.")
            case let .failed(reason):
                return .unavailable(reason)
            }
        }
    #endif

    // MARK: - Public API

    func resetForDisplay() {
        displayVersion += 1
    }

    func setPanelVisibility(_ isVisible: Bool) {
        guard isPanelVisible != isVisible else { return }
        isPanelVisible = isVisible
    }

    func startSearch(query: String, filter: ItemQueryFilter, presentation: ListPresentationProfile) -> ClipboardSearchOperation {
        let repository: ClipboardRepository
        switch state {
        case let .ready(session, _):
            repository = session.repository
        case let .rebuildingIndex(_, pending):
            repository = pending
        case .initializing, .failed:
            return MissingRepositorySearchOperation()
        }
        return repository.startSearch(query: query, filter: filter, presentation: presentation)
    }

    /// Fetch full ClipboardItem by ID
    func fetchItem(id: String) async -> ClipboardItem? {
        guard case let .ready(_, previewLoader) = state else { return nil }
        return await previewLoader.fetchItem(id: id)
    }

    func resolveMatchedExcerpts(requests: [MatchedExcerptRequest]) async -> [MatchedExcerptResolution] {
        guard case let .ready(session, _) = state else { return [] }
        return await session.repository.resolveMatchedExcerpts(requests: requests)
    }

    func loadPreviewPayload(itemId: String, query: String) async -> PreviewPayload? {
        guard case let .ready(session, _) = state else { return nil }
        return await session.repository.loadPreviewPayload(itemId: itemId, query: query)
    }

    func formatExcerpt(content: String, presentation: ListPresentationProfile) -> String {
        guard case let .ready(session, _) = state else { return String(content.prefix(200)) }
        return session.store.formatExcerpt(content: content, presentation: presentation)
    }

    #if ENABLE_LINK_PREVIEWS
        /// Fetch link metadata using LinkPresentation and persist to database
        /// Returns the updated item if successful
        func fetchLinkMetadata(url: String, itemId: String) async -> ClipboardItem? {
            guard shouldGenerateLinkPreviews(), case let .ready(_, previewLoader) = state else { return nil }
            let item = await previewLoader.refreshLinkMetadata(url: url, itemId: itemId)
            if item != nil {
                invalidateContent()
            }
            return item
        }
    #endif

    // MARK: - Refresh

    private func invalidateContent() {
        contentRevision += 1
    }

    // MARK: - Sync Engine

    #if ENABLE_ICLOUD_SYNC
        private func initializeSyncRuntime(with rustStore: ClipKittyRust.ClipboardStore) {
            let enabled: Bool
            switch syncRuntime {
            case let .waitingForBootstrap(pendingEnabled):
                enabled = pendingEnabled
            case .disabled, .enabled:
                enabled = false
            }

            syncRuntime = .disabled(store: rustStore)
            setSyncEnabled(enabled)
        }

        private func makeSyncEngine(rustStore: ClipKittyRust.ClipboardStore) -> SyncEngine {
            let engine = SyncEngine(store: rustStore)
            engine.onContentChanged = { [weak self] in
                Task { @MainActor in
                    self?.invalidateContent()
                }
            }
            return engine
        }

        private func disableSyncEngine(
            rustStore: ClipKittyRust.ClipboardStore,
            engine: SyncEngine
        ) {
            engine.stop()
            syncRuntime = .disabled(store: rustStore)
        }

        /// Toggle sync engine based on the syncEnabled setting.
        func setSyncEnabled(_ enabled: Bool) {
            switch syncRuntime {
            case .waitingForBootstrap:
                syncRuntime = .waitingForBootstrap(enabled: enabled)
            case let .disabled(rustStore):
                guard enabled else { return }
                let engine = makeSyncEngine(rustStore: rustStore)
                syncRuntime = .enabled(store: rustStore, engine: engine)
                engine.start()
            case let .enabled(rustStore, engine):
                guard !enabled else { return }
                disableSyncEngine(rustStore: rustStore, engine: engine)
            }
        }

        /// Stop the sync engine on teardown to cancel background tasks.
        nonisolated func stopSyncEngine() {
            Task { @MainActor in
                switch syncRuntime {
                case .waitingForBootstrap:
                    syncRuntime = .waitingForBootstrap(enabled: false)
                case .disabled:
                    break
                case let .enabled(rustStore, engine):
                    disableSyncEngine(rustStore: rustStore, engine: engine)
                }
            }
        }
    #endif

    // MARK: - Clipboard Monitoring

    func startMonitoring() {
        pasteboardMonitor.start()
    }

    func stopMonitoring() {
        pasteboardMonitor.stop()
    }

    private func handleDetectedPasteboardContent(_ detectedContent: DetectedPasteboardContent) {
        switch detectedContent {
        case let .text(text, sourceApp, sourceAppBundleId):
            saveTextItem(text: text, sourceApp: sourceApp, sourceAppBundleId: sourceAppBundleId)
        case let .image(data, isAnimated, sourceApp, sourceAppBundleId):
            saveImageItem(
                rawImageData: data,
                isAnimated: isAnimated,
                sourceApp: sourceApp,
                sourceAppBundleID: sourceAppBundleId
            )
        #if ENABLE_FILE_CLIPBOARD_ITEMS
            case let .files(urls, sourceApp, sourceAppBundleId):
                saveFileItems(urls: urls, sourceApp: sourceApp, sourceAppBundleID: sourceAppBundleId)
        #else
            case .files:
                break
        #endif
        }
    }

    private func saveTextItem(text: String, sourceApp: String?, sourceAppBundleId: String?) {
        guard case let .ready(session, _) = state else { return }

        Task {
            let result = await session.repository.saveText(
                text: text,
                sourceApp: sourceApp,
                sourceAppBundleId: sourceAppBundleId
            )

            switch result {
            case let .success(itemId):
                self.invalidateContent()
                #if ENABLE_LINK_PREVIEWS
                    if !itemId.isEmpty, URL(string: text) != nil, text.hasPrefix("http") {
                        _ = await self.fetchLinkMetadata(url: text, itemId: itemId)
                    }
                #endif

            case let .failure(error):
                ErrorReporter.report(error, showToast: false)
            }
        }
    }

    private func generateAndUpdateImageDescription(itemId: String, imageData: Data) async {
        guard case let .ready(session, _) = state else { return }
        let result = await ImageDescriptionUpdater(repository: session.repository)
            .update(itemId: itemId, imageData: imageData)

        switch result {
        case .success(false):
            return
        case .success(true):
            invalidateContent()
        case let .failure(error):
            ErrorReporter.report(error, showToast: false)
            return
        }
    }

    /// Save text that was edited in the preview pane.
    /// Update a text item's content in-place.
    func updateTextItem(itemId: String, text: String) async -> Result<Void, ClipboardError> {
        await performContentMutation(
            operation: "updateTextItem",
            unavailableMessage: "Repository not initialized"
        ) { repository in
            await repository.updateTextItem(itemId: itemId, text: text)
        }
    }

    private func performContentMutation(
        operation: String,
        unavailableMessage: String = "Database not available",
        _ mutation: (ClipboardRepository) async -> Result<Void, ClipboardError>
    ) async -> Result<Void, ClipboardError> {
        guard case let .ready(session, _) = state else {
            return .failure(.databaseOperationFailed(
                operation: operation,
                underlying: NSError(
                    domain: "ClipKitty",
                    code: 1,
                    userInfo: [NSLocalizedDescriptionKey: unavailableMessage]
                )
            ))
        }

        let result = await mutation(session.repository)
        if case .success = result {
            invalidateContent()
        }
        return result
    }

    private func saveImageItem(
        rawImageData: Data,
        isAnimated: Bool,
        sourceApp: String? = nil,
        sourceAppBundleID: String? = nil
    ) {
        let sourceApp = sourceApp ?? workspace.frontmostApplication?.localizedName
        let sourceAppBundleID = sourceAppBundleID ?? workspace.frontmostApplication?.bundleIdentifier
        let maxPixels = Int(AppSettings.shared.maxImageMegapixels * 1_000_000)
        let quality = AppSettings.shared.imageCompressionQuality

        guard case let .ready(session, _) = state else { return }
        Task {
            guard let processedImage = await ImageIngestService.process(
                rawImageData: rawImageData,
                isAnimated: isAnimated,
                quality: quality,
                maxPixels: maxPixels,
                thumbnailGenerator: { imageData in Self.generateThumbnail(imageData) },
                heicCompressor: { data, quality, maxPixels in
                    Self.compressToHEIC(data, quality: quality, maxPixels: maxPixels)
                },
                animatedHeicCompressor: { data, quality, maxPixels in
                    Self.compressToAnimatedHEIC(data, quality: quality, maxPixels: maxPixels)
                }
            ) else {
                ErrorReporter.report(ClipboardError.imageCompressionFailed, showToast: false)
                return
            }

            // Save to database
            let result = await session.repository.saveImage(
                imageData: processedImage.compressedData,
                thumbnail: processedImage.thumbnailData,
                sourceApp: sourceApp,
                sourceAppBundleId: sourceAppBundleID,
                isAnimated: processedImage.isAnimated
            )

            switch result {
            case let .success(itemId):
                self.invalidateContent()
                guard !itemId.isEmpty else { return }
                // Generate image description in background
                Task {
                    await self.generateAndUpdateImageDescription(itemId: itemId, imageData: processedImage.compressedData)
                }

            case let .failure(error):
                ErrorReporter.report(error, showToast: false)
            }
        }
    }

    /// Resize a CGImage to fit within maxWidth x maxHeight, preserving aspect ratio.
    private nonisolated static func resizeCGImage(_ cgImage: CGImage, maxWidth: Int, maxHeight: Int, quality: CGInterpolationQuality = .high) -> CGImage? {
        let width = cgImage.width
        let height = cgImage.height
        guard width > maxWidth || height > maxHeight else { return cgImage }

        let scale = min(Double(maxWidth) / Double(width), Double(maxHeight) / Double(height))
        let newWidth = max(1, Int(Double(width) * scale))
        let newHeight = max(1, Int(Double(height) * scale))

        guard let context = CGContext(
            data: nil, width: newWidth, height: newHeight,
            bitsPerComponent: 8, bytesPerRow: 0,
            space: CGColorSpaceCreateDeviceRGB(),
            bitmapInfo: CGImageAlphaInfo.premultipliedLast.rawValue
        ) else { return nil }

        context.interpolationQuality = quality
        context.draw(cgImage, in: CGRect(x: 0, y: 0, width: newWidth, height: newHeight))
        return context.makeImage()
    }

    /// Encode a CGImage to a specific format with the given quality.
    private nonisolated static func encodeCGImage(_ cgImage: CGImage, type: CFString, quality: CGFloat) -> Data? {
        let data = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(data as CFMutableData, type, 1, nil) else { return nil }
        CGImageDestinationAddImage(destination, cgImage, [kCGImageDestinationLossyCompressionQuality: quality] as CFDictionary)
        guard CGImageDestinationFinalize(destination) else { return nil }
        return data as Data
    }

    /// Compress image data to HEIC format, resizing to maxPixels if larger
    private nonisolated static func compressToHEIC(_ imageData: Data, quality: CGFloat, maxPixels: Int) -> Data? {
        guard let imageSource = CGImageSourceCreateWithData(imageData as CFData, nil),
              let cgImage = CGImageSourceCreateImageAtIndex(imageSource, 0, nil) else { return nil }

        let pixels = cgImage.width * cgImage.height
        let image: CGImage
        if pixels > maxPixels {
            let scale = sqrt(Double(maxPixels) / Double(pixels))
            let targetW = max(1, Int(Double(cgImage.width) * scale))
            let targetH = max(1, Int(Double(cgImage.height) * scale))
            guard let resized = resizeCGImage(cgImage, maxWidth: targetW, maxHeight: targetH) else { return nil }
            image = resized
        } else {
            image = cgImage
        }
        return encodeCGImage(image, type: "public.heic" as CFString, quality: quality)
    }

    /// Compress animated GIF to animated HEIC with frame reduction and duration cap
    /// Returns (heicData, isAnimated) - isAnimated is false if GIF had only 1 frame
    private nonisolated static func compressToAnimatedHEIC(_ gifData: Data, quality: CGFloat, maxPixels: Int) -> (Data, Bool)? {
        guard let imageSource = CGImageSourceCreateWithData(gifData as CFData, nil) else { return nil }

        let frameCount = CGImageSourceGetCount(imageSource)

        // Single frame - just compress as static HEIC
        if frameCount <= 1 {
            guard let staticData = compressToHEIC(gifData, quality: quality, maxPixels: maxPixels) else { return nil }
            return (staticData, false)
        }

        // Calculate total duration and frame delays
        var frameDelays: [Double] = []
        for i in 0 ..< frameCount {
            let delay = gifFrameDelay(source: imageSource, index: i)
            frameDelays.append(delay)
        }
        let totalDuration = frameDelays.reduce(0, +)

        // Determine which frames to keep based on caps
        let framesToKeep: [Int]
        let adjustedDelays: [Double]

        if totalDuration > maxAnimatedDuration || frameCount > maxAnimatedFrames {
            // Need to reduce frames - sample evenly
            let targetFrameCount = min(maxAnimatedFrames, Int(Double(frameCount) * (maxAnimatedDuration / totalDuration)))
            let actualTargetCount = max(2, targetFrameCount) // Keep at least 2 frames for animation

            var indices: [Int] = []
            let step = Double(frameCount - 1) / Double(actualTargetCount - 1)
            for i in 0 ..< actualTargetCount {
                indices.append(min(Int(Double(i) * step), frameCount - 1))
            }
            framesToKeep = indices

            // Adjust delays proportionally to maintain visual timing
            let durationScale = min(1.0, maxAnimatedDuration / totalDuration)
            adjustedDelays = framesToKeep.map { frameDelays[$0] * durationScale }
        } else {
            framesToKeep = Array(0 ..< frameCount)
            adjustedDelays = frameDelays
        }

        // Create animated HEIC
        let data = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(
            data as CFMutableData,
            "public.heics" as CFString, // HEIC sequence format
            framesToKeep.count,
            nil
        ) else { return nil }

        // Get first frame to determine scaling
        guard let firstCGImage = CGImageSourceCreateImageAtIndex(imageSource, 0, nil) else { return nil }
        let pixels = firstCGImage.width * firstCGImage.height
        let needsResize = pixels > maxPixels
        let scale = needsResize ? sqrt(Double(maxPixels) / Double(pixels)) : 1.0
        let targetW = needsResize ? max(1, Int(Double(firstCGImage.width) * scale)) : firstCGImage.width
        let targetH = needsResize ? max(1, Int(Double(firstCGImage.height) * scale)) : firstCGImage.height

        for (idx, frameIndex) in framesToKeep.enumerated() {
            // Check for task cancellation to allow early termination of expensive frame processing
            guard !Task.isCancelled else { return nil }

            guard let cgImage = CGImageSourceCreateImageAtIndex(imageSource, frameIndex, nil) else { continue }

            let finalImage: CGImage
            if needsResize {
                guard let resized = resizeCGImage(cgImage, maxWidth: targetW, maxHeight: targetH) else { continue }
                finalImage = resized
            } else {
                finalImage = cgImage
            }

            let frameProperties: [CFString: Any] = [
                kCGImagePropertyHEICSLoopCount: 0, // Loop forever
                kCGImagePropertyHEICSDelayTime: adjustedDelays[idx],
            ]

            CGImageDestinationAddImage(destination, finalImage, [
                kCGImageDestinationLossyCompressionQuality: quality,
                kCGImagePropertyHEICSDictionary: frameProperties,
            ] as CFDictionary)
        }

        guard CGImageDestinationFinalize(destination) else { return nil }
        return (data as Data, true)
    }

    /// Extract frame delay from GIF properties (default 0.1s if not specified)
    private nonisolated static func gifFrameDelay(source: CGImageSource, index: Int) -> Double {
        guard let properties = CGImageSourceCopyPropertiesAtIndex(source, index, nil) as? [CFString: Any],
              let gifProps = properties[kCGImagePropertyGIFDictionary] as? [CFString: Any]
        else {
            return 0.1
        }

        // Try unclamped delay first, then clamped
        if let delay = gifProps[kCGImagePropertyGIFUnclampedDelayTime] as? Double, delay > 0 {
            return delay
        }
        if let delay = gifProps[kCGImagePropertyGIFDelayTime] as? Double, delay > 0 {
            return delay
        }
        return 0.1
    }

    /// Generate a small JPEG thumbnail (max 64x64) for list display
    private nonisolated static func generateThumbnail(_ imageData: Data, maxSize: Int = 64) -> Data? {
        guard let imageSource = CGImageSourceCreateWithData(imageData as CFData, nil),
              let cgImage = CGImageSourceCreateImageAtIndex(imageSource, 0, nil) else { return nil }

        guard let resized = resizeCGImage(cgImage, maxWidth: maxSize, maxHeight: maxSize, quality: .medium) else { return nil }
        return encodeCGImage(resized, type: "public.jpeg" as CFString, quality: 0.6)
    }

    private nonisolated static func filePreviewCandidate(for url: URL, utiIdentifier: String) -> FilePreviewCandidate {
        let explicitType = UTType(utiIdentifier)
        let extensionType = UTType(filenameExtension: url.pathExtension)
        let candidates = [explicitType, extensionType].compactMap { $0 }

        if candidates.contains(where: { $0.conforms(to: .image) }) {
            return .image
        }

        if candidates.contains(where: { $0.conforms(to: .text) }) {
            return .text
        }

        if rawTextPreviewExtensions.contains(url.pathExtension.lowercased()) {
            return .text
        }

        return .unsupported
    }

    private nonisolated static func filePreviewSnapshot(
        for url: URL,
        utiIdentifier: String,
        fileSize: UInt64?,
        isDirectory: Bool
    ) -> FilePreviewSnapshot {
        guard !isDirectory else {
            return .unavailable(reason: .directory)
        }

        let didStartAccess = url.startAccessingSecurityScopedResource()
        defer {
            if didStartAccess {
                url.stopAccessingSecurityScopedResource()
            }
        }

        switch filePreviewCandidate(for: url, utiIdentifier: utiIdentifier) {
        case .text:
            guard fileSize.map({ $0 <= fileTextPreviewOriginalMaxBytes }) ?? true else {
                return .unavailable(reason: .tooLarge)
            }
            return textFilePreviewSnapshot(for: url)

        case .image:
            guard let fileSize, fileSize <= fileImagePreviewOriginalMaxBytes else {
                return .unavailable(reason: .tooLarge)
            }
            return imageFilePreviewSnapshot(for: url)

        case .unsupported:
            return .unavailable(reason: .unsupportedType)
        }
    }

    private nonisolated static func textFilePreviewSnapshot(for url: URL) -> FilePreviewSnapshot {
        guard let handle = try? FileHandle(forReadingFrom: url) else {
            return .unavailable(reason: .unreadable)
        }
        defer {
            try? handle.close()
        }

        let readLimit = fileTextPreviewMaxBytes + 1
        let data: Data
        do {
            data = try handle.read(upToCount: readLimit) ?? Data()
        } catch {
            return .unavailable(reason: .unreadable)
        }
        guard !data.isEmpty else {
            return .text(text: .complete(sample: ""))
        }

        let isTruncated = data.count > fileTextPreviewMaxBytes
        let sampleData = Data(data.prefix(fileTextPreviewMaxBytes))
        guard let sample = decodedTextSample(from: sampleData, allowTrailingTrim: isTruncated) else {
            return .unavailable(reason: .unreadable)
        }
        return .text(text: isTruncated ? .truncated(sample: sample) : .complete(sample: sample))
    }

    private nonisolated static func decodedTextSample(from data: Data, allowTrailingTrim: Bool) -> String? {
        let encodings: [String.Encoding] = [.utf8, .unicode, .utf16LittleEndian, .utf16BigEndian]
        for encoding in encodings {
            if let sample = String(data: data, encoding: encoding) {
                return sample
            }
        }

        guard allowTrailingTrim, data.count > 1 else { return nil }
        for trimCount in 1 ... min(4, data.count - 1) {
            let trimmed = Data(data.dropLast(trimCount))
            for encoding in encodings {
                if let sample = String(data: trimmed, encoding: encoding) {
                    return sample
                }
            }
        }
        return nil
    }

    private nonisolated static func imageFilePreviewSnapshot(for url: URL) -> FilePreviewSnapshot {
        guard let source = CGImageSourceCreateWithURL(url as CFURL, nil) else {
            return .unavailable(reason: .unreadable)
        }

        for dimension in filePreviewImageMaxDimensions {
            let options: [CFString: Any] = [
                kCGImageSourceCreateThumbnailFromImageAlways: true,
                kCGImageSourceCreateThumbnailWithTransform: true,
                kCGImageSourceThumbnailMaxPixelSize: dimension,
            ]
            guard let cgImage = CGImageSourceCreateThumbnailAtIndex(source, 0, options as CFDictionary) else {
                continue
            }

            for quality in filePreviewImageQualities {
                guard let previewData = encodeCGImage(cgImage, type: UTType.jpeg.identifier as CFString, quality: quality) else {
                    continue
                }
                guard previewData.count <= fileImagePreviewMaxBytes else {
                    continue
                }

                return .image(previewData: previewData)
            }
        }

        return .unavailable(reason: .tooLarge)
    }

    // MARK: - File Items

    #if ENABLE_FILE_CLIPBOARD_ITEMS
        private func saveFileItems(
            urls: [URL],
            sourceApp: String? = nil,
            sourceAppBundleID: String? = nil
        ) {
            let sourceApp = sourceApp ?? workspace.frontmostApplication?.localizedName
            let sourceAppBundleID = sourceAppBundleID ?? workspace.frontmostApplication?.bundleIdentifier

            guard case let .ready(session, _) = state else { return }
            Task {
                // Collect file metadata (CPU-bound, safe to run on any thread)
                var files: [NewFileInput] = []
                var capturedPreview = false

                for url in urls {
                    guard url.isFileURL else { continue }

                    let resourceValues = try? url.resourceValues(forKeys: [.isDirectoryKey, .fileSizeKey, .totalFileSizeKey])
                    let reportedFileSize = resourceValues?.fileSize ?? resourceValues?.totalFileSize

                    let isDirectory = resourceValues?.isDirectory == true
                    let uti: String
                    if isDirectory {
                        uti = "public.folder"
                    } else {
                        uti = UTType(filenameExtension: url.pathExtension)?.identifier ?? "public.item"
                    }

                    let snapshot: FilePreviewSnapshot
                    if capturedPreview {
                        snapshot = .unavailable(reason: .notCaptured)
                    } else {
                        snapshot = Self.filePreviewSnapshot(
                            for: url,
                            utiIdentifier: uti,
                            fileSize: reportedFileSize.map { UInt64($0) },
                            isDirectory: isDirectory
                        )
                        switch snapshot {
                        case .text:
                            capturedPreview = true
                        case .image:
                            capturedPreview = true
                        case .unavailable:
                            break
                        }
                    }

                    // NOTE: Bookmark data is always empty in sandboxed mode (App Store build).
                    // Security-scoped bookmarks require user-initiated file selection via NSOpenPanel.
                    // For clipboard monitoring, we use direct file paths which are accessible while the app is running.
                    files.append(NewFileInput(
                        path: url.path,
                        filename: url.lastPathComponent,
                        fileSize: UInt64(reportedFileSize ?? 0),
                        uti: uti,
                        bookmarkData: Data(),
                        preview: snapshot
                    ))
                }

                guard !files.isEmpty else { return }

                let result = await session.repository.saveFiles(
                    files: files,
                    sourceApp: sourceApp,
                    sourceAppBundleId: sourceAppBundleID
                )

                switch result {
                case .success:
                    self.invalidateContent()
                case let .failure(error):
                    ErrorReporter.report(error, showToast: false)
                }
            }
        }
    #endif

    // MARK: - Actions

    /// Writes the item to the pasteboard, returning whether the write succeeded.
    /// Image writes convert off the main thread and are awaited so callers can
    /// give honest feedback. Every write reports the pasteboard's own result:
    /// a failed write must not be announced as a paste.
    @discardableResult
    func paste(itemId: String, content: ClipboardContent) async -> Bool {
        // Handle images differently - convert off main thread
        if case let .image(data, _, isAnimated) = content {
            return await pasteImage(data: Data(data), isAnimated: isAnimated, itemId: itemId)
        }

        #if ENABLE_FILE_CLIPBOARD_ITEMS
            if case let .file(_, files) = content {
                return pasteFiles(files: files, itemId: itemId)
            }
        #endif

        let outcome = pasteService.writeText(content.textContent)
        pasteboardMonitor.acknowledgeLocalWrite(changeCount: outcome.changeCount)
        guard outcome.succeeded else { return false }

        Task { [weak self] in
            await self?.updateItemTimestamp(id: itemId)
        }
        return true
    }

    private func pasteImage(data: Data, isAnimated: Bool, itemId: String?) async -> Bool {
        if isAnimated {
            // Convert animated HEIC to GIF for pasting (CPU-intensive, use background)
            let gifData: Data? = await withCheckedContinuation { continuation in
                Task.detached(priority: .userInitiated) {
                    continuation.resume(returning: Self.convertAnimatedHEICToGIF(data))
                }
            }

            guard let gifData else {
                pasteboardMonitor.acknowledgeLocalWrite(changeCount: pasteboard.changeCount)
                return false
            }

            let fallback = NSImage(data: data)?.tiffRepresentation
            let outcome = pasteService.writeAnimatedImage(gifData: gifData, tiffFallback: fallback)
            pasteboardMonitor.acknowledgeLocalWrite(changeCount: outcome.changeCount)
            guard outcome.succeeded else { return false }
        } else {
            // Convert from stored format (HEIC) to TIFF off main thread
            let tiffData: Data? = await withCheckedContinuation { continuation in
                Task.detached(priority: .userInitiated) {
                    guard let image = NSImage(data: data),
                          let tiff = image.tiffRepresentation
                    else {
                        continuation.resume(returning: nil)
                        return
                    }
                    continuation.resume(returning: tiff)
                }
            }

            guard let tiffData else {
                pasteboardMonitor.acknowledgeLocalWrite(changeCount: pasteboard.changeCount)
                return false
            }

            let outcome = pasteService.writeStaticImage(tiffData)
            pasteboardMonitor.acknowledgeLocalWrite(changeCount: outcome.changeCount)
            guard outcome.succeeded else { return false }
        }

        if let itemId {
            await updateItemTimestamp(id: itemId)
        }
        return true
    }

    /// Convert animated HEIC (HEICS) to GIF format
    private nonisolated static func convertAnimatedHEICToGIF(_ heicData: Data) -> Data? {
        guard let imageSource = CGImageSourceCreateWithData(heicData as CFData, nil) else { return nil }

        let frameCount = CGImageSourceGetCount(imageSource)
        guard frameCount > 1 else { return nil }

        let gifData = NSMutableData()
        guard let destination = CGImageDestinationCreateWithData(
            gifData as CFMutableData,
            UTType.gif.identifier as CFString,
            frameCount,
            nil
        ) else { return nil }

        // Set GIF properties for looping
        let gifProperties: [CFString: Any] = [
            kCGImagePropertyGIFDictionary: [
                kCGImagePropertyGIFLoopCount: 0, // Loop forever
            ],
        ]
        CGImageDestinationSetProperties(destination, gifProperties as CFDictionary)

        // Copy each frame with its delay
        for i in 0 ..< frameCount {
            guard let cgImage = CGImageSourceCreateImageAtIndex(imageSource, i, nil) else { continue }

            // Get frame delay from HEICS properties
            var delay = 0.1
            if let properties = CGImageSourceCopyPropertiesAtIndex(imageSource, i, nil) as? [CFString: Any],
               let heicsProps = properties[kCGImagePropertyHEICSDictionary] as? [CFString: Any],
               let frameDelay = heicsProps[kCGImagePropertyHEICSDelayTime] as? Double
            {
                delay = frameDelay
            }

            let frameProperties: [CFString: Any] = [
                kCGImagePropertyGIFDictionary: [
                    kCGImagePropertyGIFDelayTime: delay,
                ],
            ]
            CGImageDestinationAddImage(destination, cgImage, frameProperties as CFDictionary)
        }

        guard CGImageDestinationFinalize(destination) else { return nil }
        return gifData as Data
    }

    #if ENABLE_FILE_CLIPBOARD_ITEMS
        private func pasteFiles(files: [FileEntry], itemId: String) -> Bool {
            // Resolve each file's bookmark to get current URL
            var resolvedURLs: [URL] = []
            for file in files {
                // Use stored path directly (no bookmark data in sandboxed mode)
                resolvedURLs.append(URL(fileURLWithPath: file.path))
            }

            guard !resolvedURLs.isEmpty else { return false }

            // Write to pasteboard with both modern and legacy types for broad compatibility.
            // Finder requires NSFilenamesPboardType for file paste; other apps use public.file-url.
            let outcome = pasteService.writeFiles(resolvedURLs)
            pasteboardMonitor.acknowledgeLocalWrite(changeCount: outcome.changeCount)
            guard outcome.succeeded else { return false }

            Task { [weak self] in
                await self?.updateItemTimestamp(id: itemId)
            }
            return true
        }
    #endif

    private func updateItemTimestamp(id: String) async {
        guard case let .ready(session, _) = state else { return }
        let result = await session.repository.updateTimestamp(itemId: id)

        // Log any errors but don't show toast (timestamp update is non-critical)
        if case let .failure(error) = result {
            ErrorReporter.report(error, showToast: false)
            return
        }
        invalidateContent()
    }

    func deleteItem(itemId: String) async -> Result<Void, ClipboardError> {
        await performContentMutation(operation: "deleteItem") { repository in
            await repository.delete(itemId: itemId)
        }
    }

    func addTag(itemId: String, tag: ItemTag) async -> Result<Void, ClipboardError> {
        await performContentMutation(operation: "addTag") { repository in
            await repository.addTag(itemId: itemId, tag: tag)
        }
    }

    func removeTag(itemId: String, tag: ItemTag) async -> Result<Void, ClipboardError> {
        await performContentMutation(operation: "removeTag") { repository in
            await repository.removeTag(itemId: itemId, tag: tag)
        }
    }

    func clear() {
        guard case let .ready(session, _) = state else { return }
        Task {
            let result = await session.repository.clear()
            if case let .failure(error) = result {
                ErrorReporter.report(error, showToast: true)
            } else {
                self.invalidateContent()
            }
        }
    }

    func clearAll() async -> Result<Void, ClipboardError> {
        await performContentMutation(operation: "clear") { repository in
            await repository.clear()
        }
    }

    // MARK: - Pruning

    private func scheduleLaunchMaintenance(_ session: StoreSession) {
        Task {
            await pruneToLimit()
            if case let .success(processed) = await session.repository.resumeIndexMaintenance(), processed > 0 {
                invalidateContent()
            }
        }
    }

    /// Prune the database to the configured size limit, then refresh the
    /// cached size so observing views update.
    func pruneToLimit() async {
        let maxSizeGB = AppSettings.shared.maxDatabaseSizeGB
        guard maxSizeGB > 0,
              case let .ready(session, _) = state
        else { return }

        if case let .failure(error) = await session.repository.pruneToSize(
            maxBytes: Utilities.bytes(fromGB: maxSizeGB)
        ) {
            ErrorReporter.report(error, showToast: false)
        }
        if case let .success(size) = await session.repository.databaseSize() {
            databaseSizeBytes = size
        }
    }
}
