import XCTest
import UniformTypeIdentifiers
@testable import LegHost

/// Focused tests for the host-owned Shortcut registration and the unified
/// `BridgeCapabilityAdapter` implementation.
@MainActor
final class ShortcutTests: XCTestCase {
    func testRegistrationsUseExactNamesAndPersistTheirInputKind() throws {
        let defaults = try suiteDefaults()
        defer { defaults.removePersistentDomain(forName: defaultsSuite) }

        let store = ShortcutRegistrationStore(defaults: defaults)
        try store.save(name: "Morning report", inputKind: .json)
        XCTAssertThrowsError(try store.save(name: "Morning report", inputKind: .text)) { error in
            XCTAssertEqual(error as? ShortcutRegistrationError, .duplicateName)
        }
        try store.save(name: "morning report", inputKind: .text)

        XCTAssertEqual(store.registration(named: "Morning report")?.inputKind, .json)
        XCTAssertEqual(store.registration(named: "morning report")?.inputKind, .text)
        XCTAssertNil(store.registration(named: "Morning Report"))
        XCTAssertEqual(try ShortcutRegistrationStore.load(defaults: defaults).count, 2)
    }

    func testMalformedRegistrationStoreIsReadOnlyAndNotSilentlyReplaced() throws {
        let defaults = try suiteDefaults()
        defer { defaults.removePersistentDomain(forName: defaultsSuite) }
        let key = "leg.shortcuts.registrations.v1"
        let malformed = Data("not-json".utf8)
        defaults.set(malformed, forKey: key)

        let store = ShortcutRegistrationStore(defaults: defaults)

        XCTAssertEqual(store.loadError, .invalidStore)
        XCTAssertTrue(store.registrations.isEmpty)
        XCTAssertThrowsError(try store.save(name: "Lost registration", inputKind: .text)) { error in
            XCTAssertEqual(error as? ShortcutRegistrationError, .invalidStore)
        }
        XCTAssertEqual(defaults.data(forKey: key), malformed)
    }

    func testRegistrationNamesRejectEmptyControlAndOversizedValues() {
        XCTAssertThrowsError(try ShortcutRegistrationStore.validateName("")) { error in
            XCTAssertEqual(error as? ShortcutRegistrationError, .emptyName)
        }
        XCTAssertThrowsError(try ShortcutRegistrationStore.validateName("bad\nname")) { error in
            XCTAssertEqual(error as? ShortcutRegistrationError, .controlCharacter)
        }
        XCTAssertThrowsError(try ShortcutRegistrationStore.validateName(
            String(repeating: "x", count: ShortcutRegistrationStore.maximumNameBytes + 1))) { error in
            XCTAssertEqual(error as? ShortcutRegistrationError, .nameTooLong)
        }
    }

