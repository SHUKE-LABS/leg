import UIKit
import XCTest
@testable import LegHost

/// The conversation of the chat against a session API the test controls.
@MainActor
final class ChatModelTests: XCTestCase {
    private var guest: FakeSessions!
    private var defaults: UserDefaults!
    private var chat: ChatModel!
    private var restarts = 0
    private var photos: SentPhotoStore!

    override func setUp() async throws {
        let suite = "ChatModelTests"
        UserDefaults().removePersistentDomain(forName: suite)
        defaults = try XCTUnwrap(UserDefaults(suiteName: suite))
        guest = FakeSessions()
        photos = SentPhotoStore(root: FileManager.default.temporaryDirectory
            .appendingPathComponent("ChatModelTests-\(UUID().uuidString)", isDirectory: true))
        chat = makeChat()
    }

    override func tearDown() async throws {
        allowWrites(true)
        try? FileManager.default.removeItem(at: photos.root)
    }

    private func makeChat() -> ChatModel {
        let chat = ChatModel(sessions: guest, defaults: defaults, photos: photos, retryDelay: 0.01)
        chat.restartGuest = { [weak self] in self?.restarts += 1 }
        return chat
    }

    // MARK: - Sending

    func testAPromptTypedWhileTheGuestStartsIsSentWhenItIsReady() async throws {
        send("hello")
        XCTAssertEqual(chat.exchanges.map(\.state), [.waiting])
        XCTAssertEqual(chat.draft, "")
        XCTAssertFalse(chat.isConnected)
        XCTAssertTrue(guest.submits.isEmpty)

        chat.hostChanged(isRunning: true)
        try await waitUntil { self.guest.submits.count == 1 }
        XCTAssertTrue(chat.isConnected)
        XCTAssertEqual(guest.created, ["/root"])
        XCTAssertEqual(guest.submits, [.init(prompt: "hello", requestID: 1, retryTurnIndex: nil)])
        try await waitUntil { self.chat.exchanges.last?.state == .running }
    }

