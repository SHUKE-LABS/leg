import SwiftUI

/// A screen that opens in a sheet over the chat.
enum ChatSheet: String, Identifiable {
    case provider, shortcuts, about, diagnostics
    var id: String { rawValue }
}

/// The list at the side of the chat: the conversations the guest keeps, and
/// the way to every other screen. A swipe to the left and the escape gesture
/// of VoiceOver close it.
struct SideList: View {
    @ObservedObject var chat: ChatModel
    let onSheet: (ChatSheet) -> Void
    let onTerminal: () -> Void
    let onClose: () -> Void

    @Environment(\.dynamicTypeSize) private var typeSize
    @Environment(\.verticalSizeClass) private var verticalSizeClass
    @AccessibilityFocusState private var isTitleFocused: Bool

    var body: some View {
        VStack(alignment: .leading, spacing: 0) {
            header
            ScrollView {
                LazyVStack(alignment: .leading, spacing: 2) {
                    conversations
                    if isShort { screens }
                }
                .padding(.horizontal, 8)
            }
            if !isShort {
                Divider()
                VStack(alignment: .leading, spacing: 2) { screens }
                    .padding(8)
            }
        }
        .background(Color(.secondarySystemBackground).ignoresSafeArea())
        .foregroundStyle(Color.primary)
        // The guest lists its conversations once it runs.
        .task(id: chat.isConnected) {
            if chat.isConnected { await chat.loadConversations() }
        }
        .onAppear { isTitleFocused = true }
        .simultaneousGesture(DragGesture(minimumDistance: 20).onEnded { drag in
            let moved = drag.translation
            if moved.width < -60, abs(moved.height) < abs(moved.width) { onClose() }
        })
        .accessibilityElement(children: .contain)
        .accessibilityAction(.escape, onClose)
    }

    /// Whether the rows of the screens scroll with the conversations, because
    /// both do not fit.
    private var isShort: Bool { verticalSizeClass == .compact || typeSize.isAccessibilitySize }

    private var header: some View {
        HStack {
            Text("Chats")
                .font(.title2.bold())
                .accessibilityAddTraits(.isHeader)
                .accessibilityFocused($isTitleFocused)
                .accessibilityIdentifier("list-title")
            Spacer()
            Button {
                chat.startNewConversation()
                onClose()
            } label: {
                Image(systemName: "square.and.pencil")
                    .font(.title3)
                    .frame(minWidth: 44, minHeight: 44)
            }
            .foregroundStyle(ChatColor.accent)
            .disabled(chat.isBusy)
            .opacity(chat.isBusy ? 0.3 : 1)
            .accessibilityLabel("New chat")
            .accessibilityIdentifier("list-new")
        }
        .padding(.leading, 18)
        .padding(.trailing, 8)
        .padding(.vertical, 4)
    }

    // MARK: - Conversations

    @ViewBuilder
    private var conversations: some View {
        if chat.listFailed {
            VStack(alignment: .leading, spacing: 4) {
                note("The conversations could not be read.", identifier: "list-failed")
                Button("Try again") { Task { await chat.loadConversations() } }
                    .foregroundStyle(ChatColor.accent)
                    .frame(minHeight: 44)
                    .padding(.horizontal, 10)
                    .accessibilityIdentifier("list-retry")
            }
        }
        if let conversations = chat.conversations {
            if conversations.isEmpty, !chat.listFailed {
                note("No conversations yet.", identifier: "list-empty")
            }
            ForEach(conversations, id: \.id, content: row)
        } else if !chat.listFailed {
            HStack(spacing: 0) {
                ProgressView().padding(.leading, 10)
                note(chat.isConnected ? "Reading the conversations…"
                                      : "The conversations are here when leg has started.",
                     identifier: "list-loading")
            }
        }
    }

    private func note(_ text: LocalizedStringKey, identifier: String) -> some View {
        Text(text)
            .font(.subheadline)
            .foregroundStyle(ChatColor.muted)
            .padding(10)
            .accessibilityIdentifier(identifier)
    }

    private func row(_ session: GuestSession) -> some View {
        let isOpen = chat.isOpen(session)
        return Button {
            chat.open(session)
            onClose()
        } label: {
            VStack(alignment: .leading, spacing: 3) {
                Text(session.title ?? "")
                    .font(.body)
                    .lineLimit(2)
                    .multilineTextAlignment(.leading)
                // The guest can lack the time of an old conversation.
                if session.updatedAtMs > 0 {
                    Text(Date(timeIntervalSince1970: Double(session.updatedAtMs) / 1000),
                         format: .relative(presentation: .named))
                        .font(.footnote)
                        .foregroundStyle(ChatColor.muted)
                }
            }
            .padding(.horizontal, 10)
            .padding(.vertical, 8)
            .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
            .background(isOpen ? Color(.secondarySystemFill) : .clear, in: RoundedRectangle(cornerRadius: 10))
            .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .disabled(!chat.canOpenAnother)
        .accessibilityAddTraits(isOpen ? .isSelected : [])
        .accessibilityIdentifier("list-conversation")
    }

    // MARK: - Screens

    @ViewBuilder
    private var screens: some View {
        screen("Provider", symbol: "key", identifier: "list-provider") { onSheet(.provider) }
        screen("Shortcuts", symbol: "bolt", identifier: "list-shortcuts") { onSheet(.shortcuts) }
        screen("Terminal", symbol: "terminal", identifier: "list-terminal", action: onTerminal)
        screen("About", symbol: "info.circle", identifier: "list-about") { onSheet(.about) }
    }

    private func screen(_ title: LocalizedStringKey, symbol: String, identifier: String,
                        action: @escaping () -> Void) -> some View {
        Button(action: action) {
            Label(title, systemImage: symbol)
                .font(.body)
                .padding(.horizontal, 10)
                .frame(maxWidth: .infinity, minHeight: 44, alignment: .leading)
                .contentShape(Rectangle())
        }
        .buttonStyle(.plain)
        .accessibilityIdentifier(identifier)
    }
}
