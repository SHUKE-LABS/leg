import Foundation
import UIKit
import UniformTypeIdentifiers

/// The callback outcome from Apple's Shortcuts x-callback URL.
private enum ShortcutCallback {
    case success(String?)
    case cancelled
    case error(ShortcutCallbackError)
}

/// The clipboard the file handoff writes to.
///
/// The general clipboard is the one Apple's Shortcuts app reads. A test uses
/// a fake, so a test never touches the clipboard of the device.
protocol ShortcutClipboard: AnyObject {
    /// How many times the clipboard changed.
    var changeCount: Int { get }
    /// Puts one item on the clipboard.
    func setItemProviders(_ providers: [NSItemProvider], localOnly: Bool, expirationDate: Date?)
    /// Empties the clipboard.
    func clearItems()
}

extension UIPasteboard {
    /// Empties the clipboard.
    ///
    /// The host never reads the clipboard: a read asks the user for the
    /// paste, and the host asks once, for the run itself.
    func clearItems() {
        items = []
    }
}

extension UIPasteboard: ShortcutClipboard {}

/// The error a Shortcuts callback reported.
///
/// The Shortcuts app writes its message in the language of the device, so the
/// message alone cannot tell a Shortcut that does not exist from one that
/// failed. The domain and the code of the underlying error are the stable
/// signal.
private struct ShortcutCallbackError {
    /// The message the Shortcuts app sent to the guest.
    var message: String? = nil
    /// The `errorDomain` of the underlying error, when the app sent one.
    var domain: String? = nil
    /// The `errorCode` of the underlying error, when the app sent one.
    var code: Int? = nil
}

/// A native adapter for the `shortcuts.invoke` bridge capability.
///
/// The `BridgeListener` owns the transport and the approval ledger. This
/// adapter owns only the host-side registration lookup, confirmation prompt,
/// public Shortcuts URL, and callback lifetime. In particular, it never keeps
/// an approval token: a token is valid only in the listener that issued it.
@MainActor
final class ShortcutsAdapter: BridgeCapabilityAdapter {
    static let capability = "shortcuts.invoke"
    static let callbackScheme = "legshortcuts"
    static let maximumInputBytes = BridgeLimits.maxInputBytes
    static let maximumResultBytes = 32 * 1024
    // The Rust bridge rejects review values larger than 8 KiB. Keep the
    // human-facing fragment well below that ceiling because JSON encoding
    // escapes quotes, backslashes, and control characters again.
    static let maximumReviewSummaryBytes = 2 * 1024
    static let maximumReviewBytes = BridgeLimits.maxReviewBytes
    /// The bound of the file a run hands over to a Shortcut.
    static let maximumFileBytes = BridgeLimits.maxTransferBytes
    /// How long the host waits for the clipboard to take the item.
    static let clipboardSettleSeconds: TimeInterval = 0.5
    /// The gap between two reads of the count of the clipboard.
    static let clipboardPollSeconds: TimeInterval = 0.02

    private let registry: ShortcutRegistrationStore
    private let confirmation: (String, String) async -> Bool
    private let opener: (URL) async -> Bool
    private let clipboard: ShortcutClipboard
    private var callbacks: [String: AsyncStream<ShortcutCallback>.Continuation] = [:]
    private var timeoutTasks: [String: Task<Void, Never>] = [:]
    /// The pasteboard items of the runs that are in flight, by operation id.
    ///
    /// Every run owns its own item: runs may overlap, and one run must not
    /// take the item of another.
    private var handoffs: [String: ClipboardHandoff] = [:]
    /// Called with the operation id right before an approved run opens the
    /// Shortcuts app.
    var onRunStarted: ((_ operationID: String) -> Void)?

    init(registry: ShortcutRegistrationStore,
         confirmation: @escaping (String, String) async -> Bool = { name, summary in
             await ShortcutConfirmation.confirm(name: name, summary: summary)
         },
         opener: @escaping (URL) async -> Bool = { @MainActor url in
             await withCheckedContinuation { continuation in
                 UIApplication.shared.open(url, options: [:]) { opened in
                     continuation.resume(returning: opened)
                 }
             }
         },
         clipboard: ShortcutClipboard = UIPasteboard.general) {
        self.registry = registry
        self.confirmation = confirmation
        self.opener = opener
        self.clipboard = clipboard
    }

