import SwiftUI

/// The colors the chat adds to the ones of the system.
enum ChatColor {
    /// The background of white text.
    static let green = Color(uiColor: .init(hex: 0x2f6b57))
    /// Text and symbols that can be tapped.
    static let accent = Color(uiColor: UIColor { traits in
        UIColor(hex: traits.userInterfaceStyle == .dark ? 0x86cbb2 : 0x2f6b57)
    })
    /// Text that matters less. `secondary` has too little contrast for it.
    static let muted = Color.primary.opacity(0.68)
    static let card = Color.orange.opacity(0.12)
    static let cardLine = Color.orange.opacity(0.35)
}

private extension UIColor {
    convenience init(hex: UInt32) {
        self.init(red: CGFloat(hex >> 16 & 0xff) / 255, green: CGFloat(hex >> 8 & 0xff) / 255,
                  blue: CGFloat(hex & 0xff) / 255, alpha: 1)
    }
}

private struct ChatExamples: View {
    @ObservedObject var registry: ShortcutRegistrationStore
    let photos: PhotoLibraryAuthorizationState
    let fill: (String) -> Void
    let add: () -> Void

    var body: some View {
        let videos = photos != .denied && photos != .restricted
        if videos { example(String(localized: "Find recent videos in Photos"), id: "videos") }
        example(String(localized: "Import a file from Files"), id: "files")
        if registry.registrations.isEmpty {
            Button(action: add) { Text("Add Shortcut").frame(minHeight: 44) }
                .accessibilityIdentifier("example-add")
        } else {
            ForEach(registry.registrations.prefix(videos ? 2 : 3)) { shortcut in
                example(shortcut.example, id: shortcut.name)
            }
        }
    }

    private func example(_ prompt: String, id: String) -> some View {
        Button { fill(prompt) } label: {
            Text(prompt).multilineTextAlignment(.leading)
                .fixedSize(horizontal: false, vertical: true)
                .padding(.vertical, 14)
                .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
                .contentShape(Rectangle())
        }
        .accessibilityIdentifier("example-\(id)")
    }
}

extension ShortcutRegistration {
    var example: String {
        switch inputKind {
        case .text: return String(localized: "Run \(name) with the text Hello")
        case .json: return String(localized: "Run \(name) with JSON {\"message\":\"Hello\"}")
        case .file: return String(localized: "Import a file from Files and run \(name) with it, replacing the clipboard")
        }
    }
}

/// The main screen: one conversation with leg, and the side list over it.
struct ChatScreen: View {
    @ObservedObject var chat: ChatModel
    @ObservedObject var controller: GuestHostController
    let onSheet: (ChatSheet) -> Void

    @State private var showsList = false
    @State private var openedTool: ChatTool?
    @State private var openedError: RawError?
    /// Whether new text scrolls into view. Dragging up turns it off.
    @State private var followsEnd = true
    @FocusState private var isTyping: Bool
    @Environment(\.accessibilityReduceMotion) private var reduceMotion

    private struct RawError: Identifiable {
        let text: String
        var id: String { text }
    }

    private static let endID = "chat-end"
    private static let maximumWidth: CGFloat = 700

    /// The part of the chat that stays free beside the list.
    private static let freeWidth: CGFloat = 56
    private static let maximumListWidth: CGFloat = 360

