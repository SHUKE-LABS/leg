import Foundation
import UIKit

/// The part of the session API the chat uses.
protocol ChatSessions {
    func waitUntilReady() async throws
    func sessions() async throws -> [GuestSession]
    func create(name: String?, cwd: String?) async throws -> GuestSession
    func snapshot(of id: String) async throws -> GuestSessionSnapshot
    func upload(_ data: Data, mediaType: String, to id: String) async throws -> String
    @discardableResult
    func submit(_ prompt: String, requestID: UInt64, retryTurnIndex: UInt64?, attachments: [String],
                to id: String) async throws -> GuestTurnReceipt
    @discardableResult
    func stop(_ id: String) async throws -> Bool
    func events(of id: String, after cursor: UInt64) -> AsyncThrowingStream<GuestSessionUpdate, Error>
}

/// One removable item. Bytes stay in the draft across guest generations.
enum ChatPreview {
    case image(Data, String, String, thumbnail: UIImage?)
    case file(Data, String, String)
    case text(String)

    static func picked(_ item: ImageAttachmentCandidate, photo: Bool) throws -> ChatPreview {
        guard item.data.count <= ImageAttachmentLimits.shared.maxBytesPerImage else {
            throw photo ? ImageAttachmentFailure.tooLarge(.shared) : ImageAttachmentFailure.chatFileTooLarge
        }
        if let type = ImageMediaType.detect(item.data) {
            if let declared = item.declaredMediaType, declared != type { throw ImageAttachmentFailure.typeMismatch }
            return .image(item.data, type, ImageMediaType.safeFilename(item.filename, mediaType: type),
                          thumbnail: item.thumbnail)
        }
        guard !photo, item.declaredMediaType == nil else { throw ImageAttachmentFailure.unsupportedType }
        guard let name = item.filename, BridgeValidation.isSafeBasename(name) else {
            throw ImageAttachmentFailure(reason: "unsafe_filename",
                                         message: String(localized: "Rename the file with a short, simple name and pick it again."))
        }
        return .file(item.data, name, BridgeValidation.newGeneratedID())
    }

    var label: String {
        switch self {
        case .image(_, _, let name, _), .file(_, let name, _): return name
        case .text(let text): return text
        }
    }

    /// What the sent message shows.
    var attachment: ChatAttachment {
        switch self {
        case .image(_, _, let name, let thumbnail): return .photo(name: name, thumbnail: thumbnail)
        case .file(_, let name, _): return .file(name: name)
        case .text: return .pastedText
        }
    }

    /// What the app keeps of a photo, or nil.
    var record: SentPhoto? {
        guard case .image(let data, let type, let name, let thumbnail) = self else { return nil }
        return SentPhoto(name: name, mediaType: type, byteLength: UInt64(data.count), thumbnail: thumbnail?.pngData())
    }

    func prompt(_ draft: String) -> String {
        let extra: String
        switch self {
        case .image: return draft
        case .file(_, let name, let id):
            let path = "\(BridgeListener.managedGuestPath)/\(id)/\(name)"
            extra = String(localized: "File: \(path)")
        case .text(let text): extra = text
        }
        return draft.isEmpty ? extra : draft + "\n" + extra
    }
}

/// The conversation on the chat screen, and the list of the others.
///
/// The guest keeps the conversations. The app keeps the id of the one on the
/// screen, the prompt that waits for the guest, and the partial text of a turn
/// that did not succeed, which the guest does not record. The last two stay in
/// memory.
@MainActor
final class ChatModel: ObservableObject {
    @Published var draft = ""
    @Published var preview: ChatPreview?
    @Published var inputError: String?
    var publishFile: ((Data, String, String) throws -> Void)?
    var discardFile: ((String, String) -> Void)?

    func removePreview() {
        if case .file(_, let name, let id) = preview { discardFile?(name, id) }
        preview = nil
        inputError = nil
    }

    private var retryPreview: ChatPreview?

