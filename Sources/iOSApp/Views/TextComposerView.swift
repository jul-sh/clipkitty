import ClipKittyStore
import SwiftUI

/// Only the draft survives a foreground session. Saves belong to the
/// session that owns the store and are cancelled when it suspends.
@MainActor
@Observable
final class TextDraft {
    var text = ""
}

struct TextComposerView: View {
    @Environment(AppContainer.self) private var container
    @Environment(AppState.self) private var appState
    @Environment(HapticsClient.self) private var haptics
    @Environment(iOSSettingsStore.self) private var settings
    @Environment(\.dockedKeyboardInset) private var dockedKeyboardInset
    @Environment(HomeFeedRestoration.self) private var restoration

    @Bindable var draft: TextDraft
    @State private var save: SaveRequest?

    private struct SaveRequest {
        let id: UUID
        let task: Task<Void, Never>
    }

    private var canSave: Bool {
        !draft.text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty
    }

    var body: some View {
        NavigationStack {
            TextEditor(text: $draft.text)
                .disabled(save != nil)
                .autocorrectionDisabled(!settings.autocorrectNotes)
                .font(.body)
                .padding()
                .padding(.bottom, dockedKeyboardInset)
                .navigationTitle(String(localized: "New Text"))
                .navigationBarTitleDisplayMode(.inline)
                .toolbar {
                    ToolbarItem(placement: .cancellationAction) {
                        Button(String(localized: "Cancel")) {
                            restoration.dismissComposer(draft)
                        }
                    }
                    ToolbarItem(placement: .confirmationAction) {
                        Button(String(localized: "Save")) {
                            startSavingText()
                        }
                        .disabled(!canSave || save != nil)
                    }
                }
        }
        // Sheets are hosted separately from RootView, so they need their own
        // docked-only keyboard policy.
        .avoidsOnlyDockedKeyboard()
        .onDisappear {
            cancelSavingText()
        }
    }

    private func startSavingText() {
        guard save == nil else { return }
        let trimmed = draft.text.trimmingCharacters(in: .whitespacesAndNewlines)
        guard !trimmed.isEmpty else { return }

        let requestID = UUID()
        let task = Task { @MainActor in
            await saveText(trimmed, requestID: requestID)
        }
        save = SaveRequest(id: requestID, task: task)
        guard appState.registerForegroundTask(id: requestID, task: task) else {
            cancelSavingText()
            return
        }
    }

    private func saveText(_ text: String, requestID: UUID) async {
        defer { finishSavingText(requestID: requestID) }
        guard isCurrentSaveRequest(requestID) else { return }

        let result = await container.repository.saveText(
            text: text,
            sourceApp: "Manual",
            sourceAppBundleId: nil
        )
        if case .success = result {
            appState.refreshFeed()
            // The store can commit just as suspension cancels the task.
            // Retire the saved draft even if the old UI can no longer respond.
            restoration.dismissComposer(draft)
        }
        guard isCurrentSaveRequest(requestID) else { return }

        switch result {
        case .success:
            haptics.fire(.success)
            appState.showToast(.addSucceeded)
        case let .failure(error):
            haptics.fire(.destructive)
            appState.showToast(.addFailed(error.localizedDescription))
        }
    }

    private func isCurrentSaveRequest(_ requestID: UUID) -> Bool {
        !Task.isCancelled && save?.id == requestID
    }

    private func cancelSavingText() {
        save?.task.cancel()
        save = nil
    }

    private func finishSavingText(requestID: UUID) {
        appState.finishForegroundTask(id: requestID)
        guard save?.id == requestID else { return }
        save = nil
    }
}
