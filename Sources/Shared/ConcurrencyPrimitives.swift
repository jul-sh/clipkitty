import Foundation
import os

/// Synchronous workers run on a dispatch queue, where Task.isCancelled does not
/// describe the caller. A worker can check for cancellation between expensive
/// steps or attach an interruptible operation (for example, a Vision request).
public final class WorkCancellation: Sendable {
    private typealias Handler = @Sendable () -> Void

    private enum State {
        case active([Handler])
        case cancelled
        case completed
    }

    private let state = OSAllocatedUnfairLock(initialState: State.active([]))

    fileprivate init() {}

    public func checkCancellation() throws {
        try state.withLock {
            if case .cancelled = $0 { throw CancellationError() }
        }
    }

    /// Returns true if registered. A cancellation racing registration runs
    /// the handler exactly once, even if the operation has only just started.
    @discardableResult
    public func onCancel(_ handler: @escaping @Sendable () -> Void) -> Bool {
        let previous = state.withLock { state in
            let previous = state
            if case let .active(handlers) = state {
                state = .active(handlers + [handler])
            }
            return previous
        }
        switch previous {
        case .active: return true
        case .completed: return false
        case .cancelled:
            handler()
            return false
        }
    }

    /// Exactly one of cancellation and completion takes the handlers.
    /// Release captures and call out only after leaving the lock.
    private func transition(to terminal: State) -> [Handler]? {
        state.withLock { state in
            guard case let .active(handlers) = state else { return nil }
            state = terminal
            return handlers
        }
    }

    fileprivate func cancel() {
        transition(to: .cancelled)?.reversed().forEach { $0() }
    }

    fileprivate func complete() -> Bool {
        transition(to: .completed) != nil
    }
}

/// Install the waiter before starting work so a synchronous completion needs
/// no buffered result. Neither terminal state retains a result or a waiter.
private func withCancellableWork<Value: Sendable>(
    timeout: TimeInterval? = nil,
    start: (WorkCancellation, @escaping @Sendable (Value?) -> Void) -> Void
) async -> Value? {
    let cancellation = WorkCancellation()
    let timer = timeout.map { interval in
        let item = DispatchWorkItem { [weak cancellation] in cancellation?.cancel() }
        DispatchQueue.global(qos: .utility).asyncAfter(deadline: .now() + max(0, interval), execute: item)
        return item
    }
    defer { timer?.cancel() }

    return await withTaskCancellationHandler {
        await withCheckedContinuation { continuation in
            guard cancellation.onCancel({ continuation.resume(returning: nil) }) else { return }
            start(cancellation) { value in
                if cancellation.complete() {
                    continuation.resume(returning: value)
                }
            }
        }
    } onCancel: {
        cancellation.cancel()
    }
}

/// Bridge NSItemProvider-style APIs, including callbacks fired before the
/// provider returns its Progress and callbacks delivered after cancellation.
public func withCancellableProgress<Value: Sendable>(
    _ start: (@escaping @Sendable (Value?) -> Void) -> Progress?
) async -> Value? {
    await withCancellableWork { cancellation, finish in
        if let progress = start(finish) {
            cancellation.onCancel { progress.cancel() }
        }
    }
}

/// FIFO admission for synchronous work that may outlive its caller. A running
/// worker keeps its slot until it really returns, even after a timeout.
public final class BoundedWorkQueue: Sendable {
    public struct Snapshot: Sendable {
        public let activeCount: Int
        public let pendingCount: Int
        public let maximumObservedActiveCount: Int
    }

    private struct Entry {
        let id = UUID()
        let work: @Sendable () -> Void
    }

    private struct State {
        var activeCount = 0
        var maximumObservedActiveCount = 0
        var pending: [Entry] = []
    }

    private let state = OSAllocatedUnfairLock(initialState: State())
    private let queue: DispatchQueue
    private let maxConcurrent: Int

    public init(label: String, maxConcurrent: Int, qos: DispatchQoS = .utility) {
        precondition(maxConcurrent > 0)
        queue = DispatchQueue(label: label, qos: qos, attributes: .concurrent)
        self.maxConcurrent = maxConcurrent
    }

    /// Best-effort decoding and provider work returns nil on failure, timeout
    /// or cancellation. The deadline includes waiting for a slot so a stuck
    /// codec cannot leave queued callers waiting indefinitely.
    public func run<Value: Sendable>(
        timeout: TimeInterval? = nil,
        _ work: @escaping @Sendable (WorkCancellation) throws -> Value?
    ) async -> Value? {
        await withCancellableWork(timeout: timeout) { cancellation, finish in
            let entry = Entry {
                let value = try? autoreleasepool {
                    try cancellation.checkCancellation()
                    return try work(cancellation)
                }
                finish(value)
            }
            let startNow = state.withLock { state in
                guard state.activeCount < maxConcurrent else {
                    state.pending.append(entry)
                    return false
                }
                state.activeCount += 1
                state.maximumObservedActiveCount = max(state.maximumObservedActiveCount, state.activeCount)
                return true
            }
            if startNow {
                start(entry)
            } else {
                cancellation.onCancel { [weak self, id = entry.id] in
                    self?.removePending(id)
                }
            }
        }
    }

    public func snapshot() -> Snapshot {
        state.withLock { state in
            Snapshot(
                activeCount: state.activeCount,
                pendingCount: state.pending.count,
                maximumObservedActiveCount: state.maximumObservedActiveCount
            )
        }
    }

    private func removePending(_ id: UUID) {
        _ = state.withLock { state -> Entry? in
            guard let index = state.pending.firstIndex(where: { $0.id == id }) else { return nil }
            return state.pending.remove(at: index)
        }
    }

    private func start(_ entry: Entry) {
        queue.async { [self] in
            entry.work()
            let next = state.withLock { state -> Entry? in
                if !state.pending.isEmpty { return state.pending.removeFirst() }
                state.activeCount -= 1
                return nil
            }
            if let next { start(next) }
        }
    }
}
