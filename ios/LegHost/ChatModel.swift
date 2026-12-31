import Foundation

/// The part of the session API the chat uses.
protocol ChatSessions {
    func waitUntilReady() async throws
    func sessions() async throws -> [GuestSession]
    func create(name: String?, cwd: String?) async throws -> GuestSession
    func snapshot(of id: String) async throws -> GuestSessionSnapshot
    @discardableResult
    func submit(_ prompt: String, requestID: UInt64, retryTurnIndex: UInt64?,
                to id: String) async throws -> GuestTurnReceipt
    @discardableResult
    func stop(_ id: String) async throws -> Bool
    func events(of id: String, after cursor: UInt64) -> AsyncThrowingStream<GuestSessionUpdate, Error>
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
        /// The request the prompt was sent with, when it was sent.
        var requestID: UInt64?
        /// The last turn before the prompt.
        var lastTurn: UInt64?
    }

    private let sessions: ChatSessions
    private let defaults: UserDefaults
    private var outgoing: Outgoing?
    /// The prompt the guest accepted, until its turn is recorded.
    private var accepted: Outgoing?
    /// The last event that `current` contains.
    private var cursor: UInt64?
    /// The replies of the turns that did not succeed, by exchange id.
    private var partialReplies: [String: [ChatPart]] = [:]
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

    init(sessions: ChatSessions, defaults: UserDefaults = .standard, retryDelay: TimeInterval = 1) {
        self.sessions = sessions
        self.defaults = defaults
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

    var canSend: Bool { !isBusy && !trimmedDraft.isEmpty }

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
        let prompt = trimmedDraft
        draft = ""
        start(prompt, isRetry: false)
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
            if draft.isEmpty, exchanges.last?.prompt != waiting.prompt { draft = waiting.prompt }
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
        recorded = []
        partialReplies = [:]
        accepted = nil
        cursor = nil
        outgoing?.requestID = nil
        if outgoing == nil { current = nil }
    }

    private func start(_ prompt: String, isRetry: Bool) {
        sentCount += 1
        accepted = nil
        outgoing = Outgoing(prompt: prompt, isRetry: isRetry)
        current = ChatExchange(id: "sent-\(sentCount)", prompt: prompt, state: .waiting)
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
        outgoing = sent
        // A turn the guest did not record is sent again as a new one.
        let repeats = prompt.isRetry && last?.prompt == prompt.prompt && last?.outcome != .succeeded
        let receipt: GuestTurnReceipt
        do {
            receipt = try await sessions.submit(prompt.prompt, requestID: requestID,
                                                retryTurnIndex: repeats ? last?.turnIndex : nil, to: id)
        } catch GuestSessionError.api(status: 409, code: "retry_unavailable") {
            try Task.checkCancellation()
            outgoing = Outgoing(prompt: prompt.prompt, isRetry: false)
            return
        } catch GuestSessionError.api(let status, let code) where status != 404 {
            try Task.checkCancellation()
            outgoing = nil
            close(as: .failed(ChatFailure(cause: .other, raw: "\(status) \(code)")))
            return
        }
        try Task.checkCancellation()
        accept(sent)
        begin(ChatExchange(id: receipt.turnId, prompt: sent.prompt, state: .running), at: snapshot.cursor)
        try await follow(receipt.turnId, of: id, progress: progress)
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
        // The id changes at the first turn.
        sessionID = snapshot.session.id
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
                begin(ChatExchange(active), at: snapshot.cursor)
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
        recorded = (turns ?? session.turns).map { turn in
            var exchange = ChatExchange(turn)
            if let parts = partialReplies[exchange.id], turn.outcome != .succeeded { exchange.parts = parts }
            return exchange
        }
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
