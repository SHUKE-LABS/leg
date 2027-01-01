import Foundation

/// The request of the user to import the guest root again.
///
/// The runtime mounts the guest root once per process, so the root cannot be
/// removed while the app that booted it runs. The request is kept until the
/// next time a root is provisioned before a boot, which is the next launch.
/// Only the guest root and what the app keeps of sent photos are removed: the
/// provider item and the Shortcut registrations stay.
enum GuestReset {
    static let defaultsKey = "guestResetRequested"

    static func isRequested(in defaults: UserDefaults = .standard) -> Bool {
        defaults.bool(forKey: defaultsKey)
    }

    static func request(in defaults: UserDefaults = .standard) {
        defaults.set(true, forKey: defaultsKey)
    }

    /// Removes the guest roots and the records of sent photos when a reset is
    /// pending or `forced`.
    ///
    /// The request is cleared after the removal, so a removal that failed is
    /// tried again at the next launch.
    static func perform(roots: URL, sentPhotos: URL, forced: Bool = false,
                        defaults: UserDefaults = .standard) throws {
        guard forced || isRequested(in: defaults) else { return }
        for directory in [sentPhotos, roots] where FileManager.default.fileExists(atPath: directory.path) {
            try FileManager.default.removeItem(at: directory)
        }
        defaults.removeObject(forKey: defaultsKey)
    }
}
