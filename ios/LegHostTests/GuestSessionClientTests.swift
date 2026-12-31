import XCTest
@testable import LegHost

#if DEBUG
/// The session client against the `leg-web` of the pinned guest and the
/// loopback fixture provider.
///
/// `run-lifecycle-tests.sh --session-client` runs this class in a process of
/// its own: the guest it boots stays in the process, and the kernel tests
/// need a process without one.
@MainActor
final class GuestSessionClientTests: XCTestCase {
    private var host: GuestHostController!
    private var client: GuestSessionClient { host.sessionClient }

    override func setUp() async throws {
        // The app that hosts the tests has a host of its own. It starts a
        // guest when the simulator holds a saved provider, and one process
        // runs one guest.
        XCTAssertThrowsError(try ProviderConfigurationStore.load(providerOverride: nil, hasNoProvider: false),
                             "use a simulator without a saved provider")
    }

    override func tearDown() async throws {
        guard let host else { return }
        host.handleBackground()
        try await waitUntil("the session did not stop", timeout: 60) { host.phase != .running }
        XCTAssertEqual(host.state.guestTasks, 0)
        self.host = nil
    }

    // MARK: - Tests

    func testLargeImageUpload() async throws {
        try await startHost(.chat)
        let session = try await client.create(name: nil, cwd: "/root")
        var bytes = FixtureImageAttachmentSources.png
        bytes.append(Data(count: ImageAttachmentLimits.shared.maxBytesPerImage - bytes.count))
        let id = try await client.upload(bytes, mediaType: "image/png", to: session.id)
        XCTAssertFalse(id.isEmpty)
    }

    func testATurnRunsThroughTheClient() async throws {
        try await startHost(.success)
        let session = try await client.create(name: "client", cwd: "/root")
        try await client.select(session.id)
        let before = try await client.snapshot(of: session.id)
        let receipt = try await client.submit("Run the fixture", requestID: try XCTUnwrap(before.nextRequestId),
                                              to: session.id)

        let events = try await events(of: session.id, after: before.cursor) { $0.kind == "outcome" }
        XCTAssertEqual(events.map(\.cursor), events.map(\.cursor).sorted())
        XCTAssertTrue(events.allSatisfy { $0.turnId == receipt.turnId })
        let text = events.filter { $0.data["event"]?.stringValue == "text_delta" }
            .compactMap { $0.data["text"]?.stringValue }.joined()
        XCTAssertTrue(text.contains("IOS_FIXTURE_FINAL_RESPONSE"), text)

        let after = try await client.snapshot(of: session.id)
        XCTAssertEqual(after.lastSubmission?.turnId, receipt.turnId)
        XCTAssertEqual(after.lastSubmission?.status, .succeeded)
        XCTAssertNil(after.active)
        let turn = try XCTUnwrap(after.session.turns.last)
        XCTAssertEqual(turn.prompt, "Run the fixture")
        XCTAssertEqual(turn.outcome, .succeeded)
        XCTAssertTrue(turn.reply?.contains("IOS_FIXTURE_FINAL_RESPONSE") == true, turn.reply ?? "no reply")

        do {
            _ = try await client.snapshot(of: "sess-that-is-not-there")
            XCTFail("a session that does not exist has a snapshot")
        } catch {
            XCTAssertEqual(error as? GuestSessionError, .api(status: 404, code: "session_not_found"))
        }
    }

    func testARunningTurnIsStoppedThroughTheClient() async throws {
        try await startHost(.delayed)
        let session = try await client.create(cwd: "/root")
        let before = try await client.snapshot(of: session.id)
        try await client.submit("Wait for the fixture", requestID: try XCTUnwrap(before.nextRequestId),
                                to: session.id)
        try await waitUntil("the provider got no request") { self.host.state.requests == 1 }

        let isStopping = try await client.stop(session.id)
        XCTAssertTrue(isStopping)
        _ = try await events(of: session.id, after: before.cursor) { $0.kind == "outcome" }
        let after = try await client.snapshot(of: session.id)
        XCTAssertEqual(after.lastSubmission?.status, .stopped)
        XCTAssertNil(after.active)
        let stopsAgain = try await client.stop(session.id)
        XCTAssertFalse(stopsAgain)
    }