    /// The protocol methods are nonisolated wrappers so the listener can call
    /// this UI-owned adapter from its worker task. The actual work hops to the
    /// main actor before it touches registration state or UIKit.
    nonisolated func preview(_ request: BridgeCapabilityRequest,
                             context: BridgeOperationContext) async throws -> BridgeJSON {
        try await previewOnMain(request, context: context)
    }

    nonisolated func perform(_ request: BridgeCapabilityRequest,
                             context: BridgeOperationContext) async throws -> BridgeJSON {
        try await performOnMain(request, context: context)
    }

    private func previewOnMain(_ request: BridgeCapabilityRequest,
                               context: BridgeOperationContext) async throws -> BridgeJSON {
        guard case .shortcutsInvoke(let input) = request else {
            throw BridgeFailure.protocolViolation("\(request.capability) runs without a Shortcut request")
        }
        let registration = try registration(for: input)
        let validation = try validate(input.input, for: registration.inputKind)
        let summary = try inputSummary(validation: validation, context: context)
        guard await confirmation(registration.name, summary) else {
            throw BridgeFailure.denied("user_refused", "the user did not approve running the registered Shortcut")
        }
        if Task.isCancelled { throw BridgeFailure.cancelled }

        let review = BridgeJSON.object([
            "shortcut": .string(registration.name),
            "input": .string(summary),
            "confirmation": .string("The user approved this registered Shortcut run."),
        ])
        guard BridgeCanonicalJSON.encode(review).count <= Self.maximumReviewBytes else {
            throw BridgeFailure.error("review_too_large", "the Shortcut confirmation summary is too large")
        }
        return review
    }

    private func performOnMain(_ request: BridgeCapabilityRequest,
                               context: BridgeOperationContext) async throws -> BridgeJSON {
        guard case .shortcutsInvoke(let input) = request else {
            throw BridgeFailure.protocolViolation("\(request.capability) runs without a Shortcut request")
        }
        let registration = try registration(for: input)
        let validation = try validate(input.input, for: registration.inputKind)
        if Task.isCancelled { throw BridgeFailure.cancelled }
        return try await invoke(registration: registration, input: validation,
                                context: context)
    }

    private func registration(for input: ShortcutsInvokeInput) throws -> ShortcutRegistration {
        guard let registration = registry.registration(named: input.name) else {
            throw BridgeFailure.denied(
                "shortcut_not_registered",
                "the Shortcut name is not registered in LegHost")
        }
        return registration
    }

    /// Handles a callback URL registered in the app's Info.plist.
    func handleCallback(_ url: URL) {
        guard url.scheme == Self.callbackScheme else { return }
        let components = URLComponents(url: url, resolvingAgainstBaseURL: false)
        guard let callbackState = components?.queryItems?.first(where: { $0.name == "state" })?.value,
              callbacks[callbackState] != nil else { return }
        let callback: ShortcutCallback
        switch url.host {
        case "success":
            callback = .success(
                components?.queryItems?.first(where: { $0.name == "result" })?.value)
        case "cancel":
            callback = .cancelled
        case "error":
            let items = components?.queryItems ?? []
            callback = .error(ShortcutCallbackError(
                message: items.first(where: { $0.name == "errorMessage" })?.value
                    ?? items.first(where: { $0.name == "error" })?.value,
                domain: items.first(where: { $0.name == "errorDomain" })?.value,
                code: items.first(where: { $0.name == "errorCode" })?.value
                    .flatMap { Int($0) }))
        default:
            callback = .error(ShortcutCallbackError(message: "unknown callback"))
        }
        finishCallback(callbackState, result: callback)
    }

    /// Cancels callbacks when the guest session is torn down or interrupted.
    func cancelAll() {
        ShortcutConfirmation.cancel()
        for callbackState in Array(callbacks.keys) {
            finishCallback(callbackState, result: .cancelled)
        }
        timeoutTasks.values.forEach { $0.cancel() }
        timeoutTasks.removeAll()
        // The pasteboard items of the runs go with the session, even when the
        // runs have not answered the guest yet.
        for handoff in Array(handoffs.values) { clearClipboard(handoff) }
    }

    /// Builds the only URL this adapter can open. The name is supplied by a
    /// registration lookup before this method is called.
    nonisolated static func shortcutURL(name: String,
                                        input: String,
                                        callbackState: String) -> URL? {
        shortcutURL(name: name, text: input, callbackState: callbackState)
    }

