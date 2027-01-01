import Foundation

/// A session of the guest, as `leg-web` lists it.
struct GuestSession: Decodable, Equatable {
    enum RunState: String, Decodable { case idle, active, unknown }

    struct Turn: Decodable, Equatable {
        enum Outcome: String, Decodable { case succeeded, failed, interrupted, incomplete }

        /// A tool call and, when it ended, its result.
        struct Tool: Decodable, Equatable {
            struct Result: Decodable, Equatable {
                let status: String
                let result: String?
                let error: String?
            }

            let toolUseId: String
            let toolName: String
            let input: BridgeJSON
            let result: Result?
        }

        /// A block of a prompt that is more than text.
        struct Content: Decodable, Equatable {
            struct Source: Decodable, Equatable {
                let mediaType: String?
                let byteLen: UInt64?
            }

            let type: String
            let source: Source?
        }

        let turnIndex: UInt64
        let prompt: String
        let content: [Content]?
        let outcome: Outcome
        let stopReason: String?
        /// The last text of a turn that succeeded.
        let reply: String?
        let failureKind: String?
        let failureMessage: String?
        /// The content blocks of each reply that called tools, in order.
        let toolRounds: [BridgeJSON]
        let tools: [Tool]
    }

    /// The id changes from `draft-…` to `sess-…` at the first turn. The
    /// session API still takes the old one.
    let id: String
    let name: String?
    let cwd: String?
    let createdAtMs: UInt64
    let updatedAtMs: UInt64
    let turns: [Turn]
    let runState: RunState
    let readOnly: Bool
    let ended: Bool

    /// The name, or the first prompt when the session has none.
    var title: String? {
        [name, turns.first?.prompt].compactMap { $0 }.first { !$0.isEmpty }
    }
}

/// What `leg-web` recorded for one submitted prompt.
struct GuestTurnReceipt: Decodable, Equatable {
    enum Status: String, Decodable { case accepted, running, succeeded, failed, stopped, incomplete }

    let requestId: UInt64
    let turnId: String
    let sessionId: String?
    let status: Status
    /// Why the turn ended. `message` is there when it never started.
    let outcome: BridgeJSON?
}

/// The state of a session at one cursor of its event stream.
struct GuestSessionSnapshot: Decodable, Equatable {
    /// The turn that runs.
    struct ActiveTurn: Decodable, Equatable {
        struct Tool: Decodable, Equatable {
            let toolUseId: String
            let toolName: String
            let input: BridgeJSON
            let status: String
            let output: BridgeJSON?
        }

        let turnId: String
        /// The index the recorded turn has, once the turn started.
        let turnIndex: UInt64?
        let prompt: String
        let text: String
        let status: String
        let tools: [Tool]
    }

    let session: GuestSession
    /// Where `events(of:after:)` continues.
    let cursor: UInt64
    /// The request id of the next prompt.
    let nextRequestId: UInt64?
    let lastSubmission: GuestTurnReceipt?
    let active: ActiveTurn?
    let recoveryRequired: Bool
}

/// One event of a session.
struct GuestSessionEvent: Equatable {
    let sessionId: String
    let turnId: String
    let cursor: UInt64
    /// `accepted`, `stream`, `recovery` or `outcome`.
    let kind: String
    /// The JSON of the event. A `stream` event names its type in `event`.
    let data: BridgeJSON
}

/// What the event stream delivers.
enum GuestSessionUpdate: Equatable {
    case event(GuestSessionEvent)
    /// The events after the cursor are gone, so the stream starts again from
    /// this snapshot.
    case reset(GuestSessionSnapshot)
}

/// The client of the session API that `leg-web` serves in the guest.
///
/// Every call asks the service for the current address, so the client works
/// again after the guest was stopped and started. A call throws a
/// `GuestSessionError`, or a `CancellationError` when its task was cancelled.
struct GuestSessionClient: ChatSessions {
    let service: GuestSessionService

    /// How long one request may take, in seconds.
    static let requestTimeout: TimeInterval = 10
    /// How long an event stream may be silent. `leg-web` sends a comment every
    /// 15 seconds.
    private static let streamSilence: TimeInterval = 45
    /// The name the app selects its session under.
    private static let tabID = "leg-ios"

    private static let urlSession: URLSession = {
        let configuration = URLSessionConfiguration.ephemeral
        configuration.connectionProxyDictionary = [:]
        configuration.urlCache = nil
        return URLSession(configuration: configuration)
    }()

    static let decoder: JSONDecoder = {
        let decoder = JSONDecoder()
        decoder.keyDecodingStrategy = .convertFromSnakeCase
        return decoder
    }()

    /// Waits until the service answers.
    func waitUntilReady() async throws {
        _ = try await service.endpoint()
    }

    func sessions() async throws -> [GuestSession] {
        struct List: Decodable { let sessions: [GuestSession] }
        return try await call(List.self, "GET", "/api/sessions").sessions
    }

