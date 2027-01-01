import XCTest
@testable import LegHost

/// The records of the sent photos on the disk.
final class SentPhotoStoreTests: XCTestCase {
    private var store: SentPhotoStore!

    override func setUp() {
        store = SentPhotoStore(root: FileManager.default.temporaryDirectory
            .appendingPathComponent("SentPhotoStoreTests-\(UUID().uuidString)", isDirectory: true))
    }

    override func tearDown() {
        try? FileManager.default.removeItem(at: store.root)
    }

    func testEveryPlaceHasItsOwnRecord() throws {
        try store.set(photo("a"), in: "s-1", after: nil)
        try store.set(photo("b"), in: "s-1", after: 0)
        try store.set(photo("c"), in: "s-2", after: nil)
        XCTAssertEqual(store.photo(in: "s-1", after: nil), photo("a"))
        XCTAssertEqual(store.photo(in: "s-1", after: 0), photo("b"))
        XCTAssertEqual(store.photo(in: "s-2", after: nil), photo("c"))

        try store.set(photo("d"), in: "s-1", after: 0)
        XCTAssertEqual(store.photo(in: "s-1", after: 0), photo("d"))
        try store.set(nil, in: "s-1", after: 0)
        try store.set(nil, in: "s-1", after: 7)
        XCTAssertNil(store.photo(in: "s-1", after: 0))
    }

    func testAMoveKeepsTheRecordsOfBothIDs() throws {
        try store.move(from: "draft-1", to: "sess-1")
        try store.set(photo("a"), in: "draft-1", after: nil)
        try store.set(photo("b"), in: "sess-1", after: 0)
        try store.move(from: "draft-1", to: "sess-1")
        XCTAssertEqual(store.photo(in: "sess-1", after: nil), photo("a"))
        XCTAssertEqual(store.photo(in: "sess-1", after: 0), photo("b"))
        XCTAssertNil(store.photo(in: "draft-1", after: nil))
    }

    func testAnIDThatIsAPathIsRefused() {
        XCTAssertThrowsError(try store.set(photo("a"), in: "../s-1", after: nil))
        XCTAssertNil(store.photo(in: "..", after: nil))
    }

    private func photo(_ name: String) -> SentPhoto {
        SentPhoto(name: name, mediaType: "image/png", byteLength: 1, thumbnail: Data([1]))
    }
}
