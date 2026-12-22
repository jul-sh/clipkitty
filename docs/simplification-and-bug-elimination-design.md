# ClipKitty: Bug-Category Elimination & Simplification Design

**Baseline:** `main` at `969eab4f` (2026-12-21) · **History reviewed:** last 300 commits (`c7f9857d`, 2026-04-30 → `969eab4f`, 2026-12-21) · **Working tree:** untouched (design only).  
**Companion catalog:** [latent-bugs-catalog.md](latent-bugs-catalog.md) indexes every verified latent bug (`R*`, `S*`, `I*`, `M*`, `T*`) referenced below.

---

## 1. Executive Summary

ClipKitty's core domain models are already moving in the right direction—`BrowserSession.swift` uses sum types, `purr`'s `StoreAdmission` has an explicit lifecycle, and recent commits like `969eab4f` favor exhaustive `switch`es over boolean bags. Most of the repository's recurring bugs and excess lines come from **four structural roots**, largely introduced during two rapid hardening commits (`bf1505a8` +2,300/−704 and `fbacf175` +14,628/−709) and subsequent partial feature removals (`ced9f9ef`, `990156d3`, `ad4f137b`, `56edf731`):

1. **Tearing down the entire iOS UI to close a database handle.** On every `.background`, `ClipKittyiOSApp` destroys `AppSession`, `AppContainer`, `AppState`, `BrowserViewModel`, `iOSSyncCoordinator`, and the `RootView` tree just to release SQLite/Tantivy locks. Meanwhile `iOSBackgroundSyncRunner` and `ClipKittyShortcutService` open their own stores. This spawned `HomeFeedRestoration`, scroll-restoration heuristics, `AppStoreOpenGate` (`NSCondition`), `permissionFlowResumePending`, optional `@Environment(iOSSyncCoordinator.self)`, and a steady stream of resume/draft/blank-feed bugs.
2. **Copy-pasted concurrency, file-reading, `NSItemProvider`, and ImageIO scaffolding.** `fbacf175` left 3 bounded GCD work limiters, 5 near-verbatim `NSLock` continuation bridges (all sharing a post-resume value-retention bug that pins decoded `UIImage`s for 60s), 5 cancellation/relay boxes, 12 manual `registerForegroundTask` UUID+Task sites, 4–5 bounded file readers, 3 `NSItemProvider` loaders, and 8 `CGImageSource` implementations—each drifting independently.
3. **Split-brain state machines and sentinel/optional contracts.** Parallel enums and ungrouped `Task?`/boolean/counter fields in `BrowserViewModel`, `SyncEngine`, `FloatingPanelController`, `SnackbarWindow`, `iOSPasteboardMonitor`, `HomeFeedView`/`BottomControlBar`, and `purr`'s `Indexer` allow impossible states, stranded spinners, and uncancelled work. Optional/sentinel encodings (`title = ""`, `Option` meaning both "keep" and "clear", `(Option<ContentTypeFilter>, Option<ItemTag>)`, stringified `CKError`s, private `".AppleSystemUIFont"` names) repeatedly turn valid values into corruption or silent no-ops.
4. **Non-transactional dual writes and conflated sync state in Rust.** `purr` writes SQLite, `purr-sync`, and Tantivy across separate transactions with inconsistent ordering, and tracks `FLAG_INDEX_DIRTY` separately from `sync_index_queue`. `purr-sync` conflates the *local aggregate cache* with the *uploadable CloudKit checkpoint* and omits local events from `sync_dedup`—causing self-echo forks, deleted-item resurrection, uncompactable events, and redundant full-snapshot uploads.

### Headline Impact (De-duplicated, Conservative)

| Scope | Baseline LoC | Removed | Added | Net Delta | % of Scope |
|---|---:|---:|---:|---:|---:|
| **Core app production** (`D1`–`D11`: `Sources/` + `purr`/`purr-sync` prod) | 52,990 | −10,918 | +4,695 | **−6,223** | **−11.7%** |
| **Remaining unconfirmed cuts** (`O1`, `O3`, `O4`, `O5`) | — | −1,046 | +50 | **−996** | −1.9% |
| **Combined app production** (`D1`–`D11` + `O1`/`O3`/`O4`/`O5`) | 52,990 | −11,964 | +4,745 | **−7,219** | **−13.6%** |
| **Build, CI & `xtask` prod** (`D0`, `D12a`, `D12b`) | 9,906¹ | −984 | +230 | **−754** | −7.6% |
| **Test deduplication** (`D12c`, `D12d`)² | 34,127 | −570 | +50 | **−520** | −1.5% |

¹ `tools/xtask/src` prod (8,619) + `Project.swift` (1,287); excludes `.github/workflows/build.yml`. Includes `SimHangSampler` removal (−179 LoC).  
² New regression tests for the discovered latent bugs (~300–500 LoC) will roughly offset `D12c`–`D12d`, leaving **total repository LoC still down ~7,000–8,000 lines**, plus **−9.8 MB** of byte-identical duplicate `.ttf` fonts and **433 LoC** removed from the hardened macOS binary.

