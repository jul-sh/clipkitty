import ProjectDescription

// MARK: - Capability Model

/// Each capability maps to a compile condition and controls what code is included.
/// Variants declare the set of capabilities they support; everything else is derived.
enum Capability: String, CaseIterable {
    case testFixtures // ENABLE_TEST_FIXTURES
    case syntheticPaste // ENABLE_SYNTHETIC_PASTE
    case fileClipboardItems // ENABLE_FILE_CLIPBOARD_ITEMS
    case linkPreviews // ENABLE_LINK_PREVIEWS
    case iCloudSync // ENABLE_ICLOUD_SYNC
    case sparkleUpdates // ENABLE_SPARKLE_UPDATES
    case buildAttestationLink // ENABLE_BUILD_ATTESTATION_LINK
    case appleShortcuts // ENABLE_APP_SHORTCUTS
    case hardened // CLIPKITTY_HARDENED

    var compileCondition: String {
        switch self {
        case .testFixtures: return "ENABLE_TEST_FIXTURES"
        case .syntheticPaste: return "ENABLE_SYNTHETIC_PASTE"
        case .fileClipboardItems: return "ENABLE_FILE_CLIPBOARD_ITEMS"
        case .linkPreviews: return "ENABLE_LINK_PREVIEWS"
        case .iCloudSync: return "ENABLE_ICLOUD_SYNC"
        case .sparkleUpdates: return "ENABLE_SPARKLE_UPDATES"
        case .buildAttestationLink: return "ENABLE_BUILD_ATTESTATION_LINK"
        case .appleShortcuts: return "ENABLE_APP_SHORTCUTS"
        case .hardened: return "CLIPKITTY_HARDENED"
        }
    }
}

/// Preserve Xcode's configuration-provided conditions (notably `DEBUG`) when
/// layering ClipKitty capability flags onto a target. Target-level assignments
/// replace inherited values unless `$(inherited)` is carried forward explicitly.
private func swiftCompilationConditions(_ customConditions: String) -> String {
    customConditions.isEmpty
        ? "$(inherited)"
        : "$(inherited) \(customConditions)"
}

// MARK: - Build Variant Model

// All macOS build configuration is derived from this enum via exhaustive switches.
// To add a new variant, add a case here and the compiler will guide you through
// every property that needs a value.

enum MacBuildVariant: CaseIterable {
    case debug
    case release
    case sparkle
    case appStore
    case hardened

    // MARK: Core Identity

    var configurationName: ConfigurationName {
        switch self {
        case .debug: return "Debug"
        case .release: return "Release"
        case .sparkle: return .configuration("SparkleRelease")
        case .appStore: return .configuration("AppStore")
        case .hardened: return .configuration("Hardened")
        }
    }

    var buildChannel: String {
        switch self {
        case .debug: return "Debug"
        case .release: return "Release"
        case .sparkle: return "Sparkle"
        case .appStore: return "AppStore"
        case .hardened: return "Hardened"
        }
    }

    var bundleIdentifier: String {
        switch self {
        case .hardened: return "com.eviljuliette.clipkitty.hardened"
        case .debug, .release, .sparkle, .appStore: return "com.eviljuliette.clipkitty"
        }
    }

    var displayName: String {
        switch self {
        case .hardened: return "ClipKitty Hardened"
        case .debug, .release, .sparkle, .appStore: return "ClipKitty"
        }
    }

    var entitlementsPath: String {
        switch self {
        case .debug: return "Sources/MacApp/ClipKitty.debug.entitlements"
        case .release: return "Sources/MacApp/ClipKitty.oss.entitlements"
        case .sparkle: return "Sources/MacApp/ClipKitty.sparkle.entitlements"
        case .appStore: return "Sources/MacApp/ClipKitty.appstore.entitlements"
        case .hardened: return "Sources/MacApp/ClipKitty.hardened.entitlements"
        }
    }

    // MARK: Capabilities — the single source of truth for what each variant can do

    var capabilities: Set<Capability> {
        switch self {
        case .debug: return [.testFixtures, .syntheticPaste, .fileClipboardItems, .linkPreviews, .iCloudSync, .buildAttestationLink, .appleShortcuts]
        case .release: return [.syntheticPaste, .fileClipboardItems, .linkPreviews, .iCloudSync, .buildAttestationLink, .appleShortcuts]
        case .sparkle: return [.syntheticPaste, .fileClipboardItems, .linkPreviews, .iCloudSync, .buildAttestationLink, .sparkleUpdates, .appleShortcuts]
        case .appStore: return [.syntheticPaste, .fileClipboardItems, .linkPreviews, .iCloudSync, .buildAttestationLink, .appleShortcuts]
        case .hardened: return [.syntheticPaste, .hardened]
        }
    }

    // MARK: Compilation Conditions (derived from capabilities, per target layer)

    /// Flags for the main macOS app target (all capabilities)
    var macAppCompilationConditions: String {
        capabilities.map(\.compileCondition).sorted().joined(separator: " ")
    }

    /// Flags for browser and content-service modules.
    var contentCompilationConditions: String {
        capabilities.intersection([.linkPreviews])
            .map(\.compileCondition).sorted().joined(separator: " ")
    }

    /// Flags for the CloudKit module. Targets without this capability do not
    /// depend on the module at all; this condition keeps its source exhaustive.
    var cloudSyncCompilationConditions: String {
        capabilities.intersection([.iCloudSync])
            .map(\.compileCondition).sorted().joined(separator: " ")
    }

    /// Flags for ClipKittyMacPlatform (file clipboard + synthetic paste)
    var macPlatformCompilationConditions: String {
        capabilities.intersection([.syntheticPaste, .fileClipboardItems])
            .map(\.compileCondition).sorted().joined(separator: " ")
    }

    // MARK: Target Name — which macOS app target this variant builds

    /// Variants with different dependency/resource surfaces get distinct targets.
    /// This keeps Sparkle and Apple Shortcuts out of builds that do not support them.
    var macAppTargetName: String {
        switch self {
        case .sparkle: return "ClipKittySpark"
        case .hardened: return "ClipKittyHardened"
        case .debug, .release, .appStore: return "ClipKitty"
        }
    }

    var shortcutCompilationConditions: String {
        capabilities.intersection([.appleShortcuts])
            .map(\.compileCondition).sorted().joined(separator: " ")
    }

