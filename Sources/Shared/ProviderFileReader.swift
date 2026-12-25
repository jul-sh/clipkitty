import Foundation

/// Only an unavailable representation permits falling back to the provider's
/// unbounded data API. Failed and oversized files must never take that path.
public enum ProviderFileReader {
    public enum Outcome: Sendable {
        case content(Data)
        case unavailable
        case oversized
        case failed
    }

    private enum OpenResult {
        case opened(FileHandle)
        case unavailable
        case failed
    }

    private static let workers = BoundedWorkQueue(label: "com.clipkitty.provider-file", maxConcurrent: 2)

    public static func load(
        from provider: NSItemProvider,
        typeIdentifier: String,
        maximumByteCount: Int
    ) async -> Outcome {
        guard maximumByteCount >= 0 else { return .oversized }
        guard provider.hasRepresentationConforming(
            toTypeIdentifier: typeIdentifier,
            fileOptions: []
        ) else { return .unavailable }

        let result: OpenResult? = await withCancellableProgress { finish in
            provider.loadFileRepresentation(forTypeIdentifier: typeIdentifier) { url, error in
                // The provider owns the URL only until this callback returns.
                // Open here so reading can be scheduled on the bounded queue.
                if let url {
                    guard let handle = try? FileHandle(forReadingFrom: url) else { return finish(.failed) }
                    finish(.opened(handle))
                } else {
                    let nsError = error as NSError?
                    // NSItemProviderUnavailableCoercionError has no Swift case.
                    let unavailable = nsError?.domain == NSItemProvider.errorDomain && nsError?.code == -1200
                    finish(unavailable ? .unavailable : .failed)
                }
            }
        }

        switch result {
        case .unavailable: return .unavailable
        case .failed, nil: return .failed
        case let .opened(handle):
            return await workers.run { cancellation in
                defer { try? handle.close() }
                guard try handle.seekToEnd() <= UInt64(maximumByteCount) else { return .oversized }
                try handle.seek(toOffset: 0)
                try cancellation.checkCancellation()
                // A provider can grow the file after the size check.
                let limit = maximumByteCount == Int.max ? Int.max : maximumByteCount + 1
                let data = try handle.read(upToCount: limit) ?? Data()
                return data.count <= maximumByteCount ? .content(data) : .oversized
            } ?? .failed
        }
    }
}
