import Foundation
import UIKit

/// One prompt of the conversation and what came back.
struct ChatExchange: Identifiable, Equatable {
    enum State: Equatable {
        /// The prompt was not sent yet.
        case waiting
        case running
        case done
        /// The user stopped the turn.
        case stopped
        /// The guest stopped before the turn ended.
        case interrupted
        case failed(ChatFailure)
    }

    let id: String
    /// The prompt as the guest has it.
    let prompt: String
    var attachment: ChatAttachment?
    var parts: [ChatPart] = []
    var state: State

    /// The prompt without the line that names an attached file.
    var text: String {
        if case .file = attachment, let file = ChatAttachment.managedFile(in: prompt) { return file.text }
        return prompt
    }

    /// Whether the turn still has to end.
    var isOpen: Bool { state == .waiting || state == .running }

    /// Whether the prompt can be sent again without typing it.
    var canRetry: Bool {
        switch state {
        case .interrupted, .failed: return true
        case .waiting, .running, .done, .stopped: return false
        }
    }
}

/// What was sent with a prompt.
enum ChatAttachment: Equatable {
    /// The name and the thumbnail are nil when the app did not send the photo.
    case photo(name: String?, thumbnail: UIImage?)
    case file(name: String)
    case pastedText

    /// What VoiceOver says before the text.
    var spoken: String {
        switch self {
        case .photo(let name?, _): return String(localized: "Photo, \(name)")
        case .photo(nil, _): return String(localized: "Photo")
        case .file(let name): return String(localized: "File, \(name)")
        case .pastedText: return String(localized: "Pasted text")
        }
    }

    /// The file that the last line of `prompt` names, see `ChatPreview.prompt`,
    /// and the text before that line.
    static func managedFile(in prompt: String) -> (name: String, text: String)? {
        guard let end = prompt.lastIndex(of: "\n") else { return nil }
        let line = prompt[prompt.index(after: end)...]
        guard let root = line.range(of: BridgeListener.managedGuestPath + "/") else { return nil }
        // The label before the path is one word in the language of the app at that time.
        let label = line[..<root.lowerBound].trimmingCharacters(in: .whitespaces)
        guard label.hasSuffix(":") || label.hasSuffix("："), !label.contains(" ") else { return nil }
        let path = line[root.upperBound...].split(separator: "/", omittingEmptySubsequences: false).map(String.init)
        guard path.count == 2, BridgeValidation.isGeneratedID(path[0]), BridgeValidation.isSafeBasename(path[1]) else {
            return nil
        }
        return (path[1], String(prompt[..<end]))
    }
}

/// A piece of a reply.
enum ChatPart: Equatable {
    case text(String)
    case tool(ChatTool)
}

/// One tool call of a reply.
struct ChatTool: Equatable, Identifiable {
    enum Status: Equatable { case running, completed, failed, denied }

    let id: String
    let name: String
    let input: BridgeJSON
    var status: Status
    var output: BridgeJSON?

    /// What the tool did, in plain words.
    var title: String {
        let isRunning = status == .running
        let file = input["path"]?.stringValue.map { ($0 as NSString).lastPathComponent }
            ?? String(localized: "a file")
        let skill = input["name"]?.stringValue ?? ""
        switch name {
        case "bash":
            return isRunning ? String(localized: "Running a command") : String(localized: "Ran a command")
        case "read":
            return isRunning ? String(localized: "Reading \(file)") : String(localized: "Read \(file)")
        case "write":
            return isRunning ? String(localized: "Writing \(file)") : String(localized: "Wrote \(file)")
        case "edit":
            return isRunning ? String(localized: "Changing \(file)") : String(localized: "Changed \(file)")
        case "activate_skill", "read_skill_resource":
            return isRunning ? String(localized: "Opening the skill \(skill)")
                             : String(localized: "Opened the skill \(skill)")
        default:
            return isRunning ? String(localized: "Using \(name)") : String(localized: "Used \(name)")
        }
    }

    /// The result in a few words, or nil.
    var summary: String? {
        switch status {
        case .running: return nil
        case .failed: return String(localized: "failed")
        case .denied: return String(localized: "not allowed")
        case .completed:
            guard name == "bash" else { return nil }
            let line = outputText.split(whereSeparator: \.isNewline).lazy
                .map { $0.trimmingCharacters(in: .whitespaces) }.first { !$0.isEmpty }
            return line.flatMap { Self.bridgeResponse($0) == nil ? $0 : nil }
        }
    }

    /// The command, or the input as JSON.
    var inputText: String {
        input["command"]?.stringValue ?? Self.text(input)
    }

    /// The answer of `leg-bridge`, whose JSON is for the model and not for the user.
    private static func bridgeResponse(_ line: String) -> BridgeJSON? {
        guard let value = try? BridgeCanonicalJSON.parse(Data(line.utf8)),
              ["version", "request_id", "status"].allSatisfy({ value[$0] != nil }) else { return nil }
        return value
    }

    private var streams: BridgeJSON? {
        guard let output else { return nil }
        // A recorded result is the text the model got.
        return output.stringValue.flatMap { try? BridgeCanonicalJSON.parse(Data($0.utf8)) } ?? output
    }

    var media: [ChatMedia] {
        guard name == "bash", status == .completed,
              let stdout = streams?["stdout"]?.stringValue else { return [] }
        return stdout.split(whereSeparator: \.isNewline).compactMap { line in
            guard line.contains("copy_id"), let response = Self.bridgeResponse(String(line)) else { return nil }
            return ChatMedia(response)
        }
    }

