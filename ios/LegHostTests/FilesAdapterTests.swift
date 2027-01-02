import OSLog
import XCTest
@testable import LegHost

/// A scratch tree for one adapter test: a Files provider, a folder to
/// export to, the guest home with its managed root, and the operation's
/// staging directory.
final class BridgeAdapterScratch {
    let root: URL
    let provider: URL
    let outside: URL
    let picked: URL
    let guestHome: URL
    let managedRoot: URL
    let staging: URL

    init() throws {
        root = FileManager.default.temporaryDirectory
            .appendingPathComponent("bridge-adapter-\(UUID().uuidString)", isDirectory: true)
        provider = root.appendingPathComponent("Provider", isDirectory: true)
        outside = root.appendingPathComponent("Outside", isDirectory: true)
        picked = root.appendingPathComponent("Picked", isDirectory: true)
        guestHome = root.appendingPathComponent("data/root", isDirectory: true)
        managedRoot = guestHome.appendingPathComponent(".local/share/leg/bridge", isDirectory: true)
        staging = root.appendingPathComponent("Caches/LegHost/BridgeStaging/g1/op1", isDirectory: true)
        for directory in [provider, outside, picked, guestHome] {
            try FileManager.default.createDirectory(at: directory, withIntermediateDirectories: true)
        }
    }

    deinit {
        try? FileManager.default.removeItem(at: root)
    }

    /// The managed copies the operations gave the guest, by copy id.
    private(set) var published: [String] = []
    /// Whether giving the guest a managed copy fails.
    var publishFails = false

    var context: BridgeOperationContext {
        BridgeOperationContext(generation: "g1", operationID: "op1", deadline: Date().addingTimeInterval(30),
                               paths: BridgeOperationPaths(staging: staging, managedRoot: managedRoot),
                               publishManagedCopy: { [unowned self] copyID in
                                   if publishFails {
                                       throw BridgeFailure.error("io_failure", "the guest could not be given the copy")
                                   }
                                   published.append(copyID)
                               })
    }

    @discardableResult
    func write(_ text: String, to url: URL) throws -> URL {
        try FileManager.default.createDirectory(at: url.deletingLastPathComponent(), withIntermediateDirectories: true)
        try Data(text.utf8).write(to: url)
        return url
    }

    func contents(of directory: URL) -> [String] {
        ((try? FileManager.default.contentsOfDirectory(atPath: directory.path)) ?? []).sorted()
    }

    func exists(_ url: URL) -> Bool {
        FileManager.default.fileExists(atPath: url.path)
    }

    /// Whether the managed root holds no copy.
    var managedRootIsEmpty: Bool { contents(of: managedRoot).isEmpty }
}

/// Runs an adapter call and returns what it answered.
func bridgeOutcome(_ body: () async throws -> BridgeJSON) async -> Result<BridgeJSON, BridgeFailure> {
    do {
        return .success(try await body())
    } catch let failure as BridgeFailure {
        return .failure(failure)
    } catch {
        return .failure(.error("unexpected_error", "\(error)"))
    }
}

extension Result where Failure == BridgeFailure {
    var value: Success? {
        if case .success(let value) = self { return value }
        return nil
    }

    var failure: BridgeFailure? {
        if case .failure(let failure) = self { return failure }
        return nil
    }
}

/// Notes the claims other coordinators make on an item.
private final class ClaimWatcher: NSObject, NSFilePresenter {
    let presentedItemURL: URL?
    let presentedItemOperationQueue = OperationQueue()
    private let lock = NSLock()
    private var count = 0

    init(_ url: URL) {
        presentedItemURL = url
        presentedItemOperationQueue.maxConcurrentOperationCount = 1
    }

    var readers: Int {
        lock.lock()
        defer { lock.unlock() }
        return count
    }

    func relinquishPresentedItem(toReader reader: @escaping ((() -> Void)?) -> Void) {
        lock.lock()
        count += 1
        lock.unlock()
        reader(nil)
    }
}

