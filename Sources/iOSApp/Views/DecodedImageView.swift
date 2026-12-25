import ClipKittyCore
import Foundation
import ImageIO
import SwiftUI
import UIKit
import UniformTypeIdentifiers

struct DisplayImageDecodePolicy: Equatable {
    static let standard = DisplayImageDecodePolicy(
        maximumSourceByteCount: iOSTransferLimits.maximumImageByteCount,
        maximumSourcePixelDimension: 32768,
        maximumSourcePixelCount: 64 * 1024 * 1024,
        maximumDecodedPixelDimension: 4096,
        maximumDecodedPixelCount: 8 * 1024 * 1024,
        maximumDecodedByteCount: 32 * 1024 * 1024,
        maximumAnimatedFrameCount: 500
    )

    let maximumSourceByteCount: Int
    let maximumSourcePixelDimension: UInt64
    let maximumSourcePixelCount: UInt64
    let maximumDecodedPixelDimension: UInt64
    let maximumDecodedPixelCount: UInt64
    let maximumDecodedByteCount: Int
    let maximumAnimatedFrameCount: Int
}

enum DisplayImageDecodeKind: Equatable {
    case staticDownsampled
    case animatedLegacy
}

struct DisplayImageDecodeResult: @unchecked Sendable {
    let image: UIImage
    let decodedByteCost: Int
    let kind: DisplayImageDecodeKind
}

/// Parses source geometry without allocating the full raster, then asks
/// ImageIO for a bounded display-ready thumbnail. Animated sources deliberately
/// retain the pre-existing UIKit path: downsampling them to a `CGImage` would
/// silently flatten the animation. They are accepted only when every frame and
/// their aggregate estimated raster fit the display policy.
enum DisplayImageDecoder {
    private struct PixelSize {
        let width: UInt64
        let height: UInt64

        var pixelCount: UInt64? {
            guard height > 0, width <= UInt64.max / height else { return nil }
            return width * height
        }
    }

    nonisolated static func decode(
        _ data: Data,
        policy: DisplayImageDecodePolicy = .standard
    ) -> DisplayImageDecodeResult? {
        guard !data.isEmpty,
              data.count <= policy.maximumSourceByteCount,
              policy.maximumSourcePixelDimension > 0,
              policy.maximumSourcePixelCount > 0,
              policy.maximumDecodedPixelDimension > 0,
              policy.maximumDecodedPixelCount > 0,
              policy.maximumDecodedByteCount > 0,
              policy.maximumAnimatedFrameCount > 0
        else { return nil }

        return autoreleasepool {
            let sourceOptions: [CFString: Any] = [
                kCGImageSourceShouldCache: false,
            ]
            guard let source = CGImageSourceCreateWithData(
                data as CFData,
                sourceOptions as CFDictionary
            ),
                CGImageSourceGetCount(source) > 0,
                let typeIdentifier = CGImageSourceGetType(source) as String?,
                UTType(typeIdentifier)?.conforms(to: .image) == true
            else { return nil }

            if CGImageSourceGetCount(source) > 1 {
                return decodeAnimated(
                    data,
                    source: source,
                    sourceOptions: sourceOptions,
                    policy: policy
                )
            }
            return decodeStatic(
                source,
                sourceOptions: sourceOptions,
                policy: policy
            )
        }
    }

    nonisolated static func thumbnailMaxPixelSize(
        sourceWidth: UInt64,
        sourceHeight: UInt64,
        policy: DisplayImageDecodePolicy
    ) -> Int? {
        guard sourceWidth > 0,
              sourceHeight > 0,
              let sourcePixelCount = pixelCount(width: sourceWidth, height: sourceHeight),
              sourceWidth <= policy.maximumSourcePixelDimension,
              sourceHeight <= policy.maximumSourcePixelDimension,
              sourcePixelCount <= policy.maximumSourcePixelCount,
              policy.maximumDecodedPixelDimension > 0,
              policy.maximumDecodedPixelCount > 0
        else { return nil }

        let longestSide = max(sourceWidth, sourceHeight)
        let dimensionScale = min(
            1,
            Double(policy.maximumDecodedPixelDimension) / Double(longestSide)
        )
        let pixelScale = min(
            1,
            (Double(policy.maximumDecodedPixelCount) / Double(sourcePixelCount)).squareRoot()
        )
        let target = floor(Double(longestSide) * min(dimensionScale, pixelScale))
        guard target.isFinite, target >= 1, target <= Double(Int.max) else { return nil }
        return Int(target)
    }

