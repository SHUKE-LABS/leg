import Foundation
import Network

/// Keeps `/etc/resolv.conf` of the guest on the name servers iOS uses.
///
/// Without the file the C library of the guest asks `127.0.0.1`, where nothing
/// answers. It reads the file at every lookup, so a guest that runs follows a
/// new file at once.
///
/// The queue does all the work, and only the owner sets the watch.
final class GuestNameServers: @unchecked Sendable {
    static let guestPath = "/etc/resolv.conf"

    /// What iOS reports.
    struct Resolvers {
        var servers: [sockaddr_storage] = []
        var search = ""
    }

    /// Calls the closure on the queue after every change of the network path,
    /// for as long as the returned object lives.
    typealias PathWatcher = (DispatchQueue, @escaping () -> Void) -> AnyObject

    private let file: URL
    private let read: () -> Resolvers
    private let adopt: (String) -> Bool
    private let watchPath: PathWatcher
    /// Every write runs on this queue, so an older list never replaces a newer
    /// one.
    private let queue = DispatchQueue(label: "leghost.guest-name-servers", qos: .userInitiated)
    private var watch: AnyObject?

    /// - Parameters:
    ///   - activeRoot: the active guest root.
    ///   - adopt: makes a file the host wrote visible to the guest.
    init(activeRoot: URL, adopt: @escaping (String) -> Bool,
         read: @escaping () -> Resolvers = GuestNameServers.systemResolvers,
         watchPath: @escaping PathWatcher = GuestNameServers.watchSystemPath) {
        file = activeRoot.appendingPathComponent("data" + Self.guestPath)
        self.adopt = adopt
        self.read = read
        self.watchPath = watchPath
    }

    /// Writes the file, and returns when it is written.
    func update() async {
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            queue.async {
                self.write()
                continuation.resume()
            }
        }
    }

    /// Writes the file again after every change of the network path. A second
    /// call changes nothing.
    func followNetworkPath() {
        guard watch == nil else { return }
        watch = watchPath(queue) { [weak self] in self?.write() }
    }

    /// Without a name server the file stays as it is: the next change of the
    /// path tries again. A failure does not stop the session, and the log gets
    /// no address.
    private func write() {
        guard let text = Self.text(for: read()) else { return }
        do {
            try Data(text.utf8).write(to: file, options: .atomic)
        } catch {
            NSLog("[LegHost] the name servers of the guest could not be written: error %ld",
                  (error as NSError).code)
            return
        }
        if !adopt(Self.guestPath) {
            NSLog("[LegHost] the guest cannot see its name servers")
        }
    }

    // MARK: - The text of the file

    /// The text of the file, or nil when there is no server to name.
    static func text(for resolvers: Resolvers) -> String? {
        let servers = resolvers.servers.compactMap(address)
        guard !servers.isEmpty else { return nil }
        let search = resolvers.search.isEmpty ? [] : ["search \(resolvers.search)"]
        return (search + servers.map { "nameserver \($0)" }).joined(separator: "\n") + "\n"
    }

    /// The address as the C library of the guest reads it, or nil for one it
    /// cannot use.
    ///
    /// The guest does not know the interfaces of iOS by name, so the scope of a
    /// link-local address is its number. Without a scope such an address
    /// reaches nothing.
    static func address(of server: sockaddr_storage) -> String? {
        var text = [CChar](repeating: 0, count: Int(INET6_ADDRSTRLEN))
        switch Int32(server.ss_family) {
        case AF_INET:
            var address = withUnsafeBytes(of: server) { $0.load(as: sockaddr_in.self) }.sin_addr
            guard inet_ntop(AF_INET, &address, &text, socklen_t(text.count)) != nil else { return nil }
            return String(cString: text)
        case AF_INET6:
            let socketAddress = withUnsafeBytes(of: server) { $0.load(as: sockaddr_in6.self) }
            var address = socketAddress.sin6_addr
            guard inet_ntop(AF_INET6, &address, &text, socklen_t(text.count)) != nil else { return nil }
            let isLinkLocal = withUnsafeBytes(of: address) { $0[0] == 0xfe && $0[1] & 0xc0 == 0x80 }
            guard isLinkLocal else { return String(cString: text) }
            guard socketAddress.sin6_scope_id != 0 else { return nil }
            return "\(String(cString: text))%\(socketAddress.sin6_scope_id)"
        default:
            return nil
        }
    }

    // MARK: - The device

    static func systemResolvers() -> Resolvers {
        var servers = [sockaddr_storage](repeating: sockaddr_storage(), count: 8)
        // The guest ignores a line that is longer than 255 bytes.
        var search = [CChar](repeating: 0, count: 240)
        let count = guest_resolver_read(&servers, Int32(servers.count), &search, search.count)
        return Resolvers(servers: Array(servers.prefix(Int(count))), search: String(cString: search))
    }

    static func watchSystemPath(queue: DispatchQueue, changed: @escaping () -> Void) -> AnyObject {
        let monitor = NWPathMonitor()
        monitor.pathUpdateHandler = { _ in changed() }
        monitor.start(queue: queue)
        return monitor
    }
}
