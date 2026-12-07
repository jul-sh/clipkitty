import ClipKittyBrowser
import ClipKittyCore
import ClipKittyRust
import ClipKittyStore
import PhotosUI
import SwiftUI
import UIKit

struct BottomControlBar: ViewModifier {
    @Binding var isSearchActive: Bool
    @Binding var searchFocusRequestID: Int
    @Binding var presentation: Presentation
    let mode: Mode

    enum Mode {
        case browsing
        case selecting(FeedSelectionActionBar)
    }

    @Environment(\.dockedKeyboardInset) private var dockedKeyboardInset
    @Environment(AppContainer.self) private var container
    @Environment(AppState.self) private var appState
    @Environment(BrowserViewModel.self) private var viewModel
    @Environment(HapticsClient.self) private var haptics
    @Environment(iOSSettingsStore.self) private var settings

    @State private var searchInputFocus = FloatingSearchInput.Focus()
    @State private var selectedPhoto: PhotosPickerItem?
    @State private var pasteClipboardTask: Task<Void, Never>?
    @State private var pasteClipboardRequestID: UUID?
    @State private var importPhotoTask: Task<Void, Never>?
    @State private var importPhotoRequestID: UUID?

    enum Presentation {
        case idle
        case addMenu
        case filterMenu
        case composingText
        case importingPhoto
    }

    @Namespace private var barNamespace

    func body(content: Content) -> some View {
        ActionBarPlacementReader { placement in
            content
                .adaptiveActionBar {
                    switch mode {
                    case .browsing: floatingBar.padding(.bottom, dockedKeyboardInset)
                    case let .selecting(bar): bar.padding(.bottom, dockedKeyboardInset)
                    }
                } actions: {
                    switch mode {
                    case .browsing: browsingToolbarContent
                    case let .selecting(bar): bar.toolbarContent
                    }
                }
                .modifier(NativeRailSearch(
                    placement: placement,
                    text: searchTextBinding,
                    isPresented: nativeSearchPresentation(for: placement)
                ))
                .autocorrectionDisabled()
                .onChange(of: placement) { _, _ in
                    switch presentation {
                    case .addMenu, .filterMenu: presentation = .idle
                    case .idle, .composingText, .importingPhoto: break
                    }
                }
        }
        .photosPicker(
            isPresented: Binding(
                get: {
                    if case .importingPhoto = presentation { return true }
                    return false
                },
                set: { presented in
                    if !presented, case .importingPhoto = presentation {
                        presentation = .idle
                    }
                }
            ),
            selection: $selectedPhoto,
            matching: .images
        )
        .sheet(isPresented: Binding(
            get: {
                if case .composingText = presentation { return true }
                return false
            },
            set: { presented in
                if !presented, case .composingText = presentation {
                    presentation = .idle
                }
            }
        )) {
            TextComposerView()
        }
        .onChange(of: selectedPhoto) { _, newItem in
            guard let newItem else { return }
            startImportPhoto(from: newItem)
        }
        // Search can be activated from outside the bar; make sure no create
        // sheet/menu covers it.
        .onChange(of: isSearchActive) { _, active in
            guard active else { return }
            withAnimation(.bouncy) {
                presentation = .idle
            }
        }
        .onDisappear {
            cancelPasteClipboard()
            cancelImportPhoto()
        }
    }

    private var floatingBar: some View {
        GlassEffectContainer(spacing: 20) {
            HStack(alignment: .bottom, spacing: 20) {
                // Left: search circle morphs into search field
                if isSearchActive {
                    searchField
                        .glassEffect(.regular, in: .capsule)
                        .glassEffectID("search", in: barNamespace)
                } else {
                    searchButton
                        .glassEffect(.regular.interactive(), in: .circle)
                        .glassEffectID("search", in: barNamespace)
                }

                // Center: filter — morphs between pill and expanded picker
                if !isSearchActive {
                    filterCluster
                }

                // Right: add cluster morphs into dismiss circle
                if isSearchActive {
                    dismissButton
                        .glassEffect(.regular.interactive(), in: .circle)
                        .glassEffectID("trailing", in: barNamespace)
                } else {
                    addCluster
                }
            }
        }
        // Expanded menus float above the bar without changing the
        // scroll view's reserved space as the device folds or resizes.
        .frame(height: 52, alignment: .bottom)
        .safeAreaPadding(.horizontal, 16)
        .padding(.bottom, 8)
    }