/// Records the URLs this process hands to `NSFileCoordinator`, which are the
/// ones iOS writes to the log, until `stop`.
private final class CoordinationRecorder {
    private typealias Coordinate = @convention(c) (AnyObject, Selector, NSURL, UInt, UnsafeRawPointer?, UnsafeRawPointer) -> Void

    private let lock = NSLock()
    private var recorded: [URL] = []
    private var originals: [(method: Method, implementation: IMP)] = []

    init() throws {
        for selector in [#selector(NSFileCoordinator.coordinate(readingItemAt:options:error:byAccessor:)),
                         #selector(NSFileCoordinator.coordinate(writingItemAt:options:error:byAccessor:))] {
            let method = try XCTUnwrap(class_getInstanceMethod(NSFileCoordinator.self, selector))
            let original = method_getImplementation(method)
            let coordinate = unsafeBitCast(original, to: Coordinate.self)
            let record: @convention(block) (AnyObject, NSURL, UInt, UnsafeRawPointer?, UnsafeRawPointer) -> Void = {
                [weak self] coordinator, url, options, error, accessor in
                self?.add(url as URL)
                coordinate(coordinator, selector, url, options, error, accessor)
            }
            method_setImplementation(method, imp_implementationWithBlock(record))
            originals.append((method, original))
        }
    }

    var urls: [URL] {
        lock.lock()
        defer { lock.unlock() }
        return recorded
    }

    func stop() {
        originals.forEach { method_setImplementation($0.method, $0.implementation) }
        originals = []
    }

    private func add(_ url: URL) {
        lock.lock()
        recorded.append(url)
        lock.unlock()
    }
}

/// The texts of the app in one language, for an adapter that asks the user.
func bridgeTexts(_ language: String) throws -> Bundle {
    let path = try XCTUnwrap(Bundle.main.path(forResource: language, ofType: "lproj"), language)
    return try XCTUnwrap(Bundle(path: path))
}

/// The Files adapter: picker-only import into the managed layout, export of
/// a managed copy, descriptor-relative containment, and the no-replace
/// commit.
final class FilesAdapterTests: XCTestCase {
    private var scratch: BridgeAdapterScratch!
    private var presenter: FixtureDocumentPresenter!
    private var adapter: FilesAdapter!

    override func setUpWithError() throws {
        scratch = try BridgeAdapterScratch()
        presenter = FixtureDocumentPresenter(importScopeRoot: scratch.provider)
        adapter = FilesAdapter(presenter: presenter)
    }

    override func tearDown() {
        adapter = nil
        presenter = nil
        scratch = nil
    }

    private func importFile() async -> Result<BridgeJSON, BridgeFailure> {
        await bridgeOutcome { try await adapter.perform(.filesImport, context: scratch.context) }
    }

    private func export(_ relativePath: String, filename: String? = nil) async -> Result<BridgeJSON, BridgeFailure> {
        let parts = relativePath.split(separator: "/", maxSplits: 1).map(String.init)
        let input = FilesExportInput(copyID: parts[0], name: parts.count > 1 ? parts[1] : "", filename: filename)
        return await bridgeOutcome { try await adapter.perform(.filesExport(input), context: scratch.context) }
    }

    /// Asserts a refusal that read nothing, staged nothing, and wrote nothing.
    private func assertRefused(_ result: Result<BridgeJSON, BridgeFailure>, _ status: BridgeReplyStatus,
                               _ reason: String, file: StaticString = #filePath, line: UInt = #line) {
        XCTAssertNil(result.value, file: file, line: line)
        XCTAssertEqual(result.failure?.status, status, file: file, line: line)
        XCTAssertEqual(result.failure?.reason, reason, file: file, line: line)
        XCTAssertEqual(adapter.sourceReads, 0, "the source was read", file: file, line: line)
        XCTAssertEqual(adapter.stagedOperations, 0, "content was staged", file: file, line: line)
        XCTAssertFalse(scratch.exists(scratch.staging), file: file, line: line)
        XCTAssertTrue(scratch.managedRootIsEmpty, file: file, line: line)
    }

