import Darwin
import XCTest
@testable import LegHost

/// The loopback fixture of the unreachable scenario.
///
/// The scenario holds its port without listening on it, so no other process
/// can take the port and the guest cannot connect to it.
final class LoopbackFixtureTests: XCTestCase {
    /// The port of the fixture is taken until the fixture stops.
    func testTheUnreachableScenarioHoldsItsPortUntilItStops() throws {
        let fixture = LoopbackFixture(scenario: .unreachable, expectedAPIKey: "fixture-key")
        try fixture.start()
        let port = fixture.port
        XCTAssertNotEqual(port, 0, "the fixture did not get a port")

        // The port is taken for the whole window: every bind of it fails.
        XCTAssertTrue(bindFailsThroughout(port, window: 1.5),
                      "the port of the fixture was free")

        // No connection succeeds: the fixture never listens on the port.
        XCTAssertFalse(connectSucceeds(port, timeout: 0.5),
                       "the port of the fixture accepted a connection")

        fixture.stop()
        XCTAssertNoThrow(try bindLoopback(port),
                          "the port stayed taken after the fixture stopped")
    }

    // MARK: - Helpers

    /// The failures of the sockets of the test.
    private enum SocketFailure: Error {
        case noSocket
        case taken
    }

    /// Binds the loopback port, or fails when the port is taken.
    private func bindLoopback(_ port: UInt16) throws {
        let descriptor = socket(AF_INET, SOCK_STREAM, 0)
        guard descriptor >= 0 else { throw SocketFailure.noSocket }
        defer { Darwin.close(descriptor) }
        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = UInt16(bigEndian: port)
        address.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
        let bound = withUnsafePointer(to: &address) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.bind(descriptor, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        guard bound == 0 else { throw SocketFailure.taken }
    }

    /// Reports whether the bind of the port fails for the whole window.
    ///
    /// The window is short: the port of the fixture stays taken, so every
    /// bind of it fails.
    private func bindFailsThroughout(_ port: UInt16, window: TimeInterval) -> Bool {
        let deadline = Date().addingTimeInterval(window)
        while true {
            if (try? bindLoopback(port)) != nil {
                // The bind succeeded, so the port was free.
                return false
            }
            guard Date() < deadline else { return true }
            usleep(100_000)
        }
    }

    /// Reports whether a connection to the port succeeds.
    ///
    /// The connect is non-blocking with a short poll, so the test does not
    /// wait for the timeout of the kernel.
    private func connectSucceeds(_ port: UInt16, timeout: TimeInterval) -> Bool {
        let descriptor = socket(AF_INET, SOCK_STREAM, 0)
        guard descriptor >= 0 else { return false }
        defer { Darwin.close(descriptor) }
        let flags = fcntl(descriptor, F_GETFL, 0)
        guard flags >= 0, fcntl(descriptor, F_SETFL, flags | O_NONBLOCK) >= 0 else {
            return false
        }
        var address = sockaddr_in()
        address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
        address.sin_family = sa_family_t(AF_INET)
        address.sin_port = UInt16(bigEndian: port)
        address.sin_addr = in_addr(s_addr: inet_addr("127.0.0.1"))
        let connected = withUnsafePointer(to: &address) { pointer in
            pointer.withMemoryRebound(to: sockaddr.self, capacity: 1) {
                Darwin.connect(descriptor, $0, socklen_t(MemoryLayout<sockaddr_in>.size))
            }
        }
        if connected == 0 { return true }
        guard errno == EINPROGRESS else { return false }
        var watched = pollfd(fd: descriptor, events: Int16(POLLOUT), revents: 0)
        guard poll(&watched, 1, Int32(timeout * 1000)) > 0 else { return false }
        var failure: Int32 = 0
        var length = socklen_t(MemoryLayout<Int32>.size)
        guard getsockopt(descriptor, SOL_SOCKET, SO_ERROR, &failure, &length) == 0 else {
            return false
        }
        return failure == 0
    }
}
