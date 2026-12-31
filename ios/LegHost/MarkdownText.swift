import SwiftUI
import UIKit

/// A reply with its Markdown rendered. The text can be selected and copied.
struct MarkdownText: UIViewRepresentable {
    let text: String

    @Environment(\.dynamicTypeSize) private var typeSize
    @Environment(\.colorScheme) private var colorScheme

    /// What the view shows, so an update without a change costs nothing.
    fileprivate struct Shown: Equatable {
        let text: String
        let typeSize: DynamicTypeSize
        let colorScheme: ColorScheme
    }

    final class Coordinator {
        fileprivate var shown: Shown?
    }

    func makeCoordinator() -> Coordinator { Coordinator() }

    func makeUIView(context: Context) -> UITextView {
        let storage = NSTextStorage()
        let layout = CodeBlockLayoutManager()
        let container = NSTextContainer()
        container.lineFragmentPadding = 0
        container.widthTracksTextView = true
        layout.addTextContainer(container)
        storage.addLayoutManager(layout)
        let view = UITextView(frame: .zero, textContainer: container)
        view.isEditable = false
        view.isScrollEnabled = false
        view.backgroundColor = .clear
        view.linkTextAttributes = [.foregroundColor: UIColor(ChatColor.accent),
                                   .underlineStyle: NSUnderlineStyle.single.rawValue]
        view.setContentCompressionResistancePriority(.defaultLow, for: .horizontal)
        return view
    }

    func updateUIView(_ view: UITextView, context: Context) {
        let new = Shown(text: text, typeSize: typeSize, colorScheme: colorScheme)
        guard context.coordinator.shown != new else { return }
        context.coordinator.shown = new
        let traits = UITraitCollection(preferredContentSizeCategory: UIContentSizeCategory(typeSize))
        let rendered = Markdown.render(text, traits: traits)
        view.attributedText = rendered
        // The background of a code block is larger than its text.
        let padding = CodeBlockLayoutManager.padding
        view.textContainerInset = UIEdgeInsets(top: rendered.isCode(at: 0) ? padding : 0, left: 0,
                                               bottom: rendered.isCode(at: rendered.length - 1) ? padding : 0,
                                               right: 0)
    }

    func sizeThatFits(_ proposal: ProposedViewSize, uiView: UITextView, context: Context) -> CGSize? {
        guard let width = proposal.width, width > 0, width.isFinite else { return nil }
        let size = uiView.sizeThatFits(CGSize(width: width, height: .greatestFiniteMagnitude))
        return CGSize(width: width, height: size.height)
    }
}

/// Turns Markdown into text with attributes.
enum Markdown {
    /// The links that open. The others are plain text.
    private static let linkSchemes: Set<String> = ["http", "https", "mailto"]

    static func render(_ text: String, traits: UITraitCollection = .current) -> NSAttributedString {
        let options = AttributedString.MarkdownParsingOptions(
            interpretedSyntax: .full, failurePolicy: .returnPartiallyParsedIfPossible)
        guard let parsed = try? AttributedString(markdown: text, options: options),
              !parsed.characters.isEmpty else {
            return NSAttributedString(string: text, attributes: Block(nil).attributes(traits, startsItem: false))
        }
        let result = NSMutableAttributedString()
        var intent: PresentationIntent?
        var block = Block(nil)
        var startedItems: Set<Int> = []
        for run in parsed.runs {
            let runText = String(parsed[run.range].characters)
            var startsItem = false
            if result.length == 0 || run.presentationIntent != intent {
                let next = Block(run.presentationIntent)
                if result.length > 0 { separate(block, from: next, in: result, traits: traits) }
                intent = run.presentationIntent
                block = next
                startsItem = next.item.map { startedItems.insert($0).inserted } ?? false
                if startsItem {
                    result.append(NSAttributedString(string: next.marker + "\t",
                                                     attributes: next.attributes(traits, startsItem: true)))
                }
            }
            result.append(inline(runText, run, in: block, traits: traits))
        }
        trimEnd(of: result)
        return result
    }