    func testUnregisteredNameIsDeniedBeforeConfirmationOrURLDispatch() async throws {
        let (store, _) = try makeStore()
        var confirmationCalled = false
        var openerCalled = false
        let adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in
                confirmationCalled = true
                return true
            },
            opener: { _ in
                openerCalled = true
                return true
            })

        do {
            _ = try await adapter.preview(request(name: "Not registered",
                                                   input: .object(["text": .string("hello")])),
                                          context: context())
            XCTFail("an unregistered Shortcut was previewed")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error, .denied("shortcut_not_registered",
                                         "the Shortcut name is not registered in Leg Agent"))
        }
        XCTAssertFalse(confirmationCalled)
        XCTAssertFalse(openerCalled)
    }

    func testUserRefusalDoesNotDispatchTheShortcut() async throws {
        let (store, _) = try makeStore(name: "Refused shortcut", kind: .text)
        var openerCalled = false
        let adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in false },
            opener: { _ in
                openerCalled = true
                return true
            })

        do {
            _ = try await adapter.preview(
                request(name: "Refused shortcut", input: .object(["text": .string("hello")])),
                context: context())
            XCTFail("a refused Shortcut was previewed")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error, .denied(
                "user_refused", "the user did not approve running the registered Shortcut"))
        }
        XCTAssertFalse(openerCalled)
    }

    func testPreviewIsTheOnlyConfirmationAndPerformUsesTheSameListenerContract() async throws {
        let (store, _) = try makeStore(name: "JSON result", kind: .json)
        var confirmationCount = 0
        var adapter: ShortcutsAdapter!
        adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in
                confirmationCount += 1
                return true
            },
            opener: { url in
                guard let state = Self.callbackState(in: url, callbackName: "x-success") else {
                    return false
                }
                Task { @MainActor in
                    adapter.handleCallback(URL(string:
                        "legshortcuts://success?state=\(state)&result=%7B%22ok%22%3Atrue%7D")!)
                }
                return true
            })

        let typed = request(name: "JSON result",
                            input: .object(["format": .string("json"),
                                            "value": .string("deterministic")]))
        let review = try await adapter.preview(typed, context: context())
        XCTAssertEqual(review["shortcut"]?.stringValue, "JSON result")
        XCTAssertEqual(review["input"]?.stringValue, "JSON object with fields: format, value")
        XCTAssertEqual(confirmationCount, 1)

        let result = try await adapter.perform(typed, context: context())
        XCTAssertEqual(result, .object(["ok": .bool(true)]))
        XCTAssertEqual(confirmationCount, 1, "the listener's preview is the only confirmation")
        let _: BridgeCapabilityAdapter = adapter
    }

    func testTextAndJSONInputKindsAreCheckedByTheNativeAdapter() async throws {
        let (store, _) = try makeStore(name: "Text shortcut", kind: .text)
        let adapter = ShortcutsAdapter(registry: store, confirmation: { _, _ in true })

        let textReview = try await adapter.preview(
            request(name: "Text shortcut", input: .object(["text": .string("hello")])),
            context: context())
        XCTAssertEqual(textReview["input"]?.stringValue, "text input (5 characters)")

        do {
            _ = try await adapter.preview(
                request(name: "Text shortcut", input: .object(["format": .string("json")])),
                context: context())
            XCTFail("JSON-shaped input was accepted by a text Shortcut")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error.reason, "invalid_input")
        }
    }

    func testCancelCallbackMapsToCancelled() async throws {
        let (store, _) = try makeStore(name: "Cancelled shortcut", kind: .text)
        var adapter: ShortcutsAdapter!
        adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in true },
            opener: { url in
                guard let state = Self.callbackState(in: url, callbackName: "x-cancel"),
                      let callback = URL(string: "legshortcuts://cancel?state=\(state)") else {
                    return false
                }
                Task { @MainActor in
                    adapter.handleCallback(callback)
                }
                return true
            })

        do {
            _ = try await adapter.perform(
                request(name: "Cancelled shortcut", input: .object(["text": .string("hello")])),
                context: context())
            XCTFail("a cancelled Shortcut was accepted")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error, .cancelled)
        }
    }

    func testCallbackDeadlineMapsToTimeout() async throws {
        let (store, _) = try makeStore(name: "Timed out shortcut", kind: .text)
        let adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in true },
            opener: { _ in true })

        do {
            _ = try await adapter.perform(
                request(name: "Timed out shortcut", input: .object(["text": .string("hello")])),
                context: context(timeout: 0.1))
            XCTFail("a Shortcut without a callback was accepted")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error, .error(
                "timeout", "the Shortcut did not return before the deadline"))
        }
    }

    func testShortcutErrorCallbacksMapToStableBridgeFailures() async throws {
        let cases: [(String, BridgeFailure)] = [
            ("Shortcut not found", .unavailable(
                "shortcut_not_found", "the registered Shortcut could not be found")),
            ("shortcuts_unavailable", .unavailable(
                "shortcuts_unavailable", "the Shortcuts app is not available on this device")),
            ("the Shortcut failed", .error(
                "shortcut_failed", "the Shortcut reported an error")),
        ]

        for (detail, expected) in cases {
            let (store, _) = try makeStore(name: "Error callback", kind: .text)
            var adapter: ShortcutsAdapter!
            adapter = ShortcutsAdapter(
                registry: store,
                confirmation: { _, _ in true },
                opener: { url in
                    guard let state = Self.callbackState(in: url, callbackName: "x-error"),
                          var components = URLComponents(string: "legshortcuts://error") else {
                        return false
                    }
                    components.queryItems = [
                        URLQueryItem(name: "state", value: state),
                        URLQueryItem(name: "errorMessage", value: detail),
                    ]
                    guard let callback = components.url else { return false }
                    Task { @MainActor in
                        adapter.handleCallback(callback)
                    }
                    return true
                })

            do {
                _ = try await adapter.perform(
                    request(name: "Error callback", input: .object(["text": .string("hello")])),
                    context: context())
                XCTFail("an error callback was accepted: \(detail)")
            } catch let error as BridgeFailure {
                XCTAssertEqual(error, expected, "unexpected mapping for \(detail)")
            }
        }
    }

    func testAMissingShortcutAnswersShortcutNotFoundWhateverTheMessageLanguage() async throws {
        let missingShortcut: [URLQueryItem] = [
            URLQueryItem(name: "errorDomain", value: "NSCocoaErrorDomain"),
            URLQueryItem(name: "errorCode", value: "4"),
        ]
        let messages = [
            "Could not find the shortcut “legtest-missing.”",
            "找不到该快捷指令。",
        ]

        for message in messages {
            let failure = try await failureFromErrorCallback(
                missingShortcut + [URLQueryItem(name: "errorMessage", value: message)])
            let unwrapped = try XCTUnwrap(failure)
            XCTAssertEqual(
                unwrapped,
                BridgeFailure.unavailable("shortcut_not_found",
                                         "the registered Shortcut could not be found"),
                "a missing Shortcut answered \(message)")
        }
    }

    func testAnotherShortcutErrorCodeKeepsTheShortcutFailedStatus() async throws {
        // One field changes at a time, so neither half of the domain and code
        // condition can be dropped unnoticed.
        let cases: [[URLQueryItem]] = [
            [
                URLQueryItem(name: "errorDomain", value: "NSPOSIXErrorDomain"),
                URLQueryItem(name: "errorCode", value: "4"),
            ],
            [
                URLQueryItem(name: "errorDomain", value: "NSCocoaErrorDomain"),
                URLQueryItem(name: "errorCode", value: "640"),
            ],
        ]

        for items in cases {
            let failure = try await failureFromErrorCallback(
                items + [URLQueryItem(name: "errorMessage", value: "Something went wrong")])
            let unwrapped = try XCTUnwrap(failure)
            XCTAssertEqual(
                unwrapped,
                BridgeFailure.error("shortcut_failed", "the Shortcut reported an error"),
                "unexpected mapping for \(items)")
        }
    }

    func testUnavailableShortcutsAppMapsToStableFailure() async throws {
        let (store, _) = try makeStore(name: "Unavailable shortcut", kind: .text)
        let adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in true },
            opener: { _ in false })

        do {
            _ = try await adapter.perform(
                request(name: "Unavailable shortcut", input: .object(["text": .string("hello")])),
                context: context())
            XCTFail("an unavailable Shortcuts app was accepted")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error, .unavailable(
                "shortcuts_unavailable", "the Shortcuts app is not available on this device"))
        }
    }

    func testUnknownAndStaleCallbackStatesCannotSettleARequest() async throws {
        let (store, _) = try makeStore(name: "Callback state", kind: .text)
        var adapter: ShortcutsAdapter!
        var openedURLs: [URL] = []
        adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in true },
            opener: { url in
                openedURLs.append(url)
                return true
            })

        let request = self.request(name: "Callback state",
                                   input: .object(["text": .string("hello")]))
        let task = Task { @MainActor in
            try await adapter.perform(request, context: context(timeout: 0.2))
        }
        while openedURLs.isEmpty {
            await Task.yield()
        }
        adapter.handleCallback(URL(string: "legshortcuts://success?state=forged&result=forged")!)
        let state = try XCTUnwrap(Self.callbackState(in: openedURLs[0], callbackName: "x-success"))
        adapter.handleCallback(URL(string: "legshortcuts://success?state=\(state)&result=done")!)
        let result = try await task.value
        XCTAssertEqual(result, .object(["kind": .string("text"), "value": .string("done")]))
    }

    func testCallbackFromCancelledInvocationCannotSettleTheNextInvocation() async throws {
        let (store, _) = try makeStore(name: "Cancelled then fresh", kind: .text)
        var adapter: ShortcutsAdapter!
        var openedURLs: [URL] = []
        let firstOpened = expectation(description: "the cancelled invocation opened")
        let secondOpened = expectation(description: "the fresh invocation opened")
        var secondCompleted = false
        adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in true },
            opener: { url in
                openedURLs.append(url)
                if openedURLs.count == 1 {
                    firstOpened.fulfill()
                } else if openedURLs.count == 2 {
                    secondOpened.fulfill()
                }
                return true
            })

        let invocation = request(name: "Cancelled then fresh",
                                 input: .object(["text": .string("hello")]))
        let firstTask = Task { @MainActor in
            try await adapter.perform(invocation, context: context(timeout: 1))
        }
        await fulfillment(of: [firstOpened], timeout: 1)
        firstTask.cancel()
        do {
            _ = try await firstTask.value
            XCTFail("the cancelled invocation completed successfully")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error, .cancelled)
        } catch {
            XCTFail("the cancelled invocation failed with an unexpected error: \(error)")
        }

        let secondTask = Task { @MainActor in
            defer { secondCompleted = true }
            return try await adapter.perform(invocation, context: context(timeout: 1))
        }
        await fulfillment(of: [secondOpened], timeout: 1)
        let firstState = try XCTUnwrap(
            Self.callbackState(in: openedURLs[0], callbackName: "x-success"))
        let secondState = try XCTUnwrap(
            Self.callbackState(in: openedURLs[1], callbackName: "x-success"))

        adapter.handleCallback(try XCTUnwrap(
            URL(string: "legshortcuts://success?state=\(firstState)&result=stale")))
        try await Task.sleep(nanoseconds: 100_000_000)
        XCTAssertFalse(secondCompleted, "a cancelled invocation's callback settled the next one")

        adapter.handleCallback(try XCTUnwrap(
            URL(string: "legshortcuts://success?state=\(secondState)&result=fresh")))
        let result = try await secondTask.value
        XCTAssertEqual(result, .object(["kind": .string("text"), "value": .string("fresh")]))
    }

    func testCallbackFromTimedOutInvocationCannotSettleTheNextInvocation() async throws {
        let (store, _) = try makeStore(name: "Timed out then fresh", kind: .text)
        var adapter: ShortcutsAdapter!
        var openedURLs: [URL] = []
        let firstOpened = expectation(description: "the timed-out invocation opened")
        let secondOpened = expectation(description: "the fresh invocation opened")
        var secondCompleted = false
        adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in true },
            opener: { url in
                openedURLs.append(url)
                if openedURLs.count == 1 {
                    firstOpened.fulfill()
                } else if openedURLs.count == 2 {
                    secondOpened.fulfill()
                }
                return true
            })

        let invocation = request(name: "Timed out then fresh",
                                 input: .object(["text": .string("hello")]))
        let firstTask = Task { @MainActor in
            try await adapter.perform(invocation, context: context(timeout: 0.1))
        }
        await fulfillment(of: [firstOpened], timeout: 1)
        do {
            _ = try await firstTask.value
            XCTFail("the timed-out invocation completed successfully")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error, .error(
                "timeout", "the Shortcut did not return before the deadline"))
        } catch {
            XCTFail("the timed-out invocation failed with an unexpected error: \(error)")
        }

        let secondTask = Task { @MainActor in
            defer { secondCompleted = true }
            return try await adapter.perform(invocation, context: context(timeout: 1))
        }
        await fulfillment(of: [secondOpened], timeout: 1)
        let firstState = try XCTUnwrap(
            Self.callbackState(in: openedURLs[0], callbackName: "x-success"))
        let secondState = try XCTUnwrap(
            Self.callbackState(in: openedURLs[1], callbackName: "x-success"))

        adapter.handleCallback(try XCTUnwrap(
            URL(string: "legshortcuts://success?state=\(firstState)&result=stale")))
        try await Task.sleep(nanoseconds: 100_000_000)
        XCTAssertFalse(secondCompleted, "a timed-out invocation's callback settled the next one")

        adapter.handleCallback(try XCTUnwrap(
            URL(string: "legshortcuts://success?state=\(secondState)&result=fresh")))
        let result = try await secondTask.value
        XCTAssertEqual(result, .object(["kind": .string("text"), "value": .string("fresh")]))
    }

    func testShortcutURLUsesOnlyThePublicRunEndpointAndCallbacks() throws {
        let url = try XCTUnwrap(ShortcutsAdapter.shortcutURL(
            name: "Morning report",
            input: "{\"format\":\"json\"}",
            callbackState: "callback-state-2"))
        let components = try XCTUnwrap(URLComponents(url: url, resolvingAgainstBaseURL: false))
        let query = Dictionary(uniqueKeysWithValues: (components.queryItems ?? []).map {
            ($0.name, $0.value ?? "")
        })

        XCTAssertEqual(components.scheme, "shortcuts")
        XCTAssertEqual(components.host, "x-callback-url")
        XCTAssertEqual(components.path, "/run-shortcut")
        XCTAssertEqual(query["name"], "Morning report")
        XCTAssertEqual(query["input"], "text")
        XCTAssertEqual(query["text"], "{\"format\":\"json\"}")
        XCTAssertEqual(query["x-success"], "legshortcuts://success?state=callback-state-2")
        XCTAssertEqual(query["x-cancel"], "legshortcuts://cancel?state=callback-state-2")
        XCTAssertEqual(query["x-error"], "legshortcuts://error?state=callback-state-2")
    }

    func testCallbackFailuresMapToStableBridgeFailures() async throws {
        let (store, _) = try makeStore(name: "Missing result", kind: .text)
        var adapter: ShortcutsAdapter!
        adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in true },
            opener: { url in
                guard let state = Self.callbackState(in: url, callbackName: "x-success") else {
                    return false
                }
                Task { @MainActor in
                    adapter.handleCallback(URL(string: "legshortcuts://success?state=\(state)")!)
                }
                return true
            })

        do {
            _ = try await adapter.perform(
                request(name: "Missing result", input: .object(["text": .string("hello")])),
                context: context())
            XCTFail("a missing callback result was accepted")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error.reason, "missing_result")
        }
    }

    // MARK: The file handoff

    func testTheFileInputKindNamesTheFileAndWarnsAboutTheClipboard() async throws {
        let (store, _) = try makeStore(name: "File shortcut", kind: .file)
        let clipboard = FakeClipboard()
        let adapter = ShortcutsAdapter(registry: store, confirmation: { _, _ in true },
                                       clipboard: clipboard)
        let (context, root) = try fileContext()
        defer { try? FileManager.default.removeItem(at: root) }

        let review = try await adapter.preview(fileRequest(), context: context)

        XCTAssertEqual(review["shortcut"]?.stringValue, "File shortcut")
        XCTAssertEqual(review["input"]?.stringValue,
                       "file report.pdf passes through the clipboard and overwrites "
                           + "the current clipboard contents")
        XCTAssertTrue(clipboard.providers.isEmpty, "the preview touched the clipboard")
    }

    func testTheFileInputKindTakesOnlyAManagedCopy() async throws {
        let (store, _) = try makeStore(name: "File shortcut", kind: .file)
        let adapter = ShortcutsAdapter(registry: store, confirmation: { _, _ in true })
        let (context, root) = try fileContext()
        defer { try? FileManager.default.removeItem(at: root) }

        let cases: [BridgeJSON] = [
            .object(["text": .string("hello")]),
            .object(["copy_id": .string(Self.copyID)]),
            .object(["relative_path": .string("\(Self.copyID)/report.pdf")]),
            .object(["copy_id": .string("Not an id"),
                     "relative_path": .string("Not an id/report.pdf")]),
            .object(["copy_id": .string(Self.copyID),
                     "relative_path": .string("\(Self.copyID)/../elsewhere.pdf")]),
        ]
        for input in cases {
            do {
                _ = try await adapter.preview(request(name: "File shortcut", input: input),
                                               context: context)
                XCTFail("a file Shortcut accepted \(input)")
            } catch let error as BridgeFailure {
                XCTAssertEqual(error.reason, "invalid_input")
            }
        }
    }

    func testAMissingManagedCopyIsRefusedBeforeTheConfirmation() async throws {
        let (store, _) = try makeStore(name: "File shortcut", kind: .file)
        var confirmationCalled = false
        let adapter = ShortcutsAdapter(registry: store,
                                       confirmation: { _, _ in
                                           confirmationCalled = true
                                           return true
                                       })
        let (context, root) = try fileContext(copy: false)
        defer { try? FileManager.default.removeItem(at: root) }

        do {
            _ = try await adapter.preview(fileRequest(), context: context)
            XCTFail("a missing managed copy was previewed")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error.reason, "invalid_selection")
        }
        XCTAssertFalse(confirmationCalled)
    }

    func testTheClipboardShortcutURLCarriesTheClipboardAndNoPath() throws {
        let url = try XCTUnwrap(ShortcutsAdapter.clipboardShortcutURL(
            name: "File shortcut",
            callbackState: "callback-state-3"))
        let components = try XCTUnwrap(URLComponents(url: url, resolvingAgainstBaseURL: false))
        let query = Dictionary(uniqueKeysWithValues: (components.queryItems ?? []).map {
            ($0.name, $0.value ?? "")
        })

        XCTAssertEqual(components.scheme, "shortcuts")
        XCTAssertEqual(components.host, "x-callback-url")
        XCTAssertEqual(components.path, "/run-shortcut")
        XCTAssertEqual(query["name"], "File shortcut")
        XCTAssertEqual(query["input"], "clipboard")
        XCTAssertNil(query["text"], "the file input carried a text parameter")
        XCTAssertNil(query["file"], "the file input carried an undocumented parameter")
        XCTAssertEqual(query["x-success"], "legshortcuts://success?state=callback-state-3")
        XCTAssertEqual(query["x-cancel"], "legshortcuts://cancel?state=callback-state-3")
        XCTAssertEqual(query["x-error"], "legshortcuts://error?state=callback-state-3")
    }

    func testTheFileReachesTheClipboardAsOneLocalItem() async throws {
        let clipboard = FakeClipboard()
        let loaded = LoadedData()
        let (adapter, context, root) = try fileAdapter(clipboard: clipboard, onOpen: {
            await loaded.read(from: clipboard.writtenProviders.first)
        })
        defer { try? FileManager.default.removeItem(at: root) }

        _ = try await adapter.perform(fileRequest(), context: context)

        XCTAssertEqual(clipboard.writtenProviders.count, 1)
        let provider = try XCTUnwrap(clipboard.writtenProviders.first)
        let expected = try XCTUnwrap(UTType(filenameExtension: "pdf")?.identifier)
        XCTAssertEqual(provider.registeredTypeIdentifiers, [expected])
        XCTAssertFalse(provider.registeredTypeIdentifiers.contains("public.file-url"),
                       "the item carried a path of the host")
        XCTAssertEqual(provider.suggestedName, "report.pdf")
        XCTAssertTrue(clipboard.localOnly)
        XCTAssertEqual(clipboard.expirationDate, context.deadline)
        XCTAssertEqual(loaded.data, Data("a file for the Shortcut".utf8),
                       "the item did not carry the bytes of the file")
        XCTAssertFalse(FileManager.default.fileExists(atPath: context.paths.staging.path),
                       "the copy of the file stayed on the disk")
    }

    func testTheClipboardItemGoesWhenTheShortcutAnswers() async throws {
        let clipboard = FakeClipboard()
        let (adapter, context, root) = try fileAdapter(clipboard: clipboard)
        defer { try? FileManager.default.removeItem(at: root) }

        _ = try await adapter.perform(fileRequest(), context: context)

        XCTAssertEqual(clipboard.clearCount, 1)
        XCTAssertTrue(clipboard.providers.isEmpty)
    }

    func testTheClipboardItemGoesWhenTheRunIsCancelled() async throws {
        let clipboard = FakeClipboard()
        let opened = RunSignal()
        let (adapter, context, root) = try fileAdapter(clipboard: clipboard, answers: false,
                                                      onOpen: { opened.opened = true })
        defer { try? FileManager.default.removeItem(at: root) }

        let task = Task { @MainActor in
            try await adapter.perform(fileRequest(), context: context)
        }
        // The run waits for the answer of the Shortcut when it is cancelled.
        while !opened.opened { await Task.yield() }
        task.cancel()

        do {
            _ = try await task.value
            XCTFail("the cancelled run completed")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error, .cancelled)
        }
        XCTAssertEqual(clipboard.clearCount, 1)
    }

    func testTheClipboardItemGoesWhenTheRunIsCancelledWhileTheClipboardSettles() async throws {
        let clipboard = FakeClipboard()
        // The clipboard settles late, as the clipboard of the device does.
        clipboard.settleDelay = 0.2
        let opened = RunSignal()
        let (adapter, context, root) = try fileAdapter(clipboard: clipboard, answers: false,
                                                      onOpen: { opened.opened = true })
        defer { try? FileManager.default.removeItem(at: root) }

        let task = Task { @MainActor in
            try await adapter.perform(fileRequest(), context: context)
        }
        while clipboard.providers.isEmpty { await Task.yield() }
        task.cancel()

        do {
            _ = try await task.value
            XCTFail("the cancelled run completed")
        } catch let error as BridgeFailure {
            // The wait for the clipboard does not end early on a
            // cancellation, so the run knows what the clipboard holds.
            XCTAssertEqual(error, .cancelled)
        }
        XCTAssertEqual(clipboard.clearCount, 1)
        XCTAssertFalse(opened.opened, "the cancelled run opened the Shortcut")
    }

    func testTheClipboardItemGoesWhenTheRunTimesOut() async throws {
        let clipboard = FakeClipboard()
        let (adapter, context, root) = try fileAdapter(clipboard: clipboard, answers: false,
                                                      timeout: 1)
        defer { try? FileManager.default.removeItem(at: root) }

        do {
            _ = try await adapter.perform(fileRequest(), context: context)
            XCTFail("a run without a callback was accepted")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error.reason, "timeout")
        }
        XCTAssertEqual(clipboard.clearCount, 1)
    }

    func testTheClipboardItemGoesWhenTheSessionIsTornDown() async throws {
        let clipboard = FakeClipboard()
        let opened = RunSignal()
        let (adapter, context, root) = try fileAdapter(clipboard: clipboard, answers: false,
                                                      onOpen: { opened.opened = true })
        defer { try? FileManager.default.removeItem(at: root) }

        let task = Task { @MainActor in
            try await adapter.perform(fileRequest(), context: context)
        }
        // The run waits for its answer only after the Shortcut was opened, so
        // the teardown finds the run of the guest.
        while !opened.opened { await Task.yield() }
        adapter.cancelAll()

        do {
            _ = try await task.value
            XCTFail("the torn-down run completed")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error, .cancelled)
        }
        XCTAssertEqual(clipboard.clearCount, 1)
    }

    func testTheClipboardItemGoesWhenTheShortcutsAppIsNotAvailable() async throws {
        let clipboard = FakeClipboard()
        let (store, _) = try makeStore(name: "File shortcut", kind: .file)
        let adapter = ShortcutsAdapter(registry: store, confirmation: { _, _ in true },
                                       opener: { _ in false }, clipboard: clipboard)
        let (context, root) = try fileContext()
        defer { try? FileManager.default.removeItem(at: root) }

        do {
            _ = try await adapter.perform(fileRequest(), context: context)
            XCTFail("an unavailable Shortcuts app was accepted")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error.reason, "shortcuts_unavailable")
        }
        XCTAssertEqual(clipboard.clearCount, 1)
    }

    func testAnotherAppsWriteKeepsTheClipboard() async throws {
        let clipboard = FakeClipboard()
        let (store, _) = try makeStore(name: "File shortcut", kind: .file)
        let (context, root) = try fileContext()
        defer { try? FileManager.default.removeItem(at: root) }
        var adapter: ShortcutsAdapter!
        adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in true },
            opener: { url in
                guard let state = Self.callbackState(in: url, callbackName: "x-success"),
                      let callback = URL(string: "legshortcuts://success?state=\(state)&result=done") else {
                    return false
                }
                // Another app writes to the clipboard while the run waits.
                clipboard.anotherAppWrites()
                Task { @MainActor in adapter.handleCallback(callback) }
                return true
            },
            clipboard: clipboard)

        _ = try await adapter.perform(fileRequest(), context: context)

        XCTAssertEqual(clipboard.clearCount, 0, "the clipboard of another app was cleared")
    }

    func testTheRefusalLeavesTheClipboardAlone() async throws {
        let clipboard = FakeClipboard()
        let (store, _) = try makeStore(name: "File shortcut", kind: .file)
        let adapter = ShortcutsAdapter(registry: store, confirmation: { _, _ in false },
                                       clipboard: clipboard)
        let (context, root) = try fileContext()
        defer { try? FileManager.default.removeItem(at: root) }

        do {
            _ = try await adapter.preview(fileRequest(), context: context)
            XCTFail("the refused Shortcut was previewed")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error.reason, "user_refused")
        }
        XCTAssertTrue(clipboard.providers.isEmpty)
        XCTAssertEqual(clipboard.clearCount, 0)
    }

    func testAClipboardThatDoesNotTakeTheItemIsAPasteboardFailure() async throws {
        let clipboard = FakeClipboard()
        clipboard.accepts = false
        let (adapter, context, root) = try fileAdapter(clipboard: clipboard)
        defer { try? FileManager.default.removeItem(at: root) }

        do {
            _ = try await adapter.perform(fileRequest(), context: context)
            XCTFail("a clipboard that took no item was accepted")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error.reason, "pasteboard_failed")
        }
        XCTAssertEqual(clipboard.clearCount, 0)
    }

    /// A run of another kind that ends while the file run waits must not take
    /// the item of the file run.
    func testATextRunDoesNotTakeTheItemOfAFileRun() async throws {
        let clipboard = FakeClipboard()
        let opened = RunSignal()
        let (adapter, context, root) = try fileAdapter(clipboard: clipboard, answers: false,
                                                      onOpen: { opened.opened = true })
        defer { try? FileManager.default.removeItem(at: root) }

        let task = Task { @MainActor in
            try await adapter.perform(fileRequest(), context: context)
        }
        while !opened.opened { await Task.yield() }

        // The text run ends while the file run waits for its answer.
        _ = try await adapter.perform(
            request(name: "Text shortcut", input: .object(["text": .string("hello")])),
            context: self.context())

        XCTAssertEqual(clipboard.clearCount, 0, "the text run took the item of the file run")
        XCTAssertTrue(FileManager.default.fileExists(atPath: context.paths.staging.path),
                      "the text run deleted the copy of the file run")

        task.cancel()
        _ = try? await task.value
        XCTAssertEqual(clipboard.clearCount, 1, "the file run did not take its own item")
    }

    /// A copy that fails leaves nothing on the disk.
    func testACopyThatFailsLeavesNoStagingDirectory() async throws {
        let clipboard = FakeClipboard()
        let (store, _) = try makeStore(name: "File shortcut", kind: .file)
        let adapter = ShortcutsAdapter(registry: store, confirmation: { _, _ in true },
                                       clipboard: clipboard)
        let (context, root) = try fileContext()
        defer { try? FileManager.default.removeItem(at: root) }
        // The deadline of the operation has passed: the copy stops before it
        // reads the file, after it made the staging directory.
        let expired = BridgeOperationContext(generation: context.generation,
                                              operationID: context.operationID,
                                              deadline: Date().addingTimeInterval(-1),
                                              paths: context.paths)

        do {
            _ = try await adapter.perform(fileRequest(), context: expired)
            XCTFail("a copy with a deadline that passed was accepted")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error.reason, "timeout")
        }
        XCTAssertFalse(FileManager.default.fileExists(atPath: context.paths.staging.path),
                       "the failed copy stayed on the disk")
        XCTAssertEqual(clipboard.clearCount, 0)
    }

    // MARK: Helpers

    private let defaultsSuite = "LegHost.ShortcutTests.\(UUID().uuidString)"

    private func suiteDefaults() throws -> UserDefaults {
        try XCTUnwrap(UserDefaults(suiteName: defaultsSuite))
    }

    private func makeStore(name: String = "Shortcut", kind: ShortcutInputKind = .json)
        throws -> (ShortcutRegistrationStore, UserDefaults) {
        let defaults = try suiteDefaults()
        defaults.removePersistentDomain(forName: defaultsSuite)
        let store = ShortcutRegistrationStore(defaults: defaults)
        try store.save(name: name, inputKind: kind)
        return (store, defaults)
    }

    /// Runs a Shortcut that answers with the given error callback items and
    /// returns the failure the guest saw, or `nil` when the run did not fail.
    private func failureFromErrorCallback(
        _ items: [URLQueryItem],
        name: String = "Error callback"
    ) async throws -> BridgeFailure? {
        let (store, _) = try makeStore(name: name, kind: .text)
        var adapter: ShortcutsAdapter!
        adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in true },
            opener: { url in
                guard let state = Self.callbackState(in: url, callbackName: "x-error"),
                      var components = URLComponents(string: "legshortcuts://error") else {
                    return false
                }
                components.queryItems = [URLQueryItem(name: "state", value: state)] + items
                guard let callback = components.url else { return false }
                Task { @MainActor in
                    adapter.handleCallback(callback)
                }
                return true
            })

        do {
            _ = try await adapter.perform(
                request(name: name, input: .object(["text": .string("hello")])),
                context: context())
            return nil
        } catch let error as BridgeFailure {
            return error
        }
    }

    private func request(name: String, input: BridgeJSON) -> BridgeCapabilityRequest {
        .shortcutsInvoke(ShortcutsInvokeInput(name: name, input: input))
    }

    private func context(timeout: TimeInterval = 5) -> BridgeOperationContext {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("shortcut-test-\(UUID().uuidString)", isDirectory: true)
        return BridgeOperationContext(
            generation: "test-generation",
            operationID: "test-operation",
            deadline: Date().addingTimeInterval(timeout),
            paths: BridgeOperationPaths(staging: root, managedRoot: root))
    }

    /// The id of the managed copy the file tests use.
    private static let copyID = "0123456789abcdef0123456789abcdef"

    /// A context with a managed copy of `report.pdf` in it.
    private func fileContext(copy: Bool = true, timeout: TimeInterval = 5)
        throws -> (BridgeOperationContext, URL) {
        let root = FileManager.default.temporaryDirectory
            .appendingPathComponent("shortcut-file-test-\(UUID().uuidString)", isDirectory: true)
        let managedRoot = root.appendingPathComponent("managed", isDirectory: true)
        let staging = root.appendingPathComponent("staging", isDirectory: true)
        if copy {
            let copyDirectory = managedRoot.appendingPathComponent(Self.copyID, isDirectory: true)
            try FileManager.default.createDirectory(at: copyDirectory,
                                                    withIntermediateDirectories: true)
            try Data("a file for the Shortcut".utf8)
                .write(to: copyDirectory.appendingPathComponent("report.pdf"))
        }
        let context = BridgeOperationContext(
            generation: "test-generation",
            operationID: "test-operation",
            deadline: Date().addingTimeInterval(timeout),
            paths: BridgeOperationPaths(staging: staging, managedRoot: managedRoot))
        return (context, root)
    }

    /// An adapter for a file Shortcut, its context, and the root of its
    /// managed copy.
    ///
    /// The opener answers the run at once when `answers` is set; otherwise
    /// the run waits for a callback that never comes. `onOpen` runs in the
    /// opener, so the test can read what the Shortcut would read.
    private func fileAdapter(clipboard: FakeClipboard, answers: Bool = true,
                             timeout: TimeInterval = 5,
                             onOpen: (() async -> Void)? = nil)
        throws -> (ShortcutsAdapter, BridgeOperationContext, URL) {
        let (store, _) = try makeStore(name: "File shortcut", kind: .file)
        try store.save(name: "Text shortcut", inputKind: .text)
        let (context, root) = try fileContext(timeout: timeout)
        var adapter: ShortcutsAdapter!
        adapter = ShortcutsAdapter(
            registry: store,
            confirmation: { _, _ in true },
            opener: { url in
                await onOpen?()
                // A run that does not read the clipboard is answered at
                // once; the file run waits for its callback when `answers` is
                // not set.
                let readsClipboard = URLComponents(url: url, resolvingAgainstBaseURL: false)?
                    .queryItems?.first(where: { $0.name == "input" })?.value == "clipboard"
                guard answers || !readsClipboard else { return true }
                guard let state = Self.callbackState(in: url, callbackName: "x-success"),
                      let callback = URL(string: "legshortcuts://success?state=\(state)&result=done") else {
                    return false
                }
                Task { @MainActor in adapter.handleCallback(callback) }
                return true
            },
            clipboard: clipboard)
        return (adapter, context, root)
    }

    /// The request of a file Shortcut: the copy id and the path of the
    /// managed copy.
    private func fileRequest(copyID: String = ShortcutTests.copyID,
                              name: String = "report.pdf") -> BridgeCapabilityRequest {
        request(name: "File shortcut",
                input: .object(["copy_id": .string(copyID),
                                "relative_path": .string("\(copyID)/\(name)")]))
    }

    private static func callbackState(in url: URL, callbackName: String) -> String? {
        guard let callbackString = URLComponents(url: url,
                                                 resolvingAgainstBaseURL: false)?
            .queryItems?.first(where: { $0.name == callbackName })?.value,
              let callbackURL = URL(string: callbackString) else { return nil }
        return URLComponents(url: callbackURL, resolvingAgainstBaseURL: false)?
            .queryItems?.first(where: { $0.name == "state" })?.value
    }
}