    func paste(_ text: String?) {
        guard let text, !text.trimmingCharacters(in: .whitespacesAndNewlines).isEmpty else {
            inputError = String(localized: "Copy some text first.")
            return
        }
        let item = ChatPreview.text(text)
        guard text.utf8.count <= 65536, fits(item.prompt(trimmedDraft)) else {
            inputError = String(localized: "Pasted text is too long. The message must fit in 64 KiB.")
            return
        }
        inputError = nil
        preview = item
    }

    private func fits(_ prompt: String) -> Bool {
        var body: [String: Any] = ["request_id": UInt64.max, "prompt": prompt]
        if case .image = preview { body["attachments"] = [String(repeating: "x", count: 128)] }
        guard let data = try? JSONSerialization.data(withJSONObject: body) else { return false }
        return data.count <= 65536
    }
    /// Whether the guest answered since it was started.
    @Published private(set) var isConnected = false
    /// Whether the user asked the running turn to stop.
    @Published private(set) var isStopping = false
    /// Why the session API gives no answer, or nil.
    @Published private(set) var serviceError: String?
    /// The conversations of the guest, the latest first, or nil before the
    /// guest listed them.
    @Published private(set) var conversations: [GuestSession]?
    /// Whether the guest did not list its conversations the last time.
    @Published private(set) var listFailed = false
    /// The session on the screen as the guest sent it last.
    @Published private var session: GuestSession?
    /// The turns the guest recorded.
    @Published private var recorded: [ChatExchange] = []
    /// The prompt that waits, runs, or ended without being recorded.
    @Published private var current: ChatExchange?

    /// Whether the running guest must start again before the next prompt.
    var guestIsStale: @MainActor () -> Bool = { false }
    /// Starts the guest again. `hostChanged` reports the progress.
    var restartGuest: @MainActor () -> Void = {}

    /// A prompt the guest did not accept yet.
    private struct Outgoing {
        let prompt: String
        var isRetry: Bool
        var preview: ChatPreview?
        /// What the message shows. A retry can show a photo without having it.
        let attachment: ChatAttachment?
        /// Only a fresh Send takes the draft. A retry leaves the composer alone,
        /// even if the guest later requires a new submission.
        let takenDraft: String?
        /// The request the prompt was sent with, when it was sent.
        var requestID: UInt64?
        /// The last turn before the prompt.
        var lastTurn: UInt64?
    }

    private let sessions: ChatSessions
    private let defaults: UserDefaults
    private let photos: SentPhotoStore
    private var outgoing: Outgoing?
    /// The prompt the guest accepted, until its turn is recorded.
    private var accepted: Outgoing?
    /// The last event that `current` contains.
    private var cursor: UInt64?
    /// The replies of the turns that did not succeed, by exchange id.
    private var partialReplies: [String: [ChatPart]] = [:]
    /// The turns with pasted text, by exchange id. The guest does not mark it.
    private var pastedTurns: Set<String> = []
    private var isHostRunning = false
    /// Whether "Try again" has to start the guest again.
    private var serviceEnded = false
    private var work: Task<Void, Never>?
    private var sentCount = 0

    static let sessionKey = "chat-session-id"
    /// The workspace of a new session.
    private static let workspace = "/root"
    private static let connectionAttempts = 5
    private let retryDelay: UInt64

    init(sessions: ChatSessions, defaults: UserDefaults = .standard, photos: SentPhotoStore = .standard,
         retryDelay: TimeInterval = 1) {
        self.sessions = sessions
        self.defaults = defaults
        self.photos = photos
        self.retryDelay = UInt64(retryDelay * 1_000_000_000)
    }

    /// The conversation. A failed turn that the next one repeats is left out.
    var exchanges: [ChatExchange] {
        let all = recorded + [current].compactMap { $0 }
        return all.enumerated().filter { index, exchange in
            !(exchange.canRetry && index + 1 < all.count && all[index + 1].prompt == exchange.prompt)
        }.map(\.element)
    }