    private func nativeSearchPresentation(for placement: ActionBarPlacement) -> Binding<Bool> {
        Binding(
            get: {
                switch placement {
                case .horizontal: return false
                case .vertical: return isSearchActive
                }
            },
            set: { active in
                switch placement {
                case .horizontal: break
                case .vertical:
                    isSearchActive = active
                    if !active { viewModel.updateSearchText("") }
                }
            }
        )
    }

    @ToolbarContentBuilder
    private var browsingToolbarContent: some ToolbarContent {
        DefaultToolbarItem(kind: .search, placement: .bottomBar)
        ToolbarSpacer(.fixed, placement: .bottomBar)
        ToolbarItem(placement: .bottomBar) {
            Menu {
                ForEach(sortedFilterOptions, id: \.kind) { option in
                    Button {
                        selectCategory(option.kind)
                        haptics.fire(.selection)
                    } label: {
                        Label(option.title, systemImage: option.symbolName)
                    }
                    .accessibilityIdentifier("bottomBar.filterOption.\(option.identifierSuffix)")
                }
            } label: {
                Label(activeFilterDescriptor.title, systemImage: activeFilterDescriptor.symbolName)
            }
            .accessibilityIdentifier("bottomBar.filterPill")
        }
        ToolbarSpacer(.fixed, placement: .bottomBar)
        ToolbarItem(placement: .bottomBar) {
            Menu {
                Button { presentation = .importingPhoto } label: {
                    Label(String(localized: "Add Photo"), systemImage: "photo.badge.plus")
                }
                Button { presentation = .composingText } label: {
                    Label(String(localized: "Write Text"), systemImage: "square.and.pencil")
                }
                if !settings.autoAddFromClipboard {
                    Button { startPasteClipboard() } label: {
                        Label(String(localized: "Add from Clipboard"), systemImage: "doc.on.clipboard")
                    }
                }
            } label: {
                Label(String(localized: "Add new item"), systemImage: "plus")
            }
        }
    }

    // MARK: - Search button (collapsed)

