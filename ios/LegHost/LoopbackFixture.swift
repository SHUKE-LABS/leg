import Darwin
import Foundation
import Network

/// The deterministic Anthropic Messages fixture the host serves on loopback.
///
/// The fixture lets one guest turn run without a provider: it serves
/// `POST /v1/messages` on the loopback interface and answers with a fixed
/// stream. It records counts, statuses and the validation result only. A
/// request header, a request body and the credential are read in memory to
/// validate a request and are never written down or logged.
final class LoopbackFixture {
    /// The scenarios the fixture can play.
    enum Scenario: String {
        /// One successful turn: a text block, one bash tool call and the
        /// final text.
        case success
        /// The provider answers the first request with a server error.
        case providerError = "provider-error"
        /// The port is held and nothing listens on it, so the guest cannot
        /// reach the fixture at all.
        case unreachable
        /// The fixture holds the answer back, so a turn stays running long
        /// enough for the host to be interrupted in the middle of it.
        case delayed
        /// One turn of text, the inserted fixture image and text, answered
        /// with the final text and no tool round.
        case image
        /// Any number of turns, each answered by the words of its prompt. See
        /// `answerChat`.
        case chat
    }

    /// The text the fixture streams in the first answer.
    static let streamText = "IOS_FIXTURE_STREAM_TEXT"
    /// The command the fixture asks the guest to run.
    static let toolCommand = "printf IOS_FIXTURE_TOOL_RESULT"
    /// The text the fixture expects in the tool result of the second request.
    static let toolResult = "IOS_FIXTURE_TOOL_RESULT"
    /// The text the fixture streams in the final answer.
    static let finalResponse = "IOS_FIXTURE_FINAL_RESPONSE"
    /// The error type the provider error carries.
    static let providerErrorType = "api_error"
    /// The message the provider error carries.
    static let providerErrorMessage = "IOS_FIXTURE_PROVIDER_ERROR"
    /// The text the image turn carries before the image.
    static let imageTextBefore = "IOS_IMAGE_BEFORE"
    /// The text the image turn carries after the image.
    static let imageTextAfter = "IOS_IMAGE_AFTER"
    /// The SHA-256 of the image the image turn carries: the PNG of
    /// `FixtureImageAttachmentSources`.
    static let imageSHA256 = "497790947d4666760ce38f3c00e852c71fdb66cae849bae8e9ede352719e1581"

    /// What the fixture observed.
    ///
    /// The observation holds counts, statuses and the validation result. It
    /// carries no request data and no credential.
    struct Observation: Equatable {
        /// The number of accepted requests.
        var acceptedRequests = 0
        /// The HTTP statuses of the accepted requests, in order.
        var statuses: [Int] = []
        /// The validation result: `ok` or a short reason.
        var validation = "none"
    }

    /// The scenario the fixture plays.
    let scenario: Scenario
    /// The credential the guest has to send.
    private let expectedAPIKey: String
    /// The durable record of the requests the fixture accepted.
    ///
    /// The ledger is optional: a run without one keeps its counts in
    /// memory only.
    private let ledger: FixtureRequestLedger?
    /// The port the fixture listens on.
    private(set) var port: UInt16 = 0
    /// Called after the fixture accepted or rejected a request.
    var onObservationChanged: (() -> Void)?

    private let queue = DispatchQueue(label: "com.shukelabs.leg.fixture")
    private let lock = NSLock()
    private var listener: NWListener?
    /// The socket that holds the port of the unreachable scenario.
    ///
    /// The socket is bound but never listens, so the port stays taken until
    /// `stop()` closes it.
    private var heldPort: Int32 = -1
    private var connections: [NWConnection] = []
    private var received = Data()
    private var observation = Observation()
    private var rejection: String?
    private var requestNumber = 0
    /// The turn the requests belong to.
    private var turnID = UUID().uuidString
    /// The number of requests the current turn holds.
    private var turnRequestCount = 0

    init(scenario: Scenario, expectedAPIKey: String, ledger: FixtureRequestLedger? = nil) {
        self.scenario = scenario
        self.expectedAPIKey = expectedAPIKey
        self.ledger = ledger
    }

    /// The base URL the guest is pointed at.
    var baseURL: String {
        "http://127.0.0.1:\(port)"
    }