    func testAPromptThatWaitsCanBeTakenBack() async throws {
        send("hello")
        chat.stop()
        XCTAssertEqual(chat.draft, "hello")
        XCTAssertTrue(chat.exchanges.isEmpty)
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.chat.isConnected }
        XCTAssertTrue(guest.submits.isEmpty)
        XCTAssertTrue(guest.created.isEmpty, "an empty chat made a session")
    }

    func testPasteChecksEncodedSizeAndReturnsWithTheDraft() {
        chat.draft = "Read"
        chat.paste(String(repeating: "\"", count: 33000))
        XCTAssertNil(chat.preview)
        XCTAssertTrue(chat.inputError?.contains("64 KiB") == true)
        chat.paste("  words\n")
        chat.send()
        XCTAssertEqual(chat.exchanges.last?.prompt, "Read\n  words\n")
        chat.stop()
        XCTAssertEqual(chat.preview?.label, "  words\n")
        XCTAssertEqual(chat.draft, "Read")
        chat.removePreview()
        XCTAssertNil(chat.preview)
    }

    private func pickImage() throws {
        let item = ImageAttachmentCandidate(data: FixtureImageAttachmentSources.png,
                                            filename: "pic.png", declaredMediaType: "image/png")
        chat.preview = try ChatPreview.picked(item, photo: true)
    }

    func testRejectedUploadRestoresTheMessageAndPhoto() async throws {
        try pickImage()
        guest.onUpload = { throw GuestSessionError.api(status: 400, code: "attachment_invalid") }
        chat.hostChanged(isRunning: true)
        send("Inspect")
        try await waitUntil { self.chat.inputError != nil }
        XCTAssertTrue(chat.inputError?.contains("attachment_invalid") == true)
        XCTAssertEqual(chat.draft, "Inspect")
        XCTAssertEqual(chat.preview?.label, "pic.png")
        XCTAssertTrue(guest.submits.isEmpty)
    }

    func testStopDuringUploadRestoresTheMessageAndPhoto() async throws {
        try pickImage()
        guest.onUpload = { [weak self] in self?.chat.stop() }
        chat.hostChanged(isRunning: true)
        send("Inspect")
        try await waitUntil { !self.guest.uploads.isEmpty && !self.chat.isBusy }
        XCTAssertEqual(chat.draft, "Inspect")
        XCTAssertEqual(chat.preview?.label, "pic.png")
        XCTAssertTrue(guest.submits.isEmpty)
    }

    private func retryWithAnotherDraft() async throws {
        try pickImage()
        try await startTurn("Inspect")
        guest.turns = [turn(0, "Inspect", "failed", extra: ["failure_kind": "server"])]
        guest.end("failed")
        try await waitUntil { self.chat.exchanges.last?.canRetry == true }
        chat.draft = "new"
        chat.paste("keep me")
        guest.submitError = .api(status: 409, code: "retry_unavailable")
    }

    func testStoppingAFallbackUploadLeavesTheNewDraftAlone() async throws {
        try await retryWithAnotherDraft()
        guest.onUpload = { [weak self] in self?.chat.stop() }
        chat.retry()
        try await waitUntil { self.guest.uploads.count == 2 && !self.chat.isBusy }
        XCTAssertEqual(guest.submits.map(\.retryTurnIndex), [nil, 0])
        XCTAssertEqual(chat.draft, "new")
        XCTAssertEqual(chat.preview?.label, "keep me")
    }

    func testRejectedFallbackUploadLeavesTheNewDraftAlone() async throws {
        try await retryWithAnotherDraft()
        guest.onUpload = { throw GuestSessionError.api(status: 400, code: "attachment_invalid") }
        chat.retry()
        try await waitUntil { self.guest.uploads.count == 2 && !self.chat.isBusy }
        XCTAssertEqual(guest.submits.map(\.retryTurnIndex), [nil, 0])
        XCTAssertEqual(chat.draft, "new")
        XCTAssertEqual(chat.preview?.label, "keep me")
    }

    func testDocumentErrorsDescribeTheFile() {
        let unsafe = ImageAttachmentCandidate(data: Data([42]), filename: ".hidden", declaredMediaType: nil)
        XCTAssertThrowsError(try ChatPreview.picked(unsafe, photo: false)) { error in
            XCTAssertEqual((error as? ImageAttachmentFailure)?.reason, "unsafe_filename")
        }
        let large = ImageAttachmentCandidate(data: Data(count: 7_500_001), filename: "large.pdf", declaredMediaType: nil)
        XCTAssertThrowsError(try ChatPreview.picked(large, photo: false)) { error in
            XCTAssertTrue((error as? ImageAttachmentFailure)?.message.contains("7.5 MB") == true)
        }
    }

    func testFileSurvivesRestartAndCannotSendAlone() async throws {
        var published: [String] = []
        chat.publishFile = { _, _, id in published.append(id) }
        chat.preview = .file(Data([42]), "test.txt", "abc")
        chat.hostChanged(isRunning: false)
        XCTAssertFalse(chat.canSend)
        XCTAssertEqual(chat.preview?.label, "test.txt")
        try await startTurn("Inspect")
        XCTAssertEqual(published, ["abc"])
        XCTAssertEqual(guest.submits.first?.prompt, "Inspect\nFile: /root/.local/share/leg/bridge/abc/test.txt")
        XCTAssertNil(chat.preview)
    }

    func testImageFromFilesUploadsOnlyForANewTurn() async throws {
        let png = FixtureImageAttachmentSources.png
        chat.preview = try ChatPreview.picked(.init(data: png, filename: "pic.png", declaredMediaType: "image/png"),
                                             photo: false)
        XCTAssertFalse(chat.canSend)
        try await startTurn("Inspect")
        XCTAssertEqual(guest.uploads, [png])
        guest.turns = [turn(0, "Inspect", "failed", extra: ["failure_kind": "server"])]
        guest.end("failed")
        try await waitUntil { self.chat.exchanges.last?.canRetry == true }
        guest.submitError = .api(status: 409, code: "retry_unavailable")
        chat.retry()
        try await waitUntil { self.guest.submits.count == 3 }
        XCTAssertEqual(guest.attachmentIDs, [["image-1"], [], ["image-2"]])
        XCTAssertEqual(guest.submits.map(\.retryTurnIndex), [nil, 0, nil])
        XCTAssertEqual(guest.uploads, [png, png])
    }

    // MARK: - What a sent message shows

    func testASentPhotoShowsInEveryStateAndAfterARestart() async throws {
        chat.preview = photo("cat.png", width: 10)
        send("Look")
        XCTAssertEqual(name(chat.exchanges.last), "cat.png", "the waiting message has no photo")
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.chat.exchanges.last?.state == .running }
        XCTAssertEqual(name(chat.exchanges.last), "cat.png", "the running message has no photo")
        try await endTurn([photoTurn(0, "Look")])
        XCTAssertEqual(name(chat.exchanges.last), "cat.png", "the recorded message has no photo")

        try await relaunch(turns: 1)
        XCTAssertEqual(name(chat.exchanges.last), "cat.png")
        XCTAssertEqual(width(chat.exchanges.last), 10)
        XCTAssertEqual(chat.exchanges.last?.attachment?.spoken, "Photo, cat.png")
    }

    func testTwoPhotosOfOneLengthAndPromptStayApart() async throws {
        try await sendPhoto("one.png", width: 10, recorded: [photoTurn(0, "Look")])
        try await sendPhoto("two.png", width: 20, recorded: [photoTurn(0, "Look"), photoTurn(1, "Look")])
        try await relaunch(turns: 2)
        XCTAssertEqual(chat.exchanges.map { name($0) }, ["one.png", "two.png"])
        XCTAssertEqual(chat.exchanges.map { width($0) }, [10, 20])

        chat.startNewConversation()
        guest.turns = []
        try await sendPhoto("three.png", width: 30, recorded: [photoTurn(0, "Look")])
        try await relaunch(turns: 1)
        XCTAssertEqual(chat.exchanges.map { name($0) }, ["three.png"])
        XCTAssertEqual(photos.photo(in: "s-1", after: nil)?.name, "one.png", "another conversation lost its photo")
    }

    func testThePhotosFollowTheIDOfTheSession() async throws {
        chat.preview = photo("cat.png", width: 10)
        try await startTurn("Look")
        // The app ends before it sees the new id.
        guest.renamed = ["s-1": "sess-9"]
        guest.cut()
        guest.turns = [photoTurn(0, "Look")]
        try await relaunch(turns: 1)
        XCTAssertEqual(chat.sessionID, "sess-9")
        XCTAssertEqual(name(chat.exchanges.last), "cat.png")
        XCTAssertNil(photos.photo(in: "s-1", after: nil))
    }

    func testAMoveThatFailsKeepsTheOldID() async throws {
        try await sendPhoto("cat.png", width: 10, recorded: [photoTurn(0, "Look")])
        guest.renamed = ["s-1": "sess-9"]
        allowWrites(false)
        try await relaunch(turns: 1)
        XCTAssertEqual(chat.sessionID, "s-1")
        XCTAssertEqual(name(chat.exchanges.last), "cat.png")
        allowWrites(true)
        try await relaunch(turns: 1)
        XCTAssertEqual(chat.sessionID, "sess-9")
        XCTAssertEqual(name(chat.exchanges.last), "cat.png")
    }

    func testAPhotoWithoutItsRecordHasNoName() async throws {
        guest.turns = [photoTurn(0, "Look")]
        defaults.set("s-1", forKey: ChatModel.sessionKey)
        try await relaunch(turns: 1)
        XCTAssertEqual(chat.exchanges.last?.attachment, .photo(name: nil, thumbnail: nil))
        XCTAssertEqual(chat.exchanges.last?.attachment?.spoken, "Photo")

        try photos.set(SentPhoto(name: "other.png", mediaType: "image/png", byteLength: 1, thumbnail: nil),
                       in: "s-1", after: nil)
        try await relaunch(turns: 1)
        XCTAssertEqual(chat.exchanges.last?.attachment, .photo(name: nil, thumbnail: nil), "another photo is shown")
    }

    func testAPhotoIsNotSentWithoutItsRecord() async throws {
        try Data().write(to: photos.root)
        chat.hostChanged(isRunning: true)
        chat.preview = photo("cat.png", width: 10)
        send("Look")
        try await waitUntil { self.chat.inputError != nil }
        XCTAssertTrue(chat.inputError?.contains("photo_record_failed") == true)
        XCTAssertEqual(chat.draft, "Look")
        XCTAssertEqual(chat.preview?.label, "cat.png")
        XCTAssertTrue(guest.uploads.isEmpty)
        XCTAssertTrue(guest.submits.isEmpty)

        try FileManager.default.removeItem(at: photos.root)
        chat.send()
        try await waitUntil { self.chat.exchanges.last?.state == .running }
        try await endTurn([photoTurn(0, "Look")])
        try await relaunch(turns: 1)
        XCTAssertEqual(name(chat.exchanges.last), "cat.png")
    }

    func testARetryAfterARestartKeepsThePhoto() async throws {
        let failed = photoTurn(0, "Look", "failed")
        try await sendPhoto("cat.png", width: 10, recorded: [failed])
        try await relaunch(turns: 1)
        chat.retry()
        XCTAssertEqual(name(chat.exchanges.last), "cat.png")
        try await waitUntil { self.guest.submits.count == 2 && self.chat.exchanges.last?.state == .running }
        XCTAssertEqual(guest.submits.last?.retryTurnIndex, 0)
        XCTAssertEqual(guest.uploads.count, 1, "the guest has the photo")
        try await endTurn([failed, photoTurn(1, "Look")])
        try await relaunch(turns: 1)
        XCTAssertEqual(name(chat.exchanges.last), "cat.png")
        XCTAssertEqual(width(chat.exchanges.last), 10)
    }

    func testARetryIsNotSentWithoutItsRecord() async throws {
        try await sendPhoto("cat.png", width: 10, recorded: [photoTurn(0, "Look", "failed")])
        allowWrites(false)
        chat.draft = "new"
        chat.retry()
        try await waitUntil { !self.chat.isBusy }
        XCTAssertEqual(chat.exchanges.last?.state,
                       .failed(.init(cause: .other, raw: "400 photo_record_failed")))
        XCTAssertEqual(chat.exchanges.last?.canRetry, true)
        XCTAssertEqual(name(chat.exchanges.last), "cat.png")
        XCTAssertEqual(chat.draft, "new")
        XCTAssertEqual(guest.submits.count, 1)
    }

    func testARefusedRetryWithoutThePhotoDoesNotSendTheTextAlone() async throws {
        try await sendPhoto("cat.png", width: 10, recorded: [photoTurn(0, "Look", "failed")])
        try await relaunch(turns: 1)
        guest.submitError = .api(status: 409, code: "retry_unavailable")
        chat.draft = "new"
        chat.retry()
        try await waitUntil { self.guest.submits.count == 2 && !self.chat.isBusy }
        XCTAssertEqual(chat.exchanges.last?.state,
                       .failed(.init(cause: .photoUnavailable, raw: "photo_unavailable")))
        XCTAssertEqual(chat.exchanges.last?.canRetry, true)
        XCTAssertEqual(name(chat.exchanges.last), "cat.png")
        XCTAssertEqual(chat.draft, "new")
        XCTAssertEqual(guest.uploads.count, 1)
        XCTAssertEqual(guest.submits.map(\.retryTurnIndex), [nil, 0], "the text was sent without its photo")
    }

    func testASentFileShowsItsNameInsteadOfItsPath() async throws {
        chat.publishFile = { _, _, _ in }
        chat.preview = .file(Data([42]), "test.txt", "abc")
        send("Inspect")
        let prompt = try XCTUnwrap(chat.exchanges.last?.prompt)
        XCTAssertEqual(chat.exchanges.last?.attachment, .file(name: "test.txt"))
        XCTAssertEqual(chat.exchanges.last?.text, "Inspect")
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.chat.exchanges.last?.state == .running }
        XCTAssertEqual(chat.exchanges.last?.attachment, .file(name: "test.txt"))
        try await endTurn([turn(0, prompt, "succeeded")])
        try await relaunch(turns: 1)
        XCTAssertEqual(chat.exchanges.last?.attachment, .file(name: "test.txt"))
        XCTAssertEqual(chat.exchanges.last?.text, "Inspect")
    }

    func testOnlyTheLineOfTheAppNamesAFile() {
        let path = "/root/.local/share/leg/bridge/abc/test.txt"
        XCTAssertEqual(ChatAttachment.managedFile(in: "读\n文件：\(path)")?.name, "test.txt")
        for prompt in ["File: \(path)", "Read\nplease cat \(path)", "Read\nFile: \(path)\nnow", "Read\nFile: \(path)/x",
                       "Read\nFile: /root/test.txt", "hello"] {
            XCTAssertNil(ChatAttachment.managedFile(in: prompt), prompt)
        }
    }

    func testPastedTextIsMarkedAndATextIsNot() async throws {
        chat.paste("words")
        try await startTurn("Read")
        XCTAssertEqual(chat.exchanges.last?.attachment, .pastedText)
        XCTAssertEqual(chat.exchanges.last?.text, "Read\nwords")
        try await endTurn([turn(0, "Read\nwords", "succeeded")])
        XCTAssertEqual(chat.exchanges.last?.attachment, .pastedText)

        send("hello")
        try await waitUntil { self.guest.submits.count == 2 && self.chat.exchanges.last?.state == .running }
        XCTAssertNil(chat.exchanges.last?.attachment)
        XCTAssertEqual(chat.exchanges.last?.text, "hello")
        try await endTurn([turn(0, "Read\nwords", "succeeded"), turn(1, "hello", "succeeded")])
        XCTAssertNil(chat.exchanges.last?.attachment)
    }

    func testAnEmptyDraftIsNotSent() {
        chat.draft = " \n"
        XCTAssertFalse(chat.canSend)
        chat.send()
        XCTAssertTrue(chat.exchanges.isEmpty)
    }

    func testAReplyArrivesInPartsAndEndsAsTheGuestRecordedIt() async throws {
        try await startTurn("look")
        guest.stream(["event": "text_delta", "text": "Let me "])
        guest.stream(["event": "text_delta", "text": "see."])
        guest.stream(["event": "tool_call", "tool_use_id": "t1", "tool_name": "bash",
                      "input": ["command": "ls"]])
        try await waitUntil { self.chat.exchanges.last?.parts.count == 2 }
        XCTAssertEqual(chat.exchanges.last?.parts.first, .text("Let me see."))
        guard case .tool(let running)? = chat.exchanges.last?.parts.last else { return XCTFail("no tool") }
        XCTAssertEqual(running.title, "Running a command")
        XCTAssertEqual(running.inputText, "ls")

        guest.stream(["event": "tool_result", "tool_use_id": "t1", "status": "completed",
                      "output": ["stdout": "\nnotes.txt\nb\n", "stderr": "", "stdout_omitted_bytes": 0]])
        try await waitUntil {
            guard case .tool(let tool)? = self.chat.exchanges.last?.parts.last else { return false }
            return tool.status == .completed && tool.summary == "notes.txt" && tool.title == "Ran a command"
        }

        guest.turns = [turn(0, "look", "succeeded", extra: [
            "reply": "Two files.",
            "tool_rounds": [[["type": "text", "text": "Let me see."],
                             ["type": "tool_use", "id": "t1", "name": "bash", "input": ["command": "ls"]]]],
            "tools": [["tool_use_id": "t1", "tool_name": "bash", "input": ["command": "ls"],
                       "result": ["status": "completed", "result": #"{"stdout":"notes.txt\nb\n"}"#]]],
        ])]
        guest.end("succeeded")
        try await waitUntil { self.chat.exchanges.last?.state == .done }
        let parts = try XCTUnwrap(chat.exchanges.last).parts
        XCTAssertEqual(chat.exchanges.count, 1)
        XCTAssertEqual(parts.count, 3)
        XCTAssertEqual(parts.first, .text("Let me see."))
        XCTAssertEqual(parts.last, .text("Two files."))
        guard case .tool(let tool) = parts[1] else { return XCTFail("no tool") }
        XCTAssertEqual(tool.outputText, "notes.txt\nb\n")
    }

    func testTheRowOfABridgeResponseShowsNoJSON() {
        let responses = [
            #"{"version":1,"request_id":"r-1","status":"ok","result":{"assets":[]},"error":null}"#,
            #"{"version":1,"request_id":"r-1","status":"approval_required","result":{"approval_token":"t"},"error":null}"#,
            #"{"version":1,"request_id":"r-1","status":"error","result":null,"error":{"reason":"timeout"}}"#,
        ]
        for response in responses {
            for tool in commands(printing: response + "\n") {
                XCTAssertNil(tool.summary, response)
                XCTAssertEqual(tool.title, "Ran a command")
                XCTAssertEqual(tool.outputText, response + "\n")
            }
        }
    }

    func testTheRowOfOtherOutputShowsItsFirstLine() {
        let response = #"{"version":1,"request_id":"r-1","status":"ok","result":{},"error":null}"#
        let lines = [
            "notes.txt",
            #"{"request_id":"r-1","status":"ok"}"#,
            #"{"version":1,"status":"ok"}"#,
            #"{"version":1,"request_id":"r-1"}"#,
            #"["version","request_id","status"]"#,
        ]
        for line in lines {
            for tool in commands(printing: "\n\(line)\n\(response)\n") {
                XCTAssertEqual(tool.summary, line)
            }
        }
    }

    // MARK: - Connection

    func testALostConnectionContinuesAfterTheLastEvent() async throws {
        try await startTurn("go")
        guest.stream(["event": "text_delta", "text": "one "])
        try await waitUntil { self.chat.exchanges.last?.parts == [.text("one ")] }
        guest.active = active("go", text: "one ")
        guest.breakStream()
        try await waitUntil { self.guest.follows.count == 2 }
        XCTAssertEqual(guest.follows, [0, 1])
        guest.stream(["event": "text_delta", "text": "two"])
        try await waitUntil { self.chat.exchanges.last?.parts == [.text("one two")] }
        XCTAssertEqual(guest.submits.count, 1)
    }

    func testAResetShowsTheSnapshot() async throws {
        try await startTurn("go")
        guest.active = active("go", text: "all of it")
        guest.sendReset(cursor: 9)
        try await waitUntil { self.chat.exchanges.last?.parts == [.text("all of it")] }
        guest.stream(["event": "text_delta", "text": "."])
        try await waitUntil { self.chat.exchanges.last?.parts == [.text("all of it.")] }
    }

    func testAPromptWhoseAnswerWasLostIsNotSentTwice() async throws {
        guest.submitError = .transport(.timedOut)
        guest.acceptsBeforeError = true
        send("once")
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.guest.follows.count == 1 }
        XCTAssertEqual(guest.submits.count, 1)
        XCTAssertEqual(chat.exchanges.map(\.state), [.running])
    }

    func testTheErrorOfAServiceThatEndedStartsTheGuestAgain() async throws {
        guest.readyError = .exited(9)
        send("hello")
        let before = restarts
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.chat.serviceError != nil }
        XCTAssertEqual(chat.exchanges.map(\.state), [.waiting])
        chat.reconnect()
        XCTAssertEqual(restarts, before + 1)
        guest.readyError = nil
        chat.hostChanged(isRunning: false)
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.guest.submits.count == 1 }
    }

    func testTheConversationIsThereAfterARelaunch() async throws {
        guest.turns = [turn(0, "hello", "succeeded", extra: ["reply": "hi"])]
        defaults.set("s-1", forKey: ChatModel.sessionKey)
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.chat.exchanges.count == 1 }
        XCTAssertEqual(chat.exchanges.first?.parts, [.text("hi")])
        XCTAssertTrue(guest.created.isEmpty)
    }

    func testASessionThatIsGoneMakesRoomForANewOne() async throws {
        defaults.set("s-gone", forKey: ChatModel.sessionKey)
        guest.missing = ["s-gone"]
        send("hello")
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.guest.submits.count == 1 }
        XCTAssertEqual(guest.created.count, 1)
        XCTAssertEqual(defaults.string(forKey: ChatModel.sessionKey), "s-1")
    }

    // MARK: - The end of a turn

    func testAStoppedTurnKeepsItsPartAndHasNoRetry() async throws {
        try await startTurn("long")
        guest.stream(["event": "text_delta", "text": "part"])
        try await waitUntil { self.chat.exchanges.last?.parts == [.text("part")] }
        chat.stop()
        XCTAssertTrue(chat.isStopping)
        try await waitUntil { self.guest.stops == 1 }
        guest.turns = [turn(0, "long", "interrupted", extra: ["failure_kind": "interrupted"])]
        guest.end("stopped")
        try await waitUntil { self.chat.exchanges.last?.state == .stopped }
        XCTAssertEqual(chat.exchanges.last?.parts, [.text("part")])
        XCTAssertEqual(chat.exchanges.last?.canRetry, false)
        XCTAssertFalse(chat.isStopping)
        XCTAssertFalse(chat.isBusy)
    }

    func testAFailedTurnIsRetriedInItsPlace() async throws {
        try await startTurn("hello")
        guest.turns = [turn(0, "hello", "failed", extra: [
            "failure_kind": "auth", "failure_message": "bad key"])]
        guest.end("failed")
        try await waitUntil { self.chat.exchanges.last?.canRetry == true }
        guard case .failed(let failure)? = chat.exchanges.last?.state else { return XCTFail("not failed") }
        XCTAssertEqual(failure.cause, .keyRefused)
        XCTAssertEqual(failure.raw, "auth: bad key")

        chat.retry()
        XCTAssertEqual(chat.exchanges.map(\.prompt), ["hello"], "the prompt is shown twice")
        try await waitUntil { self.guest.submits.count == 2 }
        XCTAssertEqual(guest.submits.last, .init(prompt: "hello", requestID: 2, retryTurnIndex: 0))
        guest.turns.append(turn(1, "hello", "succeeded", extra: ["reply": "hi"]))
        guest.end("succeeded")
        try await waitUntil { self.chat.exchanges.last?.state == .done }
        XCTAssertEqual(chat.exchanges.count, 1)
    }

    func testARetryTheGuestRefusesIsSentAsANewPrompt() async throws {
        guest.turns = [turn(0, "hello", "failed", extra: ["failure_kind": "server"])]
        defaults.set("s-1", forKey: ChatModel.sessionKey)
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.chat.exchanges.last?.canRetry == true }
        guest.submitError = .api(status: 409, code: "retry_unavailable")
        chat.retry()
        try await waitUntil { self.guest.submits.count == 2 }
        XCTAssertEqual(guest.submits.map(\.retryTurnIndex), [0, nil])
    }

    func testATurnThatNeverStartedShowsItsMessage() async throws {
        try await startTurn("hello")
        guest.end("incomplete", outcome: ["status": "incomplete", "reason": "startup_failed", "message": "no leg"])
        try await waitUntil { self.chat.exchanges.last?.state == .failed(.init(cause: .other, raw: "no leg")) }
        chat.retry()
        try await waitUntil { self.guest.submits.count == 2 }
        XCTAssertNil(guest.submits.last?.retryTurnIndex)
    }

    func testARefusedPromptFailsAndIsKept() async throws {
        guest.submitError = .api(status: 409, code: "session_busy")
        send("hello")
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.chat.exchanges.last?.canRetry == true }
        XCTAssertEqual(chat.exchanges.last?.state, .failed(.init(cause: .other, raw: "409 session_busy")))
        chat.retry()
        try await waitUntil { self.chat.exchanges.last?.state == .running }
        XCTAssertEqual(guest.submits.map(\.prompt), ["hello", "hello"])
    }

    // MARK: - Background

    func testATurnCutByTheBackgroundIsInterruptedAndRetried() async throws {
        try await startTurn("hello")
        guest.stream(["event": "text_delta", "text": "part"])
        try await waitUntil { self.chat.exchanges.last?.parts == [.text("part")] }

        chat.hostChanged(isRunning: false)
        XCTAssertEqual(chat.exchanges.last?.state, .interrupted)
        guest.turns = [turn(0, "hello", "incomplete")]
        guest.cut()
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.chat.isConnected && self.chat.exchanges.last?.id == "turn-0" }
        XCTAssertEqual(chat.exchanges.map(\.state), [.interrupted])
        XCTAssertEqual(chat.exchanges.last?.parts, [.text("part")])
        XCTAssertEqual(guest.submits.count, 1, "the prompt was sent again without the user")

        chat.retry()
        try await waitUntil { self.guest.submits.count == 2 }
        XCTAssertEqual(guest.submits.last?.retryTurnIndex, 0)
    }

    func testATurnCutBeforeItWasRecordedIsRetriedInANewSession() async throws {
        try await startTurn("hello")
        chat.hostChanged(isRunning: false)
        guest.cut()
        guest.runState = "unknown"
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.chat.isConnected }
        XCTAssertEqual(chat.exchanges.map(\.state), [.interrupted])
        guest.onCreate = { $0.runState = "idle" }
        chat.retry()
        try await waitUntil { self.guest.submits.count == 2 }
        XCTAssertEqual(guest.created.count, 2)
        XCTAssertNil(guest.submits.last?.retryTurnIndex)
    }

    // MARK: - The rest

    func testANewConversationHasANewSession() async throws {
        try await startTurn("one")
        chat.startNewConversation()
        XCTAssertEqual(chat.exchanges.count, 1, "a running turn was dropped")
        guest.turns = [turn(0, "one", "succeeded", extra: ["reply": "1"])]
        guest.end("succeeded")
        try await waitUntil { !self.chat.isBusy }

        chat.startNewConversation()
        XCTAssertTrue(chat.exchanges.isEmpty)
        XCTAssertNil(defaults.string(forKey: ChatModel.sessionKey))
        guest.turns = []
        send("two")
        try await waitUntil { self.guest.submits.count == 2 }
        XCTAssertEqual(guest.created.count, 2)
    }

    func testAnOldConversationOpensWithItsTurnsAndGoesOn() async throws {
        guest.listed = [listed("s-old", [turn(0, "before", "succeeded", extra: ["reply": "then"])], updated: 5),
                        listed("draft-1", [])]
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.chat.isConnected }
        XCTAssertNil(chat.conversations)
        await chat.loadConversations()
        XCTAssertEqual(chat.conversations?.map(\.title), ["before"], "a session without a turn is listed")

        let old = try XCTUnwrap(chat.conversations?.first)
        guest.turns = [turn(0, "before", "succeeded", extra: ["reply": "then"])]
        chat.open(old)
        XCTAssertEqual(chat.exchanges.map(\.parts), [[.text("then")]], "the messages wait for the guest")
        XCTAssertTrue(chat.isOpen(old))
        XCTAssertEqual(chat.title, "before")
        XCTAssertEqual(defaults.string(forKey: ChatModel.sessionKey), "s-old")
        send("more")
        try await waitUntil { self.guest.submits.count == 1 }
        XCTAssertEqual(guest.submitted, ["s-old"])
        XCTAssertTrue(guest.created.isEmpty, "the prompt went to a new session")
    }

    func testRetryFallbackNeverUploadsAnImageFromAnotherConversation() async throws {
        try await retryWithAnotherDraft()
        guest.turns = [turn(0, "Other", "failed", extra: ["failure_kind": "server"])]
        guest.listed = [listed("s-other", guest.turns)]
        await chat.loadConversations()
        chat.open(try XCTUnwrap(chat.conversations?.first))
        XCTAssertEqual(chat.exchanges.last?.prompt, "Other")
        chat.retry()
        try await waitUntil { self.guest.submits.count == 3 }
        XCTAssertEqual(guest.submitted.suffix(2), ["s-other", "s-other"])
        XCTAssertEqual(guest.submits.map(\.retryTurnIndex), [nil, 0, nil])
        XCTAssertEqual(guest.attachmentIDs, [["image-1"], [], []])
        XCTAssertEqual(guest.uploads.count, 1)
        XCTAssertEqual(chat.preview?.label, "keep me")
    }

    func testAnotherConversationOpensWhileATurnRuns() async throws {
        try await startTurn("long")
        guest.stream(["event": "text_delta", "text": "part"])
        try await waitUntil { self.chat.exchanges.last?.parts == [.text("part")] }
        guest.active = nil
        guest.turns = [turn(0, "before", "succeeded", extra: ["reply": "then"])]
        guest.listed = [listed("s-old", guest.turns)]
        await chat.loadConversations()
        chat.open(try XCTUnwrap(chat.conversations?.first))
        XCTAssertEqual(chat.exchanges.map(\.prompt), ["before"])
        XCTAssertFalse(chat.isBusy)
        XCTAssertEqual(guest.stops, 0, "the turn was stopped")
    }

    func testAPromptThatWaitsKeepsItsConversation() async throws {
        guest.listed = [listed("s-old", [turn(0, "before", "succeeded")])]
        await chat.loadConversations()
        send("hello")
        XCTAssertFalse(chat.canOpenAnother)
        chat.open(try XCTUnwrap(chat.conversations?.first))
        XCTAssertEqual(chat.exchanges.map(\.prompt), ["hello"])
    }

    func testAReadOnlyConversationTakesNoPrompt() async throws {
        guest.listed = [listed("s-old", [turn(0, "before", "succeeded")], readOnly: true)]
        await chat.loadConversations()
        chat.open(try XCTUnwrap(chat.conversations?.first))
        XCTAssertTrue(chat.isReadOnly)
        chat.paste("keep this")
        XCTAssertFalse(chat.canSend)
        chat.send()
        XCTAssertTrue(guest.submits.isEmpty)
        chat.startNewConversation()
        XCTAssertFalse(chat.isReadOnly)
        XCTAssertNil(chat.title)
    }

    func testAListThatFailsKeepsTheLastOne() async throws {
        guest.listed = [listed("s-old", [turn(0, "before", "succeeded")])]
        await chat.loadConversations()
        XCTAssertFalse(chat.listFailed)
        guest.listError = .transport(.timedOut)
        await chat.loadConversations()
        XCTAssertTrue(chat.listFailed)
        XCTAssertEqual(chat.conversations?.count, 1)
        guest.listError = nil
        await chat.loadConversations()
        XCTAssertFalse(chat.listFailed)
    }

    func testTheNameOfASessionIsItsTitle() throws {
        XCTAssertEqual(listed("s", [turn(0, "prompt", "succeeded")], name: "Named").title, "Named")
        XCTAssertEqual(listed("s", [turn(0, "prompt", "succeeded")], name: "").title, "prompt")
        XCTAssertNil(listed("s", []).title)
    }

    func testANewProviderStartsTheGuestAgainBeforeThePrompt() async throws {
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.chat.isConnected }
        var isStale = true
        chat.guestIsStale = { isStale }
        send("hello")
        XCTAssertEqual(restarts, 1)
        XCTAssertEqual(chat.exchanges.map(\.state), [.waiting])
        chat.hostChanged(isRunning: false)
        isStale = false
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.guest.submits.count == 1 }
    }

    func testTheCauseOfAFailure() {
        let causes: [(String?, String, ChatFailure.Cause)] = [
            ("transport", "dns error", .unreachable),
            ("auth", "provider error (401)", .keyRefused),
            ("api", "provider error (403, permission_error): no", .keyRefused),
            ("api", "provider error (404, not_found_error): no model", .other),
            ("rate_limited", "slow down", .rateLimited),
            ("server", "provider error (500)", .other),
            (nil, "", .other),
        ]
        for (kind, message, cause) in causes {
            XCTAssertEqual(ChatFailure(kind: kind, message: message).cause, cause, "\(kind ?? "none") \(message)")
        }
    }

    // MARK: - Helpers

    /// A command that ended, with its output as the stream sends it and as the guest records it.
    private func commands(printing stdout: String) -> [ChatTool] {
        let live = BridgeJSON.object(["stdout": .string(stdout), "stderr": .string("")])
        let recorded = BridgeJSON.string(String(decoding: BridgeCanonicalJSON.encode(live), as: UTF8.self))
        return [live, recorded].map {
            ChatTool(id: "t1", name: "bash", input: .null, status: .completed, output: $0)
        }
    }

    private func send(_ prompt: String) {
        chat.draft = prompt
        chat.send()
    }

    /// A photo of one length, whatever its name and width are.
    private func photo(_ name: String, width: CGFloat) -> ChatPreview {
        let format = UIGraphicsImageRendererFormat()
        format.scale = 1
        let image = UIGraphicsImageRenderer(size: CGSize(width: width, height: 5), format: format).image {
            $0.fill(CGRect(x: 0, y: 0, width: width, height: 5))
        }
        return .image(Data(repeating: UInt8(width), count: 100), "image/png", name, thumbnail: image)
    }

    private func photoTurn(_ index: Int, _ prompt: String, _ outcome: String = "succeeded") -> [String: Any] {
        let source: [String: Any] = ["type": "attachment", "media_type": "image/png", "byte_len": 100]
        return turn(index, prompt, outcome, extra: [
            "content": [["type": "text", "text": prompt], ["type": "image", "source": source]]])
    }

    private func name(_ exchange: ChatExchange?) -> String? {
        guard case .photo(let name, _)? = exchange?.attachment else { return nil }
        return name
    }

    private func width(_ exchange: ChatExchange?) -> CGFloat? {
        guard case .photo(_, let image)? = exchange?.attachment else { return nil }
        return image?.size.width
    }

    private func sendPhoto(_ name: String, width: CGFloat, recorded turns: [[String: Any]]) async throws {
        chat.hostChanged(isRunning: true)
        chat.preview = photo(name, width: width)
        let count = guest.submits.count
        send("Look")
        try await waitUntil { self.guest.submits.count == count + 1 && self.chat.exchanges.last?.state == .running }
        try await endTurn(turns)
    }

    /// Ends the turn that runs, with what the guest recorded.
    private func endTurn(_ turns: [[String: Any]]) async throws {
        let count = guest.submits.count
        try await waitUntil { self.guest.follows.count == count }
        guest.turns = turns
        guest.end("succeeded")
        try await waitUntil { !self.chat.isBusy }
    }

    /// Starts the app again with what it and the guest kept.
    private func relaunch(turns count: Int) async throws {
        chat.hostChanged(isRunning: false)
        chat = makeChat()
        chat.hostChanged(isRunning: true)
        try await waitUntil { self.chat.isConnected && self.chat.exchanges.count == count }
    }

    /// Whether the records of the photos can be changed.
    private func allowWrites(_ allowed: Bool) {
        let files = FileManager.default
        let paths = [photos.root.path] + (files.subpaths(atPath: photos.root.path) ?? [])
            .filter { !$0.hasSuffix(".json") }.map { photos.root.path + "/" + $0 }
        for path in paths {
            try? files.setAttributes([.posixPermissions: allowed ? 0o755 : 0o555], ofItemAtPath: path)
        }
    }

    private func startTurn(_ prompt: String) async throws {
        chat.hostChanged(isRunning: true)
        send(prompt)
        try await waitUntil { self.guest.follows.count == 1 }
    }

    private func turn(_ index: Int, _ prompt: String, _ outcome: String, extra: [String: Any] = [:]) -> [String: Any] {
        ["turn_index": index, "prompt": prompt, "outcome": outcome, "tool_rounds": [Any](), "tools": [Any]()]
            .merging(extra) { $1 }
    }

    private func listed(_ id: String, _ turns: [[String: Any]], name: String? = nil, updated: Int = 1,
                        readOnly: Bool = false) -> GuestSession {
        var json: [String: Any] = ["id": id, "created_at_ms": 1, "updated_at_ms": updated, "turns": turns,
                                   "run_state": "idle", "read_only": readOnly, "ended": false]
        json["name"] = name
        let data = try! JSONSerialization.data(withJSONObject: json)
        return try! GuestSessionClient.decoder.decode(GuestSession.self, from: data)
    }

    private func active(_ prompt: String, text: String) -> [String: Any] {
        ["turn_id": "t-\(guest.submits.count)", "prompt": prompt, "text": text, "status": "running", "tools": [Any]()]
    }

    private func waitUntil(line: UInt = #line, _ condition: () -> Bool) async throws {
        let end = Date().addingTimeInterval(5)
        while !condition() {
            guard Date() < end else {
                XCTFail("timed out with \(chat.exchanges), \(chat.serviceError ?? "no error")", line: line)
                throw CancellationError()
            }
            try await Task.sleep(nanoseconds: 2_000_000)
        }
    }
}

