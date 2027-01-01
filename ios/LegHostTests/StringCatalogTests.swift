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
            let catalog = try Self.catalog(name)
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

    /// The texts of Diagnostics, About and the terminal. A person who opens
    /// those looks at the inside of the app on purpose.
    private static let insideTexts: Set<String> = [
        "A development build does not carry the notices of the guest programs. ios/scripts/archive-release.sh generates them for a release.",
        "Booting the guest",
        "Deletes every file, session and package in the guest and imports a fresh root. Provider settings and registered Shortcuts stay.",
        "Every file and session in the guest is deleted at the next start. This cannot be undone.",
        "Guest",
        "Guest leg",
        "Guest program notices",
        "Guest root",
        "Preparing the guest",
        "Reset guest",
        "Reset the guest?",
        "Running the guest",
        "The guest could not start",
        "The guest is reset the next time the app starts. Close the app in the app switcher and open it again.",
        "The guest program ended",
    ]

    func testTheTextsDoNotSpeakOfTheInsideOfTheApp() throws {
        var inside = Set<String>()
        for name in ["Localizable", "InfoPlist"] {
            for (key, entry) in try Self.catalog(name).strings {
                let english = entry.localizations?["en"]?.stringUnit.value ?? key
                if Self.speaksOfTheInside(english) { inside.insert(key) }
            }
        }
        XCTAssertEqual(inside, Self.insideTexts)
    }

    func testTheSkillsDoNotSpeakOfTheInsideOfTheApp() throws {
        for path in ["skills/mobile-media-files", "BridgeSkills/shortcuts"] {
            let skill = try String(contentsOf: Self.source("../resources/\(path)/SKILL.md"), encoding: .utf8)
            XCTAssertFalse(Self.speaksOfTheInside(skill), path)
        }
    }

    func testTheSystemShowsTheNameAndTheTextsOfTheCatalog() throws {
        let info = try XCTUnwrap(Bundle.main.infoDictionary)
        XCTAssertEqual(info["CFBundleDisplayName"] as? String, "Leg Agent")
        XCTAssertEqual(info["CFBundleName"] as? String, "Leg")
        for (key, entry) in try Self.catalog("InfoPlist").strings {
            XCTAssertEqual(info[key] as? String, entry.localizations?["en"]?.stringUnit.value, key)
        }
    }

    /// `guest_workspace`, a value of the bridge protocol, is not a match.
    private static func speaksOfTheInside(_ text: String) -> Bool {
        text.range(of: #"(?i)\b(guest|bounded|leghost)\b"#, options: .regularExpression) != nil
    }

    private static func source(_ path: String) -> URL {
        URL(fileURLWithPath: #filePath).deletingLastPathComponent().appendingPathComponent(path)
    }

    private static func catalog(_ name: String) throws -> Catalog {
        try JSONDecoder().decode(Catalog.self, from: Data(contentsOf: source("../LegHost/\(name).xcstrings")))
    }

    private static func placeholders(_ text: String) -> Int {
        text.components(separatedBy: "%@").count
    }
}
