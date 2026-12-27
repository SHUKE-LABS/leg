import UIKit
import WebKit
import XCTest
@testable import LegHost

/// The terminal view with its real page, and without a guest.
///
/// The scrolling tests do not attach the view to the controller as its sink, so
/// nothing the page reports reaches the view: each of them decides on its own
/// what the view does after the terminal lost the end of its rows. The font
/// tests attach it, because the resize events of the page drive the fitting.
@MainActor
final class GuestTerminalViewTests: XCTestCase {
    /// What the terminal shows: the first row in view, the number of rows
    /// above the live screen, and the height of the live screen.
    private struct Viewport: CustomStringConvertible {
        let top: Int
        let scrollback: Int
        let rows: Int

        var showsLiveScreen: Bool { top == scrollback }
        var description: String { "top \(top), scrollback \(scrollback), rows \(rows)" }
    }

    /// What the terminal draws with: the font size and the grid.
    private struct Fit: Equatable {
        let font: Int
        let columns: Int
        let rows: Int

        var holdsTheGuest: Bool {
            columns >= GuestTerminalSize.minimumColumns && rows >= GuestTerminalSize.minimumRows
        }
    }

    private static let upright = CGSize(width: 390, height: 760)
    private static let landscape = CGSize(width: 844, height: 330)
    /// The smallest font that is comfortable to read on an upright phone.
    private static let readableFont = 12

    private var window: UIWindow!
    private var controller: GuestHostController!
    private var view: GuestTerminalUIView!
    private var page: WKWebView!

    override func tearDown() async throws {
        window?.isHidden = true
        window = nil
        view = nil
        page = nil
        controller = nil
    }

    func testOutputBringsTheLiveScreenBack() async throws {
        try await openTerminal()
        try await loseTheLiveScreen()

        view.write("\u{1b}[Hguest")

        let viewport = try await settledViewport { $0.showsLiveScreen }
        XCTAssertTrue(viewport.showsLiveScreen, "output left the live screen out of view: \(viewport)")
    }

    func testAResizeBringsTheLiveScreenBack() async throws {
        try await openTerminal()
        try await loseTheLiveScreen()

        view.reportSize()

        let viewport = try await settledViewport { $0.showsLiveScreen }
        XCTAssertTrue(viewport.showsLiveScreen, "a resize left the live screen out of view: \(viewport)")
    }

    func testTheFontOfAnIdleUprightTerminalComesToRest() async throws {
        try await loadTerminal(size: Self.upright, asSink: true)
        try await settle()
        let before = try await fit()
        XCTAssertTrue(before.holdsTheGuest, "the grid is too small for the guest: \(before)")

        _ = try await evaluate("""
            window.styleChanges = 0;
            const updateStyle = exports.updateStyle;
            exports.updateStyle = (style) => { window.styleChanges++; updateStyle(style); };
            true
            """)
        try await Task.sleep(nanoseconds: 5_000_000_000)

        let changes = try await evaluate("window.styleChanges") as? Int
        XCTAssertEqual(changes, 0, "the style of an idle terminal changed")
        let after = try await fit()
        XCTAssertEqual(after, before)
        XCTAssertEqual(controller.terminalSize,
                       GuestTerminalSize(columns: after.columns, rows: after.rows))
    }

    func testAnUprightTerminalIsReadable() async throws {
        try await loadTerminal(size: Self.upright, asSink: true)
        try await settle()

        let upright = try await fit()
        XCTAssertGreaterThanOrEqual(upright.font, Self.readableFont, "the text is too small: \(upright)")
        XCTAssertTrue(upright.holdsTheGuest, "the grid is too small for the guest: \(upright)")
    }

    /// The height limits the font in landscape and the width limits it
    /// upright, so the terminal has to fit again after each rotation.
    func testTheFontFollowsARotation() async throws {
        try await loadTerminal(size: Self.upright, asSink: true)
        try await settle()
        let upright = try await fit()

        try await resizeView(to: Self.landscape)
        let landscape = try await fit()
        XCTAssertNotEqual(landscape.font, upright.font)
        XCTAssertTrue(landscape.holdsTheGuest, "the grid is too small for the guest: \(landscape)")

        try await resizeView(to: Self.upright)
        let back = try await fit()
        XCTAssertEqual(back, upright)
    }

    /// The keyboard takes height from the terminal. The second height leaves
    /// too little for 24 rows of the upright font, so the font has to shrink.
    func testTheGridHoldsTheGuestWhileTheKeyboardIsShown() async throws {
        try await loadTerminal(size: Self.upright, asSink: true)
        try await settle()
        let hidden = try await fit()

        for height in [420.0, 300.0] {
            try await resizeView(to: CGSize(width: Self.upright.width, height: height))
            let shown = try await fit()
            XCTAssertTrue(shown.holdsTheGuest, "the grid is too small for the guest at \(height): \(shown)")
        }
        let shrunk = try await fit()
        XCTAssertLessThan(shrunk.font, hidden.font)

        try await resizeView(to: Self.upright)
        let back = try await fit()
        XCTAssertEqual(back, hidden)
    }

    // MARK: Helpers