    /// Additional target-level dependencies for this variant's target.
    var additionalTargetDependencies: [TargetDependency] {
        switch self {
        case .sparkle:
            return [.external(name: "SparkleUpdater")]
        case .debug, .release, .appStore, .hardened:
            return []
        }
    }

    /// Additional target-level base build settings (e.g. Sparkle feed config).
    var additionalTargetBaseSettings: SettingsDictionary {
        switch self {
        case .sparkle:
            return [
                "SPARKLE_FEED_URL": "https://jul-sh.github.io/clipkitty/appcast.xml",
                "SPARKLE_PUBLIC_KEY": "9VqfSPPY2Gr8QTYDLa99yJXAFWnHw5aybSbKaYDyCq0=",
                "SPARKLE_AUTO_CHECK": "YES",
                "SPARKLE_AUTO_UPDATE": "YES",
                "SPARKLE_INSTALLER_SERVICE": "YES",
            ]
        case .debug, .release, .appStore, .hardened:
            return [:]
        }
    }

    /// Additional Info.plist entries for this variant's target.
    var additionalInfoPlistEntries: [String: Plist.Value] {
        switch self {
        case .sparkle:
            return [
                "SUFeedURL": "$(SPARKLE_FEED_URL)",
                "SUPublicEDKey": "$(SPARKLE_PUBLIC_KEY)",
                "SUEnableAutomaticChecks": "$(SPARKLE_AUTO_CHECK)",
                "SUAutomaticallyUpdate": "$(SPARKLE_AUTO_UPDATE)",
                "SUEnableInstallerLauncherService": "$(SPARKLE_INSTALLER_SERVICE)",
            ]
        case .debug, .release, .appStore, .hardened:
            return [:]
        }
    }

    // MARK: Scheme — derived from the variant

    /// Scheme name. nil means this variant uses the main "ClipKitty" scheme.
    var schemeName: String? {
        switch self {
        case .debug: return nil // Uses the main "ClipKitty" scheme
        case .release: return nil // Built via main scheme with CONFIGURATION=Release
        case .sparkle: return "ClipKittySpark" // Separate target with Sparkle dependency
        case .appStore: return "ClipKitty-AppStore"
        case .hardened: return "ClipKitty-Hardened"
        }
    }

    /// Generate a dedicated scheme for this variant, if it needs one.
    func scheme() -> Scheme? {
        guard let name = schemeName else { return nil }
        let target = macAppTargetName
        return .scheme(
            name: name,
            shared: true,
            buildAction: .buildAction(
                targets: [.target(target)],
                preActions: [rustPreBuildAction(target: target)]
            ),
            runAction: .runAction(
                configuration: configurationName,
                executable: .target(target)
            ),
            archiveAction: .archiveAction(configuration: configurationName)
        )
    }

    // MARK: Configuration Builders

    func projectConfiguration() -> Configuration {
        switch self {
        case .debug:
            return .debug(name: configurationName, settings: [:])
        case .release, .sparkle, .appStore, .hardened:
            return .release(name: configurationName, settings: [:])
        }
    }

    func macAppConfiguration() -> Configuration {
        let settings: SettingsDictionary = [
            "CODE_SIGN_STYLE": "Automatic",
            "CODE_SIGN_IDENTITY": "Apple Development",
            "CODE_SIGN_ENTITLEMENTS": .string(entitlementsPath),
            "PRODUCT_BUNDLE_IDENTIFIER": .string(bundleIdentifier),
            "CK_BUNDLE_IDENTIFIER": .string(bundleIdentifier),
            "CK_BUILD_CHANNEL": .string(buildChannel),
            "CK_DISPLAY_NAME": .string(displayName),
            "PRODUCT_NAME": "ClipKitty",
            "SWIFT_ACTIVE_COMPILATION_CONDITIONS": .string(swiftCompilationConditions(macAppCompilationConditions)),
        ]

        switch self {
        case .debug:
            return .debug(name: configurationName, settings: settings)
        case .release, .sparkle, .appStore, .hardened:
            return .release(name: configurationName, settings: settings)
        }
    }

    func contentConfiguration() -> Configuration {
        let conditions = contentCompilationConditions
        let settings: SettingsDictionary = conditions.isEmpty ? [:] : [
            "SWIFT_ACTIVE_COMPILATION_CONDITIONS": .string(swiftCompilationConditions(conditions)),
        ]
        switch self {
        case .debug:
            return .debug(name: configurationName, settings: settings)
        case .release, .sparkle, .appStore, .hardened:
            return .release(name: configurationName, settings: settings)
        }
    }

    func cloudSyncConfiguration() -> Configuration {
        let conditions = cloudSyncCompilationConditions
        let settings: SettingsDictionary = conditions.isEmpty ? [:] : [
            "SWIFT_ACTIVE_COMPILATION_CONDITIONS": .string(swiftCompilationConditions(conditions)),
        ]
        switch self {
        case .debug:
            return .debug(name: configurationName, settings: settings)
        case .release, .sparkle, .appStore, .hardened:
            return .release(name: configurationName, settings: settings)
        }
    }

    func macPlatformConfiguration() -> Configuration {
        let conditions = macPlatformCompilationConditions
        let settings: SettingsDictionary = conditions.isEmpty ? [:] : [
            "SWIFT_ACTIVE_COMPILATION_CONDITIONS": .string(swiftCompilationConditions(conditions)),
        ]
        switch self {
        case .debug:
            return .debug(name: configurationName, settings: settings)
        case .release, .sparkle, .appStore, .hardened:
            return .release(name: configurationName, settings: settings)
        }
    }

    func uiTestsConfiguration() -> Configuration {
        let settings: SettingsDictionary = [
            "CODE_SIGN_STYLE": "Manual",
            "CODE_SIGN_IDENTITY": "Developer ID Application",
            "DEVELOPMENT_TEAM": "ANBBV7LQ2P",
        ]
        switch self {
        case .debug:
            return .debug(name: configurationName, settings: settings)
        case .release, .sparkle, .appStore, .hardened:
            return .release(name: configurationName, settings: settings)
        }
    }
}

// MARK: - iOS Build Variant Model

// iOS variants are simpler: Debug, Release, SparkleRelease (no-op), AppStore.
// Hardened is macOS-only but must be declared so SPM dependencies build.

enum IOSBuildVariant: CaseIterable {
    case debug
    case release
    case sparkle // no-op config (maps to Release settings)
    case appStore
    case hardened // no-op config for SPM compat