    nonisolated static func decodedByteCost(bytesPerRow: Int, height: Int) -> Int? {
        guard bytesPerRow > 0, height > 0 else { return nil }
        let (cost, overflow) = bytesPerRow.multipliedReportingOverflow(by: height)
        guard !overflow, cost > 0 else { return nil }
        return cost
    }

    nonisolated static func decodedByteCost(for image: UIImage) -> Int? {
        let frames = image.images ?? [image]
        var total = 0
        for frame in frames {
            guard let cgImage = frame.cgImage,
                  let frameCost = decodedByteCost(
                      bytesPerRow: cgImage.bytesPerRow,
                      height: cgImage.height
                  )
            else { return nil }
            let (newTotal, overflow) = total.addingReportingOverflow(frameCost)
            guard !overflow else { return nil }
            total = newTotal
        }
        return total > 0 ? total : nil
    }

    private nonisolated static func decodeStatic(
        _ source: CGImageSource,
        sourceOptions: [CFString: Any],
        policy: DisplayImageDecodePolicy
    ) -> DisplayImageDecodeResult? {
        guard let sourceSize = pixelSize(
            source: source,
            index: 0,
            sourceOptions: sourceOptions
        ),
            let targetSize = thumbnailMaxPixelSize(
                sourceWidth: sourceSize.width,
                sourceHeight: sourceSize.height,
                policy: policy
            )
        else { return nil }

        var maxPixelSize = targetSize
        while true {
            let thumbnailOptions: [CFString: Any] = [
                kCGImageSourceCreateThumbnailFromImageAlways: true,
                kCGImageSourceCreateThumbnailWithTransform: true,
                kCGImageSourceThumbnailMaxPixelSize: maxPixelSize,
                kCGImageSourceShouldAllowFloat: false,
                kCGImageSourceShouldCacheImmediately: true,
            ]
            guard let cgImage = CGImageSourceCreateThumbnailAtIndex(source, 0, thumbnailOptions as CFDictionary),
                  let pixelCount = pixelCount(width: UInt64(cgImage.width), height: UInt64(cgImage.height)),
                  let byteCost = decodedByteCost(bytesPerRow: cgImage.bytesPerRow, height: cgImage.height)
            else { return nil }

            let scale = min(
                Double(policy.maximumDecodedPixelDimension) / Double(max(cgImage.width, cgImage.height)),
                (Double(policy.maximumDecodedPixelCount) / Double(pixelCount)).squareRoot(),
                (Double(policy.maximumDecodedByteCount) / Double(byteCost)).squareRoot()
            )
            if scale >= 1 {
                return DisplayImageDecodeResult(
                    image: UIImage(cgImage: cgImage),
                    decodedByteCost: byteCost,
                    kind: .staticDownsampled
                )
            }

            // ImageIO pads raster rows. A thumbnail can meet the pixel limit
            // and still exceed the byte budget, especially for portrait images.
            guard maxPixelSize > 1 else { return nil }
            maxPixelSize = max(1, Int(Double(maxPixelSize) * scale * 0.95))
        }
    }