    /// What the fixture observed so far.
    var currentObservation: Observation {
        lock.lock()
        defer { lock.unlock() }
        var result = observation
        if let rejection {
            result.validation = rejection
        } else if let expected = expectedRequestCount, result.acceptedRequests != expected {
            result.validation = "expected \(expected) requests, saw \(result.acceptedRequests)"
        } else {
            result.validation = "ok"
        }
        return result
    }

    /// The number of requests the scenario answers.
    private var expectedRequestCount: Int? {
        switch scenario {
        case .success: return 2
        case .providerError: return 1
        case .unreachable: return 0
        case .delayed: return 2
        case .image: return 1
        case .chat: return nil
        }
    }

    /// The time the delayed scenario holds its answer back.
    ///
    /// The delay is longer than the timeout of the guest, so a turn of the
    /// delayed scenario is still running when the host is interrupted.
    static let delayedAnswerDelay: TimeInterval = 120

    /// The two parts of a chat reply.
    static let chatParts = ["Here is the first part.", " Here is the second part."]
    /// The reply to a prompt that asks for Markdown.
    static let chatMarkdown = """
        ## Two ways to list files

        1. Use `ls` for the **names**
        2. Use `find` for a *whole tree*
           - It also reads subfolders

        ```sh
        find . -name "*.txt"
        ls -la
        ```

        More in the [manual](https://www.gnu.org/software/findutils/).
        """
    /// The time between the two parts.
    private static let chatPartDelay: TimeInterval = 5
    /// The chat prompts that were refused once.
    private var refusedPrompts: Set<String> = []

    // MARK: - Listener

    /// Starts the listener and waits for the port.
    func start() throws {
        if scenario == .unreachable {
            try holdPort()
            return
        }
        let parameters = NWParameters.tcp
        parameters.requiredLocalEndpoint = NWEndpoint.hostPort(host: "127.0.0.1", port: .any)
        let listener = try NWListener(using: parameters)
        let ready = DispatchSemaphore(value: 0)
        let outcome = OutcomeBox()
        listener.stateUpdateHandler = { state in
            switch state {
            case .ready:
                ready.signal()
            case .failed(let error):
                outcome.error = error
                ready.signal()
            default:
                break
            }
        }
        listener.newConnectionHandler = { [weak self] connection in
            self?.accept(connection)
        }
        self.listener = listener
        listener.start(queue: queue)

        if ready.wait(timeout: .now() + 10) == .timedOut {
            listener.cancel()
            throw GuestHostError(message: "The loopback fixture did not start.")
        }
        if let error = outcome.error {
            listener.cancel()
            throw GuestHostError(message: "The loopback fixture failed: \(error.localizedDescription)")
        }
        port = listener.port?.rawValue ?? 0
        guard port != 0 else {
            listener.cancel()
            throw GuestHostError(message: "The loopback fixture did not get a port.")
        }
    }

