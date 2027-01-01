import Foundation
import SwiftUI

/// The native iOS host for the leg guest.
///
/// The host embeds the pinned iSH revision vendored under `vendor/ish`, the
/// pinned guest bundle and the pinned Alpine root. On launch it verifies both
/// pinned inputs, imports them into a fakefs root and runs `leg-web`, which
/// serves the chat, next to `leg-tui` on a pseudo terminal.
@main
struct LegHostApp: App {
    @StateObject private var controller: GuestHostController
    @StateObject private var chat: ChatModel
    @Environment(\.scenePhase) private var scenePhase

    init() {
        let controller = GuestHostController()
        let chat = ChatModel(sessions: controller.sessionClient)
        chat.publishFile = { try controller.publishChatFile($0, name: $1, id: $2) }
        chat.discardFile = { controller.discardChatFile($0, id: $1) }
        chat.guestIsStale = { [weak controller] in controller?.hasNewProvider == true }
        chat.restartGuest = { [weak controller] in controller?.restartForChat() }
        _controller = StateObject(wrappedValue: controller)
        _chat = StateObject(wrappedValue: chat)
    }

    var body: some Scene {
        WindowGroup {
            LegRootView(controller: controller, chat: chat)
                .onAppear { controller.start() }
                .onOpenURL { url in controller.handleOpenURL(url) }
                .onChange(of: scenePhase) { phase in
                    switch phase {
                    case .background:
                        // iOS does not run the guest in the background, so
                        // the session stops at the boundary of the host,
                        // unless an approved Shortcut run is pending.
                        controller.handleBackground()
                    case .active:
                        controller.handleForeground()
                    default:
                        break
                    }
                }
        }
    }
}

/// The chat, with the terminal screen behind it.
///
/// The terminal screen is always there, so its web view keeps the screen of
/// the guest while the chat covers it.
struct LegRootView: View {
    @ObservedObject var controller: GuestHostController
    @ObservedObject var chat: ChatModel
    @Environment(\.scenePhase) private var scenePhase
    @State private var sheet: ChatSheet?

    var body: some View {
        ZStack {
            GuestHostScreen(controller: controller)
                .allowsHitTesting(controller.showsTerminal)
                .accessibilityHidden(!controller.showsTerminal)
                // The keyboard of the chat does not resize the terminal.
                .ignoresSafeArea(.keyboard, edges: controller.showsTerminal ? [] : .all)
            if showsChat {
                ChatScreen(chat: chat, controller: controller) { sheet = $0 }
            } else if !controller.showsTerminal {
                ProviderSetupView(controller: controller, required: true, onAbout: { sheet = .about })
                    .background(Color(.systemBackground).ignoresSafeArea())
            }
        }
        // The terminal is dark, the other screens follow the system.
        .preferredColorScheme(controller.showsTerminal ? .dark : nil)
        .sheet(item: $sheet) { sheet in
            switch sheet {
            case .provider:
                ProviderSetupView(controller: controller, required: false, onDismiss: { self.sheet = nil })
            case .shortcuts:
                ShortcutSetupView(controller: controller, onDismiss: { self.sheet = nil })
            case .about:
                AboutView(controller: controller, onDismiss: { self.sheet = nil })
            case .diagnostics:
                NavigationStack {
                    DiagnosticsView(controller: controller)
                        .toolbar {
                            ToolbarItem(placement: .confirmationAction) {
                                Button("Done") { self.sheet = nil }
                                    .accessibilityIdentifier("diagnostics-done")
                            }
                        }
                }
            }
        }
        .onAppear { chat.hostChanged(isRunning: isRunning) }
        .onChange(of: isRunning) { chat.hostChanged(isRunning: $0) }
        .onChange(of: resumesChat) { resumes in
            if resumes { controller.retry() }
        }
    }

    /// Without a provider the setup form comes first.
    private var showsChat: Bool {
        !controller.showsTerminal && controller.phase != .providerSetupRequired
    }