    func testTheClientFindsTheSessionAgainAfterTheBackground() async throws {
        try await startHost(.success)
        let client = self.client
        let draft = try await client.create(cwd: "/root")
        let before = try await client.snapshot(of: draft.id)
        try await client.submit("Keep this", requestID: try XCTUnwrap(before.nextRequestId), to: draft.id)
        let events = try await events(of: draft.id, after: before.cursor) { $0.kind == "outcome" }
        let session = try await client.snapshot(of: draft.id).session
        let stream = client.events(of: session.id, after: try XCTUnwrap(events.last).cursor)
        let oldEndpoint = try await host.sessionService.endpoint()

        host.handleBackground()
        try await waitUntil("the session was not interrupted") { self.host.phase == .interrupted }
        await assertFails(with: .notRunning) { _ = try await client.sessions() }
        await assertFails(with: .notRunning) { for try await _ in stream {} }

        host.handleForeground()
        host.retry()
        try await waitUntilRunning()
        let newEndpoint = try await host.sessionService.endpoint()
        XCTAssertNotEqual(oldEndpoint.token, newEndpoint.token)
        let listed = try await client.sessions()
        XCTAssertEqual(listed.first { $0.id == session.id }?.turns, session.turns)
    }

    func testTheTokenIsRequiredAndStaysInMemory() async throws {
        try await startHost(.success)
        let endpoint = try await host.sessionService.endpoint()
        _ = try await client.sessions()

        let url = try XCTUnwrap(URL(string: endpoint.origin + "/api/sessions"))
        let (_, response) = try await URLSession(configuration: .ephemeral).data(from: url)
        XCTAssertEqual((response as? HTTPURLResponse)?.statusCode, 401)

        let wrong = GuestSessionService()
        let output = Pipe()
        try output.fileHandleForWriting.write(contentsOf: Data(
            "Open this one-time launch URL: \(endpoint.origin)/#wrong\n".utf8))
        let descriptor = dup(output.fileHandleForReading.fileDescriptor)
        wrong.start { _ in (0, descriptor) }
        await assertFails(with: .unauthorized) {
            _ = try await GuestSessionClient(service: wrong).sessions()
        }
        await wrong.stop()

        XCTAssertGreaterThan(guest_runtime_count_arguments("--no-open"), 0)
        XCTAssertEqual(guest_runtime_count_arguments(endpoint.token), 0)
        XCTAssertFalse(ProcessInfo.processInfo.arguments.contains { $0.contains(endpoint.token) })

        let token = Data(endpoint.token.utf8)
        let files = try XCTUnwrap(FileManager.default.enumerator(
            at: URL(fileURLWithPath: NSHomeDirectory()), includingPropertiesForKeys: [.isRegularFileKey]))
        var count = 0
        while let file = files.nextObject() as? URL {
            // A guest that runs may remove a file at any time.
            guard (try? file.resourceValues(forKeys: [.isRegularFileKey]))?.isRegularFile == true,
                  let data = try? Data(contentsOf: file, options: .alwaysMapped) else { continue }
            count += 1
            XCTAssertNil(data.range(of: token), "\(file.lastPathComponent) holds the token")
        }
        XCTAssertGreaterThan(count, 100)
    }

    func testTheTerminalWorksWhenTheServiceDoesNotStart() async throws {
        try await startHost(.success, webProgram: HostLaunchOptions.missingProgram)
        // -2 is the guest's ENOENT.
        await assertFails(with: .startFailed(-2)) { _ = try await self.client.sessions() }
        try await assertTheTerminalAnswers()
    }