    var configurationName: ConfigurationName {
        switch self {
        case .debug: return "Debug"
        case .release: return "Release"
        case .sparkle: return .configuration("SparkleRelease")
        case .appStore: return .configuration("AppStore")
        case .hardened: return .configuration("Hardened")
        }
    }

    /// iOS always gets sync and link previews (no hardened iOS variant)
    var compilationConditions: String {
        switch self {
        case .debug:
            return "ENABLE_APP_SHORTCUTS ENABLE_ICLOUD_SYNC ENABLE_LINK_PREVIEWS ENABLE_TEST_FIXTURES"
        case .release:
            return "ENABLE_APP_SHORTCUTS ENABLE_ICLOUD_SYNC ENABLE_LINK_PREVIEWS"
        case .sparkle, .hardened:
            return "" // no-op configs
        case .appStore:
            return "ENABLE_APP_SHORTCUTS ENABLE_ICLOUD_SYNC ENABLE_LINK_PREVIEWS"
        }
    }

    func iOSAppConfiguration() -> Configuration {
        let settings: SettingsDictionary
        switch self {
        case .debug:
            settings = [
                "CODE_SIGN_STYLE": "Automatic",
                "CODE_SIGN_IDENTITY": "Apple Development",
                "CODE_SIGN_ENTITLEMENTS": "Sources/iOSApp/ClipKittyiOS.debug.entitlements",
                "SWIFT_ACTIVE_COMPILATION_CONDITIONS": .string(swiftCompilationConditions(compilationConditions)),
            ]
        case .release:
            settings = [
                "CODE_SIGN_STYLE": "Automatic",
                "CODE_SIGN_IDENTITY": "Apple Development",
                "CODE_SIGN_ENTITLEMENTS": "Sources/iOSApp/ClipKittyiOS.entitlements",
                "SWIFT_ACTIVE_COMPILATION_CONDITIONS": .string(swiftCompilationConditions(compilationConditions)),
            ]
        case .sparkle, .hardened:
            settings = [:]
        case .appStore:
            settings = [
                "CODE_SIGN_STYLE": "Manual",
                "CODE_SIGN_IDENTITY": "Apple Distribution",
                "CODE_SIGN_ENTITLEMENTS": "Sources/iOSApp/ClipKittyiOS.appstore.entitlements",
                "SWIFT_ACTIVE_COMPILATION_CONDITIONS": .string(swiftCompilationConditions(compilationConditions)),
                "PROVISIONING_PROFILE_SPECIFIER": "ClipKitty iOS AppStore",
            ]
        }

        switch self {
        case .debug:
            return .debug(name: configurationName, settings: settings)
        case .release, .sparkle, .appStore, .hardened:
            return .release(name: configurationName, settings: settings)
        }
    }

    func shareExtensionConfiguration() -> Configuration {
        iOSExtensionConfiguration(
            entitlements: "Sources/ShareExtension/ClipKittyShare.entitlements",
            appStoreProfile: "ClipKitty Share AppStore"
        )
    }

    private func iOSExtensionConfiguration(
        entitlements: String,
        appStoreProfile: String
    ) -> Configuration {
        let settings: SettingsDictionary
        switch self {
        case .debug, .release:
            settings = [
                "CODE_SIGN_STYLE": "Automatic",
                "CODE_SIGN_IDENTITY": "Apple Development",
                "CODE_SIGN_ENTITLEMENTS": .string(entitlements),
            ]
        case .sparkle, .hardened:
            settings = [:]
        case .appStore:
            settings = [
                "CODE_SIGN_STYLE": "Manual",
                "CODE_SIGN_IDENTITY": "Apple Distribution",
                "CODE_SIGN_ENTITLEMENTS": .string(entitlements),
                "PROVISIONING_PROFILE_SPECIFIER": .string(appStoreProfile),
            ]
        }

        switch self {
        case .debug:
            return .debug(name: configurationName, settings: settings)
        case .release, .sparkle, .appStore, .hardened:
            return .release(name: configurationName, settings: settings)
        }
    }
}

// MARK: - Shared Scheme Components

/// Rust pre-build action shared across all macOS app schemes.
/// Detects Rust bridge input changes and rebuilds bindings when needed.
///
/// When CLIPKITTY_SKIP_RUST_PREBUILD=1 is set, the script is a no-op: this is
/// the contract with the Nix flake, which supplies Rust bridge artifacts into
/// the staged source tree before invoking xcodebuild and doesn't want
/// Xcode to try to regenerate them.
private let rustPreBuildScript = """
if [ "${CLIPKITTY_SKIP_RUST_PREBUILD:-0}" = "1" ]; then
    echo "CLIPKITTY_SKIP_RUST_PREBUILD=1 — Rust bridge already supplied, skipping."
    exit 0
fi

# Hash the actual Rust bridge inputs, including uncommitted edits. Using only
# HEAD:purr can leave Xcode linked against a stale libpurr.a during local test
# runs, and purr-sync changes matter because the app builds purr with sync on.
cd "$PROJECT_DIR"
MARKER=".make/rust-tree-hash"
LIB="Sources/ClipKittyRust/libpurr.a"
HASH_INPUTS="Cargo.toml Cargo.lock flake.nix flake.lock nix purr purr-sync"
CURRENT_HASH=$(
    {
        git ls-files -s -- $HASH_INPUTS
        git diff --binary -- $HASH_INPUTS
        git diff --cached --binary -- $HASH_INPUTS
        git ls-files --others --exclude-standard -- $HASH_INPUTS | while IFS= read -r path; do
            printf 'untracked %s\\n' "$path"
            git hash-object "$path"
        done
    } | shasum -a 256 | awk '{print $1}'
)
STORED_HASH=$(cat "$MARKER" 2>/dev/null || echo "none")

if [ -f "$LIB" ] && [ "$CURRENT_HASH" = "$STORED_HASH" ]; then
    echo "Rust bindings up to date (tree hash: ${CURRENT_HASH:0:8}), skipping."
    exit 0
fi

echo "Rust changed: $STORED_HASH -> $CURRENT_HASH"
mkdir -p .make
OVERLAY_LINK="$PROJECT_DIR/.make/rust-xcode-overlay"
nix build \
    --no-update-lock-file \
    --experimental-features 'nix-command flakes' \
    "path:$PROJECT_DIR#clipkitty-rust-xcode-overlay" \
    --out-link "$OVERLAY_LINK"

# Copy only the generated artifacts and make the materialised files writable.
# This keeps later Rust changes replaceable despite the Nix store's read-only
# output mode.
for GENERATED_FILE in \
    Sources/ClipKittyRust/purrFFI.h \
    Sources/ClipKittyRust/purrFFI.modulemap \
    Sources/ClipKittyRust/libpurr.a \
    Sources/ClipKittyRust/ios-device/libpurr.a \
    Sources/ClipKittyRust/ios-simulator/libpurr.a \
    Sources/ClipKittyRustWrapper/purr.swift
do
    GENERATED_DESTINATION="$PROJECT_DIR/$GENERATED_FILE"
    mkdir -p "$(dirname "$GENERATED_DESTINATION")"
    rm -f "$GENERATED_DESTINATION"
    cp "$OVERLAY_LINK/$GENERATED_FILE" "$GENERATED_DESTINATION"
    chmod u+w "$GENERATED_DESTINATION"
done
echo "$CURRENT_HASH" > "$MARKER"
"""