    private var isRunning: Bool { controller.phase == .running }

    /// Whether the chat is on the screen of a guest that iOS stopped. The
    /// terminal shows that state and waits for the user instead.
    private var resumesChat: Bool {
        showsChat && scenePhase == .active && controller.phase == .interrupted
    }
}

/// The screen: the terminal once the guest runs, the progress before that.
struct GuestHostScreen: View {
    @ObservedObject var controller: GuestHostController
    @State private var showingProviderSettings = false
    @State private var showingShortcutSettings = false
    @State private var showingAbout = false

    /// The identity of the terminal.
    ///
    /// The terminal is the last child of the stack in every phase of the
    /// host, so it is the same view in every one of them. The identity makes
    /// that certain: the web view of the terminal is not built again when
    /// the phase changes, and the screen of the guest is not lost when the
    /// session is interrupted or started again.
    static let terminalID = "guest-terminal"

    var body: some View {
        ZStack {
            Color.black.ignoresSafeArea()

            VStack(spacing: 0) {
                switch controller.phase {
                case .providerSetupRequired:
                    // The root view has its own form over a hidden terminal.
                    if controller.showsTerminal {
                        ProviderSetupView(controller: controller, required: true, showsHostState: true,
                                          onAbout: { showingAbout = true })
                    }
                case .running:
                    runningHeader
                case .exited:
                    statusView(title: "The guest program ended",
                              detail: controller.detail,
                              identifier: "guest-exited")
                case .interrupted:
                    // The terminal stays on the screen when the session was
                    // interrupted: it holds the screen of the guest as it
                    // was when the session stopped.
                    statusView(title: "The session was interrupted",
                              detail: controller.detail,
                              identifier: "guest-interrupted",
                              expands: false)
                case .failed(let message):
                    // The terminal stays on the screen when the guest could
                    // not start: the host writes what went wrong into it,
                    // and the terminal is where the guest would have spoken.
                    statusView(title: "The guest could not start",
                              detail: message,
                              expands: false)
                default:
                    statusView(title: title, detail: controller.detail)
                }
                // The terminal is the last child of the stack in every phase
                // of the host, so it is the same view in every one of them:
                // the web view of the terminal is not built again when the
                // phase changes, and the screen of the guest is not lost.
                GuestTerminalView(controller: controller)
                    .id(GuestHostScreen.terminalID)
                    .frame(height: showsTerminal ? nil : 0)
            }
        }
        .sheet(isPresented: $showingProviderSettings) {
            ProviderSetupView(controller: controller,
                              required: false,
                              showsHostState: true,
                              onDismiss: { showingProviderSettings = false })
        }
        .sheet(isPresented: $showingShortcutSettings) {
            ShortcutSetupView(controller: controller,
                              onDismiss: { showingShortcutSettings = false })
        }
        .sheet(isPresented: $showingAbout) {
            AboutView(controller: controller, onDismiss: { showingAbout = false })
        }
    }

    /// The rows above the terminal of a guest that runs.
    private var runningHeader: some View {
        VStack(spacing: 0) {
            statusBar
            stateRow
            controlRow
            attachmentRow
        }
    }