/// A clipboard of the test.
///
/// It counts its change at the end of the event loop, as the clipboard of the
/// device does, so a count read in the turn of the write is the count before
/// it. It can take the write of another app.
final class FakeClipboard: ShortcutClipboard, @unchecked Sendable {
    /// How many times the clipboard changed.
    private(set) var changeCount = 0
    /// The item the clipboard holds now.
    private(set) var providers: [NSItemProvider] = []
    /// The item of the last write, even after the clipboard was emptied.
    private(set) var writtenProviders: [NSItemProvider] = []
    /// Whether the last write was local only.
    private(set) var localOnly = false
    /// When the item of the last write expires.
    private(set) var expirationDate: Date?
    /// How many times the clipboard was emptied.
    private(set) var clearCount = 0
    /// Whether the clipboard takes the item at all.
    var accepts = true
    /// How long the clipboard takes to count its change.
    var settleDelay: TimeInterval = 0

    func setItemProviders(_ providers: [NSItemProvider], localOnly: Bool, expirationDate: Date?) {
        self.providers = providers
        self.writtenProviders = providers
        self.localOnly = localOnly
        self.expirationDate = expirationDate
        guard accepts else { return }
        DispatchQueue.main.asyncAfter(deadline: .now() + settleDelay) { [self] in
            changeCount += 1
        }
    }

    func clearItems() {
        providers = []
        clearCount += 1
        changeCount += 1
    }

    /// The write of another app.
    func anotherAppWrites() {
        providers = []
        changeCount += 1
    }
}

/// A flag the test waits on: the run has opened the Shortcut and waits for
/// its answer.
final class RunSignal: @unchecked Sendable {
    var opened = false
}

/// The bytes the Shortcut reads from the item of the clipboard.
final class LoadedData: @unchecked Sendable {
    private(set) var data: Data?

    /// Reads the data of the item, the way the Shortcuts app reads it.
    func read(from provider: NSItemProvider?) async {
        guard let provider, let type = provider.registeredTypeIdentifiers.first else { return }
        data = await withCheckedContinuation { continuation in
            provider.loadDataRepresentation(forTypeIdentifier: type) { data, _ in
                continuation.resume(returning: data)
            }
        }
    }
}