    nonisolated static func shortcutURL(name: String,
                                        text: String,
                                        callbackState: String) -> URL? {
        var components = URLComponents()
        components.scheme = "shortcuts"
        components.host = "x-callback-url"
        components.path = "/run-shortcut"
        components.queryItems = [
            URLQueryItem(name: "name", value: name),
            URLQueryItem(name: "input", value: "text"),
            URLQueryItem(name: "text", value: text),
            URLQueryItem(name: "x-success",
                         value: "\(callbackScheme)://success?state=\(callbackState)"),
            URLQueryItem(name: "x-cancel",
                         value: "\(callbackScheme)://cancel?state=\(callbackState)"),
            URLQueryItem(name: "x-error",
                         value: "\(callbackScheme)://error?state=\(callbackState)"),
        ]
        return components.url
    }

    /// The URL of a Shortcut that reads its input from the clipboard.
    ///
    /// Apple's public scheme defines `input=clipboard`. There is no file
    /// parameter and no path in the URL: the file is on the clipboard.
    nonisolated static func clipboardShortcutURL(name: String,
                                                 callbackState: String) -> URL? {
        var components = URLComponents()
        components.scheme = "shortcuts"
        components.host = "x-callback-url"
        components.path = "/run-shortcut"
        components.queryItems = [
            URLQueryItem(name: "name", value: name),
            URLQueryItem(name: "input", value: "clipboard"),
            URLQueryItem(name: "x-success",
                         value: "\(callbackScheme)://success?state=\(callbackState)"),
            URLQueryItem(name: "x-cancel",
                         value: "\(callbackScheme)://cancel?state=\(callbackState)"),
            URLQueryItem(name: "x-error",
                         value: "\(callbackScheme)://error?state=\(callbackState)"),
        ]
        return components.url
    }

    private enum ValidatedInput {
        case text(String)
        case json(BridgeJSON)
        case file(copyID: String, name: String)
    }

    private func validate(_ input: BridgeJSON,
                          for kind: ShortcutInputKind) throws -> ValidatedInput {
        guard case .object(let members) = input else {
            throw BridgeFailure.invalidInput("the Shortcut input must be an object")
        }
        var fields: [String: BridgeJSON] = [:]
        for member in members {
            guard fields.updateValue(member.value, forKey: member.key) == nil else {
                throw BridgeFailure.invalidInput("the Shortcut input carries a duplicate field")
            }
        }
        switch kind {
        case .text:
            guard fields.count == 1,
                  let text = fields["text"]?.stringValue,
                  !text.isEmpty,
                  !text.unicodeScalars.contains(where: {
                      $0.properties.generalCategory == .control
                  }),
                  text.utf8.count <= Self.maximumInputBytes else {
                throw BridgeFailure.invalidInput(
                    "the input does not match the registered Shortcut input kind")
            }
            return .text(text)
        case .json:
            guard !fields.isEmpty,
                  BridgeCanonicalJSON.encode(input).count <= Self.maximumInputBytes else {
                throw BridgeFailure.invalidInput(
                    "the input does not match the registered Shortcut input kind")
            }
            return .json(input)
        case .file:
            // The file is a managed copy of the guest: the guest names it by
            // the id the host issued and by the name of the copy, and never
            // by a path of the host.
            guard fields.count == 2,
                  let copyID = fields["copy_id"]?.stringValue,
                  BridgeValidation.isGeneratedID(copyID),
                  let path = fields["relative_path"]?.stringValue,
                  let name = BridgeValidation.managedName(relativePath: path, copyID: copyID) else {
                throw BridgeFailure.invalidInput(
                    "the input does not match the registered Shortcut input kind")
            }
            return .file(copyID: copyID, name: name)
        }
    }

    private func inputSummary(validation: ValidatedInput,
                               context: BridgeOperationContext) throws -> String {
        switch validation {
        case .text(let text):
            return "text input (\(text.count) characters)"
        case .json(let input):
            guard case .object(let members) = input else { return "JSON object" }
            let prefix = "JSON object with fields: "
            var summary = prefix
            for (index, key) in members.map(\.key).sorted().enumerated() {
                let separator = index == 0 ? "" : ", "
                let escapedKey = escapedReviewFragment(key,
                                                       maximumBytes: Self.maximumReviewSummaryBytes)
                let candidate = summary + separator + escapedKey
                if candidate.utf8.count + "…".utf8.count > Self.maximumReviewSummaryBytes {
                    return summary + "…"
                }
                summary = candidate
            }
            return summary
        case .file(let copyID, let name):
            // The file is proven before the user is asked, so a request for a
            // file that cannot run never reaches the confirmation.
            try proveManagedCopy(copyID: copyID, name: name, context: context)
            let escaped = escapedReviewFragment(name, maximumBytes: Self.maximumReviewSummaryBytes)
            return "file \(escaped) passes through the clipboard and overwrites "
                + "the current clipboard contents"
        }
    }