    /// Whether a prompt waits or runs.
    var isBusy: Bool { current?.isOpen == true }

    var canSend: Bool {
        guard !isBusy, !isReadOnly else { return false }
        if case .text = preview { return true }
        return !trimmedDraft.isEmpty
    }

    /// What the conversation is called, or nil before its first prompt.
    var title: String? { session?.title ?? exchanges.first?.prompt }

    /// Whether the guest takes no prompt in this conversation.
    var isReadOnly: Bool { session?.readOnly == true }

    /// Whether another conversation can open. A prompt that the guest did not
    /// accept yet belongs to this one.
    var canOpenAnother: Bool { current?.state != .waiting }

    private var trimmedDraft: String { draft.trimmingCharacters(in: .whitespacesAndNewlines) }

    // MARK: - Actions

    func send() {
        guard canSend else { return }
        let prompt = preview?.prompt(trimmedDraft) ?? trimmedDraft
        guard fits(prompt) else {
            inputError = String(localized: "Shorten the message to fit in 64 KiB.")
            return
        }
        inputError = nil
        start(prompt, isRetry: false)
        draft = ""
        preview = nil
    }

    /// Sends the prompt of the last turn again.
    func retry() {
        guard !isBusy, let last = exchanges.last, last.canRetry else { return }
        start(last.prompt, isRetry: true)
    }

    func stop() {
        guard isBusy, !isStopping else { return }
        if let waiting = outgoing, waiting.requestID == nil {
            // The guest never saw the prompt, so it goes back to the user.
            work?.cancel()
            outgoing = nil
            current = nil
            restore(waiting)
            synchronize()
            return
        }
        guard let sessionID else { return }
        isStopping = true
        Task {
            // The turn ends with its own event.
            if (try? await sessions.stop(sessionID)) != true { isStopping = false }
        }
    }

    private func restore(_ waiting: Outgoing) {
        guard let original = waiting.takenDraft else { return }
        preview = waiting.preview
        draft = [original, draft].filter { !$0.isEmpty }.joined(separator: "\n")
    }

    func startNewConversation() {
        guard !isBusy else { return }
        work?.cancel()
        forgetSession()
        serviceError = nil
        synchronize()
    }

    /// Shows a conversation of the list. The guest finishes a turn that runs in
    /// the one before.
    func open(_ other: GuestSession) {
        guard canOpenAnother, !isOpen(other) else { return }
        work?.cancel()
        forgetSession()
        isStopping = false
        serviceError = nil
        sessionID = other.id
        show(other)
        synchronize()
    }

    func isOpen(_ other: GuestSession) -> Bool { other.id == sessionID }

    /// Reads the conversations from the guest.
    func loadConversations() async {
        listFailed = false
        do {
            let all = try await sessions.sessions()
            // A session without a turn has nothing to show.
            conversations = all.filter { !$0.turns.isEmpty }
        } catch {
            listFailed = !Task.isCancelled
        }
    }

    /// Connects again after `serviceError`.
    func reconnect() {
        serviceError = nil
        if serviceEnded {
            restart()
        } else {
            synchronize()
        }
    }

    /// The host entered another phase.
    func hostChanged(isRunning: Bool) {
        work?.cancel()
        isHostRunning = isRunning
        isConnected = false
        isStopping = false
        serviceError = nil
        serviceEnded = false
        if current?.state == .running { close(as: .interrupted) }
        guard isRunning else { return }
        if guestIsStale() {
            restart()
        } else {
            synchronize()
        }
    }

    /// Forgets the session of an earlier launch.
    static func forgetSession(in defaults: UserDefaults = .standard) {
        defaults.removeObject(forKey: sessionKey)
    }

    // MARK: - The session

    private(set) var sessionID: String? {
        get { defaults.string(forKey: Self.sessionKey) }
        set { defaults.set(newValue, forKey: Self.sessionKey) }
    }