    var body: some View {
        GeometryReader { geometry in
            ZStack(alignment: .leading) {
                VStack(spacing: 0) {
                    navigationBar
                    conversation
                    composer
                }
                .frame(maxWidth: .infinity)
                .accessibilityHidden(showsList)
                if showsList {
                    Color.black.opacity(0.35)
                        .ignoresSafeArea()
                        .onTapGesture { showsList = false }
                        .accessibilityElement()
                        .accessibilityLabel("Close the list")
                        .accessibilityAddTraits(.isButton)
                        // The list covers the centre, where VoiceOver would tap.
                        .accessibilityActivationPoint(UnitPoint(x: 0.97, y: 0.5))
                        .accessibilityIdentifier("list-close")
                        .transition(.opacity.animation(Self.listAnimation))
                    SideList(chat: chat, onSheet: onSheet,
                             onTerminal: { controller.showsTerminal = true },
                             onClose: { showsList = false })
                        .frame(width: min(geometry.size.width - Self.freeWidth, Self.maximumListWidth))
                        .accessibilitySortPriority(1)
                        .transition(listTransition.animation(Self.listAnimation))
                }
            }
        }
        .background(Color(.systemBackground).ignoresSafeArea())
        .foregroundStyle(Color.primary)
        .tint(ChatColor.accent)
        .onChange(of: phase) { if $0 == .active { photos = LivePhotoLibrary().authorizationStatus() } }
        .sheet(item: $openedTool) { tool in
            ChatDetailSheet(title: tool.title, sections: [("Input", tool.inputText), ("Output", tool.outputText)])
        }
        .sheet(item: $openedError) { error in
            ChatDetailSheet(title: String(localized: "Error"), sections: [(nil, error.text)])
        }
    }

    private static let listAnimation = Animation.easeOut(duration: 0.22)

    private var listTransition: AnyTransition { reduceMotion ? .opacity : .move(edge: .leading) }

    // MARK: - Bars

    private var navigationBar: some View {
        HStack {
            barButton("line.3.horizontal", label: "Chats and settings", identifier: "chat-list") {
                isTyping = false
                showsList = true
            }
            Spacer()
            Text(chat.title ?? String(localized: "New chat"))
                .font(.headline)
                .lineLimit(1)
                .accessibilityAddTraits(.isHeader)
                .accessibilityIdentifier("chat-title")
            Spacer()
            barButton("square.and.pencil", label: "New chat", identifier: "chat-new") {
                chat.startNewConversation()
                followsEnd = true
            }
            .disabled(!canStartNew)
            .opacity(canStartNew ? 1 : 0.3)
        }
        .padding(.horizontal, 8)
        .frame(minHeight: 50)
        .overlay(alignment: .bottom) { Divider() }
    }

    private var canStartNew: Bool { !chat.isBusy && !chat.exchanges.isEmpty }