    /// Proves the managed copy exists and is small enough to hand over.
    private func proveManagedCopy(copyID: String, name: String,
                                   context: BridgeOperationContext) throws {
        let size = try BridgeFileSystem.withManagedCopy(
            managedRoot: context.paths.managedRoot, copyID: copyID, name: name) { $0.size }
        guard size <= Self.maximumFileBytes else {
            throw BridgeFailure.error("size_limit",
                                      "the file is larger than the \(Self.maximumFileBytes) byte limit")
        }
    }

    /// Escapes untrusted JSON keys before putting them into a human-facing
    /// review string. Each escape is appended as a complete token so a byte
    /// bound cannot leave a dangling JSON escape sequence.
    private func escapedReviewFragment(_ value: String, maximumBytes: Int) -> String {
        var escaped = ""
        for scalar in value.unicodeScalars {
            let token: String
            switch scalar.value {
            case 0x08: token = "\\b"
            case 0x09: token = "\\t"
            case 0x0A: token = "\\n"
            case 0x0C: token = "\\f"
            case 0x0D: token = "\\r"
            case 0x00...0x1F: token = String(format: "\\u%04X", scalar.value)
            case 0x22: token = "\\\""
            case 0x5C: token = "\\\\"
            default: token = String(scalar)
            }
            if escaped.utf8.count + token.utf8.count + "…".utf8.count > maximumBytes {
                return escaped + "…"
            }
            escaped.append(contentsOf: token)
        }
        return escaped
    }

    private func invoke(registration: ShortcutRegistration,
                        input: ValidatedInput,
                        context: BridgeOperationContext) async throws -> BridgeJSON {
        // The pasteboard item of this run goes when the run ends, on every
        // path out of it. The item of another run is not touched.
        var handoff: ClipboardHandoff?
        defer {
            if let handoff { clearClipboard(handoff) }
        }
        if Task.isCancelled { throw BridgeFailure.cancelled }
        let callbackState = UUID().uuidString
        let url: URL?
        switch input {
        case .text(let text):
            url = Self.shortcutURL(name: registration.name, text: text,
                                   callbackState: callbackState)
        case .json(let object):
            let json = String(decoding: BridgeCanonicalJSON.encode(object), as: UTF8.self)
            url = Self.shortcutURL(name: registration.name, text: json,
                                   callbackState: callbackState)
        case .file(let copyID, let name):
            let placed = try await putFileOnClipboard(copyID: copyID, name: name,
                                                      context: context)
            handoff = placed
            handoffs[context.operationID] = placed
            // The wait for the clipboard does not end early on a
            // cancellation, so the run knows what the clipboard holds. A run
            // that was cancelled in the meantime must not open the Shortcut:
            // the Shortcut would have side effects the guest never asked for.
            if Task.isCancelled { throw BridgeFailure.cancelled }
            url = Self.clipboardShortcutURL(name: registration.name,
                                            callbackState: callbackState)
        }

        guard let url else {
            throw BridgeFailure.error(
                "invalid_shortcut_url",
                "the registered Shortcut URL could not be built")
        }
        onRunStarted?(context.operationID)
        let callbackStream = registerCallback(callbackState: callbackState,
                                              timeout: max(0, context.deadline.timeIntervalSinceNow))
        guard await opener(url) else {
            finishCallback(callbackState, result: .error(
                ShortcutCallbackError(message: "shortcuts_unavailable")))
            throw BridgeFailure.unavailable(
                "shortcuts_unavailable",
                "the Shortcuts app is not available on this device")
        }
        if Task.isCancelled {
            finishCallback(callbackState, result: .cancelled)
            throw BridgeFailure.cancelled
        }

        let callback = await waitForCallback(callbackStream, callbackState: callbackState)
        switch callback {
        case .cancelled:
            throw BridgeFailure.cancelled
        case .error(let detail):
            let normalized = (detail.message ?? "").lowercased()
            if normalized == "timeout" {
                throw BridgeFailure.error(
                    "timeout",
                    "the Shortcut did not return before the deadline")
            }
            if let code = detail.code {
                // The app named the underlying error, so its domain and code
                // decide the status. A Shortcut that does not exist is the
                // only one that answers `NSCocoaErrorDomain` with
                // `NSFileNoSuchFileError`; the message is localized, so it
                // cannot be matched.
                if detail.domain == NSCocoaErrorDomain, code == NSFileNoSuchFileError {
                    throw BridgeFailure.unavailable(
                        "shortcut_not_found",
                        "the registered Shortcut could not be found")
                }
                throw BridgeFailure.error(
                    "shortcut_failed",
                    "the Shortcut reported an error")
            }
            if normalized.contains("not found") || normalized.contains("could not be found")
                || normalized.contains("unknown shortcut") || normalized.contains("does not exist") {
                throw BridgeFailure.unavailable(
                    "shortcut_not_found",
                    "the registered Shortcut could not be found")
            }
            if normalized == "shortcuts_unavailable" {
                throw BridgeFailure.unavailable(
                    "shortcuts_unavailable",
                    "the Shortcuts app is not available on this device")
            }
            throw BridgeFailure.error(
                "shortcut_failed",
                "the Shortcut reported an error")
        case .success(let result):
            guard let result, !result.isEmpty else {
                throw BridgeFailure.error(
                    "missing_result",
                    "the Shortcut completed without a result")
            }
            guard result.utf8.count <= Self.maximumResultBytes else {
                throw BridgeFailure.error(
                    "result_too_large",
                    "the Shortcut result is larger than the 32 KiB limit")
            }
            if let data = Data(base64Encoded: result),
               let json = try? BridgeCanonicalJSON.parse(data) {
                return json
            }
            if let data = result.data(using: .utf8),
               let json = try? BridgeCanonicalJSON.parse(data) {
                return json
            }
            return .object([
                "kind": .string("text"),
                "value": .string(result),
            ])
        }
    }

