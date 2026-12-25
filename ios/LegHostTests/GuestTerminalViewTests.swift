import UIKit
import WebKit
import XCTest
@testable import LegHost

/// The terminal view with its real page, and without a guest.
///
/// The view is not attached to the controller as its sink, so nothing the page
/// reports reaches the view: each test decides on its own what the view does
/// after the terminal lost the end of its rows.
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

    // MARK: Helpers

    /// Loads the page at the size of a phone, fits it and fills its screen.
    private func openTerminal() async throws {
        let scene = try XCTUnwrap(
            UIApplication.shared.connectedScenes.compactMap { $0 as? UIWindowScene }.first)
        controller = GuestHostController()
        view = GuestTerminalUIView(frame: CGRect(x: 0, y: 0, width: 402, height: 700))
        window = UIWindow(windowScene: scene)
        window.addSubview(view)
        window.isHidden = false
        view.attach(to: controller)
        page = try XCTUnwrap(view.subviews.compactMap { $0 as? WKWebView }.first)

        try await waitUntil("the page did not load") {
            try await self.evaluate("typeof exports === 'object' && !!exports.getSize") as? Bool == true
        }
        // The font is fitted now, so a later report does not change it.
        view.reportSize()
        try await waitUntil("the terminal was not fitted") {
            self.controller.terminalSize.columns >= GuestTerminalSize.minimumColumns
                && self.controller.terminalSize.rows > GuestTerminalSize.minimumRows
        }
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
