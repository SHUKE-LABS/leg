import XCTest
@testable import LegHost

/// The reset of the guest the user asks for in About.
final class GuestResetTests: XCTestCase {
    private var defaults: UserDefaults!
    private var suite = ""
    private var support: URL!
    private var roots: URL!

    override func setUpWithError() throws {
        suite = "GuestResetTests-\(UUID().uuidString)"
        defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        support = FileManager.default.temporaryDirectory.appendingPathComponent(suite, isDirectory: true)
        roots = support.appendingPathComponent("roots", isDirectory: true)
        try makeRoot()
    }

    override func tearDownWithError() throws {
        try? FileManager.default.setAttributes([.posixPermissions: 0o755], ofItemAtPath: support.path)
        try? FileManager.default.removeItem(at: support)
        defaults.removePersistentDomain(forName: suite)
    }

    func testALaunchWithoutARequestKeepsTheRoot() throws {
        try GuestReset.perform(roots: roots, defaults: defaults)

        XCTAssertTrue(rootExists)
    }

    func testARequestIsUsedOnceAndRemovesOnlyTheRoots() throws {
        let neighbour = support.appendingPathComponent("neighbour")
        try Data("kept".utf8).write(to: neighbour)
        GuestReset.request(in: defaults)

        try GuestReset.perform(roots: roots, defaults: defaults)

        XCTAssertFalse(rootExists, "the root was not removed")
        XCTAssertTrue(FileManager.default.fileExists(atPath: neighbour.path))
        XCTAssertFalse(GuestReset.isRequested(in: defaults), "the request was kept")

        try makeRoot()
        try GuestReset.perform(roots: roots, defaults: defaults)
        XCTAssertTrue(rootExists, "the next launch removed the new root")
    }

    func testARequestSurvivesARemovalThatFailed() throws {
        GuestReset.request(in: defaults)
        try FileManager.default.setAttributes([.posixPermissions: 0o555], ofItemAtPath: support.path)

        XCTAssertThrowsError(try GuestReset.perform(roots: roots, defaults: defaults))
        XCTAssertTrue(GuestReset.isRequested(in: defaults), "the request was dropped")
    }

    /// Every text About lists as always bundled is in the app.
    func testTheAppCarriesTheTextsOfAbout() {
        for document in HostBundle.documents where document.id != "guest-notices" {
            XCTAssertFalse((document.text ?? "").isEmpty, "\(document.resource) is not in the app")
        }
    }

    private var rootExists: Bool {
        FileManager.default.fileExists(atPath: roots.appendingPathComponent("root.active").path)
    }

    private func makeRoot() throws {
        try FileManager.default.createDirectory(at: roots.appendingPathComponent("root.active"),
                                                withIntermediateDirectories: true)
    }
}