    /// What the tool returned. A command returns its two streams.
    var outputText: String {
        guard let output else { return "" }
        if let value = streams, let stdout = value["stdout"]?.stringValue {
            return [stdout, value["stderr"]?.stringValue ?? ""].filter { !$0.isEmpty }.joined(separator: "\n")
        }
        return Self.text(output)
    }

    private static func text(_ value: BridgeJSON) -> String {
        value.stringValue ?? String(decoding: BridgeCanonicalJSON.encode(value), as: UTF8.self)
    }
}

/// Why a turn failed, in the words of the user.
struct ChatFailure: Equatable {
    enum Cause: Equatable { case unreachable, keyRefused, rateLimited, photoUnavailable, other }

    let cause: Cause
    /// The error as leg reports it.
    let raw: String

    init(cause: Cause, raw: String) {
        self.cause = cause
        self.raw = raw
    }

    /// Reads the cause from the error kind of leg.
    init(kind: String?, message: String?) {
        let message = message ?? ""
        switch kind {
        case "transport": cause = .unreachable
        case "auth": cause = .keyRefused
        case "rate_limited": cause = .rateLimited
        // A gateway can refuse a key with 403, which leg files under `api`.
        case "api" where message.contains("(401") || message.contains("(403"): cause = .keyRefused
        default: cause = .other
        }
        raw = [kind ?? "", message].filter { !$0.isEmpty }.joined(separator: ": ")
    }

    var sentence: String {
        switch cause {
        case .unreachable:
            return String(localized: "The provider cannot be reached: no network, or its host was not found.")
        case .keyRefused: return String(localized: "The provider refused the API key.")
        case .rateLimited: return String(localized: "The provider's rate limit is reached.")
        case .photoUnavailable: return String(localized: "The photo is no longer available.")
        case .other: return String(localized: "leg could not finish this reply.")
        }
    }

    var hint: String {
        switch cause {
        case .unreachable: return String(localized: "Check the connection and the Base URL. Your message is kept.")
        case .keyRefused: return String(localized: "Check the key under Provider. Your message is kept.")
        case .rateLimited: return String(localized: "Wait a moment, then retry. Your message is kept.")
        case .photoUnavailable: return String(localized: "Attach it again to send this message.")
        case .other: return String(localized: "Your message is kept.")
        }
    }
}

// MARK: - From the session API

extension ChatExchange {
    init(_ turn: GuestSession.Turn) {
        id = "turn-\(turn.turnIndex)"
        prompt = turn.prompt
        attachment = ChatAttachment.managedFile(in: prompt).map { .file(name: $0.name) }
        let results = Dictionary(turn.tools.map { ($0.toolUseId, $0) }, uniquingKeysWith: { $1 })
        for case .array(let blocks) in turn.toolRounds {
            for block in blocks {
                switch block["type"]?.stringValue {
                case "text":
                    parts.appendText(block["text"]?.stringValue ?? "")
                case "tool_use":
                    guard let id = block["id"]?.stringValue else { continue }
                    if let tool = results[id] {
                        parts.append(.tool(ChatTool(tool)))
                    }
                default:
                    continue
                }
            }
        }
        parts.appendText(turn.reply ?? "")
        switch turn.outcome {
        case .succeeded: state = .done
        case .interrupted: state = .stopped
        case .incomplete: state = .interrupted
        case .failed: state = .failed(ChatFailure(kind: turn.failureKind, message: turn.failureMessage))
        }
    }

    init(_ turn: GuestSessionSnapshot.ActiveTurn) {
        id = turn.turnId
        prompt = turn.prompt
        attachment = ChatAttachment.managedFile(in: prompt).map { .file(name: $0.name) }
        state = .running
        parts = turn.tools.map {
            .tool(ChatTool(id: $0.toolUseId, name: $0.toolName, input: $0.input,
                           status: ChatTool.Status($0.status), output: $0.output))
        }
        parts.appendText(turn.text)
    }
}

extension ChatTool {
    init(_ tool: GuestSession.Turn.Tool) {
        // A call without a result was cut off with its turn.
        self.init(id: tool.toolUseId, name: tool.toolName, input: tool.input,
                  status: tool.result.map { Status($0.status) } ?? .failed,
                  output: (tool.result?.result ?? tool.result?.error).map(BridgeJSON.string))
    }
}

extension ChatTool.Status {
    init(_ status: String) {
        switch status {
        case "running": self = .running
        case "completed": self = .completed
        case "denied": self = .denied
        default: self = .failed
        }
    }
}

extension Array where Element == ChatPart {
    /// Adds text to the end of the reply.
    mutating func appendText(_ text: String) {
        guard !text.isEmpty else { return }
        if case .text(let start)? = last {
            self[count - 1] = .text(start + text)
        } else {
            append(.text(text))
        }
    }

    /// Adds what one `stream` event of the session says.
    mutating func apply(_ event: BridgeJSON) {
        switch event["event"]?.stringValue {
        case "text_delta":
            appendText(event["text"]?.stringValue ?? "")
        case "tool_call":
            guard let id = event["tool_use_id"]?.stringValue else { return }
            append(.tool(ChatTool(id: id, name: event["tool_name"]?.stringValue ?? "",
                                  input: event["input"] ?? .null, status: .running, output: nil)))
        case "tool_result":
            guard let id = event["tool_use_id"]?.stringValue else { return }
            for index in indices.reversed() {
                guard case .tool(var tool) = self[index], tool.id == id else { continue }
                tool.status = ChatTool.Status(event["status"]?.stringValue ?? "")
                tool.output = event["output"]
                self[index] = .tool(tool)
                return
            }
        default:
            return
        }
    }
}
