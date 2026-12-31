import XCTest

/// The chat, which is the first screen of the app.
///
/// The `chat` fixture provider answers by the words of the prompt, see
/// `LoopbackFixture.answerChat`.
final class ChatUITests: XCTestCase {
    /// The first launch of a simulator imports the guest root.
    private let startTimeout: TimeInterval = 300
    private let turnTimeout: TimeInterval = 90

    private var app: XCUIApplication!

    override func setUpWithError() throws {
        continueAfterFailure = false
        app = XCUIApplication()
    }

    override func tearDownWithError() throws {
        app = nil
    }

    func testAPromptTypedDuringTheStartGetsAReplyInParts() {
        launch(arguments: ["-leghost-slow-start"])
        XCTAssertTrue(app.staticTexts["chat-empty"].waitForExistence(timeout: 30), "the chat is not the first screen")
        XCTAssertFalse(app.buttons["terminal-chat"].isHittable, "the terminal takes touches behind the chat")
        XCTAssertTrue(app.staticTexts["chat-starting"].waitForExistence(timeout: 30), "the start is not shown")
        attachScreenshot("empty")
        send("hello there")
        XCTAssertTrue(app.staticTexts["chat-prompt"].waitForExistence(timeout: 10))
        XCTAssertTrue(app.staticTexts["chat-starting"].exists, "the prompt did not wait for the start")

        XCTAssertTrue(reply("first part").waitForExistence(timeout: startTimeout), "no reply")
        XCTAssertFalse(reply("second part").exists, "the reply came in one piece")
        XCTAssertTrue(app.buttons["chat-stop"].exists)
        XCTAssertFalse(app.staticTexts["chat-starting"].exists)
        XCTAssertTrue(reply("first part. Here is the second part").waitForExistence(timeout: turnTimeout))
        XCTAssertTrue(app.buttons["chat-send"].waitForExistence(timeout: turnTimeout), "the turn did not end")

        send("use a tool")
        let tool = app.buttons["chat-tool"]
        XCTAssertTrue(reply("IOS_FIXTURE_FINAL_RESPONSE").waitForExistence(timeout: turnTimeout))
        XCTAssertEqual(tool.label, "Ran a command: IOS_FIXTURE_TOOL_RESULT")
        tool.tap()
        XCTAssertTrue(app.staticTexts["printf IOS_FIXTURE_TOOL_RESULT"].waitForExistence(timeout: 10),
                      "the command is not shown")
        app.buttons["chat-detail-done"].tap()
    }

    func testARunningTurnIsStoppedAndANewConversationIsEmpty() {
        launch()
        send("hold this")
        XCTAssertTrue(reply("first part").waitForExistence(timeout: startTimeout), "no reply")
        attachScreenshot("running")
        app.buttons["chat-stop"].tap()
        XCTAssertTrue(app.staticTexts["chat-stopped"].waitForExistence(timeout: turnTimeout), "the turn did not stop")
        XCTAssertTrue(reply("first part").exists, "the stop removed the text")
        XCTAssertFalse(app.buttons["chat-retry"].exists)

        app.buttons["chat-new"].tap()
        XCTAssertTrue(app.staticTexts["chat-empty"].waitForExistence(timeout: 10))
        XCTAssertFalse(app.staticTexts["chat-prompt"].exists)
        send("hello again")
        XCTAssertTrue(reply("second part").waitForExistence(timeout: turnTimeout), "the new conversation is dead")
        XCTAssertEqual(app.staticTexts.matching(identifier: "chat-prompt").count, 1)
    }