    /// Ends a block, or a cell when the next one is in the same row.
    private static func separate(_ block: Block, from next: Block, in text: NSMutableAttributedString,
                                 traits: UITraitCollection) {
        var attributes = block.attributes(traits, startsItem: false)
        if let row = block.tableRow, row == next.tableRow {
            attributes[.foregroundColor] = UIColor.secondaryLabel
            text.append(NSAttributedString(string: "  |  ", attributes: attributes))
            return
        }
        attributes[.codeBlock] = nil
        text.append(NSAttributedString(string: "\n", attributes: attributes))

        let isTight = (block.item != nil && next.item != nil) || (block.tableRow != nil && next.tableRow != nil)
        let size = UIFont.preferredFont(forTextStyle: .body, compatibleWith: traits).pointSize
        var spacing = size * (isTight ? 0.35 : 0.7)
        for side in [block, next] where side.isCode { spacing += CodeBlockLayoutManager.padding }
        // A paragraph takes the style of its first character.
        let last = (text.string as NSString).paragraphRange(for: NSRange(location: text.length - 1, length: 1))
        guard let style = text.attribute(.paragraphStyle, at: last.location, effectiveRange: nil)
            as? NSParagraphStyle, let spaced = style.mutableCopy() as? NSMutableParagraphStyle else { return }
        spaced.paragraphSpacing = spacing
        text.addAttribute(.paragraphStyle, value: spaced, range: last)
    }

    private static func inline(_ text: String, _ run: AttributedString.Runs.Run, in block: Block,
                               traits: UITraitCollection) -> NSAttributedString {
        var text = text
        var attributes = block.attributes(traits, startsItem: false)
        if block.isCode {
            // The parser ends a code block with a line break.
            if text.hasSuffix("\n") { text.removeLast() }
            return NSAttributedString(string: text, attributes: attributes)
        }
        let intent = run.inlinePresentationIntent ?? []
        // A model that breaks a line means it.
        if intent.contains(.softBreak) || intent.contains(.lineBreak) { text = "\n" }
        var font = attributes[.font] as? UIFont ?? .preferredFont(forTextStyle: .body, compatibleWith: traits)
        if intent.contains(.code) {
            font = .monospacedSystemFont(ofSize: font.pointSize * 0.9,
                                         weight: font.fontDescriptor.symbolicTraits.contains(.traitBold) ? .bold : .regular)
            attributes[.backgroundColor] = UIColor.secondarySystemFill
        }
        var symbolic = font.fontDescriptor.symbolicTraits
        if intent.contains(.stronglyEmphasized) { symbolic.insert(.traitBold) }
        if intent.contains(.emphasized) { symbolic.insert(.traitItalic) }
        if let descriptor = font.fontDescriptor.withSymbolicTraits(symbolic) {
            font = UIFont(descriptor: descriptor, size: 0)
        }
        attributes[.font] = font
        if intent.contains(.strikethrough) { attributes[.strikethroughStyle] = NSUnderlineStyle.single.rawValue }
        if let link = run.link, linkSchemes.contains(link.scheme?.lowercased() ?? "") { attributes[.link] = link }
        return NSAttributedString(string: text, attributes: attributes)
    }

    private static func trimEnd(of text: NSMutableAttributedString) {
        while text.string.hasSuffix("\n") {
            text.deleteCharacters(in: NSRange(location: text.length - 1, length: 1))
        }
    }

    /// The paragraph, heading, list item or code block a run belongs to.
    private struct Block {
        var heading: Int?
        var isCode = false
        var isQuote = false
        var isTableHeader = false
        var tableRow: Int?
        /// The identity of the innermost list item.
        var item: Int?
        var marker = ""
        var depth = 0