    private func barButton(_ symbol: String, label: LocalizedStringKey, identifier: String,
                           action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Image(systemName: symbol)
                .font(.title3)
                .frame(minWidth: 44, minHeight: 44)
                .contentShape(Rectangle())
        }
        .accessibilityLabel(label)
        .accessibilityIdentifier(identifier)
    }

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
                chat.inputError = String(localized: "Could not open this item.")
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

    @ViewBuilder
    private var composer: some View {
        if chat.isReadOnly, !chat.isBusy {
            Text("This conversation is read only. Start a new chat to go on.")
                .font(.subheadline)
                .foregroundStyle(ChatColor.muted)
                .padding(16)
                .accessibilityIdentifier("chat-read-only")
        } else {
            if !chat.isReadOnly { preview }
            inputRow
        }
    }

    private var inputRow: some View {
        HStack(alignment: .bottom, spacing: 9) {
            Menu {
                Button("Photo") { pick(photo: true) }
                    .accessibilityIdentifier("chat-add-Photo")
                Button("File") { pick(photo: false) }
                    .accessibilityIdentifier("chat-add-File")
                Button("Paste") { chat.paste(UIPasteboard.general.string) }
                    .accessibilityIdentifier("chat-add-Paste")
            } label: {
                Image(systemName: "plus.circle").font(.title2).frame(minWidth: 44, minHeight: 44)
            }
            .accessibilityLabel("Add")
            .accessibilityIdentifier("chat-add")
            .disabled(!chat.isConnected || chat.isBusy || picking || chat.preview != nil)
            TextField("Ask for something…", text: $chat.draft, axis: .vertical)
                .lineLimit(1...6)
                .font(.body)
                .padding(.horizontal, 14)
                .padding(.vertical, 8)
                .frame(minHeight: 44)
                .background(Color(.secondarySystemBackground), in: RoundedRectangle(cornerRadius: 22))
                .overlay { RoundedRectangle(cornerRadius: 22).stroke(Color(.separator)) }
                .focused($isTyping)
                .accessibilityIdentifier("chat-input")
            if chat.isBusy {
                roundButton(color: .primary, symbolColor: Color(.systemBackground),
                            label: "Stop", identifier: "chat-stop", action: chat.stop) {
                    RoundedRectangle(cornerRadius: 2).frame(width: 12, height: 12)
                }
                .disabled(chat.isStopping)
                .opacity(chat.isStopping ? 0.5 : 1)
            } else {
                roundButton(color: chat.canSend ? ChatColor.green : Color(.systemGray3),
                            symbolColor: chat.canSend ? .white : Color(.systemBackground),
                            label: "Send", identifier: "chat-send", action: send) {
                    Image(systemName: "arrow.up").font(.headline)
                }
                .disabled(!chat.canSend || picking)
            }
        }
        .padding(.horizontal, 12)
        .padding(.vertical, 10)
        .frame(maxWidth: Self.maximumWidth)
    }

    private func roundButton(color: Color, symbolColor: Color, label: LocalizedStringKey, identifier: String,
                             action: @escaping () -> Void,
                             @ViewBuilder symbol: () -> some View) -> some View {
        Button(action: action) {
            symbol()
                .foregroundStyle(symbolColor)
                .frame(width: 38, height: 38)
                .background(color, in: Circle())
                .frame(width: 44, height: 44)
                .contentShape(Rectangle())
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
        if chat.exchanges.isEmpty && !chat.isReadOnly {
            GeometryReader { space in
                ScrollView {
                    VStack(alignment: .leading, spacing: 13) {
                        Text("What should your phone do for you?")
                            .font(.title2.bold())
                            .accessibilityIdentifier("chat-empty")
                        ChatExamples(registry: controller.shortcutRegistry, photos: photos, fill: { request in
                            if !chat.draft.isEmpty { chat.draft += "\n" }
                            chat.draft += request
                            isTyping = true
                        }, add: { onSheet(.shortcuts) })
                        hostStatus
                    }
                    .padding(16)
                    .frame(maxWidth: .infinity, minHeight: space.size.height, alignment: .topLeading)
                    // Handle taps inside the scroll view without grouping the example buttons.
                    .background { Color(.systemBackground).onTapGesture { isTyping = false } }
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
                                             managedRoot: controller.chatRoot,
                                             isLast: exchange.id == chat.exchanges.last?.id,
                                             onTool: { openedTool = $0 },
                                             onRawError: { openedError = RawError(text: $0) },
                                             onRetry: retry,
                                             onProvider: { onSheet(.provider) })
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
                // Another conversation opens at its end.
                .onChange(of: chat.sessionID) { _ in
                    followsEnd = true
                    proxy.scrollTo(Self.endID, anchor: .bottom)
                }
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
            ChatCard(sentence: Text("leg stopped."), hint: Text("Start it again to go on."),
                     raw: controller.detail, identifier: "chat-host-error",
                     action: "Start leg", onAction: controller.restartForChat,
                     onRaw: { openedError = RawError(text: $0) }, other: diagnostics)
        case .failed(let message):
            ChatCard(sentence: Text("leg could not start."), hint: Text("The diagnostics say more."),
                     raw: message, identifier: "chat-host-error",
                     action: "Try again", onAction: controller.restartForChat,
                     onRaw: { openedError = RawError(text: $0) }, other: diagnostics)
        case .running where chat.serviceError != nil:
            ChatCard(sentence: Text("leg does not answer."), hint: Text("Nothing you wrote is lost."),
                     raw: chat.serviceError ?? "", identifier: "chat-host-error",
                     action: "Try again", onAction: chat.reconnect,
                     onRaw: { openedError = RawError(text: $0) }, other: diagnostics)
        default:
            if !chat.isConnected {
                HStack(spacing: 7) {
                    ProgressView().controlSize(.small)
                    Text(chat.isBusy ? "leg is starting. Your message goes out when it is ready."
                                     : "leg is starting. You can type already.")
                        .accessibilityIdentifier("chat-starting")
                }
                .font(.subheadline)
                .foregroundStyle(ChatColor.muted)
            }
        }
    }

    private var diagnostics: ChatCard.Other {
        .init(label: "Diagnostics", identifier: "chat-error-diagnostics") { onSheet(.diagnostics) }
    }
}

/// One prompt with its reply.
private struct ChatExchangeView: View {
    let exchange: ChatExchange
    let managedRoot: URL
    let isLast: Bool
    let onTool: (ChatTool) -> Void
    let onRawError: (String) -> Void
    let onRetry: () -> Void
    let onProvider: () -> Void

    var body: some View {
        prompt
        ForEach(Array(exchange.parts.enumerated()), id: \.offset) { _, part in
            switch part {
            case .text(let text):
                MarkdownText(text: text.trimmingCharacters(in: .newlines))
                    .frame(maxWidth: .infinity, alignment: .leading)
                    .accessibilityIdentifier("chat-reply")
            case .tool(let tool):
                ChatToolLine(tool: tool) { onTool(tool) }
                ForEach(Array(tool.media.enumerated()), id: \.offset) { _, media in
                    ChatMediaCard(media: media, root: managedRoot)
                        .id(media)
                }
            }
        }
        switch exchange.state {
        case .waiting, .done:
            EmptyView()
        case .running:
            ProgressView()
                .controlSize(.small)
                .accessibilityLabel("leg is working")
                .accessibilityIdentifier("chat-running")
        case .stopped:
            Text("You stopped this reply.")
                .font(.subheadline)
                .foregroundStyle(ChatColor.muted)
                .accessibilityIdentifier("chat-stopped")
        case .interrupted:
            ChatCard(sentence: Text("This reply was interrupted."),
                     hint: Text("iOS stops leg while the app is in the background."),
                     raw: "", identifier: "chat-interrupted",
                     action: isLast ? "Retry" : nil, onAction: onRetry,
                     onRaw: onRawError, other: nil)
        case .failed(let failure):
            ChatCard(sentence: Text(failure.sentence), hint: Text(failure.hint), raw: failure.raw,
                     identifier: "chat-error",
                     action: isLast ? "Retry" : nil, onAction: onRetry,
                     onRaw: onRawError,
                     other: .init(label: "Provider", identifier: "chat-error-provider", action: onProvider))
        }
    }

    private var prompt: some View {
        HStack(spacing: 0) {
            // The bubble leaves 18 percent of the row free.
            Spacer(minLength: 56)
            if let attachment = exchange.attachment {
                bubble(VStack(alignment: .leading, spacing: 8) {
                    attached(attachment)
                    if !exchange.text.isEmpty { Text(exchange.text) }
                })
                .accessibilityElement(children: .ignore)
                .accessibilityLabel([attachment.spoken, exchange.text].filter { !$0.isEmpty }.joined(separator: ", "))
                .accessibilityAddTraits(.isStaticText)
                .accessibilityIdentifier("chat-prompt")
            } else {
                bubble(Text(exchange.prompt)).accessibilityIdentifier("chat-prompt")
            }
        }
    }

    private func bubble(_ content: some View) -> some View {
        content
            .font(.body)
            .lineSpacing(3)
            .foregroundStyle(Color.white)
            .textSelection(.enabled)
            .padding(.horizontal, 15)
            .padding(.vertical, 11)
            .background(ChatColor.green, in: ChatBubble())
    }

    @ViewBuilder
    private func attached(_ attachment: ChatAttachment) -> some View {
        switch attachment {
        case .photo(_, let image?):
            Image(uiImage: image).resizable().scaledToFit().frame(maxWidth: 96, maxHeight: 96)
                .clipShape(RoundedRectangle(cornerRadius: 8))
        case .photo(let name?, nil): Label(name, systemImage: "photo")
        case .photo(nil, nil): Label("Photo", systemImage: "photo")
        case .file(let name): Label(name, systemImage: "doc")
        case .pastedText: Label("Pasted text", systemImage: "doc.on.clipboard")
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
                    Image(systemName: "checkmark").foregroundStyle(ChatColor.accent).frame(minWidth: 16)
                case .failed, .denied:
                    Image(systemName: "xmark").frame(minWidth: 16)
                }
                Text([tool.title, tool.summary].compactMap { $0 }.joined(separator: ": "))
                    .lineLimit(2)
                    .multilineTextAlignment(.leading)
                Spacer(minLength: 7)
                Image(systemName: "chevron.right")
                    .font(.caption.weight(.semibold))
                    .accessibilityHidden(true)
            }
            .font(.subheadline)
            .foregroundStyle(ChatColor.muted)
            .frame(minHeight: 44)
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier("chat-tool")
    }
}