/// A session API with one session at a time. Its snapshots are the JSON the
/// guest sends, so the tests cover the decoding too.
@MainActor
private final class FakeSessions: ChatSessions {
    struct Submit: Equatable {
        let prompt: String
        let requestID: UInt64
        let retryTurnIndex: UInt64?
    }

    var turns: [[String: Any]] = []
    var active: [String: Any]?
    var runState = "idle"
    var missing: Set<String> = []
    /// The new ids of sessions, which the guest also finds by the old ones.
    var renamed: [String: String] = [:]
    /// What the guest lists.
    var listed: [GuestSession] = []
    var listError: GuestSessionError?
    var readyError: GuestSessionError?
    /// The error of the next submit.
    var submitError: GuestSessionError?
    var acceptsBeforeError = false
    var onCreate: (FakeSessions) -> Void = { _ in }

    private(set) var created: [String?] = []
    private(set) var submits: [Submit] = []
    /// The sessions of `submits`.
    private(set) var submitted: [String] = []
    private(set) var follows: [UInt64] = []
    private(set) var stops = 0

    private var lastSubmission: [String: Any]?
    private var cursor = 0
    private var stream: AsyncThrowingStream<GuestSessionUpdate, Error>.Continuation?

    // MARK: What the test does

    func stream(_ data: [String: Any]) {
        send("stream", data)
    }