    /// The images the user picks for the guest draft.
    ///
    /// Each staged image shows its preview, its source marker and safe
    /// filename, its type and its size, and can be inserted into the draft
    /// at the cursor or removed. Text still pastes through the keyboard.
    private var attachmentRow: some View {
        VStack(alignment: .leading, spacing: 4) {
            HStack(spacing: 6) {
                attachmentButton("Photo", source: .photos, identifier: "attach-photos")
                attachmentButton("File", source: .files, identifier: "attach-files")
                attachmentButton("Paste image", source: .pasteboard, identifier: "attach-pasteboard")
                Spacer(minLength: 0)
            }
            ForEach(controller.attachments) { attachment in
                HStack(spacing: 6) {
                    if let preview = controller.attachmentPreviews[attachment.id] {
                        Image(uiImage: preview)
                            .resizable()
                            .scaledToFill()
                            .frame(width: 28, height: 28)
                            .clipped()
                            .accessibilityHidden(true)
                    }
                    Text(verbatim: "\(attachment.label) · \(attachment.mediaType) · \(attachment.sizeText)")
                        .font(.caption2.monospaced())
                        .lineLimit(1)
                        .truncationMode(.middle)
                        .accessibilityIdentifier("attachment-preview")
                    Spacer(minLength: 0)
                    Button("Insert") { controller.insertAttachment(id: attachment.id) }
                        .font(.caption.monospaced())
                        .disabled(controller.insertingAttachment != nil)
                        .accessibilityIdentifier("attachment-insert")
                    Button("Remove") { controller.removeAttachment(id: attachment.id) }
                        .font(.caption.monospaced())
                        .foregroundStyle(Color.red)
                        .disabled(controller.insertingAttachment == attachment.id)
                        .accessibilityIdentifier("attachment-remove")
                }
            }
            if !controller.attachmentStatus.isEmpty {
                Text(controller.attachmentStatus)
                    .font(.caption2)
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("attachment-status")
            }
        }
        .padding(.horizontal, 8)
        .padding(.bottom, 4)
    }

    private func attachmentButton(_ label: LocalizedStringKey, source: ImageAttachmentSource,
                                  identifier: String) -> some View {
        Button {
            controller.attachImage(from: source)
        } label: {
            Text(label)
                .font(.caption.monospaced())
                .padding(.horizontal, 4)
                .padding(.vertical, 2)
                .background(Color.white.opacity(0.12))
                .foregroundStyle(Color.white)
        }
        .buttonStyle(.plain)
        .disabled(controller.isAcquiringAttachment)
        .accessibilityIdentifier(identifier)
    }

    /// Whether the terminal is on the screen in this phase.
    private var showsTerminal: Bool {
        switch controller.phase {
        case .running, .interrupted, .failed:
            return true
        default:
            return false
        }
    }

    /// The bar above the terminal. It records whether this launch imported
    /// the guest root or reused the verified one, and the size the guest
    /// terminal was told about.
    private var statusBar: some View {
        HStack(spacing: 8) {
            chatButton
                .font(.caption2.monospaced())
            Text(controller.reusedVerifiedRoot ? "reused verified root" : "imported root")
                .font(.caption2.monospaced())
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .minimumScaleFactor(0.6)
                .accessibilityIdentifier("guest-root-state")
            Spacer()
            if !controller.terminalSize.isEmpty {
                Text(verbatim: "\(controller.terminalSize.columns)x\(controller.terminalSize.rows)")
                    .font(.caption2.monospaced())
                    .foregroundStyle(.secondary)
                    .accessibilityIdentifier("guest-terminal-size")
            }
            Button("Provider") { showingProviderSettings = true }
                .font(.caption2.monospaced())
                .accessibilityIdentifier("provider-settings")
            Button("Shortcuts") { showingShortcutSettings = true }
                .font(.caption2.monospaced())
                .accessibilityIdentifier("shortcut-settings")
            Button("About") { showingAbout = true }
                .font(.caption2.monospaced())
                .accessibilityIdentifier("about")
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 4)
    }

    private var chatButton: some View {
        Button("‹ Chat") { controller.showsTerminal = false }
            .accessibilityIdentifier("terminal-chat")
    }

    /// What the host did in this run.
    ///
    /// The line holds the lifecycle counts and the fixture observation. It
    /// carries no request data and no credential.
    private var stateRow: some View {
        HStack(spacing: 8) {
            Text(controller.state.summary)
                .font(.caption2.monospaced())
                .foregroundStyle(.secondary)
                .lineLimit(1)
                .minimumScaleFactor(0.5)
                .accessibilityIdentifier("guest-fixture-state")
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 2)
    }