    // MARK: - The file handoff through the clipboard

    /// The pasteboard item of one run, and the copy of the file it carries.
    private struct ClipboardHandoff {
        /// The operation that owns the item.
        let operationID: String
        /// The count of the clipboard after LegHost's write.
        let settledCount: Int
        /// The staging directory of the operation, which holds the copy.
        let stagingDirectory: URL
    }

    /// Puts the managed file on the clipboard.
    ///
    /// The item carries the content of the file under the type of the file,
    /// and the name of the file as the name of the item. It registers no file
    /// URL, so no path of the host leaves the app.
    private func putFileOnClipboard(copyID: String, name: String,
                                    context: BridgeOperationContext) async throws -> ClipboardHandoff {
        let managedRoot = context.paths.managedRoot
        let limit = Self.maximumFileBytes
        let staging = context.paths.staging
        // The copy runs off the main actor: the file can be as large as the
        // transfer limit of the bridge.
        let staged: BridgeStagedFile = try await BridgeIO.run(deadline: context.deadline) { flag in
            try BridgeFileSystem.withManagedCopy(managedRoot: managedRoot,
                                                  copyID: copyID, name: name) { source in
                let transfer: BridgeTransfer
                do {
                    transfer = try BridgeTransfer(staging: staging, limit: limit, payloadName: name)
                } catch {
                    // The staging directory is the one of the operation, and
                    // the operation failed: it goes with the failure.
                    try? FileManager.default.removeItem(at: staging)
                    throw error
                }
                do {
                    try transfer.appendAll(from: source.descriptor, flag: flag)
                    return try transfer.finish()
                } catch {
                    // A copy that failed leaves nothing on the disk.
                    transfer.discard()
                    throw error
                }
            }
        }
        let before = clipboard.changeCount
        clipboard.setItemProviders([Self.itemProvider(for: staged, name: name)],
                                    localOnly: true,
                                    expirationDate: context.deadline)
        guard let settled = await settledClipboardCount(from: before, deadline: context.deadline) else {
            // The clipboard did not take the item. The staged copy goes; the
            // item is left to its expiry, in case the write lands late.
            try? FileManager.default.removeItem(at: staging)
            throw BridgeFailure.error("pasteboard_failed", "the clipboard did not take the item")
        }
        return ClipboardHandoff(operationID: context.operationID, settledCount: settled,
                                stagingDirectory: staging)
    }