    func testAFailedTurnNamesItsCauseAndIsRetriedWithoutTyping() {
        launch()
        for (status, sentence) in [(401, "refused the API key"), (429, "rate limit"), (500, "could not finish")] {
            send("fail \(status)")
            let error = app.staticTexts["chat-error"]
            XCTAssertTrue(error.waitForExistence(timeout: startTimeout), "\(status) is not shown")
            XCTAssertTrue(error.label.contains(sentence), error.label)
            XCTAssertFalse(anyText("IOS_FIXTURE_PROVIDER_ERROR").exists, "the raw error is not behind a tap")
            if status == 401 { attachScreenshot("failed") }
            app.buttons["chat-error-details"].tap()
            XCTAssertTrue(anyText("IOS_FIXTURE_PROVIDER_ERROR").waitForExistence(timeout: 10), "no raw error")
            app.buttons["chat-detail-done"].tap()

            app.buttons["chat-retry"].tap()
            XCTAssertTrue(reply("second part").waitForExistence(timeout: turnTimeout), "the retry got no reply")
            XCTAssertTrue(app.buttons["chat-send"].waitForExistence(timeout: turnTimeout))
            XCTAssertFalse(error.exists, "the failed turn is still shown")
            XCTAssertEqual(app.staticTexts.matching(identifier: "chat-prompt").count, 1)
            app.buttons["chat-new"].tap()
        }
    }

    func testAProviderThatCannotBeReachedLeadsToTheSettings() {
        launch("unreachable")
        send("hello")
        let error = app.staticTexts["chat-error"]
        XCTAssertTrue(error.waitForExistence(timeout: startTimeout), "the failure is not shown")
        XCTAssertTrue(error.label.contains("no network"), error.label)
        app.buttons["chat-error-settings"].tap()
        XCTAssertTrue(app.buttons["settings-provider"].waitForExistence(timeout: 10))
    }

    func testTheBackgroundInterruptsATurnAndKeepsTheConversation() {
        launch()
        send("hello")
        XCTAssertTrue(reply("second part").waitForExistence(timeout: startTimeout), "no reply")
        XCTAssertTrue(app.buttons["chat-send"].waitForExistence(timeout: turnTimeout))
        send("hold this")
        XCTAssertTrue(app.staticTexts.matching(identifier: "chat-reply").element(boundBy: 1)
            .waitForExistence(timeout: turnTimeout), "the second turn did not start")

        XCUIDevice.shared.press(.home)
        XCTAssertTrue(app.wait(for: .runningBackground, timeout: 30))
        // iOS gives the app a moment before it suspends it.
        sleep(5)
        app.activate()

        XCTAssertTrue(app.staticTexts["chat-interrupted"].waitForExistence(timeout: startTimeout),
                      "the cut turn is not marked")
        XCTAssertTrue(reply("second part").exists, "the conversation is gone")
        app.buttons["chat-retry"].tap()
        XCTAssertTrue(app.buttons["chat-stop"].waitForExistence(timeout: 10))
        XCTAssertTrue(app.staticTexts["chat-interrupted"].waitForNonExistence(timeout: 10))
        XCTAssertTrue(app.staticTexts.matching(identifier: "chat-reply").element(boundBy: 1)
            .waitForExistence(timeout: startTimeout), "the retry got no reply")
        XCTAssertEqual(app.staticTexts.matching(identifier: "chat-prompt").count, 2)

        // The guest keeps the conversation when iOS ends the app.
        app.terminate()
        launch(reset: false)
        XCTAssertTrue(reply("second part").waitForExistence(timeout: startTimeout), "the relaunch lost the conversation")
        XCTAssertTrue(app.staticTexts["chat-interrupted"].waitForExistence(timeout: 10))
    }

