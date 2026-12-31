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

    func testAProviderThatCannotBeReachedLeadsToItsSetup() {
        launch("unreachable")
        send("hello")
        let error = app.staticTexts["chat-error"]
        XCTAssertTrue(error.waitForExistence(timeout: startTimeout), "the failure is not shown")
        XCTAssertTrue(error.label.contains("no network"), error.label)
        app.buttons["chat-error-provider"].tap()
        XCTAssertTrue(app.secureTextFields["provider-api-key"].waitForExistence(timeout: 10))
    }

    func testTheBackgroundInterruptsATurnAndKeepsTheConversation() {
        launch()
        send("hello")
        XCTAssertTrue(reply("second part").waitForExistence(timeout: startTimeout), "no reply")
        XCTAssertTrue(app.buttons["chat-send"].waitForExistence(timeout: turnTimeout))
        send("hold this")
        XCTAssertTrue(app.textViews.matching(identifier: "chat-reply").element(boundBy: 1)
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
        XCTAssertTrue(app.textViews.matching(identifier: "chat-reply").element(boundBy: 1)
            .waitForExistence(timeout: startTimeout), "the retry got no reply")
        XCTAssertEqual(app.staticTexts.matching(identifier: "chat-prompt").count, 2)

        // The guest keeps the conversation when iOS ends the app.
        app.terminate()
        launch(reset: false)
        XCTAssertTrue(reply("second part").waitForExistence(timeout: startTimeout), "the relaunch lost the conversation")
        XCTAssertTrue(app.staticTexts["chat-interrupted"].waitForExistence(timeout: 10))
    }

    func testTheSideListReopensAConversationAndLeadsToEveryScreen() {
        launch()
        send("the first one")
        XCTAssertTrue(reply("second part").waitForExistence(timeout: startTimeout), "no reply")
        XCTAssertTrue(app.buttons["chat-send"].waitForExistence(timeout: turnTimeout))
        app.buttons["chat-new"].tap()
        send("hold the other one")
        XCTAssertTrue(reply("first part").waitForExistence(timeout: turnTimeout))

        // The list opens another conversation while a turn runs.
        app.buttons["chat-list"].tap()
        let rows = app.buttons.matching(identifier: "list-conversation")
        let first = rows.containing(NSPredicate(format: "label CONTAINS 'the first one'")).firstMatch
        XCTAssertTrue(first.waitForExistence(timeout: 30), "the conversation is not listed")
        XCTAssertEqual(rows.count, 2)
        XCTAssertFalse(app.buttons["chat-list"].isHittable, "the chat behind the list takes touches")
        first.tap()
        XCTAssertTrue(reply("second part").waitForExistence(timeout: 30), "the messages are not there")
        XCTAssertEqual(app.staticTexts["chat-title"].label, "the first one")
        XCTAssertEqual(app.staticTexts.matching(identifier: "chat-prompt").count, 1)
        send("go on here")
        XCTAssertTrue(app.textViews.matching(identifier: "chat-reply").element(boundBy: 1)
            .waitForExistence(timeout: turnTimeout), "the old conversation takes no prompt")

        app.buttons["chat-list"].tap()
        open("list-provider", shows: app.secureTextFields["provider-api-key"], close: "provider-cancel")
        open("list-shortcuts", shows: app.textFields["shortcut-name"], close: "shortcut-done")
        app.buttons["list-about"].tap()
        XCTAssertTrue(app.buttons["about-privacy"].waitForExistence(timeout: 10), "no About")
        app.buttons["about-diagnostics"].tap()
        XCTAssertTrue(app.staticTexts["diagnostics-state"].waitForExistence(timeout: 10), "no diagnostics")
        app.navigationBars.buttons.element(boundBy: 0).tap()
        app.buttons["about-done"].tap()

        app.buttons["list-terminal"].tap()
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout), "no terminal")
        XCTAssertTrue(app.otherElements["guest-terminal"].isHittable)
        XCTAssertFalse(app.textFields["chat-input"].exists)
        // The terminal that was behind the chat takes input.
        GuestScreen.openComposer(app, input: "typed here")
        app.buttons["terminal-chat"].tap()
        XCTAssertTrue(app.buttons["chat-list"].waitForExistence(timeout: 10), "no way back to the chat")
        XCTAssertFalse(app.keyboards.firstMatch.exists, "the terminal kept the keyboard")
    }

    func testTheFirstRunAsksForAProviderAndThenOpensTheChat() {
        app.launchArguments = ["-leghost-fixture", "chat", "-leghost-fixture-reset", "-leghost-provider-reset"]
        app.launch()
        let key = app.secureTextFields["provider-api-key"]
        XCTAssertTrue(key.waitForExistence(timeout: 60), "the first screen is not the provider setup")
        XCTAssertFalse(app.buttons["chat-list"].exists)
        XCTAssertFalse(app.staticTexts["guest-fixture-state"].exists, "the first screen shows diagnostics")
        attachScreenshot("first-run")
        key.tap()
        key.typeText("IOS_FIXTURE_CREDENTIAL_SENTINEL")
        let model = app.textFields["provider-model"]
        model.tap()
        model.typeText("claude-ios-fixture")
        app.buttons["provider-save"].tap()

        XCTAssertTrue(app.staticTexts["chat-empty"].waitForExistence(timeout: 30), "the chat did not open")
        send("hello")
        XCTAssertTrue(reply("second part").waitForExistence(timeout: startTimeout), "the saved provider is not used")
    }

    func testAReplyRendersMarkdownAndItsTextIsCopied() {
        launch()
        send("Markdown please")
        let text = reply("Two ways to list files")
        XCTAssertTrue(text.waitForExistence(timeout: startTimeout), "no reply")
        let value = text.value as? String ?? ""
        for mark in ["## ", "**", "`", "](https"] {
            XCTAssertFalse(value.contains(mark), "\(mark) is shown: \(value)")
        }
        XCTAssertTrue(value.contains("•\tIt also reads subfolders"), value)
        XCTAssertTrue(app.links["manual"].exists, "the link is not one")

        text.coordinate(withNormalizedOffset: CGVector(dx: 0.2, dy: 0.05)).press(forDuration: 1.2)
        let copy = app.menuItems["Copy"].firstMatch
        XCTAssertTrue(copy.waitForExistence(timeout: 10), "the text cannot be selected")
        copy.tap()
    }

    /// The chat and the side list with the largest standard text, in both
    /// languages and both appearances. The screenshots go into the pull request.
    func testTheScreensFitTheLargestTextInBothLanguages() throws {
        guard #available(iOS 17.0, *) else { throw XCTSkip("the audit needs iOS 17") }
        defer { XCUIDevice.shared.appearance = .light }
        for (language, appearance, listTitle) in [
            ("en", XCUIDevice.Appearance.light, "Chats"), ("zh-Hans", .dark, "对话"),
        ] {
            XCUIDevice.shared.appearance = appearance
            launch(arguments: ["-AppleLanguages", "(\(language))", "-AppleLocale", language == "en" ? "en_US" : "zh_CN",
                               "-UIPreferredContentSizeCategoryName", "UICTContentSizeCategoryXXXL"])
            XCTAssertTrue(app.staticTexts["chat-empty"].waitForExistence(timeout: 30))
            XCTAssertTrue(app.staticTexts["chat-starting"].waitForNonExistence(timeout: startTimeout))
            try audit("empty-\(language)")
            send("Markdown please")
            XCTAssertTrue(reply("Two ways to list files").waitForExistence(timeout: turnTimeout), "no reply")
            XCTAssertTrue(app.buttons["chat-send"].waitForExistence(timeout: turnTimeout))
            try audit("reply-\(language)")
            send("fail 401")
            XCTAssertTrue(app.staticTexts["chat-error"].waitForExistence(timeout: turnTimeout))
            try audit("failed-\(language)")

            app.buttons["chat-list"].tap()
            XCTAssertTrue(app.buttons["list-conversation"].firstMatch.waitForExistence(timeout: 30))
            XCTAssertEqual(app.staticTexts["list-title"].label, listTitle)
            try audit("list-\(language)")
            app.terminate()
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
        app.textViews.matching(NSPredicate(format: "identifier == 'chat-reply' AND value CONTAINS %@", text)).firstMatch
    }

    /// Keeps a picture of the screen and lets the system look for cut text, low
    /// contrast, small targets and missing labels.
    @available(iOS 17.0, *)
    private func audit(_ name: String) throws {
        // The audit hides the keyboard, and a page that moves then fails the
        // contrast check. The side list hides it before.
        if app.keyboards.firstMatch.exists {
            app.buttons["chat-list"].tap()
            app.buttons["list-close"].tap()
            XCTAssertTrue(app.keyboards.firstMatch.waitForNonExistence(timeout: 10))
            XCTAssertTrue(app.buttons["list-close"].waitForNonExistence(timeout: 10))
        }
        attachScreenshot(name)
        var issues: [String] = []
        // One by one, and the ones that change the text size last: the page
        // moves then, and the other checks would look at the wrong place.
        let audits: [XCUIAccessibilityAuditType] = [
            [.contrast, .elementDetection, .hitRegion, .sufficientElementDescription, .trait], .textClipped, .dynamicType,
        ]
        for audit in audits {
            try app.performAccessibilityAudit(for: audit) { issue in
                // The audit also sees the terminal behind the chat and the
                // chat behind the list. VoiceOver does not.
                guard let element = issue.element, element.isHittable else { return true }
                // The title is one line on purpose and ends in an ellipsis. The
                // Chinese hint is reported on the large phone although the
                // picture shows both of its lines whole.
                if issue.auditType == .textClipped,
                   ["chat-title", "chat-error-hint"].contains(element.identifier) { return true }
                issues.append("\(issue.compactDescription): \(element.debugDescription.prefix(200))")
                return true
            }
        }
        XCTAssertEqual(issues, [], name)
    }

    private func anyText(_ text: String) -> XCUIElement {
        app.staticTexts.matching(NSPredicate(format: "label CONTAINS %@", text)).firstMatch
    }

    private func open(_ row: String, shows element: XCUIElement, close: String) {
        app.buttons[row].tap()
        XCTAssertTrue(element.waitForExistence(timeout: 10), "\(row) opened nothing")
        app.buttons[close].tap()
        XCTAssertTrue(app.buttons["list-terminal"].waitForExistence(timeout: 10))
    }

    private func attachScreenshot(_ name: String) {
        let attachment = XCTAttachment(screenshot: app.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }
}