    private func forgetSession() {
        sessionID = nil
        session = nil
        retryPreview = nil
        recorded = []
        partialReplies = [:]
        pastedTurns = []
        accepted = nil
        cursor = nil
        outgoing?.requestID = nil
        if outgoing == nil { current = nil }
    }

    private func start(_ prompt: String, isRetry: Bool) {
        let attachment = isRetry ? exchanges.last?.attachment : preview?.attachment
        sentCount += 1
        accepted = nil
        outgoing = Outgoing(prompt: prompt, isRetry: isRetry, preview: isRetry ? retryPreview : preview,
                            attachment: attachment, takenDraft: isRetry ? nil : draft)
        current = ChatExchange(id: "sent-\(sentCount)", prompt: prompt, attachment: attachment, state: .waiting)
        serviceError = nil
        if !isHostRunning || serviceEnded || guestIsStale() {
            restart()
        } else {
            synchronize()
        }
    }

    private func restart() {
        work?.cancel()
        isHostRunning = false
        isConnected = false
        serviceEnded = false
        restartGuest()
    }

    /// Loads the conversation, follows the turn that runs and sends the prompt
    /// that waits.
    private func synchronize() {
        work?.cancel()
        guard isHostRunning else { return }
        work = Task { await run() }
    }

    private func run() async {
        var attempts = 0
        while !Task.isCancelled {
            do {
                try await step { attempts = 0 }
                return
            } catch {
                guard !Task.isCancelled else { return }
                switch error as? GuestSessionError {
                case .api(status: 404, code: _) where sessionID != nil:
                    // The guest was reset.
                    forgetSession()
                case .transport where attempts < Self.connectionAttempts:
                    attempts += 1
                    try? await Task.sleep(nanoseconds: retryDelay)
                case let error:
                    serviceError = error.map { "\($0)" } ?? "\(type(of: error))"
                    switch error {
                    case .notRunning, .startFailed, .startTimedOut, .exited: serviceEnded = true
                    default: serviceEnded = false
                    }
                    return
                }
            }
        }
    }

    /// Runs until no turn runs and no prompt waits.
    private func step(progress: () -> Void) async throws {
        try await sessions.waitUntilReady()
        try Task.checkCancellation()
        isConnected = true
        while true {
            guard let id = sessionID else {
                guard outgoing != nil else { return }
                let session = try await sessions.create(name: nil, cwd: Self.workspace)
                try Task.checkCancellation()
                sessionID = session.id
                continue
            }
            let snapshot = try await sessions.snapshot(of: id)
            try Task.checkCancellation()
            show(snapshot)
            if let active = snapshot.active {
                try await follow(active.turnId, of: id, progress: progress)
            } else if let prompt = outgoing {
                try await submit(prompt, to: id, after: snapshot, progress: progress)
            } else {
                return
            }
        }
    }