    private nonisolated static func decodeAnimated(
        _ data: Data,
        source: CGImageSource,
        sourceOptions: [CFString: Any],
        policy: DisplayImageDecodePolicy
    ) -> DisplayImageDecodeResult? {
        let frameCount = CGImageSourceGetCount(source)
        guard frameCount <= policy.maximumAnimatedFrameCount else { return nil }
        let maximumEstimatedPixels = UInt64(policy.maximumDecodedByteCount / 4)
        var estimatedTotalPixels: UInt64 = 0
        for index in 0 ..< frameCount {
            guard let size = pixelSize(
                source: source,
                index: index,
                sourceOptions: sourceOptions
            ),
                let framePixelCount = size.pixelCount,
                size.width <= policy.maximumSourcePixelDimension,
                size.height <= policy.maximumSourcePixelDimension,
                framePixelCount <= policy.maximumSourcePixelCount,
                size.width <= policy.maximumDecodedPixelDimension,
                size.height <= policy.maximumDecodedPixelDimension,
                framePixelCount <= policy.maximumDecodedPixelCount,
                estimatedTotalPixels <= maximumEstimatedPixels,
                framePixelCount <= maximumEstimatedPixels - estimatedTotalPixels
            else { return nil }
            estimatedTotalPixels += framePixelCount
        }

        // Keep this byte-for-byte equivalent to the former display decode for
        // accepted animated sources. ImageIO thumbnail creation would return a
        // single frame and change visible behavior.
        guard let image = UIImage(data: data) else { return nil }
        let prepared = image.preparingForDisplay() ?? image
        guard let decodedByteCost = decodedByteCost(for: prepared),
              decodedByteCost <= policy.maximumDecodedByteCount
        else { return nil }
        return DisplayImageDecodeResult(
            image: prepared,
            decodedByteCost: decodedByteCost,
            kind: .animatedLegacy
        )
    }

    private nonisolated static func pixelSize(
        source: CGImageSource,
        index: Int,
        sourceOptions: [CFString: Any]
    ) -> PixelSize? {
        guard let properties = CGImageSourceCopyPropertiesAtIndex(
            source,
            index,
            sourceOptions as CFDictionary
        ) as? [CFString: Any],
            let width = pixelDimension(properties[kCGImagePropertyPixelWidth]),
            let height = pixelDimension(properties[kCGImagePropertyPixelHeight])
        else { return nil }
        return PixelSize(width: width, height: height)
    }

    private nonisolated static func pixelDimension(_ value: Any?) -> UInt64? {
        guard let number = value as? NSNumber else { return nil }
        let dimension = number.doubleValue
        guard dimension.isFinite,
              dimension > 0,
              dimension.rounded(.towardZero) == dimension,
              dimension < Double(UInt64.max)
        else { return nil }
        return UInt64(dimension)
    }

    private nonisolated static func pixelCount(width: UInt64, height: UInt64) -> UInt64? {
        guard width > 0, height > 0, width <= UInt64.max / height else { return nil }
        return width * height
    }
}

enum DisplayImageDecodeCoordinator {
    static let processWideLimiter = BoundedWorkQueue(
        label: "com.clipkitty.display-image-decode",
        maxConcurrent: 2
    )

    nonisolated static func decode(
        _ data: Data,
        policy: DisplayImageDecodePolicy = .standard,
        timeout: TimeInterval = 60,
        limiter: BoundedWorkQueue = processWideLimiter
    ) async -> DisplayImageDecodeResult? {
        await run(timeout: timeout, limiter: limiter) {
            DisplayImageDecoder.decode(data, policy: policy)
        }
    }

    /// Internal injection point keeps cancellation/late-result behavior
    /// directly testable without constructing a deliberately wedged codec.
    nonisolated static func run(
        timeout: TimeInterval,
        limiter: BoundedWorkQueue,
        work: @escaping @Sendable () -> DisplayImageDecodeResult?
    ) async -> DisplayImageDecodeResult? {
        await limiter.run(timeout: timeout) { _ in work() }
    }
}

private enum DecodedImageCache {
    private static let cache: NSCache<NSString, UIImage> = {
        let cache = NSCache<NSString, UIImage>()
        cache.countLimit = 64
        cache.totalCostLimit = 32 * 1024 * 1024
        return cache
    }()

    static func key(namespace: String, itemId: String, data: Data) -> String {
        var hasher = Hasher()
        hasher.combine(namespace)
        hasher.combine(itemId)
        hasher.combine(data.count)
        data.withUnsafeBytes { rawBuffer in
            let bytes = rawBuffer.bindMemory(to: UInt8.self)
            for byte in bytes.prefix(16) {
                hasher.combine(byte)
            }
            if bytes.count > 16 {
                for byte in bytes.suffix(16) {
                    hasher.combine(byte)
                }
            }
        }
        return "\(namespace)-\(itemId)-\(data.count)-\(hasher.finalize())"
    }

