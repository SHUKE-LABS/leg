import SwiftUI

/// The colors of the chat.
enum ChatColor {
    static let background = Color(hex: 0xfbfaf8)
    static let ink = Color(hex: 0x1d1c1a)
    static let green = Color(hex: 0x2f6b57)
    static let muted = Color(hex: 0x7d7970)
    static let chevron = Color(hex: 0xb5b0a5)
    static let line = Color(hex: 0xeeebe5)
    static let fieldLine = Color(hex: 0xdfdbd2)
    static let disabled = Color(hex: 0xd5d1c8)
    static let quietButton = Color(hex: 0xf0ede7)
    static let card = Color(hex: 0xfff6ee)
    static let cardLine = Color(hex: 0xf0d9c2)
}

private extension Color {
    init(hex: UInt32) {
        self.init(red: Double(hex >> 16 & 0xff) / 255, green: Double(hex >> 8 & 0xff) / 255,
                  blue: Double(hex & 0xff) / 255)
    }
}

private struct ChatExamples: View {
    @ObservedObject var registry: ShortcutRegistrationStore
    let photos: PhotoLibraryAuthorizationState
    let fill: (String) -> Void
    let add: () -> Void

    var body: some View {
        let videos = photos != .denied && photos != .restricted
        if videos { example("Find recent videos in Photos", id: "videos") }
        example("Import a file from Files", id: "files")
        if registry.registrations.isEmpty {
            Button("Add Shortcut", action: add).accessibilityIdentifier("example-add")
        } else {
            ForEach(registry.registrations.prefix(videos ? 2 : 3)) { shortcut in
                example(shortcut.example, id: shortcut.name)
            }
        }
    }

    private func example(_ prompt: String, id: String) -> some View {
        Button { fill(prompt) } label: {
            Text(prompt).multilineTextAlignment(.leading).foregroundStyle(ChatColor.green)
        }
        .accessibilityIdentifier("example-\(id)")
    }
}

extension ShortcutRegistration {
    var example: String {
        switch inputKind {
        case .text: return "Run \(name) with the text Hello"
        case .json: return "Run \(name) with JSON {\"message\":\"Hello\"}"
        case .file: return "Import a file from Files and run \(name) with it, replacing the clipboard"
        }
    }
}

/// The main screen: one conversation with leg.
struct ChatScreen: View {
    @ObservedObject var chat: ChatModel
    @ObservedObject var controller: GuestHostController
    let onSettings: () -> Void

    @State private var openedTool: ChatTool?
    @State private var openedError: RawError?
    /// Whether new text scrolls into view. Dragging up turns it off.
    @State private var followsEnd = true
    @FocusState private var isTyping: Bool

    private struct RawError: Identifiable {
        let text: String
        var id: String { text }
    }

    private static let endID = "chat-end"
    private static let maximumWidth: CGFloat = 700

    var body: some View {
        VStack(spacing: 0) {
            navigationBar
            conversation
            preview
            composer
        }
        .background(ChatColor.background.ignoresSafeArea())
        .foregroundStyle(ChatColor.ink)
        .tint(ChatColor.green)
        .onChange(of: phase) { if $0 == .active { photos = LivePhotoLibrary().authorizationStatus() } }
        .sheet(isPresented: $showingShortcuts) {
            ShortcutSetupView(controller: controller, onDismiss: { showingShortcuts = false })
        }
        .sheet(item: $openedTool) { tool in
            ChatDetailSheet(title: tool.title, sections: [("Input", tool.inputText), ("Output", tool.outputText)])
        }
        .sheet(item: $openedError) { error in
            ChatDetailSheet(title: "Error", sections: [("", error.text)])
        }
    }

    // MARK: - Bars