    private func submit(_ prompt: Outgoing, to id: String, after snapshot: GuestSessionSnapshot,
                        progress: () -> Void) async throws {
        let session = snapshot.session
        if session.turns.isEmpty, session.runState == .unknown, snapshot.lastSubmission != nil {
            // The guest stopped before the first turn was recorded. It takes
            // no more prompts in that session, and nothing is lost with it.
            forgetSession()
            return
        }
        guard let requestID = snapshot.nextRequestId else { throw GuestSessionError.invalidResponse }
        let last = session.turns.last
        var sent = prompt
        sent.requestID = requestID
        sent.lastTurn = last?.turnIndex
        // A turn the guest did not record is sent again as a new one.
        let repeats = prompt.isRetry && last?.prompt == prompt.prompt && last?.outcome != .succeeded
        if !repeats, case .photo = prompt.attachment, prompt.preview?.record == nil {
            // The guest did not take the retry, and the app has no photo to
            // send as a new one. The text alone is another message.
            outgoing = nil
            close(as: .failed(ChatFailure(cause: .photoUnavailable, raw: "photo_unavailable")))
            return
        }
        let receipt: GuestTurnReceipt
        do {
            try keepPhoto(of: prompt, in: sessionID ?? id, after: session.turns, repeats: repeats)
            var ids: [String] = []
            if !repeats {
                switch prompt.preview {
                case .image(let data, let type, _, _):
                    ids = [try await sessions.upload(data, mediaType: type, to: id)]
                case .file(let data, let name, let copyID):
                    guard let publishFile else { throw GuestSessionError.notRunning }
                    do { try publishFile(data, name, copyID) }
                    catch is BridgeFailure { throw GuestSessionError.api(status: 400, code: "file_copy_failed") }
                default: break
                }
            }
            try Task.checkCancellation()
            outgoing = sent
            receipt = try await sessions.submit(prompt.prompt, requestID: requestID,
                                                retryTurnIndex: repeats ? last?.turnIndex : nil, attachments: ids, to: id)
        } catch GuestSessionError.api(status: 409, code: "retry_unavailable") {
            try Task.checkCancellation()
            outgoing = prompt
            outgoing?.isRetry = false
            outgoing?.requestID = nil
            return
        } catch GuestSessionError.api(let status, let code) where status != 404 {
            try Task.checkCancellation()
            outgoing = nil
            if prompt.preview != nil && prompt.takenDraft != nil {
                restore(prompt)
                current = nil
                inputError = String(localized: "The item could not be sent (\(code)). Try again or remove it.")
                return
            }
            close(as: .failed(ChatFailure(cause: .other, raw: "\(status) \(code)")))
            return
        }
        try Task.checkCancellation()
        accept(sent)
        begin(ChatExchange(id: receipt.turnId, prompt: sent.prompt, attachment: sent.attachment, state: .running),
              at: snapshot.cursor)
        try await follow(receipt.turnId, of: id, progress: progress)
    }

    /// Records the photo of the turn that comes after `turns`. A photo is sent
    /// only when its record is written, so that a restart never loses its name.
    private func keepPhoto(of prompt: Outgoing, in id: String, after turns: [GuestSession.Turn],
                           repeats: Bool) throws {
        let earlier = repeats ? photos.photo(in: id, after: turns.dropLast().last?.turnIndex) : nil
        let record = earlier ?? prompt.preview?.record
        do {
            try photos.set(record, in: id, after: turns.last?.turnIndex)
        } catch {
            // What is left of a photo that was not sent does no harm to a text.
            if record != nil { throw GuestSessionError.api(status: 400, code: "photo_record_failed") }
        }
    }

    /// Adds the events of the turn to `current` until the turn ends.
    private func follow(_ turnID: String, of id: String, progress: () -> Void) async throws {
        for try await update in sessions.events(of: id, after: cursor ?? 0) {
            try Task.checkCancellation()
            progress()
            switch update {
            case .reset(let snapshot):
                cursor = nil
                show(snapshot)
                guard snapshot.active?.turnId == turnID else { return }
            case .event(let event):
                cursor = event.cursor
                guard event.turnId == turnID else { continue }
                if event.kind == "outcome" { return }
                if event.kind == "stream" { current?.parts.apply(event.data) }
            }
        }
        try Task.checkCancellation()
        throw GuestSessionError.transport(.networkConnectionLost)
    }

    private func accept(_ prompt: Outgoing) {
        retryPreview = prompt.preview
        accepted = prompt
        outgoing = nil
    }

    private func begin(_ exchange: ChatExchange, at cursor: UInt64) {
        current = exchange
        self.cursor = cursor
    }

    /// Ends the current exchange here in the app.
    private func close(as state: ChatExchange.State) {
        current?.state = state
        current?.parts.endTools()
        isStopping = false
    }