        init(_ intent: PresentationIntent?) {
            // The innermost component comes first.
            var ordinal: Int?
            for component in intent?.components ?? [] {
                switch component.kind {
                case .header(let level): heading = level
                case .codeBlock: isCode = true
                case .blockQuote: isQuote = true
                case .tableHeaderRow:
                    isTableHeader = true
                    tableRow = component.identity
                case .tableRow: tableRow = component.identity
                case .listItem(let number):
                    depth += 1
                    if item == nil {
                        item = component.identity
                        ordinal = number
                    }
                case .orderedList:
                    if marker.isEmpty { marker = "\(ordinal ?? 1)." }
                case .unorderedList:
                    if marker.isEmpty { marker = "•" }
                default: break
                }
            }
        }

        func attributes(_ traits: UITraitCollection, startsItem: Bool) -> [NSAttributedString.Key: Any] {
            let body = UIFont.preferredFont(forTextStyle: .body, compatibleWith: traits)
            var attributes: [NSAttributedString.Key: Any] = [
                .font: body,
                .foregroundColor: isQuote ? UIColor.secondaryLabel : UIColor.label,
            ]
            let step = body.pointSize * 1.5
            var indent = CGFloat(depth) * step + (isQuote ? step : 0)
            let paragraph = NSMutableParagraphStyle()
            paragraph.lineSpacing = body.pointSize * 0.25
            paragraph.tabStops = [NSTextTab(textAlignment: .natural, location: indent)]
            if let heading {
                let style: UIFont.TextStyle = heading == 1 ? .title2 : heading == 2 ? .title3 : .headline
                let font = UIFont.preferredFont(forTextStyle: style, compatibleWith: traits)
                attributes[.font] = UIFont(descriptor: font.fontDescriptor.withSymbolicTraits(.traitBold)
                                           ?? font.fontDescriptor, size: 0)
                attributes[.accessibilityTextHeadingLevel] = heading
            }
            if isTableHeader {
                attributes[.font] = UIFont.preferredFont(forTextStyle: .headline, compatibleWith: traits)
            }
            if isCode {
                let size = UIFont.preferredFont(forTextStyle: .subheadline, compatibleWith: traits).pointSize
                attributes[.font] = UIFont.monospacedSystemFont(ofSize: size, weight: .regular)
                attributes[.codeBlock] = indent
                indent += CodeBlockLayoutManager.padding
                paragraph.lineSpacing = 2
                paragraph.tailIndent = -CodeBlockLayoutManager.padding
            }
            paragraph.headIndent = indent
            // The marker stands to the left of the text.
            paragraph.firstLineHeadIndent = startsItem ? indent - step : indent
            attributes[.paragraphStyle] = paragraph
            return attributes
        }
    }
}

extension NSAttributedString.Key {
    /// Marks a code block. The value is the indent of its background.
    static let codeBlock = NSAttributedString.Key("com.shukelabs.leg.code-block")
}

/// Draws a rounded background behind each code block.
private final class CodeBlockLayoutManager: NSLayoutManager {
    /// The space between the text of a block and the edge of its background.
    static let padding: CGFloat = 10

    override func drawBackground(forGlyphRange glyphsToShow: NSRange, at origin: CGPoint) {
        super.drawBackground(forGlyphRange: glyphsToShow, at: origin)
        guard let textStorage, let container = textContainers.first else { return }
        let shown = characterRange(forGlyphRange: glyphsToShow, actualGlyphRange: nil)
        textStorage.enumerateAttribute(.codeBlock, in: NSRange(location: 0, length: textStorage.length)) { value, range, _ in
            guard let indent = value as? CGFloat, NSIntersectionRange(range, shown).length > 0 else { return }
            var lines = CGRect.null
            enumerateLineFragments(forGlyphRange: glyphRange(forCharacterRange: range, actualCharacterRange: nil)) {
                _, used, _, _, _ in lines = lines.union(used)
            }
            let block = CGRect(x: origin.x + indent, y: origin.y + lines.minY - Self.padding,
                               width: container.size.width - indent, height: lines.height + 2 * Self.padding)
            UIColor.secondarySystemBackground.setFill()
            UIBezierPath(roundedRect: block, cornerRadius: 10).fill()
        }
    }
}

private extension NSAttributedString {
    func isCode(at index: Int) -> Bool {
        length > 0 && attribute(.codeBlock, at: index, effectiveRange: nil) != nil
    }
}