    /// The keys the software keyboard cannot send.
    ///
    /// The row sits above the terminal, so it stays reachable while the
    /// software keyboard covers the lower half of the screen. Without it a
    /// guest program could not be interrupted without a hardware keyboard.
    private var controlRow: some View {
        HStack(spacing: 6) {
            ForEach(Self.controlKeys) { key in
                Button {
                    controller.sendInput(key.sequence)
                } label: {
                    Text(key.label)
                        .font(.caption.monospaced())
                        .frame(minWidth: 26)
                        .padding(.vertical, 2)
                        .background(Color.white.opacity(0.12))
                        .foregroundStyle(key.label == Self.interruptLabel ? Color.red : Color.white)
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier(key.identifier)
            }
            #if DEBUG
            // A fixture run offers the send key on the screen, so the test
            // can drive one turn reproducibly.
            if controller.isFixtureRun {
                Button {
                    controller.sendInput(GuestTerminalKey.submit)
                } label: {
                    Text(Self.submitLabel)
                        .font(.caption.monospaced())
                        .frame(minWidth: 26)
                        .padding(.vertical, 2)
                        .background(Color.white.opacity(0.12))
                        .foregroundStyle(Color.white)
                }
                .buttonStyle(.plain)
                .accessibilityIdentifier("guest-key-submit")
            }
            #endif
            Spacer(minLength: 0)
        }
        .padding(.horizontal, 8)
        .padding(.vertical, 4)
    }

    /// The label of the interrupt control.
    private static let interruptLabel = "ctrl-c"
    /// The label of the send control.
    private static let submitLabel = "send"

    /// The keys the host offers, in the order they are shown.
    private static let controlKeys: [ControlKey] = [
        ControlKey(identifier: "guest-key-escape", label: "esc", sequence: GuestTerminalKey.escape),
        ControlKey(identifier: "guest-key-tab", label: "tab", sequence: GuestTerminalKey.tab),
        ControlKey(identifier: "guest-key-left", label: "←", sequence: GuestTerminalKey.left),
        ControlKey(identifier: "guest-key-up", label: "↑", sequence: GuestTerminalKey.up),
        ControlKey(identifier: "guest-key-down", label: "↓", sequence: GuestTerminalKey.down),
        ControlKey(identifier: "guest-key-right", label: "→", sequence: GuestTerminalKey.right),
        ControlKey(identifier: "guest-key-interrupt", label: interruptLabel,
                   sequence: GuestTerminalKey.interrupt),
    ]

    /// One of the keys the host offers.
    private struct ControlKey: Identifiable {
        let identifier: String
        let label: String
        let sequence: String

        var id: String { identifier }
    }

    private var title: LocalizedStringKey {
        switch controller.phase {
        case .preparing: return "Preparing the guest"
        case .providerSetupRequired: return "Provider setup required"
        case .provisioning: return "Verifying the pinned inputs"
        case .booting: return "Booting the guest"
        case .running: return "Running the guest"
        case .exited: return "The guest program ended"
        case .failed: return "The guest could not start"
        case .interrupted: return "The session was interrupted"
        }
    }

    /// The status of the host.
    ///
    /// The view fills the screen unless it sits above the terminal: there the
    /// terminal takes the room the status does not need.
    private func statusView(title: LocalizedStringKey,
                            detail: String,
                            identifier: String? = nil,
                            expands: Bool = true) -> some View {
        VStack(alignment: .leading, spacing: 16) {
            chatButton
            Text(verbatim: "Leg Agent")
                .font(.largeTitle.bold())
            Text(title)
                .font(.headline)
                .accessibilityIdentifier(identifier ?? "guest-status-title")
            if !detail.isEmpty {
                Text(detail)
                    .font(.footnote)
                    .foregroundStyle(.secondary)
                    .textSelection(.enabled)
                    .accessibilityIdentifier("guest-status-detail")
            }
            Text(controller.state.summary)
                .font(.caption2.monospaced())
                .foregroundStyle(.secondary)
                .accessibilityIdentifier("guest-fixture-state")
            Divider()
            LabeledContent("Vendored iSH revision", value: HostBundle.ishRevision ?? String(localized: "unknown"))
            Button("Provider settings") { showingProviderSettings = true }
                .accessibilityIdentifier("provider-settings")
            Button("Shortcut settings") { showingShortcutSettings = true }
                .accessibilityIdentifier("shortcut-settings")
            Button("About") { showingAbout = true }
                .accessibilityIdentifier("about")
            if controller.reusedVerifiedRoot {
                LabeledContent("Guest root", value: String(localized: "reused the verified root"))
            }
            if case .failed = controller.phase {
                Button("Try again") { controller.retry() }
                    .accessibilityIdentifier("guest-retry")
            }
            if case .interrupted = controller.phase {
                Button("Try again") { controller.retry() }
                    .accessibilityIdentifier("guest-retry")
            }
            Spacer()
        }
        .padding()
        .frame(maxWidth: .infinity,
               maxHeight: expands ? .infinity : nil,
               alignment: .topLeading)
    }
}

/// A text the app carries and shows in About.
struct BundledDocument: Identifiable {
    let id: String
    let title: String
    let resource: String
    /// What the screen says when the build does not carry the text.
    var missingText = String(localized: "This build does not carry this text. See the source code link in About.")