    func testTheSettingsOpenEveryScreen() {
        launch()
        app.buttons["chat-settings"].tap()
        open("settings-provider", shows: app.secureTextFields["provider-api-key"], close: "provider-cancel")
        open("settings-shortcuts", shows: app.textFields["shortcut-name"], close: "shortcut-done")
        open("settings-about", shows: app.buttons["about-privacy"], close: "about-done")

        app.descendants(matching: .any)["settings-diagnostics"].firstMatch.tap()
        XCTAssertTrue(app.staticTexts["diagnostics-state"].waitForExistence(timeout: 10), "no diagnostics")
        app.navigationBars.buttons.element(boundBy: 0).tap()

        app.buttons["settings-terminal"].tap()
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout), "no terminal")
        XCTAssertTrue(app.otherElements["guest-terminal"].isHittable)
        XCTAssertFalse(app.textFields["chat-input"].exists)
        // The terminal that was behind the chat takes input.
        GuestScreen.openComposer(app, input: "typed here")
        app.buttons["terminal-chat"].tap()
        XCTAssertTrue(app.staticTexts["chat-empty"].waitForExistence(timeout: 10), "no way back to the chat")
        XCTAssertFalse(app.keyboards.firstMatch.exists, "the terminal kept the keyboard")
    }

    func testAnExamplePreservesTypedText() {
        launch()
        let field = app.descendants(matching: .any)["chat-input"].firstMatch
        XCTAssertTrue(field.waitForExistence(timeout: 30))
        field.tap()
        field.typeText("Please")
        app.buttons["example-files"].tap()
        XCTAssertEqual(field.value as? String, "Please\nImport a file from Files")
        XCTAssertFalse(app.staticTexts["chat-prompt"].exists)
        let keyboard = app.keyboards.firstMatch
        XCTAssertTrue(keyboard.waitForExistence(timeout: 5))
        let scroll = app.scrollViews["chat-examples"]
        scroll.coordinate(withNormalizedOffset: CGVector(dx: 0.95, dy: 0.9)).tap()
        let dismissed = XCTNSPredicateExpectation(predicate: NSPredicate(format: "exists == false"), object: keyboard)
        XCTAssertEqual(XCTWaiter.wait(for: [dismissed], timeout: 5), .completed)
        XCTAssertEqual(field.value as? String, "Please\nImport a file from Files")
    }

    private func requestPhotos(allow: Bool) {
        app.resetAuthorizationStatus(for: .photos)
        launch()
        let system = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        // Query only the permission alert. Walking the entire SpringBoard tree
        // twice can outlast the bridge deadline on a busy simulator.
        let buttons = system.alerts.firstMatch.buttons
        let id = allow ? "kTCCServicePhotos-allow-button" : "kTCCServicePhotos-deny-button"
        // SpringBoard exposes both the outer button and a nested button with this ID.
        let choice = buttons.matching(identifier: id).firstMatch
        example("videos", "Find recent videos in Photos")
        requireSheet(choice)
        choice.tap()
    }

    func testChatVideoExample() {
        requestPhotos(allow: true)
        completed()
    }

    func testDeniedVideosStayHidden() {
        requestPhotos(allow: false)
        app.terminate()
        launch()
        XCTAssertTrue(app.buttons["example-files"].waitForExistence(timeout: 30))
        XCTAssertFalse(app.buttons["example-videos"].exists)
    }

    func testChatFilesExample() {
        launch(arguments: ["-leghost-chat-document"])
        example("files", "Import a file from Files")
        pickDocument()
        completed()
    }

    func testChatTextShortcut() { shortcut("Text", prompt: "Run Example with the text Hello") }

    func testChatJSONShortcut() { shortcut("JSON", prompt: "Run Example with JSON {\"message\":\"Hello\"}") }

    func testChatFileShortcut() {
        shortcut("File", prompt: "Import a file from Files and run Example with it, replacing the clipboard")
    }

    private func shortcut(_ kind: String, prompt: String) {
        launch(arguments: ["-leghost-shortcuts-fixture", "-leghost-chat-document"])
        let add = app.buttons["example-add"]
        XCTAssertTrue(add.waitForExistence(timeout: 30))
        add.tap()
        let name = app.textFields["shortcut-name"]
        XCTAssertTrue(name.waitForExistence(timeout: 10))
        if kind != "Text" {
            app.buttons["shortcut-input-kind"].tap()
            let option = NSPredicate(format: "label == %@ AND identifier != 'attach-files'", kind)
            app.buttons.matching(option).firstMatch.tap()
        }
        name.tap()
        name.typeText("Example")
        app.buttons["shortcut-save"].tap()
        app.buttons["shortcut-done"].tap()
        example("Example", prompt)
        if kind == "File" { pickDocument() }
        let allow = app.alerts["Run Shortcut?"].buttons["Allow"]
        requireSheet(allow)
        allow.tap()
        completed()
    }

    private func example(_ id: String, _ prompt: String) {
        let add = app.buttons["chat-add"]
        let ready = XCTNSPredicateExpectation(predicate: NSPredicate(format: "exists == true AND enabled == true"), object: add)
        XCTAssertEqual(XCTWaiter.wait(for: [ready], timeout: startTimeout), .completed)
        let button = app.buttons["example-\(id)"]
        XCTAssertTrue(button.waitForExistence(timeout: 30))
        button.tap()
        let field = app.descendants(matching: .any)["chat-input"].firstMatch
        XCTAssertEqual(field.value as? String, prompt)
        XCTAssertFalse(app.staticTexts["chat-prompt"].exists)
        app.buttons["chat-send"].tap()
    }

    private func requireSheet(_ item: XCUIElement, line: UInt = #line) {
        guard !item.waitForExistence(timeout: 45) else { return }
        attachScreenshot("Missing native control")
        XCTFail("Expected native control missing: \(item)", line: line)
    }

    private func pickDocument() {
        // Files opens either in Documents or one level up at On My iPhone.
        // Tap the cell itself. Tapping its text can leave the folder unopened.
        let folder = "LegHost, Container"
        let entry = app.cells.matching(NSPredicate(format: "identifier == %@ OR label BEGINSWITH 'Example'", folder)).firstMatch
        requireSheet(entry)
        if entry.identifier == folder {
            entry.tap()
            let file = app.cells.matching(NSPredicate(format: "label BEGINSWITH 'Example'")).firstMatch
            requireSheet(file)
            file.tap()
        } else {
            entry.tap()
        }
        let open = app.buttons["Open"]
        if open.waitForExistence(timeout: 2) { open.tap() }
    }

    func testChatPhotoPreview() {
        launch(arguments: ["-leghost-image-fixture", "png"])
        preview("Photo", prompt: "Inspect photo")
    }

    func testChatFilePreview() {
        launch(arguments: ["-leghost-chat-document"])
        preview("File", prompt: "Read this")
    }

    func testChatPastePreview() {
        launch(arguments: ["-leghost-chat-paste"])
        preview("Paste", prompt: "Read this")
    }

    private func preview(_ source: String, prompt: String) {
        let add = app.buttons["chat-add"]
        let enabled = NSPredicate(format: "exists == true AND enabled == true")
        for attempt in 1...2 {
            let ready = XCTNSPredicateExpectation(predicate: enabled, object: add)
            XCTAssertEqual(XCTWaiter.wait(for: [ready], timeout: startTimeout), .completed)
            add.tap()
            app.buttons["chat-add-\(source)"].tap()
            if source == "File" { pickDocument() }
            let item = app.staticTexts["chat-preview"]
            XCTAssertTrue(item.waitForExistence(timeout: 10))
            XCTAssertFalse(app.staticTexts["chat-prompt"].exists)
            if attempt == 1 {
                app.buttons["chat-remove"].tap()
                XCTAssertFalse(item.exists)
            }
        }
        send(prompt)
        completed()
    }

    private func completed() {
        if !reply("IOS_FIXTURE_FINAL_RESPONSE").waitForExistence(timeout: turnTimeout) {
            attachScreenshot("Unconfirmed turn")
            XCTFail("Fixture did not confirm the turn.")
        }
    }

    // MARK: Helpers

    private func launch(_ scenario: String = "chat", reset: Bool = true, arguments: [String] = []) {
        app.launchArguments = ["-leghost-provider", "anthropic", "-leghost-fixture", scenario]
            + (reset ? ["-leghost-fixture-reset"] : []) + arguments
        app.launch()
    }

    private func send(_ prompt: String) {
        let input = app.descendants(matching: .any)["chat-input"].firstMatch
        XCTAssertTrue(input.waitForExistence(timeout: 30), "the input is missing")
        input.tap()
        input.typeText(prompt)
        app.buttons["chat-send"].tap()
    }

    private func reply(_ text: String) -> XCUIElement {
        app.staticTexts.matching(NSPredicate(format: "identifier == 'chat-reply' AND label CONTAINS %@", text)).firstMatch
    }

    private func anyText(_ text: String) -> XCUIElement {
        app.staticTexts.matching(NSPredicate(format: "label CONTAINS %@", text)).firstMatch
    }

    private func open(_ row: String, shows element: XCUIElement, close: String) {
        app.buttons[row].tap()
        XCTAssertTrue(element.waitForExistence(timeout: 10), "\(row) opened nothing")
        app.buttons[close].tap()
        XCTAssertTrue(app.buttons["settings-terminal"].waitForExistence(timeout: 10))
    }

    private func attachScreenshot(_ name: String) {
        let attachment = XCTAttachment(screenshot: app.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }
}
