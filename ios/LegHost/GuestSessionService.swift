import Foundation

/// Why the session API of the guest gave no answer.
enum GuestSessionError: Error, Equatable {
    /// No guest session runs, or the session runs another program than
    /// `leg-tui`.
    case notRunning
    /// The runtime could not start `leg-web`. The value is its error code.
    case startFailed(Int)
    /// `leg-web` did not report its address in time.
    case startTimedOut
    /// `leg-web` ended. The value is its wait status.
    case exited(Int)
    /// `leg-web` refused the token.
    case unauthorized
    /// `leg-web` refused the request.
    case api(status: Int, code: String)
    /// The connection failed or the answer did not come in time.
    case transport(URLError.Code)
    /// The answer has another form than the API of the pinned `leg-web`.
    case invalidResponse
}

/// The address of `leg-web` and the token it accepts.
///
/// The token stays in memory. The descriptions leave it out, so a log line or
/// a test failure that prints the value does not show it.
struct GuestSessionEndpoint: Equatable, CustomStringConvertible, CustomDebugStringConvertible {
    let port: Int
    let token: String

    var origin: String { "http://127.0.0.1:\(port)" }
    var description: String { origin }
    var debugDescription: String { origin }

    /// Reads the line `leg-web` prints its launch URL on. Every other line is
    /// nil.
    init?(launchLine line: String) {
        let prefix = "Open this one-time launch URL: "
        guard line.hasPrefix(prefix),
              let url = URLComponents(string: String(line.dropFirst(prefix.count))),
              url.scheme == "http", url.host == "127.0.0.1", let port = url.port,
              let token = url.fragment, !token.isEmpty else { return nil }
        self.port = port
        self.token = token
    }
}

/// Runs `leg-web` next to the terminal session and knows how to reach it.
///
/// The service starts and stops with the guest session. A failure stays here:
/// the terminal does not depend on it.
@MainActor
final class GuestSessionService {
    /// Starts the program and returns the status of the start and the read end
    /// of its output. It calls `exited` with the wait status, once, when a
    /// program that started ends.
    typealias Launch = (_ exited: @escaping (Int) -> Void) -> (status: Int, output: Int32)

    private enum State {
        case starting
        case ready(GuestSessionEndpoint)
        case failed(GuestSessionError)
    }

    private var state = State.failed(.notRunning)
    /// The callers that wait for the start.
    private var waiters: [CheckedContinuation<GuestSessionEndpoint, Error>] = []
    /// The number of the run. A report of an earlier run is ignored.
    private var run = 0
    private var launching: Task<Void, Never>?
    private var output: GuestServiceOutput?

    /// Why the service cannot be reached, or nil.
    var failure: GuestSessionError? {
        guard case .failed(let error) = state else { return nil }
        return error
    }

    /// Starts the program. The callers of `endpoint` get an error when it does
    /// not report its address within `timeout` seconds. An address that comes
    /// later still counts.
    func start(timeout: TimeInterval = 10, launch: @escaping Launch) {
        run += 1
        let run = self.run
        settle(.starting)
        launching = Task { [weak self] in
            let exited: (Int) -> Void = { [weak self] status in
                Task { @MainActor in self?.report(.failed(.exited(status)), of: run) }
            }
            let (status, descriptor) = await withCheckedContinuation { continuation in
                DispatchQueue.global(qos: .userInitiated).async {
                    continuation.resume(returning: launch(exited))
                }
            }
            guard let self else {
                if status >= 0 { Darwin.close(descriptor) }
                return
            }
            guard status >= 0 else {
                self.report(.failed(.startFailed(status)), of: run)
                return
            }
            self.output = GuestServiceOutput(descriptor: descriptor) { [weak self] endpoint in
                Task { @MainActor in self?.report(.ready(endpoint), of: run) }
            }
        }
        Task { [weak self] in
            try? await Task.sleep(nanoseconds: UInt64(timeout * 1_000_000_000))
            guard let self, case .starting = self.state else { return }
            self.report(.failed(.startTimedOut), of: run)
        }
    }

