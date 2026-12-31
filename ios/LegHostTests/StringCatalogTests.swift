import XCTest

/// The string catalogs of the app, read from the source tree.
final class StringCatalogTests: XCTestCase {
    private struct Catalog: Decodable {
        struct Entry: Decodable { let localizations: [String: Localization]? }
        struct Localization: Decodable { let stringUnit: Unit }
        struct Unit: Decodable {
            let state: String
            let value: String
        }

        let strings: [String: Entry]
    }

    func testEveryTextIsTranslated() throws {
        for name in ["Localizable", "InfoPlist"] {
            let url = URL(fileURLWithPath: #filePath).deletingLastPathComponent()
                .appendingPathComponent("../LegHost/\(name).xcstrings")
            let catalog = try JSONDecoder().decode(Catalog.self, from: Data(contentsOf: url))
            XCTAssertFalse(catalog.strings.isEmpty)
            for (key, entry) in catalog.strings {
                let chinese = try XCTUnwrap(entry.localizations?["zh-Hans"], "\(key) has no Chinese text").stringUnit
                XCTAssertEqual(chinese.state, "translated", key)
                XCTAssertFalse(chinese.value.isEmpty, key)
                XCTAssertEqual(Self.placeholders(chinese.value), Self.placeholders(key), key)
            }
        }
    }

    func testTheAppCarriesBothLanguages() throws {
        XCTAssertTrue(Set(Bundle.main.localizations).isSuperset(of: ["en", "zh-Hans"]), "\(Bundle.main.localizations)")
        let path = try XCTUnwrap(Bundle.main.path(forResource: "zh-Hans", ofType: "lproj"))
        let chinese = try XCTUnwrap(Bundle(path: path))
        XCTAssertEqual(chinese.localizedString(forKey: "Chats", value: nil, table: nil), "对话")
        XCTAssertNotEqual(chinese.localizedString(forKey: "NSPhotoLibraryUsageDescription", value: "", table: "InfoPlist"), "")
    }

    private static func placeholders(_ text: String) -> Int {
        text.components(separatedBy: "%@").count
    }
}