/// What went wrong and what to do now.
private struct ChatCard: View {
    /// The button that leads to another screen.
    struct Other {
        let label: LocalizedStringKey
        let identifier: String
        let action: () -> Void
    }

    let sentence: Text
    let hint: Text
    /// The text behind "Show the error"; empty when there is none.
    let raw: String
    let identifier: String
    /// The label of the main button, or nil for a card without one.
    let action: LocalizedStringKey?
    let onAction: () -> Void
    let onRaw: (String) -> Void
    let other: Other?

    var body: some View {
        VStack(alignment: .leading, spacing: 4) {
            sentence
                .font(.callout)
                .accessibilityIdentifier(identifier)
            hint
                .font(.footnote)
                .foregroundStyle(ChatColor.muted)
                .accessibilityIdentifier("chat-error-hint")
            if !raw.isEmpty {
                Button("Show the error") { onRaw(raw) }
                    .font(.footnote)
                    .foregroundStyle(ChatColor.accent)
                    .frame(minHeight: 44)
                    .accessibilityIdentifier("chat-error-details")
            }
            if let action {
                ViewThatFits(in: .horizontal) {
                    HStack(spacing: 10) { buttons(action) }
                    VStack(spacing: 10) { buttons(action) }
                }
                .padding(.top, 8)
            }
        }
        .padding(13)
        .frame(maxWidth: .infinity, alignment: .leading)
        .background(ChatColor.card, in: RoundedRectangle(cornerRadius: 17))
        .overlay { RoundedRectangle(cornerRadius: 17).stroke(ChatColor.cardLine) }
    }

