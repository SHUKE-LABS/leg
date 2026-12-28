import Foundation

/// The request of the user to import the guest root again.
///
/// The runtime mounts the guest root once per process, so the root cannot be
/// removed while the app that booted it runs. The request is kept until the
/// next time a root is provisioned before a boot, which is the next launch.
/// Only the guest root is removed: the provider item and the Shortcut
/// registrations stay.
enum GuestReset {
    static let defaultsKey = "guestResetRequested"

    static func isRequested(in defaults: UserDefaults = .standard) -> Bool {
        defaults.bool(forKey: defaultsKey)
    }

    static func request(in defaults: UserDefaults = .standard) {
        defaults.set(true, forKey: defaultsKey)
    }

    /// Removes the guest roots when a reset is pending or `forced`.
    ///
    /// The request is cleared after the removal, so a removal that failed is
    /// tried again at the next launch.
    static func perform(roots: URL, forced: Bool = false,
                        defaults: UserDefaults = .standard) throws {
        guard forced || isRequested(in: defaults) else { return }
        if FileManager.default.fileExists(atPath: roots.path) {
            try FileManager.default.removeItem(at: roots)
        }
        defaults.removeObject(forKey: defaultsKey)
    }
}