    /// Holds a port of the loopback interface without listening on it.
    ///
    /// The socket takes the port until `stop()` closes it, so no other
    /// process can take it and the guest cannot connect: macOS drops the
    /// connection of a port that is bound and not listened on, and the
    /// guest ends it with the timeout of its turn.
    private func holdPort() throws {
        let descriptor = socket(AF_INET, SOCK_STREAM, 0)
        guard descriptor >= 0 else {
            throw GuestHostError(message: "The loopback fixture did not get a socket.")
        }
        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = 0
        address.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
        let bound = withUnsafePointer(to: &address) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(descriptor, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard bound == 0 else {
            Darwin.close(descriptor)
            throw GuestHostError(message: "The loopback fixture did not bind its port.")
        }
        var assigned = sockaddr_in()
        var length = socklen_t(MemoryLayout<sockaddr_in>.size)
        let named = withUnsafeMutablePointer(to: &assigned) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.getsockname(descriptor, $0, &length)
            }
        }
        guard named == 0, assigned.sin_port != 0 else {
            Darwin.close(descriptor)
            throw GuestHostError(message: "The loopback fixture did not get a port.")
        }
        port = UInt16(bigEndian: assigned.sin_port)
        heldPort = descriptor
    }

    /// Stops the listener and the connections it holds.
    func stop() {
        lock.lock()
        let open = connections
        connections = []
        lock.unlock()
        for connection in open {
            connection.cancel()
        }
        listener?.cancel()
        listener = nil
        if heldPort >= 0 {
            Darwin.close(heldPort)
            heldPort = -1
        }
    }

    // MARK: - Requests

    private func accept(_ connection: NWConnection) {
        lock.lock()
        connections.append(connection)
        lock.unlock()
        connection.stateUpdateHandler = { [weak connection] state in
            if case .failed = state {
                connection?.cancel()
            }
        }
        connection.start(queue: queue)
        receive(on: connection)
    }

    private func receive(on connection: NWConnection) {
        connection.receive(minimumIncompleteLength: 1, maximumLength: 64 * 1024) { [weak self] data, _, isComplete, error in
            guard let self else { return }
            if let data, !data.isEmpty {
                self.received.append(data)
            }
            if error != nil {
                connection.cancel()
                return
            }
            if let request = self.parseRequest() {
                self.handle(request, on: connection)
                return
            }
            if isComplete {
                connection.cancel()
                return
            }
            self.receive(on: connection)
        }
    }

    /// One request, as the fixture reads it.
    private struct FixtureRequest {
        let method: String
        let path: String
        let headers: [String: String]
        let body: Data
    }

    private func parseRequest() -> FixtureRequest? {
        let separator = Data("\r\n\r\n".utf8)
        guard let headerEnd = received.range(of: separator) else { return nil }
        let headerText = String(decoding: received[..<headerEnd.lowerBound], as: UTF8.self)
        var lines = headerText.components(separatedBy: "\r\n")
        guard !lines.isEmpty else { return nil }
        let requestLine = lines.removeFirst().split(separator: " ", maxSplits: 2).map(String.init)
        guard requestLine.count >= 2 else { return nil }

        var headers: [String: String] = [:]
        for line in lines {
            guard let colon = line.firstIndex(of: ":") else { continue }
            let name = line[..<colon].trimmingCharacters(in: .whitespaces).lowercased()
            let value = line[line.index(after: colon)...].trimmingCharacters(in: .whitespaces)
            headers[name] = value
        }
        let length = Int(headers["content-length"] ?? "0") ?? 0
        let bodyStart = headerEnd.upperBound
        guard received.count >= bodyStart + length else { return nil }
        let body = Data(received[bodyStart..<(bodyStart + length)])
        return FixtureRequest(method: requestLine[0],
                              path: requestLine[1].components(separatedBy: "?").first ?? requestLine[1],
                              headers: headers,
                              body: body)
    }

    private func handle(_ request: FixtureRequest, on connection: NWConnection) {
        received = Data()
        requestNumber += 1
        let number = requestNumber
        let problems = validate(request, number: number)
        guard problems.isEmpty else {
            reject(problems.joined(separator: ","), on: connection)
            return
        }
        // The request is accepted before the answer is on its way: a run
        // that is interrupted while the answer is coming still shows the
        // request in the ledger.
        switch scenario {
        case .providerError:
            record(status: 500)
            answer(status: 500, on: connection, body: providerError())
        case .unreachable:
            reject("unexpected request \(number)", on: connection)
        case .success:
            record(status: 200)
            answerTurn(number: number, on: connection)
        case .delayed:
            record(status: 200)
            // The answer is held back, so the turn is running long enough
            // for the host to be interrupted in the middle of it.
            queue.asyncAfter(deadline: .now() + Self.delayedAnswerDelay) { [weak self] in
                self?.answerTurn(number: number, on: connection)
            }
        case .image:
            guard number == 1 else {
                reject("unexpected request \(number)", on: connection)
                return
            }
            record(status: 200)
            answer(status: 200, on: connection, body: finalAnswer())
        case .chat:
            answerChat(request, on: connection)
        }
    }

    /// Answers by the last prompt of the user:
    ///
    /// - `fail 401`, `fail 429` or `fail 500` gets that status once and a
    ///   reply after that;
    /// - `tool` gets one bash call and then the final text;
    /// - `Markdown` gets a reply with a heading, lists, code and a link;
    /// - `hold` gets the first part of a reply that does not end;
    /// - anything else gets a reply in two parts.
    private func answerChat(_ request: FixtureRequest, on connection: NWConnection) {
        let (prompt, hasToolResult) = Self.lastPrompt(request.body)
        if let status = [401, 429, 500].first(where: { prompt.contains("fail \($0)") }),
           refusedPrompts.insert(prompt).inserted {
            record(status: status)
            answer(status: status, on: connection, body: providerError())
            return
        }
        record(status: 200)
        let object = (try? JSONSerialization.jsonObject(with: request.body)) as? [String: Any] ?? [:]
        if let command = Self.exampleCommand(prompt) {
            if hasToolResult && !carriesToolResult(object) { return reject("example-tool", on: connection) }
            answer(status: 200, on: connection, body: hasToolResult ? finalAnswer() : firstAnswer(command))
            return
        }
        if prompt == "Inspect photo" {
            let last = (object["messages"] as? [[String: Any]])?.last
            let blocks = last?["content"] as? [[String: Any]] ?? []
            guard blocks.contains(where: { block in
                let source = block["source"] as? [String: Any]
                return block["type"] as? String == "image" && source?["data"] as? String == FixtureImageAttachmentSources.png.base64EncodedString()
            }) else { return reject("chat-image", on: connection) }
            answer(status: 200, on: connection, body: finalAnswer())
            return
        }
        if prompt == "Read this\nchat clipboard" {
            answer(status: 200, on: connection, body: finalAnswer())
            return
        }
        if prompt.contains("tool") {
            answer(status: 200, on: connection, body: hasToolResult ? finalAnswer() : firstAnswer())
            return
        }
        if prompt.contains("Markdown") {
            answer(status: 200, on: connection,
                   body: messageStart() + textDelta(Self.chatMarkdown) + messageEnd())
            return
        }
        // The reply ends with the connection, so it has no length.
        let head = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n"
        let start = messageStart() + textDelta(Self.chatParts[0])
        #if DEBUG
        // Register before sending the first part. The slow-start test releases
        // the rest after inspecting the streaming controls, even on a busy Mac.
        if ProcessInfo.processInfo.arguments.contains("-leghost-slow-start"), prompt == "hello there" {
            let end = textDelta(Self.chatParts[1]) + messageEnd()
            Task { @MainActor in
                let hold = SlowStartHold(name: "com.shukelabs.leg.chat.resume")
                connection.send(content: Data((head + start).utf8), completion: .contentProcessed { _ in })
                guard (try? await hold.wait()) == true else { return connection.cancel() }
                connection.send(content: Data(end.utf8), completion: .contentProcessed { _ in connection.cancel() })
            }
            return
        }
        #endif
        connection.send(content: Data((head + start).utf8), completion: .contentProcessed { _ in })
        guard !prompt.contains("hold") else { return }
        queue.asyncAfter(deadline: .now() + Self.chatPartDelay) { [weak self] in
            guard let self else { return }
            let end = self.textDelta(Self.chatParts[1]) + self.messageEnd()
            connection.send(content: Data(end.utf8), completion: .contentProcessed { _ in
                connection.cancel()
            })
        }
    }

    /// The prompt of a Shortcut run the test does not allow.
    private static let disallowedPrompt = "Refuse Example"

    /// Only fixed fixture requests and validated generated copy IDs can enter a command.
    private static func exampleCommand(_ prompt: String) -> String? {
        // The request ids of the guest survive simulator restarts, but shell PIDs repeat.
        let runID = BridgeValidation.newGeneratedID()
        let files = #"printf '%s\n' '{"version":1,"request_id":"import-\#(runID)","capability":"files.import","timeout_ms":300000,"input":{"destination":"guest_workspace"}}' | leg-bridge"#
        let check = #" | grep -F '"status":"ok"' >/dev/null && printf IOS_FIXTURE_TOOL_RESULT"#
        let refused = #" | grep -F '"status":"denied"' | grep -F '"reason":"user_refused"' >/dev/null && printf IOS_FIXTURE_TOOL_RESULT"#
        let show = #" | grep -F '"status":"ok"' && printf IOS_FIXTURE_TOOL_RESULT"#
        switch prompt {
        case "Find recent videos in Photos":
            return #"printf '%s\n' '{"version":1,"request_id":"videos-\#(runID)","capability":"photos.search","timeout_ms":30000,"input":{"filter":{"media_type":"video"},"sort":"created_desc"}}' | leg-bridge"# + check
        case "Show the thirty-second video":
            return [
                #"videos=$(printf '%s\n' '{"version":1,"request_id":"search-\#(runID)","capability":"photos.search","timeout_ms":30000,"input":{"filter":{"media_type":"video"},"sort":"created_desc","limit":100}}' | leg-bridge)"#,
                #"asset=$(printf '%s' "$videos" | tr '{' '\n' | sed -n '/"duration_ms":30000,/s/.*"asset_id":"\([A-Za-z0-9_/-]*\)".*/\1/p' | head -n 1)"#,
                #"test -n "$asset" || exit 1"#,
                #"printf '{"version":1,"request_id":"export-\#(runID)","capability":"photos.export","timeout_ms":300000,"input":{"asset_id":"%s","destination":"guest_workspace","filename":"Clip.mp4"}}\n' "$asset" | leg-bridge"# + show
            ].joined(separator: "; ")
        case "Import a file from Files": return files + show
        case "Replay a missing copy":
            // A prior response whose managed directory no longer exists.
            return #"printf '%s\n' '{"version":1,"request_id":"old","status":"ok","result":{"copy_id":"gone","relative_path":"gone/Old.png","name":"Old.png","content_type":"image/png"}}'"# + show
        case "Run Example with the text Hello", disallowedPrompt, "Run Example with JSON {\"message\":\"Hello\"}",
             "Import a file from Files and run Example with it, replacing the clipboard":
            var steps: [String] = []
            if prompt.hasPrefix("Import") {
                steps = [
                    "imported=$(\(files))",
                    #"id=$(printf '%s' "$imported" | sed -n 's/.*"copy_id":"\([a-f0-9]*\)".*/\1/p')"#,
                    #"test -n "$id" || exit 1"#,
                    #"input='{"copy_id":"'"$id"'","relative_path":"'"$id"'/Example.txt"}'"#
                ]
            } else {
                steps = [prompt.contains("JSON") ? #"input='{"message":"Hello"}'"# : #"input='{"text":"Hello"}'"#]
            }
            steps += [
                #"printf '{"version":1,"request_id":"run-\#(runID)","capability":"shortcuts.invoke","timeout_ms":300000,"input":{"name":"Example","input":%s}}\n' "$input" | leg-bridge"#
                    + (prompt == disallowedPrompt ? refused : #" | grep -F 'ios-shortcuts-fixture'"# + check)
            ]
            return steps.joined(separator: "; ")
        default:
            let prefix = "Read this\nFile: " + BridgeListener.managedGuestPath + "/"
            guard prompt.hasPrefix(prefix), prompt.hasSuffix("/Example.txt") else { return nil }
            let id = String(prompt.dropFirst(prefix.count).dropLast("/Example.txt".count))
            guard BridgeValidation.isGeneratedID(id) else { return nil }
            return "grep -Fx 'chat document' \(BridgeListener.managedGuestPath)/\(id)/Example.txt >/dev/null && printf IOS_FIXTURE_TOOL_RESULT"
        }
    }

    /// The text of the last prompt, and whether a tool result follows it.
    private static func lastPrompt(_ body: Data) -> (text: String, hasToolResult: Bool) {
        let object = (try? JSONSerialization.jsonObject(with: body)) as? [String: Any] ?? [:]
        var hasToolResult = false
        for message in (object["messages"] as? [[String: Any]] ?? []).reversed()
        where message["role"] as? String == "user" {
            if let text = message["content"] as? String { return (text, hasToolResult) }
            let blocks = message["content"] as? [[String: Any]] ?? []
            let texts = blocks.compactMap { $0["text"] as? String }
            if !texts.isEmpty { return (texts.joined(separator: "\n"), hasToolResult) }
            hasToolResult = hasToolResult || blocks.contains { $0["type"] as? String == "tool_result" }
        }
        return ("", hasToolResult)
    }

    /// Answers the request of a turn: the first one asks for the tool call,
    /// the second one carries its result and ends the turn.
    private func answerTurn(number: Int, on connection: NWConnection) {
        if number == 1 {
            answer(status: 200, on: connection, body: firstAnswer())
        } else if number == 2 {
            answer(status: 200, on: connection, body: finalAnswer())
        } else {
            reject("unexpected request \(number)", on: connection)
        }
    }

    /// Records an accepted request.
    ///
    /// The count of the run and the durable ledger grow here, so the two
    /// always hold the same number of requests.
    private func record(status: Int) {
        lock.lock()
        observation.acceptedRequests += 1
        observation.statuses.append(status)
        let expected = expectedRequestCount ?? Int.max
        if turnRequestCount >= expected {
            // The turn is complete, so the next request starts a new one.
            turnID = UUID().uuidString
            turnRequestCount = 0
        }
        turnRequestCount += 1
        let entry = FixtureRequestLedger.Entry(turn: turnID, request: turnRequestCount, status: status)
        lock.unlock()
        if let ledger {
            try? ledger.append(turn: entry.turn, request: entry.request, status: entry.status)
        }
        onObservationChanged?()
    }

    /// The reasons the request is not the one the fixture expects.
    ///
    /// The reasons name the field that did not match, never the value: the
    /// credential and the request body stay out of the observation.
    private func validate(_ request: FixtureRequest, number: Int) -> [String] {
        var problems: [String] = []
        if request.method != "POST" {
            problems.append("method")
        }
        if request.path != "/v1/messages" {
            problems.append("path")
        }
        if request.headers["x-api-key"] != expectedAPIKey {
            problems.append("api-key")
        }
        guard let parsed = try? JSONSerialization.jsonObject(with: request.body),
              let object = parsed as? [String: Any]
        else {
            problems.append("body")
            return problems
        }
        if (object["stream"] as? Bool) != true {
            problems.append("stream")
        }
        if scenario == .image {
            problems.append(contentsOf: Self.imageTurnProblems(object))
        } else if scenario != .chat && number == 2 && !carriesToolResult(object) {
            problems.append("tool-result")
        }
        return problems
    }

    /// The reasons the last message is not the image turn: exactly text, one
    /// `image/png` block whose decoded bytes are the fixture image, and text.
    ///
    /// The image is decoded and hashed in memory only; the reasons name the
    /// part that did not match.
    static func imageTurnProblems(_ object: [String: Any]) -> [String] {
        guard let message = (object["messages"] as? [[String: Any]])?.last,
              (message["role"] as? String) == "user",
              let blocks = message["content"] as? [[String: Any]]
        else { return ["image-turn"] }
        guard blocks.count == 3,
              blocks.map({ $0["type"] as? String ?? "" }) == ["text", "image", "text"]
        else { return ["image-order"] }
        let text = { (index: Int) in blocks[index]["text"] as? String ?? "" }
        var problems: [String] = []
        if !((blocks[0]["text"] as? String) ?? "").contains(Self.imageTextBefore)
            || !((blocks[2]["text"] as? String) ?? "").contains(Self.imageTextAfter) {
            problems.append("image-text")
        }
        let source = blocks[1]["source"] as? [String: Any] ?? [:]
        if (source["type"] as? String) != "base64" || (source["media_type"] as? String) != "image/png" {
            problems.append("image-type")
        }
        let bytes = (source["data"] as? String).flatMap { Data(base64Encoded: $0) }
        if bytes.map(BridgeCanonicalJSON.sha256Hex) != Self.imageSHA256 {
            problems.append("image-digest")
        }
        return problems
    }

    /// Whether the request carries the tool result of the fixture's call.
    private func carriesToolResult(_ object: [String: Any]) -> Bool {
        guard let messages = object["messages"] as? [[String: Any]] else { return false }
        for message in messages {
            guard let blocks = message["content"] as? [Any] else { continue }
            for case let block as [String: Any] in blocks {
                guard (block["type"] as? String) == "tool_result" else { continue }
                if let content = block["content"] as? String, content.contains(Self.toolResult) {
                    return true
                }
            }
        }
        return false
    }

    // MARK: - Answers

    private func answer(status: Int, on connection: NWConnection, body: String) {
        let contentType = status == 200 ? "text/event-stream; charset=utf-8" : "application/json"
        respond(status: status, contentType: contentType, body: Data(body.utf8), on: connection)
    }

    private func reject(_ reason: String, on connection: NWConnection) {
        lock.lock()
        if rejection == nil {
            rejection = reason
        }
        lock.unlock()
        onObservationChanged?()
        let body = #"{"type":"error","error":{"type":"invalid_request_error","message":"IOS_FIXTURE_REQUEST_REJECTED"}}"#
        respond(status: 400, contentType: "application/json", body: Data(body.utf8), on: connection)
    }

    private func respond(status: Int, contentType: String, body: Data, on connection: NWConnection) {
        var head = "HTTP/1.1 \(status) \(Self.reason(for: status))\r\n"
        head += "Content-Type: \(contentType)\r\n"
        head += "Content-Length: \(body.count)\r\n"
        head += "Connection: close\r\n\r\n"
        var data = Data(head.utf8)
        data.append(body)
        connection.send(content: data, completion: .contentProcessed { _ in
            connection.cancel()
        })
    }

    private static func reason(for status: Int) -> String {
        switch status {
        case 200: return "OK"
        case 400: return "Bad Request"
        case 401: return "Unauthorized"
        case 429: return "Too Many Requests"
        case 500: return "Internal Server Error"
        default: return "Status"
        }
    }

    /// The first answer: a text block and one bash tool call.
    private func firstAnswer(_ command: String = LoopbackFixture.toolCommand) -> String {
        var body = sse("message_start", """
        {"type":"message_start","message":{"id":"msg_ios_fixture_1","type":"message",\
        "role":"assistant","content":[],"model":"claude-ios-fixture","stop_reason":null,\
        "usage":{"input_tokens":1,"output_tokens":0}}}
        """)
        body += sse("content_block_start", """
        {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}
        """)
        body += sse("content_block_delta", """
        {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":"\(Self.streamText)"}}
        """)
        body += sse("content_block_stop", #"{"type":"content_block_stop","index":0}"#)
        body += sse("content_block_start", """
        {"type":"content_block_start","index":1,"content_block":{"type":"tool_use",\
        "id":"toolu_ios_fixture_1_1","name":"bash","input":{}}}
        """)
        let input = String(decoding: try! JSONEncoder().encode(["command": command]), as: UTF8.self)
        let fragment = String(decoding: try! JSONEncoder().encode(input), as: UTF8.self)
        body += sse("content_block_delta", """
        {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":\(fragment)}}
        """)
        body += sse("content_block_stop", #"{"type":"content_block_stop","index":1}"#)
        body += sse("message_delta", """
        {"type":"message_delta","delta":{"stop_reason":"tool_use","stop_sequence":null},\
        "usage":{"output_tokens":1}}
        """)
        body += sse("message_stop", #"{"type":"message_stop"}"#)
        return body
    }

    /// The final answer: the text that ends the turn.
    private func finalAnswer() -> String {
        messageStart() + textDelta(Self.finalResponse) + messageEnd()
    }

    /// The start of an answer that is one block of text.
    private func messageStart() -> String {
        sse("message_start", """
        {"type":"message_start","message":{"id":"msg_ios_fixture_2","type":"message",\
        "role":"assistant","content":[],"model":"claude-ios-fixture","stop_reason":null,\
        "usage":{"input_tokens":1,"output_tokens":0}}}
        """) + sse("content_block_start", """
        {"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}
        """)
    }

    private func textDelta(_ text: String) -> String {
        let json = String(decoding: BridgeCanonicalJSON.encode(.string(text)), as: UTF8.self)
        return sse("content_block_delta", """
        {"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":\(json)}}
        """)
    }

    private func messageEnd() -> String {
        sse("content_block_stop", #"{"type":"content_block_stop","index":0}"#) + sse("message_delta", """
        {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},\
        "usage":{"output_tokens":1}}
        """) + sse("message_stop", #"{"type":"message_stop"}"#)
    }

    /// The provider error body.
    private func providerError() -> String {
        #"{"type":"error","error":{"type":"\#(Self.providerErrorType)","message":"\#(Self.providerErrorMessage)"}}"#
    }

    /// One server-sent event.
    private func sse(_ name: String, _ data: String) -> String {
        "event: \(name)\ndata: \(data)\n\n"
    }
}

/// The result the listener hands back to the thread that waits for it.
private final class OutcomeBox {
    var error: Error?
}