    /// Ends the turn that runs.
    func end(_ status: String, outcome: [String: Any]? = nil) {
        active = nil
        lastSubmission?["status"] = status
        lastSubmission?["outcome"] = outcome ?? ["status": status]
        send("outcome", ["status": status])
    }

    /// Stops the guest in the middle of a turn.
    func cut() {
        active = nil
        lastSubmission?["status"] = "incomplete"
        breakStream()
    }

    func breakStream() {
        stream?.finish(throwing: GuestSessionError.transport(.networkConnectionLost))
    }

    func sendReset(cursor: Int) {
        self.cursor = cursor
        stream?.yield(.reset(try! snapshot("s-\(max(created.count, 1))")))
    }

    private func send(_ kind: String, _ data: [String: Any]) {
        cursor += 1
        stream?.yield(.event(GuestSessionEvent(
            sessionId: "s", turnId: "t-\(submits.count)", cursor: UInt64(cursor), kind: kind,
            data: try! decode(BridgeJSON.self, data))))
    }

    // MARK: What the chat calls

    func waitUntilReady() async throws {
        if let readyError { throw readyError }
    }

    func sessions() async throws -> [GuestSession] {
        if let listError { throw listError }
        return listed
    }

    func create(name: String?, cwd: String?) async throws -> GuestSession {
        created.append(cwd)
        lastSubmission = nil
        onCreate(self)
        return try decode(GuestSession.self, session("s-\(created.count)"))
    }