    var text: String? {
        guard let url = Bundle.main.resourceURL?.appendingPathComponent(resource) else { return nil }
        return try? String(contentsOf: url, encoding: .utf8)
    }
}

enum HostBundle {
    /// The version and the build number, such as `0.1.0 (420)`.
    static let version: String = {
        let info = Bundle.main.infoDictionary ?? [:]
        let version = info["CFBundleShortVersionString"] as? String ?? "unknown"
        let build = info["CFBundleVersion"] as? String ?? "unknown"
        return "\(version) (\(build))"
    }()

    /// The leg release of the pinned guest bundle.
    static let guestVersion: String? = {
        guard let url = Bundle.main.url(forResource: "PinnedInputs", withExtension: "plist"),
              let plist = NSDictionary(contentsOf: url),
              let compatibility = plist["compatibility"] as? [String: Any] else { return nil }
        return compatibility["leg_version"] as? String
    }()

    /// The texts of About, in the order they are listed.
    ///
    /// The notices of the guest programs are generated by
    /// `scripts/archive-release.sh`, so a development build has none.
    static let documents = [
        BundledDocument(id: "privacy", title: String(localized: "Privacy"), resource: "PRIVACY.md"),
        BundledDocument(id: "notices", title: String(localized: "Third party notices"), resource: "THIRD_PARTY_NOTICES.md"),
        BundledDocument(id: "alpine-licenses", title: String(localized: "Alpine package licenses"),
                        resource: "ALPINE_LICENSES.txt"),
        BundledDocument(id: "guest-notices", title: String(localized: "Guest program notices"),
                        resource: "GuestNotices/leg-THIRD_PARTY_NOTICES.txt",
                        missingText: String(localized: "A development build does not carry the notices of the guest programs. ios/scripts/archive-release.sh generates them for a release.")),
        BundledDocument(id: "license", title: String(localized: "GNU GPL, version 3"), resource: "LICENSE"),
        BundledDocument(id: "license-ios", title: String(localized: "iSH additional terms"), resource: "LICENSE.IOS"),
    ]

    /// Revision marker of the vendored iSH runtime, bundled from
    /// `vendor/ish/ISH_REVISION`.
    static let ishRevision: String? = {
        guard let url = Bundle.main.url(forResource: "ISH_REVISION", withExtension: nil),
            let contents = try? String(contentsOf: url, encoding: .utf8)
        else {
            return nil
        }
        return contents.trimmingCharacters(in: .whitespacesAndNewlines)
    }()

    /// The mobile-only Skill staged into the guest's existing Skills v1 root.
    static let shortcutSkillURL: URL? =
        Bundle.main.url(forResource: "SKILL", withExtension: "md",
                        subdirectory: "BridgeSkills/shortcuts")
}
