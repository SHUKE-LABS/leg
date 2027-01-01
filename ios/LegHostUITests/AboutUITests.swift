import XCTest

/// The About screen of the app, before the provider setup and while the guest
/// runs.
final class AboutUITests: XCTestCase {
    private let startTimeout: TimeInterval = 300

    private var app: XCUIApplication!

    override func setUpWithError() throws {
        continueAfterFailure = false
        app = XCUIApplication()
        app.launchEnvironment["LEGHOST_TERMINAL"] = "1"
    }

    override func tearDownWithError() throws {
        app = nil
    }

    func testTheNoticesAreReadableAndTheGuestIsResetAtTheNextLaunch() {
        // The setup form of the first launch offers the same screen.
        launch(["-leghost-fixture-reset", "-leghost-provider-reset"])
        XCTAssertTrue(app.secureTextFields["provider-api-key"].waitForExistence(timeout: 60),
                      "the provider setup form is missing")
        openAbout()
        openDocument("about-privacy", containing: "Leg for iOS")
        openDocument("about-notices", containing: "Alpine Linux packages")
        app.buttons["about-done"].tap()

        saveProvider()
        XCTAssertTrue(rootState.waitForExistence(timeout: startTimeout), "the guest did not start")

        openAbout()
        app.buttons["about-reset-guest"].tap()
        app.alerts.buttons["Reset"].tap()
        XCTAssertTrue(app.staticTexts["about-reset-pending"].waitForExistence(timeout: 10),
                      "the pending reset is not shown")
        app.buttons["about-done"].tap()

        // The provider comes from the saved item, so a start that reaches the
        // guest shows that the reset kept it.
        app.terminate()
        launch([])
        XCTAssertTrue(rootState.waitForExistence(timeout: startTimeout), "the reset lost the provider")
        XCTAssertEqual(rootState.label, "imported root", "the reset kept the root")

        app.terminate()
        launch([])
        XCTAssertTrue(rootState.waitForExistence(timeout: startTimeout), "the guest did not start again")
        XCTAssertEqual(rootState.label, "reused verified root", "the reset was used twice")
    }

    // MARK: Helpers

    private var rootState: XCUIElement { app.staticTexts["guest-root-state"] }

    private func launch(_ arguments: [String]) {
        app.launchArguments = ["-leghost-fixture", "success"] + arguments
        app.launch()
    }

    private func openAbout() {
        let about = app.buttons["about"]
        XCTAssertTrue(about.waitForExistence(timeout: 30), "the About control is missing")
        // The setup form scrolls, and the control is at its end.
        if !about.isHittable { app.swipeUp() }
        about.tap()
        XCTAssertTrue(app.buttons["about-done"].waitForExistence(timeout: 30), "About did not open")
    }

    private func openDocument(_ identifier: String, containing text: String) {
        let row = app.descendants(matching: .any)[identifier].firstMatch
        XCTAssertTrue(row.waitForExistence(timeout: 10), "\(identifier) is missing")
        row.tap()
        let document = app.textViews["about-document"]
        XCTAssertTrue(document.waitForExistence(timeout: 30), "\(identifier) did not open")
        XCTAssertTrue((document.value as? String ?? "").contains(text), "\(identifier) lacks its text")
        app.navigationBars.buttons.element(boundBy: 0).tap()
        XCTAssertTrue(app.buttons["about-done"].waitForExistence(timeout: 10))
    }

    private func saveProvider() {
        // The form carries the default model. The user replaces it, so the
        // field is emptied before the new model is typed. The model is typed
        // first, because the keyboard of the key field covers the field below
        // it.
        let model = app.textFields["provider-model"]
        XCTAssertTrue(model.waitForExistence(timeout: 30), "the model field is missing")
        replaceText(model, with: "claude-ios-fixture")
        let apiKey = app.secureTextFields["provider-api-key"]
        apiKey.tap()
        apiKey.typeText("IOS_FIXTURE_CREDENTIAL_SENTINEL")
        app.buttons["provider-save"].tap()
    }

    /// Replaces the contents of a text field through the simulator keyboard.
    ///
    /// The form carries a model already, so the field is emptied before the
    /// new text is typed. A typed text would be added to the model.
    private func replaceText(_ field: XCUIElement, with text: String) {
        // Tap the trailing edge so the delete keys start at the end.
        field.coordinate(withNormalizedOffset: CGVector(dx: 0.98, dy: 0.5)).tap()
        let current = field.value as? String ?? ""
        // The delete key of the keyboard is named "delete".
        let delete = app.keys.matching(NSPredicate(format: "label ==[c] 'delete'")).firstMatch
        for _ in current {
            delete.tap()
        }
        field.typeText(text)
    }
}
