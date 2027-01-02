import Darwin
import UIKit
import XCTest
@testable import LegHost

/// The host side of the capability bridge.
///
/// The listener runs for real, on a real Darwin socket; the test is the
/// guest. The endpoint registrar and the adapters are fixtures, so the test
/// sees every mapping and every piece of native work the listener starts.
final class BridgeListenerTests: XCTestCase {
    // MARK: Fixtures

    /// Records the mappings the listener asks for.
    private final class FakeRegistrar: BridgeEndpointRegistrar {
        var status: Int32 = 0
        private(set) var events: [String] = []

        func register(generation: UInt64, path: String) -> Int32 {
            events.append("register \(generation)")
            return status
        }

        func unregister(generation: UInt64) {
            events.append("unregister \(generation)")
        }
    }

    /// An adapter that counts its work and answers what the test says.
    private final class FixtureAdapter: BridgeCapabilityAdapter, @unchecked Sendable {
        private let lock = NSLock()
        private var _reviewed: [BridgeCapabilityRequest] = []
        private var _performed: [BridgeCapabilityRequest] = []
        private var _cancelled = 0
        private var _deadline: Date?
        var reviewResult: () async throws -> BridgeReview = { BridgeReview(title: "Copy?", message: "one video") }
        var performResult: () async throws -> BridgeJSON = { .object(["done": .bool(true)]) }
        /// The managed copy a perform commits and gives the guest.
        var publishedCopy: String?

        /// The requests the adapter was given, in order.
        var reviewed: [BridgeCapabilityRequest] { lock.withLock { _reviewed } }
        var performed: [BridgeCapabilityRequest] { lock.withLock { _performed } }
        var reviews: Int { reviewed.count }
        var performs: Int { performed.count }
        var cancelled: Int { lock.withLock { _cancelled } }
        /// The deadline of the last operation the adapter was given.
        var deadline: Date? { lock.withLock { _deadline } }

        func review(_ request: BridgeCapabilityRequest, context: BridgeOperationContext) async throws -> BridgeReview {
            lock.withLock { _reviewed.append(request) }
            return try await reviewResult()
        }

        func perform(_ request: BridgeCapabilityRequest, context: BridgeOperationContext) async throws -> BridgeJSON {
            lock.withLock {
                _performed.append(request)
                _deadline = context.deadline
            }
            do {
                if let publishedCopy { try context.publishManagedCopy(publishedCopy) }
                return try await performResult()
            } catch is CancellationError {
                lock.withLock { _cancelled += 1 }
                throw CancellationError()
            }
        }
    }

    /// The user of the test, who answers what the listener asks.
    private final class FixtureUser: @unchecked Sendable {
        private let lock = NSLock()
        private var _questions: [BridgeQuestion] = []
        private var _closed = 0
        var answer: () async throws -> Bool = { true }

        var questions: [BridgeQuestion] { lock.withLock { _questions } }
        /// How many questions the listener closed before the answer.
        var closed: Int { lock.withLock { _closed } }

        func ask(_ question: BridgeQuestion) async throws -> Bool {
            lock.withLock { _questions.append(question) }
            do {
                return try await answer()
            } catch is CancellationError {
                lock.withLock { _closed += 1 }
                throw BridgeFailure.cancelled
            }
        }
    }

    /// A gate an adapter that ignores cancellation waits at.
    private final class Gate: @unchecked Sendable {
        private let lock = NSLock()
        private var opened = false
        var isOpen: Bool { lock.withLock { opened } }
        func open() { lock.withLock { opened = true } }
    }