    // MARK: - Import

    func testAnImportCopiesThePickedFileIntoTheManagedLayout() async throws {
        presenter.importURL = try scratch.write("report body", to: scratch.provider.appendingPathComponent("Docs/report.pdf"))

        let result = await importFile()

        let value = try XCTUnwrap(result.value, "\(String(describing: result.failure))")
        XCTAssertEqual(value.keys, ["copy_id", "relative_path", "name", "content_type", "size_bytes", "sha256"])
        let copyID = try XCTUnwrap(value["copy_id"]?.stringValue)
        XCTAssertTrue(BridgeValidation.isGeneratedID(copyID))
        XCTAssertEqual(value["relative_path"]?.stringValue, "\(copyID)/report.pdf")
        XCTAssertEqual(value["name"]?.stringValue, "report.pdf")
        XCTAssertEqual(value["content_type"]?.stringValue, "application/pdf")
        XCTAssertEqual(value["size_bytes"]?.integerValue, 11)
        XCTAssertEqual(value["sha256"]?.stringValue, BridgeCanonicalJSON.sha256Hex(Data("report body".utf8)))
        let copy = scratch.managedRoot.appendingPathComponent("\(copyID)/report.pdf")
        XCTAssertEqual(try String(contentsOf: copy), "report body")
        XCTAssertFalse(scratch.exists(scratch.staging), "the staging directory was left behind")
        XCTAssertEqual(presenter.openScopes, 0, "the security scope was left open")
        XCTAssertEqual(scratch.published, [copyID], "the guest was not given the copy")
    }

    func testACopyTheGuestCannotBeGivenIsRemoved() async throws {
        presenter.importURL = try scratch.write("body", to: scratch.provider.appendingPathComponent("a.txt"))
        scratch.publishFails = true

        let result = await importFile()

        XCTAssertEqual(result.failure?.status, .error)
        XCTAssertEqual(result.failure?.reason, "io_failure")
        XCTAssertTrue(scratch.managedRootIsEmpty, "a copy the guest cannot see was left behind")
        XCTAssertFalse(scratch.exists(scratch.staging))
    }

    func testAnImportThenAnExportRoundTripsTheRelativePath() async throws {
        presenter.importURL = try scratch.write("round trip", to: scratch.provider.appendingPathComponent("notes.txt"))
        presenter.exportDirectory = scratch.picked
        let importResult = await importFile()
        let imported = try XCTUnwrap(importResult.value)
        let relativePath = try XCTUnwrap(imported["relative_path"]?.stringValue)

        let result = await export(relativePath)

        let value = try XCTUnwrap(result.value, "\(String(describing: result.failure))")
        XCTAssertEqual(value.keys, ["export_id", "name", "content_type", "size_bytes", "sha256"])
        XCTAssertTrue(BridgeValidation.isGeneratedID(try XCTUnwrap(value["export_id"]?.stringValue)))
        XCTAssertEqual(value["name"]?.stringValue, "notes.txt")
        XCTAssertEqual(value["content_type"]?.stringValue, "text/plain")
        XCTAssertEqual(value["sha256"]?.stringValue, imported["sha256"]?.stringValue)
        XCTAssertEqual(try String(contentsOf: scratch.picked.appendingPathComponent("notes.txt")), "round trip")
        XCTAssertEqual(scratch.contents(of: scratch.picked), ["notes.txt"])
        XCTAssertFalse(scratch.exists(scratch.staging))
    }

