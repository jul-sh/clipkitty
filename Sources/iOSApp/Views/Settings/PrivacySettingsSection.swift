import SwiftUI

struct PrivacySettingsSection: View {
    @Environment(iOSSettingsStore.self) private var settings

    var body: some View {
        @Bindable var settings = settings

        Section {
            PrivacyToggleRow(
                title: String(localized: "Generate Link Previews"),
                description: String(localized: "Downloads web content. May trigger tracking links."),
                isOn: $settings.generateLinkPreviews
            )

            PrivacyToggleRow(
                title: String(localized: "Allow Shortcuts to Read History"),
                description: String(localized: "Lets Shortcuts and automations read your clipboard history."),
                isOn: $settings.allowShortcutsReadAccess
            )

            PrivacyToggleRow(
                title: String(localized: "Capture Sensitive Clips"),
                description: String(localized: "Saves clips marked sensitive by apps, such as passwords and codes."),
                isOn: $settings.captureSensitiveClips
            )
        } header: {
            Text(String(localized: "Privacy"))
        } footer: {
            Text(String(localized: "Clipboard history is excluded from device backups to protect sensitive clips. Use iCloud Sync to keep your history across devices."))
        }
    }
}

private struct PrivacyToggleRow: View {
    let title: String
    let description: String
    @Binding var isOn: Bool

    var body: some View {
        Toggle(isOn: $isOn) {
            VStack(alignment: .leading, spacing: 2) {
                Text(title)
                Text(description)
                    .font(.caption)
                    .foregroundStyle(.secondary)
                    .fixedSize(horizontal: false, vertical: true)
            }
        }
    }
}