    private var searchButton: some View {
        Button {
            withAnimation(.bouncy) {
                presentation = .idle
                searchFocusRequestID += 1
                isSearchActive = true
            }
        } label: {
            Image(systemName: "magnifyingglass")
                .font(.body.weight(.medium))
                .frame(width: 52, height: 52)
                .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(String(localized: "Search"))
        .accessibilityIdentifier("bottomBar.searchButton")
    }

    // MARK: - Search field (expanded)

    private var searchField: some View {
        FloatingSearchField(text: searchTextBinding, focusRequestID: searchFocusRequestID, focus: searchInputFocus)
    }

    // MARK: - Filter cluster (morphs between pill and expanded picker)

    private var filterCluster: some View {
        VStack(spacing: 8) {
            switch presentation {
            case .filterMenu:
                VStack(spacing: 12) {
                    ForEach(sortedFilterOptions, id: \.kind) { option in
                        let isActive = option.kind == viewModel.activeFilterKind
                        Button {
                            selectCategory(option.kind)
                            haptics.fire(.selection)
                            withAnimation(.bouncy) {
                                presentation = .idle
                            }
                        } label: {
                            HStack(spacing: 8) {
                                Image(systemName: option.symbolName)
                                    .font(.subheadline.weight(.medium))
                                    .frame(width: 24)
                                Text(option.title)
                                    .font(.subheadline.weight(.semibold))
                            }
                            .padding(.horizontal, 16)
                            .frame(height: 52)
                            .contentShape(Capsule())
                        }
                        .buttonStyle(.plain)
                        .glassEffect(
                            isActive ? .regular.interactive() : .regular,
                            in: .capsule
                        )
                        .accessibilityLabel(option.title)
                        .accessibilityAddTraits(isActive ? [.isSelected] : [])
                        .accessibilityIdentifier("bottomBar.filterOption.\(option.identifierSuffix)")
                    }
                }
                .glassEffectID("filter", in: barNamespace)
            case .idle, .addMenu, .composingText, .importingPhoto:
                Button {
                    withAnimation(.bouncy) {
                        presentation = .filterMenu
                    }
                } label: {
                    HStack(spacing: 6) {
                        Image(systemName: activeFilterDescriptor.symbolName)
                            .font(.subheadline.weight(.medium))
                        Text(activeFilterDescriptor.title)
                            .font(.subheadline.weight(.semibold))
                        Image(systemName: "chevron.up.chevron.down")
                            .font(.caption2.weight(.medium))
                            .foregroundStyle(.secondary)
                    }
                    .padding(.horizontal, 16)
                    .frame(height: 52)
                    .contentShape(Capsule())
                }
                .buttonStyle(.plain)
                .glassEffect(.regular.interactive(), in: .capsule)
                .glassEffectID("filter", in: barNamespace)
                .accessibilityIdentifier("bottomBar.filterPill")
            }
        }
    }

    // MARK: - Add cluster (expandable glass buttons)

    private var addCluster: some View {
        VStack(spacing: 12) {
            switch presentation {
            case .addMenu:
                Button {
                    withAnimation(.bouncy) { presentation = .importingPhoto }
                } label: {
                    Image(systemName: "photo.badge.plus")
                        .font(.body.weight(.medium))
                        .frame(width: 52, height: 52)
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .glassEffect(.regular.interactive(), in: .circle)
                .glassEffectID("add_photo", in: barNamespace)
                .accessibilityLabel(String(localized: "Add Photo"))

                Button {
                    withAnimation(.bouncy) { presentation = .composingText }
                } label: {
                    Image(systemName: "square.and.pencil")
                        .font(.body.weight(.medium))
                        .frame(width: 52, height: 52)
                        .contentShape(Circle())
                }
                .buttonStyle(.plain)
                .glassEffect(.regular.interactive(), in: .circle)
                .glassEffectID("add_text", in: barNamespace)
                .accessibilityLabel(String(localized: "Write Text"))

                // With auto-add on, everything on the pasteboard is ingested
                // each time the app comes to the foreground, so a manual
                // "add from clipboard" button would only ever duplicate that.
                if !settings.autoAddFromClipboard {
                    Button {
                        withAnimation(.bouncy) { presentation = .idle }
                        startPasteClipboard()
                    } label: {
                        Image(systemName: "doc.on.clipboard")
                            .font(.body.weight(.medium))
                            .frame(width: 52, height: 52)
                            .contentShape(Circle())
                    }
                    .buttonStyle(.plain)
                    .glassEffect(.regular.interactive(), in: .circle)
                    .glassEffectID("add_paste", in: barNamespace)
                    .accessibilityLabel(String(localized: "Add from Clipboard"))
                }
            case .idle, .filterMenu, .composingText, .importingPhoto:
                EmptyView()
            }

            Button {
                withAnimation(.bouncy) {
                    switch presentation {
                    case .addMenu:
                        presentation = .idle
                    case .idle, .filterMenu, .composingText, .importingPhoto:
                        presentation = .addMenu
                    }
                }
            } label: {
                switch presentation {
                case .addMenu:
                    addButtonImage(systemName: "xmark")
                case .idle, .filterMenu, .composingText, .importingPhoto:
                    addButtonImage(systemName: "plus")
                }
            }
            .buttonStyle(.plain)
            .glassEffect(.regular.interactive(), in: .circle)
            .glassEffectID("trailing", in: barNamespace)
            .accessibilityLabel(String(localized: "Add new item"))
        }
    }

    private func addButtonImage(systemName: String) -> some View {
        Image(systemName: systemName)
            .font(.body.weight(.medium))
            .contentTransition(.symbolEffect(.replace))
            .frame(width: 52, height: 52)
            .contentShape(Circle())
    }

    // MARK: - Dismiss search

    private var dismissButton: some View {
        Button {
            // The glass transition keeps the outgoing field mounted while it collapses.
            searchInputFocus.field?.dismissKeyboard(for: searchFocusRequestID)
            viewModel.updateSearchText("")
            withAnimation(.bouncy) {
                isSearchActive = false
            }
        } label: {
            Image(systemName: "xmark")
                .font(.body.weight(.medium))
                .frame(width: 52, height: 52)
                .contentShape(Circle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(String(localized: "Close search"))
        .accessibilityIdentifier("bottomBar.closeSearchButton")
    }

    // MARK: - Filter state

    private func selectCategory(_ kind: BrowserFilterKind) {
        settings.lastSelectedCategory = kind
        viewModel.applyFilter(kind)
    }

    /// The picker lists "All" plus every selectable filter from the shared
    /// catalog, with the active option sorted last (nearest the pill).
    private var sortedFilterOptions: [BrowserFilterDescriptor] {
        let allOptions = [allFilterOption] + viewModel.selectableFilters
        var options = allOptions.filter { $0.kind != viewModel.activeFilterKind }
        if let active = allOptions.first(where: { $0.kind == viewModel.activeFilterKind }) {
            options.append(active)
        }
        return options
    }

    private var allFilterOption: BrowserFilterDescriptor {
        viewModel.filterDescriptor(for: .all)
    }

    private var activeFilterDescriptor: BrowserFilterDescriptor {
        viewModel.appliedFilterDescriptor ?? allFilterOption
    }

    private var searchTextBinding: Binding<String> {
        Binding(
            get: { viewModel.searchText },
            set: { viewModel.updateSearchText($0) }
        )
    }

    // MARK: - Paste clipboard

    private func startPasteClipboard() {
        cancelPasteClipboard()
        let requestID = UUID()
        let pasteboardGeneration = container.clipboardService.pasteboardChangeCount
        pasteClipboardRequestID = requestID
        let task = Task { @MainActor in
            await pasteClipboard(
                requestID: requestID,
                generation: pasteboardGeneration
            )
        }
        pasteClipboardTask = task
        guard appState.registerForegroundTask(id: requestID, task: task) else {
            cancelPasteClipboard()
            return
        }
    }

    private func pasteClipboard(requestID: UUID, generation: Int) async {
        defer { finishPasteClipboard(requestID: requestID) }
        guard isCurrentPasteClipboardRequest(requestID) else { return }

        let readResult = await container.clipboardService
            .readCurrentClipboardForAutomaticIngest()
        guard isCurrentPasteClipboardRequest(requestID) else { return }
        guard container.clipboardService.pasteboardChangeCount == generation else {
            showPasteClipboardFailure(
                String(localized: "ClipKitty couldn't access this clipboard item. Check Paste permissions or try again.")
            )
            return
        }

        let result: Result<String, ClipboardError>
        switch readResult {
        case let .content(content):
            switch content {
            case let .image(data, analysis):
                result = await appState.saveImage(
                    imageData: data,
                    thumbnail: analysis.thumbnail,
                    sourceApp: "Pasteboard",
                    sourceAppBundleId: nil,
                    isAnimated: analysis.isAnimated
                )
            case let .link(url):
                guard let saveResult = await appState.savePasteboardContent(.link(url)) else {
                    showPasteClipboardFailure(String(localized: "Could not load item"))
                    return
                }
                result = saveResult
            case let .text(text):
                guard let saveResult = await appState.savePasteboardContent(.text(text)) else {
                    showPasteClipboardFailure(String(localized: "Could not load item"))
                    return
                }
                result = saveResult
            }
        case .ignored:
            showPasteClipboardFailure(
                String(localized: "This clipboard item is empty, unsupported, protected, or too large to add.")
            )
            return
        case .temporarilyUnavailable:
            showPasteClipboardFailure(
                String(localized: "ClipKitty couldn't access this clipboard item. Check Paste permissions or try again.")
            )
            return
        }

        if case .success = result {
            container.clipboardService.acknowledgeCurrentPasteboardGeneration(
                ifUnchangedFrom: generation
            )
            appState.refreshFeed()
        }
        guard isCurrentPasteClipboardRequest(requestID) else { return }
        presentAddResult(result)
    }

    private func isCurrentPasteClipboardRequest(_ requestID: UUID) -> Bool {
        !Task.isCancelled && pasteClipboardRequestID == requestID
    }

    private func showPasteClipboardFailure(_ message: String) {
        haptics.fire(.destructive)
        appState.showToast(.addFailed(message))
    }

    private func cancelPasteClipboard() {
        pasteClipboardRequestID = nil
        pasteClipboardTask?.cancel()
        pasteClipboardTask = nil
    }

    private func finishPasteClipboard(requestID: UUID) {
        appState.finishForegroundTask(id: requestID)
        guard pasteClipboardRequestID == requestID else { return }
        pasteClipboardRequestID = nil
        pasteClipboardTask = nil
    }

    // MARK: - Import photo

    private func startImportPhoto(from item: PhotosPickerItem) {
        importPhotoRequestID = nil
        importPhotoTask?.cancel()
        importPhotoTask = nil

        let requestID = UUID()
        importPhotoRequestID = requestID
        let task = Task { @MainActor in
            await importPhoto(from: item, requestID: requestID)
        }
        importPhotoTask = task
        guard appState.registerForegroundTask(id: requestID, task: task) else {
            cancelImportPhoto()
            return
        }
    }

    private func importPhoto(from item: PhotosPickerItem, requestID: UUID) async {
        defer { finishImportPhoto(requestID: requestID) }
        guard isCurrentImportPhotoRequest(requestID) else { return }

        guard let data = try? await item.loadTransferable(type: Data.self) else {
            guard isCurrentImportPhotoRequest(requestID) else { return }
            appState.showToast(.addFailed(String(localized: "Could not load photo")))
            return
        }
        guard isCurrentImportPhotoRequest(requestID) else { return }

        guard let analysis = await PhotoImportImagePreparer.prepare(data) else {
            guard isCurrentImportPhotoRequest(requestID) else { return }
            appState.showToast(.addFailed(String(localized: "Could not load photo")))
            return
        }
        guard isCurrentImportPhotoRequest(requestID) else { return }

        let result = await appState.saveImage(
            imageData: data,
            thumbnail: analysis.thumbnail,
            sourceApp: "Photos",
            sourceAppBundleId: nil,
            isAnimated: analysis.isAnimated
        )

        if case .success = result {
            appState.refreshFeed()
        }
        guard isCurrentImportPhotoRequest(requestID) else { return }
        presentAddResult(result)
    }

    private func isCurrentImportPhotoRequest(_ requestID: UUID) -> Bool {
        !Task.isCancelled && importPhotoRequestID == requestID
    }

    private func cancelImportPhoto() {
        importPhotoRequestID = nil
        importPhotoTask?.cancel()
        importPhotoTask = nil
        selectedPhoto = nil
    }

    private func finishImportPhoto(requestID: UUID) {
        appState.finishForegroundTask(id: requestID)
        guard importPhotoRequestID == requestID else { return }
        importPhotoRequestID = nil
        importPhotoTask = nil
        selectedPhoto = nil
    }

    private func presentAddResult(_ result: Result<String, ClipboardError>) {
        switch result {
        case .success:
            haptics.fire(.success)
            appState.showToast(.addSucceeded)
        case let .failure(error):
            haptics.fire(.destructive)
            appState.showToast(.addFailed(error.localizedDescription))
        }
    }
}

private struct FloatingSearchField: View {
    @Binding var text: String
    let focusRequestID: Int
    let focus: FloatingSearchInput.Focus

    var body: some View {
        HStack(spacing: 8) {
            Image(systemName: "magnifyingglass")
                .foregroundStyle(.secondary)
            FloatingSearchInput(text: $text, focusRequestID: focusRequestID, focus: focus)
            if !text.isEmpty {
                Button {
                    text = ""
                } label: {
                    Image(systemName: "xmark.circle.fill")
                        .foregroundStyle(.secondary)
                }
                .buttonStyle(.plain)
            }
        }
        .padding(.horizontal, 14)
        .frame(maxWidth: .infinity)
        .frame(height: 52)
    }
}

/// The field can request first responder as soon as UIKit attaches it to the
/// window, including when SwiftUI mounts it during a glass transition.
private struct FloatingSearchInput: UIViewRepresentable {
    @Binding var text: String
    let focusRequestID: Int
    let focus: Focus

    @MainActor
    final class Focus {
        weak var field: SearchTextField?
    }

    func makeCoordinator() -> Coordinator {
        Coordinator(text: $text)
    }

    func makeUIView(context: Context) -> SearchTextField {
        let field = SearchTextField()
        field.placeholder = String(localized: "Search")
        field.font = .preferredFont(forTextStyle: .body)
        field.adjustsFontForContentSizeCategory = true
        field.autocorrectionType = .no
        field.spellCheckingType = .no
        field.returnKeyType = .search
        field.accessibilityIdentifier = "bottomBar.searchField"
        field.delegate = context.coordinator
        field.addTarget(context.coordinator, action: #selector(Coordinator.editingChanged), for: .editingChanged)
        focus.field = field
        return field
    }

    func updateUIView(_ field: SearchTextField, context: Context) {
        context.coordinator.text = $text
        if field.text != text {
            field.text = text
        }
        field.requestFocus(focusRequestID)
    }

    final class SearchTextField: UITextField {
        private enum FocusRequest {
            case awaiting(Int)
            case handled(Int)
        }

        private var focusRequest: FocusRequest?

        func requestFocus(_ id: Int) {
            switch focusRequest {
            case .awaiting(id), .handled(id):
                return
            case .awaiting, .handled, nil:
                focusRequest = .awaiting(id)
            }
            focusAfterAttachment()
        }

        func dismissKeyboard(for id: Int) {
            focusRequest = .handled(id)
            resignFirstResponder()
        }

        override func didMoveToWindow() {
            super.didMoveToWindow()
            focusAfterAttachment()
        }

        private func focusAfterAttachment() {
            guard window != nil, case let .awaiting(id) = focusRequest else { return }
            DispatchQueue.main.async { [weak self] in
                guard let self, self.window != nil,
                      case .awaiting(id) = self.focusRequest
                else { return }
                if self.becomeFirstResponder() {
                    self.focusRequest = .handled(id)
                }
            }
        }
    }

    final class Coordinator: NSObject, UITextFieldDelegate {
        var text: Binding<String>

        init(text: Binding<String>) {
            self.text = text
        }

        @objc func editingChanged(_ field: UITextField) {
            text.wrappedValue = field.text ?? ""
        }

        func textFieldShouldReturn(_ textField: UITextField) -> Bool {
            textField.resignFirstResponder()
            return true
        }
    }
}

/// Read the system's placement inside the navigation content, so changes to
/// display, pose, or Split View use the same rail as the navigation buttons.
enum ActionBarPlacement: Equatable {
    case horizontal
    case vertical
}

struct ActionBarPlacementReader<Content: View>: View {
    @ViewBuilder let content: (ActionBarPlacement) -> Content

    var body: some View {
        if #available(iOS 27.1, *) {
            SystemActionBarPlacementReader(content: content)
        } else {
            content(.horizontal)
        }
    }
}

@available(iOS 27.1, *)
private struct SystemActionBarPlacementReader<Content: View>: View {
    @Environment(\.toolbarVerticalEdge) private var verticalEdge
    @ViewBuilder let content: (ActionBarPlacement) -> Content

    var body: some View {
        let placement: ActionBarPlacement = switch verticalEdge {
        case .some: .vertical
        case .none: .horizontal
        }
        content(placement)
    }
}

extension View {
    func adaptiveActionBar<Bar: View, Actions: ToolbarContent>(
        @ViewBuilder bar: @escaping () -> Bar,
        @ToolbarContentBuilder actions: @escaping () -> Actions
    ) -> some View {
        ActionBarPlacementReader { placement in
            switch placement {
            case .horizontal:
                self.safeAreaInset(edge: .bottom, spacing: 0, content: bar)
            case .vertical:
                self.toolbar(content: actions)
            }
        }
    }
}

private struct NativeRailSearch: ViewModifier {
    let placement: ActionBarPlacement
    @Binding var text: String
    @Binding var isPresented: Bool

    func body(content: Content) -> some View {
        switch placement {
        case .horizontal:
            content
        case .vertical:
            content.searchable(text: $text, isPresented: $isPresented, placement: .toolbar)
        }
    }
}