    func create(name: String? = nil, cwd: String? = nil) async throws -> GuestSession {
        try await call(GuestSession.self, "POST", "/api/sessions",
                       ["name": name, "cwd": cwd].compactMapValues { $0 })
    }

    @discardableResult
    func select(_ id: String) async throws -> GuestSession {
        try await call(GuestSession.self, "POST", "/api/sessions/select",
                       ["session_id": id, "tab_id": Self.tabID])
    }

    func snapshot(of id: String) async throws -> GuestSessionSnapshot {
        try await call(GuestSessionSnapshot.self, "GET", Self.path(id, "snapshot"))
    }

    /// Sends a prompt. `requestID` is the `nextRequestId` of the snapshot: a
    /// request that is sent twice runs once. `retryTurnIndex` names the last
    /// turn when the prompt repeats it after a failure.
    @discardableResult
    func submit(_ prompt: String, requestID: UInt64, retryTurnIndex: UInt64? = nil, attachments: [String] = [],
                to id: String) async throws -> GuestTurnReceipt {
        var body: [String: Any] = ["request_id": requestID, "prompt": prompt]
        if !attachments.isEmpty { body["attachments"] = attachments }
        body["retry_turn_index"] = retryTurnIndex
        guard try JSONSerialization.data(withJSONObject: body).count <= 65536 else {
            throw GuestSessionError.api(status: 413, code: "prompt_too_large")
        }
        return try await call(GuestTurnReceipt.self, "POST", Self.path(id, "submit"), body)
    }

    func upload(_ data: Data, mediaType: String, to id: String) async throws -> String {
        struct Reference: Decodable { let id: String }
        let boundary = UUID().uuidString
        let ext = ImageMediaType.fileExtension(mediaType)
        var body = Data("--\(boundary)\r\nContent-Disposition: form-data; name=\"file\"; filename=\"photo.\(ext)\"\r\n".utf8)
        body.append(Data("Content-Type: \(mediaType)\r\n\r\n".utf8))
        body.append(data)
        body.append(Data("\r\n--\(boundary)--\r\n".utf8))
        do {
            var upload = try await request("POST", Self.path(id, "attachments"))
            upload.setValue("multipart/form-data; boundary=\(boundary)", forHTTPHeaderField: "Content-Type")
            upload.timeoutInterval = 90
            upload.httpBody = body
            let ready = upload
            let (responseBody, response) = try await Self.limited(timeout: 90) {
                try await Self.urlSession.data(for: ready)
            }
            try Self.check(response, responseBody)
            return try Self.decoder.decode(Reference.self, from: responseBody).id
        } catch {
            throw await typed(error)
        }
    }

    /// Asks the running turn to stop. Returns false when no turn runs.
    @discardableResult
    func stop(_ id: String) async throws -> Bool {
        struct Answer: Decodable { let status: String }
        return try await call(Answer.self, "POST", Self.path(id, "stop")).status == "stop_requested"
    }

    /// Follows the events of a session after `cursor`.
    ///
    /// The stream ends with an error when the connection or the guest ends.
    /// The caller then continues from the last cursor it saw.
    func events(of id: String, after cursor: UInt64) -> AsyncThrowingStream<GuestSessionUpdate, Error> {
        AsyncThrowingStream { continuation in
            let task = Task {
                do {
                    try await follow(Self.path(id, "events") + "?after=\(cursor)") {
                        continuation.yield($0)
                    }
                } catch {
                    continuation.finish(throwing: await typed(error))
                }
            }
            continuation.onTermination = { _ in task.cancel() }
        }
    }

    // MARK: - Transport

    private static func path(_ id: String, _ action: String) -> String {
        let allowed = CharacterSet.alphanumerics.union(CharacterSet(charactersIn: "-_"))
        return "/api/sessions/\(id.addingPercentEncoding(withAllowedCharacters: allowed) ?? "")/\(action)"
    }

    private func call<Answer: Decodable>(_ type: Answer.Type, _ method: String, _ path: String,
                                         _ body: [String: Any]? = nil) async throws -> Answer {
        do {
            let request = try await request(method, path, body)
            let (data, response) = try await Self.limited { try await Self.urlSession.data(for: request) }
            try Self.check(response, data)
            return try Self.decoder.decode(Answer.self, from: data)
        } catch {
            throw await typed(error)
        }
    }

    private func follow(_ path: String, deliver: (GuestSessionUpdate) -> Void) async throws {
        var request = try await request("GET", path)
        request.timeoutInterval = Self.streamSilence
        let opening = request
        let (bytes, response) = try await Self.limited { try await Self.urlSession.bytes(for: opening) }
        if (response as? HTTPURLResponse)?.statusCode != 200 {
            var data = Data()
            for try await byte in bytes { data.append(byte) }
            try Self.check(response, data)
        }
        var parser = ServerSentEventParser()
        for try await byte in bytes {
            if let event = parser.consume(byte), let update = try Self.update(event) { deliver(update) }
        }
        throw URLError(.networkConnectionLost)
    }

