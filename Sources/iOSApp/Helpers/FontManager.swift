import ClipKittyCore
import CoreText
import SwiftUI
import UIKit

enum FontManager {
    static func registerFonts() {
        guard let resourceURL = Bundle.main.resourceURL else { return }

        // Tuist flattens resources into the app bundle root
        guard let fontFiles = try? FileManager.default.contentsOfDirectory(
            at: resourceURL,
            includingPropertiesForKeys: nil
        ).filter({ $0.pathExtension == "ttf" || $0.pathExtension == "otf" }),
            !fontFiles.isEmpty
        else { return }

        for fontURL in fontFiles {
            var errorRef: Unmanaged<CFError>?
            if !CTFontManagerRegisterFontsForURL(fontURL as CFURL, .process, &errorRef) {
                _ = errorRef?.takeRetainedValue()
            }
        }
    }
}

/// Dynamic Type for point-sized fonts. Every card body, excerpt and preview
/// goes through `AppFont`, so this is the one place the user's text size
/// reaches the content rather than only the system-styled chrome around it.
/// `.custom(_:size:relativeTo:)` scales live; `.system(size:)` is fixed, so
/// it is run through `UIFontMetrics` at evaluation time instead.
enum DynamicTypeScaling {
    static func scaled(_ size: CGFloat) -> CGFloat {
        UIFontMetrics(forTextStyle: .body).scaledValue(for: size)
    }

    static func scaledFont(_ font: UIFont) -> UIFont {
        UIFontMetrics(forTextStyle: .body).scaledFont(for: font)
    }
}

enum AppFont {
    /// System fonts have private names that UIKit can't reliably load with
    /// UIFont(name:size:). Keep their spacing choice until the renderer creates them.
    private enum Face {
        case custom(UIFont)
        case system(PreviewFontPreference, size: CGFloat)

        init(typeface: AppFontPreference, style: PreviewFontPreference, size: CGFloat) {
            let size = AppFontMetrics.size(size, for: typeface)
            switch typeface {
            case .system:
                self = .system(style, size: size)
            case .iosevkaCharon:
                let name = switch style {
                case .coding: "IosevkaCharonMono-Regular"
                case .proportional: "IosevkaCharon-Regular"
                }
                self = UIFont(name: name, size: size).map(Face.custom) ?? .system(style, size: size)
            }
        }
    }

    /// The app UI font for the active typeface preference.
    static func ui(_ preference: AppFontPreference, size: CGFloat, weight: Font.Weight? = nil) -> Font {
        preview(typeface: preference, style: .proportional, size: size, weight: weight)
    }

    /// The preview-pane text font for a given (typeface, preview-style) pair.
    static func preview(
        typeface: AppFontPreference,
        style: PreviewFontPreference,
        size: CGFloat,
        weight: Font.Weight? = nil
    ) -> Font {
        let font: Font = switch Face(typeface: typeface, style: style, size: size) {
        case let .custom(font):
            .custom(font.fontName, size: font.pointSize, relativeTo: .body)
        case let .system(.coding, size):
            .system(size: DynamicTypeScaling.scaled(size), design: .monospaced)
        case let .system(.proportional, size):
            .system(size: DynamicTypeScaling.scaled(size))
        }
        return font.withWeight(weight)
    }

    static func previewUIFont(typeface: AppFontPreference, style: PreviewFontPreference, size: CGFloat) -> UIFont {
        let base: UIFont = switch Face(typeface: typeface, style: style, size: size) {
        case let .custom(font):
            font
        case let .system(.coding, size):
            .monospacedSystemFont(ofSize: size, weight: .regular)
        case let .system(.proportional, size):
            .systemFont(ofSize: size)
        }
        return DynamicTypeScaling.scaledFont(base)
    }
}

extension Font {
    func withWeight(_ weight: Font.Weight?) -> Font {
        guard let weight else { return self }
        return self.weight(weight)
    }
}