    func snapshot(of id: String) async throws -> GuestSessionSnapshot {
        if missing.contains(id) { throw GuestSessionError.api(status: 404, code: "session_not_found") }
        return try snapshot(id)
    }

    var onUpload: () throws -> Void = {}
    var uploads: [Data] = []
    var attachmentIDs: [[String]] = []

    func upload(_ data: Data, mediaType: String, to id: String) async throws -> String {
        uploads.append(data)
        try onUpload()
        return "image-\(uploads.count)"
    }

    func submit(_ prompt: String, requestID: UInt64, retryTurnIndex: UInt64?, attachments: [String],
                to id: String) async throws -> GuestTurnReceipt {
        attachmentIDs.append(attachments)
        submitted.append(id)
        submits.append(Submit(prompt: prompt, requestID: requestID, retryTurnIndex: retryTurnIndex))
        let error = submitError
        submitError = nil
        if let error, !acceptsBeforeError { throw error }
        let turnID = "t-\(submits.count)"
        lastSubmission = ["request_id": requestID, "turn_id": turnID, "status": "running"]
        active = ["turn_id": turnID, "prompt": prompt, "text": "", "status": "running", "tools": [Any]()]
        if let error { throw error }
        return try decode(GuestTurnReceipt.self, lastSubmission as Any)
    }

