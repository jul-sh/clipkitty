import ClipKittyBrowser
import ClipKittyCore
import ClipKittyRust
import SwiftUI
import UIKit

/// iOS TextKit 2 preview renderer for text/color items.
/// Renders Rust-provided highlights via `NSTextLayoutManager.setRenderingAttributes`
/// without mutating text storage. Supports inline editing with text change callbacks.
struct TextPreviewView: UIViewRepresentable {
    enum Find {
        case disabled
        case enabled(request: UUID?)
    }

    let itemId: String
    let text: String
    var highlights: [Utf16HighlightRange] = []
    var initialScrollHighlightIndex: UInt64?
    var isEditable: Bool = true
    var autocorrectionEnabled: Bool = true
    var fontPreference: AppFontPreference = .system
    var previewStyle: PreviewFontPreference = .coding
    var find = Find.disabled

    var onTextChange: ((String) -> Void)?
    var onEditingStateChange: ((Bool) -> Void)?

    /// PostScript name of the preview font for the active typeface + spacing
    /// preference (monospace vs proportional), matching the macOS preview pane.
    private var previewFontName: String {
        switch previewStyle {
        case .coding:
            return FontManager.monoName(for: fontPreference)
        case .proportional:
            return FontManager.sansSerifName(for: fontPreference)
        }
    }

    /// The UIFont for the active preview preferences, falling back to the system
    /// monospaced font when the custom face is unavailable. Scaled for Dynamic
    /// Type; the text view re-applies the scale itself when the size changes.
    private var previewFont: UIFont {
        let base = UIFont(name: previewFontName, size: 16)
            ?? UIFont.monospacedSystemFont(ofSize: 16, weight: .regular)
        return DynamicTypeScaling.scaledFont(base)
    }

    func makeUIView(context: Context) -> UITextView {
        makeTextView(coordinator: context.coordinator)
    }

    func makeTextView(coordinator: Coordinator) -> UITextView {
        let textView = UITextView(usingTextLayoutManager: true)
        textView.isEditable = isEditable
        textView.adjustsFontForContentSizeCategory = true
        textView.isSelectable = true
        if case .enabled = find {
            textView.isFindInteractionEnabled = true
        }
        textView.backgroundColor = .clear
        textView.textContainerInset = UIEdgeInsets(top: 16, left: 12, bottom: 16, right: 12)
        textView.font = previewFont
        textView.textColor = .label
        textView.alwaysBounceVertical = true
        textView.keyboardDismissMode = .interactive
        textView.autocorrectionType = autocorrectionEnabled ? .yes : .no
        textView.autocapitalizationType = .none
        textView.smartQuotesType = .no
        textView.smartDashesType = .no
        textView.accessibilityIdentifier = "PreviewTextView"

        textView.delegate = coordinator
        coordinator.onTextChange = onTextChange
        coordinator.onEditingStateChange = onEditingStateChange

        return textView
    }

    func updateUIView(_ textView: UITextView, context: Context) {
        updateTextView(textView, coordinator: context.coordinator)
        if case let .enabled(request?) = find,
           context.coordinator.lastFindRequest != request
        {
            context.coordinator.lastFindRequest = request
            textView.findInteraction?.presentFindNavigator(showingReplace: false)
        }
    }

    func updateTextView(_ textView: UITextView, coordinator: Coordinator) {
        let itemChanged = coordinator.currentItemId != itemId

        if itemChanged {
            coordinator.currentItemId = itemId
            coordinator.isEditing = false
            coordinator.lastHighlights = []
            coordinator.currentMatchRanges = []
        }

        coordinator.onTextChange = onTextChange
        coordinator.onEditingStateChange = onEditingStateChange
        textView.isEditable = isEditable

        let autocorrectionType: UITextAutocorrectionType = autocorrectionEnabled ? .yes : .no
        if textView.autocorrectionType != autocorrectionType {
            textView.autocorrectionType = autocorrectionType
            if textView.isFirstResponder {
                textView.reloadInputViews()
            }
        }

        let textChanged = itemChanged || (!coordinator.isEditing && textView.text != text)
        let highlightsChanged = coordinator.lastHighlights != highlights
        // The font picker can change the preview typeface/spacing while a preview
        // is open; re-apply the font live, mirroring the macOS preview pane.
        let fontChanged = coordinator.lastFontName != previewFontName

        guard itemChanged || textChanged || highlightsChanged || fontChanged else { return }

        // Clear previous highlights
        if let tlm = textView.textLayoutManager, !coordinator.currentMatchRanges.isEmpty {
            clearHighlightRenderingAttributes(matchRanges: coordinator.currentMatchRanges, from: tlm)
        }

        if textChanged {
            let font = previewFont
            coordinator.lastFontName = previewFontName
            let paragraphStyle = NSMutableParagraphStyle()
            paragraphStyle.lineBreakMode = .byWordWrapping
            let attributed = NSAttributedString(string: text, attributes: [
                .font: font,
                .foregroundColor: UIColor.label,
                .paragraphStyle: paragraphStyle,
            ])
            textView.attributedText = attributed

            if itemChanged {
                textView.setContentOffset(.zero, animated: false)
                textView.selectedRange = NSRange(location: 0, length: 0)
            }
        } else if fontChanged {
            // Font-only change (e.g. the typeface picker) with the text and item
            // unchanged: restyle the existing content in place so we never clobber
            // an in-progress edit or move the caret. Highlights are re-applied below.
            let font = previewFont
            coordinator.lastFontName = previewFontName
            let selectedRange = textView.selectedRange
            let fullRange = NSRange(location: 0, length: (textView.text as NSString).length)
            textView.textStorage.addAttribute(.font, value: font, range: fullRange)
            textView.typingAttributes[.font] = font
            textView.selectedRange = selectedRange
        }

        // Resolve and apply new highlights
        let newMatchRanges = resolveTextRanges(highlights: highlights, layoutManager: textView.textLayoutManager)
        coordinator.currentMatchRanges = newMatchRanges
        coordinator.lastHighlights = highlights
        applyHighlightAttributes(matchRanges: newMatchRanges, to: textView)

        // Scroll to initial highlight
        if itemChanged || highlightsChanged, !highlights.isEmpty {
            let targetHighlight: Utf16HighlightRange
            if let initialScrollHighlightIndex {
                let index = Int(initialScrollHighlightIndex)
                targetHighlight = highlights.indices.contains(index) ? highlights[index] : highlights[0]
            } else {
                targetHighlight = highlights[0]
            }
            scrollToHighlight(targetHighlight, in: textView)
        }
    }

