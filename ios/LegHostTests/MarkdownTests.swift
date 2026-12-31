import UIKit
import XCTest
@testable import LegHost

/// How a reply looks after its Markdown was read.
final class MarkdownTests: XCTestCase {
    func testAHeadingIsLargerAndNamedForVoiceOver() throws {
        let text = Markdown.render("# One\n\nBody\n\n### Three")
        XCTAssertEqual(text.string, "One\nBody\nThree")
        XCTAssertGreaterThan(try font(of: "One", in: text).pointSize, try font(of: "Body", in: text).pointSize)
        XCTAssertTrue(try font(of: "Three", in: text).fontDescriptor.symbolicTraits.contains(.traitBold))
        XCTAssertEqual(try attribute(.accessibilityTextHeadingLevel, of: "One", in: text) as? Int, 1)
        XCTAssertEqual(try attribute(.accessibilityTextHeadingLevel, of: "Three", in: text) as? Int, 3)
        XCTAssertNil(try attribute(.accessibilityTextHeadingLevel, of: "Body", in: text))
    }

    func testAListKeepsItsMarkersAndLevels() throws {
        let text = Markdown.render("1. one\n2. two\n   - deep\n\n     more\n3. three")
        XCTAssertEqual(text.string, "1.\tone\n2.\ttwo\n•\tdeep\nmore\n3.\tthree")
        let one = try paragraph(of: "one", in: text), deep = try paragraph(of: "deep", in: text)
        XCTAssertGreaterThan(deep.headIndent, one.headIndent)
        let more = try paragraph(of: "more", in: text)
        XCTAssertEqual(more.firstLineHeadIndent, deep.headIndent, "the second paragraph is not under the first")
    }

    func testCodeIsMonospacedAndKeepsItsLines() throws {
        let text = Markdown.render("Run `ls` now:\n\n```sh\nif a; then\n    b **c**\nfi\n```\n\nThen go on.")
        XCTAssertEqual(text.string, "Run ls now:\nif a; then\n    b **c**\nfi\nThen go on.")
        XCTAssertTrue(try font(of: "ls", in: text).fontDescriptor.symbolicTraits.contains(.traitMonoSpace))
        XCTAssertTrue(try font(of: "    b", in: text).fontDescriptor.symbolicTraits.contains(.traitMonoSpace))
        XCTAssertNotNil(try attribute(.codeBlock, of: "fi", in: text))
        XCTAssertNil(try attribute(.codeBlock, of: "ls", in: text))
        XCTAssertNil(try attribute(.codeBlock, of: "Then", in: text))
    }

    func testOnlyWebAndMailLinksOpen() throws {
        let text = Markdown.render("[web](https://example.com) [mail](mailto:a@example.com) [bad](shortcuts://run)")
        XCTAssertEqual(try attribute(.link, of: "web", in: text) as? URL, URL(string: "https://example.com"))
        XCTAssertNotNil(try attribute(.link, of: "mail", in: text))
        XCTAssertNil(try attribute(.link, of: "bad", in: text))
    }

    func testEmphasisAndLineBreaks() throws {
        let text = Markdown.render("**bold** and *slanted*\nnext line")
        XCTAssertEqual(text.string, "bold and slanted\nnext line")
        XCTAssertTrue(try font(of: "bold", in: text).fontDescriptor.symbolicTraits.contains(.traitBold))
        XCTAssertTrue(try font(of: "slanted", in: text).fontDescriptor.symbolicTraits.contains(.traitItalic))
    }

    func testATableKeepsItsRows() {
        let text = Markdown.render("| a | b |\n|---|---|\n| 1 | 2 |\n| 3 | 4 |")
        XCTAssertEqual(text.string, "a  |  b\n1  |  2\n3  |  4")
    }

    /// A reply arrives in parts, so every start of it is shown too.
    func testNoTextIsLost() {
        for (source, words) in [
            ("plain", ["plain"]), ("", []), ("```sh\nls", ["ls"]), ("**half", ["half"]), ("[a](", ["a"]),
            ("> quoted\n\nafter", ["quoted", "after"]), ("a <b>x</b> c", ["a", "x", "c"]),
            ("<details>\nhidden\n</details>\n\nafter", ["hidden", "after"]), ("a\n\n---\n\nb", ["a", "b"]),
            ("![a chart](https://example.com/a.png)", ["a chart"]), ("中文 **粗体** 文字", ["中文", "粗体", "文字"]),
        ] as [(String, [String])] {
            let text = Markdown.render(source).string
            for word in words { XCTAssertTrue(text.contains(word), "\(source) became \(text)") }
        }
    }

    // MARK: Helpers

    private func attribute(_ key: NSAttributedString.Key, of part: String, in text: NSAttributedString) throws -> Any? {
        let range = try XCTUnwrap(text.string.range(of: part), "\(part) is missing")
        return text.attribute(key, at: NSRange(range, in: text.string).location, effectiveRange: nil)
    }

    private func font(of part: String, in text: NSAttributedString) throws -> UIFont {
        try XCTUnwrap(try attribute(.font, of: part, in: text) as? UIFont)
    }

    private func paragraph(of part: String, in text: NSAttributedString) throws -> NSParagraphStyle {
        try XCTUnwrap(try attribute(.paragraphStyle, of: part, in: text) as? NSParagraphStyle)
    }
}