    /// Loads the page at `size` and waits until the host knows a grid that is
    /// not the one hterm starts with. As the sink, the view fits itself when
    /// the page reports that it loaded.
    private func loadTerminal(size: CGSize, asSink: Bool) async throws {
        let scene = try XCTUnwrap(
            UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
        controller = GuestHostController()
        view = GuestTerminalUIView(frame: CGRect(origin: .zero, size: size))
        window = UIWindow(windowScene: scene)
        window.addSubview(view)
        window.isHidden = false
        view.attach(to: controller)
        if asSink { controller.attach(sink: view) }
        page = try XCTUnwrap(view.subviews.compactMap { $0 as? WKWebView }.first)

        try await waitUntil("the page did not load") {
            try await self.evaluate("typeof exports === 'object' && !!exports.getSize") as? Bool == true
        }
        if !asSink { view.reportSize() }
        try await waitUntil("the terminal was not fitted") {
            self.controller.terminalSize.columns >= GuestTerminalSize.minimumColumns
                && self.controller.terminalSize.rows > GuestTerminalSize.minimumRows
        }
    }

    /// Gives the first fit and the layout of the page time to finish. A wait
    /// for an unchanged font would never end in a terminal that keeps changing
    /// it, which is what the font tests have to be able to report.
    private func settle() async throws {
        try await Task.sleep(nanoseconds: 2_000_000_000)
    }

    /// Changes the size of the view as a rotation or the keyboard does, and
    /// waits until the page was laid out again and fitted.
    private func resizeView(to size: CGSize) async throws {
        let page = "term.scrollPort_.getScreenWidth() + 'x' + term.scrollPort_.getScreenHeight()"
        let before = try await evaluate(page) as? String
        view.frame.size = size
        try await waitUntil("the page did not follow the view") {
            try await self.evaluate(page) as? String != before
        }
        try await settle()
    }

    private func fit() async throws -> Fit {
        let result = try await evaluate("[term.getFontSize(), ...exports.getSize()]")
        let numbers = try XCTUnwrap(result as? [NSNumber]).map(\.intValue)
        return Fit(font: numbers[0], columns: numbers[1], rows: numbers[2])
    }

    /// Loads the page at the size of a phone, fits it and fills its screen.
    private func openTerminal() async throws {
        // The font is fitted once, so a later report does not change it.
        try await loadTerminal(size: CGSize(width: 402, height: 700), asSink: false)
        view.write((1...100).map { "row \($0)" }.joined(separator: "\r\n"))
        let viewport = try await settledViewport { $0.scrollback > 0 && $0.showsLiveScreen }
        XCTAssertTrue(viewport.showsLiveScreen, "the terminal did not start at its live screen: \(viewport)")
    }

    /// Redraws the terminal after its frame shrank and before its own resize
    /// event, and checks that it no longer shows the live screen.
    ///
    /// hterm scrolls down a moment after it drew output, so the page is only
    /// changed once nothing it scheduled is left to undo the change.
    private func loseTheLiveScreen() async throws {
        let before = try await viewport()
        try await waitUntil("the terminal did not come to rest") {
            try await self.evaluate("""
                (() => {
                    if (term.timeouts_.scrollDown || term.scrollPort_.timeouts_.redraw) return false;
                    document.querySelector('iframe').style.height = '400px';
                    term.scrollPort_.redraw_();
                    return true;
                })()
                """) as? Bool == true
        }
        let after = try await settledViewport { $0.rows < before.rows }
        XCTAssertLessThan(after.rows, before.rows, "the terminal did not shrink")
        XCTAssertFalse(after.showsLiveScreen, "the terminal never lost its live screen: \(after)")
    }

    private func viewport() async throws -> Viewport {
        let result = try await evaluate("""
            [term.scrollPort_.getTopRowIndex(), term.scrollbackRows_.length, term.screenSize.height]
            """)
        let numbers = try XCTUnwrap(result as? [NSNumber]).map(\.intValue)
        return Viewport(top: numbers[0], scrollback: numbers[1], rows: numbers[2])
    }

    /// The viewport once `condition` holds, or the last one read before the
    /// wait ended.
    private func settledViewport(_ condition: (Viewport) -> Bool) async throws -> Viewport {
        let deadline = Date().addingTimeInterval(10)
        var current = try await viewport()
        while !condition(current) && Date() < deadline {
            try await Task.sleep(nanoseconds: 100_000_000)
            current = try await viewport()
        }
        return current
    }

    private func waitUntil(_ failure: String, _ condition: () async throws -> Bool) async throws {
        let deadline = Date().addingTimeInterval(30)
        while Date() < deadline {
            if try await condition() { return }
            try await Task.sleep(nanoseconds: 100_000_000)
        }
        XCTFail(failure)
        throw CancellationError()
    }

    /// The completion handler is used and not the async call, which cannot
    /// return the result of a script that has none.
    private func evaluate(_ script: String) async throws -> Any? {
        try await withCheckedThrowingContinuation { continuation in
            page.evaluateJavaScript(script) { result, error in
                if let error {
                    continuation.resume(throwing: error)
                } else {
                    continuation.resume(returning: result)
                }
            }
        }
    }
}