    /// Work that runs until it is cancelled.
    private static func forever<Value>() async throws -> Value {
        while true {
            try await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    private var root: URL!
    private var registrar: FakeRegistrar!
    private var adapter: FixtureAdapter!
    private var user: FixtureUser!
    private var listener: BridgeListener!
    /// The guest paths the listener gave the guest, and whether it can.
    private let adoptions = Adoptions()

    private final class Adoptions: @unchecked Sendable {
        private let lock = NSLock()
        private var _paths: [String] = []
        var succeeds = true
        var paths: [String] { lock.withLock { _paths } }

        func adopt(_ path: String) -> Bool {
            lock.withLock {
                _paths.append(path)
                return succeeds
            }
        }
    }

    override func setUpWithError() throws {
        root = FileManager.default.temporaryDirectory.appendingPathComponent("bridge-\(UUID().uuidString)")
        try FileManager.default.createDirectory(at: root, withIntermediateDirectories: true)
        registrar = FakeRegistrar()
        adapter = FixtureAdapter()
        user = FixtureUser()
        listener = makeListener(generation: 7)
        try listener.start()
    }

    override func tearDownWithError() throws {
        listener?.beginShutdown()
        listener?.finishShutdown()
        listener = nil
        try? FileManager.default.removeItem(at: root)
    }

    private func makeListener(generation: UInt64,
                              socketParent: URL = BridgeListener.defaultSocketParent) -> BridgeListener {
        let adapters: [String: BridgeCapabilityAdapter] = Dictionary(
            uniqueKeysWithValues: BridgeCapabilityRequest.capabilities.map { ($0, adapter as BridgeCapabilityAdapter) })
        return BridgeListener(generation: generation, adapters: adapters, registrar: registrar,
                              socketParent: socketParent,
                              stagingRoot: root.appendingPathComponent("staging"),
                              managedRoot: root.appendingPathComponent("managed"),
                              guestAdopter: adoptions.adopt,
                              ask: user.ask)
    }

    // MARK: The guest side

    private static let exportInput: BridgeJSON = .object(["asset_id": .string("A1"), "destination": .string("guest_workspace")])
    private static let runInput: BridgeJSON = .object(["name": .string("Example"), "input": .object(["text": .string("Hello")])])
    private static let fileExportInput: BridgeJSON = .object([
        "copy_id": .string("c0ffee"), "relative_path": .string("c0ffee/a.txt"), "destination": .string("files_picker"),
    ])
    private static let importInput: BridgeJSON = .object(["destination": .string("guest_workspace")])
    private static let searchInput: BridgeJSON = .object([
        "filter": .object(["media_type": .string("video")]), "sort": .string("duration_desc"),
    ])

    private func frame(_ capability: String, _ input: BridgeJSON, token: String? = nil, timeoutMs: Int = 5_000,
                       requestID: String = UUID().uuidString, digest: String? = nil) -> Data {
        var members: [BridgeJSONMember] = [
            BridgeJSONMember(key: "version", value: .integer(1)),
            BridgeJSONMember(key: "request_id", value: .string(requestID)),
            BridgeJSONMember(key: "nonce", value: .string("n-" + requestID)),
            BridgeJSONMember(key: "capability", value: .string(capability)),
            BridgeJSONMember(key: "input", value: input),
            BridgeJSONMember(key: "input_sha256", value: .string(digest ?? BridgeCanonicalJSON.digest(input))),
            BridgeJSONMember(key: "timeout_ms", value: .integer(timeoutMs)),
        ]
        if let token {
            members.append(BridgeJSONMember(key: "approval_token", value: .string(token)))
        }
        return BridgeCanonicalJSON.encode(.object(members))
    }

    /// Connects to the listener, sends `line`, and reads the reply line;
    /// nil when the listener closed the connection without one.
    private func exchange(_ line: Data, on target: BridgeListener? = nil,
                          closeAfter: TimeInterval? = nil) throws -> BridgeJSON? {
        let fd = try connect(to: (target ?? listener).socketPath)
        defer { close(fd) }
        var bytes = Array(line)
        bytes.append(0x0A)
        // The listener may close an oversized frame before it is all sent.
        var offset = 0
        while offset < bytes.count {
            let written = bytes[offset...].withUnsafeBytes { write(fd, $0.baseAddress, $0.count) }
            guard written > 0 else { break }
            offset += written
        }
        if let closeAfter {
            Thread.sleep(forTimeInterval: closeAfter)
            return nil
        }
        var reply = Data()
        var chunk = [UInt8](repeating: 0, count: 4096)
        let deadline = Date().addingTimeInterval(15)
        while Date() < deadline {
            var pollFD = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
            guard poll(&pollFD, 1, 200) > 0 else { continue }
            let count = read(fd, &chunk, chunk.count)
            if count <= 0 { break }
            reply.append(contentsOf: chunk[0..<count])
            if let newline = reply.firstIndex(of: 0x0A) {
                return try BridgeCanonicalJSON.parse(reply[reply.startIndex..<newline])
            }
        }
        XCTAssertTrue(reply.isEmpty, "a partial reply")
        return nil
    }

    /// Connects to the listener, sends `line`, and reads the reply while the
    /// patience of the guest lasts.
    ///
    /// The patience of the guest starts before the send, because the guest
    /// does its own work before the request goes out (15 ms on the
    /// simulator). The guest gives up when the patience ends and closes the
    /// connection, and the reply it never took is lost.
    private func exchangeWithinPatience(_ line: Data, patience: TimeInterval,
                                         patienceBeforeSend: TimeInterval = 0.015)
        throws -> (reply: BridgeJSON?, gaveUp: Bool, sent: Date) {
        let fd = try connect(to: listener.socketPath)
        defer { close(fd) }
        let patienceStart = Date().addingTimeInterval(-patienceBeforeSend)
        var bytes = Array(line)
        bytes.append(0x0A)
        var offset = 0
        while offset < bytes.count {
            let written = bytes[offset...].withUnsafeBytes { write(fd, $0.baseAddress, $0.count) }
            guard written > 0 else { break }
            offset += written
        }
        let sent = Date()
        var reply = Data()
        var chunk = [UInt8](repeating: 0, count: 4096)
        let deadline = patienceStart.addingTimeInterval(patience)
        while Date() < deadline {
            var pollFD = pollfd(fd: fd, events: Int16(POLLIN), revents: 0)
            let wait = Int32(max(0, deadline.timeIntervalSinceNow) * 1000)
            guard poll(&pollFD, 1, wait) > 0 else { continue }
            let count = read(fd, &chunk, chunk.count)
            if count <= 0 { break }
            reply.append(contentsOf: chunk[0..<count])
            if let newline = reply.firstIndex(of: 0x0A) {
                return (try BridgeCanonicalJSON.parse(reply[reply.startIndex..<newline]), false, sent)
            }
        }
        return (nil, true, sent)
    }

    private func connect(to path: String) throws -> Int32 {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { throw POSIXError(.EIO) }
        var on: Int32 = 1
        setsockopt(fd, SOL_SOCKET, SO_NOSIGPIPE, &on, socklen_t(MemoryLayout<Int32>.size))
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        withUnsafeMutableBytes(of: &address.sun_path) { raw in
            let bytes = Array(path.utf8)
            raw.copyBytes(from: bytes)
            raw[bytes.count] = 0
        }
        let status = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard status == 0 else {
            close(fd)
            throw POSIXError(.ECONNREFUSED)
        }
        return fd
    }

    /// Binds a socket of the test at `path`, as another process would.
    private func bindSocket(at path: String) throws -> Int32 {
        let fd = socket(AF_UNIX, SOCK_STREAM, 0)
        guard fd >= 0 else { throw POSIXError(.EIO) }
        var address = sockaddr_un()
        address.sun_family = sa_family_t(AF_UNIX)
        withUnsafeMutableBytes(of: &address.sun_path) { raw in
            let bytes = Array(path.utf8)
            raw.copyBytes(from: bytes)
            raw[bytes.count] = 0
        }
        let status = withUnsafePointer(to: &address) {
            $0.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(fd, $0, socklen_t(MemoryLayout<sockaddr_un>.size))
            }
        }
        guard status == 0 else {
            close(fd)
            throw POSIXError(.EADDRINUSE)
        }
        return fd
    }

    private func status(_ reply: BridgeJSON?) -> String? { reply?["status"]?.stringValue }
    private func reason(_ reply: BridgeJSON?) -> String? { reply?["error"]?["reason"]?.stringValue }

    // MARK: Start and stop

    func testStartMapsTheGenerationAndStopRemovesEverything() throws {
        let path = listener.socketPath
        XCTAssertLessThanOrEqual(path.utf8.count, Int(ISH_BRIDGE_SOCKET_HOST_PATH_MAX))
        var info = stat()
        XCTAssertEqual(lstat(path, &info), 0)
        XCTAssertEqual(info.st_mode & S_IFMT, S_IFSOCK)
        XCTAssertEqual(info.st_mode & 0o777, 0o600)
        XCTAssertEqual(registrar.events, ["register 7"])

        XCTAssertEqual(status(try exchange(frame("photos.search", Self.searchInput))), "ok")
        listener.beginShutdown()
        listener.finishShutdown()
        XCTAssertEqual(registrar.events, ["register 7", "unregister 7"])
        XCTAssertNotEqual(lstat(path, &info), 0)
        XCTAssertNotEqual(lstat((path as NSString).deletingLastPathComponent, &info), 0)
        XCTAssertThrowsError(try connect(to: path))
    }

    func testAFailedMappingFailsTheStartAndLeavesNothing() throws {
        registrar.status = Int32(ISH_BRIDGE_SOCKET_BUSY)
        let second = makeListener(generation: 8)
        XCTAssertThrowsError(try second.start()) { error in
            XCTAssertTrue((error as? BridgeListenerError)?.errorDescription?.hasPrefix("IOS_BRIDGE_LISTENER_ERROR") == true)
        }
        var info = stat()
        XCTAssertNotEqual(lstat(second.socketPath, &info), 0)
        XCTAssertFalse(registrar.events.contains("unregister 8"))
    }

    func testASocketThatTakesThePathBeforeTheBindIsNotRemoved() throws {
        let second = makeListener(generation: 8)
        var foreign: Int32 = -1
        second.beforeBind = { path in foreign = (try? self.bindSocket(at: path)) ?? -1 }
        XCTAssertThrowsError(try second.start())
        XCTAssertGreaterThanOrEqual(foreign, 0, "the test could not take the path")
        defer {
            close(foreign)
            unlink(second.socketPath)
            rmdir((second.socketPath as NSString).deletingLastPathComponent)
        }
        var info = stat()
        XCTAssertEqual(lstat(second.socketPath, &info), 0, "the listener removed a socket it did not bind")
        XCTAssertEqual(info.st_mode & S_IFMT, S_IFSOCK)
        XCTAssertFalse(registrar.events.contains("register 8"))
    }

    // MARK: The socket root

    /// A socket root of the test's own, next to the default one, so a path
    /// below it fits a Darwin socket path. The test makes it.
    private func makeSocketRoot() -> URL {
        let path = BridgeListener.defaultSocketParent.deletingLastPathComponent()
            .appendingPathComponent("lbt-" + String(BridgeValidation.newGeneratedID().prefix(8)), isDirectory: true)
        addTeardownBlock { try? FileManager.default.removeItem(at: path) }
        return path
    }

    private func assertListenerError(_ body: @autoclosure () throws -> Void, file: StaticString = #filePath,
                                     line: UInt = #line) {
        XCTAssertThrowsError(try body(), file: file, line: line) { error in
            XCTAssertTrue((error as? BridgeListenerError)?.errorDescription?.hasPrefix("IOS_BRIDGE_LISTENER_ERROR") == true,
                          "\(error)", file: file, line: line)
        }
    }

    func testTheListenerBindsBelowThePrivateSocketRoot() throws {
        let socketRoot = BridgeListener.defaultSocketParent.path
        #if targetEnvironment(simulator)
        XCTAssertEqual(socketRoot, "/tmp/leghost-bridge-\(geteuid())")
        #else
        XCTAssertTrue(socketRoot.hasSuffix("/tmp/lb"), socketRoot)
        XCTAssertFalse(socketRoot.hasPrefix("/private/"), socketRoot)
        #endif
        let longest = socketRoot.utf8.count + 1 + BridgeListener.socketDirectoryPrefix.utf8.count
            + BridgeListener.socketDirectoryIDLength + 2
        XCTAssertLessThanOrEqual(longest, Int(ISH_BRIDGE_SOCKET_HOST_PATH_MAX))

        let directory = (listener.socketPath as NSString).deletingLastPathComponent
        XCTAssertEqual((directory as NSString).deletingLastPathComponent, socketRoot)
        XCTAssertTrue((directory as NSString).lastPathComponent.hasPrefix(BridgeListener.socketDirectoryPrefix))
        XCTAssertEqual((listener.socketPath as NSString).lastPathComponent, "s")

        var info = stat()
        XCTAssertEqual(lstat(socketRoot, &info), 0)
        XCTAssertEqual(info.st_mode & S_IFMT, S_IFDIR)
        XCTAssertEqual(info.st_mode & 0o777, 0o700)
        XCTAssertEqual(info.st_uid, geteuid())
        XCTAssertEqual(lstat(directory, &info), 0)
        XCTAssertEqual(info.st_mode & S_IFMT, S_IFDIR)
        XCTAssertEqual(info.st_mode & 0o777, 0o700)
        XCTAssertEqual(lstat(listener.socketPath, &info), 0)
        XCTAssertEqual(info.st_mode & 0o777, 0o600)
    }

    func testTheStartRemovesOnlyStaleEndpointsFromTheSocketRoot() throws {
        let socketRoot = makeSocketRoot()
        // A listener of another generation that is still up.
        let live = makeListener(generation: 8, socketParent: socketRoot)
        try live.start()
        defer {
            live.beginShutdown()
            live.finishShutdown()
        }
        func entry(_ name: String) -> String { socketRoot.appendingPathComponent(name).path }
        func exists(_ name: String) -> Bool {
            var info = stat()
            return lstat(entry(name), &info) == 0
        }

        // What a killed host leaves: a socket nothing listens on any more.
        XCTAssertEqual(mkdir(entry("lb-stale"), 0o700), 0)
        close(try bindSocket(at: entry("lb-stale") + "/s"))
        // An empty directory past the grace, and one that may be a listener
        // between its mkdir and its bind.
        XCTAssertEqual(mkdir(entry("lb-old"), 0o700), 0)
        try FileManager.default.setAttributes([.modificationDate: Date(timeIntervalSinceNow: -3600)],
                                              ofItemAtPath: entry("lb-old"))
        XCTAssertEqual(mkdir(entry("lb-young"), 0o700), 0)
        // Entries the sweep does not own: another name, a file, a symbolic
        // link, a directory with more than its socket, and a non-socket.
        XCTAssertEqual(mkdir(entry("other"), 0o700), 0)
        close(try bindSocket(at: entry("other") + "/s"))
        XCTAssertTrue(FileManager.default.createFile(atPath: entry("lb-file"), contents: Data()))
        XCTAssertEqual(symlink(entry("other"), entry("lb-link")), 0)
        XCTAssertEqual(mkdir(entry("lb-extra"), 0o700), 0)
        close(try bindSocket(at: entry("lb-extra") + "/s"))
        XCTAssertTrue(FileManager.default.createFile(atPath: entry("lb-extra") + "/note", contents: Data()))
        XCTAssertEqual(mkdir(entry("lb-plain"), 0o700), 0)
        XCTAssertTrue(FileManager.default.createFile(atPath: entry("lb-plain") + "/s", contents: Data()))

        let next = makeListener(generation: 9, socketParent: socketRoot)
        try next.start()
        defer {
            next.beginShutdown()
            next.finishShutdown()
        }
        XCTAssertEqual(next.sweptEndpoints, ["lb-old", "lb-stale"])
        XCTAssertFalse(exists("lb-stale"))
        XCTAssertFalse(exists("lb-old"))
        for kept in ["lb-young", "other/s", "lb-file", "lb-link", "lb-extra/s", "lb-plain/s"] {
            XCTAssertTrue(exists(kept), "the sweep removed \(kept)")
        }
        XCTAssertEqual(try status(exchange(frame("photos.search", Self.searchInput), on: live)), "ok",
                       "the sweep broke a live endpoint")
        XCTAssertEqual(try status(exchange(frame("photos.search", Self.searchInput), on: next)), "ok")
    }

    func testASocketRootTheAppDoesNotOwnFailsTheStart() throws {
        // A symbolic link at the root, even to a private directory.
        let target = makeSocketRoot()
        try BridgeListener.prepareSocketRoot(target)
        let link = makeSocketRoot()
        XCTAssertEqual(symlink(target.path, link.path), 0)
        assertListenerError(try makeListener(generation: 8, socketParent: link).start())
        XCTAssertTrue(BridgeListener.socketDirectories(in: target).isEmpty)

        // A file at the root.
        let file = makeSocketRoot()
        XCTAssertTrue(FileManager.default.createFile(atPath: file.path, contents: Data()))
        assertListenerError(try makeListener(generation: 9, socketParent: file).start())

        // A root too long for a socket path is refused before it is made.
        let long = makeSocketRoot().appendingPathComponent(String(repeating: "x", count: 104))
        assertListenerError(try makeListener(generation: 10, socketParent: long).start())
        XCTAssertFalse(FileManager.default.fileExists(atPath: long.path))

        XCTAssertEqual(registrar.events, ["register 7"], "a failed start mapped the guest endpoint")
    }

    func testALooseSocketRootOfTheAppIsMadePrivate() throws {
        let socketRoot = makeSocketRoot()
        XCTAssertEqual(mkdir(socketRoot.path, 0o700), 0)
        XCTAssertEqual(chmod(socketRoot.path, 0o755), 0)
        try BridgeListener.prepareSocketRoot(socketRoot)
        var info = stat()
        XCTAssertEqual(lstat(socketRoot.path, &info), 0)
        XCTAssertEqual(info.st_mode & 0o777, 0o700)
    }

    func testAConnectionDuringTheTeardownIsClosedWithoutAReply() throws {
        let current = try XCTUnwrap(listener)
        let path = current.socketPath
        current.beginShutdown()
        DispatchQueue.global().asyncAfter(deadline: .now() + 0.5) { current.finishShutdown() }
        // The guest bridge reports a connection closed without a reply as
        // `host_crashed`.
        XCTAssertNil(try? exchange(frame("photos.search", Self.searchInput), on: current))
        XCTAssertEqual(adapter.performs, 0)
        let deadline = Date().addingTimeInterval(5)
        while registrar.events.last != "unregister 7" && Date() < deadline {
            Thread.sleep(forTimeInterval: 0.05)
        }
        XCTAssertThrowsError(try connect(to: path))
    }

    func testTeardownWaitsForAnAdapterThatDoesNotStop() throws {
        let gate = Gate()
        adapter.performResult = {
            // Ignores the cancellation.
            while !gate.isOpen { usleep(10_000) }
            return .object(["done": .bool(true)])
        }
        let staging = root.appendingPathComponent("staging").appendingPathComponent(listener.generationID)
        try FileManager.default.createDirectory(at: staging, withIntermediateDirectories: true)
        let path = listener.socketPath
        let replied = expectation(description: "reply")
        DispatchQueue.global().async {
            _ = try? self.exchange(self.frame("photos.search", Self.searchInput))
            replied.fulfill()
        }
        let deadline = Date().addingTimeInterval(5)
        while adapter.performs == 0 && Date() < deadline {
            Thread.sleep(forTimeInterval: 0.05)
        }
        listener.joinTimeout = .milliseconds(200)
        listener.cancelGrace = 0.1
        listener.beginShutdown()
        wait(for: [replied], timeout: 15)
        // The connection worker has answered and ended by now; only the work
        // of the adapter is left.
        Thread.sleep(forTimeInterval: 0.5)
        XCTAssertFalse(listener.finishShutdown(), "the teardown did not wait for the adapter")
        var info = stat()
        XCTAssertEqual(registrar.events.last, "register 7", "the mapping went while the adapter ran")
        XCTAssertTrue(FileManager.default.fileExists(atPath: staging.path), "the staging went while the adapter ran")
        XCTAssertEqual(lstat(path, &info), 0)

        gate.open()
        let released = Date().addingTimeInterval(5)
        // The staging goes last.
        while FileManager.default.fileExists(atPath: staging.path) && Date() < released {
            Thread.sleep(forTimeInterval: 0.05)
        }
        XCTAssertEqual(registrar.events.last, "unregister 7")
        XCTAssertFalse(FileManager.default.fileExists(atPath: staging.path))
        XCTAssertNotEqual(lstat(path, &info), 0)
    }

    // MARK: Requests

    func testARequestWithoutApprovalRunsTheAdapter() throws {
        var replies: [String] = []
        let replied = expectation(description: "reply")
        listener.onReply = { replies.append($0); replied.fulfill() }
        let reply = try exchange(frame("photos.search", Self.searchInput, requestID: "r1"))
        XCTAssertEqual(status(reply), "ok")
        XCTAssertEqual(reply?["request_id"]?.stringValue, "r1")
        XCTAssertEqual(reply?["nonce"]?.stringValue, "n-r1")
        XCTAssertEqual(reply?["version"]?.integerValue, 1)
        XCTAssertEqual(reply?["result"]?["done"]?.boolValue, true)
        XCTAssertEqual(adapter.performs, 1)
        wait(for: [replied], timeout: 5)
        XCTAssertEqual(replies, ["ok"])
    }

    func testAManagedCopyIsGivenToTheGuestByItsGuestPath() throws {
        adapter.publishedCopy = "c1"
        let reply = try exchange(frame("photos.search", Self.searchInput, requestID: "r1"))
        XCTAssertEqual(status(reply), "ok")
        XCTAssertEqual(adoptions.paths, ["/root/.local/share/leg/bridge/c1"])

        adoptions.succeeds = false
        let refused = try exchange(frame("photos.search", Self.searchInput, requestID: "r2"))
        XCTAssertEqual(status(refused), "error")
        XCTAssertEqual(reason(refused), "io_failure")
    }

    func testAnUnknownCapabilityIsUnsupported() throws {
        let reply = try exchange(frame("contacts.read", .object([:])))
        XCTAssertEqual(status(reply), "unavailable")
        XCTAssertEqual(reason(reply), "capability_unsupported")
        XCTAssertEqual(adapter.performs + adapter.reviews, 0)
    }

    func testABadInputIsRefusedBeforeTheAdapter() throws {
        let unknown = try exchange(frame("photos.export", .object([
            "asset_id": .string("A1"), "destination": .string("guest_workspace"), "extra": .null,
        ])))
        XCTAssertEqual(reason(unknown), "unknown_field")
        let missing = try exchange(frame("photos.export", .object(["asset_id": .string("A1")])))
        XCTAssertEqual(reason(missing), "missing_field")
        let path = try exchange(frame("photos.export", .object([
            "asset_id": .string("A1"), "destination": .string("guest_workspace"), "filename": .string("../x"),
        ])))
        XCTAssertEqual(reason(path), "invalid_path")
        XCTAssertEqual(adapter.performs + adapter.reviews, 0)
    }

    func testProtocolViolationsAreRefusedWithoutNativeWork() throws {
        let input = Self.searchInput
        let digest = BridgeCanonicalJSON.digest(input)
        let encodedInput = String(decoding: BridgeCanonicalJSON.encode(input), as: UTF8.self)
        let lines = [
            // A digest that is not the digest of the input.
            frame("photos.search", input, digest: String(repeating: "0", count: 64)),
            // A deadline out of range.
            frame("photos.search", input, timeoutMs: 50),
            frame("photos.search", input, timeoutMs: 30_001),
            frame("files.import", Self.importInput, timeoutMs: 300_001),
            // Version 2.
            Data(#"{"version":2,"request_id":"r","nonce":"n","capability":"photos.search","input":\#(encodedInput),"input_sha256":"\#(digest)","timeout_ms":5000}"#.utf8),
            // An unknown field.
            Data(#"{"version":1,"request_id":"r","nonce":"n","capability":"photos.search","input":\#(encodedInput),"input_sha256":"\#(digest)","timeout_ms":5000,"x":1}"#.utf8),
            // A duplicate name in the input.
            Data(#"{"version":1,"request_id":"r","nonce":"n","capability":"photos.search","input":{"sort":"duration_desc","sort":"created_desc","filter":{"media_type":"video"}},"input_sha256":"\#(digest)","timeout_ms":5000}"#.utf8),
            // A number that is not I-JSON.
            Data(#"{"version":1,"request_id":"r","nonce":"n","capability":"photos.search","input":{"limit":1e400},"input_sha256":"\#(digest)","timeout_ms":5000}"#.utf8),
        ]
        for line in lines {
            let reply = try exchange(line)
            XCTAssertEqual(status(reply), "error", String(decoding: line, as: UTF8.self))
            XCTAssertEqual(reason(reply), "host_protocol_violation", String(decoding: line, as: UTF8.self))
        }
        XCTAssertEqual(adapter.performs + adapter.reviews, 0)
    }

    func testAFrameWithoutIdentityIsClosedWithoutAReply() throws {
        XCTAssertNil(try exchange(Data("not json".utf8)))
        XCTAssertNil(try exchange(Data(#"{"version":1,"capability":"photos.search"}"#.utf8)))
        XCTAssertNil(try exchange(Data(#"{"version":1,"request_id":"r\u0001","nonce":"n"}"#.utf8)))
        var oversized = Data(#"{"version":1,"request_id":"r","nonce":"n","input":""#.utf8)
        oversized.append(Data(repeating: 0x61, count: BridgeLimits.maxFrameBytes))
        oversized.append(Data(#""}"#.utf8))
        XCTAssertNil(try exchange(oversized))
        XCTAssertEqual(adapter.performs + adapter.reviews, 0)
    }

    // MARK: Approvals

    /// The requests that run only after the user allowed them.
    private static let approvalRequests: [(String, BridgeJSON)] = [
        ("photos.export", exportInput), ("files.export", fileExportInput), ("shortcuts.invoke", runInput),
    ]

    private func waitInPlace(_ message: String, _ condition: () -> Bool) {
        let deadline = Date().addingTimeInterval(10)
        while !condition() {
            guard Date() < deadline else { return XCTFail(message) }
            Thread.sleep(forTimeInterval: 0.02)
        }
    }

    /// Sends a request without waiting for its answer.
    private func send(_ line: Data) -> Task<BridgeJSON?, Error> {
        Task { try await self.exchangeInBackground(line) }
    }

    func testAnAllowedRequestRunsInTheSameExchange() throws {
        for (capability, input) in Self.approvalRequests {
            let asked = user.questions.count
            let reply = try exchange(frame(capability, input, requestID: "r-\(capability)"))
            XCTAssertEqual(status(reply), "ok", capability)
            XCTAssertEqual(reply?["request_id"]?.stringValue, "r-\(capability)")
            XCTAssertEqual(reply?["result"]?["done"]?.boolValue, true, capability)
            // The user is asked once, with the text of the adapter.
            XCTAssertEqual(user.questions.count, asked + 1, capability)
            XCTAssertEqual(user.questions.last?.capability, capability)
            XCTAssertEqual(user.questions.last?.review, BridgeReview(title: "Copy?", message: "one video"))
            // What runs is what the user was asked about.
            let typed = try BridgeCapabilityRequest.parse(capability: capability, input: input)
            XCTAssertEqual(adapter.reviewed.last, typed)
            XCTAssertEqual(adapter.performed.last, typed)
        }
        XCTAssertEqual(adapter.performs, Self.approvalRequests.count)
        XCTAssertEqual(Set(user.questions.map(\.operationID)).count, Self.approvalRequests.count)
    }

    func testARefusedRequestRunsNothing() throws {
        user.answer = { false }
        for (capability, input) in Self.approvalRequests {
            let settled = expectation(description: "settled")
            var operation: String?
            listener.onSettled = { operation = $0; settled.fulfill() }
            let reply = try exchange(frame(capability, input))
            XCTAssertEqual(status(reply), "denied", capability)
            XCTAssertEqual(reason(reply), "user_refused", capability)
            XCTAssertEqual(reply?["error"]?["message"]?.stringValue, "the user did not allow it, and nothing ran")
            wait(for: [settled], timeout: 5)
            XCTAssertEqual(operation, user.questions.last?.operationID)
        }
        XCTAssertEqual(adapter.performs, 0)
    }

    func testARequestThatCannotRunIsNotPutToTheUser() throws {
        adapter.reviewResult = { throw BridgeFailure.denied("invalid_selection", "no such copy") }
        let reply = try exchange(frame("files.export", Self.fileExportInput))
        XCTAssertEqual(status(reply), "denied")
        XCTAssertEqual(reason(reply), "invalid_selection")
        XCTAssertTrue(user.questions.isEmpty)
        XCTAssertEqual(adapter.performs, 0)
    }

    func testAQuestionTheHostCannotAskAnswersWhy() throws {
        user.answer = { throw BridgeFailure.unavailable("picker_unavailable", "the app is in the background") }
        let reply = try exchange(frame("photos.export", Self.exportInput))
        XCTAssertEqual(status(reply), "unavailable")
        XCTAssertEqual(reason(reply), "picker_unavailable")
        XCTAssertEqual(adapter.performs, 0)
    }

    func testAnUnansweredQuestionClosesAndRunsNothing() async throws {
        let clock = MovedClock()
        listener.clock = clock.now
        user.answer = Self.forever
        let answer = send(frame("photos.export", Self.exportInput, timeoutMs: 300_000))
        try await waitUntil("the user was not asked") { self.user.questions.count == 1 }

        clock.advance(265)
        // The listener looks at its clock every 0.1 s.
        try await Task.sleep(nanoseconds: 500_000_000)
        XCTAssertEqual(user.closed, 0, "the question closed while the user still had time")
        // 25 s of the deadline belong to the work.
        clock.advance(15)

        let reply = try await answer.value
        XCTAssertEqual(status(reply), "error")
        XCTAssertEqual(reason(reply), "timeout")
        XCTAssertEqual(reply?["error"]?["message"]?.stringValue,
                       "the user did not answer in time, and nothing ran")
        XCTAssertEqual(user.closed, 1)
        XCTAssertEqual(adapter.performs, 0)
    }

    /// A short deadline is split in half between the user and the work.
    func testAShortDeadlineLeavesHalfOfItToTheUser() throws {
        user.answer = Self.forever
        let started = Date()
        let reply = try exchange(frame("photos.export", Self.exportInput, timeoutMs: 2_000))
        XCTAssertEqual(reason(reply), "timeout")
        XCTAssertGreaterThan(Date().timeIntervalSince(started), 0.8)
        XCTAssertEqual(adapter.performs, 0)
    }

    /// The answer came after 200 s: a copy keeps the rest of the deadline,
    /// and a Shortcut run gets 25 s, which fit the time iOS grants in the
    /// background.
    func testALateAnswerStillLeavesTimeForTheWork() async throws {
        let clock = MovedClock()
        listener.clock = clock.now
        for (capability, input) in Self.approvalRequests {
            let gate = Gate()
            user.answer = {
                while !gate.isOpen { try await Task.sleep(nanoseconds: 20_000_000) }
                return true
            }
            adapter.performResult = Self.forever
            let asked = user.questions.count
            let performed = adapter.performs
            let answer = send(frame(capability, input, timeoutMs: 300_000))
            try await waitUntil("the user was not asked") { self.user.questions.count == asked + 1 }
            clock.advance(200)
            gate.open()
            try await waitUntil("\(capability) did not run") { self.adapter.performs == performed + 1 }

            let left = try XCTUnwrap(adapter.deadline).timeIntervalSince(clock.now())
            if capability == "shortcuts.invoke" {
                XCTAssertLessThanOrEqual(left, 25, capability)
                XCTAssertGreaterThan(left, 15, capability)
            } else {
                XCTAssertGreaterThan(left, 80, capability)
            }
            clock.advance(left)
            let reply = try await answer.value
            XCTAssertEqual(reason(reply), "timeout", capability)
        }
    }

    func testAGuestThatHangsUpClosesTheQuestion() throws {
        user.answer = Self.forever
        XCTAssertNil(try exchange(frame("photos.export", Self.exportInput), closeAfter: 0.3))
        waitInPlace("the question stayed open") { user.closed == 1 }
        XCTAssertEqual(adapter.performs, 0)
    }

    func testTheTeardownClosesTheQuestion() async throws {
        user.answer = Self.forever
        let answer = send(frame("photos.export", Self.exportInput))
        try await waitUntil("the user was not asked") { self.user.questions.count == 1 }
        listener.beginShutdown()
        if let reply = try await answer.value { XCTAssertEqual(status(reply), "cancelled") }
        try await waitUntil("the question stayed open") { self.user.closed == 1 }
        XCTAssertEqual(adapter.performs, 0)
    }

    /// The host issues no token, so a token stands for no approval.
    func testARequestWithATokenIsRefusedWithoutAQuestion() throws {
        for (capability, input) in Self.approvalRequests + [("photos.search", Self.searchInput)] {
            let reply = try exchange(frame(capability, input, token: String(repeating: "a", count: 64)))
            XCTAssertEqual(status(reply), "denied", capability)
            XCTAssertEqual(reason(reply), "approval_unknown", capability)
        }
        XCTAssertTrue(user.questions.isEmpty)
        XCTAssertEqual(adapter.performs + adapter.reviews, 0)
    }

    func testARequestThatWaitsForAPersonMayTakeFiveMinutes() throws {
        for (capability, input) in Self.approvalRequests + [("files.import", Self.importInput)] {
            XCTAssertEqual(status(try exchange(frame(capability, input, timeoutMs: 300_000))), "ok", capability)
            XCTAssertEqual(reason(try exchange(frame(capability, input, timeoutMs: 300_001))),
                           "host_protocol_violation", capability)
        }
    }

    // MARK: Deadlines

    func testTheDeadlineCancelsTheWork() throws {
        adapter.performResult = Self.forever
        let started = Date()
        let reply = try exchange(frame("photos.search", Self.searchInput, timeoutMs: 300))
        XCTAssertEqual(status(reply), "error")
        XCTAssertEqual(reason(reply), "timeout")
        XCTAssertLessThan(Date().timeIntervalSince(started), 5)
        XCTAssertEqual(adapter.cancelled, 1)
    }

    func testAGuestThatHangsUpCancelsTheWork() throws {
        adapter.performResult = Self.forever
        XCTAssertNil(try exchange(frame("photos.search", Self.searchInput), closeAfter: 0.3))
        let deadline = Date().addingTimeInterval(5)
        while adapter.cancelled == 0 && Date() < deadline {
            Thread.sleep(forTimeInterval: 0.05)
        }
        XCTAssertEqual(adapter.cancelled, 1)
    }

    /// The answer of the host reaches the guest before the guest gives up.
    ///
    /// The guest counts its deadline from the moment it starts the request
    /// and the host counts the same number from the moment the frame
    /// arrives, so the guest is ahead by the work it does before the request
    /// goes out (15 ms on the simulator). The host has to answer early
    /// enough that the answer is still inside the patience of the guest.
    ///
    /// The adapter of this test ignores the cancellation, so the wait for it
    /// ends with the answer and not with the adapter.
    func testTheAnswerReachesTheGuestBeforeItsPatienceEnds() throws {
        let gate = Gate()
        adapter.performResult = {
            // Ignores the cancellation.
            while !gate.isOpen { usleep(10_000) }
            return .object(["done": .bool(true)])
        }
        defer { gate.open() }
        let outcome = try exchangeWithinPatience(
            frame("photos.search", Self.searchInput, timeoutMs: 300), patience: 0.3)
        XCTAssertFalse(outcome.gaveUp, "the guest gave up before the host answered")
        XCTAssertEqual(status(outcome.reply), "error")
        XCTAssertEqual(reason(outcome.reply), "timeout")
    }

    /// The answer of the host reaches a guest whose adapter stops at the
    /// deadline of the work.
    func testTheAnswerReachesTheGuestWhenTheAdapterStopsAtTheDeadline() throws {
        adapter.performResult = Self.forever
        let outcome = try exchangeWithinPatience(
            frame("photos.search", Self.searchInput, timeoutMs: 300), patience: 0.3)
        XCTAssertFalse(outcome.gaveUp, "the guest gave up before the host answered")
        XCTAssertEqual(status(outcome.reply), "error")
        XCTAssertEqual(reason(outcome.reply), "timeout")
    }

    /// A request with the shortest deadline the bridge allows still gets its
    /// answer, and the work stops before the answer goes out.
    func testTheShortestDeadlineStillAnswersTheGuest() throws {
        adapter.performResult = Self.forever
        let outcome = try exchangeWithinPatience(
            frame("photos.search", Self.searchInput, timeoutMs: 100), patience: 0.1)
        XCTAssertFalse(outcome.gaveUp, "the guest gave up before the host answered")
        XCTAssertEqual(reason(outcome.reply), "timeout")
        let work = try XCTUnwrap(adapter.deadline)
        XCTAssertLessThan(work, outcome.sent.addingTimeInterval(0.1),
                          "the work ran past the patience of the guest")
    }

    /// A request with the default deadline keeps nearly all of its time for
    /// the work: the room the host keeps for the answer is small.
    func testTheDefaultDeadlineKeepsNearlyAllOfItsWorkTime() throws {
        adapter.performResult = Self.forever
        let started = Date()
        DispatchQueue.global().async {
            _ = try? self.exchange(self.frame("photos.search", Self.searchInput))
        }
        let recorded = Date().addingTimeInterval(5)
        while adapter.deadline == nil && Date() < recorded {
            Thread.sleep(forTimeInterval: 0.02)
        }
        let work = try XCTUnwrap(adapter.deadline).timeIntervalSince(started)
        XCTAssertGreaterThan(work, 4.5, "the host kept \(work) of the five second deadline")
    }

    func testTeardownCancelsRunningWork() throws {
        adapter.performResult = Self.forever
        let replied = expectation(description: "reply")
        var reply: BridgeJSON?
        DispatchQueue.global().async {
            reply = try? self.exchange(self.frame("photos.search", Self.searchInput))
            replied.fulfill()
        }
        let deadline = Date().addingTimeInterval(5)
        while adapter.performs == 0 && Date() < deadline {
            Thread.sleep(forTimeInterval: 0.05)
        }
        listener.beginShutdown()
        wait(for: [replied], timeout: 10)
        XCTAssertEqual(adapter.cancelled, 1)
        if let reply {
            XCTAssertEqual(status(reply), "cancelled")
        }
        listener.finishShutdown()
        XCTAssertEqual(registrar.events.last, "unregister 7")
    }

    // MARK: A Shortcut run in the background

    /// The real adapter and the real hold behind the real listener, with a
    /// fake user, opener, background task and interruption.
    @MainActor
    private final class ShortcutHost {
        nonisolated static let name = "Background run"

        let adapter: ShortcutsAdapter
        private(set) var hold: ShortcutBackgroundHold!
        private(set) var openedURLs: [URL] = []
        /// What the user answers.
        var answer: @MainActor () async throws -> Bool = { true }
        /// What the host did, in order.
        var events: [String] = []
        private(set) var expireTask: (@MainActor () -> Void)?
        private let suite = "LegHost.BridgeListenerTests.\(UUID().uuidString)"

        init() throws {
            let defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
            let registry = ShortcutRegistrationStore(defaults: defaults)
            try registry.save(name: Self.name, inputKind: .text)
            var opened: (URL) -> Void = { _ in }
            adapter = ShortcutsAdapter(registry: registry,
                                       opener: { url in opened(url); return true })
            hold = ShortcutBackgroundHold(
                beginTask: { [weak self] expired in
                    self?.events.append("begin")
                    self?.expireTask = expired
                    return UIBackgroundTaskIdentifier(rawValue: 7)
                },
                endTask: { [weak self] task in self?.events.append("end \(task.rawValue)") },
                interrupt: { [weak self] in
                    self?.events.append("interrupt")
                    // The teardown of the session cancels what is pending.
                    self?.adapter.cancelAll()
                })
            opened = { [weak self] url in self?.openedURLs.append(url) }
            adapter.onRunStarted = { [weak self] in self?.hold.runStarted($0) }
        }

        func ask(_ question: BridgeQuestion) async throws -> Bool {
            try await hold.ask(question) { _ in try await self.answer() }
        }

        func removeDefaults() {
            UserDefaults.standard.removePersistentDomain(forName: suite)
        }

        /// Opens LegHost the way a successful Shortcut does.
        func callBack(run index: Int) throws {
            let query = URLComponents(url: openedURLs[index], resolvingAgainstBaseURL: false)?.queryItems
            let success = try XCTUnwrap(query?.first { $0.name == "x-success" }?.value)
            hold.cameForward()
            adapter.handleCallback(try XCTUnwrap(URL(string: success + "&result=done")))
        }
    }

    private static let shortcutInput: BridgeJSON = .object([
        "name": .string(ShortcutHost.name), "input": .object(["text": .string("hello")]),
    ])

    /// Replaces the listener with one that serves the Shortcuts adapter, and
    /// the fixture adapter for a copy.
    @MainActor
    private func startShortcutHost() throws -> ShortcutHost {
        let host = try ShortcutHost()
        listener.beginShutdown()
        listener.finishShutdown()
        listener = BridgeListener(generation: 8, adapters: [ShortcutsAdapter.capability: host.adapter,
                                                             "photos.export": adapter],
                                  registrar: registrar,
                                  stagingRoot: root.appendingPathComponent("staging"),
                                  managedRoot: root.appendingPathComponent("managed"),
                                  ask: { try await host.ask($0) })
        listener.onReply = { status in
            DispatchQueue.main.async { host.events.append("reply \(status)") }
        }
        listener.onSettled = { operationID in
            DispatchQueue.main.async {
                host.hold.runSettled(operationID)
                host.events.append("settled")
            }
        }
        try listener.start()
        return host
    }

    /// The exchange of a guest that does not hold the main thread.
    private func exchangeInBackground(_ line: Data) async throws -> BridgeJSON? {
        try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global().async {
                continuation.resume(with: Result { try self.exchange(line) })
            }
        }
    }

    /// Starts a run the user allows; the task ends with the guest's answer.
    @MainActor
    private func startRun(on host: ShortcutHost, timeoutMs: Int) async throws -> Task<BridgeJSON?, Error> {
        let opened = host.openedURLs.count
        let answer = send(frame("shortcuts.invoke", Self.shortcutInput, timeoutMs: timeoutMs))
        try await waitUntil("the run did not open the Shortcuts app") { host.openedURLs.count == opened + 1 }
        return answer
    }

    @MainActor
    private func waitUntil(_ message: String, _ condition: @MainActor () -> Bool) async throws {
        let deadline = Date().addingTimeInterval(10)
        while !condition() {
            guard Date() < deadline else { return XCTFail(message) }
            try await Task.sleep(nanoseconds: 20_000_000)
        }
    }

    @MainActor
    func testACallbackInTheBackgroundReachesTheGuestAndKeepsTheSession() async throws {
        let host = try startShortcutHost()
        defer { host.removeDefaults() }
        let answer = try await startRun(on: host, timeoutMs: 5_000)
        host.hold.enteredBackground()
        try host.callBack(run: 0)

        let reply = try await answer.value
        XCTAssertEqual(status(reply), "ok")
        XCTAssertEqual(reply?["result"]?["value"]?.stringValue, "done")
        try await waitUntil("the run did not settle") { host.events.last == "settled" }
        XCTAssertEqual(host.events, ["begin", "reply ok", "end 7", "settled"])
    }

    @MainActor
    func testADeadlineInTheBackgroundAnswersTheGuestBeforeTheInterruption() async throws {
        let host = try startShortcutHost()
        defer { host.removeDefaults() }
        let answer = try await startRun(on: host, timeoutMs: 2_000)
        host.hold.enteredBackground()

        let reply = try await answer.value
        XCTAssertEqual(status(reply), "error")
        XCTAssertEqual(reason(reply), "timeout")
        try await waitUntil("the task did not end") { host.events.last == "end 7" }
        XCTAssertEqual(host.events, ["begin", "reply error", "settled",
                                     "interrupt", "end 7"])
    }

    @MainActor
    func testAnExpiredBackgroundTaskInterruptsTheSessionAndEndsOnce() async throws {
        let host = try startShortcutHost()
        defer { host.removeDefaults() }
        let answer = try await startRun(on: host, timeoutMs: 5_000)
        host.hold.enteredBackground()
        let expire = try XCTUnwrap(host.expireTask)
        expire()
        expire()

        // The interruption cancels the run; its settling changes nothing.
        let reply = try await answer.value
        XCTAssertEqual(status(reply), "cancelled")
        try await waitUntil("the run did not settle") { host.events.last == "settled" }
        XCTAssertEqual(host.events.filter { $0 == "interrupt" }.count, 1)
        XCTAssertEqual(host.events.filter { $0 == "end 7" }.count, 1)
    }

    @MainActor
    func testTheSessionIsHeldUntilTheLastOfTwoRunsSettles() async throws {
        let host = try startShortcutHost()
        defer { host.removeDefaults() }
        let first = try await startRun(on: host, timeoutMs: 2_000)
        let second = try await startRun(on: host, timeoutMs: 4_000)
        host.hold.enteredBackground()

        let firstReply = try await first.value
        XCTAssertEqual(reason(firstReply), "timeout")
        try await waitUntil("the first run did not settle") { host.events.last == "settled" }
        XCTAssertFalse(host.events.contains("interrupt"), "the first answer interrupted the second run")
        XCTAssertFalse(host.events.contains("end 7"), "the first answer released the task of the second run")

        let secondReply = try await second.value
        XCTAssertEqual(reason(secondReply), "timeout")
        try await waitUntil("the task did not end") { host.events.last == "end 7" }
        XCTAssertEqual(host.events.filter { $0 == "begin" }.count, 1)
        XCTAssertEqual(host.events.suffix(3), ["settled", "interrupt", "end 7"])
    }

    @MainActor
    func testTheBackgroundInterruptsAtOnceWithoutAPendingRun() async throws {
        let host = try startShortcutHost()
        defer { host.removeDefaults() }
        host.hold.enteredBackground()
        try await waitUntil("the session was not interrupted") { !host.events.isEmpty }
        XCTAssertEqual(host.events, ["interrupt"])
    }

    @MainActor
    func testARefusedRunOpensNothingAndEndsTheTask() async throws {
        let host = try startShortcutHost()
        defer { host.removeDefaults() }
        host.answer = { false }

        let reply = try await send(frame("shortcuts.invoke", Self.shortcutInput)).value

        XCTAssertEqual(reason(reply), "user_refused")
        try await waitUntil("the question did not settle") { host.events.last == "settled" }
        XCTAssertEqual(host.events, ["begin", "reply denied", "end 7", "settled"])
        XCTAssertTrue(host.openedURLs.isEmpty)
    }

    /// A question that closes because the app left still answers the guest
    /// before the session is interrupted.
    @MainActor
    func testAQuestionTheBackgroundClosesAnswersBeforeTheInterruption() async throws {
        let host = try startShortcutHost()
        defer { host.removeDefaults() }
        let gate = Gate()
        host.answer = {
            while !gate.isOpen { try await Task.sleep(nanoseconds: 20_000_000) }
            throw BridgeConfirmation.unavailable("the app went to the background")
        }
        let answer = send(frame("shortcuts.invoke", Self.shortcutInput, timeoutMs: 30_000))
        try await waitUntil("the user was not asked") { host.events == ["begin"] }
        host.hold.enteredBackground()
        gate.open()

        let reply = try await answer.value
        XCTAssertEqual(status(reply), "unavailable")
        XCTAssertEqual(reason(reply), "picker_unavailable")
        try await waitUntil("the task did not end") { host.events.last == "end 7" }
        XCTAssertEqual(host.events, ["begin", "reply unavailable", "settled", "interrupt", "end 7"])
        XCTAssertTrue(host.openedURLs.isEmpty)
    }

    /// A copy does not run in the background, so the Allow ends its hold.
    @MainActor
    func testAnAllowedCopyDoesNotHoldTheSession() async throws {
        let host = try startShortcutHost()
        defer { host.removeDefaults() }
        let gate = Gate()
        adapter.performResult = {
            while !gate.isOpen { try await Task.sleep(nanoseconds: 20_000_000) }
            return .object(["done": .bool(true)])
        }
        let answer = send(frame("photos.export", Self.exportInput, timeoutMs: 30_000))
        try await waitUntil("the copy did not start") { self.adapter.performs == 1 }
        XCTAssertEqual(host.events, ["begin", "end 7"])
        host.hold.enteredBackground()
        try await waitUntil("the session was not interrupted") { host.events.last == "interrupt" }

        gate.open()
        let reply = try await answer.value
        XCTAssertEqual(status(reply), "ok")
    }

    /// The real confirmation shows the text of the adapter with its two
    /// answers, and closes with the failure the host gives it.
    @MainActor
    func testTheConfirmationShowsTheReviewAndClosesWithTheFailure() async throws {
        try await waitUntil("the app has no window") { BridgeConfirmation.topViewController() != nil }
        let asked = Task { try await BridgeConfirmation.ask(BridgeReview(title: "Save a copy?", message: "a.txt")) }
        try await waitUntil("the question did not open") {
            (BridgeConfirmation.topViewController() as? UIAlertController)?.title == "Save a copy?"
        }
        let alert = try XCTUnwrap(BridgeConfirmation.topViewController() as? UIAlertController)
        XCTAssertEqual(alert.message, "a.txt")
        XCTAssertEqual(alert.actions.map(\.title), ["Don't allow", "Allow"])

        let failure = BridgeConfirmation.unavailable("the app went to the background")
        BridgeConfirmation.close(failure)

        do {
            _ = try await asked.value
            XCTFail("a closed question was answered")
        } catch {
            XCTAssertEqual(error as? BridgeFailure, failure)
        }
        try await waitUntil("the question stayed open") {
            !(BridgeConfirmation.topViewController() is UIAlertController)
        }
    }

    // MARK: A person in the Files picker

    /// A picker that stays open until the test answers it or its request is
    /// cancelled.
    private final class OpenPicker: BridgeDocumentPresenter, @unchecked Sendable {
        private let lock = NSLock()
        private var waiting: CheckedContinuation<URL, Error>?
        private var _closed = false

        var isOpen: Bool { lock.withLock { waiting != nil } }
        /// Whether the host closed the picker, and not the user.
        var closedByTheHost: Bool { lock.withLock { _closed } }

        func answer(_ result: Result<URL, Error>) {
            let continuation = lock.withLock {
                defer { waiting = nil }
                return waiting
            }
            continuation?.resume(with: result)
        }

        func pickFileToImport() async throws -> URL {
            try await withTaskCancellationHandler {
                try await withCheckedThrowingContinuation { continuation in
                    lock.withLock { waiting = continuation }
                }
            } onCancel: {
                lock.withLock { _closed = true }
                answer(.failure(BridgeFailure.cancelled))
            }
        }

        func pickExportDirectory() async throws -> URL { try await pickFileToImport() }
        func startAccessing(_ url: URL) -> Bool { true }
        func stopAccessing(_ url: URL) {}
    }

    /// A clock the test moves forward.
    private final class MovedClock: @unchecked Sendable {
        private let lock = NSLock()
        private var ahead: TimeInterval = 0
        func advance(_ seconds: TimeInterval) { lock.withLock { ahead += seconds } }
        func now() -> Date { Date().addingTimeInterval(lock.withLock { ahead }) }
    }

    /// An import with the longest deadline.
    private func importFrame() -> Data { frame("files.import", Self.importInput, timeoutMs: 300_000) }

    /// Replaces the listener with one that serves the Files adapter.
    private func startFilesHost() throws -> (picker: OpenPicker, clock: MovedClock) {
        let picker = OpenPicker()
        let clock = MovedClock()
        listener.beginShutdown()
        listener.finishShutdown()
        listener = BridgeListener(generation: 8, adapters: ["files.import": FilesAdapter(presenter: picker)],
                                  registrar: registrar,
                                  stagingRoot: root.appendingPathComponent("staging"),
                                  managedRoot: root.appendingPathComponent("managed"),
                                  ask: user.ask)
        listener.clock = clock.now
        try listener.start()
        return (picker, clock)
    }

    /// Starts an import and waits until its picker is open.
    private func openPicker() async throws
        -> (picker: OpenPicker, clock: MovedClock, answer: Task<BridgeJSON?, Error>) {
        let (picker, clock) = try startFilesHost()
        let line = importFrame()
        let answer = send(line)
        try await waitUntil("the picker did not open") { picker.isOpen }
        return (picker, clock, answer)
    }

    func testAFilePickedAfterTwoMinutesReachesTheGuest() async throws {
        let file = root.appendingPathComponent("late.txt")
        try Data("late".utf8).write(to: file)
        let (picker, clock, answer) = try await openPicker()

        clock.advance(150)
        // The listener looks at its clock every 0.1 s.
        try await Task.sleep(nanoseconds: 500_000_000)
        XCTAssertTrue(picker.isOpen, "the picker closed while the user still looked")
        picker.answer(.success(file))

        let reply = try await answer.value
        XCTAssertEqual(status(reply), "ok", "\(String(describing: reply))")
        XCTAssertEqual(reply?["result"]?["name"]?.stringValue, "late.txt")
        XCTAssertFalse(picker.closedByTheHost)
    }

    func testThePickerClosesAfterFiveMinutes() async throws {
        let (picker, clock, answer) = try await openPicker()

        clock.advance(300)

        let reply = try await answer.value
        XCTAssertEqual(status(reply), "error")
        XCTAssertEqual(reason(reply), "timeout")
        try await waitUntil("the picker stayed open") { picker.closedByTheHost && !picker.isOpen }
    }

    func testAClosedPickerAnswersAtOnce() async throws {
        let (picker, _, answer) = try await openPicker()

        picker.answer(.failure(BridgeFailure.cancelled))

        let reply = try await answer.value
        XCTAssertEqual(status(reply), "cancelled")
    }

    /// **Stop** in the chat ends `leg-bridge`, which closes its connection.
    func testAStoppedGuestClosesThePicker() async throws {
        let (picker, _) = try startFilesHost()
        let fd = try connect(to: listener.socketPath)
        let line = Array(importFrame()) + [0x0A]
        XCTAssertEqual(write(fd, line, line.count), line.count)
        try await waitUntil("the picker did not open") { picker.isOpen }

        close(fd)

        try await waitUntil("the picker stayed open") { picker.closedByTheHost && !picker.isOpen }
    }

    // MARK: The iSH hook

    func testTheHookOwnsOneGenerationAtATime() throws {
        var state = ish_bridge_socket_state()
        ish_bridge_socket_get_state(&state)
        try XCTSkipIf(state.registered != 0, "the app host has a bridge registered")

        XCTAssertEqual(ish_bridge_socket_register(41, String(repeating: "x", count: 104)), Int32(ISH_BRIDGE_SOCKET_PATH_TOO_LONG))
        XCTAssertEqual(ish_bridge_socket_register(41, "/tmp/lb-test/s"), Int32(ISH_BRIDGE_SOCKET_OK))
        defer { _ = ish_bridge_socket_unregister(41) }
        XCTAssertEqual(ish_bridge_socket_register(42, "/tmp/lb-other/s"), Int32(ISH_BRIDGE_SOCKET_BUSY))
        XCTAssertEqual(ish_bridge_socket_unregister(42), Int32(ISH_BRIDGE_SOCKET_STALE))
        ish_bridge_socket_get_state(&state)
        XCTAssertEqual(state.generation, 41)
        XCTAssertEqual(state.registered, 1)
        XCTAssertEqual(state.provisioned, 0)

        // Nothing is provisioned, so no socket maps onto the listener.
        var path = [CChar](repeating: 0, count: 104)
        XCTAssertEqual(ish_bridge_socket_connect_path(1, &path, path.count), 0)
        XCTAssertEqual(ish_bridge_socket_provision(), Int32(ISH_BRIDGE_SOCKET_NO_TASK), "provisioning needs a task")

        XCTAssertEqual(ish_bridge_socket_unregister(41), Int32(ISH_BRIDGE_SOCKET_OK))
        ish_bridge_socket_get_state(&state)
        XCTAssertEqual(state.registered, 0)
    }
}