    /// Takes what a run reports. An end is final: the address of a program
    /// that ended can arrive after its exit.
    private func report(_ state: State, of run: Int) {
        guard run == self.run else { return }
        if case .failed(.exited) = self.state { return }
        settle(state)
    }

    /// Lets the program go. The stop of the guest session ends it, so this
    /// returns only when no start is under way anymore.
    func stop() async {
        run += 1
        settle(.failed(.notRunning))
        await launching?.value
        launching = nil
        output?.close()
        output = nil
    }

    /// The address of the running program. During a start it waits for the
    /// address.
    func endpoint() async throws -> GuestSessionEndpoint {
        switch state {
        case .ready(let endpoint): return endpoint
        case .failed(let error): throw error
        case .starting: return try await withCheckedThrowingContinuation { waiters.append($0) }
        }
    }

    private func settle(_ state: State) {
        self.state = state
        let result: Result<GuestSessionEndpoint, Error>
        switch state {
        case .starting: return
        case .ready(let endpoint): result = .success(endpoint)
        case .failed(let error): result = .failure(error)
        }
        let waiting = waiters
        waiters = []
        waiting.forEach { $0.resume(with: result) }
    }
}

/// Drains the output of `leg-web`.
///
/// The output holds the token, so it is read in memory and dropped. The reader
/// goes on after the address: a pipe that is full would stop `leg-web`.
private final class GuestServiceOutput {
    /// More text than the lines of a start hold.
    private static let lineLimit = 16 * 1024
    private let source: DispatchSourceRead

    init(descriptor: Int32, found: @escaping (GuestSessionEndpoint) -> Void) {
        source = DispatchSource.makeReadSource(
            fileDescriptor: descriptor, queue: DispatchQueue(label: "com.shukelabs.leg.session-service"))
        var line: [UInt8] = []
        var isFound = false
        source.setEventHandler { [source] in
            var buffer = [UInt8](repeating: 0, count: 4096)
            let count = read(descriptor, &buffer, buffer.count)
            guard count > 0 else {
                if count == 0 || errno != EINTR { source.cancel() }
                return
            }
            guard !isFound else { return }
            for byte in buffer[..<count] {
                if byte == UInt8(ascii: "\n") {
                    if let endpoint = GuestSessionEndpoint(launchLine: String(decoding: line, as: UTF8.self)) {
                        isFound = true
                        line = []
                        found(endpoint)
                        return
                    }
                    line = []
                } else if byte != 0, line.count < Self.lineLimit {
                    // The stop of the guest writes NUL bytes into its pipes.
                    line.append(byte)
                }
            }
        }
        source.setCancelHandler { Darwin.close(descriptor) }
        source.resume()
    }

    func close() { source.cancel() }
}

extension GuestSessionService {
    /// Holds the report of an exit for the C callback of the runtime.
    private final class ExitReport {
        let send: (Int) -> Void
        init(_ send: @escaping (Int) -> Void) { self.send = send }
    }

    /// Starts `program` in the guest, next to the session that runs.
    nonisolated static func guestLaunch(program: String, arguments: [String],
                                        environment: [String]) -> Launch {
        { exited in
            // The runtime calls back once for a program that started, so the
            // callback releases the report.
            let report = Unmanaged.passRetained(ExitReport(exited))
            guest_runtime_set_service_exit_notify({ status, context in
                guard let context else { return }
                Unmanaged<ExitReport>.fromOpaque(context).takeRetainedValue().send(Int(status))
            }, report.toOpaque())
            var descriptor: Int32 = -1
            let storage = CStringStorage()
            let status = withExtendedLifetime(storage) {
                guest_runtime_start_service(storage.cString(program),
                                            storage.cBuffer(arguments.joined(separator: "\0") + "\0"),
                                            arguments.count,
                                            storage.cBuffer(environment.joined(separator: "\0") + "\0"),
                                            &descriptor)
            }
            if status < 0 {
                guest_runtime_set_service_exit_notify(nil, nil)
                report.release()
            }
            return (Int(status), descriptor)
        }
    }
}