    private func request(_ method: String, _ path: String,
                         _ body: [String: Any]? = nil) async throws -> URLRequest {
        let endpoint = try await service.endpoint()
        guard let url = URL(string: endpoint.origin + path) else { throw GuestSessionError.invalidResponse }
        var request = URLRequest(url: url, timeoutInterval: Self.requestTimeout)
        request.httpMethod = method
        request.setValue("Bearer \(endpoint.token)", forHTTPHeaderField: "Authorization")
        if method != "GET" {
            request.setValue(endpoint.origin, forHTTPHeaderField: "Origin")
        }
        if let body {
            request.setValue("application/json", forHTTPHeaderField: "Content-Type")
            request.httpBody = try JSONSerialization.data(withJSONObject: body)
        }
        return request
    }

    /// Ends `operation` after the time one request may take. The timeout of
    /// `URLRequest` starts again with every byte.
    private static func limited<Value: Sendable>(
        timeout: TimeInterval = requestTimeout,
        _ operation: @escaping @Sendable () async throws -> Value) async throws -> Value {
        try await withThrowingTaskGroup(of: Value.self) { group in
            group.addTask(operation: operation)
            group.addTask {
                try await Task.sleep(nanoseconds: UInt64(timeout * 1_000_000_000))
                throw URLError(.timedOut)
            }
            defer { group.cancelAll() }
            guard let value = try await group.next() else { throw CancellationError() }
            return value
        }
    }

    private static func check(_ response: URLResponse, _ data: Data) throws {
        struct Refusal: Decodable { let error: String }
        guard let status = (response as? HTTPURLResponse)?.statusCode else {
            throw GuestSessionError.invalidResponse
        }
        guard !(200..<300).contains(status) else { return }
        guard status != 401 else { throw GuestSessionError.unauthorized }
        let code = (try? decoder.decode(Refusal.self, from: data))?.error ?? ""
        throw GuestSessionError.api(status: status, code: code)
    }

    /// The error a caller sees. A connection that broke because `leg-web`
    /// ended is reported as that end once the service knows it.
    private func typed(_ error: Error) async -> Error {
        switch error {
        case is GuestSessionError, is CancellationError: return error
        case let error as URLError where error.code == .cancelled: return CancellationError()
        case let error as URLError: return await service.failure ?? .transport(error.code)
        default: return GuestSessionError.invalidResponse
        }
    }

    private static func update(_ event: ServerSentEvent) throws -> GuestSessionUpdate? {
        let bytes = Data(event.data.utf8)
        switch event.name {
        case "reset":
            return .reset(try decoder.decode(GuestSessionSnapshot.self, from: bytes))
        case "update":
            let json = try BridgeCanonicalJSON.parse(bytes)
            guard let sessionId = json["session_id"]?.stringValue,
                  let turnId = json["turn_id"]?.stringValue,
                  let cursor = json["cursor"]?.integerValue.flatMap(UInt64.init(exactly:)),
                  let kind = json["kind"]?.stringValue,
                  let data = json["data"] else { throw GuestSessionError.invalidResponse }
            return .event(GuestSessionEvent(sessionId: sessionId, turnId: turnId, cursor: cursor,
                                            kind: kind, data: data))
        default:
            return nil
        }
    }
}

/// One event of a `text/event-stream` body.
struct ServerSentEvent: Equatable {
    var name = "message"
    var data = ""
}

/// Reads a `text/event-stream` body byte by byte.
///
/// `AsyncLineSequence` drops the empty lines that end an event, so the client
/// splits the lines itself.
struct ServerSentEventParser {
    private var line: [UInt8] = []
    private var name = ""
    private var data: [String] = []

    /// Takes one byte and returns the event it completes.
    mutating func consume(_ byte: UInt8) -> ServerSentEvent? {
        guard byte == UInt8(ascii: "\n") else {
            line.append(byte)
            return nil
        }
        if line.last == UInt8(ascii: "\r") { line.removeLast() }
        let text = String(decoding: line, as: UTF8.self)
        line = []
        guard !text.isEmpty else {
            defer { name = ""; data = [] }
            guard !data.isEmpty else { return nil }
            return ServerSentEvent(name: name.isEmpty ? "message" : name, data: data.joined(separator: "\n"))
        }
        let parts = text.split(separator: ":", maxSplits: 1, omittingEmptySubsequences: false)
        var value = parts.count > 1 ? parts[1] : ""
        if value.first == " " { value = value.dropFirst() }
        switch parts[0] {
        case "event": name = String(value)
        case "data": data.append(String(value))
        default: break
        }
        return nil
    }
}