    func stop(_ id: String) async throws -> Bool {
        stops += 1
        return true
    }

    nonisolated func events(of id: String, after cursor: UInt64) -> AsyncThrowingStream<GuestSessionUpdate, Error> {
        MainActor.assumeIsolated {
            follows.append(cursor)
            return AsyncThrowingStream { stream = $0 }
        }
    }

    // MARK: JSON

    private func session(_ id: String) -> [String: Any] {
        ["id": id, "created_at_ms": 1, "updated_at_ms": 1, "turns": turns, "run_state": runState,
         "read_only": false, "ended": false]
    }

    private func snapshot(_ id: String) throws -> GuestSessionSnapshot {
        var json: [String: Any] = ["session": session(renamed[id] ?? id), "cursor": cursor, "recovery_required": false,
                                   "next_request_id": submits.count + 1]
        json["active"] = active
        json["last_submission"] = lastSubmission
        return try decode(GuestSessionSnapshot.self, json)
    }

    private func decode<Value: Decodable>(_ type: Value.Type, _ json: Any) throws -> Value {
        try GuestSessionClient.decoder.decode(type, from: JSONSerialization.data(withJSONObject: json))
    }
}

final class ChatMediaTests: XCTestCase {
    private let video = #"{"version":1,"request_id":"r","status":"ok","result":{"copy_id":"abc","relative_path":"abc/Clip.mp4","name":"Clip.mp4","media_type":"video"}}"#