    /// The item the clipboard holds for one file.
    ///
    /// The item carries the bytes of the file under the type of the file, and
    /// the name of the file as the name of the item.
    private static func itemProvider(for staged: BridgeStagedFile, name: String) -> NSItemProvider {
        let provider = NSItemProvider()
        provider.registerDataRepresentation(forTypeIdentifier: contentTypeIdentifier(for: name),
                                            visibility: .all) { completion in
            // The bytes are mapped, not copied: the file can be as large as
            // the transfer limit, and LegHost is in the background while the
            // Shortcut reads the item.
            let data = try? Data(contentsOf: staged.url, options: .mappedIfSafe)
            completion(data, data == nil
                       ? NSError(domain: NSCocoaErrorDomain, code: NSFileReadUnknownError)
                       : nil)
            return nil
        }
        provider.suggestedName = name
        return provider
    }

    /// The type the item carries: the type of the file, or the type of plain
    /// data when the name of the file says nothing.
    private static func contentTypeIdentifier(for name: String) -> String {
        let pathExtension = (name as NSString).pathExtension
        guard !pathExtension.isEmpty, let type = UTType(filenameExtension: pathExtension) else {
            return UTType.data.identifier
        }
        return type.identifier
    }

    /// Waits for the clipboard to take the item.
    ///
    /// The pasteboard increments the change count at the end of the event
    /// loop, so a count read in the turn of the write is the count before
    /// it. The wait ends when the count moves, or when the bound passes; it
    /// does not end early when the task is cancelled, so a cancelled run
    /// still knows what the clipboard holds.
    private func settledClipboardCount(from before: Int, deadline: Date) async -> Int? {
        let bound = min(Date().addingTimeInterval(Self.clipboardSettleSeconds), deadline)
        while clipboard.changeCount == before {
            if Date() >= bound { return nil }
            await waitForMainQueue()
        }
        return clipboard.changeCount
    }

    /// Turns the main queue once, so the pasteboard can settle its change.
    private func waitForMainQueue() async {
        await withCheckedContinuation { continuation in
            DispatchQueue.main.asyncAfter(deadline: .now() + Self.clipboardPollSeconds) {
                continuation.resume()
            }
        }
    }

    /// Removes the pasteboard item of one run.
    ///
    /// The item goes only when the clipboard still holds it: a clipboard
    /// another app has written since is left alone. The staged copy goes
    /// either way.
    private func clearClipboard(_ handoff: ClipboardHandoff) {
        handoffs.removeValue(forKey: handoff.operationID)
        if clipboard.changeCount == handoff.settledCount {
            clipboard.clearItems()
        }
        try? FileManager.default.removeItem(at: handoff.stagingDirectory)
    }

    private func registerCallback(callbackState: String,
                                  timeout: TimeInterval) -> AsyncStream<ShortcutCallback> {
        let stream = AsyncStream<ShortcutCallback> { continuation in
            callbacks[callbackState] = continuation
        }
        let nanoseconds = UInt64(max(0, min(timeout, 30)) * 1_000_000_000)
        timeoutTasks[callbackState] = Task { [weak self] in
            if nanoseconds > 0 {
                try? await Task.sleep(nanoseconds: nanoseconds)
            }
            guard !Task.isCancelled else { return }
            await MainActor.run {
                self?.finishCallback(callbackState, result: .error(
                    ShortcutCallbackError(message: "timeout")))
            }
        }
        return stream
    }

    private func waitForCallback(_ stream: AsyncStream<ShortcutCallback>,
                                 callbackState: String) async -> ShortcutCallback {
        await withTaskCancellationHandler {
            var iterator = stream.makeAsyncIterator()
            return await iterator.next() ?? .cancelled
        } onCancel: {
            Task { @MainActor [weak self] in
                self?.finishCallback(callbackState, result: .cancelled)
            }
        }
    }

    private func finishCallback(_ callbackState: String, result: ShortcutCallback) {
        timeoutTasks.removeValue(forKey: callbackState)?.cancel()
        guard let continuation = callbacks.removeValue(forKey: callbackState) else { return }
        continuation.yield(result)
        continuation.finish()
    }
}

/// Keeps the guest session up in the background while an approved Shortcut run
/// waits for its answer.
///
/// Opening the Shortcuts app puts LegHost in the background, where the host
/// interrupts the session. A pending run holds that interruption back under a
/// background task of iOS. The hold ends with the last pending run, or when
/// iOS expires the task.
@MainActor
final class ShortcutBackgroundHold {
    typealias BeginTask = @MainActor (_ expired: @escaping @MainActor () -> Void) -> UIBackgroundTaskIdentifier

