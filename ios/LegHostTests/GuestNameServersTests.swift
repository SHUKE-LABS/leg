import XCTest
@testable import LegHost

/// The `/etc/resolv.conf` the host writes for the guest.
final class GuestNameServersTests: XCTestCase {
    private var root: URL!
    private var file: URL { root.appendingPathComponent("data/etc/resolv.conf") }

    override func setUpWithError() throws {
        root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        try FileManager.default.createDirectory(
            at: root.appendingPathComponent("data/etc"), withIntermediateDirectories: true)
    }

    override func tearDownWithError() throws {
        try FileManager.default.removeItem(at: root)
    }

    private func ipv4(_ text: String) -> sockaddr_storage {
        var storage = sockaddr_storage()
        withUnsafeMutableBytes(of: &storage) { bytes in
            var address = sockaddr_in()
            address.sin_len = UInt8(MemoryLayout<sockaddr_in>.size)
            address.sin_family = sa_family_t(AF_INET)
            XCTAssertEqual(inet_pton(AF_INET, text, &address.sin_addr), 1)
            bytes.storeBytes(of: address, as: sockaddr_in.self)
        }
        return storage
    }

    private func ipv6(_ text: String, scope: UInt32 = 0) -> sockaddr_storage {
        var storage = sockaddr_storage()
        withUnsafeMutableBytes(of: &storage) { bytes in
            var address = sockaddr_in6()
            address.sin6_len = UInt8(MemoryLayout<sockaddr_in6>.size)
            address.sin6_family = sa_family_t(AF_INET6)
            address.sin6_scope_id = scope
            XCTAssertEqual(inet_pton(AF_INET6, text, &address.sin6_addr), 1)
            bytes.storeBytes(of: address, as: sockaddr_in6.self)
        }
        return storage
    }

    // MARK: The text

    func testEveryUsableServerGetsALine() {
        let resolvers = GuestNameServers.Resolvers(servers: [
            ipv4("192.168.1.1"),
            ipv6("2606:4700:4700::1111"),
            ipv6("fe80::1", scope: 4),
        ])
        XCTAssertEqual(GuestNameServers.text(for: resolvers), """
            nameserver 192.168.1.1
            nameserver 2606:4700:4700::1111
            nameserver fe80::1%4

            """)
    }

    func testAServerTheGuestCannotUseIsLeftOut() {
        let unusable = [sockaddr_storage(), ipv6("fe80::1")]
        XCTAssertEqual(GuestNameServers.text(for: .init(servers: unusable + [ipv4("1.1.1.1")])),
                       "nameserver 1.1.1.1\n")
        XCTAssertNil(GuestNameServers.text(for: .init(servers: unusable, search: "lan")))
    }

    func testTheSearchDomainsComeFirst() {
        XCTAssertEqual(GuestNameServers.text(for: .init(servers: [ipv4("1.1.1.1")], search: "lan example.com")),
                       "search lan example.com\nnameserver 1.1.1.1\n")
    }

    // MARK: The file

    /// A root of an earlier build has no file. It gets one, and keeps the rest.
    func testARootWithoutTheFileGetsIt() async throws {
        let other = root.appendingPathComponent("data/etc/passwd")
        try Data("kept".utf8).write(to: other)
        var adopted: [String] = []
        let servers = GuestNameServers(
            activeRoot: root, adopt: { adopted.append($0); return true },
            read: { [self] in .init(servers: [ipv4("1.1.1.1")]) })

        await servers.update()

        XCTAssertEqual(try String(contentsOf: file, encoding: .utf8), "nameserver 1.1.1.1\n")
        XCTAssertEqual(adopted, ["/etc/resolv.conf"])
        XCTAssertEqual(try String(contentsOf: other, encoding: .utf8), "kept")
    }

    func testAChangeOfTheNetworkPathWritesTheNewServers() async throws {
        var current = [ipv4("192.168.1.1")]
        var watches = 0
        var pathChanged: (() -> Void)?
        let servers = GuestNameServers(
            activeRoot: root, adopt: { _ in true }, read: { .init(servers: current) },
            watchPath: { queue, changed in
                watches += 1
                pathChanged = { queue.sync(execute: changed) }
                return NSObject()
            })
        await servers.update()
        servers.followNetworkPath()
        servers.followNetworkPath()
        XCTAssertEqual(watches, 1)

        current = [ipv6("2001:db8::53")]
        pathChanged?()
        XCTAssertEqual(try String(contentsOf: file, encoding: .utf8), "nameserver 2001:db8::53\n")

        // Between two networks iOS has no server: the last ones stay.
        current = []
        pathChanged?()
        XCTAssertEqual(try String(contentsOf: file, encoding: .utf8), "nameserver 2001:db8::53\n")
    }

    /// The simulator has the name servers of its Mac.
    func testTheSystemReportsAServer() {
        XCTAssertNotNil(GuestNameServers.text(for: GuestNameServers.systemResolvers()))
    }
}
