import SwiftUI

/// What the host knows about the guest. It shows no request data and no
/// credential.
struct DiagnosticsView: View {
    @ObservedObject var controller: GuestHostController

    var body: some View {
        List {
            Section("Guest") {
                value("State", controller.phase.name, identifier: "diagnostics-phase")
                value("Root",
                      controller.reusedVerifiedRoot ? String(localized: "reused verified root")
                                                    : String(localized: "imported root"),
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
                value("Guest leg", HostBundle.guestVersion ?? String(localized: "unknown"),
                      identifier: "diagnostics-guest-version")
                value("iSH revision", HostBundle.ishRevision ?? String(localized: "unknown"),
                      identifier: "diagnostics-ish-revision")
            }
        }
        .textSelection(.enabled)
        .navigationTitle("Diagnostics")
        .navigationBarTitleDisplayMode(.inline)
    }

    private func value(_ title: LocalizedStringKey, _ value: String, identifier: String) -> some View {
        LabeledContent(title, value: value).accessibilityIdentifier(identifier)
    }

    private func text(_ text: String, identifier: String) -> some View {
        Text(text).font(.footnote.monospaced()).accessibilityIdentifier(identifier)
    }
}

private extension GuestHostPhase {
    var name: String {
        switch self {
        case .preparing: return String(localized: "preparing")
        case .providerSetupRequired: return String(localized: "provider setup required")
        case .provisioning: return String(localized: "verifying the pinned inputs")
        case .booting: return String(localized: "booting")
        case .running: return String(localized: "running")
        case .exited: return String(localized: "ended")
        case .failed: return String(localized: "failed")
        case .interrupted: return String(localized: "interrupted")
        }
    }

    var failure: String? {
        guard case .failed(let message) = self else { return nil }
        return message
    }
}