    private let beginTask: BeginTask
    private let endTask: @MainActor (UIBackgroundTaskIdentifier) -> Void
    private let interrupt: @MainActor () async -> Void
    /// The runs whose answer the guest does not have yet.
    private var pendingRuns: Set<String> = []
    private var task = UIBackgroundTaskIdentifier.invalid
    private var inBackground = false

    init(beginTask: @escaping BeginTask = { expired in
             UIApplication.shared.beginBackgroundTask(withName: "LegHost.shortcut-run") {
                 Task { @MainActor in expired() }
             }
         },
         endTask: @escaping @MainActor (UIBackgroundTaskIdentifier) -> Void = { task in
             UIApplication.shared.endBackgroundTask(task)
         },
         interrupt: @escaping @MainActor () async -> Void) {
        self.beginTask = beginTask
        self.endTask = endTask
        self.interrupt = interrupt
    }

    /// An approved run is about to open the Shortcuts app.
    func runStarted(_ operationID: String) {
        pendingRuns.insert(operationID)
        guard task == .invalid else { return }
        task = beginTask { [weak self] in self?.taskExpired() }
    }

    /// The guest has the answer of a run, or can no longer take it. An
    /// operation that is not a pending run is ignored.
    func runSettled(_ operationID: String) {
        guard pendingRuns.remove(operationID) != nil, pendingRuns.isEmpty else { return }
        if inBackground {
            interruptSession()
        } else {
            releaseTask()
        }
    }

    /// The app went to the background.
    func enteredBackground() {
        inBackground = true
        // Without a task iOS may suspend the app at any moment, so the
        // session stops here as it does without a run.
        if pendingRuns.isEmpty || task == .invalid { interruptSession() }
    }

    /// The app came forward, or a URL is bringing it forward.
    func cameForward() {
        inBackground = false
    }

    private func taskExpired() {
        guard task != .invalid else { return }
        if inBackground {
            interruptSession()
        } else {
            releaseTask()
        }
    }

    /// Interrupts the session and ends the task once that is done.
    ///
    /// The runs and the task leave the state first: the interruption settles
    /// the runs that are left, and must not start over.
    private func interruptSession() {
        pendingRuns.removeAll()
        let held = task
        task = .invalid
        Task {
            await interrupt()
            if held != .invalid { endTask(held) }
        }
    }

    private func releaseTask() {
        guard task != .invalid else { return }
        let held = task
        task = .invalid
        endTask(held)
    }
}

/// Presents the explicit run confirmation without putting the confirmation
/// decision into the guest or the model.
@MainActor
private enum ShortcutConfirmation {
    private static var pending: (alert: UIAlertController,
                                  continuation: CheckedContinuation<Bool, Never>)?

    static func confirm(name: String, summary: String) async -> Bool {
        guard let presenter = topViewController() else { return false }
        return await withTaskCancellationHandler {
            await withCheckedContinuation { continuation in
                let alert = UIAlertController(title: String(localized: "Run Shortcut?"),
                                              message: "\(name)\n\(summary)",
                                              preferredStyle: .alert)
                Self.pending = (alert, continuation)
                alert.addAction(UIAlertAction(title: String(localized: "Deny"), style: .cancel) { _ in
                    Task { @MainActor in Self.finish(false) }
                })
                alert.addAction(UIAlertAction(title: String(localized: "Allow"), style: .default) { _ in
                    Task { @MainActor in Self.finish(true) }
                })
                presenter.present(alert, animated: true)
            }
        } onCancel: {
            Task { @MainActor in Self.cancel() }
        }
    }

    static func cancel() {
        guard let pending else { return }
        Self.pending = nil
        pending.alert.dismiss(animated: true)
        pending.continuation.resume(returning: false)
    }

    private static func finish(_ result: Bool) {
        guard let pending else { return }
        Self.pending = nil
        pending.continuation.resume(returning: result)
    }

    private static func topViewController() -> UIViewController? {
        let scenes = UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }
        let window = scenes.flatMap(\.windows).first { $0.isKeyWindow }
        var controller = window?.rootViewController
        while let presented = controller?.presentedViewController { controller = presented }
        return controller
    }
}

// End of file