    private func tool(_ line: String) -> ChatTool {
        ChatTool(id: "1", name: "bash", input: .null, status: .completed,
                 output: .object(["stdout": .string(line)]))
    }

    func testOnlyCompletedWorkspaceMediaOnStdoutProducesCards() throws {
        let image = #"{"version":1,"request_id":"i","status":"ok","result":{"copy_id":"def","relative_path":"def/a.png","name":"a.png","content_type":"image/png"}}"#
        var live = tool("noise\n\(video)\n\(image)\n")
        XCTAssertEqual(live.media.map(\.name), ["Clip.mp4", "a.png"])
        XCTAssertEqual(live.media.map(\.video), [true, false])
        let encoded = BridgeCanonicalJSON.encode(try XCTUnwrap(live.output))
        live.output = .string(String(decoding: encoded, as: UTF8.self))
        XCTAssertEqual(live.media.map(\.name), ["Clip.mp4", "a.png"])
        live.status = .failed
        XCTAssertTrue(live.media.isEmpty)
        live.status = .completed
        live.output = .object(["stderr": .string(video)])
        XCTAssertTrue(live.media.isEmpty)
        XCTAssertTrue(tool(video.replacingOccurrences(of: #""ok""#, with: #""error""#)).media.isEmpty)
        XCTAssertTrue(tool(video.replacingOccurrences(of: #""abc/Clip.mp4""#, with: "null")).media.isEmpty)
        XCTAssertTrue(tool(image.replacingOccurrences(of: "image/png", with: "text/plain")).media.isEmpty)
        XCTAssertTrue(tool(#"{"version":1,"request_id":"e","status":"ok","result":{"export_id":"abc","name":"a.png","content_type":"image/png"}}"#).media.isEmpty)
    }

    func testOnlyRegularManagedCopiesCanBePreviewed() throws {
        let scratch = try BridgeAdapterScratch()
        let root = scratch.managedRoot
        for path in ["/tmp/Clip.mp4", "abc/../Clip.mp4", "other/Clip.mp4", "abc/other.mp4"] {
            XCTAssertTrue(tool(video.replacingOccurrences(of: "abc/Clip.mp4", with: path)).media.isEmpty)
        }
        XCTAssertTrue(tool(video.replacingOccurrences(of: "abc", with: "..")).media.isEmpty)
        let media = try XCTUnwrap(tool(video).media.first)
        let folder = root.appendingPathComponent("abc")
        let file = folder.appendingPathComponent("Clip.mp4")
        let manager = FileManager.default
        try manager.createDirectory(at: root, withIntermediateDirectories: true)
        XCTAssertThrowsError(try media.snapshot(root: root))
        try manager.createDirectory(at: folder, withIntermediateDirectories: false)
        let outside = scratch.outside.appendingPathComponent("Clip.mp4")
        try Data("outside".utf8).write(to: outside)
        try manager.createSymbolicLink(at: file, withDestinationURL: outside)
        XCTAssertThrowsError(try media.snapshot(root: root))
        try manager.removeItem(at: file)
        let bytes = Data("managed".utf8)
        try bytes.write(to: file)
        let copy = try media.snapshot(root: root)
        try manager.removeItem(at: file)
        XCTAssertThrowsError(try media.snapshot(root: root))
        try manager.createSymbolicLink(at: file, withDestinationURL: outside)
        XCTAssertEqual(copy.url.lastPathComponent, "Clip.mp4")
        XCTAssertEqual(try Data(contentsOf: copy.url), bytes)
    }
}