    func testAnImportRefusesASymlinkedParentBeforeAnyRead() async throws {
        try scratch.write("secret", to: scratch.outside.appendingPathComponent("secret.txt"))
        try FileManager.default.createSymbolicLink(at: scratch.provider.appendingPathComponent("Link"),
                                                   withDestinationURL: scratch.outside)
        presenter.importURL = scratch.provider.appendingPathComponent("Link/secret.txt")

        assertRefused(await importFile(), .denied, "invalid_selection")
    }

    func testAnImportRefusesAFileOutsideTheScope() async throws {
        presenter.importURL = try scratch.write("secret", to: scratch.outside.appendingPathComponent("secret.txt"))

        assertRefused(await importFile(), .denied, "invalid_selection")
    }

    func testAnImportRefusesAParentComponentThatEscapesTheScope() async throws {
        try scratch.write("secret", to: scratch.outside.appendingPathComponent("secret.txt"))
        try FileManager.default.createDirectory(at: scratch.provider.appendingPathComponent("Docs"),
                                                withIntermediateDirectories: true)
        presenter.importURL = URL(fileURLWithPath: scratch.provider.path + "/Docs/../../Outside/secret.txt")

        assertRefused(await importFile(), .denied, "invalid_selection")
    }

    func testAnImportRefusesALinkAndADirectory() async throws {
        let target = try scratch.write("body", to: scratch.provider.appendingPathComponent("Docs/real.txt"))
        let link = scratch.provider.appendingPathComponent("link.txt")
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: target)
        for url in [link, scratch.provider.appendingPathComponent("Docs")] {
            presenter.importURL = url
            assertRefused(await importFile(), .denied, "invalid_selection")
        }
    }

    func testAnImportRefusesAProviderWithoutAScopeRoot() async throws {
        presenter.importURL = try scratch.write("body", to: scratch.provider.appendingPathComponent("a.txt"))
        presenter.importScopeRoot = nil

        assertRefused(await importFile(), .denied, "invalid_selection")
    }

    /// The live picker grants the picked file alone, so the file is its own
    /// scope root.
    @MainActor
    func testThePickedFileIsTheScopeOfTheLivePicker() {
        let url = URL(fileURLWithPath: "/private/var/mobile/Library/Mobile Documents/a.txt")
        XCTAssertEqual(LiveDocumentPresenter().scopeRoot(for: url), url)
    }

    func testAnImportCopiesAFileThatIsItsOwnScope() async throws {
        let url = try scratch.write("item scope", to: scratch.provider.appendingPathComponent("Docs/item.txt"))
        presenter.importURL = url
        presenter.importScopeRoot = url

        let result = await importFile()

        let value = try XCTUnwrap(result.value, "\(String(describing: result.failure))")
        XCTAssertEqual(value["sha256"]?.stringValue, BridgeCanonicalJSON.sha256Hex(Data("item scope".utf8)))
    }

    func testAnImportRefusesAFileThatIsItsOwnScopeBehindALink() async throws {
        try scratch.write("secret", to: scratch.outside.appendingPathComponent("secret.txt"))
        try FileManager.default.createSymbolicLink(at: scratch.provider.appendingPathComponent("Link"),
                                                   withDestinationURL: scratch.outside)
        let url = scratch.provider.appendingPathComponent("Link/secret.txt")
        presenter.importURL = url
        presenter.importScopeRoot = url

        assertRefused(await importFile(), .denied, "invalid_selection")
    }

    func testAnImportRefusesAFileThatIsItsOwnScopeAndALink() async throws {
        let target = try scratch.write("secret", to: scratch.outside.appendingPathComponent("secret.txt"))
        let link = scratch.provider.appendingPathComponent("link.txt")
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: target)
        presenter.importURL = link
        presenter.importScopeRoot = link

        assertRefused(await importFile(), .denied, "invalid_selection")
    }

    func testAnImportRefusesAScopeRootBehindALink() async throws {
        try scratch.write("secret", to: scratch.outside.appendingPathComponent("secret.txt"))
        let link = scratch.provider.appendingPathComponent("Link")
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: scratch.outside)
        presenter.importURL = link.appendingPathComponent("secret.txt")
        presenter.importScopeRoot = link

        assertRefused(await importFile(), .denied, "invalid_selection")
    }

    func testAnImportRefusesAnUnsafeName() async throws {
        presenter.importURL = try scratch.write("body", to: scratch.provider.appendingPathComponent(" leading.txt"))

        assertRefused(await importFile(), .denied, "invalid_selection")
    }

    func testAnImportRefusesAnOversizedSourceBeforeAnyRead() async throws {
        presenter.importURL = try scratch.write("0123456789", to: scratch.provider.appendingPathComponent("big.bin"))
        adapter.transferLimit = 4

        assertRefused(await importFile(), .error, "size_limit")
    }

    func testAClosedPickerIsACancellation() async throws {
        presenter.importURL = nil

        assertRefused(await importFile(), .cancelled, "cancelled")
    }

    func testARevokedScopeIsUnavailable() async throws {
        presenter.importURL = try scratch.write("body", to: scratch.provider.appendingPathComponent("a.txt"))
        presenter.grantsAccess = false

        assertRefused(await importFile(), .unavailable, "permission_revoked")
    }

    func testAManagedDestinationThatAppearsBeforeTheCommitIsNotReplaced() async throws {
        presenter.importURL = try scratch.write("new body", to: scratch.provider.appendingPathComponent("a.txt"))
        var raced: URL?
        adapter.beforeCommit = { destination in
            raced = destination
            try? Data("old body".utf8).write(to: destination)
        }

        let result = await importFile()

        XCTAssertEqual(result.failure?.status, .denied)
        XCTAssertEqual(result.failure?.reason, "duplicate_destination")
        let destination = try XCTUnwrap(raced)
        XCTAssertEqual(try String(contentsOf: destination), "old body")
        XCTAssertEqual(scratch.contents(of: destination.deletingLastPathComponent()), ["a.txt"])
        XCTAssertFalse(scratch.exists(scratch.staging))
    }

    // MARK: - Export

    func testTheReviewNamesTheFileAndItsCopyInBothLanguagesAndOpensNoPicker() async throws {
        try scratch.write("body", to: scratch.managedRoot.appendingPathComponent("abc/a.txt"))
        let english = FilesAdapter(presenter: presenter, texts: try bridgeTexts("en"))
        let chinese = FilesAdapter(presenter: presenter, texts: try bridgeTexts("zh-Hans"))
        for (filename, name) in [(nil, "a.txt"), ("b.txt", "b.txt")] as [(String?, String)] {
            let request = BridgeCapabilityRequest.filesExport(
                FilesExportInput(copyID: "abc", name: "a.txt", filename: filename))

            let inEnglish = try await english.review(request, context: scratch.context)
            XCTAssertEqual(inEnglish, BridgeReview(
                title: "Save a copy?",
                message: "Save a copy of leg's file abc/a.txt as \(name) in a folder you pick in Files."))
            let inChinese = try await chinese.review(request, context: scratch.context)
            XCTAssertEqual(inChinese, BridgeReview(
                title: "存储副本？",
                message: "将 leg 的文件 abc/a.txt 的副本以 \(name) 为名，存储到你在“文件”中选择的文件夹。"))
        }
        XCTAssertEqual(presenter.picks, 0)
        XCTAssertEqual(english.sourceReads + chinese.sourceReads, 0)
        XCTAssertFalse(scratch.exists(scratch.staging))
    }

    func testAFileThatCannotBeExportedIsNotPutToTheUser() async throws {
        let missing = BridgeCapabilityRequest.filesExport(FilesExportInput(copyID: "abc", name: "a.txt", filename: nil))
        do {
            _ = try await adapter.review(missing, context: scratch.context)
            XCTFail("a missing copy was put to the user")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error.reason, "invalid_selection")
        }

        try scratch.write("0123456789", to: scratch.managedRoot.appendingPathComponent("abc/a.txt"))
        adapter.transferLimit = 4
        do {
            _ = try await adapter.review(missing, context: scratch.context)
            XCTFail("an oversized copy was put to the user")
        } catch let error as BridgeFailure {
            XCTAssertEqual(error.reason, "size_limit")
        }
    }

    func testAnExportOfAMissingCopyAsksNothing() async throws {
        presenter.exportDirectory = scratch.picked

        assertRefused(await export("abc/a.txt"), .denied, "invalid_selection")
        XCTAssertEqual(presenter.picks, 0)
    }

    func testAnExportRefusesASymlinkedCopyDirectory() async throws {
        try scratch.write("secret", to: scratch.outside.appendingPathComponent("a.txt"))
        try FileManager.default.createDirectory(at: scratch.managedRoot, withIntermediateDirectories: true)
        try FileManager.default.createSymbolicLink(at: scratch.managedRoot.appendingPathComponent("abc"),
                                                   withDestinationURL: scratch.outside)
        presenter.exportDirectory = scratch.picked

        let result = await export("abc/a.txt")

        XCTAssertEqual(result.failure?.reason, "invalid_selection")
        XCTAssertEqual(adapter.sourceReads, 0)
        XCTAssertEqual(presenter.picks, 0)
        XCTAssertEqual(scratch.contents(of: scratch.picked), [])
    }

    func testAnExportRefusesASymlinkedManagedRoot() async throws {
        try scratch.write("secret", to: scratch.outside.appendingPathComponent("leg/bridge/abc/a.txt"))
        try FileManager.default.createDirectory(at: scratch.guestHome.appendingPathComponent(".local"),
                                                withIntermediateDirectories: true)
        try FileManager.default.createSymbolicLink(at: scratch.guestHome.appendingPathComponent(".local/share"),
                                                   withDestinationURL: scratch.outside)
        presenter.exportDirectory = scratch.picked

        let result = await export("abc/a.txt")

        XCTAssertEqual(result.failure?.reason, "invalid_selection")
        XCTAssertEqual(adapter.sourceReads, 0)
        XCTAssertEqual(scratch.contents(of: scratch.picked), [])
    }

    func testAnExportUsesTheRequestedFilename() async throws {
        try scratch.write("body", to: scratch.managedRoot.appendingPathComponent("abc/a.txt"))
        presenter.exportDirectory = scratch.picked

        let result = await export("abc/a.txt", filename: "renamed.md")

        XCTAssertEqual(result.value?["name"]?.stringValue, "renamed.md")
        XCTAssertEqual(scratch.contents(of: scratch.picked), ["renamed.md"])
    }

    func testAnExportNeverReplacesAnExistingFile() async throws {
        try scratch.write("body", to: scratch.managedRoot.appendingPathComponent("abc/a.txt"))
        try scratch.write("old", to: scratch.picked.appendingPathComponent("a.txt"))
        presenter.exportDirectory = scratch.picked

        let result = await export("abc/a.txt")

        XCTAssertEqual(result.failure?.status, .denied)
        XCTAssertEqual(result.failure?.reason, "duplicate_destination")
        XCTAssertEqual(try String(contentsOf: scratch.picked.appendingPathComponent("a.txt")), "old")
        XCTAssertEqual(scratch.contents(of: scratch.picked), ["a.txt"])
    }

    func testAnExportDestinationThatAppearsBeforeTheCommitIsNotReplaced() async throws {
        try scratch.write("new", to: scratch.managedRoot.appendingPathComponent("abc/a.txt"))
        presenter.exportDirectory = scratch.picked
        adapter.beforeCommit = { destination in
            try? Data("old".utf8).write(to: destination)
        }

        let result = await export("abc/a.txt")

        XCTAssertEqual(result.failure?.reason, "duplicate_destination")
        XCTAssertEqual(try String(contentsOf: scratch.picked.appendingPathComponent("a.txt")), "old")
        XCTAssertEqual(scratch.contents(of: scratch.picked), ["a.txt"], "a partial copy was left behind")
        XCTAssertFalse(scratch.exists(scratch.staging))
    }

    func testAnExportToAClosedPickerIsACancellation() async throws {
        try scratch.write("body", to: scratch.managedRoot.appendingPathComponent("abc/a.txt"))
        presenter.exportDirectory = nil

        let result = await export("abc/a.txt")

        XCTAssertEqual(result.failure?.status, .cancelled)
        XCTAssertEqual(adapter.sourceReads, 0)
        XCTAssertFalse(scratch.exists(scratch.staging))
    }

    // MARK: - The coordinated access

    /// The log lines of this process since `start` that hold `text`.
    private func logLines(holding text: String, since start: Date) throws -> [String] {
        let store = try OSLogStore(scope: .currentProcessIdentifier)
        return try store.getEntries(at: store.position(date: start),
                                    matching: NSPredicate(format: "composedMessage CONTAINS %@", text))
            .map(\.composedMessage)
    }

    /// The links of coordinated accesses that are still in the temporary directory.
    private var claimLinks: [String] {
        scratch.contents(of: FileManager.default.temporaryDirectory).filter { $0.hasPrefix("claim-") }
    }

    func testTheCoordinatorGetsNoPathOfAnImportOrAnExport() async throws {
        let recorder = try CoordinationRecorder()
        defer { recorder.stop() }
        presenter.importURL = try scratch.write("body", to: scratch.provider.appendingPathComponent("secret-name.txt"))
        presenter.exportDirectory = scratch.picked
        let imported = await importFile()
        let exported = await export(try XCTUnwrap(imported.value?["relative_path"]?.stringValue))
        XCTAssertNotNil(exported.value)

        let paths = recorder.urls.map(\.path)
        XCTAssertEqual(paths.filter { $0.contains("/claim-") }.count, 2, "an access was not coordinated: \(paths)")
        XCTAssertEqual(paths.filter { $0.contains(scratch.root.lastPathComponent) }, [])
    }

    /// The same in the log itself. The log of the simulator is the one of the
    /// Mac, which only an administrator can read; the CI user is not one.
    func testTheLogHoldsNoPathOfAnImportOrAnExport() async throws {
        try XCTSkipUnless(access("/private/var/db/diagnostics", R_OK) == 0, "this user cannot read the log of the Mac")
        let start = Date()
        presenter.importURL = try scratch.write("body", to: scratch.provider.appendingPathComponent("secret-name.txt"))
        presenter.exportDirectory = scratch.picked
        let imported = await importFile()
        let relativePath = try XCTUnwrap(imported.value?["relative_path"]?.stringValue)
        let exported = await export(relativePath)
        XCTAssertNotNil(exported.value)

        // The control: iOS logs the path of a plain coordinated read. It comes
        // last, so a line of the import or the export is in the log before it.
        let control = FileManager.default.temporaryDirectory.appendingPathComponent("log-control-\(UUID().uuidString)")
        try Data().write(to: control)
        defer { try? FileManager.default.removeItem(at: control) }
        NSFileCoordinator().coordinate(readingItemAt: control, options: [.withoutChanges], error: nil) { _ in }
        var found: [String] = []
        for _ in 0 ..< 20 where found.isEmpty {
            found = try logLines(holding: control.lastPathComponent, since: start)
            if found.isEmpty { try await Task.sleep(nanoseconds: 250_000_000) }
        }
        XCTAssertFalse(found.isEmpty, "the check cannot see the lines of the file coordination")

        // Every path of the scratch tree holds the name of its root.
        XCTAssertEqual(try logLines(holding: scratch.root.lastPathComponent, since: start), [])
    }

    func testTheClaimsReachThePickedFileAndThePickedFolder() async throws {
        let file = try scratch.write("body", to: scratch.provider.appendingPathComponent("a.txt"))
        presenter.importURL = file
        presenter.exportDirectory = scratch.picked
        let watchers = [ClaimWatcher(file), ClaimWatcher(scratch.picked)]
        watchers.forEach(NSFileCoordinator.addFilePresenter)
        defer { watchers.forEach(NSFileCoordinator.removeFilePresenter) }

        let imported = await importFile()
        XCTAssertEqual(watchers.map(\.readers), [1, 0])
        let relativePath = try XCTUnwrap(imported.value?["relative_path"]?.stringValue)
        let exported = await export(relativePath)

        XCTAssertNotNil(exported.value)
        XCTAssertEqual(watchers.map(\.readers), [1, 1])
    }

    func testNoLinkOfAnAccessIsLeftBehind() async throws {
        let before = claimLinks
        presenter.importURL = try scratch.write("body", to: scratch.provider.appendingPathComponent("a.txt"))
        let imported = await importFile()
        XCTAssertNotNil(imported.value)
        presenter.importURL = scratch.provider.appendingPathComponent("missing.txt")
        let refused = await importFile()

        XCTAssertNotNil(refused.failure)
        XCTAssertEqual(claimLinks, before)
    }

    /// A picked link stays a link, although the coordinator resolves it.
    func testAnImportRefusesALinkToAFileInsideTheScope() async throws {
        let target = try scratch.write("body", to: scratch.provider.appendingPathComponent("a.txt"))
        let link = scratch.provider.appendingPathComponent("link.txt")
        try FileManager.default.createSymbolicLink(at: link, withDestinationURL: target)
        presenter.importURL = link

        assertRefused(await importFile(), .denied, "invalid_selection")
    }

    // MARK: - The transfer

    func testATransferRefusesAChunkThatPassesTheBoundBeforeWritingIt() throws {
        let transfer = try BridgeTransfer(staging: scratch.staging, limit: 8)
        try transfer.append(Data("12345".utf8))

        XCTAssertThrowsError(try transfer.append(Data("6789".utf8))) { error in
            XCTAssertEqual((error as? BridgeFailure)?.reason, "size_limit")
        }
        let written = try Data(contentsOf: transfer.payload)
        XCTAssertEqual(written, Data("12345".utf8), "the chunk past the bound was written")
        transfer.discard()
        XCTAssertFalse(scratch.exists(scratch.staging))
    }

    func testATransferVerifiesTheStagedFile() throws {
        let transfer = try BridgeTransfer(staging: scratch.staging)
        try transfer.append(Data("abc".utf8))

        let staged = try transfer.finish()

        XCTAssertEqual(staged.size, 3)
        XCTAssertEqual(staged.sha256, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
        transfer.discard()
    }

    func testAContentTypeIsALowercaseMimeTypeOrOctetStream() {
        XCTAssertEqual(BridgeContentType.of("clip.mov"), "video/quicktime")
        XCTAssertEqual(BridgeContentType.of("README"), "application/octet-stream")
        XCTAssertEqual(BridgeContentType.of("data.unknownextension"), "application/octet-stream")
    }

    func testRelativeComponentsStayBelowTheRoot() {
        let root = URL(fileURLWithPath: "/private/var/mobile/Root")
        XCTAssertEqual(BridgeFileSystem.relativeComponents(of: URL(fileURLWithPath: "/var/mobile/Root/a/b.txt"), below: root),
                       ["a", "b.txt"])
        XCTAssertNil(BridgeFileSystem.relativeComponents(of: URL(fileURLWithPath: "/var/mobile/RootX/b.txt"), below: root))
        XCTAssertNil(BridgeFileSystem.relativeComponents(of: URL(fileURLWithPath: "/var/mobile/Root/../b.txt"), below: root))
        XCTAssertNil(BridgeFileSystem.relativeComponents(of: root, below: root))
    }
}