    private var navigationBar: some View {
        HStack {
            barButton("gearshape", label: "Settings", identifier: "chat-settings", action: onSettings)
            Spacer()
            // The first prompt names the conversation.
            Text(chat.exchanges.first?.prompt ?? "New chat")
                .font(.system(size: 17, weight: .semibold))
                .lineLimit(1)
                .accessibilityIdentifier("chat-title")
            Spacer()
            barButton("square.and.pencil", label: "New conversation", identifier: "chat-new") {
                chat.startNewConversation()
                followsEnd = true
            }
            .disabled(!canStartNew)
            .opacity(canStartNew ? 1 : 0.3)
        }
        .padding(.horizontal, 8)
        .frame(height: 50)
        .overlay(alignment: .bottom) { ChatColor.line.frame(height: 1) }
    }

    private var canStartNew: Bool { !chat.isBusy && !chat.exchanges.isEmpty }

    private func barButton(_ symbol: String, label: String, identifier: String,
                           action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.system(size: 19))
                .frame(width: 44, height: 44)
        }
        .accessibilityLabel(label)
        .accessibilityIdentifier(identifier)
    }

    @State private var showingShortcuts = false
    @State private var picking = false
    @State private var photos = LivePhotoLibrary().authorizationStatus()
    @Environment(\.scenePhase) private var phase

    private func pick(photo: Bool) {
        picking = true
        chat.inputError = nil
        Task {
            defer { picking = false }
            do {
                chat.preview = try await controller.pickForChat(photo: photo)
            } catch let error as ImageAttachmentFailure {
                if error != .cancelled { chat.inputError = error.message }
            } catch {
                chat.inputError = "Could not open this item."
            }
        }
    }

    @ViewBuilder private var preview: some View {
        if let item = chat.preview {
            HStack {
                if case .image(_, _, _, let image?) = item {
                    Image(uiImage: image).resizable().scaledToFit().frame(width: 40, height: 40)
                }
                Text(item.label).lineLimit(2).accessibilityIdentifier("chat-preview")
                Spacer()
                Button("Remove") { chat.removePreview() }.accessibilityIdentifier("chat-remove")
            }
            .padding(.horizontal)
            if !chat.canSend { Text("Add a message to send this item.").font(.caption) }
        }
        if let error = chat.inputError { Text(error).font(.caption).foregroundStyle(.red) }
    }

    private var composer: some View {
        HStack(alignment: .bottom, spacing: 9) {
            Menu {
                Button("Photo") { pick(photo: true) }
                    .accessibilityIdentifier("chat-add-Photo")
                Button("File") { pick(photo: false) }
                    .accessibilityIdentifier("chat-add-File")
                Button("Paste") { chat.paste(UIPasteboard.general.string) }
                    .accessibilityIdentifier("chat-add-Paste")
            } label: {
                Image(systemName: "plus.circle").font(.title2).frame(width: 38, height: 38)
            }
            .accessibilityLabel("Add")
            .accessibilityIdentifier("chat-add")
            .disabled(!chat.isConnected || chat.isBusy || picking || chat.preview != nil)
            TextField("Ask for something…", text: $chat.draft, axis: .vertical)
                .lineLimit(1...6)
                .font(.system(size: 16))
                .padding(.horizontal, 14)
                .padding(.vertical, 8)
                .frame(minHeight: 38)
                .background(Color.white, in: RoundedRectangle(cornerRadius: 20))
                .overlay { RoundedRectangle(cornerRadius: 20).stroke(ChatColor.fieldLine) }
                .focused($isTyping)
                .accessibilityIdentifier("chat-input")
            if chat.isBusy {
                roundButton(color: ChatColor.ink, label: "Stop", identifier: "chat-stop", action: chat.stop) {
                    RoundedRectangle(cornerRadius: 2).frame(width: 12, height: 12)
                }
                .disabled(chat.isStopping)
                .opacity(chat.isStopping ? 0.5 : 1)
            } else {
                roundButton(color: chat.canSend ? ChatColor.green : ChatColor.disabled,
                            label: "Send", identifier: "chat-send", action: send) {
                    Image(systemName: "arrow.up").font(.system(size: 17, weight: .semibold))
                }
                .disabled(!chat.canSend || picking)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .frame(maxWidth: Self.maximumWidth)
    }

    private func roundButton(color: Color, label: String, identifier: String, action: @escaping () -> Void,
                             @ViewBuilder symbol: () -> some View) -> some View {
        Button(action: action) {
            symbol()
                .foregroundStyle(Color.white)
                .frame(width: 38, height: 38)
                .background(color, in: Circle())
        }
        .buttonStyle(.plain)
        .accessibilityLabel(label)
        .accessibilityIdentifier(identifier)
    }

    private func send() {
        followsEnd = true
        chat.send()
    }

    private func retry() {
        followsEnd = true
        chat.retry()
    }

    // MARK: - Conversation

    @ViewBuilder
    private var conversation: some View {
        if chat.exchanges.isEmpty {
            GeometryReader { space in
                ScrollView {
                    VStack(alignment: .leading, spacing: 13) {
                        Text("What should your phone do for you?")
                            .font(.system(size: 25, weight: .bold))
                            .accessibilityIdentifier("chat-empty")
                        ChatExamples(registry: controller.shortcutRegistry, photos: photos, fill: { request in
                            if !chat.draft.isEmpty { chat.draft += "\n" }
                            chat.draft += request
                            isTyping = true
                        }, add: { showingShortcuts = true })
                        hostStatus
                    }
                    .padding(16)
                    .frame(maxWidth: .infinity, minHeight: space.size.height, alignment: .topLeading)
                    // Handle taps inside the scroll view without grouping the example buttons.
                    .background { ChatColor.background.onTapGesture { isTyping = false } }
                }
                .accessibilityIdentifier("chat-examples")
                .scrollDismissesKeyboard(.interactively)
            }
            .frame(maxWidth: Self.maximumWidth, maxHeight: .infinity)
        } else {
            ScrollViewReader { proxy in
                ScrollView {
                    VStack(alignment: .leading, spacing: 13) {
                        ForEach(chat.exchanges) { exchange in
                            ChatExchangeView(exchange: exchange,
                                             isLast: exchange.id == chat.exchanges.last?.id,
                                             onTool: { openedTool = $0 },
                                             onRawError: { openedError = RawError(text: $0) },
                                             onRetry: retry,
                                             onSettings: onSettings)
                        }
                        hostStatus
                        Color.clear.frame(height: 1).id(Self.endID)
                    }
                    .padding(.horizontal, 16)
                    .padding(.top, 18)
                    .frame(maxWidth: Self.maximumWidth)
                    .frame(maxWidth: .infinity)
                }
                .scrollDismissesKeyboard(.interactively)
                .simultaneousGesture(DragGesture().onChanged { drag in
                    // Pulling the text down looks back; pushing it up goes on.
                    followsEnd = drag.translation.height < 0
                })
                .onAppear { proxy.scrollTo(Self.endID, anchor: .bottom) }
                .onChange(of: chat.exchanges) { _ in
                    if followsEnd { proxy.scrollTo(Self.endID, anchor: .bottom) }
                }
                .onChange(of: isTyping) { typing in
                    guard typing, followsEnd else { return }
                    // The keyboard makes the list shorter after the focus.
                    DispatchQueue.main.asyncAfter(deadline: .now() + 0.4) {
                        withAnimation { proxy.scrollTo(Self.endID, anchor: .bottom) }
                    }
                }
            }
        }
    }

    /// One line while leg starts, or a card when it cannot.
    @ViewBuilder
    private var hostStatus: some View {
        switch controller.phase {
        case .exited:
            ChatCard(sentence: "leg stopped.", hint: "Start it again to go on.",
                     raw: controller.detail, identifier: "chat-host-error",
                     action: "Start leg", onAction: controller.restartForChat,
                     onRaw: { openedError = RawError(text: $0) }, onSettings: onSettings)
        case .failed(let message):
            ChatCard(sentence: "leg could not start.", hint: "Settings shows the diagnostics.",
                     raw: message, identifier: "chat-host-error",
                     action: "Try again", onAction: controller.restartForChat,
                     onRaw: { openedError = RawError(text: $0) }, onSettings: onSettings)
        case .running where chat.serviceError != nil:
            ChatCard(sentence: "leg does not answer.", hint: "Nothing you wrote is lost.",
                     raw: chat.serviceError ?? "", identifier: "chat-host-error",
                     action: "Try again", onAction: chat.reconnect,
                     onRaw: { openedError = RawError(text: $0) }, onSettings: onSettings)
        default:
            if !chat.isConnected {
                HStack(spacing: 7) {
                    ProgressView().controlSize(.small)
                    Text(chat.isBusy ? "leg is starting. Your message goes out when it is ready."
                                     : "leg is starting. You can type already.")
                        .accessibilityIdentifier("chat-starting")
                }
                .font(.system(size: 14.5))
                .foregroundStyle(ChatColor.muted)
            }
        }
    }
}

/// One prompt with its reply.
private struct ChatExchangeView: View {
    let exchange: ChatExchange
    let isLast: Bool
    let onTool: (ChatTool) -> Void
    let onRawError: (String) -> Void
    let onRetry: () -> Void
    let onSettings: () -> Void

    var body: some View {
        prompt
        ForEach(Array(exchange.parts.enumerated()), id: \.offset) { _, part in
            switch part {
            case .text(let text):
                Text(text.trimmingCharacters(in: .newlines))
                    .font(.system(size: 16.5))
                    .lineSpacing(6)
                    .textSelection(.enabled)
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .accessibilityIdentifier("chat-reply")
            case .tool(let tool):
                ChatToolLine(tool: tool) { onTool(tool) }
            }
        }
        switch exchange.state {
        case .waiting, .done:
            EmptyView()
        case .running:
            ProgressView()
                .controlSize(.small)
                .accessibilityIdentifier("chat-running")
        case .stopped:
            Text("You stopped this reply.")
                .font(.system(size: 14.5))
                .foregroundStyle(ChatColor.muted)
                .accessibilityIdentifier("chat-stopped")
        case .interrupted:
            ChatCard(sentence: "This reply was interrupted.",
                     hint: "iOS stops leg while the app is in the background.",
                     raw: "", identifier: "chat-interrupted",
                     action: isLast ? "Retry" : nil, onAction: onRetry,
                     onRaw: onRawError, onSettings: nil)
        case .failed(let failure):
            ChatCard(sentence: failure.sentence, hint: failure.hint, raw: failure.raw,
                     identifier: "chat-error",
                     action: isLast ? "Retry" : nil, onAction: onRetry,
                     onRaw: onRawError, onSettings: onSettings)
        }
    }

    private var prompt: some View {
        HStack(spacing: 0) {
            // The bubble leaves 18 percent of the row free.
            Spacer(minLength: 56)
            Text(exchange.prompt)
                .font(.system(size: 16.5))
                .lineSpacing(3)
                .foregroundStyle(Color.white)
                .textSelection(.enabled)
                .padding(.horizontal, 15)
                .padding(.vertical, 11)
                .background(ChatColor.green, in: ChatBubble())
                .accessibilityIdentifier("chat-prompt")
        }
    }
}

/// A rounded rectangle whose lower right corner is tighter.
private struct ChatBubble: Shape {
    func path(in rect: CGRect) -> Path {
        let radius = min(20, rect.height / 2)
        let tight = min(6, radius)
        var path = Path()
        path.move(to: CGPoint(x: rect.midX, y: rect.minY))
        path.addArc(tangent1End: CGPoint(x: rect.maxX, y: rect.minY),
                    tangent2End: CGPoint(x: rect.maxX, y: rect.maxY), radius: radius)
        path.addArc(tangent1End: CGPoint(x: rect.maxX, y: rect.maxY),
                    tangent2End: CGPoint(x: rect.minX, y: rect.maxY), radius: tight)
        path.addArc(tangent1End: CGPoint(x: rect.minX, y: rect.maxY),
                    tangent2End: CGPoint(x: rect.minX, y: rect.minY), radius: radius)
        path.addArc(tangent1End: CGPoint(x: rect.minX, y: rect.minY),
                    tangent2End: CGPoint(x: rect.maxX, y: rect.minY), radius: radius)
        path.closeSubpath()
        return path
    }
}

/// One tool call: what it did, its result in short, and a way to the rest.
private struct ChatToolLine: View {
    let tool: ChatTool
    let onOpen: () -> Void

    var body: some View {
        Button(action: onOpen) {
            HStack(spacing: 7) {
                switch tool.status {
                case .running:
                    ProgressView().controlSize(.mini).frame(width: 16)
                case .completed:
                    Image(systemName: "checkmark").foregroundStyle(ChatColor.green).frame(width: 16)
                case .failed, .denied:
                    Image(systemName: "xmark").frame(width: 16)
                }
                Text([tool.title, tool.summary].compactMap { $0 }.joined(separator: ": "))
                    .lineLimit(1)
                    .truncationMode(.tail)
                Spacer(minLength: 7)
                Image(systemName: "chevron.right")
                    .font(.system(size: 12, weight: .semibold))
                    .foregroundStyle(ChatColor.chevron)
            }
            .font(.system(size: 14.5))
            .foregroundStyle(ChatColor.muted)
            .frame(minHeight: 28)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("chat-tool")
    }
}

/// What went wrong and what to do now.
private struct ChatCard: View {
    let sentence: String
    let hint: String
    /// The text behind "Show the error"; empty when there is none.
    let raw: String
    let identifier: String
    /// The label of the main button, or nil for a card without one.
    let action: String?
    let onAction: () -> Void
    let onRaw: (String) -> Void
    let onSettings: (() -> Void)?

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            Text(sentence)
                .font(.system(size: 15.5))
                .accessibilityIdentifier(identifier)
            Text(hint)
                .font(.system(size: 13.5))
                .foregroundStyle(ChatColor.muted)
            if !raw.isEmpty {
                Button("Show the error") { onRaw(raw) }
                    .font(.system(size: 13.5))
                    .foregroundStyle(ChatColor.green)
                    .accessibilityIdentifier("chat-error-details")
                    .padding(.top, 2)
            }
            if let action {
                HStack(spacing: 10) {
                    if let onSettings {
                        button("Settings", color: ChatColor.quietButton, text: ChatColor.ink,
                               identifier: "chat-error-settings", action: onSettings)
                    }
                    button(action, color: ChatColor.green, text: .white,
                           identifier: "chat-retry", action: onAction)
                }
                .padding(.top, 8)
            }
        }
        .padding(13)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(ChatColor.card, in: RoundedRectangle(cornerRadius: 17))
        .overlay { RoundedRectangle(cornerRadius: 17).stroke(ChatColor.cardLine) }
    }

    private func button(_ label: String, color: Color, text: Color, identifier: String,
                        action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(label)
                .font(.system(size: 15.5, weight: .semibold))
                .foregroundStyle(text)
                .frame(maxWidth: .infinity)
                .padding(.vertical, 10)
                .background(color, in: RoundedRectangle(cornerRadius: 12))
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier(identifier)
    }
}

/// Text that is too long or too technical for the conversation.
private struct ChatDetailSheet: View {
    let title: String
    let sections: [(title: String, text: String)]
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 10) {
                    ForEach(Array(sections.enumerated()), id: \.offset) { _, section in
                        if !section.title.isEmpty {
                            Text(section.title).font(.headline)
                        }
                        Text(section.text.isEmpty ? "Nothing" : section.text)
                            .font(.footnote.monospaced())
                            .textSelection(.enabled)
                            .accessibilityIdentifier("chat-detail")
                    }
                }
                .padding()
                .frame(maxWidth: .infinity, alignment: .leading)
            }
            .navigationTitle(title)
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done") { dismiss() }
                        .accessibilityIdentifier("chat-detail-done")
                }
            }
        }
    }
}