    func testTheTerminalWorksAfterTheServiceExits() async throws {
        try await startHost(.success)
        _ = try await client.sessions()
        XCTAssertTrue(guest_runtime_kill_service())
        try await waitUntil("the exit was not reported", timeout: 10) {
            self.host.sessionService.failure != nil
        }
        // 9 is the wait status of a program that SIGKILL ended.
        await assertFails(with: .exited(9)) { _ = try await self.client.sessions() }
        try await assertTheTerminalAnswers()
    }

    // MARK: - Helpers

    private func startHost(_ scenario: LoopbackFixture.Scenario,
                           webProgram: String = HostLaunchOptions.webProgram) async throws {
        var options = HostLaunchOptions()
        options.provider = .anthropic
        options.fixtureScenario = scenario
        options.fixtureReset = true
        options.webProgram = webProgram
        host = GuestHostController(launchOptions: options)
        host.start()
        try await waitUntilRunning()
    }

    private func waitUntilRunning() async throws {
        // The first start of a simulator imports the guest root.
        try await waitUntil("the guest does not run", timeout: 180) {
            if case .failed(let message) = self.host.phase { throw GuestHostError(message: message) }
            return self.host.phase == .running
        }
    }

    /// The events after `cursor` up to the first one that `isLast` accepts.
    private func events(of id: String, after cursor: UInt64,
                        isLast: @escaping (GuestSessionEvent) -> Bool) async throws -> [GuestSessionEvent] {
        let stream = client.events(of: id, after: cursor)
        let reader = Task {
            var events: [GuestSessionEvent] = []
            for try await update in stream {
                guard case .event(let event) = update else { continue }
                events.append(event)
                if isLast(event) { return events }
            }
            throw CancellationError()
        }
        let limit = Task {
            try await Task.sleep(nanoseconds: 60_000_000_000)
            reader.cancel()
        }
        defer { limit.cancel() }
        return try await reader.value
    }

    /// Checks that `operation` throws `expected` within 10 seconds.
    private func assertFails(with expected: GuestSessionError, line: UInt = #line,
                             _ operation: () async throws -> Void) async {
        let start = Date()
        do {
            try await operation()
            XCTFail("the call did not fail", line: line)
        } catch {
            XCTAssertEqual(error as? GuestSessionError, expected, "\(error)", line: line)
        }
        XCTAssertLessThan(Date().timeIntervalSince(start), 10, line: line)
    }

    /// Opens the composer of `leg-tui`, types a word and waits until the
    /// terminal shows it.
    private func assertTheTerminalAnswers() async throws {
        let transcript = try GuestHostController.testArtifactsDirectory()
            .appendingPathComponent("terminal-transcript.log")
        // The guest moves the cursor instead of writing spaces, so the text
        // is compared without them.
        func shows(_ text: String) throws -> Bool {
            String(decoding: try Data(contentsOf: transcript), as: UTF8.self)
                .replacingOccurrences(of: "\u{1b}\\[[0-9;?]*[A-Za-z]|\\s", with: "", options: .regularExpression)
                .contains(text)
        }
        // The first screen is the workspace notice, the session list or the
        // composer. Enter goes on from the first two.
        var isEntered = false
        try await waitUntil("the composer did not open") {
            if try shows("Composer(Entersend)") { return true }
            if !isEntered, try shows("Entertoacknowledge") || shows("Sessions") {
                isEntered = true
                host.sendInput("\n")
            }
            return false
        }
        // The first letter changes the help line, which splits it from the rest.
        host.sendInput("xanswers")
        try await waitUntil("the terminal did not answer") { try shows("answers") }
        XCTAssertEqual(host.phase, .running)
    }

    private func waitUntil(_ message: String, timeout: TimeInterval = 30,
                           _ condition: () throws -> Bool) async throws {
        let end = Date().addingTimeInterval(timeout)
        while try !condition() {
            guard Date() < end else { throw GuestHostError(message: message) }
            try await Task.sleep(nanoseconds: 50_000_000)
        }
    }
}
#endif