/// Creates a Rust pre-build execution action targeting the given app target.
func rustPreBuildAction(target: String) -> ExecutionAction {
    .executionAction(
        title: "Build Rust Core",
        scriptText: rustPreBuildScript,
        target: .target(target)
    )
}

// MARK: - macOS App Target Factory

/// Shared Info.plist entries for all macOS app targets.
private let macAppInfoPlist: [String: Plist.Value] = [
    "CFBundleDisplayName": "$(CK_DISPLAY_NAME)",
    "CFBundleIdentifier": "$(CK_BUNDLE_IDENTIFIER)",
    "CFBundleIconName": "AppIcon",
    "CFBundleIconFile": "AppIcon",
    "CFBundleDevelopmentRegion": "en",
    "CFBundleShortVersionString": "$(MARKETING_VERSION)",
    "CFBundleVersion": "$(CURRENT_PROJECT_VERSION)",
    "CKBuildChannel": "$(CK_BUILD_CHANNEL)",
    "ITSAppUsesNonExemptEncryption": false,
    "LSApplicationCategoryType": "public.app-category.utilities",
    "LSMinimumSystemVersion": "14.0",
    "NSHumanReadableCopyright": "Copyright © 2025 ClipKitty. All rights reserved.",
]

/// Shared base build settings for all macOS app targets.
private let macAppBaseSettings: SettingsDictionary = [
    "OTHER_LDFLAGS": .array(["$(inherited)", "-lpurr"]),
    "LIBRARY_SEARCH_PATHS": .array(["$(inherited)", "$(PROJECT_DIR)/Sources/ClipKittyRust"]),
    "SWIFT_EMIT_LOC_STRINGS": "YES",
    "LOCALIZATION_PREFERS_STRING_CATALOGS": "YES",
    "DEVELOPMENT_TEAM": "ANBBV7LQ2P",
]

/// Shared source and resource paths for all macOS app targets.
private let macAppSources: SourceFilesList = ["Sources/MacApp/**", "Sources/AppShortcuts/**"]
private let macAppResources: ResourceFileElements = [
    .folderReference(path: "Sources/MacApp/Resources/Fonts"),
    "Sources/MacApp/Resources/menu-bar.svg",
    "Sources/MacApp/Resources/Localizable.xcstrings",
    "Sources/MacApp/Resources/AppShortcuts.xcstrings",
    "Sources/MacApp/Assets.xcassets",
    "Sources/MacApp/PrivacyInfo.xcprivacy",
]

/// Shared dependencies for all macOS app targets (no Sparkle).
private let macAppCoreDependencies: [TargetDependency] = [
    .target(name: "ClipKittyRust"),
    .target(name: "ClipKittyCore"),
    .target(name: "ClipKittyStore"),
    .target(name: "ClipKittyBrowser"),
    .target(name: "ClipKittyContentServices"),
    .target(name: "ClipKittyMacPlatform"),
    .sdk(name: "SystemConfiguration", type: .framework),
    .package(product: "KeyboardShortcuts"),
    .external(name: "STTextKitPlus"),
]

func macAppResources(for variant: MacBuildVariant) -> ResourceFileElements {
    if case .hardened = variant {
        return [
            .folderReference(path: "Sources/MacApp/Resources/Fonts"),
            "Sources/MacApp/Resources/menu-bar.svg",
            "Sources/MacApp/Resources/Localizable.xcstrings",
            "Sources/MacApp/Assets.xcassets",
            "Sources/MacApp/PrivacyInfo.xcprivacy",
        ]
    }
    return macAppResources
}

func macAppDependencies(for variant: MacBuildVariant) -> [TargetDependency] {
    var dependencies = macAppCoreDependencies
    if variant.capabilities.contains(.iCloudSync) {
        dependencies.append(.target(name: "ClipKittyCloudSync"))
    }
    if variant.capabilities.contains(.appleShortcuts) {
        dependencies.append(.target(name: "ClipKittyShortcuts"))
    }
    return dependencies + variant.additionalTargetDependencies
}

/// Creates macOS app targets, one per distinct `macAppTargetName`.
///
/// Variants are grouped by target name. Each group produces one Tuist target
/// whose configurations come from its member variants. This is how Sparkle
/// stays out of non-Sparkle targets: exhaustive variant switches drive the
/// dependencies and base settings, with no parallel boolean feature flags.
func makeMacAppTargets() -> [Target] {
    // Group variants by target name, preserving allCases order
    var groups: [(name: String, variants: [MacBuildVariant])] = []
    for variant in MacBuildVariant.allCases {
        let name = variant.macAppTargetName
        if let idx = groups.firstIndex(where: { $0.name == name }) {
            groups[idx].variants.append(variant)
        } else {
            groups.append((name: name, variants: [variant]))
        }
    }

    return groups.map { group in
        let representative = group.variants[0]

        var infoPlist = macAppInfoPlist
        for (key, value) in representative.additionalInfoPlistEntries {
            infoPlist[key] = value
        }

        var baseSettings = macAppBaseSettings
        for (key, value) in representative.additionalTargetBaseSettings {
            baseSettings[key] = value
        }

        // Keep the target's static product reference stable for generated
        // schemes. Configuration-level settings below select the active
        // ClipKitty.app or a uniquely named inactive placeholder.
        baseSettings["PRODUCT_NAME"] = .string(group.name)

        // Every target must define ALL project-level configurations so Xcode
        // can resolve build settings for any configuration name. For variants
        // outside this group, emit an inactive configuration that inherits the
        // project defaults but cannot collide with the active app product.
        let configurations = MacBuildVariant.allCases.map { variant -> Configuration in
            if group.variants.contains(where: { $0 == variant }) {
                return variant.macAppConfiguration()
            }
            // Aggregate workspace builds may plan every app target under one
            // configuration. Give inactive variants distinct product identities
            // while keeping them in BUILT_PRODUCTS_DIR, where their module and
            // Swift-package resource dependencies are produced. Active variants
            // still emit ClipKitty.app; ClipKittyTests explicitly hosts against
            // that development product below.
            let inactiveSettings: SettingsDictionary = [
                "PRODUCT_NAME": .string("\(group.name)-Inactive"),
            ]
            switch variant {
            case .debug:
                return .debug(name: variant.configurationName, settings: inactiveSettings)
            case .release, .sparkle, .appStore, .hardened:
                return .release(name: variant.configurationName, settings: inactiveSettings)
            }
        }

        return Target.target(
            name: group.name,
            destinations: .macOS,
            product: .app,
            productName: group.name,
            bundleId: "com.eviljuliette.clipkitty",
            deploymentTargets: .macOS("14.0"),
            infoPlist: .extendingDefault(with: infoPlist),
            sources: macAppSources,
            resources: macAppResources(for: representative),
            dependencies: macAppDependencies(for: representative),
            settings: .settings(
                base: baseSettings,
                configurations: configurations
            )
        )
    }
}

