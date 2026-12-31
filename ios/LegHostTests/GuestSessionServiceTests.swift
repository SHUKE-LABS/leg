import XCTest
@testable import LegHost

/// The session service and the stream parser without a guest: the program is
/// a pipe the test writes to.
@MainActor
final class GuestSessionServiceTests: XCTestCase {
    private static let token = "0123456789abcdef"
    private static let launchText = "Leg Web is listening on http://127.0.0.1:4321\n"
        + "Open this one-time launch URL: http://127.0.0.1:4321/#\(token)\n"

    private let service = GuestSessionService()
    private var program: Pipe!
    private var exit: ((Int) -> Void)?

    override func tearDown() async throws {
        await service.stop()
    }

    /// Starts a program that wrote `text`.
    private func start(_ text: String, timeout: TimeInterval = 10) async throws {
        let program = Pipe()
        self.program = program
        try program.fileHandleForWriting.write(contentsOf: Data(text.utf8))
        let output = dup(program.fileHandleForReading.fileDescriptor)
        let started = expectation(description: "the program started")
        service.start(timeout: timeout) { exited in
            DispatchQueue.main.async {
                self.exit = exited
                started.fulfill()
            }
            return (0, output)
        }
        await fulfillment(of: [started], timeout: 5)
    }

    private func failure() async -> GuestSessionError? {
        do {
            _ = try await service.endpoint()
            return nil
        } catch {
            return error as? GuestSessionError
        }
    }

    func testTheAddressIsReadFromTheOutput() async throws {
        // The stop of a guest writes NUL bytes into its pipes.
        try await start("\0\0" + Self.launchText)
        let endpoint = try await service.endpoint()
        XCTAssertEqual(endpoint.port, 4321)
        XCTAssertEqual(endpoint.token, Self.token)
        XCTAssertFalse("\(endpoint) \(String(reflecting: endpoint))".contains(Self.token))
        XCTAssertNil(service.failure)
    }

    func testTheOutputIsDrainedAfterTheAddress() async throws {
        try await start(Self.launchText)
        _ = try await service.endpoint()
        let program = try XCTUnwrap(program)
        let written = expectation(description: "the output was drained")
        DispatchQueue.global().async {
            try? program.fileHandleForWriting.write(contentsOf: Data(count: 1 << 20))
            written.fulfill()
        }
        await fulfillment(of: [written], timeout: 5)
    }

    func testAFailedStartIsReported() async {
        service.start { _ in (-2, -1) }
        let error = await failure()
        XCTAssertEqual(error, .startFailed(-2))
    }

    func testAnExitIsReportedBeforeAndAfterTheAddress() async throws {
        try await start("leg-web: no\n")
        exit?(256)
        var error = await failure()
        XCTAssertEqual(error, .exited(256))

        try await start(Self.launchText)
        _ = try await service.endpoint()
        let exited = try XCTUnwrap(exit)
        exited(9)
        while service.failure == nil { await Task.yield() }
        error = await failure()
        XCTAssertEqual(error, .exited(9))
    }

    func testALateAddressStillCounts() async throws {
        try await start("", timeout: 0.2)
        let error = await failure()
        XCTAssertEqual(error, .startTimedOut)
        try program.fileHandleForWriting.write(contentsOf: Data(Self.launchText.utf8))
        while service.failure != nil { await Task.yield() }
        let endpoint = try await service.endpoint()
        XCTAssertEqual(endpoint.port, 4321)
    }

    func testAStoppedServiceIgnoresTheProgramItHad() async throws {
        try await start(Self.launchText)
        _ = try await service.endpoint()
        await service.stop()
        exit?(0)
        await Task.yield()
        let error = await failure()
        XCTAssertEqual(error, .notRunning)
    }

    func testTheParserSplitsAStreamIntoEvents() {
        let text = ": keep-alive\n\nevent: update\ndata: {\"a\":\ndata: 1}\nid: 7\n\n"
            + "data:é\r\n\r\nevent: reset\n\ndata: cut"
        var parser = ServerSentEventParser()
        XCTAssertEqual(Data(text.utf8).compactMap { parser.consume($0) }, [
            ServerSentEvent(name: "update", data: "{\"a\":\n1}"),
            ServerSentEvent(name: "message", data: "é"),
        ])
    }
}
