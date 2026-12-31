import SwiftUI

/// The way to everything that is not the conversation.
struct SettingsView: View {
    @ObservedObject var controller: GuestHostController
    /// Closes the settings and brings the terminal forward.
    let onTerminal: () -> Void
    let onDismiss: () -> Void

    private enum Screen: String, Identifiable {
        case provider, shortcuts, about
        var id: String { rawValue }
    }

    @State private var screen: Screen?

    var body: some View {
        NavigationStack {
            List {
                Section {
                    row("Provider", symbol: "cloud", identifier: "settings-provider") { screen = .provider }
                    row("Shortcuts", symbol: "bolt", identifier: "settings-shortcuts") { screen = .shortcuts }
                }
                Section {
                    row("Terminal", symbol: "terminal", identifier: "settings-terminal", action: onTerminal)
                    NavigationLink {
                        DiagnosticsView(controller: controller)
                    } label: {
                        Label("Diagnostics", systemImage: "stethoscope")
                    }
                    .accessibilityIdentifier("settings-diagnostics")
                    row("About", symbol: "info.circle", identifier: "settings-about") { screen = .about }
                }
            }
            .navigationTitle("Settings")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done", action: onDismiss)
                        .accessibilityIdentifier("settings-done")
                }
            }
        }
        .sheet(item: $screen) { screen in
            switch screen {
            case .provider:
                ProviderSetupView(controller: controller, required: false, onDismiss: { self.screen = nil })
            case .shortcuts:
                ShortcutSetupView(controller: controller, onDismiss: { self.screen = nil })
            case .about:
                AboutView(controller: controller, onDismiss: { self.screen = nil })
            }
        }
    }

    private func row(_ title: String, symbol: String, identifier: String,
                     action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Label(title, systemImage: symbol)
        }
        .foregroundStyle(.primary)
        .accessibilityIdentifier(identifier)
    }
}

/// What the host knows about the guest. It shows no request data and no
/// credential.
struct DiagnosticsView: View {
    @ObservedObject var controller: GuestHostController

    var body: some View {
        List {
            Section("Guest") {
                value("State", controller.phase.name, identifier: "diagnostics-phase")
                value("Root", controller.reusedVerifiedRoot ? "reused verified root" : "imported root",
                      identifier: "diagnostics-root")
                value("Terminal size", "\(controller.terminalSize.columns)x\(controller.terminalSize.rows)",
                      identifier: "diagnostics-terminal-size")
            }
            Section("Detail") {
                text(controller.phase.failure ?? controller.detail, identifier: "diagnostics-detail")
            }
            Section("Counters") {
                text(controller.state.summary, identifier: "diagnostics-state")
            }
            Section("Versions") {
                value("App", HostBundle.version, identifier: "diagnostics-version")
                value("Guest leg", HostBundle.guestVersion ?? "unknown", identifier: "diagnostics-guest-version")
                value("iSH revision", HostBundle.ishRevision ?? "unknown", identifier: "diagnostics-ish-revision")
            }
        }
        .textSelection(.enabled)
        .navigationTitle("Diagnostics")
        .navigationBarTitleDisplayMode(.inline)
    }

    private func value(_ title: String, _ value: String, identifier: String) -> some View {
        LabeledContent(title, value: value).accessibilityIdentifier(identifier)
    }

    private func text(_ text: String, identifier: String) -> some View {
        Text(text).font(.footnote.monospaced()).accessibilityIdentifier(identifier)
    }
}

private extension GuestHostPhase {
    var name: String {
        switch self {
        case .preparing: return "preparing"
        case .providerSetupRequired: return "provider setup required"
        case .provisioning: return "verifying the pinned inputs"
        case .booting: return "booting"
        case .running: return "running"
        case .exited: return "ended"
        case .failed: return "failed"
        case .interrupted: return "interrupted"
        }
    }

    var failure: String? {
        guard case .failed(let message) = self else { return nil }
        return message
    }
}