// MARK: - Build Configurations

let configurations: [Configuration] = MacBuildVariant.allCases.map { $0.projectConfiguration() }

// MARK: - Feature Module Source Ownership

/// Keep these lists explicit: every cross-platform source has one compile-time
/// owner, making accidental target overlap visible during review.
private let coreSources: SourceFilesList = [
    "Sources/Shared/ConcurrencyPrimitives.swift",
    "Sources/Shared/DatabasePath.swift",
    "Sources/Shared/ErrorHandling.swift",
    "Sources/Shared/FontPreferences.swift",
    "Sources/Shared/NotificationTypes.swift",
    "Sources/Shared/PendingShareQueue.swift",
    "Sources/Shared/ProviderFileReader.swift",
    "Sources/Shared/StorageBar.swift",
    "Sources/Shared/StorageLimitScale.swift",
    "Sources/Shared/Utilities.swift",
]

private let storeSources: SourceFilesList = [
    "Sources/Shared/ClipboardRepository.swift",
    "Sources/Shared/StoreSession.swift",
]

private let browserSources: SourceFilesList = [
    "Sources/Shared/BrowserFilterCatalog.swift",
    "Sources/Shared/BrowserSession.swift",
    "Sources/Shared/BrowserStoreClient.swift",
    "Sources/Shared/BrowserViewModel.swift",
    "Sources/Shared/HighlightHelpers.swift",
]

private let contentServiceSources: SourceFilesList = [
    "Sources/AppleServices/ImageDescriptionGenerator.swift",
    "Sources/AppleServices/ImageDescriptionUpdater.swift",
    "Sources/AppleServices/ImageIngestService.swift",
    "Sources/AppleServices/LinkMetadataFetcher.swift",
    "Sources/AppleServices/LinkPreviewSupport.swift",
    "Sources/AppleServices/PreviewLoader.swift",
    "Sources/Shared/LinkMetadataPayload+Extraction.swift",
]

private let cloudSyncSources: SourceFilesList = [
    "Sources/AppleServices/SyncEngine.swift",
]

// MARK: - Project

