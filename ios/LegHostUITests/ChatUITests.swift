import XCTest
import notify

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
        // The name is the one of `SlowStartHold.releaseName` in the app.
        XCTAssertEqual(notify_post("com.shukelabs.leg.slow-start.release"), 0, "the start was not released")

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
