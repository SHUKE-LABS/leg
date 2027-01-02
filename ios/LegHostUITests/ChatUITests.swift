import UIKit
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
        XCTAssertEqual(notify_post("com.shukelabs.leg.chat.resume"), 0, "the second part was not released")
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

    private func requestPhotos(allow: Bool, prompt: String? = nil) {
        app.resetAuthorizationStatus(for: .photos)
        launch()
        let system = XCUIApplication(bundleIdentifier: "com.apple.springboard")
        // Query only the permission alert. Walking the entire SpringBoard tree
        // twice can outlast the bridge deadline on a busy simulator.
        let buttons = system.alerts.firstMatch.buttons
        let id = allow ? "kTCCServicePhotos-allow-button" : "kTCCServicePhotos-deny-button"
        // SpringBoard exposes both the outer button and a nested button with this ID.
        let choice = buttons.matching(identifier: id).firstMatch
        if let prompt {
            _ = readyAddButton()
            send(prompt)
        } else {
            example("videos", "Find recent videos in Photos")
        }
        requireSheet(choice)
        choice.tap()
    }

    func testChatManagedVideo() {
        requestPhotos(allow: true, prompt: "Show the thirty-second video")
        let alert = app.alerts["Copy video?"]
        let allow = alert.buttons["Allow"]
        // The search before the question can miss its deadline while
        // SpringBoard delivers the grant. Retry once after that turn ends.
        let retry = app.buttons["chat-retry"]
        if !allow.waitForExistence(timeout: 45), retry.exists { retry.tap() }
        requireSheet(allow)
        let review = NSPredicate(format: "label BEGINSWITH %@ AND label ENDSWITH %@",
                                 "Copy the video ", " from Photos into leg's files as Clip.mp4.")
        XCTAssertTrue(alert.staticTexts.matching(review).firstMatch.exists,
                      "the question does not name the copy: \(alert.staticTexts.allElementsBoundByIndex.map(\.label))")
        allow.tap()
        completed()
        let card = app.buttons["chat-media"]
        XCTAssertTrue(card.waitForExistence(timeout: 20))
        XCTAssertEqual(card.label, "Video, Clip.mp4")
        XCTAssertEqual(card.value as? String, "0:30")
        card.tap()
        let preview = app.otherElements["QLPreviewControllerView"].firstMatch
        requireSheet(preview)
        let play = app.buttons["Play"].firstMatch
        if !play.waitForExistence(timeout: 3) {
            preview.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.4)).tap()
        }
        requireSheet(play)
        play.tap()

        // Quick Look can keep reporting Play and 0:00 during playback.
        // Let the controls fade before comparing the clock in the clip.
        Thread.sleep(forTimeInterval: 5)
        if let first = videoClock() {
            let deadline = Date().addingTimeInterval(10)
            repeat {
                Thread.sleep(forTimeInterval: 2)
                if let current = videoClock(), current != first { return }
            } while Date() < deadline
        }
        attachScreenshot("Video clock did not advance")
        add(XCTAttachment(string: app.debugDescription))
        XCTFail("Quick Look did not show the video clock advancing.")
    }

    private func videoClock() -> Data? {
        guard let screen = app.screenshot().image.cgImage else { return nil }
        // The 160 x 96 fixture is aspect-fitted and centered. Its seconds
        // and milliseconds occupy x=50...100, y=5...17 in the source.
        let scale = min(CGFloat(screen.width) / 160, CGFloat(screen.height) / 96)
        let clock = CGRect(x: CGFloat(screen.width) / 2 - 30 * scale,
                           y: CGFloat(screen.height) / 2 - 43 * scale,
                           width: 50 * scale, height: 12 * scale)
        guard let crop = screen.cropping(to: clock.integral) else { return nil }
        return UIImage(cgImage: crop).pngData()
    }

    func testChatManagedImage() {
        launch()
        prepareDocument()
        example("files", "Import a file from Files")
        pickDocument("Pattern")
        completed()
        let card = app.buttons["chat-media"]
        XCTAssertTrue(card.waitForExistence(timeout: 20))
        XCTAssertEqual(card.label, "Photo, Pattern.png")
        app.terminate()
        launch(reset: false)
        XCTAssertTrue(card.waitForExistence(timeout: startTimeout))
        XCTAssertEqual(card.label, "Photo, Pattern.png")
        card.tap()
        // Quick Look hides its toolbar while showing an image full screen.
        requireSheet(app.otherElements["QLPreviewControllerView"].firstMatch)
    }

    func testChatVideoExample() {
        requestPhotos(allow: true)
        // SpringBoard can take longer than the 30 s bridge deadline to
        // deliver the grant. Retry once through the UI after that turn ends.
        XCTAssertTrue(app.buttons["chat-send"].waitForExistence(timeout: turnTimeout))
        let retry = app.buttons["chat-retry"]
        if retry.exists { retry.tap() }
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
        launch()
        prepareDocument()
        example("files", "Import a file from Files")
        pickDocument()
        completed()
        XCTAssertFalse(app.buttons["chat-media"].exists)
        send("Replay a missing copy")
        let missing = app.staticTexts["chat-media-missing"]
        XCTAssertTrue(missing.waitForExistence(timeout: turnTimeout))
        XCTAssertEqual(missing.label, "The copy of Old.png is no longer available.")
        XCTAssertFalse(app.buttons["chat-media"].exists)
    }

    func testChatTextShortcut() {
        shortcut("Text", prompt: "Run Example with the text Hello", review: "Text input (5 characters)")
    }

    func testChatJSONShortcut() {
        shortcut("JSON", prompt: "Run Example with JSON {\"message\":\"Hello\"}",
                 review: "JSON object with fields: message")
    }

    func testChatFileShortcut() {
        shortcut("File", prompt: "Import a file from Files and run Example with it, replacing the clipboard",
                 review: "The file Example.txt passes through the clipboard and replaces what is there now.")
    }

    /// A refusal ends the one request: the command sees `user_refused`.
    func testChatRefusedShortcut() {
        addExampleShortcut("Text")
        send("Refuse Example")
        let refuse = app.alerts["Run Shortcut?"].buttons["Don't allow"]
        requireSheet(refuse)
        refuse.tap()
        completed()
    }

    private func shortcut(_ kind: String, prompt: String, review: String) {
        addExampleShortcut(kind)
        if kind == "File" { prepareDocument() }
        example("Example", prompt)
        if kind == "File" { pickDocument() }
        let alert = app.alerts["Run Shortcut?"]
        let allow = alert.buttons["Allow"]
        requireSheet(allow)
        XCTAssertTrue(alert.staticTexts["Example\n\(review)"].exists,
                      "the question does not name the Shortcut and its input: \(alert.staticTexts.allElementsBoundByIndex.map(\.label))")
        allow.tap()
        completed()
    }

    private func addExampleShortcut(_ kind: String) {
        launch(arguments: ["-leghost-shortcuts-fixture"])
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
    }

    private func readyAddButton() -> XCUIElement {
        let add = app.buttons["chat-add"]
        let ready = XCTNSPredicateExpectation(predicate: NSPredicate(format: "exists == true AND enabled == true"), object: add)
        XCTAssertEqual(XCTWaiter.wait(for: [ready], timeout: startTimeout), .completed)
        return add
    }

    private func example(_ id: String, _ prompt: String) {
        _ = readyAddButton()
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
        add(XCTAttachment(string: app.debugDescription))
        XCTFail("Expected native control missing: \(item)", line: line)
    }

    // Open Files before starting a timed bridge request so the system
    // picker has already loaded the local provider and remembers its location.
    private func prepareDocument() {
        readyAddButton().tap()
        app.buttons["chat-add-File"].tap()
        pickDocument()
        let remove = app.buttons["chat-remove"]
        XCTAssertTrue(remove.waitForExistence(timeout: 15), "the selected file did not reach the preview")
        remove.tap()
    }

    private func pickDocument(_ name: String = "Example") {
        let file = app.cells.matching(NSPredicate(format: "label BEGINSWITH %@", name)).firstMatch
        let browse = app.buttons["Browse"].firstMatch
        requireSheet(browse)
        if !file.waitForExistence(timeout: 2) {
            if !browse.isSelected { browse.tap() }
            let local = app.cells.matching(NSPredicate(format: "label BEGINSWITH 'On My iPhone'")).firstMatch
            if local.waitForExistence(timeout: 5) { local.tap() }
            requireSheet(file)
        }
        file.tap()
        let open = app.buttons["Open"].firstMatch
        if open.waitForExistence(timeout: 2) { open.tap() }
    }

    func testChatPhotoPreview() {
        launch(arguments: ["-leghost-image-fixture", "png"])
        preview("Photo", prompt: "Inspect photo", sent: "Photo, fixture-photos.png, Inspect photo")
        app.terminate()
        launch(reset: false)
        XCTAssertTrue(sent("Photo, fixture-photos.png, Inspect photo").waitForExistence(timeout: startTimeout),
                      "the relaunch lost the photo")
    }

    func testChatFilePreview() {
        launch()
        preview("File", prompt: "Read this", sent: "File, Example.txt, Read this")
    }

    func testChatPastePreview() {
        launch(arguments: ["-leghost-chat-paste"])
        preview("Paste", prompt: "Read this", sent: "Pasted text, Read this\nchat clipboard")
    }

    private func preview(_ source: String, prompt: String, sent label: String) {
        for attempt in 1...2 {
            readyAddButton().tap()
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
        // VoiceOver reads the attachment and the text as one element.
        XCTAssertTrue(sent(label).waitForExistence(timeout: 10), "the message does not show what was sent")
        completed()
        XCTAssertTrue(sent(label).exists, "the recorded message does not show what was sent")
        attachScreenshot("sent-\(source)")
    }

    private func sent(_ label: String) -> XCUIElement {
        app.staticTexts.matching(NSPredicate(format: "identifier == 'chat-prompt' AND label == %@", label)).firstMatch
    }

    private func completed() {
        if !reply("IOS_FIXTURE_FINAL_RESPONSE").waitForExistence(timeout: turnTimeout) {
            attachScreenshot("Unconfirmed turn")
            XCTFail("Fixture did not confirm the turn.")
        }
    }

    func testTheFirstRunAsksForAProviderAndThenOpensTheChat() {
        app.launchArguments = ["-leghost-fixture", "chat", "-leghost-fixture-reset", "-leghost-provider-reset"]
        app.launch()
        let key = app.secureTextFields["provider-api-key"]
        XCTAssertTrue(key.waitForExistence(timeout: 60), "the first screen is not the provider setup")
        XCTAssertFalse(app.buttons["chat-list"].exists)
        XCTAssertFalse(app.staticTexts["guest-fixture-state"].exists, "the first screen shows diagnostics")
        attachScreenshot("first-run")
        let model = app.textFields["provider-model"]
        XCTAssertTrue(model.waitForExistence(timeout: 30), "the model field is missing")
        XCTAssertEqual(model.value as? String, "claude-sonnet-5-6",
                       "the form does not offer the default model")
        let contextWindow = app.textFields["provider-context-window"]
        XCTAssertFalse(contextWindow.exists, "the first run asks for the context window")
        app.buttons["Advanced"].tap()
        XCTAssertTrue(contextWindow.waitForExistence(timeout: 10), "the advanced part did not open")
        XCTAssertEqual(contextWindow.value as? String, "200000")
        app.buttons["Advanced"].tap()
        key.tap()
        key.typeText("IOS_FIXTURE_CREDENTIAL_SENTINEL")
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
            XCTAssertEqual(app.buttons["example-files"].label,
                           language == "en" ? "Import a file from Files" : "从“文件”导入一个文件")
            XCTAssertEqual(app.buttons["chat-add"].label, language == "en" ? "Add" : "添加")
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
                // At XXXL the Chinese examples are reported clipped even
                // though empty-zh-Hans shows both labels in full.
                if issue.auditType == .textClipped, name == "empty-zh-Hans",
                   ["example-files", "example-videos"].contains(element.identifier) { return true }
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