> [!IMPORTANT]
> **CI blind spot (`D0`):** [build.yml](../.github/workflows/build.yml#L183) currently runs only `cargo test --manifest-path purr/Cargo.toml --lib --locked`. All `purr-sync` unit tests (466 LoC), `purr/tests/*.rs` (6,850 LoC), `xtask` tests (1,340 LoC), and 3 iOS UI test files (845 LoC, 24 tests) do **not** run in CI, and `ios-appstore` does not depend on `ios-tests`. Fix `D0` before refactoring.

---

## 2. Baseline Inventory & Non-Negotiable Constraints

### Tracked Codebase (`git ls-files`, `.swift` and `.rs`, excluding generated `purr.swift`)

| Area | Files | Total LoC | Prod LoC | Inline `#[cfg(test)]` |
|---|---:|---:|---:|---:|
| `Sources/iOSApp` | 42 | 12,999 | 12,999 | — |
| `Sources/MacApp` | 37 | 9,981 | 9,981 | — |
| `Sources/Shared` | 16 | 5,262 | 5,262 | — |
| `Sources/AppleServices` | 7 | 4,126 | 4,126 | — |
| `Sources/MacPlatform` | 7 | 893 | 893 | — |
| `Sources/Shortcuts` + `AppShortcuts` | 4 | 815 | 815 | — |
| `Sources/ShareExtension` | 2 | 681 | 681 | — |
| `Sources/ClipKittyRustWrapper` + `iOSSmokeTest` | 2 | 147 | 147 | — |
| `purr/src` | 24 | 20,242 | 14,692 | 5,550 |
| `purr-sync/src` | 11 | 3,860 | 3,394 | 466 |
| **App subtotal** | **152** | **59,006** | **52,990** | **6,016** |
| `tools/xtask/src` | 23 | 9,758 | 8,619 | 1,139 |
| `Project.swift` | 1 | 1,287 | 1,287 | — |
| `distribution` (incl. `SparkleAppUpdater.swift`) | 8 | 5,778 | — | — |
| `Tests/` + `purr/tests/` + `tools/xtask/tests/` | 69 | 26,972 | — | — |

### Constraints & Lessons from Prior Reverts

- **Do not unify macOS and iOS Settings UI views.** `c13ef13a` reverted `3442516a` ("Unify Settings across Apple platforms"). Only shared *data/control* fixes (`StorageBarView` draft commit, `UserDefaults.register(defaults:)`, `FontPreferences`) are proposed.
- **Do not re-add reverted/trimmed UX.** Respect `d93d7485` (reverted `#417` UX changes; safety pieces were ported in `1f57b058`) and `56edf731` (dropped Mac filter menu; reduced sync status to failures only).
- **Preserve hardened-build compile-out & CI symbol checks.** `ClipKittyHardened` enables only `[.syntheticPaste, .hardened]` ([Project.swift](../Project.swift#L105-L109)). [build.yml](../.github/workflows/build.yml#L329-L356) runs `strings "$BINARY"` asserting absence of `refreshLinkMetadata`, `SyncEngine`, `SPUUpdater`, `saveFileItems`, and `checkAttestation`. Keep those `#if` gates and symbol names (or update CI atomically).
- **Keep `ClipKittyShare` lightweight.** It depends *only* on `ClipKittyCore` ([Project.swift](../Project.swift#L1081-L1083))—no Rust, no network, no `ClipKittyContentServices`. Shared concurrency, file-reader, `NSItemProvider`, and `ImageIO` helpers therefore belong in `ClipKittyCore` (using only `Foundation`, `os`, `ImageIO`, `CoreGraphics`, `UniformTypeIdentifiers`).
- **Deployment targets & Rust release profile.** `macOS 14.0` / `iOS 26.0` ([Project.swift](../Project.swift#L648-L1178)): use `OSAllocatedUnfairLock` (macOS 13+/iOS 16+), **not** `Synchronization.Mutex` (macOS 15+). [Cargo.toml](../Cargo.toml#L14-L24) sets `panic = "abort"` **and** `overflow-checks = true` in release: every unchecked arithmetic overflow is a hard process abort.
- **App Intents packaging.** Keep `ClipKittyAppShortcuts` in the app targets (per `af164565`). Do not add `includedPackages` referencing the static library.

---

## 3. Commit-History Review & Bug-Category Taxonomy

### Highest-Churn Files (last 200 commits)

`HomeFeedView.swift` (35), `ClipKittyiOSApp.swift` (28), `ClipKittyiOSScreenshotTests.swift` (23), `ClipKittyUITests.swift` (21), `CardView.swift` (20), `marketing.rs` (18), `AppContainer.swift` (17), `BottomControlBar.swift` (16), `release.rs` (15), `BrowserViewModel.swift` (15), `ClipboardStore.swift` (15), `BrowserView.swift` (15), `PreviewScreen.swift` (15), `iOSSettingsStore.swift` (15), `Project.swift` (14), `purr/src/store.rs` (12), `purr/src/database.rs` (11), `FloatingPanelController.swift` (10), `AppDelegate.swift` (10).

### 10 Recurring Bug Categories

| # | Bug Category | Recent Bugfix Commits | Still-Open Latent Bugs of Same Class | Eliminated By |
|---|---|---|---|---|
| **C1** | **Store lifecycle, suspend/resume & lost UI state** | `4805517c`, `a124d749`, `b9ba686d`, `bf1505a8`, `fbacf175`, `e6f691e5`, `f4d3fd07`, `969eab4f`, `08d25045`, `fca8998d`, `af4d9cdc` | `I2`, `I3`, `I7`, `I9`, `I14`, `I16`, `I19`, `I20`, `S5`, `S6`, `M6`, `M15` | `D1`, `D5`, `D7` |
| **C2** | **Cooperative-pool blocking, continuation leaks & uncancelled tasks** | `2587c507`, `a3936807`, `aae247ed`, `32b91d53`, `3f840583`, `969eab4f` | `I1`, `I15`, `S3`, `S7`, `S12`, `S14`, `S20`, `M7`, `M14`, `M17`, `R3`, `R5` | `D2`, `D3`, `D6`, `D7`, `D9` |
| **C3** | **ImageIO / transfer / inbound-loader drift** | `2587c507`, `c61594ea`, `ebed8d08`, `fbacf175`, `3f840583`, `1f57b058` | `I13`, `I14`, `S16`, `S27`, `M8`, `M18` | `D3` |
| **C4** | **Optional-as-noop vs clear, sentinels & stringly-typed APIs** | `f95afc16`, `f4d3fd07`, `969eab4f` (font name), `6be8b3f1`, `ac5d6261` | `R1`, `R2`, `S1`, `S18`, `S26`, `M1`, `M10`, `T3` | `D4`, `D6`, `D7`, `D11` |
| **C5** | **Optimistic-mutation, cache-split & stale-selection races** | `8d3a42c2`, `511a4825`, `c61594ea`, `b2eb35a6`, `1f57b058`, `4b0e434f` | `S8`, `S9`, `S10`, `S11`, `S21`–`S24`, `I4`, `I8`, `I17`, `M4` | `D5`, `D10`, `D11` |
| **C6** | **Dual-write drift (SQLite ↔ Tantivy ↔ `purr-sync`)** | `57ff564f`, `6a2cbf89`, `3f840583`, `c61594ea` | `R12`, `R13`, `R14`, `R17`, `R18`, `R23`, `R24`, `R25` | `D7` |
| **C7** | **CloudKit sync protocol & replay/compaction bugs** | `03b4daef`, `198e98b1`, `32b91d53`, `6a2cbf89`, `3f840583`, `f95afc16` | `R6`–`R11`, `R15`, `R16`, `S1`–`S4`, `S13`–`S15`, `S25`, `S26` | `D6`, `D8` |
| **C8** | **Focus, keyboard, view-identity & sheet/overlay collisions (iOS)** | `4699cab6`, `5548d704`, `e3f7666a`, `87d82bad`, `5e8aa79d`, `36e4710e`, `50ed8a67`, `3057a10e`, `1d312de5`, `7c75d39d`, `2c96a08c` | `I5`, `I6`, `I10`, `I11`, `I18`, `I22`–`I26` | `D10` |
| **C9** | **Panel/window/shortcut/observation lifecycle (macOS)** | `5b111d15`, `3e7f72dd`, `2cfb585b`, `1af3f2ae`, `65677d3b`, `6e03b1e7`, `80ae990e`, `1f57b058` | `M2`, `M3`, `M5`, `M9`, `M11`, `M12`, `M13`, `M16`, `M19` | `D11` |
| **C10** | **Search/Unicode bounds & stringly-typed release tooling** | `24634c93`, `ed2df47e`, `16bd8c9f`, `aa2aadad`, `86778f5e`, `e6b84d5b`, `d0ec40fe`, `48b2df00`, `ce5dab74`, `4fff4c8a` | `R3`, `R4`, `R19`, `R20`, `R26`, `R27`, `T1`–`T8` | `D9`, `D12` |

---

## 4. Consolidated, De-duplicated LoC Budget

Every line range was assigned to **exactly one** proposal; pure file moves (e.g., extracting 214 LoC of ImageIO codecs and 147 LoC of file-preview snapshotting out of `ClipboardStore.swift`) are counted as **0 net LoC**.

| ID | Proposal | Removed | Added | Net |
|---|---|---:|---:|---:|
| **D1** | Single-owner `StoreHost`, persistent iOS UI, App Group exit & file protection | −940 | +510 | **−430** |
| **D2** | Shared concurrency primitives & `TaskScope`/`TaskSlot` (`ClipKittyCore`) | −1,405 | +345 | **−1,060** |
| **D3** | Unified `BoundedFileReader`, `ItemProviderClipLoader`, `ImageIOInspector`, inbound pipeline | −1,591 | +630 | **−961** |
| **D4** | Async `search`, `BrowserStoreClient` & shared `LinkMetadataService` | −589 | +300 | **−289** |
| **D5** | `BrowserViewModel` state machines, single cache & pure mutations | −880 | +428 | **−452** |
| **D6** | `SyncEngine` execution SM, unified upload, `>1 MB` text `CKAsset` & safe transport | −936 | +575 | **−361** |
| **D7** | `purr` `IndexerLifecycle`, `mutate` tx, typed FFI, schema v2, bookmark-safe prune & drop `sync` gate | −942 | +520 | **−422** |
| **D8** | `purr-sync` aggregate/checkpoint split, transactional replay & dedup | −475 | +190 | **−285** |
| **D9** | `purr` search/ranking bounds, dedup & drop `perf-log` (prod) | −657 | +150 | **−507** |
| **D10** | iOS UI state machines, `iOSPasteboardMonitor`, single-item drag & dead code | −769 | +235 | **−534** |
| **D11** | macOS panel/snackbar/preview/menus, `MacPlatform` & shared polish | −1,734 | +812 | **−922** |
| | **Core App Production Total** | **−10,918** | **+4,695** | **−6,223** |
| **O1** | Delete `purr` `benchmark_fixture` + 2 bins (prod; +113 inline test) | −546 | 0 | −546 |
| **O3** | Drop remaining `LinkMetadataImagePreparer` (after verifying no subresources) | −185 | 0 | −185 |
| **O4** | Drop always-on `ENABLE_SYNTHETIC_PASTE` & iOS `#if` flags | −115 | 0 | −115 |
| **O5** | Replace Mac `⌘K` SwiftUI popover with shared `NSMenu` | −200 | +50 | −150 |
| | **Remaining Unconfirmed App Production Total** | **−1,046** | **+50** | **−996** |
| **D0** | CI `build.yml` enable workspace tests + remove dead steps | −20 | +10 | −10 |
| **D12a** | `Project.swift` dedup + dead `CLIPKITTY_HARDENED` + `PrivacyInfo.xcprivacy` | −135 | +20 | −115 |
| **D12b** | `tools/xtask` prod (`release`, `marketing` incl. `SimHangSampler`, `apple`, `build`, `check`, `sign`) | −829 | +200 | −629 |
| **D12c** | `Tests/` dedup (mocks, `makeAnimatedGIF`, fixtures, `makeStore`, `waitUntil`) | −460 | +50 | −410 |
| **D12d** | Rust dead self-testing `#[cfg(test)]` helpers | −110 | 0 | −110 |

---

## 5. Detailed Designs

### D0 · Close CI Test Blind Spots (Prerequisite)

- **Run the whole Rust workspace in CI:** Change [build.yml](../.github/workflows/build.yml#L183) from `cargo test --manifest-path purr/Cargo.toml --lib --locked` to `cargo test --workspace --locked` (or build the existing `nix/rust.nix:344-354` `checks.rust-tests` target). This brings `purr-sync` (466 LoC), `purr/tests/*.rs` (6,850 LoC), and `xtask` (1,340 LoC) under CI.
- **Gate `ios-appstore` on `ios-tests`:** Add `ios-tests` to `needs:` at [build.yml](../.github/workflows/build.yml#L1819) (matching `appstore` at `:1658`).
- **Run the 3 unexecuted iOS UI test suites** (`ClipKittyiOSUITests`, `ClipKittyiOSSelectionUITests`, `ClipKittyiOSPermissionFlowUITests` — 845 LoC, 24 tests) in a dedicated job or on PRs touching `Sources/iOSApp`/`Sources/Shared`.
- **Remove dead/harmful CI steps:** drop unused `.make/keys/AuthKey.p8` writes (`:1754-1759`, `:1931-1936`), drop redundant `generate-workspace` before Nix-built `make release-dmg` (`:390-393`), drop the re-codesign at `:311` that strips `--timestamp` right after `make app-hardened` signed with `--timestamp`, and pass `CLIPKITTY_SKIP_RUST_PREBUILD=1` in `macos-uitests`/`macos-tests` (`:807-824`, `:877-883`).

---

### D1 · Single-Owner `StoreHost`, Persistent iOS UI, App Group Exit & Unified Startup

**Eliminates:** `C1` (`I2`, `I3`, `I5`, `I7`, `I9`, `I14`, `I16`, `I19`, `I20`, `S5`, `S19`, `M6`, `M15`).  
**Net LoC:** −940 / +510 = **−430**.

#### Root Cause
- [ClipKittyiOSApp.swift](../Sources/iOSApp/ClipKittyiOSApp.swift#L1301-L1815) is a SwiftUI `struct` holding `launchState`, `syncCoordinator`, `resumeRetryAttempt`, `didScheduleLaunchMaintenance`, and `@Environment(\.scenePhase)`. Async `Task`s capture stale `scenePhase` (`:1571`, contradicting `:1813`).
- On `.background`, it destroys `AppSession` and flips `RootView` (`.id(ObjectIdentifier(session.appState))`, `:1351`) to `ProgressView("Loading ClipKitty...")` (`:1366-1367`). Yet [purr/src/store.rs](../purr/src/store.rs#L501-L511) already closes the Tantivy writer and SQLite pool in `prepare_for_suspend()`; releasing all FDs/mmaps only requires dropping the `ClipKittyRust.ClipboardStore` reference—**not** the UI tree.
- Three independent places open `ClipboardStore`: [AppContainer.swift](../Sources/iOSApp/App/AppContainer.swift#L95-L145), [iOSSyncCoordinator.swift](../Sources/iOSApp/App/iOSSyncCoordinator.swift#L567-L579) (bypassing `StoreOpener`), and [ClipKittyShortcutService.swift](../Sources/Shortcuts/ClipKittyShortcutService.swift#L347-L356) (opening with `.rebuildImmediately`, no lease, no `prepareForSuspend()`!).
- `AppStoreOpenGate` ([ClipKittyiOSApp.swift](../Sources/iOSApp/ClipKittyiOSApp.swift#L347-L489), 143 LoC) blocks Swift's cooperative pool on `NSCondition.wait()` inside `Task.detached`.
- `prepareForSuspension()` starts `drain` (`store.beginSuspend()`) *concurrently with* `syncCoordinator?.prepareForSuspension()` (`:1736-1790`), and duplicates the 15-line `drain` task across `.granted`/`.unavailable`.
- [DeferredStoreHandle](../Sources/Shared/ClipboardRepository.swift#L103-L181) is one-shot, ignores `Task` cancellation, and is mirrored by `AppContainer.StoreAttachment` (`:18-22`).

#### Target Design

```mermaid
stateDiagram-v2
    [*] --> closed
    closed --> opening : "acquire(foreground | background)"
    opening --> open : "opened & !sealed"
    opening --> draining : "sealed (background / expiry / preempt)"
    opening --> closed : "open rejected (schedule retry)"
    opening --> failed : "open error (or retries exhausted)"
    open --> draining : "release / background / foreground preempts bg"
    draining --> closed : "sync + tasks + Rust drain done, store dropped"
    closed --> opening : "desiredForeground == true (re-open immediately)"
    failed --> closed : "user taps Try Again"
```

1. **Re-attachable, cancellation-aware `StoreHandle` (`ClipKittyStore`)** replacing `DeferredStoreHandle`, `ClipboardRepository.StoreAccess`, and `AppContainer.StoreAttachment`:
   ```swift
   public final class StoreHandle: Sendable {
       public enum Resolution: Sendable {
           case store(ClipKittyRust.ClipboardStore, generation: UInt64)
           case cancelled
           case unavailable // closed/draining/revoked — NEVER conflated with .cancelled
       }
       private enum State {
           case closed
           case opening(generation: UInt64, waiters: [UUID: CheckedContinuation<Resolution, Never>])
           case open(generation: UInt64, store: ClipKittyRust.ClipboardStore)
       }
       private let state = OSAllocatedUnfairLock<State>(initialState: .closed)
       public func beginOpening() -> UInt64
       public func fulfill(_ store: ClipKittyRust.ClipboardStore, generation: UInt64) -> Bool
       public func close() // resumes all waiters with .unavailable, drops store ref
       public func resolve() async -> Resolution // removes waiter in onCancel -> .cancelled
   }
   ```
   `ClipboardRepository` holds only `StoreHandle` and **never** exposes a stored `ClipboardStore` property to UI callers (only `withStore` / `run`). Returning `.unavailable` (instead of `.cancelled`) kills the infinite retry loop `S5`.

2. **Single-owner `StoreHost` (`@MainActor @Observable final class`, iOS)** — replaces `AppLaunchState`, `AppStoreOpenGate`, `iOSBackgroundSyncRunner.StoreAuthority`, and `ClipKittyiOSApp`'s `@State` lifecycle:
   ```swift
   @MainActor @Observable
   final class StoreHost {
       enum Owner: Equatable { case foreground, backgroundSync, shortcutRead }
       enum State {
           case closed(retryTask: Task<Void, Never>?)
           case opening(id: UUID, owner: Owner, seal: StoreOpenSeal, task: Task<Void, Never>, lease: AppBackgroundTaskLease?)
           case open(id: UUID, owner: Owner, session: StoreSession)
           case draining(id: UUID, task: Task<Void, Never>, lease: AppBackgroundTaskLease?)
           case failed(String)
       }
       private(set) var state: State = .closed(retryTask: nil)
       @ObservationIgnored private var scenePhase: ScenePhase = .background // updated ONLY by onChange
       @ObservationIgnored private let lifecycleQueue = BoundedWorkQueue(label: "com.clipkitty.store-lifecycle", maxConcurrent: 1)
       let handle = StoreHandle()
   }
   ```
   - **Why `AppStoreOpenGate` (143 LoC) disappears:** `open` and `prepareForSuspend` both execute on the single serial `lifecycleQueue` (a GCD queue from `D2`, never the cooperative pool). Two `ClipboardStore` instances can *never* open concurrently. `StoreOpenSeal` is a ~20-line `OSAllocatedUnfairLock<(sealed: Bool, store: ClipboardStore?)>`: `seal()` synchronously calls `store?.beginSuspend()`; `didConstructStore` sets `store` and, if already sealed, calls `beginSuspend()` and `prepareForSuspend()` before the serial queue block returns.
   - **Single transition driver:** `reconcile()` runs whenever `scenePhase` changes, `draining` completes, or a retry timer fires. Because `StoreHost` is a reference type, no `Task` can ever capture a stale `scenePhase`.
   - **Strict suspend order** (single `drain` task, `lease: AppBackgroundTaskLease?` — no duplicate `.granted`/`.unavailable` branches):
     1. Synchronously transition `AppState.lifecycle = .suspended` (stops pasteboard monitor, cancels `ForegroundTaskScope`, calls `viewModel.suspend()` which flushes any pending delete *without* clearing `editSession` and *without* starting a new search).
     2. `await syncCoordinator.detachStore()` (joins `SyncEngine.prepareForSuspend()`, drops `SyncEngine` and its `store` ref, while keeping `iOSSyncCoordinator` alive and **non-optional** in `@Environment`!).
     3. Join `AppState` foreground tasks, `viewModel` in-flight mutation, and any active external-drag lease.
     4. `handle.close()`; `store.beginSuspend()`; `await lifecycleQueue.run { store.prepareForSuspend() }`.
     5. Drop `StoreSession` → `.closed`, `lease?.end()`, call `reconcile()`.
     - On UIKit `onExpiration`: call `store.beginSuspend()` synchronously, cancel active tasks, and let `lease.end()` return promptly (avoids `0x8badf00d`).
   - **`.inactive` vs `.active`:** `.inactive` (iPad Slide Over) keeps/opens the store, but `pasteboardMonitor` and `syncCoordinator.sceneDidBecomeActive()` run **only** on `.active` (fixes `I18` and premature `.active` at `ClipKittyiOSApp.swift:1449`).
   - **Launch maintenance:** mark `didRunLaunchMaintenance = true` only *after* `pruneToStorageLimit()` succeeds on an attached store, and call `refreshFeed()` only when `deletedCount > 0`.

3. **Persistent iOS UI session:** `AppContainer`, `AppState`, `BrowserViewModel`, `iOSSettingsStore`, `HapticsClient`, `iOSSyncCoordinator`, and `RootView` are created **once** per process and stay mounted across `.background`.
   - Delete `.id(ObjectIdentifier(session.appState))`, `LaunchPresentation.spinner` on `.suspended`, `HomeFeedRestoration` (keep a local `Sheet` enum in `HomeFeedView`), `scrollRestorationTarget`/`hasRestoredScroll`/`isFeedAtTop`/`onScrollTargetVisibilityChange`, `makeWarmSession`/`retireWarmSession`, `AppSession`/`AppSuspensionContext`/`AppResumeContext`, and the 6 trivial `Optional`/`Bool` wrapper enums (`AppBackgroundTaskReservation`, `AppResumeBackgroundProtection`, `AppBackgroundTaskLease.Installation`, `AppStoreSuspensionWork`, `AppStateSuspensionWork`, `iOSPasteboardMonitorStopWork`, `BrowserSuspensionWork` → `Task<Void, Never>?`).
   - Unsaved `PreviewScreen` edits, `TextComposerView` drafts, open sheets, scroll position, selection mode, filtered/searched feeds, and decoded card images all survive backgrounding **by construction**. On `StoreHost` transitioning back to `.open(.foreground)`, bump `contentRevision` and refresh in place.
   - Only `StoreHost.state == .failed(message)` overlays the retry view.

4. **Unified background sync & Shortcuts leasing:**
   - `iOSBackgroundSyncRunner` calls `storeHost.withBackgroundStore(owner: .backgroundSync, lease:) { session in ... }` (reusing `AppContainer.openStore` via `StoreHost`, deleting `iOSHeadlessStoreOpenOutcome`, `iOSHeadlessIndexRepairOutcome`, `StoreAuthority`, and duplicate `logIndexMaintenanceOutcome`). Always calls `await engine.prepareForSuspend()` before returning. Foreground activation preempts `.backgroundSync` via `seal()` + joining `resultTask` (not just the gate).
   - Fix [iOSSyncCoordinator.swift](../Sources/iOSApp/App/iOSSyncCoordinator.swift#L44-L64): remove `@ObservationIgnored` from `runtime` (fixes `I5`), add `.detached` state (non-optional in `@Environment`, eliminating `b9ba686d`), cancel `BGTaskScheduler` requests on `setSyncEnabled(false)` and guard rescheduling on `syncEnabled`, and queue `pendingRemoteNotification = true` when a silent push hits `.suspending`/`.detached` instead of returning `.noData` (`I20`).
   - `ClipKittyShortcutService`: route through `StoreHost`! **Saves** when `.open(.foreground)` execute via `AppState` (joined on suspend, calling `refreshFeed()` and acknowledging `changeCount`, routing images through `AppState`'s serial Vision queue); otherwise enqueue to `PendingShareQueue` (with `maxTextByteCount` enforced on *both* branches). **Reads** borrow `.open(.foreground)`, await `.opening`, or take a leased `.background(.shortcutRead)` open that cleanly runs `prepareForSuspend()` on exit (fixing both the second-store race *and* `"ClipKitty is suspended."` failures, `I2`).
   - `AppState` internal state: collapse `isForegroundVisible` + `acceptsSessionWork` → `enum Lifecycle { case idle, foreground, suspended }`; collapse `pendingShareTask` + `pendingShareRerunRequested` → `enum QueueDrain { case idle, running(Task<Void, Never>, rerun: Bool) }`; start `pendingShareNudgeObserver` *before* the first scan; loop while `PendingShareQueue.loadAll()` reports `hasMore`; deduplicate `pendingImageDescriptionItemIDs` (and keep queued IDs across suspend since `AppState` persists!).
   - `iOSFeedSnapshotStore`: keep **only** for cold launch; serialize `save`/`clear` on one `actor` (preventing stale save overwriting `clear()`), clear/invalidate on `delete`/`updateTextItem`/`prune` when not on `.all`, and compute `fileURL()` without calling `DatabasePath.resolve()`'s directory-hardening loop on `@MainActor`.

5. **macOS startup & `ClipboardStore` lifecycle:**
   - Collapse `ClipboardStore.State` + parallel `SyncRuntime` ([ClipboardStore.swift](../Sources/MacApp/ClipboardStore.swift#L69-L139)) into `State { initializing, rebuildingIndex(Task<Void, Never>), ready(ReadyContext), failed(String) }` + `desiredSyncEnabled: Bool`, where `ReadyContext` owns `session`, `linkMetadataService`, and `syncEngine: SyncEngine?`. Share one `finishBootstrap(_:)`. Make `stopSyncEngine()` synchronous `@MainActor` (`setSyncEnabled(false)`, fixing `M15`). Delete dead `logger` (`:21`) and `clear()` (`:1175-1185`). Call `invalidateContent()` in `pruneToLimit()` when `deleted > 0`, and refresh `databaseSizeBytes` in `clearAll()`.
   - In [ContentView.swift](../Sources/MacApp/ContentView.swift#L58-L104), `switch store.lifecycle` to render `.rebuildingIndex` (spinner + label) and `.failed(reason)` (error view) instead of an empty `"No clipboard history"` panel, eliminating all 5 `guard store.lifecycle == .ready` checks (`08d25045`).
   - In [AppDelegate.swift](../Sources/MacApp/AppDelegate.swift#L61-L133), wire `ErrorReporter.showNotification` *before* constructing `ClipboardStore` (fixing `M6`), replace the 3 IUOs (`store!`, `panelController!`, `snackbarCoordinator!`) with `private var runtime: StartedRuntime?`, gate `startMonitoring()` on `.ready`, skip `configureSyncPreferenceController()` / `syncWithSystem()` under `.simulatedDatabase`, and cancel any pending apply task in `SyncPreferenceController.unbind()`.

6. **iOS file protection — never error on locked-device opens (`Q1`, resolved):**
   - Standardize [DatabasePath.swift](../Sources/Shared/DatabasePath.swift#L39-L62) (`clipboard.db`, `-wal`, `-shm`, `tantivy_index_v*` **and** existing files inside them), [PendingShareQueue.swift](../Sources/Shared/PendingShareQueue.swift#L384-L390), [iOSFeedSnapshotStore.swift](../Sources/iOSApp/Services/iOSFeedSnapshotStore.swift#L42), and `SyncEngine.writeBlobBundle` on **`.completeUntilFirstUserAuthentication`** (no user-facing copy promises `.completeUnlessOpen`; files remain encrypted until first unlock after reboot, and locked-device `BGTask`, silent push, and Shortcut opens stop failing with `EPERM`).
   - Keep `applyDataProtection` and `excludeFromBackup` strictly best-effort (`try?`, never failing `resolve()`). Do **not** gate `.completeUntilFirstUserAuthentication` opens on `UIApplication.shared.isProtectedDataAvailable` (which is `false` whenever locked even *after* first unlock).
   - **Upgrade-window & BFU safety:** existing installs still have `.completeUnlessOpen` on disk until the first unlocked open re-tags them (recursively into `tantivy_index_v*`). If a headless `BGTask`/push/Shortcut hits `EPERM` / `NSFileReadNoPermissionError` before first unlock or before that first post-update unlocked open, treat it as a **quiet skip** (reschedule/return `.noData`, never set `StoreHost.state = .failed`, never surface a user error, and never delete a locked `PendingShareQueue` entry).

7. **Move iOS `clipboard.db` out of the App Group (`Q2`, resolved — not deferred):**
   - No extension opens `clipboard.db` anymore (the keyboard extension was removed in `ced9f9ef`; `ClipKittyShare` only links `ClipKittyCore` and writes `PendingShareQueue`; `ClipKittyShortcuts` is statically linked into the main app process; macOS uses `Application Support/ClipKitty/clipboard.sqlite` directly). Moving the DB to private `Application Support` removes the shared-container `0xdead10cc` trigger altogether, while `StoreHost` still keeps clean suspend/close (`prepareForSuspend()`) as belt-and-suspenders.
   - **Critical stale-copy hazard:** the original `b5758c13` migration ([DatabasePath.swift](../Sources/Shared/DatabasePath.swift#L86-L113)) used `copyItem` and **never deleted** the old `Application Support/ClipKitty/clipboard.db`. Moving into a **new** subdirectory `Application Support/ClipKitty/Store/` prevents a months-old leftover copy from shadowing the newer App Group database.
   - **Atomic, idempotent migration (run inside `StoreHost`'s serial `lifecycleQueue` before opening):**
     1. If `Application Support/ClipKitty/Store/clipboard.db` already exists, migration is done (just run best-effort `applyDataProtection` + `excludeFromBackup`).
     2. Otherwise pick the authoritative source: `App Group/ClipKitty/` if its `clipboard.db` exists; else legacy `Application Support/ClipKitty/` if its `clipboard.db` exists; else create an empty `Store/`.
     3. Clean any leftover `.store-staging/`, create `.store-staging/` (with `isExcludedFromBackup = true` and `.completeUntilFirstUserAuthentication`), and copy `-wal`, `-shm`, `clipboard.db` (plus `tantivy_index_v*` if present to avoid a rebuild). If **any** copy fails (e.g., `EPERM` while locked on a pre-upgrade `.completeUnlessOpen` file, or disk full), remove `.store-staging/` and abort **without** creating an empty `Store/clipboard.db` (quiet skip in headless mode; retry on next unlocked open).
     4. Atomically rename `.store-staging/` → `Store/` (same directory/volume), then remove **only** `clipboard.db{,-wal,-shm}`, `tantivy_index_v*`, and `feed-snapshot.bin` from `App Group/ClipKitty/` (leaving `PendingShareQueue` untouched!) and remove any orphaned pre-`b5758c13` `Application Support/ClipKitty/clipboard.db{,-wal,-shm}`.

---

### D2 · Shared Concurrency Primitives & `TaskScope`/`TaskSlot` (`ClipKittyCore`)

**Eliminates:** `C2` (`I1`, `I15`, `S7`, `S20`, `a3936807`, `2587c507` class).  
**Net LoC:** −1,405 / +345 = **−1,060**.

#### What Gets Deleted (1,405 LoC, zero overlap)
- **5 verbatim `NSLock` continuation bridges (438 LoC)** — *all 5* keep `state = .finished(value)` after resuming:
  - `LinkMetadataAsyncLoad` ([LinkMetadataFetcher.swift](../Sources/AppleServices/LinkMetadataFetcher.swift#L67-L167), 101)
  - `ShareAsyncOperation` ([ShareView.swift](../Sources/ShareExtension/ShareView.swift#L447-L548), 102)
  - `AutomaticPasteboardAsyncLoad` ([iOSClipboardService.swift](../Sources/iOSApp/Services/iOSClipboardService.swift#L128-L218), 91)
  - `DisplayImageDecodeOperation` ([DecodedImageView.swift](../Sources/iOSApp/Views/DecodedImageView.swift#L395-L479), 85)
  - `DetachedPasteboardPreparation` ([PasteboardItemEncoder.swift](../Sources/iOSApp/Helpers/PasteboardItemEncoder.swift#L337-L395), 59)
- **3 `NSLock` + `DispatchQueue` work limiters (482 LoC):**
  - `ImageDescriptionWorkLimiter` ([ImageDescriptionGenerator.swift](../Sources/AppleServices/ImageDescriptionGenerator.swift#L6-L255), 250)
  - `LinkMetadataImageWorkLimiter` ([LinkMetadataFetcher.swift](../Sources/AppleServices/LinkMetadataFetcher.swift#L201-L320), 120)
  - `DisplayImageDecodeLimiter` ([DecodedImageView.swift](../Sources/iOSApp/Views/DecodedImageView.swift#L282-L393), 112)
- **4 cancellation/relay boxes + glue (167 LoC):** `LinkMetadataWorkCancellation` (31) + `load` (10), `VisionCancellationState` (38) + `runCancellableWorker` (11), `AppBackgroundTaskCancellation` (56), `AppExternalTransferExpirationRelay` (21).
- **12 `registerForegroundTask` UUID+Task sites (243 LoC)** across 8 iOS files (`HomeFeedView` ×2, `BottomControlBar` ×2, `CardView` ×3, `PreviewScreen`, `TextComposerView`, `AddClipDropTarget`, `StorageSettingsSection`, `ClipKittyiOSApp.copyToPasteboard`) + **75 LoC** of duplicated `fetchTransferItems`/`.rejected` and `shareItem` wrappers.

#### Target Design (one file `Sources/Shared/ConcurrencyPrimitives.swift` in `ClipKittyCore`, ~285 LoC + ~60 glue)

All synchronous locks use `OSAllocatedUnfairLock` — **zero `@unchecked Sendable`, zero nested locks**.

1. **`CancellationToken: Sendable` (~35 LoC):** `enum State { case active(handlers: [@Sendable () -> Void]), cancelled, completed }`. Provides `isCancelled`, `onCancel(_:)` (fires immediately if already cancelled), `attach(_ progress: Progress?)`, `cancel()`, and `complete()` (clears retained closures, always called in `defer`). Fixes `ImageDescriptionGenerator.makeVisionInput`'s 3 dead `Task.isCancelled` checks on GCD (`S20`).
2. **`withCancellableProgress<T: Sendable>(_ start: (@escaping @Sendable (T?) -> Void) -> Progress?) async -> T?` (~65 LoC):**
   - `enum State { case idle, awaiting(CheckedContinuation<T?, Never>), buffered(T?), done }`.
   - When `.awaiting(c)` finishes or cancels, transition directly to **`.done`** (never retaining `T`!). `.buffered(T?)` exists only if `finish` races before `install`, and is immediately cleared to `.done` on `install`.
3. **`BoundedWorkQueue: Sendable` (~120 LoC):**
   ```swift
   public final class BoundedWorkQueue: Sendable {
       public init(label: String, maxConcurrent: Int, qos: DispatchQoS = .utility)
       public func run<T: Sendable>(
           executionTimeout: Duration? = nil,
           onCancel: @escaping @Sendable () -> Void = {},
           _ work: @escaping @Sendable (CancellationToken) -> T
       ) async -> T?
       public func snapshot() -> Snapshot // activeCount, pendingCount, maxObservedActiveCount
   }
   ```
   - **Single lock** owns `active`, `pending`, and each job's continuation state → eliminates `cancelledBeforeSubmission` tombstones, `discardCancellationMarker`, and all 3 nested-lock orderings.
   - **Strong `[self]`** in `queue.async` (and `deinit` cancels any pending waiters) → eliminates `ImageDescriptionWorkLimiter`'s `[weak self]` continuation-hang (`S20`).
   - **Slot held until `work` truly returns** (inside `autoreleasepool`) while caller resumes immediately on cancel/timeout → keeps wedged HEIC codecs off the cooperative pool (`2587c507`).
   - **Execution-start timeout via cancellable `DispatchWorkItem`:** armed when the job *begins running* (not at enqueue, fixing `a3936807` by construction!) and cancelled in `defer` on completion (eliminating the 60s `UIImage` Jetsam leak `I1`!).
   - Separate queues prevent head-of-line starvation: `imageDecode` (thumbnails/preview vs card full-res, or `maxConcurrent: 2` + dedicated preview/thumbnail priority), `imageInspect`, `vision` (`maxConcurrent: 1`), `storeLifecycle` (`maxConcurrent: 1`).
4. **`TaskScope` & `TaskSlot` (`@MainActor`, ~65 LoC):**
   ```swift
   @MainActor public final class TaskScope {
       public func spawn(_ body: @escaping @MainActor () async -> Void) -> Task<Void, Never>?
       /// For SwiftUI `.task {}`: registers for suspension drain and forwards cancellation both ways.
       public func run(_ body: @escaping @MainActor () async -> Void) async
       public func cancelAndDrain() async // seals scope, cancels all, awaits all
       public func reopen()               // called on foreground resume (persistent AppState)
   }

   @MainActor @Observable public final class TaskSlot {
       public private(set) var isRunning = false
       @ObservationIgnored private var current: (id: UUID, task: Task<Void, Never>)?
       public func replace(in scope: TaskScope? = nil, _ body: @escaping @MainActor () async -> Void)
       public func cancel()
   }
   ```
   - `TaskSlot.replace` checks `current?.id == id` in `defer` before clearing `current` and `isRunning` — eliminating `isShareLoading`, `isCurrent*Request`, `cancel*`, `finish*`, `BrowserViewModel.itemActionTask` clobbering (`S7`), and `BrowserView.setFocus` race (`M19`).
   - In `HomeFeedView`, a single `bulkAction = TaskSlot()` (or `enum BulkAction { case copying, sharing }` + `TaskSlot`) cancelled on selection change/exit/`onDisappear` fixes uncancelled `bulkShareTask` (`I15`) and adds the missing share-in-progress state.

---

### D3 · Unified File Reader, `NSItemProvider` Loader, `ImageIOInspector` & Inbound Pipeline

**Eliminates:** `C3` (`I13`, `I14`, `S16`, `S19`, `S27`, `M7`, `M8`, `M18`, cooperative-pool ImageIO leaks).  
**Net LoC:** −1,591 / +630 = **−961** *(plus 361 LoC cleanly moved out of `ClipboardStore.swift`, 0 net)*.

All shared helpers live in `ClipKittyCore` (zero Rust/network/UIKit/AppKit dependencies), so `ClipKittyShare`, `ClipKittyShortcuts`, `ClipKittyContentServices`, `ClipKittyiOS`, and `ClipKitty` (including `Hardened`) all reuse them:

1. **`BoundedFileReader` (~35 LoC):** Replaces `AutomaticPasteboardBoundedFileReader` (40), `ShareBoundedFileReader` (27), `PendingShareQueue.readBoundedFile` (26), and `LinkMetadataImageProviderLoader.readFile` (24). Accepts `URL` or an already-opened `FileHandle` (needed when `NSItemProvider` deletes its temp URL after the callback returns), checks `seekToEnd() <= maxBytes`, reads `maxBytes + 1`, and returns `enum Outcome { case data(Data), oversized, permissionDenied, failed(Error) }` (so `PendingShareQueue` stops conflating locked files with corrupt manifests, `S27`, and `LinkMetadataFetcher:728` stops returning `.oversized` on cancel).
2. **`ItemProviderClipLoader` (~215 LoC):** Replaces `AutomaticPasteboardLoader` (209), `ShareItemProviderLoader` (222), and `LinkMetadataImageProviderLoader` (122 excl. `readFile`/`load`). Single definition of `NSItemProviderUnavailableCoercionError` (`-1200`), built on `withCancellableProgress` + `BoundedFileReader` + `BoundedWorkQueue`. Fixes:
   - Rejects `url.isFileURL` everywhere (fixes `iOSClipboardService` auto-adding dead `file://` URLs from Files.app).
   - Supports UTF-16 text fallback when UTF-8 fails (fixes `ShareView` dropping UTF-16 `public.plain-text`).
   - Exposes `loadImageData(from:maxBytes:)` for `LinkMetadataFetcher` (if kept) and `loadClip(from:limits:)` for pasteboard/share/drop.
   - `BottomControlBar` photo import loads via a `FileRepresentation` `Transferable` + `BoundedFileReader` instead of unbounded `loadTransferable(type: Data.self)` (`:559`).
3. **`ImageIOInspector` (~130 LoC):** Replaces `PasteboardImageInspector` (62), `TransferImageValidator` + `PhotoImportImagePreparer` (102), `ShareImageInspector` (115), `ShortcutImageThumbnail` (48), `DisplayImageDecoder.pixelSize`/`pixelDimension` (26), and ~100 LoC of shared validation/dimension helpers in `LinkMetadataImagePreparer`.
   - Always sets `kCGImageSourceShouldCache: false`, `kCGImageSourceShouldAllowFloat: false`, and `kCGImageSourceCreateThumbnailWithTransform: true`; **never** calls `CGImageSourceCreateImageAtIndex` for thumbnails.
   - **Single-pass** `inspectAndThumbnail(_ data: Data, policy: ImagePolicy, thumbnailMaxPixel: Int?) -> InspectedImage?` — eliminates `PasteboardImageInspector`'s double-decode (64px then 200px) and `ShareView`'s wasted thumbnail (which `AppState.processPendingShareItems` immediately discards at `ClipKittyiOSApp.swift:1087`).
   - Runs **exclusively** on `BoundedWorkQueue` — fixes `PasteboardImageInspector`, `PasteboardItemEncoder`, `HomeFeedView.shareSelectedItems` (50 concurrent `Task.detached`!), and `ShortcutImageThumbnail` (`@MainActor` full-res decode!).
   - **`DecodedImageView`:** drop broken `decodeAnimated` (43 LoC — `UIImage(data:)` and SwiftUI `Image(uiImage:)` never animate, yet it rejects >32 MB aggregate GIFs and 2-frame 12MP HEICs with `"Unable to load preview"`, `I13`; downsample frame 0 via `decodeStatic`). Add a `policy: DisplayImagePolicy` parameter (`.card` ~720–1024px vs `.preview` 4096px/8MP) so a single 240pt card photo cannot evict the entire 32 MB `NSCache`, and share cache keys by `(itemId, policy)` instead of separate `card-full`/`preview-image` namespaces.
   - **`LinkMetadataImagePreparer`:** check `data.count <= policy.maximumOutputByteCount` and cheap dimensions *before* `allFramesFitNativeBudget` (`S16`), restrict native preservation to safe raster `UTType`s, and fix `target < Double(Int.max)`. *(See `O3` if `shouldFetchSubresources = false` makes this entire preparer unreachable.)*
4. **One `InboundClipPayload`, one `TransferLimits` / `TransferBatchBudget`, one save path:**
   - Replaces 5 enums (`PasteboardContent`, `AutomaticPasteboardContent`, `DroppedClipPayload`, `ShareItemPayload`, `ShortcutSavableContent`), 5 limits/budget types (aligning with `PendingShareQueue.Limits`), 4 save switches, and dead `iOSClipboardService.readCurrentClipboard()` (`:540-562`).
   - `AppState.save(_ payload: InboundClipPayload, sourceApp: String, sourceAppBundleId: String?)` becomes the single iOS save entry point (including `BottomControlBar`, `AddClipDropTarget`, `processPendingShareItems`, and `autoAddFromClipboard`).
   - `ShortcutPasteboard.readIOSPasteboard` respects `captureSensitiveClips`, uses prompt-free `has*` preflights, checks `Task.isCancelled` in its wait loop, and delegates image inspection to `ImageIOInspector` off-main.
5. **macOS `ClipboardStore` codec & file-snapshot extraction (0 net for moves, −68 wrapper bloat):**
   - Move `ClipboardStore`'s 214 LoC of ImageIO codecs into `ImageIngestService.swift` (deleting the 3-closure `Task.detached` wrapper), switch `compressToHEIC`/`generateThumbnail` to `ImageIOInspector` thumbnailing, fix `compressToAnimatedHEIC` double-scaled delays and pre-decode frames before `CGImageDestinationCreateWithData` (`M18`), move `pasteImage`'s animated TIFF decode off `@MainActor`, drop `withCheckedContinuation` around `Task.detached`, and stop calling `acknowledgeLocalWrite` on conversion *failure*.
   - Move `ClipboardStore`'s 147 LoC of file-preview snapshotting into `#if ENABLE_FILE_CLIPBOARD_ITEMS` `FilePreviewSnapshotter.swift` (removes 147 LoC from `.hardened`!), execute `saveFileItems` off `@MainActor` (`M7`), and fix `decodedTextSample` to try UTF-8 + trailing-byte trim *before* BOM-gated UTF-16 (`M8`).
6. **`DatabasePath` & `PendingShareQueue` & `ImageDescription*`:**
   - `DatabasePath`: atomic staging migration and recursive `.completeUntilFirstUserAuthentication` hardening are handled in `D1` (§6–7); share `appGroupDirectory()`/`appDirName` with `PendingShareQueue`, replace the fake-`throws` `legacyDirectoryOrThrow` (`preconditionFailure`), and fix the inaccurate macOS `isExcludedFromBackup` comment.
   - `PendingShareQueue`: merge `enqueueText`/`enqueueURL`, return `hasMore: Bool` from `loadAll`, skip writing/reading discarded thumbnails, prune stale `.staging` dirs, fix `serializedStringManifestFits` (`\n`/`\r`/`\t` = 2 bytes, include `sourceApp`/`sourceAppBundleId`).
   - `ImageDescriptionGenerator`: run OCR and classification independently so a classification failure doesn't discard OCR; return `nil` instead of `""`; pass `CancellationToken`.

---

### D4 · Collapse `SearchOperation` Pyramid & Unify `LinkMetadataService`

**Eliminates:** `C4` (link-preview & search boundary), `M1` (**privacy bypass**), `S17`, `S18`, `S5`.  
**Net LoC:** −589 / +300 = **−289**.

1. **Replace 2 protocols + 6 wrapper classes with structured `async`:**
   - Delete `ClipboardSearchOperation`, `RustClipboardSearchOperation`, `DeferredClipboardSearchOperation` (which held `NSLock` across `store.startSearch` FFI!), `BrowserSearchOperation`, `RepositoryBrowserSearchOperation`, `WarmFeedSearchOperation`, `FeedSnapshotRecordingSearchOperation`, and `MissingRepositorySearchOperation`.
   - Replace with `func search(query:filter:presentation:) async -> RepositorySearchOutcome` on `ClipboardRepository` (calling `withTaskCancellationHandler { try await op.awaitResult() } onCancel: { op.cancel() }`, which runs synchronously on `Task.cancel()`) and `func search(request: SearchRequest) async -> BrowserSearchOutcome` on `BrowserStoreClient`.
   - Merge `runRepositoryOperation` and `runCancellableRepositoryOperation` into one helper with a distinct `ClipboardError.cancelled` (so callers don't unwrap `CancellationError` from `.databaseOperationFailed`).
   - Export `format_excerpt` ([purr/src/store.rs](../purr/src/store.rs#L530-L532), pure, ignores `self`) as a free UniFFI function; remove it from `BrowserStoreClient`, both platform clients, `ClipboardStore`, and mocks.
   - Delete [Sources/MacApp/Browser/BrowserStoreClient.swift](../Sources/MacApp/Browser/BrowserStoreClient.swift) (66 LoC) by conforming `ClipboardStore` directly to `BrowserStoreClient`.

2. **One shared `#if ENABLE_LINK_PREVIEWS` `LinkMetadataService` (`ClipKittyContentServices`):**
   - Replaces `PreviewLoader` (56 LoC, whose `fetchItem` was a 1-line pass-through) and `iOSBrowserStoreClient`'s link-request queue ([iOSBrowserStoreClient.swift](../Sources/iOSApp/Services/iOSBrowserStoreClient.swift#L97-L158)). Keep the method named `refreshLinkMetadata` (gated by `#if ENABLE_LINK_PREVIEWS`) to preserve [build.yml](../.github/workflows/build.yml#L329).
   - **Required `isEnabled: @MainActor () -> Bool` (no `{ true }` default!)** on both `LinkMetadataService` and `BrowserViewModel` — makes forgetting to wire `AppSettings.shared.generateLinkPreviews` a compile error, fixing macOS privacy bypass `M1` with defense in depth.
   - **Same retry semantics on both platforms:** delete `#if os(iOS)` in `PreviewLoader:40-44` and `BrowserViewModel:1636-1640`. `.retryable` **never** writes `.failed` to SQLite or emits a sync event (`S18`); it records an instance-owned 300s cooldown (pruned on insert/lookup). Classify `LPError` into permanent (`.unavailable`) vs transient (`.retryable`).
   - **First-to-finish, cancellation-aware concurrency cap (3) + in-flight dedup:** replace `await linkRequests.values.first?.value` (head-of-line blocking + ignores caller cancellation) with a small waiter continuation list resumed when *any* slot completes, and cancel an in-flight `Task` when its last waiter cancels (e.g., fast scrolling).
   - **Typed persistence:** pass `LinkMetadataState` (`.loaded(payload)` / `.failed`) to Rust instead of `(title: "", description: nil, imageData: nil)` (pairs with `D7` to fix `R1`).
   - **Dispatch `LPMetadataProvider.cancel()` onto `@MainActor`**, and harden `LinkMetadataHostGuard` (`S17`): require `http`/`https` scheme, strip all trailing dots, strip IPv6 `%zone`, reject/parse legacy IPv4 literals via `inet_aton`, block `100.64.0.0/10`, `224.0.0.0/4`, `240.0.0.0/4`, `ff00::/8`, and `.internal` / `metadata.google.internal` / `metadata.goog`.
   - Deduplicate `LinkPreviewView` ([LinkPreviewSupport.swift](../Sources/AppleServices/LinkPreviewSupport.swift#L45-L134)) into one struct + `Coordinator` with tiny UIKit/AppKit conformances, seeding `lastURL`/`lastMetadataState` to stop double `metadata` assignment on mount.

---

### D5 · `BrowserViewModel` Explicit State Machines, Single Cache & Pure Mutations

**Eliminates:** `C5`, `C1` (`S5`–`S11`, `S21`–`S24`, `I7`, `I17`).  
**Net LoC:** −880 / +428 = **−452** (2,654 + 411 → ~2,613, split into 4 focused files: `BrowserViewModel.swift`, `+Search`, `+Preview`, `+Mutations`).

```mermaid
stateDiagram-v2
    [*] --> unstarted
    unstarted --> active : "onAppear / resume"
    active --> suspended : "suspend() — flush delete, cancel reads, keep editSession"
    suspended --> active : "resume(contentRevision) — refresh if stale"
    active --> active : "resetForDisplay() — Mac panel hide/show, clears editSession"
```

1. **Explicit `Lifecycle` (`unstarted | active | suspended`)** replacing `hasAppliedInitialSearch: Bool`:
   - `suspend()` (iOS background) flushes pending deletes, cancels in-flight reads, folds `.loading(req, prev, _)` back to `prev.map(.loaded) ?? .idle(req)` (setting `lastLoadedContentRevision = nil`), and **preserves `editSession` and `selectionState`** (`I7`).
   - `resetForDisplay()` (macOS panel hide/show) passes `latestKnownContentRevision` (not raw `contentRevision`, fixing `S21`) and clears `editSession` (unless `.saving`).
   - `refreshCurrentRequestAfterMutation()` and `showSavedNotification` check `lifecycle == .active`; when `.suspended`, they only set `lastLoadedContentRevision = nil` (`S6`).
   - `applySearchOutcome(.cancelled)` does **not** retry unconditionally: guard `lifecycle == .active` and cap at 1 retry (only if triggered externally; revoked stores now return `.failure` per `D1`).
2. **`PreviewExecution?` (mirroring `SearchExecution`)** replacing the 5 loose optionals (`activePreviewRequest`, `previewTask`, `prefetchTask`, `previewSpinnerTask`, `metadataTask`):
   - Cancel in `submitSearch` when request or `targetContentRevision` changes (`S24`).
   - Unify `refreshSelection` (91 LoC) and the 4 copy-pasted branches of `loadSelectedItem` into `cachedPayload(for:)` + `presentSelectedPayload(_:origin:request:phase:)`. Keep the `.image` stability fast path only when `itemMetadata` matches and `contentRevision` is unchanged; transition to `.none` (not stranded `.loading`) when `itemApplyingPendingMutation` returns `nil` (`S10`).
   - Add `SelectionState.withPreviewLoadPhase(_:)` replacing both 35-line nested switches in `cancelPreviewSpinner`/`schedulePreviewSpinner`.
3. **Single bounded `PreviewCache(capacity: 32)`** replacing `prefetchCache` (0 external readers) and `previewPayloadsByItemId` (fixes stale-tag split cache `S9` and unbounded image RAM during arrow-key browsing). Add `ItemMetadata.withTags(_:)` replacing 3 field-by-field copies.
4. **Token-keyed `MutationExecution` & pure optimistic overlays:**
   - Add `let id = UUID()` to `DeleteTransaction`. Fold `pendingDeleteTask` + `mutationExecution` into `enum MutationExecution { case idle, pendingDelete(id: UUID, Task<Void, Never>), running(id: UUID, Task<Void, Never>) }`; clear only when `currentID == id`.
   - Shared `runMutation(id:work:onComplete:)` drops 4 duplicate blocks and 7 redundant `await MainActor.run` hops.
   - Make `responseApplyingTagMutation` pure and compute `totalCount: max(0, response.totalCount - (response.items.count - updatedItems.count))` (fixes `S8`). Merge `applyOptimisticDelete`/`responseHidingDeletedItems` and `updateDisplayedResponseForItem`/`responseApplyingTextSave`.
   - Scope `cancelPreviewWork()` strictly to mutations deleting `selectedItemId` (never when deleting/tagging an unrelated item, `S10`).
   - In `finishTextSave` failure, restore `transaction.draft` *only* when `editSession` still matches `(transaction.itemId, transaction.draft)` — never overwrite item B's draft or an explicit discard (`S11`).
   - During the 4s `.deleting(.pending)` undo window, queue/chain a single follow-up tag or text save after flushing the pending delete (instead of silently no-oping, `S23`).
   - **Keyed snackbar dismissal:** `showSnackbarNotification: (NotificationRequest) -> UUID`, `dismissSnackbarNotification: (UUID) -> Void` — stops `commitPendingDelete()` from dismissing a newer `"Copied"` or error toast on both Mac and iOS (`I17`, `M3` sibling).
   - Use `TaskSlot` (`D2`) for `itemAction` (also applying `itemApplyingPendingMutation`) and `pendingFilterSurfaceTask`. Require `!itemIds.isEmpty` before moving `.suggestion` → `.results` on Down (`S22`).
5. **Cleanup & `@ObservationIgnored`:**
   - Replace `pendingMatchedExcerptItemIds` + `resolvedMatchedExcerptsByItemId` with `[String: ExcerptEntry]` (`pending | ready(MatchedExcerpt) | unavailable`) so unavailable excerpts aren't re-requested on scroll.
   - Mark all ~18 private task/counter/cache `var`s `@ObservationIgnored`.
   - Delete 0-caller-in-`Sources/` `clearAll()` + `ClearTransaction` + `.clearing` (72 LoC), `LoadedBrowserContent` (1-field wrapper around `BrowserSearchResponse`), `setActionsOverlayState`, `selection` alias, `hasSearchInFlight`, `BrowserSearchResponse.firstItem`, `TagMutationTransaction.init(itemId:)`, and redundant `BrowserContentState.items`/`firstPreviewPayload` switches.

---

### D6 · `SyncEngine` Single Execution State Machine, Unified Upload & Safe Transport

**Eliminates:** `C7`, `C2`, `C4` (`S1`–`S4`, `S12`–`S15`, `S25`, `S26`).  
**Net LoC:** −936 / +575 = **−361** (2,338 → ~1,977, split into `SyncEngine.swift`, `SyncRecordCodec.swift`, `CloudKitSyncTransport.swift`, `SyncBackoff.swift`, all inside `#if ENABLE_ICLOUD_SYNC`).

```mermaid
stateDiagram-v2
    [*] --> idle
    idle --> runningLoop : "start()"
    idle --> runningOneShot : "runBackgroundSyncCycle()"
    runningOneShot --> idle : "cycle done"
    runningOneShot --> runningLoop : "start() (chains after oneShot)"
    runningLoop --> stopping : "stop() (cancels task, resets wake)"
    runningOneShot --> stopping : "stop()"
    stopping --> idle : "task exits"
    stopping --> runningLoop : "start() (chains after predecessor)"
    idle --> suspended : "prepareForSuspend()"
    runningLoop --> suspending : "prepareForSuspend()"
    runningOneShot --> suspending : "prepareForSuspend()"
    stopping --> suspending : "prepareForSuspend()"
    suspending --> suspended : "task exits (all waiters resumed)"
```

1. **Delete `SyncCycleAdmission` (105 LoC `NSLock`):** `SyncEngine` is already `@MainActor`. Adding `runningOneShot(id: UUID, task: Task<BackgroundSyncResult, Never>)` to `CoordinatorExecution` strictly serializes `runBackgroundSyncCycle()` with `start()` and makes headless cycles cancellable/joinable by `prepareForSuspend()` (`S4`). Make `performCompaction()` `private` (0 external callers). Add `deinit` removing `accountChangeObserver`.
2. **Explicit `WakeState`:** replace `pendingWake: Bool` + `wakeContinuation` with `enum WakeState { case idle, signaled, waiting(id: UUID, CheckedContinuation<Void, Never>) }`. Reset to `.idle` in `start()`/`stop()`; guard `sleepTask` with `!Task.isCancelled` and matching `id` (`S12`). Resume any remaining `coordinatorCycleWaiters` in `coordinatorDidFinish` and handle caller cancellation.
3. **End-to-end cancellation & no zombie status:** call `try checkCycleActive(executionID)` before every phase (0–9) and every upload chunk; `updateActiveState(for: executionID)` **never** promotes `.idle`/`.unavailable` → `.active` (`S3`). Catch `CancellationError` cleanly without bumping backoff or setting `.error`.
4. **Hoist non-UI state:** move `MaintenanceState` and `BootstrapState` to `@ObservationIgnored` properties (stops spurious `@Observable` updates when `lastCompactionDate` changes); drop `ActivityState` (duplicates 5 of 7 `SyncStatus` cases) and `IndexMaintenancePass` (`SyncIndexActivity?`); deduplicate `lastCloudCleanup` writes. Reset `bootstrap = .needsZone` in `handleAccountChanged`.
5. **Unified chunked upload preserving `Error` (`S1`, `S2`, `S13`, `S25`):**
   ```swift
   struct UploadBatch { let records: [CKRecord]; let tempFiles: [URL] }
   enum UploadOutcome { case ok, retryableFailure(Error), permanentFailure(Error) }
   ```
   - `makeUploadBatch` builds per 400-record chunk and cleans up `tempFiles` in `catch` (no leaks on mid-loop throw).
   - `uploadChunked` aborts later chunks on `operationError` **only** when it is *not* a `CKError.partialFailure` whose per-record errors were all idempotent successes (`.serverRecordChanged`); fails if `missingRecordCount > 0` even when `operationError == nil` (`S2`).
   - Single `handleSyncFailure(_ error: Error)` for events, snapshots, *and* cloud cleanup: unwraps `partialFailure`, runs `handleZoneGone`, checks `isNotAuthenticatedError`, passes the **real `CKError`** to `SyncBackoff` (reviving `.quotaExceeded` 300s, `retryAfterSeconds`, `.serverResponseLost`, plus `.zoneBusy`, and applying max backoff to `.permanentFailure`), and surfaces localized `userVisibleSyncError(error)` (`S1`, `S13c-d`).
6. **Phase 1/3/4/9 & token fixes (`S13a-b`, `S15`, `S26`):**
   - Deduplicate the 3 `performFullResync()` blocks and **fall through** to Phases 6–7 (uploads) instead of returning `.synced` early.
   - Track `downloadIncomplete` on `.partialFailure` so Phase 9 never reports `.synced` or resets backoff.
   - Loop or `signalWake()` on `changes.moreComing` and `IndexMaintenanceOutcome.moreRemaining`.
   - Call `setZoneChangeToken(Data)` vs `clearZoneChangeToken()` (no ambiguous `nil`, paired with `D7`); in `fetchAllCloudRecordsForFullResync`, only overwrite `finalChangeToken` when `changes.newToken != nil`; treat a corrupt stored token as triggering full resync; call `onContentChanged?()` before throwing on `tailEventsDeferred > 0`.
   - Use `UInt32(exactly:)` / `UInt64(exactly:)` / `Int64(exactly:)` instead of trapping casts (`S15`).
7. **Safe, cancellable `CloudKitSyncTransport` (`S14`):**
   - Protect `CKOperation` callback accumulators with `OSAllocatedUnfairLock`.
   - Wrap all 3 operations in `withTaskCancellationHandler { ... } onCancel: { operation.cancel() }`.
   - Check `(error as? CKError)?.code == .changeTokenExpired` (checks `CKErrorDomain`!).
   - Replace `SyncZoneChangeResult` bool/optional bag with `enum SyncZoneChangeOutcome { case page(events: [CKRecord], snapshots: [CKRecord], token: CKServerChangeToken?, moreComing: Bool), tokenExpired, failure(Error) }`, and unify `saveRecords`/`deleteRecords` via `modifyRecords`.
   - Short-circuit `extractBase64Bundle` when `!jsonString.contains("_base64") && jsonString.utf8.count <= 512 * 1024` without decoding 50 MB just to validate; write `blobBundleAsset` temp files with `.completeFileProtectionUntilFirstUserAuthentication` on iOS.
8. **`>1 MB` text `CKAsset` syncing — zero schema change (`Q8`, resolved — not deferred):**
   - [SyncEngine.swift](../Sources/AppleServices/SyncEngine.swift#L1770-L1812) `setJSONValue` writes `entry.base64Value` back into any `""` placeholder **without** checking that the string is base64. Reusing the existing `blobBundleAsset` (`BlobBundle`) wire format (keeping the JSON key `base64Value` for wire compatibility) is therefore **100% readable by already-shipped clients** with no CloudKit schema migration.
   - When `jsonString.utf8.count > 512 * 1024`, also externalize every JSON string value `> 64 KiB` into `BlobBundle` (leaving `""` in the inline JSON); if the stripped JSON is still `> 768 KiB` (e.g., a huge list of medium strings), run a second pass at `> 256 B` (and fail with a descriptive permanent error if even stripped keys exceed `768 KiB`).
   - Switch `uploadSnapshots` ([SyncEngine.swift](../Sources/AppleServices/SyncEngine.swift#L1873)) from `.changedKeys` to **`.allKeys`** — `makeSnapshotUploadBatch` (`:1838-1851`) already sets every `ItemSnapshot` field, and `.allKeys` guarantees `record[blobBundleFieldName] = nil` actually clears the old remote `CKAsset` (preventing a stale 2 MB string or deleted image from re-injecting into a field later edited to `""`).

---

### D7 · `purr` `IndexerLifecycle`, Unified `mutate` Transaction, Typed FFI & SQL Helpers

**Eliminates:** `C4`, `C6`, `C1`, `C2` (`R1`, `R2`, `R5`, `R12`–`R14`, `R17`, `R18`, `R20`–`R25`).  
**Net LoC:** −942 / +520 = **−422**.

1. **Explicit `IndexerLifecycle` + scoped `write_batch` ([indexer.rs](../purr/src/indexer.rs#L785-L943)):**
   ```rust
   enum IndexerLifecycle {
       Open { index: Index, reader: IndexReader, fields: IndexFields },
       Suspended,
   }
   // RwLock<IndexerLifecycle> + write_lock: Mutex<()>
   pub fn write_batch<T>(&self, f: impl FnOnce(&mut IndexBatch<'_>) -> IndexerResult<T>) -> IndexerResult<T>;
   ```
   - `write_batch` calls `writer.rollback()` + `wait_merging_threads()` on `Err` (no more leaked `delete_all_documents()` committed by a later save, `R13`!), and `commit()` + `wait_merging_threads()` + `reader.reload()` on `Ok`. `clear()` routes through `write_batch` (no leaked writer lock!).
   - `suspend()` swaps to `Suspended` and drops `reader` + `index` **without** calling `reload()` — releasing `MmapDirectory` FDs and making writer-after-suspend return `IndexerError::Suspended` (impossible to re-acquire).
   - `phase_one_recall` grabs `let searcher = self.searcher()?;` and drops the read guard immediately (stops blocking `commit()` behind 5-batch searches).
   - `Indexer::inspect` maps `reader_builder().try_into()` errors to `RebuildRequired`; `inspect_bootstrap` also rebuilds when `db_count == 0 && doc_count > 0` and uses a single-connection `Database::inspect_count` (not an 8-connection pool with 64 MB `mmap_size` each).
2. **Eliminate lost wakeup & `SQLITE_BUSY`:**
   - Replace `SearchCompletionCell` ([store.rs](../purr/src/store.rs#L267-L293)) with `tokio::sync::watch::channel<Option<Result<SearchOutcome, ClipKittyError>>>(None)` — zero lost wakeups, and dropping the sender on panic wakes waiters with `RecvError` (`R5`).
   - Move `build_empty_query_result` and `build_search_result` (`search_service.rs:34-43, 80-81`) inside `spawn_blocking`.
   - Set `PRAGMA busy_timeout = 5000;` in `Database::open` and take `self.mutation.lock()` on all 5 sync-state writers (`R17`).
   - Clear `HighlightAnalysisCache` on `clear()`, `delete_item()`, and `prepare_for_suspend()` (`R18`).
   - Fix `fetch_items_by_ids_interruptible` to map `OperationInterrupted` across `prepare`/`collect`/`populate_child_content` and guard against interrupting a recycled pooled connection (`R21`).
3. **Single transactional `ClipboardStore::mutate` (eliminates `FLAG_INDEX_DIRTY`):**
   ```mermaid
   flowchart LR
       A["admit() + mutation.lock()"] --> B["BEGIN IMMEDIATE"]
       B --> C["1. Read-model write (type-guarded)"]
       C --> D["2. If sync enabled: emit event + sync_dedup"]
       D --> E["3. Enqueue sync_index_queue"]
       E --> F["COMMIT"]
       F --> G["Best-effort drain (skip if Reset queued)"]
   ```
   - Eliminates opposite DB-then-sync vs sync-then-DB ordering, `dedupe_or_insert_and_index` skipping sync/dirty on index error, and `clear()`'s N+1 transactions.
   - **Delete `FLAG_INDEX_DIRTY`:** `index_dirty` is literally `EXISTS(SELECT 1 FROM sync_index_queue)` (fixes `R12`, where `processIndexQueue` cleared `FLAG_INDEX_DIRTY` on an empty queue without reindexing!). Also drain queued entries at bootstrap/maintenance even when sync is disabled.
   - Skip direct Tantivy write when a `Reset` row is queued (the item's `Upsert` is ordered *after* `Reset`, fixing `R14`).
   - Only emit sync events when sync is enabled (and purge `sync_events`/`sync_snapshots` on `clear()` when sync is disabled, fixing `R18`).
   - Add `AND contentType = ...` guards + `rows_affected` checks on `update_text_item`/`update_link_metadata`/`update_image_description` (`R24`). For `R23`, **do not** overwrite `items.contentHash` on `update_image_description` (for images, `contentHash` hashes `image_data` for `find_by_hash` dedup at [models.rs](../purr/src/models.rs#L73)); instead evict `item_id` from `HighlightAnalysisCache` on description update (and check `text_hash` on cache lookup).
   - `prune_to_size` (**`Q4`, resolved — exclude bookmarks**): filter `get_prunable_ids` with `WHERE id NOT IN (SELECT itemId FROM item_tags WHERE tag = 'bookmark')` (and compute `count` over unbookmarked rows, returning empty cleanly if only bookmarks remain even when `database_size() > max_bytes`). Clamp `keep_ratio` to `0.0..=1.0`, delete SQLite *before* Tantivy (inside `mutate`), rename `bytes_freed` → `deleted_count`, and avoid `max(100, ...)` over-deletion when 1 large image overflows (`R25`).
4. **Typed boundaries (eliminate `f95afc16` class):**
   - Pass `LinkMetadataState` directly through UniFFI → `Database::update_link_metadata` (drop `ResolvedLinkMetadata`, 3-`Option` reconstruction, and `title.unwrap_or("")` at [database.rs](../purr/src/database.rs#L1042) — fixes `R1` `ImageOnly` DB corruption!).
   - Replace `(Option<&ContentTypeFilter>, Option<&ItemTag>)` + `no_prior_clause: bool` with `ItemQueryFilter` + a tiny `SqlWhere` builder (`push(clause, params)`) — fixes `R2` (1–2 char bookmark search SQL syntax error at [database.rs](../purr/src/database.rs#L1581))! Drop unused `before_timestamp`. Escape `\` before `%`/`_` in `search_prefix_query` (`R20`).
   - Split `update_zone_change_token(Option<Vec<u8>>)` into `set_zone_change_token(Vec<u8>)` and `clear_zone_change_token()`; delete `SyncStore::upsert_device_state` (the sole remaining `COALESCE`-on-update, 0 prod callers).
   - Guard `user_version < 0` in migrations (`R26`).
5. **Shared SQL helpers & dead FFI removal:**
   - `const BASE_ITEM_COLS`, `query_in_chunks(conn, ids, 512, ...)` (fixes `SQLITE_MAX_VARIABLE_NUMBER` >32,766 across 13 sites in `purr` + `purr-sync`, `R22`), unified row-metadata mapper (with consistent `ltrim` and `Untagged`), lightweight non-blob projections (`substr(content, 1, 512)`, ID-only/indexable-only fetches).
   - Delete 0-caller UniFFI exports/types: `search_filtered`, `clear_index_dirty_flag`, `full_resync`, `SyncBatchResult`, `SyncCheckpointState`, `ClipKittyError::NotInitialized`, `DatabaseError::NotInitialized`, `CompactionResult.events_purged`, `DatabaseTransferFetchOutcome`, single-impl `SyncEmitter` trait, and 3× `from_stored` copies (use `TryFrom`). Unexport `apply_remote_event`/`apply_remote_snapshot` (0 Swift callers; moves `serde_json` to dev-deps).
   - **Drop unused `#[cfg(feature = "sync")]` gate (`O6`, resolved):** 41 `#[cfg]` sites + 5 `#[allow(...)]` attributes, never disabled in `nix/` or CI (the hardened build compiles out `SyncEngine` and CloudKit in Swift; `purr` still emits zero sync events when sync is disabled at runtime).
   - **Schema v2 migration (resolved — not deferred):** drop write-only `text_items`, `image_items.description`, and `link_items.url` (also updating the raw SQL in [rust-data-gen/src/main.rs](../distribution/rust-data-gen/src/main.rs#L176-L257) and [marketing.rs](../tools/xtask/src/cmd/marketing.rs#L1196-L1230) in the same PR to read/write `items.content` instead!). Replace the duplicated, non-stable `DefaultHasher` (`models.rs:238`, `purr-sync/src/util.rs:8`) with one type-prefixed SHA-256 helper (`sha2` is already in [purr/Cargo.toml](../purr/Cargo.toml#L44)), backfill `items.contentHash` in the migration, and recompute `content_hash` in `stored_item_from_snapshot` so snapshots from older peers still dedup locally (`purr-sync` never compares `content_hash` for conflict resolution).

---

### D8 · `purr-sync` Aggregate-vs-Checkpoint Split & Transactional Replay

**Eliminates:** `C7` (`R6`–`R11`, `R15`, `R16`, `R26`).  
**Net LoC:** −475 / +190 = **−285**.

1. **Stop self-echo & snapshot-before-event forks (`R6`):**
   - Insert local `event_id` into `sync_dedup` inside `append_local_event_on_connection` (same tx as `sync_events`).
   - In `apply_remote_batch`, filter events already in `sync_dedup` or covered by a snapshot's `covers_through_event` / domain version before calling `projector::apply_event` (also fixes `events_after_checkpoints` same-second UUIDv4 tie-breaking and purged-watermark replays).
2. **Separate local aggregate cache from uploadable CloudKit checkpoint (`R7`, `R9`, `R16`):**
   - Add an explicit `checkpoint_state` / `needs_upload` distinction (local emits and remote `apply_remote_event` update the *local aggregate cache* **without** marking a snapshot for upload; **only** `compactor::compact_item` and `full_resync` local-only bases emit an uploadable checkpoint).
   - Fix [compactor.rs](../purr-sync/src/compactor.rs#L85-L105): stop re-running `projector::apply_event` against the *already-advanced* snapshot! Mark uncompacted events already folded into the aggregate (`is_local = 1` or present in `sync_dedup`) as `compacted = 1` directly, and write the new checkpoint. Eliminates forever-uncompacted `TextEdited` / deleted-`ItemCreated` rows and 2-year tombstone resurrection.
   - Require `snapshot_revision` in `mark_snapshot_uploaded(item_id, revision)` (`WHERE item_id = ?1 AND snapshot_revision = ?2`, `R16`), and protect `apply_remote_snapshots` from overwriting un-uploaded local edits via scalar `snapshot_revision` alone (check pending local events / per-domain versions).
3. **Fix touch coalescing (`R8`):** When `coalesce_pending_touch_on_connection` folds Touch 2 into pending `E1`, keep `versions.touch` unchanged (do **not** bump `2 → 3` while `E1.base` stays `1`), and guard `mark_events_uploaded` against coalescing into an in-flight upload (match `(event_id, recorded_at)` or stamp an `uploading` generation).
4. **Transactional replay & honest outcomes (`R10`, `R11`, `R15`):**
   - Run `apply_remote_snapshots`, `apply_remote_event`, `retry_deferred_events`, `full_resync`, and `compact_item` on `&rusqlite::Transaction` (and `schema.rs` uses `table_has_column` instead of `let _ = ALTER TABLE`).
   - Keep `ProjectionState::PendingMaterialization` until `materialize_aggregate` (and any `ForkPlan`!) commits in the **same** transaction as `sync_dedup` — no lost forks and no `PartialFailure` silently downgrading to `Applied` on retry (`R15`). Surface `events_forked` on `SyncDownloadBatchOutcome` so fork-only batches trigger `onContentChanged?()` and indexing.
   - Preserve un-uploaded local events across `full_resync_with_tail`.
   - Gate `get_sync_device_state.needs_full_resync` by `FULL_RESYNC_ESCALATION_INTERVAL_SECS` (stops the every-cycle full-resync loop, `R10`).
   - Copy `metadata.image_data_base64` → `snapshot.thumbnail_base64` in `apply_link_metadata_updated`, store `LinkMetadataState::Failed` distinctly from `Pending`, and preserve local `FileEntry.preview` on `replace_item_preserving_id` (`R11`).
   - Make `projector` pure (use `event.recorded_at`, not `now_utc()`; set `index_dirty: true` on `ItemTouched`; skip fork when `new_text == current`; fix `fork_from_text_edit` bookmark/`content_type` consistency).
   - `defer_event`: `ON CONFLICT DO UPDATE` preserving original `deferred_at` (so 7-day aging works). `ItemEvent::from_stored`: return `Err` on corrupt JSON for *known* `payload_type`s (don't swallow as `Unknown` and dedup forever). Use `saturating_sub` on timestamps (`compactor.rs:53, 61`).
5. **Deduplication & dead code:** extract `row_to_event` (4× → 1), `row_to_snapshot` (3× → 1), `check_live_version` in `projector.rs` (6× → 1), merge `apply_remote_event`/`retry_deferred_events` persistence, remove dead `load_aggregate` / `persist_local_aggregate_on_connection` fetches, and delete 0-caller methods (including unsafe `fetch_purgeable_cloud_event_ids` which skipped `s.uploaded = 1`, `purge_retained_events`, `delete_events_by_ids`, `checkpoint_state`, `is_snapshot_uploaded`, `enqueue_index_reset`, `clear_{projections,deferred_events,dedup}`, `CheckpointState`, `SYNC_MIN_COMPATIBLE_VERSION`, `payload_size`).

---

### D9 · `purr` Search/Ranking Bounds, Unification & `perf-log` Removal

**Eliminates:** `C10`, `C2` (`R3`, `R4`, `R19`, `R26`, `R27`).  
**Net LoC:** −657 / +150 = **−507** prod *(plus −110 dead inline test in `D12d`, and optional −546 prod / −113 test in `O1`)*.

- **Bound `choose_best_alignment` (`R3`):** skip 0-weight punctuation tokens from branching, add branch-and-bound + a hard node budget (e.g., 4,096) with a deterministic greedy/beam fallback when exceeded (or `Q > 6`), and delete `choose_best_alignment_recursive_fallback` ([alignment.rs](../purr/src/ranking/alignment.rs#L98-L236)). Eliminates `O(9^Q)` URL-query hangs that block `prepare_for_suspend()`.
- **Eliminate release-abort overflows (`R4`, `R26`):** widen `query_weight` sums from `u16` to `u32` (using `chars().count().min(255)` instead of UTF-8 byte length), use `saturating_add` in `compute_match_class_score`, and `saturating_sub` on `now - timestamp` in `search_admission.rs:148` and `policy.rs:311`.
- **Unicode & large-clip fixes (`R19`, `R27`):** clamp snippet highlights against `normalized_snippet.chars().count()` (not `.len()` bytes); make `utf16_offset_table` O(1) for ASCII and a single streaming scan up to `max(end)` for non-ASCII, remapping `initial_scroll_highlight_index` when OOB ranges drop; `break` past `max_chars` in `normalize_snippet_with_mapping_ws`; apply `highlight_scan_window` in `short_query_highlights`; check `budget.try_charge` *before* `fold_str`; preserve `has_trailing_whitespace` in `SearchQuery::parse`; pass `is_chunk_start_at_doc_start` so chunk #47 can't win `ContentPrefix`; strip `^` consistently for preview highlight; align `File` cache-hit/miss text; run `DiacriticFoldFilter` without prior `LowerCaser` (fixes `'İ'`; bump `INDEX_VERSION`); cap/dedup `encode_word_match_signals`.
- **Unify duplicates:** 4 tokenizers → 1 (`tokenize_doc_spans` + ASCII fast path); 2 highlighters → 1; 3 ASCII case-insensitive helpers → 1; `TypoClass` → `FuzzyEditKind`; `CachedMatchContext` struct reusing `Arc::clone`; remove dead `ExactnessSignals` zero-cost fields, `PreviewHighlightLimit`, `FuzzyMatch`, and magic `u8` → `PrefixPreferenceBand` round-trip.
- **Drop `perf-log` (327 prod LoC + 1 `Cargo.toml` line):** 0 external references, never compiled in CI, duplicates 5 scoring functions.
- **Trim `purr/Cargo.toml`:** remove unused `serde` (0 uses), replace `once_cell` with `std::sync::LazyLock`, move `serde_json` to `[dev-dependencies]`, trim `tokio` from `full` to `["rt-multi-thread", "sync"]` (and drop `rand`/`anyhow`/`clap` if `O1` is taken).

---

### D10 · iOS UI State Machines, `iOSPasteboardMonitor`, Drag Fixes & Dead Code

**Eliminates:** `C8`, `C5` (`I4`, `I6`, `I8`, `I10`, `I11`, `I18`, `I22`–`I26`).  
**Net LoC:** −769 / +235 = **−534** *(includes `O2` single-item drag collapse)*.

1. **Explicit `BrowsingChrome`, `FeedSelectionState`, and single `Sheet`:**
   ```swift
   enum BrowsingChrome: Equatable {
       case idle
       case addMenu
       case filterMenu
       case importingPhoto
       case searching(focusToken: UUID?) // nil = open without popping keyboard
   }
   enum FeedSelectionState: Equatable {
       case inactive
       case active(Set<String>)
   }
   enum HomeSheet: Identifiable {
       case settings
       case composingText(TextDraft)
       case permissionFlow(resumeInDoneState: Bool)
   }
   ```
   - Replaces `isSearchActive` + `barPresentation` + `searchFocusRequestID` + 2 `onChange` reset hooks + `showPermissionFlow` + `permissionFlowResumesInDoneState` (eliminating sibling `.sheet` collision, `I24`).
   - `FloatingSearchInput`: set `focusToken = UUID()` only on explicit search-button tap (never on resume or pop from `PreviewScreen` when keyboard was dismissed); retry `becomeFirstResponder()` on `updateUIView` when `.awaiting` and window is active; resign in `dismantleUIView` and when entering selection mode; guard `field.markedTextRange == nil` for CJK/IME.
   - `adaptiveActionBar` / `NativeRailSearch`: remove the duplicate nested `ActionBarPlacementReader` and avoid `switch placement` wrapping `content` in `_ConditionalContent` (prevents destroying `ScrollView`/`TextPreviewView` on iPhone Duo fold or Split View resize).
   - `DockedKeyboardAvoidance`: attach `.avoidsOnlyDockedKeyboard()` *outside* `RootView` and `TextComposerView` (so `@Environment(\.dockedKeyboardInset)` is read by descendants, not the same `body`, fixing `I6`), and apply the inset in `.vertical` placement too.
2. **`PreviewScreen`, `TextPreviewView`, `CardView` & `ClipboardPermissionFlow`:**
   - `PreviewScreen`: single `private var currentItem: ClipboardItem?` guarding `item.itemMetadata.itemId == itemId` (fixes wrong-item Share/Bookmark/Copy/Open, `I4`); handle `.suspendedDirty` consistently (show Save/Cancel, copy draft or clarify); re-select/show retry instead of `Color.clear` on selection drift; surface feedback when `deleteItem` returns `false`; deduplicate 3× `ScrollView` card wrapper; add missing `actionBar` `.accessibilityLabel`s; use `ItemIcon.colorSwatch(rgba)` instead of `color(from hex:)`.
   - `TextPreviewView`: resign first responder (or track a `discardRevision`) on Cancel so discarded text reverts immediately (`I8`); clear `NSTextRange`s safely against the current document range; use `adjustedContentInset` and verify `currentItemId` in `scrollToHighlight`.
   - `CardView`: keep `ExternalCopyDragHost` mounted with `isEnabled: !isSelectionMode` (stops destroying every card's `UIHostingController` and re-fetching images on selection toggle, fixing the slide animation!); fix `SelectionMarkerStyle` `_ConditionalContent`; use `storedURL` (not `displayExcerpt.text`) for "Open Link"; stop using `.fill` in `CardLinkPreview` (overflows `JustifiedCardRow`); gate `ImageLoadActivity` + `PendingImagePlaceholderCount` behind `#if ENABLE_TEST_FIXTURES` with an `inFlightCount > 0` guard.
   - `ClipboardPermissionFlow`: set `settings.autoAddFromClipboard = true` on completing the flow, clear `permissionFlowResumePending` on swipe-dismiss (`onDismiss`), and perform an actual pasteboard read (not skipped by empty/concealed preflight) in `requestPasteAccessOnce()` (`I10`).
   - `SourceAppIcon`: match bundle-ID/word boundaries instead of raw substrings (`"word"` currently matches `1password` / `com.apple.Passwords`; `"arc"` matches `archiveutility`).
3. **Collapse drag stack to single-item & fix transfer lifetime (`I11`, `O2` resolved):**
   - Replace the 302-line multi-item `DragItemProvider.TransferSession`/`TransferState` (FIFO semaphore, 50-item/aggregate-byte tracker, `_onWaiterDequeued`) and `ExternalCopyDragPayload` multi-item dedup/cap with a ~45-line `SingleItemDragLoad` holding one memoized, cancellable `Task<ClipboardItem?, Never>` backed by `repository.fetchTransferItem(id:)` (Rust already enforces per-item byte limits) and running `ImageIOInspector` validation on `BoundedWorkQueue`.
   - Implement `dragInteraction(_:sessionDidTransferItems:)` and keep the payload/lease alive across `didEndWith: .copy` (only finish immediately on `.cancel`/`.forbidden` or lease expiration).
   - Register `NSItemProvider` representations in **decreasing fidelity order** (`image` → `url` → `plainText`/`utf8PlainText`; currently inverted at [DragItemProvider.swift](../Sources/iOSApp/Helpers/DragItemProvider.swift#L415-L468)).
   - Delete dead `ad4f137b` leftovers: `HomeFeedView.makeExternalDragPayload` (29), `ExternalCopyDragInteractionView` (39), `boundedUniqueItemIDs` (6), `cancelOutstandingLoads` (7), `onRepresentationLoad` (7), and test-only `ExternalCopyDragPayload` inits / `ContentKind.unknown` (34). Keep `ExternalCopyDragHost` mounted with `isEnabled: !isSelectionMode` (preserves reliable `UIBackgroundTask` leasing on full-screen cross-app drops without recreating `UIHostingController`s on selection toggle).
4. **`iOSPasteboardMonitor` explicit state machine (`I18`):** collapse 11 mutable fields into `enum Lifecycle { case idle, monitoring(polling: Task<Void, Never>?, observer: NSObjectProtocol?), stopped }`, `enum PendingCheck { case none, normal, forced }`, and `struct RetryBudget { let generation: Int; var pollsRemaining: Int; var retriesRemaining: Int }?`. Poll **only** while `isEnabled()` and `.active`; don't `force: true` an already-attempted generation (stops paste-prompt storm on denial).
5. **Other dead `56edf731` / test leftovers:** remove 6 unreachable `iOSSyncStatusPresentation.Phase` cases (`SyncStatusButton.swift`), test-only `canRequestSync`/`requestSync`/`handleRemoteNotification`/`performScheduledSync`, `ToastMessage.clipboardEmpty`, `FeedSelectionState.deselect`, and `PreviewScreen`'s dead `--use-simulated-db` hook (18 LoC). *(Verify `ClipKittyShortcutsPackage` against `Metadata.appintents` before touching it — see `af164565`.)*

---

### D11 · macOS Panel, Snackbar, `BrowserTextPreview`, Menus & Shared Polish

**Eliminates:** `C9`, `C4`, `C5` (`M2`–`M5`, `M9`–`M14`, `M16`–`M19`, `I12`, `T3`).  
**Net LoC:** −1,734 / +812 = **−922** *(plus 286 LoC removed from `.hardened` by gating `BrowserFilePreview`, and −9.8 MB duplicate fonts)*.

1. **`FloatingPanelController` + `PanelKeyMonitor` (−95 net):**
   ```swift
   private enum PanelState {
       case hidden
       case visible(previousApp: NSRunningApplication?, statusItemFallback: Task<Void, Never>?)
       case dismissing(id: UUID, outcome: DismissalOutcome)
       case completingSelection(id: UUID, intent: SelectionIntent, task: Task<Void, Never>)
   }
   private enum CommandBadgeState { case hidden, pending(Task<Void, Never>), visible }
   ```
   - Collapses `.preparingPaste` + `.copyingPasteForAppWindow` + `copyOnlyItem` into one parameterized `SelectionIntent` (`.paste(targetApp:)` | `.copyOnly`).
   - Cancels `statusItemFallback` in `show()`/`toggle()`/`beginDismissal()`; uses `.focusLoss` destination; re-keys panel if `show()` is called while `.visible` and `!panel.isKeyWindow`; handles Control+click in `statusItemClicked`.
   - Removes `show()`'s unconditional `layer?.removeAllAnimations()` (which stripped dismissal animations when dismissed mid-spring).
   - Flips `isPanelVisible = false` and clears `CommandBadgeState` in `beginDismissal` (not 100ms later in `completeDismissal`). Moves `isPanelVisible`/`displayVersion` out of `ClipboardStore` into the panel layer.
   - Reads the *emitted* `scale` from `$textScale` (fixes `willSet` off-by-one `M11`), updates `panel.setContentSize` + constraints without recreating `NSHostingView`, and clamps to the target (pointer's) screen.
   - `PanelKeyMonitor` (with `deinit` removing `NSEvent` monitors): checks `event.window === panel`, cancels `CommandBadgeState` on **any** `keyDown` (fixes chord leak) as well as `flagsChanged != .command` and dismissal, and owns the single `⌘1–9` path (deleting `BrowserView.handleNumberKey`). Use `TaskSlot` for `BrowserView.setFocus`.
   - `AppDelegate` auxiliary windows (`M5`): match `=== welcomeWindowController?.window` and `else if === settingsWindow` (never bare `else`) inside `MainActor.assumeIsolated`, clear `window?.delegate = nil` before `close()` in `WelcomeWindowController`, and derive activation policy from `settingsWindow != nil || welcomeWindowController != nil`.

2. **`SnackbarWindow` single-slot state machine (−210 net):**
   ```swift
   private enum Slot: Equatable {
       case nudge(SnackbarItem)
       case progress(id: UUID, InfoKind)
       case notification(id: UUID, NotificationKind)
   }
   private struct Presented {
       let slot: Slot; let window: NSPanel; let anchor: Anchor; var dismissTask: Task<Void, Never>?
   }
   ```
   - Replaces 3 independent `NSWindow?`s (no overlapping windows, no 3× `NSHostingView` boilerplate, no 1 Hz rebuild when `slot` is unchanged).
   - Derives `window.ignoresMouseEvents = !item.isInteractive` — makes an unclickable `LaunchAtLoginNudgeView` **unrepresentable** (`M3`).
   - Token-checked `dismissNotification(id:)` / `dismissProgress(id:)`; `onAction` dismisses `id` *before* calling `action()`.
   - Uses non-activating `NSPanel` at `.popUpMenu`/`.statusBar` on the pointer's screen. Removes the 1s polling loop (evaluate on `show()` now that `ContentView` renders `.rebuildingIndex` inline).
   - Merges `SnackbarScheduler` (124) + `SnackbarCoordinator` (59) into ~90 LoC using a plain `struct SnackbarInputs` (instead of a 10-property protocol), checks `LaunchAtLogin.shared.enable()`'s `Bool` return, and deletes unreachable `handleInfoDismiss`/`lastInfoDismissDate`/`cooldownAfterInfo`.

3. **`BrowserTextPreview` (1,036 → ~776, −260 net):**
   - Move scroll/layout/highlight logic onto `Coordinator` (wired once in `makeNSView`; stops capturing `self.text` up to 10 MB in closures).
   - Replace 7 `last*` fields with `struct RenderedInputs: Equatable` (including `initialScrollHighlightIndex` and `scrollBehavior`).
   - Replace 6 scroll-tracking fields + 5× copy-pasted retry blocks + 3× `CATransaction` blocks with `enum ScrollState { case idle, scrolling(target: ScrollTarget, task: Task<Void, Never>, budget: TrackingBudget?) }` using `ContinuousClock` and a shared retry cap for KVO and viewport callbacks.
   - Skip `scroll()` while `isEditing` (fixes first-keystroke jump to top, `M4`); clear `previousMatchRanges` *before* resetting `currentMatchRanges` on item switch; update font in place on width change; fix auto-scale floor `max(1.0, min(1.5, rawScale) * 0.95)`; provide a dedicated `UndoManager` via `undoManager(for:)` (`M18`); delete dead `TextPreviewContent`, `documentHeight(for:)`, `lastRenderedText`, `refreshHighlightDisplay`, and `onCmdK`.

4. **Menus, shortcuts & browser caches (−165 net):**
   - `DeleteItemShortcutSetting.browserShortcut` returns `Shortcut?` (`nil` when `.disabled`, no bare Backspace hijack `M2`!); expand `reservedBrowserActionShortcuts` with `⌘K`, `⌘S`, `⌘Z`, `⌘1–9`; remove unconditional `.onKeyPress(.delete)` in `BrowserSearchBar`.
   - Delete 1:1 `BrowserActionItem` mirror; extend `BrowserViewModel.BrowserAction` with explicit `pasteMode` and `deleteShortcut` parameters (no hidden singleton reads); use stable non-localized accessibility IDs; drop redundant `onConfirmDelete`; close `⌘K` popover on repeat `⌘K` and refocus search after bookmark.
   - Unify 3 `NSCache` image decoders (`ImagePreviewCache`, `FilePreviewImageCache`, `RowThumbnailCache`) → 1 `CachedAsyncImage` with `totalCostLimit` and `DecodeState` (fixes corrupt-image infinite spinner!). Unify 3 icon lookups → `WorkspaceIconCache`. Replace unbounded `FileTextPreviewHighlightCache` dictionary with `NSCache`. Delete dead `SpinnerState`/`poi`/`BannerBackgroundModifier`. Gate `BrowserFilePreview` (`:37-322`) under `#if ENABLE_FILE_CLIPBOARD_ITEMS`.

5. **`MacPlatform` (−15 net):**
   - `AccessibilityPermissionMonitor`: replace manual `start()`/`stop()` ref-counting (leaks when `NSWindow` close skips `onDisappear`) with structured `pollWhileVisible() async` via `.task {}`; guard `guard next != status else { return }`; mark internals `@ObservationIgnored`.
   - `PasteboardMonitor`: collapse `pollingTask` + `sleepMonitoring` + `wakeContinuation` into `enum RunState { case stopped, running(...) }`; make `start()` idempotent; add `deinit`; probe `[.png, .tiff]`; reuse `PasteService` type constants.
   - `AppActivationService`: exclude `ProcessInfo.processInfo.processIdentifier` (fixes self-paste `M16`).
   - `PasteService.writeFiles`: write all URLs via `writeObjects` / per-file `NSPasteboardItem` (not just `urls.first`, `M17`).
   - `LaunchAtLogin`: call `refreshState()` on view appear and `didBecomeActiveNotification`.

6. **Shared cross-platform polish — no Settings UI merge (−177 net):**
   - **Fonts (`M10`):** move `AppFontFace` (`custom(String, size)` | `system(PreviewFontPreference, size)`), `registerBundledFonts`, and `Font.withWeight` into [FontPreferences.swift](../Sources/Shared/FontPreferences.swift). Delete `FontManager.sansSerifName`/`monoName` and `AppSettings.previewFontName` (no more private `".AppleSystemUIFont"` strings!). Point both targets at one `Fonts/` directory (−9.8 MB). Pass `@Environment(\.dynamicTypeSize)` into iOS `AppFont` so `.system` fonts live-update.
   - **`StorageBarView` (`M9`, `I12`):** change `limitGB: Binding<Double>` to `limitGB: Double` + `onCommit: (Double) -> Void` with an internal `@State private var draftLimitGB: Double?` during drag. Both Mac and iOS persist *only* after the user confirms a shrink — fixes unconfirmed-prune data loss on both platforms and stops 13-key `UserDefaults` writes per drag tick.
   - **`UserDefaults` (`T3`):** use `defaults.register(defaults:)` + `defaults.bool(forKey:)` in both `iOSSettingsStore` and `AppSettings` (fixes `NSArgumentDomain` `"-iOSGenerateLinkPreviews NO"` returning `nil` → `true`!). Switch `AppSettings` to per-key `didSet` (drop dead `isInitializing` and 13-key `save()`), injectable `defaults:`, and migrate `AppRuntimeState` (and optionally `AppSettings`) to `@Observable` (eliminates `willSet` and untracked `pasteMode` reads).
   - **Sparkle & `GeneralSettingsView` (`M13`, `M14`):** reuse `SparkleUpdater.UpdateCheckState` directly (drop duplicate enum + 6-case switch); don't suppress errors on user-initiated checks or render unchecked `.idle` as `"Up to date"`; reset `forceInstall = false` in `showUpdateNotFoundWithError`; single `UserDefaults` owner; don't call `setUpdateChannel` (which resets the update cycle) on every launch. Run `checkAttestation` lazily off-main when About expands (and stream `Utilities.sha256(of:)`), separate from `checkICloudAccountStatus()`. Allow turning `syncEnabled` *off* when iCloud is unavailable.
   - **Small shared/Mac cleanups:** move `RowPresentation.displayExcerpt` and `Color(rgba:)` to `Shared`; unify `RadioOptionRow` and fix `AppearanceSettingsView` `Option.id = UUID()` (use `rawValue`); delete dead `AppDelegate` `--search` / `clipboard-screenshot.sqlite` (15 LoC) and `ClipKittyRust.swift` `FileStatus.toDatabaseStr()`; fix `ErrorReporter` (log `underlying`, forward `file:line:`), `Utilities` (`bytes.magnitude`), `Utf16HighlightRange.nsRange` underflow guard, `BrowserFilterCatalog` rejecting `.files` when disabled.

---

### D12 · Build Flags, `Project.swift`, `tools/xtask` & `Tests/`

**Eliminates:** `C10` (`T1`–`T8`).  
**Net LoC:** `Project.swift`+privacy **−115**, `xtask` prod **−629** *(includes removing `SimHangSampler`, −179)*, `Tests/` + Rust dead test helpers **−520**.

- **`D12a` · `Project.swift`:** delete dead `CLIPKITTY_HARDENED` (0 uses); derive `IOSBuildVariant.compilationConditions` from `Capability`; collapse 4 duplicate configuration builders and 8× `case .debug` switches, 3× iOS linker/search-path blocks, 5× `DEVELOPMENT_TEAM`, and duplicate `PrivacyInfo.xcprivacy` (23 LoC) + `Fonts/` (9.8 MB); add `.iPad` to the 8 shared static libs' `destinations`; fix `uiTestsConfiguration()` (comment claims Debug signs locally without Developer ID, code forces `Manual` + `Developer ID Application`).
- **`D12b` · `tools/xtask`:**
  - **Complete `ce5dab74`:** add `apple::xcrun()` (`/usr/bin/xcrun` + `.sanitize_for_xcode()`) and `apple::xcodebuild()`, replacing all 8 bare `xcrun` calls (`release.rs:549`, `marketing.rs:525,544,591,606,610,629,1502`) and 6 bare `xcodebuild` calls. Fix `Runner::status` ignoring `capture_stderr` (`process.rs:168-191`), add secret redaction for `sign.rs` password args, and resolve Xcode via `/usr/bin/xcode-select -p` in `icon.rs`.
  - **`release.rs` (split into `release/{mod,asc,dmg,appcast}.rs`):**
    - Typed `AscClient<'a>` (replacing `(repo, asc_env, reporter)` across ~20 functions) + `AscError` (match `{err:#}`, add 429/502–504/EOF, route `upload_app_preview_with_retry` through it, add sleep to avoid zero-sleep spin, stop retrying permanent screenshot errors 3×4=12×, log caught errors, fast-fail on `FAILED` screenshot state).
    - Shared `poll_until` replacing 5 hand-rolled polling loops.
    - Data-driven immutable-metadata stripping: parse *all* locked fields in one pass (matching both `"can not"` and `"cannot"`, deriving retry cap from the field table) — stops the 1-commit-per-field cycle (`e6b84d5b` → `86778f5e` → `aa2aadad`).
    - Typed `AscVersionState` (fixes `DEVELOPER_REJECTED` 180s poll contradiction, checks all returned versions, sets `RELEASE_TYPE` when `existing_version == version`, checks `args.build_number` and fast-fails on `FAILED`/`INVALID` builds, deduplicates 4× `versions list`).
    - Shared `AscDisplayType` + `MarketingLocale` + capture specs in `model.rs` across `release.rs` and `marketing.rs`, **and assert the `displayType` echoed by `asc screenshots upload` matches the requested variant** (eliminates `d0ec40fe`/`48b2df00`!).
    - Replace recursive `collect_state_values` (which treats any warning string as `Pending` and `"no error"` as `Failed`!) with a direct `.state` field read.
    - Add a `Drop` guard for `~/.private_keys/AuthKey_{id}.p8` and run `validate_metadata_locales` *before* decrypting secrets; pass `provisioning_profile` on `SignAppRequest` instead of `env::set_var`; drop the unpinned `create-dmg` branch (or pin it in `flake.nix` and drop the 105-line `hdiutil`+AppleScript fallback); dedup `AppcastState::apply_release` and `roxmltree` lookups.
  - **`marketing.rs`:** unify `SKIP_SIGNING == "1"` (fixes `:1463` `is_ok()`), call `sign::setup(Dev, Teardown)`, use a per-run temp dir instead of global `/tmp/clipkitty_*` (and copy+remove instead of cross-device `fs::rename`), check `xcodebuild` exit status *before* `copy_screenshots`, use `test-without-building` after `build-for-testing`, respect `CLIPKITTY_MARKETING_LOCALES` in `patch_demo_items`, fail loudly instead of silently copying uncropped/no-audio video when `ffmpeg` is missing, and **remove `SimHangSampler`** (`:650-828`, −179 LoC, `O7` resolved — added for the HEIC hang already fixed in `2587c507`).
  - **`build.rs`/`check.rs`/`sign.rs`/`model.rs`/`filesystem.rs`:** delete dead `MacVariant::{Debug,Release}`, `archive_path`, always-`false` `dry_run`, always-`true` `allow_productbuild`; unify 6 recursive dir walkers, `STRAY_SWIFTPM`, `copy_dir`, and `codesign_available`.
- **`D12c`–`D12d` · `Tests/` & Rust inline tests:** delete `MockiOSBrowserStoreClient.swift` (131 LoC — `TestSupport/MockBrowserStoreClient.swift` is already compiled into `ClipKittyiOSTests` and has the early-resume queue fix!); deduplicate 4× `makeAnimatedGIF` (147 LoC), shadowing `BrowserViewModelFixtures` helpers, 6× `makeStore` (5 leak temp dirs — use `TemporaryDirectoryTestCase`), 3× `waitUntil`, 2× `AppBackgroundTaskClient` probe, 2× `makeTestDatabaseDirectory`; delete self-testing `indices_to_ranges*` and `compute_proximity` in `purr`.

---

## 6. Decisions Log & Remaining Confirmations

### Resolved (Folded into Core `D1`–`D12` — Nothing Deferred)

| # | Decision | Resolution | Where |
|---|---|---|---|
| **Q1** | iOS `FileProtectionType` | Move DB/WAL/SHM/`tantivy_index_v*` (recursive), `PendingShareQueue`, `feed-snapshot.bin`, and `writeBlobBundle` to `.completeUntilFirstUserAuthentication` (best-effort `try?`, quiet skip on BFU/un-migrated `EPERM`, never error out). Keep `StoreHost` clean suspend/close. | `D1` §6, `D6` |
| **Q2** | Move iOS `clipboard.db` out of App Group | **Included (not deferred).** Atomic staged migration to `Application Support/ClipKitty/Store/` (avoids stale pre-`b5758c13` copy); `PendingShareQueue` stays in App Group. | `D1` §7 |
| **Q4** | Bookmarks during `prune_to_size` | **Exclude bookmarked items** (`item_tags.tag = 'bookmark'`); return empty cleanly if only bookmarks remain. | `D7` §3 |
| **Q5 / O2** | `DragItemProvider.TransferSession` | **Collapse to single-item** (`SingleItemDragLoad`, −275 net LoC). | `D10` §3 |
| **Q8** | Text clips `> 1 MB` in CloudKit | **Included (not deferred).** Externalize large strings via existing `blobBundleAsset` (zero schema change, backwards-compatible) + `.allKeys` on `ItemSnapshot`. | `D6` §8 |
| **Schema v2** | Write-only child cols & `DefaultHasher` | **Included (not deferred).** Drop `text_items`, `image_items.description`, `link_items.url` (updating `rust-data-gen` & `marketing.rs`); type-prefixed SHA-256 `content_hash`. | `D7` §5 |
| **O6** | `purr` `#[cfg(feature = "sync")]` | **Included.** Drop the 41 unused `#[cfg]` sites (−50 net LoC). | `D7` §5 |
| **O7** | `SimHangSampler` in `marketing.rs` | **Included.** Remove post-`2587c507` watchdog (−179 `xtask` LoC). | `D12b` |

### Remaining Quick Confirmations (Defaults Used Unless Overridden)

| # | Option | Why Not Assumed Silently | Default Recommendation |
|---|---|---|---|
| **O1** | Delete `purr` `benchmark_fixture` + `generate_perf_db` + `run_search_bench` (−546 prod / −113 test, drops `rand`/`anyhow`/`clap`) | You may still invoke `run_search_bench` manually for local profiling. | Delete (or move to `purr/examples/` if still used). |
| **O3** | Drop remaining `LinkMetadataImagePreparer` (−185 net) | Requires a 1-time check that `LPMetadataProvider` with `shouldFetchSubresources = false` never populates `imageProvider` for `http(s)` URLs. | Verify during `D4`; delete if always `nil`. |
| **O4** | Drop `ENABLE_SYNTHETIC_PASTE` & always-on iOS `#if` flags (−115 net) | Only keep `ENABLE_SYNTHETIC_PASTE` if a no-paste App Store build is planned (currently broken when off, `M12`). | Delete both (update inactive `sparkle`/`hardened` iOS configs). |
| **O5** | Replace Mac `⌘K` SwiftUI popover with shared `NSMenu` (−150 net) | Changes visual appearance of the `⌘K` menu and may require updating `ClipKittyUITests`. | Keep the SwiftUI popover (with `D11` bug fixes) unless you prefer native `NSMenu`. |

---

## 7. Phased Rollout & Verification Plan

Each phase is structured as small, independently landable PRs where every PR compiles, passes CI, and leaves the repo strictly safer and (after Phase 1) smaller.

```mermaid
flowchart LR
    P0["Phase 0: D0 CI safety net"] --> P1["Phase 1: Surgical critical-bug fixes"]
    P1 --> P2["Phase 2: D2 + D3 Core primitives & IO"]
    P2 --> P3["Phase 3: D7 + D8 + D9 Rust core & sync"]
    P2 --> P4["Phase 4: D4 + D5 + D6 Shared Swift & SyncEngine"]
    P3 --> P5["Phase 5: D1 StoreHost & persistent iOS UI"]
    P4 --> P5
    P5 --> P6["Phase 6: D10 + D11 iOS & macOS UI"]
    P0 --> P7["Phase 7: D12 xtask, Project.swift & Tests"]
```

| Phase | PRs | Why This Order | Key Verification |
|---|---|---|---|
| **0** | `D0` | Turns on 8,656 LoC of currently unexecuted Rust/xtask tests and gates `ios-appstore` on `ios-tests`. | `cargo test --workspace --locked`, `make check`, green CI. |
| **1** | Surgical hotfixes (no refactor): `R1`, `R2`, `R3`, `R4`, `R5`, `I1`, `I4`, `I5`, `M1`, `M2`, `M3`, `M5`, `M11`, `M16`, `S1`, `S2` | Stops active corruption, release aborts, OOM, privacy bypass, and broken buttons in 1–2 tiny, cherry-pickable PRs before any restructuring. | Targeted regression test per bug; `cargo test --workspace`, `ClipKittyTests`, `ClipKittyiOSTests`. |
| **2** | `D2` (concurrency primitives + `TaskScope`/`TaskSlot`), then `D3` (file/provider/ImageIO/inbound + `ClipboardStore` extraction) | Foundation used by `D1`, `D4`, `D5`, `D10`, `D11`; delivers **~−2,021 LoC** immediately with low behavioral risk. | `ImageLoadActivityTests`, `ImageDescriptionUpdaterTests`, `iOSClipboardServiceBulkCopyTests`, `DroppedClipReaderTests`, `PasteboardItemEncoderTests`, `PendingShareQueueTests`, hardened-binary `strings` check. |
| **3** | `D7` (`purr` lifecycle + `mutate` tx + typed FFI + bookmark-safe prune + schema v2 + drop `sync` gate), `D8` (`purr-sync` split + tx replay), `D9` (search/ranking + `perf-log` + `O1`) | Locks down persistence and sync invariants (regenerate UniFFI bindings once via Nix overlay for `D7` + `D4`; update `rust-data-gen` & `marketing.rs` with schema v2). | `cargo test --workspace --locked` (incl. self-echo, compaction, touch-coalesce, `ImageOnly`, bookmark short-query, bookmark-safe prune, schema v2 migration, URL-alignment, and `u32` weight tests); `cargo check -p rust-data-gen --locked`; `SyncEngineDeterministicCloudE2ETests`. |
| **4** | `D4` (async `search` + `LinkMetadataService` + `O3`), `D5` (`BrowserViewModel`), `D6` (`SyncEngine` + `>1 MB` text `CKAsset` + `.allKeys`) | Depends on `D2` (`TaskSlot`) and `D7` (typed `LinkMetadataState`, `set/clearZoneChangeToken`, free `format_excerpt`). | All `Browser*Tests`, `DeferredStoreRepositoryTests`, `SyncEngineTests` (incl. `>1 MB` text round-trip + edit-to-empty clearing `blobBundleAsset`), `SyncEngineDeterministicCloudE2ETests`, new `LinkMetadataHostGuard` tests, `make app-hardened` + `strings` check. |
| **5** | `D1` (`StoreHost` + persistent iOS UI + `.completeUntilFirstUserAuthentication` + App Group → `Store/` migration + Shortcuts/BG sync leasing + Mac `ReadyContext`/`ContentView`) | Highest-leverage lifecycle change; much smaller and safer once `D2` (`BoundedWorkQueue`, `TaskScope`), `D5` (`BrowserViewModel.suspend()`), and `D6` (cancellable `SyncEngine`) are in place. | `AppContainerBootstrapTests`, new `DatabasePath` migration tests (App Group + stale legacy `Application Support` copy, `EPERM` rollback, `PendingShareQueue` preserved), `iOSSyncCoordinatorTests`, `ShortcutIntentsiOSTests`, `ClipKittyiOSSelectionUITests`, `ClipKittyiOSPermissionFlowUITests`, `ClipboardStoreSearchIsolationTests`, plus on-device background/resume + Spotlight Shortcut + locked-device test. |
| **6** | `D10` (iOS UI SMs + single-item drag), `D11` (Mac panel/snackbar/preview/menus + shared fonts/`StorageBarView`/`UserDefaults`) | Pure platform-layer simplifications on top of the clean core; split `D11` into 3–4 PRs (Snackbar, Panel, `BrowserTextPreview`, Menus/Caches/Shared). | `FloatingPanelControllerTests`, `AppStateOwnershipTests`, `LaunchAtLoginTests`, `PasteboardMonitorTests`, `PasteServiceTests`, `ClipKittyUITests`, `ClipKittyiOSUITests`, `ExternalCopyTransferGateTests`, screenshot smoke check. |
| **7** | `D12a`–`D12d` (incl. `SimHangSampler` removal + `O4`) | Independent of app refactors; can land in parallel anytime after Phase 0. | `cargo test -p xtask --locked`, `make check`, `make workspace`, `asc screenshots upload --dry-run` check for `AscDisplayType`. |

> [!TIP]
> Ready to start immediately with **Phase 0 (`D0`)** and **Phase 1 (surgical hotfixes)**. The only remaining confirmations are `O1`, `O3`, `O4`, and `O5` (defaults in Section 6); none block Phases 0–2.