    /// Shows the conversation as the guest has it.
    private func show(_ snapshot: GuestSessionSnapshot) {
        adopt(snapshot.session.id)
        if let sent = outgoing, let requestID = sent.requestID, snapshot.lastSubmission?.requestId == requestID {
            // The answer to the submit was lost.
            accept(sent)
        }

        var turns = snapshot.session.turns
        if let active = snapshot.active {
            // The guest records a turn when it starts.
            if let index = active.turnIndex {
                turns.removeAll { $0.turnIndex >= index }
            } else if turns.last?.outcome == .incomplete, turns.last?.prompt == active.prompt {
                turns.removeLast()
            }
            show(snapshot.session, turns: turns)
            if current?.id != active.turnId || cursor == nil {
                var exchange = ChatExchange(active)
                let all = snapshot.session.turns
                if turns.count < all.count, let photo = sentPhoto(of: all[turns.count], after: turns.last) {
                    exchange.attachment = photo
                } else if let current, current.prompt == active.prompt, let attachment = current.attachment {
                    exchange.attachment = attachment
                }
                begin(exchange, at: snapshot.cursor)
            }
            return
        }

        isStopping = false
        if let accepted {
            if let last = turns.last, accepted.lastTurn.map({ last.turnIndex > $0 }) ?? true {
                let id = ChatExchange(last).id
                if last.outcome != .succeeded, let current, !current.parts.isEmpty {
                    partialReplies[id] = current.parts.endingTools()
                }
                if accepted.attachment == .pastedText { pastedTurns.insert(id) }
                if last.outcome == .succeeded { retryPreview = nil }
                self.accepted = nil
                current = nil
            } else {
                close(as: Self.end(of: snapshot.lastSubmission))
            }
        } else if outgoing == nil, current?.canRetry != true {
            current = nil
        }
        show(snapshot.session, turns: turns)
    }

    private func show(_ session: GuestSession, turns: [GuestSession.Turn]? = nil) {
        self.session = session
        let turns = turns ?? session.turns
        recorded = turns.enumerated().map { index, turn in
            var exchange = ChatExchange(turn)
            if pastedTurns.contains(exchange.id) { exchange.attachment = .pastedText }
            if let photo = sentPhoto(of: turn, after: index > 0 ? turns[index - 1] : nil) { exchange.attachment = photo }
            if let parts = partialReplies[exchange.id], turn.outcome != .succeeded { exchange.parts = parts }
            return exchange
        }
    }

    /// Takes the id the guest gives the session, which changes at the first
    /// turn. The guest still takes the old one, so the app keeps that until
    /// the records of the photos have moved.
    private func adopt(_ id: String) {
        if let old = sessionID, old != id {
            guard (try? photos.move(from: old, to: id)) != nil else { return }
        }
        sessionID = id
    }

    /// The photo of a recorded turn, or nil when it has none. A record that is
    /// not of this photo is not used.
    private func sentPhoto(of turn: GuestSession.Turn, after earlier: GuestSession.Turn?) -> ChatAttachment? {
        guard let image = turn.content?.first(where: { $0.type == "image" }) else { return nil }
        guard let sessionID, let record = photos.photo(in: sessionID, after: earlier?.turnIndex),
              record.mediaType == image.source?.mediaType, record.byteLength == image.source?.byteLen else {
            return .photo(name: nil, thumbnail: nil)
        }
        return .photo(name: record.name, thumbnail: record.thumbnail.flatMap(UIImage.init(data:)))
    }

    /// How a turn ended that the guest did not record.
    private static func end(of submission: GuestTurnReceipt?) -> ChatExchange.State {
        if submission?.status == .stopped { return .stopped }
        guard let message = submission?.outcome?["message"]?.stringValue else { return .interrupted }
        return .failed(ChatFailure(cause: .other, raw: message))
    }
}

private extension Array where Element == ChatPart {
    /// The turn ended, so no tool runs any more.
    mutating func endTools() { self = endingTools() }

    func endingTools() -> [ChatPart] {
        map { part in
            guard case .tool(var tool) = part, tool.status == .running else { return part }
            tool.status = .failed
            return .tool(tool)
        }
    }
}