    static func image(forKey key: String) -> UIImage? {
        cache.object(forKey: key as NSString)
    }

    static func setImage(_ image: UIImage, forKey key: String, cost: Int) {
        cache.setObject(image, forKey: key as NSString, cost: cost)
    }
}

/// Counts image cards currently rendering their placeholder, aggregated by
/// the feed into its load-state accessibility identifier.
///
/// This closes a gap `ImageLoadActivity` cannot: the gauge only turns busy
/// once a card's `.task` runs, which is at least one frame after the card
/// first draws its placeholder. When a filter's rows land while the gauge is
/// already settled, that frame reads "settled" with placeholders on screen —
/// exactly the frame a marketing capture must not take (an App Store iPhone
/// screenshot shipped a placeholder whale card this way). A preference is
/// computed in the same render pass that draws the placeholder, so the feed
/// flips back to "loading" as soon as SwiftUI processes the pass.
struct PendingImagePlaceholderCount: PreferenceKey {
    static let defaultValue = 0

    static func reduce(value: inout Int, nextValue: () -> Int) {
        value += nextValue()
    }
}

enum ImagePlaceholderPhase {
    case loading
    case unavailable
}

struct DecodedImageView<Placeholder: View>: View {
    private enum DecodeState {
        case pending
        case loaded(itemId: String, image: UIImage)
        case unavailable(cacheKey: String)
    }

    let namespace: String
    let itemId: String
    let data: Data
    let fallbackData: Data?
    let contentMode: ContentMode
    let placeholder: (ImagePlaceholderPhase) -> Placeholder

    @State private var decodeState = DecodeState.pending

    private var cacheKey: String {
        DecodedImageCache.key(namespace: namespace, itemId: itemId, data: data)
    }

    init(
        namespace: String,
        itemId: String,
        data: Data,
        fallbackData: Data? = nil,
        contentMode: ContentMode = .fit,
        @ViewBuilder placeholder: @escaping (ImagePlaceholderPhase) -> Placeholder
    ) {
        self.namespace = namespace
        self.itemId = itemId
        self.data = data
        self.fallbackData = fallbackData
        self.contentMode = contentMode
        self.placeholder = placeholder
    }

    var body: some View {
        Group {
            if let image = DecodedImageCache.image(forKey: cacheKey) {
                display(image)
            } else {
                switch decodeState {
                case let .loaded(loadedId, image) where loadedId == itemId:
                    // Keep the thumbnail visible while the larger preview decodes.
                    display(image)
                case let .unavailable(failedKey) where failedKey == cacheKey:
                    placeholder(.unavailable)
                case .pending, .loaded, .unavailable:
                    placeholder(.loading)
                        .preference(key: PendingImagePlaceholderCount.self, value: 1)
                }
            }
        }
        .task(id: cacheKey) {
            await decodeImage(cacheKey: cacheKey, data: data)
        }
    }

    private func display(_ image: UIImage) -> some View {
        Image(uiImage: image)
            .resizable()
            .aspectRatio(image.size, contentMode: contentMode)
    }

    @MainActor
    private func decodeImage(cacheKey: String, data: Data) async {
        if let cachedImage = DecodedImageCache.image(forKey: cacheKey) {
            decodeState = .loaded(itemId: itemId, image: cachedImage)
            return
        }

        ImageLoadActivity.shared.begin()
        defer { ImageLoadActivity.shared.end() }

        let result = await DisplayImageDecodeCoordinator.decode(data)
        guard !Task.isCancelled else { return }
        if let result {
            DecodedImageCache.setImage(result.image, forKey: cacheKey, cost: result.decodedByteCost)
            decodeState = .loaded(itemId: itemId, image: result.image)
            return
        }

        if case let .loaded(loadedId, _) = decodeState, loadedId == itemId { return }
        if let fallbackData {
            let fallback = await DisplayImageDecodeCoordinator.decode(fallbackData)
            guard !Task.isCancelled else { return }
            if let fallback {
                decodeState = .loaded(itemId: itemId, image: fallback.image)
                return
            }
        }
        decodeState = .unavailable(cacheKey: cacheKey)
    }
}