    func makeCoordinator() -> Coordinator {
        Coordinator()
    }

    // MARK: - Highlight Resolution

    struct MatchRange {
        let range: NSTextRange
        let kind: HighlightKind
    }

    private func resolveTextRanges(
        highlights: [Utf16HighlightRange],
        layoutManager: NSTextLayoutManager?
    ) -> [MatchRange] {
        guard let tlm = layoutManager,
              let tcm = tlm.textContentManager else { return [] }

        return highlights.compactMap { highlight in
            let nsRange = highlight.nsRange

            guard let start = tcm.location(tcm.documentRange.location, offsetBy: nsRange.location),
                  let end = tcm.location(start, offsetBy: nsRange.length) else { return nil }

            guard let textRange = NSTextRange(location: start, end: end) else { return nil }
            return MatchRange(
                range: textRange,
                kind: highlight.kind
            )
        }
    }

    private func clearHighlightRenderingAttributes(
        matchRanges: [MatchRange],
        from textLayoutManager: NSTextLayoutManager
    ) {
        for matchRange in matchRanges {
            textLayoutManager.removeRenderingAttribute(.backgroundColor, for: matchRange.range)
            textLayoutManager.removeRenderingAttribute(.underlineStyle, for: matchRange.range)
        }
    }

    private func applyHighlightAttributes(
        matchRanges: [MatchRange],
        to textView: UITextView
    ) {
        guard let textLayoutManager = textView.textLayoutManager else { return }

        for matchRange in matchRanges {
            let style = HighlightAppearance.style(for: matchRange.kind)
            var attrs: [NSAttributedString.Key: Any] = [
                .backgroundColor: UIColor(style.backgroundColor),
            ]
            if style.underlineStyle {
                attrs[.underlineStyle] = NSUnderlineStyle.single.rawValue
            }
            textLayoutManager.setRenderingAttributes(attrs, for: matchRange.range)
        }
    }

    // MARK: - Scroll

    private func scrollToHighlight(_ highlight: Utf16HighlightRange, in textView: UITextView) {
        let nsRange = highlight.nsRange
        guard nsRange.location + nsRange.length <= (textView.text as NSString).length else { return }

        // Use UITextView's built-in scroll with a slight delay to ensure layout is ready
        DispatchQueue.main.async {
            guard let start = textView.position(from: textView.beginningOfDocument, offset: nsRange.location),
                  let end = textView.position(from: start, offset: nsRange.length),
                  let textRange = textView.textRange(from: start, to: end)
            else { return }

            let rect = textView.firstRect(for: textRange)
            guard !rect.isNull, !rect.isInfinite else { return }

            // Place the highlight roughly 1/3 from the top
            let visibleHeight = textView.bounds.height - textView.contentInset.top - textView.contentInset.bottom
            let targetY = rect.midY - (visibleHeight / 3)
            let maxY = max(0, textView.contentSize.height - textView.bounds.height)
            let clampedY = min(max(0, targetY), maxY)
            textView.setContentOffset(CGPoint(x: 0, y: clampedY), animated: false)
        }
    }

    // MARK: - Coordinator

    class Coordinator: NSObject, UITextViewDelegate {
        var lastHighlights: [Utf16HighlightRange] = []
        var currentMatchRanges: [MatchRange] = []
        var currentItemId: String = ""
        var lastFontName: String = ""
        var lastFindRequest: UUID?
        var isEditing = false
        var onTextChange: ((String) -> Void)?
        var onEditingStateChange: ((Bool) -> Void)?

        func textViewDidBeginEditing(_: UITextView) {
            isEditing = true
            onEditingStateChange?(true)
        }

        func textViewDidEndEditing(_: UITextView) {
            isEditing = false
            onEditingStateChange?(false)
        }

        func textViewDidChange(_ textView: UITextView) {
            onTextChange?(textView.text)
        }
    }
}
