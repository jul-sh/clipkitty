import ClipKittyCore
import Foundation
import ImageIO
@preconcurrency import Vision

public enum ImageDescriptionGenerator {
    /// Vision performs its own model-specific scaling, so decoding more than
    /// this only increases peak memory. A 2,048-square RGBA input is bounded to
    /// roughly 16 MiB instead of trusting potentially enormous source pixels.
    static let maximumVisionPixelDimension = 2048

    struct VisionInput: @unchecked Sendable {
        let image: CGImage
        let orientation: CGImagePropertyOrientation
    }

    private static let worker = BoundedWorkQueue(
        label: "com.clipkitty.image-description.actual-work",
        maxConcurrent: 1
    )

    public struct Configuration: Sendable {
        /// Minimum confidence to accept a label (0.0 - 1.0).
        public var minConfidence: Float = 0.35

        /// Maximum number of classification labels to include.
        public var maxLabelCount: Int = 100

        /// Maximum number of characters for the recognized text before truncating.
        public var maxTextLength: Int = 50000

        public init(
            minConfidence: Float = 0.35,
            maxLabelCount: Int = 100,
            maxTextLength: Int = 50000
        ) {
            self.minConfidence = minConfidence
            self.maxLabelCount = maxLabelCount
            self.maxTextLength = maxTextLength
        }
    }

    public static func generateDescription(from imageData: Data, config: Configuration = .init()) async -> String? {
        guard !Task.isCancelled else { return nil }
        guard let input = await decodeVisionInput(using: { cancellation in
            try makeVisionInput(from: imageData, checkCancellation: cancellation.checkCancellation)
        }) else { return nil }
        guard !Task.isCancelled else { return nil }

        return await processImage(
            input.image,
            orientation: input.orientation,
            config: config
        )
    }

    /// Runs a synchronous ImageIO decode away from the caller's executor. The
    /// closure is injectable so cancellation and executor behavior can be
    /// regression-tested without relying on device-specific decode timing.
    nonisolated static func decodeVisionInput(
        using decode: @escaping @Sendable (WorkCancellation) throws -> VisionInput?
    ) async -> VisionInput? {
        let input = await worker.run(decode)
        guard !Task.isCancelled else { return nil }
        return input
    }

    /// Builds a bounded first-frame decode for Vision. ImageIO's thumbnail path
    /// downsamples during decode, unlike `CGImageSourceCreateImageAtIndex`, which
    /// can allocate the source's full decompressed pixel dimensions even when
    /// the encoded payload itself is small.
    nonisolated static func makeVisionInput(
        from imageData: Data,
        maximumPixelDimension: Int = maximumVisionPixelDimension,
        checkCancellation: () throws -> Void = Task.checkCancellation
    ) throws -> VisionInput? {
        try checkCancellation()
        guard maximumPixelDimension > 0 else { return nil }
        let sourceOptions: [CFString: Any] = [
            kCGImageSourceShouldCache: false,
        ]
        guard let source = CGImageSourceCreateWithData(
            imageData as CFData,
            sourceOptions as CFDictionary
        ) else { return nil }
        try checkCancellation()

        let orientation = CGImagePropertyOrientation(source: source)
        let thumbnailOptions: [CFString: Any] = [
            kCGImageSourceCreateThumbnailFromImageAlways: true,
            kCGImageSourceThumbnailMaxPixelSize: maximumPixelDimension,
            kCGImageSourceShouldCacheImmediately: true,
        ]
        guard let image = CGImageSourceCreateThumbnailAtIndex(
            source,
            0,
            thumbnailOptions as CFDictionary
        ) else { return nil }
        try checkCancellation()

        return VisionInput(image: image, orientation: orientation)
    }

    private static func processImage(
        _ image: CGImage,
        orientation: CGImagePropertyOrientation,
        config: Configuration
    ) async -> String? {
        let description: String? = await worker.run { cancellation in
            let labelRequest = VNClassifyImageRequest()
            let textRequest = VNRecognizeTextRequest()
            textRequest.recognitionLevel = .accurate
            textRequest.usesLanguageCorrection = true
            let requests: [VNRequest] = [labelRequest, textRequest]
            guard cancellation.onCancel({ requests.forEach { $0.cancel() } }) else { return nil }

            let handler = VNImageRequestHandler(
                cgImage: image,
                orientation: orientation,
                options: [:]
            )

            try handler.perform(requests)
            try cancellation.checkCancellation()

            let labels = (labelRequest.results ?? [])
                .filter { $0.confidence >= config.minConfidence }
                .map { $0.identifier }
                .prefix(config.maxLabelCount)
            let strings = (textRequest.results ?? [])
                .compactMap { $0.topCandidates(1).first?.string }
                .map { $0.trimmingCharacters(in: .whitespacesAndNewlines) }
                .filter { !$0.isEmpty }
            let text = strings.isEmpty ? nil : strings.joined(separator: " ")
            return formatOutput(labels: Array(labels), text: text, config: config)
        }
        guard !Task.isCancelled else { return nil }
        return description
    }

    private static func formatOutput(labels: [String], text: String?, config: Configuration) -> String {
        var parts: [String] = []

        // Format Labels
        if !labels.isEmpty {
            let list = labels.formatted(.list(type: .and, width: .standard))
            parts.append(list)
        }

        // Format Text with Truncation
        if let text, !text.isEmpty {
            let truncated: String
            if text.count > config.maxTextLength {
                truncated = "\(text.prefix(config.maxTextLength))…"
            } else {
                truncated = text
            }
            parts.append(truncated)
        }

        return parts.joined(separator: ". ")
    }
}

// MARK: - Helpers

public extension CGImagePropertyOrientation {
    init(source: CGImageSource) {
        let properties = CGImageSourceCopyPropertiesAtIndex(source, 0, nil) as? [CFString: Any]
        if let rawValue = properties?[kCGImagePropertyOrientation] as? UInt32,
           let orientation = CGImagePropertyOrientation(rawValue: rawValue)
        {
            self = orientation
        } else {
            self = .up
        }
    }
}