let project = Project(
    name: "ClipKitty",
    // KeyboardShortcuts uses Swift 6 package features that Tuist 4's generated-
    // project integration does not preserve. Native SwiftPM keeps the package's
    // actor-isolation and deployment settings intact.
    packages: [
        .remote(
            url: "https://github.com/sindresorhus/KeyboardShortcuts.git",
            requirement: .exact("3.0.1")
        ),
    ],
    settings: .settings(
        base: [
            "MARKETING_VERSION": "1.13.0",
            "CURRENT_PROJECT_VERSION": "1",
        ],
        configurations: configurations,
        defaultSettings: .recommended
    ),
    targets: [
        // MARK: ClipKittyRustFFI — C library (FFI bridge to Rust)

        // SYNC: Library name must match purr/Cargo.toml [lib] name = "purr"
        // SYNC: Header comes from the clipkitty-rust-xcode-overlay Nix output.
        .target(
            name: "ClipKittyRustFFI",
            destinations: [.mac, .iPhone],
            product: .staticLibrary,
            bundleId: "com.eviljuliette.clipkitty.rustffi",
            deploymentTargets: .multiplatform(iOS: "26.0", macOS: "14.0"),
            sources: ["Sources/ClipKittyRust/ClipKittyRustFFI.c"],
            headers: .headers(
                project: ["Sources/ClipKittyRust/purrFFI.h"]
            ),
            settings: .settings(
                base: [
                    "HEADER_SEARCH_PATHS": .array(["$(inherited)", "$(PROJECT_DIR)/Sources/ClipKittyRust"]),
                    "MODULEMAP_FILE": "$(PROJECT_DIR)/Sources/ClipKittyRust/purrFFI.modulemap",
                    "SKIP_INSTALL": "YES",
                ]
            )
        ),

        // MARK: ClipKittyRust — Swift wrapper (UniFFI-generated + manual)

        .target(
            name: "ClipKittyRust",
            destinations: [.mac, .iPhone],
            product: .staticLibrary,
            bundleId: "com.eviljuliette.clipkitty.rust",
            deploymentTargets: .multiplatform(iOS: "26.0", macOS: "14.0"),
            sources: ["Sources/ClipKittyRustWrapper/**"],
            dependencies: [
                .target(name: "ClipKittyRustFFI"),
            ],
            settings: .settings(
                base: [
                    // UniFFI-generated code not yet compatible with Swift 6 strict concurrency
                    "SWIFT_VERSION": "5.0",
                    "SKIP_INSTALL": "YES",
                ]
            )
        ),

        // MARK: ClipKittyCore — Cross-platform support and value types

        .target(
            name: "ClipKittyCore",
            destinations: [.mac, .iPhone],
            product: .staticLibrary,
            bundleId: "com.eviljuliette.clipkitty.core",
            deploymentTargets: .multiplatform(iOS: "26.0", macOS: "14.0"),
            sources: coreSources,
            settings: .settings(
                base: [
                    "SKIP_INSTALL": "YES",
                ]
            )
        ),

        // MARK: ClipKittyStore — Persistence and semantic ingestion boundary

        .target(
            name: "ClipKittyStore",
            destinations: [.mac, .iPhone],
            product: .staticLibrary,
            bundleId: "com.eviljuliette.clipkitty.store",
            deploymentTargets: .multiplatform(iOS: "26.0", macOS: "14.0"),
            sources: storeSources,
            dependencies: [
                .target(name: "ClipKittyRust"),
                .target(name: "ClipKittyCore"),
            ],
            settings: .settings(
                base: [
                    "SKIP_INSTALL": "YES",
                ]
            )
        ),

        // MARK: ClipKittyBrowser — Browser state, workflows, and store client

        .target(
            name: "ClipKittyBrowser",
            destinations: [.mac, .iPhone],
            product: .staticLibrary,
            bundleId: "com.eviljuliette.clipkitty.browser",
            deploymentTargets: .multiplatform(iOS: "26.0", macOS: "14.0"),
            sources: browserSources,
            dependencies: [
                .target(name: "ClipKittyRust"),
                .target(name: "ClipKittyCore"),
                .target(name: "ClipKittyStore"),
            ],
            settings: .settings(
                base: [
                    "SKIP_INSTALL": "YES",
                ],
                configurations: MacBuildVariant.allCases.map { $0.contentConfiguration() }
            )
        ),

        // MARK: ClipKittyContentServices — Image and link content services

        .target(
            name: "ClipKittyContentServices",
            destinations: [.mac, .iPhone],
            product: .staticLibrary,
            bundleId: "com.eviljuliette.clipkitty.content-services",
            deploymentTargets: .multiplatform(iOS: "26.0", macOS: "14.0"),
            sources: contentServiceSources,
            dependencies: [
                .target(name: "ClipKittyRust"),
                .target(name: "ClipKittyCore"),
                .target(name: "ClipKittyStore"),
            ],
            settings: .settings(
                base: [
                    "SKIP_INSTALL": "YES",
                ],
                configurations: MacBuildVariant.allCases.map { $0.contentConfiguration() }
            )
        ),

        // MARK: ClipKittyCloudSync — CloudKit transport and sync coordinator

        .target(
            name: "ClipKittyCloudSync",
            destinations: [.mac, .iPhone],
            product: .staticLibrary,
            bundleId: "com.eviljuliette.clipkitty.cloud-sync",
            deploymentTargets: .multiplatform(iOS: "26.0", macOS: "14.0"),
            sources: cloudSyncSources,
            dependencies: [
                .target(name: "ClipKittyRust"),
            ],
            settings: .settings(
                base: [
                    "SKIP_INSTALL": "YES",
                ],
                configurations: MacBuildVariant.allCases.map { $0.cloudSyncConfiguration() }
            )
        ),

        // MARK: ClipKittyMacPlatform — macOS-only platform integrations

        .target(
            name: "ClipKittyMacPlatform",
            destinations: .macOS,
            product: .staticLibrary,
            bundleId: "com.eviljuliette.clipkitty.macplatform",
            deploymentTargets: .macOS("14.0"),
            sources: ["Sources/MacPlatform/**"],
            dependencies: [
                .target(name: "ClipKittyCore"),
            ],
            settings: .settings(
                base: [
                    "SKIP_INSTALL": "YES",
                ],
                configurations: MacBuildVariant.allCases.map { $0.macPlatformConfiguration() }
            )
        ),

        // MARK: ClipKittyShortcuts — App Intents exposed to Apple Shortcuts

        .target(
            name: "ClipKittyShortcuts",
            destinations: [.mac, .iPhone],
            product: .staticLibrary,
            bundleId: "com.eviljuliette.clipkitty.shortcuts",
            deploymentTargets: .multiplatform(iOS: "26.0", macOS: "14.0"),
            sources: ["Sources/Shortcuts/**"],
            dependencies: [
                .target(name: "ClipKittyRust"),
                .target(name: "ClipKittyCore"),
                .target(name: "ClipKittyStore"),
                .target(name: "ClipKittyContentServices"),
            ],
            settings: .settings(
                base: [
                    "SKIP_INSTALL": "YES",
                ],
                configurations: MacBuildVariant.allCases.map { variant in
                    let settings: SettingsDictionary = [
                        "SWIFT_ACTIVE_COMPILATION_CONDITIONS": .string(swiftCompilationConditions(variant.shortcutCompilationConditions)),
                    ]
                    switch variant {
                    case .debug:
                        return .debug(name: variant.configurationName, settings: settings)
                    case .release, .sparkle, .appStore, .hardened:
                        return .release(name: variant.configurationName, settings: settings)
                    }
                }
            )
        ),

    ] + makeMacAppTargets() + [
        // MARK: ClipKittyTests — Unit tests

        .target(
            name: "ClipKittyTests",
            destinations: .macOS,
            product: .unitTests,
            bundleId: "com.eviljuliette.clipkitty.tests",
            deploymentTargets: .macOS("14.0"),
            sources: [
                "Tests/UnitTests/**",
                "Tests/TestSupport/**",
                "Tests/ShortcutContractTests/**",
            ],
            dependencies: [
                .target(name: "ClipKitty"),
                .target(name: "ClipKittyRust"),
                .target(name: "ClipKittyCore"),
                .target(name: "ClipKittyStore"),
                .target(name: "ClipKittyBrowser"),
                .target(name: "ClipKittyContentServices"),
                .target(name: "ClipKittyCloudSync"),
                .target(name: "ClipKittyMacPlatform"),
                .target(name: "ClipKittyShortcuts"),
                .package(product: "KeyboardShortcuts"),
            ],
            settings: .settings(
                base: [
                    // Tuist cannot infer a configuration-independent host when
                    // the app target uses unique names for inactive variants.
                    "TEST_HOST": "$(BUILT_PRODUCTS_DIR)/ClipKitty.app/$(BUNDLE_EXECUTABLE_FOLDER_PATH)/ClipKitty",
                    "BUNDLE_LOADER": "$(TEST_HOST)",
                    "OTHER_LDFLAGS": .array(["$(inherited)", "-lpurr"]),
                    "LIBRARY_SEARCH_PATHS": .array(["$(inherited)", "$(PROJECT_DIR)/Sources/ClipKittyRust"]),
                ]
            )
        ),

        // MARK: ClipKittyUITests — UI tests

        // Debug runs should sign locally so local UI test runs can execute without
        // requiring a Developer ID identity. Non-debug builds can still opt into
        // Developer ID signing for stable TCC behavior across rebuilds.
        .target(
            name: "ClipKittyUITests",
            destinations: .macOS,
            product: .uiTests,
            bundleId: "com.clipkitty.UITests",
            deploymentTargets: .macOS("14.0"),
            sources: ["Tests/UITests/**"],
            entitlements: .file(path: "Tests/UITests/ClipKittyUITests.entitlements"),
            dependencies: [
                .target(name: "ClipKitty"),
            ],
            settings: .settings(
                configurations: MacBuildVariant.allCases.map { $0.uiTestsConfiguration() }
            ),
            environmentVariables: [
                "CLIPKITTY_APP_PATH": "$(BUILT_PRODUCTS_DIR)/ClipKitty.app",
            ]
        ),

        // MARK: ClipKittyiOS — iPhone and iPad app

        .target(
            name: "ClipKittyiOS",
            destinations: [.iPhone, .iPad],
            product: .app,
            bundleId: "com.eviljuliette.clipkitty",
            deploymentTargets: .iOS("26.0"),
            infoPlist: .extendingDefault(with: [
                "CFBundleDisplayName": "ClipKitty",
                "CFBundleIconName": "AppIcon",
                "CFBundleDevelopmentRegion": "en",
                "CFBundleShortVersionString": "$(MARKETING_VERSION)",
                "CFBundleVersion": "$(CURRENT_PROJECT_VERSION)",
                "ITSAppUsesNonExemptEncryption": false,
                "LSApplicationCategoryType": "public.app-category.utilities",
                "NSHumanReadableCopyright": "Copyright © 2025 ClipKitty. All rights reserved.",
                "BGTaskSchedulerPermittedIdentifiers": [
                    "com.eviljuliette.clipkitty.sync.refresh",
                    "com.eviljuliette.clipkitty.sync.processing",
                ],
                "UIBackgroundModes": ["fetch", "processing", "remote-notification"],
                "UILaunchScreen": ["UIColorName": ""],
                // Tuist's default iOS Info.plist declares UIRequiredDevice
                // capabilities = [armv7]. This is an arm64-only iOS 26 app, so
                // its Mach-O has no armv7 slice and App Store Connect rejects
                // the upload as an invalid bundle (surfaced as the misleading
                // 90207 "does not contain a bundle executable"). Override with
                // the capability the binary actually satisfies.
                "UIRequiredDeviceCapabilities": ["arm64"],
            ]),
            sources: ["Sources/iOSApp/**", "Sources/AppShortcuts/**"],
            resources: [
                "AppIcon.icon",
                "Sources/iOSApp/Resources/Fonts/**",
                "Sources/iOSApp/Resources/Localizable.xcstrings",
                "Sources/iOSApp/Resources/AppShortcuts.xcstrings",
                "Sources/iOSApp/PrivacyInfo.xcprivacy",
            ],
            dependencies: [
                .target(name: "ClipKittyRust"),
                .target(name: "ClipKittyCore"),
                .target(name: "ClipKittyStore"),
                .target(name: "ClipKittyBrowser"),
                .target(name: "ClipKittyContentServices"),
                .target(name: "ClipKittyCloudSync"),
                .target(name: "ClipKittyShortcuts"),
                .target(name: "ClipKittyShare"),
            ],
            settings: .settings(
                base: [
                    "OTHER_LDFLAGS": .array(["$(inherited)", "-lpurr"]),
                    "LIBRARY_SEARCH_PATHS[sdk=iphoneos*]": .array([
                        "$(inherited)",
                        "$(PROJECT_DIR)/Sources/ClipKittyRust/ios-device",
                    ]),
                    "LIBRARY_SEARCH_PATHS[sdk=iphonesimulator*]": .array([
                        "$(inherited)",
                        "$(PROJECT_DIR)/Sources/ClipKittyRust/ios-simulator",
                    ]),
                    "DEVELOPMENT_TEAM": "ANBBV7LQ2P",
                    "SWIFT_EMIT_LOC_STRINGS": "YES",
                    "LOCALIZATION_PREFERS_STRING_CATALOGS": "YES",
                ],
                configurations: IOSBuildVariant.allCases.map { $0.iOSAppConfiguration() }
            )
        ),

        // MARK: ClipKittyShare — iOS Share Extension

        .target(
            name: "ClipKittyShare",
            destinations: [.iPhone, .iPad],
            product: .appExtension,
            bundleId: "com.eviljuliette.clipkitty.share",
            deploymentTargets: .iOS("26.0"),
            infoPlist: .extendingDefault(with: [
                "CFBundleDisplayName": "ClipKitty",
                "CFBundleShortVersionString": "$(MARKETING_VERSION)",
                "CFBundleVersion": "$(CURRENT_PROJECT_VERSION)",
                "NSExtension": [
                    "NSExtensionPointIdentifier": "com.apple.share-services",
                    "NSExtensionPrincipalClass": "$(PRODUCT_MODULE_NAME).ShareViewController",
                    "NSExtensionAttributes": [
                        "NSExtensionActivationRule": [
                            "NSExtensionActivationSupportsText": true,
                            "NSExtensionActivationSupportsWebURLWithMaxCount": 1,
                            "NSExtensionActivationSupportsImageWithMaxCount": 1,
                        ],
                    ],
                ],
            ]),
            sources: ["Sources/ShareExtension/**"],
            dependencies: [
                .target(name: "ClipKittyCore"),
            ],
            settings: .settings(
                base: [
                    "DEVELOPMENT_TEAM": "ANBBV7LQ2P",
                ],
                configurations: IOSBuildVariant.allCases.map { $0.shareExtensionConfiguration() }
            )
        ),

        // MARK: ClipKittyiOSTests — iOS integration tests

        .target(
            name: "ClipKittyiOSTests",
            destinations: .iOS,
            product: .unitTests,
            bundleId: "com.eviljuliette.clipkitty.tests.ios",
            deploymentTargets: .iOS("26.0"),
            sources: [
                "Tests/iOSTests/**",
                "Tests/TestSupport/**",
                "Tests/ShortcutContractTests/**",
                // Compile the share-provider boundary into the iOS test module
                // so synthetic NSItemProvider regressions exercise the exact
                // extension implementation.
                "Sources/ShareExtension/ShareView.swift",
            ],
            dependencies: [
                .target(name: "ClipKittyiOS"),
                .target(name: "ClipKittyRust"),
                .target(name: "ClipKittyCore"),
                .target(name: "ClipKittyStore"),
                .target(name: "ClipKittyBrowser"),
                .target(name: "ClipKittyContentServices"),
                .target(name: "ClipKittyCloudSync"),
                .target(name: "ClipKittyShortcuts"),
            ],
            settings: .settings(
                base: [
                    "SWIFT_ACTIVE_COMPILATION_CONDITIONS": .string(swiftCompilationConditions("ENABLE_ICLOUD_SYNC ENABLE_LINK_PREVIEWS")),
                    "OTHER_LDFLAGS": .array(["$(inherited)", "-lpurr"]),
                    "LIBRARY_SEARCH_PATHS[sdk=iphoneos*]": .array([
                        "$(inherited)",
                        "$(PROJECT_DIR)/Sources/ClipKittyRust/ios-device",
                    ]),
                    "LIBRARY_SEARCH_PATHS[sdk=iphonesimulator*]": .array([
                        "$(inherited)",
                        "$(PROJECT_DIR)/Sources/ClipKittyRust/ios-simulator",
                    ]),
                ]
            )
        ),

        // MARK: ClipKittyiOSSmokeTest — compile-time proof that the shared chain builds for iOS

        // This target exists solely to catch macOS leakage into shared/services code.
        // It imports all shared modules and builds for iOS; it is never shipped.
        .target(
            name: "ClipKittyiOSSmokeTest",
            destinations: .iOS,
            product: .app,
            bundleId: "com.eviljuliette.clipkitty.ios-smoke-test",
            deploymentTargets: .iOS("26.0"),
            sources: ["Sources/iOSSmokeTest/**"],
            dependencies: [
                .target(name: "ClipKittyRust"),
                .target(name: "ClipKittyCore"),
                .target(name: "ClipKittyStore"),
                .target(name: "ClipKittyBrowser"),
                .target(name: "ClipKittyContentServices"),
                .target(name: "ClipKittyCloudSync"),
                .target(name: "ClipKittyShortcuts"),
            ],
            settings: .settings(
                base: [
                    "OTHER_LDFLAGS": .array(["$(inherited)", "-lpurr"]),
                    "LIBRARY_SEARCH_PATHS[sdk=iphoneos*]": .array([
                        "$(inherited)",
                        "$(PROJECT_DIR)/Sources/ClipKittyRust/ios-device",
                    ]),
                    "LIBRARY_SEARCH_PATHS[sdk=iphonesimulator*]": .array([
                        "$(inherited)",
                        "$(PROJECT_DIR)/Sources/ClipKittyRust/ios-simulator",
                    ]),
                    "CODE_SIGNING_ALLOWED": "NO",
                ]
            )
        ),

        // MARK: ClipKittyiOSUITests — iOS UI tests (marketing screenshots)

        .target(
            name: "ClipKittyiOSUITests",
            destinations: .iOS,
            product: .uiTests,
            bundleId: "com.eviljuliette.clipkitty.uitests.ios",
            deploymentTargets: .iOS("26.0"),
            sources: ["Tests/iOSUITests/**"],
            dependencies: [
                .target(name: "ClipKittyiOS"),
            ],
            settings: .settings(
                base: [
                    "DEVELOPMENT_TEAM": "ANBBV7LQ2P",
                ]
            )
        ),
    ],
    schemes: [
        // Main development scheme
        .scheme(
            name: "ClipKitty",
            shared: true,
            buildAction: .buildAction(
                targets: [.target("ClipKitty")],
                preActions: [rustPreBuildAction(target: "ClipKitty")]
            ),
            testAction: .targets(
                [
                    .testableTarget(target: .target("ClipKittyTests")),
                ],
                configuration: "Debug"
            ),
            runAction: .runAction(
                configuration: "Debug",
                executable: .target("ClipKitty")
            )
        ),
    ] + MacBuildVariant.allCases.compactMap { $0.scheme() } + [
        // UI tests scheme
        .scheme(
            name: "ClipKittyUITests",
            shared: true,
            buildAction: .buildAction(
                targets: [
                    .target("ClipKittyUITests"),
                    .target("ClipKitty"),
                ],
                preActions: [rustPreBuildAction(target: "ClipKitty")]
            ),
            testAction: .testPlans(
                [
                    .relativeToRoot("Tests/UITests/ClipKittyUITests.xctestplan"),
                    .relativeToRoot("Tests/UITests/ClipKittyVideoRecording.xctestplan"),
                ],
                configuration: "Debug"
            )
        ),
        // iOS app scheme
        .scheme(
            name: "ClipKittyiOS",
            shared: true,
            buildAction: .buildAction(targets: [
                .target("ClipKittyiOS"),
                .target("ClipKittyShare"),
            ]),
            testAction: .targets(
                [.testableTarget(target: .target("ClipKittyiOSTests"))],
                configuration: "Debug"
            ),
            runAction: .runAction(
                configuration: "Debug",
                executable: .target("ClipKittyiOS")
            )
        ),
        // iOS App Store scheme
        .scheme(
            name: "ClipKittyiOS-AppStore",
            shared: true,
            buildAction: .buildAction(targets: [.target("ClipKittyiOS")]),
            runAction: .runAction(
                configuration: .configuration("AppStore"),
                executable: .target("ClipKittyiOS")
            ),
            archiveAction: .archiveAction(configuration: .configuration("AppStore"))
        ),
        // iOS UI tests scheme (marketing screenshots)
        .scheme(
            name: "ClipKittyiOSUITests",
            shared: true,
            buildAction: .buildAction(
                targets: [
                    .target("ClipKittyiOSUITests"),
                    .target("ClipKittyiOS"),
                ]
            ),
            testAction: .targets(
                [.testableTarget(target: .target("ClipKittyiOSUITests"))],
                configuration: "Debug"
            )
        ),
        // iOS smoke test — builds the shared chain for iOS to catch macOS leakage
        .scheme(
            name: "ClipKittyiOSSmokeTest",
            shared: true,
            buildAction: .buildAction(targets: [.target("ClipKittyiOSSmokeTest")])
        ),
    ],
    additionalFiles: [
        "Sources/MacApp/ClipKitty.oss.entitlements",
        "Sources/MacApp/ClipKitty.debug.entitlements",
        "Sources/MacApp/ClipKitty.sparkle.entitlements",
        "Sources/MacApp/ClipKitty.hardened.entitlements",
        "Sources/iOSApp/ClipKittyiOS.debug.entitlements",
    ]
)