    @ViewBuilder
    private func buttons(_ action: LocalizedStringKey) -> some View {
        if let other {
            button(other.label, color: Color(.secondarySystemFill), text: .primary,
                   identifier: other.identifier, action: other.action)
        }
        button(action, color: ChatColor.green, text: .white, identifier: "chat-retry", action: onAction)
    }

    private func button(_ label: LocalizedStringKey, color: Color, text: Color, identifier: String,
                        action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Text(label)
                .font(.callout.weight(.semibold))
                .foregroundStyle(text)
                .padding(.horizontal, 8)
                .padding(.vertical, 10)
                .frame(maxWidth: .infinity, minHeight: 44)
                .background(color, in: RoundedRectangle(cornerRadius: 12))
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier(identifier)
    }
}

/// Text that is too long or too technical for the conversation.
private struct ChatDetailSheet: View {
    let title: String
    let sections: [(title: LocalizedStringKey?, text: String)]
    @Environment(\.dismiss) private var dismiss

    var body: some View {
        NavigationStack {
            ScrollView {
                VStack(alignment: .leading, spacing: 10) {
                    ForEach(Array(sections.enumerated()), id: \.offset) { _, section in
                        if let title = section.title {
                            Text(title).font(.headline)
                        }
                        Text(section.text.isEmpty ? String(localized: "Nothing") : section.text)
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
