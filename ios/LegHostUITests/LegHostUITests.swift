import Foundation
import XCTest

/// Drives the LegHost app in the simulator.
///
/// The test covers the parts of the host that only show up in a running
/// simulator: the guest root is imported on the first launch, the guest
/// program runs in the terminal, the keyboard reaches it, a rotation changes
/// the size the guest was told about, an interrupt reaches the guest program,
/// and the second launch reuses the verified root instead of importing it
/// again.
final class LegHostUITests: XCTestCase {
    /// The host imports the guest root, which takes a moment on a cold
    /// container.
    private let startTimeout: TimeInterval = 300

    /// The arguments every run of these tests uses.
    ///
    /// The host reads its provider configuration before it touches the guest
    /// root, so a run without a configuration stops at that boundary. The
    /// provider control gives the run one in memory, without the Keychain and
    /// without the fixture.
    private static let launchArguments = ["-leghost-provider", "anthropic"]

    /// The shell script that drives two real bridge processes in the guest.
    ///
    /// The first request obtains the host approval token. The second redeems
    /// it with the same input and checks the complete deterministic result the
    /// real iOS host returned. The shell exits with success only after that
    /// assertion; the test observes the exit status instead of repeatedly
    /// snapshotting the live terminal, whose large accessibility tree can
    /// wedge the simulator while the guest is running.
    private static let shortcutBridgeScript = [
        #"request='{"version":1,"request_id":"shortcut-e2e-approval","capability":"shortcuts.invoke","timeout_ms":30000,"input":{"name":"LegHost bridge fixture","input":{"format":"json","value":"deterministic"}}}';"#,
        #"first=$(printf '%s\n' "$request" | /usr/local/bin/leg-bridge);"#,
        #"token=$(printf '%s\n' "$first" | sed -n 's/.*"approval_token":"\([^"]*\)".*/\1/p');"#,
        #"approved='{"version":1,"request_id":"shortcut-e2e-result","capability":"shortcuts.invoke","timeout_ms":25000,"input":{"name":"LegHost bridge fixture","input":{"format":"json","value":"deterministic"}},"approval_token":"'"$token"'"}';"#,
        #"second=$(printf '%s\n' "$approved" | /usr/local/bin/leg-bridge);"#,
        #"if printf '%s\n' "$second" | grep -F '"status":"ok"' >/dev/null && printf '%s\n' "$second" | grep -F '"result":{"count":2,"ok":true,"source":"ios-shortcuts-fixture"}' >/dev/null; then"#,
        #"printf '%s\n' 'SHORTCUT_E2E_RESULT status=ok count=2 ok=true source=ios-shortcuts-fixture'; exit 0; else"#,
        #"printf '%s\n' "SHORTCUT_E2E_MISMATCH $second"; exit 1; fi"#,
    ].joined(separator: " ")

    /// XCUITest forwards launch arguments through a shell-like boundary. The
    /// script therefore travels as base64 and is decoded by the host before
    /// it becomes the guest shell's `-c` argument.
    private static let shortcutBridgeScriptBase64 =
        Data(shortcutBridgeScript.utf8).base64EncodedString()

    /// The shell script that runs a registered Shortcut through the real
    /// opener and waits for whatever final answer the host gives.
    ///
    /// The name has no Shortcut on the simulator, so the answer is a failure
    /// of the run. The shell exits with the code of the answer the guest
    /// got: the host hides the terminal once the guest exits, and the exit
    /// status is what outlives the exchange.
    ///
    /// The codes tell the reasons of the guest apart, because the guest
    /// makes some of them itself: a broken connection is the first suspicion
    /// when an exchange ends without an answer, and it must not read as one
    /// the host sent.
    ///
    /// The preview asks for the whole deadline of the bridge, because the
    /// user answers a confirmation and may take a moment. The approved run
    /// asks for less, because it opens the Shortcuts app and iOS grants
    /// about thirty seconds in the background: the answer has to be inside
    /// that grant.
    private static let realShortcutScript = [
        #"request='{"version":1,"request_id":"shortcut-real-approval","capability":"shortcuts.invoke","timeout_ms":30000,"input":{"name":"LegHost bridge fixture","input":{"format":"json"}}}';"#,
        #"first=$(printf '%s\n' "$request" | /usr/local/bin/leg-bridge);"#,
        #"token=$(printf '%s\n' "$first" | sed -n 's/.*"approval_token":"\([^"]*\)".*/\1/p');"#,
        #"approved='{"version":1,"request_id":"shortcut-real-result","capability":"shortcuts.invoke","timeout_ms":25000,"input":{"name":"LegHost bridge fixture","input":{"format":"json"}},"approval_token":"'"$token"'"}';"#,
        #"second=$(printf '%s\n' "$approved" | /usr/local/bin/leg-bridge);"#,
        #"status=$(printf '%s\n' "$second" | sed -n 's/.*"status":"\([^"]*\)".*/\1/p');"#,
        #"reason=$(printf '%s\n' "$second" | sed -n 's/.*"reason":"\([^"]*\)".*/\1/p');"#,
        #"message=$(printf '%s\n' "$second" | sed -n 's/.*"message":"\([^"]*\)".*/\1/p');"#,
        #"case "$status/$reason/$message" in ok/*) code=0 ;;"#,
        #"error/timeout/*"did not answer in time"*) code=1 ;;"#,
        #"error/timeout/*) code=2 ;;"#,
        #"error/host_crashed/*) code=3 ;;"#,
        #"error/transport_error/*) code=4 ;;"#,
        #"error/host_protocol_violation/*) code=5 ;;"#,
        #"error/*) code=6 ;;"#,
        #"unavailable/*) code=7 ;;"#,
        #"cancelled/*) code=8 ;;"#,
        #"denied/*) code=9 ;;"#,
        #"*) code=10 ;; esac; exit $code"#,
    ].joined(separator: " ")

    private static let realShortcutScriptBase64 =
        Data(realShortcutScript.utf8).base64EncodedString()

    /// The shell waits for the test to start it, then repeatedly starts and
    /// reaps short-lived children while a SIGWINCH trap counts host resizes.
    /// Its exit status reports whether a resize reached the foreground group,
    /// because the host hides the terminal after the guest exits.
    private static let resizeExitScript = [
        #"printf '%s\n' IOS_RESIZE_READY; read start;"#,
        #"n=0; trap 'n=$((n+1))' WINCH;"#,
        #"i=0; while [ "$i" -lt 2000 ]; do /bin/true; i=$((i + 1)); done;"#,
        #"printf '%s\n' IOS_RESIZE_DONE;"#,
        #"[ "$n" -gt 0 ]"#,
    ].joined(separator: " ")

    private static let resizeExitScriptBase64 =
        Data(resizeExitScript.utf8).base64EncodedString()

    private var app: XCUIApplication!

    override func setUpWithError() throws {
        continueAfterFailure = false
        app = XCUIApplication()
        app.launchEnvironment["LEGHOST_TERMINAL"] = "1"
        // The reset makes the test start from a known state: the host removes
        // the provisioned root and imports it again.
        app.launchArguments = ["-leghost-reset"] + Self.launchArguments
        app.launch()
        // Every test starts in portrait, so a rotation has a direction to
        // change.
        XCUIDevice.shared.orientation = .portrait
    }

    override func tearDownWithError() throws {
        app = nil
    }

    /// The first launch imports the guest root and starts the guest program.
    func testTheFirstLaunchImportsTheGuestRoot() {
        let state = app.staticTexts["guest-root-state"]
        XCTAssertTrue(state.waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")
        XCTAssertEqual(state.label, "imported root")
        attachScreenshot("first launch")
    }

    /// The guest program runs in the terminal, the keyboard reaches its
    /// composer, Backspace edits existing text, and rotation updates its size.
    func testTheTerminalTakesInputAndFollowsTheRotation() {
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        let terminal = app.otherElements["guest-terminal"]
        XCTAssertTrue(terminal.waitForExistence(timeout: 60), "the terminal is missing")

        GuestScreen.openComposer(app, input: "hello")

        let portraitSize = settledTerminalSize()

        // The hidden field stays empty, so Backspace must be forwarded even
        // when there is no field text for UIKit to delete.
        GuestKeyboard.focus(app)
        app.keys["delete"].tap()
        app.typeText("!")
        XCTAssertTrue(waitForTerminalText("hell!", timeout: 60),
                      "Backspace did not remove the existing final character from the composer")
        attachScreenshot("typed input")

        // The rotation changes the size the guest was told about.
        let size = app.staticTexts["guest-terminal-size"]
        XCUIDevice.shared.orientation = .landscapeLeft
        expectation(for: NSPredicate(format: "label != %@", portraitSize), evaluatedWith: size)
        waitForExpectations(timeout: 120)
        let landscapeSize = size.label
        XCTAssertNotEqual(landscapeSize, portraitSize,
                          "the rotation did not change the guest terminal size")
        attachScreenshot("landscape")

        // The size follows the orientation back.
        XCUIDevice.shared.orientation = .portrait
        expectation(for: NSPredicate(format: "label != %@", landscapeSize), evaluatedWith: size)
        waitForExpectations(timeout: 120)
        XCTAssertNotEqual(size.label, landscapeSize,
                          "the rotation back did not change the guest terminal size")
    }

    /// A host resize must not deadlock with the shell reaping a short-lived
    /// child. The DEBUG host resize loop makes the lock-order race frequent;
    /// the trap also proves that SIGWINCH reaches the foreground group.
    func testResizingWhileTheGuestReapsCommandsDoesNotDeadlock() {
        app.terminate()
        app.launchArguments = Self.launchArguments + [
            "-leghost-reset", "-leghost-program", "/bin/sh",
            "-leghost-resize-race",
            "-leghost-program-script-base64", Self.resizeExitScriptBase64,
        ]
        app.launch()
        defer { app.terminate() }

        XCTAssertTrue(app.otherElements["guest-terminal"].waitForExistence(timeout: startTimeout),
                      "the guest terminal is missing")
        // Opening the keyboard resizes the terminal. Do it before the shell's
        // barrier so that resize cannot interrupt the barrier read.
        GuestKeyboard.focus(app)
        XCTAssertTrue(waitForTerminalText("IOS_RESIZE_READY", timeout: 60),
                      "the shell did not reach the resize barrier")
        XCTAssertTrue(app.staticTexts["guest-terminal-size"].waitForExistence(timeout: 60),
                      "the guest terminal size is missing")

        app.typeText("go\n")

        XCTAssertTrue(app.staticTexts["guest-exited"].waitForExistence(timeout: 60),
                      "the guest shell did not exit after the resize loop")
        XCTAssertEqual(app.staticTexts["guest-status-detail"].label,
                       "The guest program exited.",
                       "the resize/reap script did not observe SIGWINCH")
    }

    /// An interrupt reaches the guest program and ends it.
    ///
    /// The interrupt is a control on the screen, so it works without a
    /// hardware keyboard.
    func testAnInterruptEndsTheGuestProgram() {
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        let terminal = app.otherElements["guest-terminal"]
        XCTAssertTrue(terminal.waitForExistence(timeout: 60), "the terminal is missing")

        // The guest program is on the screen: the first-run warning names the
        // workspace.
        let prompt = app.staticTexts
            .matching(NSPredicate(format: "label CONTAINS %@", "workspace")).firstMatch
        XCTAssertTrue(prompt.waitForExistence(timeout: 60), "the guest program did not draw its screen")

        let interrupt = app.buttons["guest-key-interrupt"]
        XCTAssertTrue(interrupt.waitForExistence(timeout: 60), "the interrupt control is missing")
        interrupt.tap()

        XCTAssertTrue(app.staticTexts["guest-exited"].waitForExistence(timeout: 60),
                      "the interrupt did not reach the guest program")
        attachScreenshot("the guest program ended")
    }

    /// A helper process the guest spawns exits on its own, and the session
    /// keeps running.
    func testAChildExitDoesNotEndTheSession() {
        // The guest runs a shell, so the test can make it spawn a child that
        // exits while the session itself stays alive.
        app.terminate()
        app.launchArguments = Self.launchArguments + ["-leghost-reset", "-leghost-program", "/bin/sh"]
        app.launch()

        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        let terminal = app.otherElements["guest-terminal"]
        XCTAssertTrue(terminal.waitForExistence(timeout: 60), "the terminal is missing")

        GuestKeyboard.focus(app)
        // The subshell is a child process: it exits on its own.
        app.typeText("(exit 0)\n")
        // The session is still alive, so the shell still runs commands. The
        // answer is not part of the command, so it cannot be the echo of it.
        app.typeText("echo $((6*7))\n")

        let answer = app.staticTexts
            .matching(NSPredicate(format: "label CONTAINS %@", "42")).firstMatch
        XCTAssertTrue(answer.waitForExistence(timeout: 60),
                      "the session did not survive the exit of the child process")
        XCTAssertFalse(app.staticTexts["guest-exited"].exists,
                       "the exit of the child process ended the session")
        attachScreenshot("the session survived the child exit")
    }

    /// `mkdir -p` with an absolute path stats `/` first, and stops when the
    /// imported root does not say that it is a directory.
    func testMkdirMakesTheParentsOfAnAbsolutePath() {
        app.terminate()
        app.launchArguments = Self.launchArguments + ["-leghost-reset", "-leghost-program", "/bin/sh"]
        app.launch()

        XCTAssertTrue(app.otherElements["guest-terminal"].waitForExistence(timeout: startTimeout),
                      "the terminal is missing")
        GuestKeyboard.focus(app)
        // The quotes split the marker, so the echo of the command is not the
        // output it waits for.
        app.typeText("mkdir -p /root/a/b && test -d /root/a/b && echo MKDIR''_OK\n")
        XCTAssertTrue(waitForTerminalText("MKDIR_OK", timeout: 60), "mkdir -p did not make the folder")
    }

    /// The guest program starts in the home directory of the guest, so
    /// `leg-tui` does not take `/` as the workspace of a new session.
    func testTheSessionStartsInTheHomeDirectory() {
        app.terminate()
        app.launchArguments = Self.launchArguments + ["-leghost-reset", "-leghost-program", "/bin/sh"]
        app.launch()

        XCTAssertTrue(app.otherElements["guest-terminal"].waitForExistence(timeout: startTimeout),
                      "the terminal is missing")
        GuestKeyboard.focus(app)
        app.typeText("test \"$(pwd)\" = /root && echo HOME''_OK\n")
        XCTAssertTrue(waitForTerminalText("HOME_OK", timeout: 60), "the session did not start in /root")
    }

    /// A guest whose start directory is missing still gets its session, in `/`.
    func testTheSessionStartsInSlashWithoutItsStartDirectory() {
        app.terminate()
        app.launchArguments = Self.launchArguments
            + ["-leghost-start-directory-missing", "-leghost-program", "/bin/sh"]
        app.launch()
        XCTAssertTrue(app.otherElements["guest-terminal"].waitForExistence(timeout: startTimeout),
                      "the terminal is missing")
        GuestKeyboard.focus(app)
        app.typeText("test \"$(pwd)\" = / && echo SLASH''_OK\n")
        XCTAssertTrue(waitForTerminalText("SLASH_OK", timeout: 60), "the session did not start in /")
    }

    /// The terminal of the host can report its size before the session starts.
    /// The session has that size without another resize, so the test leaves the
    /// keyboard closed.
    ///
    /// The script handles SIGWINCH only after its first output, the way
    /// `leg-tui` does. It misses the signal of the size it started with, so
    /// the host has to report the size once more.
    func testTheSessionStartsWithTheSizeOfTheTerminal() {
        // The wait lets a report that comes after the start arrive as well.
        let script = "sleep 5; set -- $(stty size); echo GRID_$2x$1; "
            + "trap 'echo SIZE_AGAIN' WINCH; while :; do sleep 1; done"
        app.terminate()
        app.launchArguments = Self.launchArguments + [
            "-leghost-reset", "-leghost-program", "/bin/sh",
            "-leghost-program-script-base64", Data(script.utf8).base64EncodedString(),
        ]
        app.launch()
        XCTAssertTrue(app.otherElements["guest-terminal"].waitForExistence(timeout: startTimeout),
                      "the terminal is missing")
        XCTAssertTrue(waitForTerminalText("GRID_", timeout: 60), "the guest did not print its size")
        let size = app.staticTexts["guest-terminal-size"].label
        XCTAssertTrue(waitForTerminalText("GRID_\(size)", timeout: 10),
                      "the guest does not have the size of the terminal, \(size)")
        XCTAssertTrue(waitForTerminalText("SIZE_AGAIN", timeout: 30),
                      "the host did not report the size again after the first output")
    }

    /// The first session of a new root finds the name servers of iOS.
    ///
    /// The script makes no lookup, so the test needs no internet. The host
    /// hides the terminal once the guest exits, so the exit status is the
    /// answer.
    func testTheFirstSessionHasANameServer() {
        let script = "grep -q '^nameserver ' /etc/resolv.conf"
        app.terminate()
        app.launchArguments = Self.launchArguments + [
            "-leghost-reset", "-leghost-program", "/bin/sh",
            "-leghost-program-script-base64", Data(script.utf8).base64EncodedString(),
        ]
        app.launch()
        XCTAssertTrue(app.staticTexts["guest-exited"].waitForExistence(timeout: startTimeout),
                      "the guest shell did not exit")
        XCTAssertEqual(app.staticTexts["guest-status-detail"].label, "The guest program exited.",
                       "the guest has no name server")
    }

    /// `date` in the guest shows the time of the phone.
    ///
    /// The exit status is the answer here as well. `TZ` is checked on its own,
    /// because a simulator can be on UTC.
    func testTheGuestHasTheTimeZoneOfThePhone() {
        let minutes = TimeZone.current.secondsFromGMT() / 60
        let offset = String(format: "%@%02d%02d", minutes < 0 ? "-" : "+", abs(minutes) / 60, abs(minutes) % 60)
        let script = "test -n \"$TZ\" && test \"$(date +%z)\" = '\(offset)'"
        app.terminate()
        app.launchArguments = Self.launchArguments + [
            "-leghost-reset", "-leghost-program", "/bin/sh",
            "-leghost-program-script-base64", Data(script.utf8).base64EncodedString(),
        ]
        app.launch()
        XCTAssertTrue(app.staticTexts["guest-exited"].waitForExistence(timeout: startTimeout),
                      "the guest shell did not exit")
        XCTAssertEqual(app.staticTexts["guest-status-detail"].label, "The guest program exited.",
                       "the guest does not have the offset \(offset)")
    }

    /// The bridge of the ios-mobile bundle runs in the imported guest.
    ///
    /// `leg-bridge --help` exits 0 and an unknown argument exits 2, so the
    /// exit codes prove the program got its arguments. The host hides the
    /// terminal once the guest program exited, so the help text is read from
    /// a shell that runs the bridge and stays alive.
    func testTheBridgeRunsInTheImportedGuest() {
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        app.terminate()
        app.launchArguments = Self.launchArguments + ["-leghost-program", "/usr/local/bin/leg-bridge",
                                                      "-leghost-program-arg", "--help"]
        app.launch()

        XCTAssertTrue(app.staticTexts["guest-exited"].waitForExistence(timeout: startTimeout),
                      "leg-bridge --help did not exit")
        XCTAssertEqual(app.staticTexts["guest-status-detail"].label, "The guest program exited.")

        app.terminate()
        app.launchArguments = Self.launchArguments + ["-leghost-program", "/usr/local/bin/leg-bridge",
                                                      "-leghost-program-arg", "--unknown"]
        app.launch()

        XCTAssertTrue(app.staticTexts["guest-exited"].waitForExistence(timeout: startTimeout),
                      "leg-bridge --unknown did not exit")
        XCTAssertEqual(app.staticTexts["guest-status-detail"].label,
                       "The guest program exited with code 2.")

        app.terminate()
        app.launchArguments = Self.launchArguments + ["-leghost-program", "/bin/sh"]
        app.launch()

        XCTAssertTrue(app.otherElements["guest-terminal"].waitForExistence(timeout: startTimeout),
                      "the terminal is missing")
        GuestKeyboard.focus(app)
        app.typeText("/usr/local/bin/leg-bridge --help\n")
        // The usage line is output, not the echo of the command.
        let usage = app.staticTexts
            .matching(NSPredicate(format: "label CONTAINS %@", "usage: leg-bridge")).firstMatch
        XCTAssertTrue(usage.waitForExistence(timeout: 60), "the terminal does not show the help of leg-bridge")
        attachScreenshot("leg-bridge --help")
    }

    /// A deterministic JSON callback crosses the complete mobile boundary.
    ///
    /// The host starts its real BridgeListener and ShortcutsAdapter in a
    /// DEBUG-only fixture mode. The guest runs the shipped leg-bridge twice:
    /// once to obtain approval and once to redeem it. The shell assertion is
    /// made against the final bridge response, so the object must survive the
    /// real host adapter, unified Unix listener, iSH socket shim, and guest
    /// binary. The shell's exit status reports whether that assertion passed.
    func testARealShortcutJSONResultCrossesTheHostAndGuestBoundary() {
        app.terminate()
        app.launchArguments = ["-leghost-reset"] + Self.launchArguments + [
            "-leghost-shortcuts-fixture",
            "-leghost-program", "/bin/sh",
            "-leghost-program-script-base64", Self.shortcutBridgeScriptBase64,
        ]
        app.launch()
        defer { app.terminate() }

        XCTAssertTrue(app.otherElements["guest-terminal"].waitForExistence(timeout: startTimeout),
                      "the guest terminal is missing")
        XCTAssertTrue(app.staticTexts["guest-exited"].waitForExistence(timeout: startTimeout),
                      "the guest did not finish the Shortcut assertion")
        let detail = app.staticTexts["guest-status-detail"]
        let state = fixtureStateLabel()
        XCTAssertEqual(detail.label, "The guest program exited.",
                       "the guest Shortcut assertion failed; host state: \(state)")
        XCTAssertTrue(state.contains("replies=2")
                        && state.contains("reply_statuses=approval_required,ok"),
                      "the host did not complete both Shortcut bridge exchanges; host state: \(state)")
    }

    /// An approved run keeps its session while Apple's Shortcuts app is in
    /// front.
    ///
    /// The run uses the real confirmation and the real opener, so LegHost
    /// really goes to the background. The fixture launch before it only seeds
    /// the registration.
    func testAnApprovedShortcutRunSurvivesTheShortcutsApp() {
        app.terminate()
        app.launchArguments = ["-leghost-reset"] + Self.launchArguments + ["-leghost-shortcuts-fixture"]
        app.launch()
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the launch that seeds the registration did not reach the running state")
        app.terminate()

        let shortcuts = XCUIApplication(bundleIdentifier: "com.apple.shortcuts")
        app.launchArguments = Self.launchArguments + [
            "-leghost-program", "/bin/sh",
            "-leghost-program-script-base64", Self.realShortcutScriptBase64,
        ]
        app.launch()
        defer {
            shortcuts.terminate()
            app.terminate()
        }

        let allow = app.alerts["Run Shortcut?"].buttons["Allow"]
        XCTAssertTrue(allow.waitForExistence(timeout: startTimeout), "the host did not ask for the confirmation")
        allow.tap()
        XCTAssertTrue(shortcuts.wait(for: .runningForeground, timeout: 20),
                      "the real opener did not bring the Shortcuts app to the foreground")
        // An activation that comes while the app is still leaving the
        // foreground is dropped.
        sleep(3)
        attachScreenshot("the Shortcuts app in front")
        app.activate()

        // The answer comes by the callback deadline, which is 30 s at most.
        let exited = app.staticTexts["guest-exited"]
        let interrupted = app.staticTexts["guest-interrupted"]
        let deadline = Date().addingTimeInterval(90)
        while Date() < deadline, !exited.exists, !interrupted.exists {
            usleep(500_000)
        }
        let state = fixtureStateLabel()
        XCTAssertFalse(interrupted.exists, "the host interrupted the session; host state: \(state)")
        XCTAssertTrue(exited.exists, "the guest did not get a final answer; host state: \(state)")
        let code = guestAnswerCode()
        XCTAssertNotNil(code, "the guest program did not report the answer it got; host state: \(state)")
        let answer = code.flatMap { Self.shortcutAnswers[$0] } ?? "an answer the script does not name"
        XCTAssertNotEqual(code, 10, "the guest could not read the answer it got; host state: \(state)")
        XCTAssertTrue(state.contains("replies=2") && state.contains("reply_statuses=approval_required,"),
                      "the host did not answer the approved request; the guest got \(answer); host state: \(state)")
    }

    /// What the exit codes of the Shortcut script mean.
    ///
    /// The script exits with the code of the answer the guest got. The host
    /// hides the terminal once the guest exits, so the exit status is what
    /// outlives the exchange and what a failure can report.
    ///
    /// A code says what the guest got, not who made it: the guest answers
    /// some of these itself, and a failure that names the wrong side sends
    /// the next reader after the wrong cause.
    private static let shortcutAnswers: [Int: String] = [
        0: "an ok answer",
        1: "a timeout the guest answered itself",
        2: "a timeout with another reason",
        3: "a broken connection (host_crashed)",
        4: "a broken transport (transport_error)",
        5: "a protocol violation (host_protocol_violation)",
        6: "an error with another reason",
        7: "an unavailable",
        8: "a cancelled",
        9: "a denied",
        10: "an answer the script does not name",
    ]

    /// The code of the answer the guest got, read from the exit status of
    /// its program.
    private func guestAnswerCode() -> Int? {
        let label = app.staticTexts["guest-status-detail"].label
        guard let range = label.range(of: "code ") else {
            return label == "The guest program exited." ? 0 : nil
        }
        let digits = label[range.upperBound...].prefix { $0.isNumber }
        return Int(digits)
    }

    /// The second launch verifies the root and reuses it instead of importing
    /// it again.
    func testTheSecondLaunchReusesTheVerifiedRoot() {
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        app.terminate()
        app.launchArguments = Self.launchArguments
        app.launch()

        let state = app.staticTexts["guest-root-state"]
        XCTAssertTrue(state.waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")
        XCTAssertEqual(state.label, "reused verified root")
        attachScreenshot("second launch")
    }

    /// The size the guest terminal was told about, once it stopped changing.
    private func settledTerminalSize() -> String {
        let size = app.staticTexts["guest-terminal-size"]
        XCTAssertTrue(size.waitForExistence(timeout: 60), "the terminal size is not shown")
        var previous = size.label
        for _ in 0..<20 {
            usleep(500_000)
            let current = size.label
            if current == previous {
                return current
            }
            previous = current
        }
        return previous
    }

    /// Keeps a screenshot of the screen in the test result.
    private func attachScreenshot(_ name: String) {
        let attachment = XCTAttachment(screenshot: XCUIScreen.main.screenshot())
        attachment.name = name
        attachment.lifetime = .keepAlways
        add(attachment)
    }

    /// Waits for the guest terminal to show `text`.
    private func waitForTerminalText(_ text: String, timeout: TimeInterval = 120) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            let screen = app.otherElements["guest-terminal"].debugDescription
            if GuestScreen.shows(text, in: screen) {
                return true
            }
            if GuestScreen.shows("SHORTCUT_E2E_MISMATCH", in: screen) {
                XCTFail("the Shortcut bridge returned an unexpected response: \(screen)")
                return false
            }
            usleep(3_000_000)
        }
        return false
    }

    /// Reads the host counters without allowing a failed UI query to consume
    /// the rest of the test's failure window.
    private func fixtureStateLabel(timeout: TimeInterval = 5) -> String {
        let state = app.staticTexts["guest-fixture-state"]
        guard state.waitForExistence(timeout: timeout) else {
            return "<unavailable>"
        }
        return state.label
    }
}

/// Drives the LegHost app against the loopback fixture.
///
/// The fixture serves the Anthropic Messages endpoint on the loopback
/// interface, so one guest turn runs without a provider. Every scenario has
/// its own failure class, and the fixture records what it saw: the number of
/// accepted requests, their statuses and the validation result.
final class LegHostFixtureUITests: XCTestCase {
    /// The host imports the guest root on the first launch, which takes a
    /// moment on a cold container.
    private let startTimeout: TimeInterval = 300
    /// The prompt the test sends.
    private let prompt = "IOS_FIXTURE_TURN"
    /// The deterministic credential the setup flow enters for fixture runs.
    private static let fixtureCredential = "IOS_FIXTURE_CREDENTIAL_SENTINEL"

    /// The shell script that says that it sleeps and then sleeps.
    ///
    /// The marker lets the test know that the sleep runs before the app
    /// goes to the background: a test that presses the home button before
    /// the sleep starts would pass without testing the sleep.
    private static let sleepScript = [
        #"printf '%s\n' IOS_GUEST_SLEEPING;"#,
        #"sleep 900"#,
    ].joined(separator: " ")

    /// XCUITest forwards launch arguments through a shell-like boundary, so
    /// the script travels as base64 and is decoded by the host before it
    /// becomes the guest shell's `-c` argument.
    private static let sleepScriptBase64 =
        Data(sleepScript.utf8).base64EncodedString()

    private var app: XCUIApplication!

    override func setUpWithError() throws {
        continueAfterFailure = false
        app = XCUIApplication()
        app.launchEnvironment["LEGHOST_TERMINAL"] = "1"
        // Every test starts in portrait, so the terminal has one size.
        XCUIDevice.shared.orientation = .portrait
    }

    override func tearDownWithError() throws {
        app = nil
    }

    /// The guest gets a workspace, sends one prompt and the fixture
    /// answers it: a text, one bash tool call and the final text.
    ///
    /// The fixture accepted exactly two requests, both with the status 200,
    /// and its validation passed: the first request asked for the tool call
    /// and the second one carried the tool result.
    func testTheSuccessScenarioCompletesOneTurn() {
        launch(["-leghost-fixture", "success", "-leghost-provider", "anthropic"])
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        driveOneTurn()

        XCTAssertTrue(waitForState("requests=2"), "the fixture did not accept two requests")
        let state = app.staticTexts["guest-fixture-state"]
        XCTAssertTrue(state.label.contains(
            "provision=1,boot=1,session=1,requests=2,statuses=200,200,validation=ok"),
            "the host state is \(state.label)")
        XCTAssertTrue(waitForTerminalText("IOS_FIXTURE_STREAM_TEXT"),
                      "the streamed text is not in the terminal")
        // The row of the tool call ends in a mark when the terminal is narrow,
        // so only its start is certain to be there.
        XCTAssertTrue(waitForTerminalText("bash · completed · printf"),
                      "the finished tool call is not in the terminal")
        XCTAssertTrue(waitForTerminalText("IOS_FIXTURE_FINAL_RESPONSE"),
                      "the final response is not in the terminal")
    }

    /// The provider answers the first request with a server error.
    ///
    /// The fixture recorded one request with the status 500, and the guest
    /// reported the provider failure in its terminal, not a transport failure
    /// and not a runtime failure.
    func testTheProviderErrorScenarioReportsAServerError() {
        launch(["-leghost-fixture", "provider-error", "-leghost-provider", "anthropic"])
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        driveOneTurn()

        XCTAssertTrue(waitForTerminalText(
            "provider server error (500, api_error): IOS_FIXTURE_PROVIDER_ERROR"),
            "the provider error is not in the terminal")
        XCTAssertTrue(waitForState("statuses=500"), "the fixture did not record the 500")
        XCTAssertTrue(waitForState("requests=1"), "the fixture did not record one request")
        XCTAssertFalse(terminalShows("transport error:"),
                       "the provider error was reported as a transport error")
        XCTAssertFalse(terminalShows("IOS_GUEST_RUNTIME_ERROR"),
                       "the provider error was reported as a runtime error")
    }

    /// The loopback port is closed, so the guest cannot reach the provider.
    ///
    /// The fixture accepted no request at all, and the guest reported a
    /// transport failure in its terminal.
    func testTheUnreachableScenarioReportsATransportError() {
        launch(["-leghost-fixture", "unreachable", "-leghost-provider", "anthropic"])
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        driveOneTurn()

        XCTAssertTrue(waitForTerminalText("transport error:"),
                      "the transport error is not in the terminal")
        XCTAssertTrue(waitForState("requests=0"), "the fixture accepted a request")
        XCTAssertFalse(terminalShows("provider server error"),
                       "the transport failure was reported as a provider error")
        XCTAssertFalse(terminalShows("IOS_GUEST_RUNTIME_ERROR"),
                       "the transport failure was reported as a runtime error")
    }

    /// The guest program is not there, so the guest runtime cannot start it.
    ///
    /// The host reports the runtime diagnostic and starts no session, so the
    /// fixture never saw a request. The guest program never ran, so the
    /// terminal is the only place where the run can show what went wrong:
    /// the diagnostic is written into the terminal, and the transcript of the
    /// run holds it as well.
    func testTheRuntimeFailureScenarioReportsTheRuntimeDiagnostic() {
        launch(["-leghost-fixture", "success", "-leghost-provider", "anthropic",
                "-leghost-runtime-failure"])

        XCTAssertTrue(waitForTerminalText("IOS_GUEST_RUNTIME_ERROR", timeout: startTimeout),
                      "the runtime diagnostic is not in the terminal")
        XCTAssertTrue(waitForStatus("IOS_GUEST_RUNTIME_ERROR", timeout: startTimeout),
                      "the runtime diagnostic is not in the status of the host")
        XCTAssertTrue(waitForState("session=0"), "the host started a session")
        XCTAssertTrue(waitForState("requests=0"), "the fixture accepted a request")
        XCTAssertFalse(terminalShows("provider server error"),
                       "the runtime failure was reported as a provider error")
        XCTAssertFalse(terminalShows("transport error:"),
                       "the runtime failure was reported as a transport error")
    }

    /// Without a provider configuration the host stops before it provisions
    /// the guest.
    func testAMissingConfigurationIsReportedBeforeTheGuestIsProvisioned() {
        launch(["-leghost-fixture", "success", "-leghost-no-provider"])

        XCTAssertTrue(waitForStatus("IOS_PROVIDER_CONFIG_MISSING", timeout: startTimeout),
                      "the missing configuration diagnostic is not in the status of the host")
        XCTAssertTrue(waitForStatus("Add a Keychain generic password", timeout: startTimeout),
                      "the remediation of the missing configuration is not in the status of the host")
        XCTAssertTrue(waitForState("provision=0,boot=0,session=0"),
                      "the host provisioned the guest")
        XCTAssertTrue(waitForState("requests=0"), "the fixture accepted a request")
        XCTAssertTrue(waitForState("listener=0"), "the host started the fixture")
    }

    /// A clean provider store opens the setup form and starts the fixture only
    /// after a valid form is saved.
    func testTheProviderSetupSavesAndStartsTheFixture() {
        launch(["-leghost-fixture", "success", "-leghost-provider-reset"])

        XCTAssertTrue(waitForStatus("IOS_PROVIDER_CONFIG_MISSING", timeout: startTimeout),
                      "the missing provider diagnostic is not shown")
        XCTAssertTrue(app.secureTextFields["provider-api-key"].waitForExistence(timeout: 60),
                      "the provider setup form is missing")
        XCTAssertTrue(waitForState("provision=0,boot=0,session=0,requests=0"),
                      "the guest was touched before setup")

        fillProviderForm()
        app.buttons["provider-save"].tap()

        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the valid provider did not resume the guest launch")
        assertCredentialIsAbsentFromUIDiagnostics()
        driveOneTurn()
        XCTAssertTrue(waitForState("requests=2"), "the fixture did not receive the saved setup")
        assertCredentialIsAbsentFromUIDiagnostics()
    }

    /// Invalid values show field guidance and do not provision the guest.
    func testTheProviderSetupRejectsInvalidValuesBeforeProvisioning() {
        launch(["-leghost-fixture", "success", "-leghost-provider-reset"])

        XCTAssertTrue(app.secureTextFields["provider-api-key"].waitForExistence(timeout: 60),
                      "the provider setup form is missing")
        // The form carries the default model, so it is emptied to show that an
        // empty model is refused.
        let model = app.textFields["provider-model"]
        XCTAssertTrue(model.waitForExistence(timeout: 30), "the model field is missing")
        reveal(model)
        replaceText(model, with: "")
        XCTAssertEqual(model.placeholderValue, "claude-sonnet-5-6",
                       "the emptied model field does not show the placeholder")
        app.buttons["provider-save"].tap()

        XCTAssertTrue(app.staticTexts["provider-api-key-error"].waitForExistence(timeout: 30),
                      "the empty API key has no field guidance")
        let modelError = app.staticTexts["provider-model-error"]
        XCTAssertTrue(modelError.waitForExistence(timeout: 30),
                      "the empty model has no field guidance")
        XCTAssertTrue(modelError.label.contains("claude-sonnet-5-6"),
                      "the empty model does not name an example: \(modelError.label)")

        fillProviderForm()
        let baseURL = app.textFields["provider-base-url"]
        let contextWindow = app.textFields["provider-context-window"]
        XCTAssertTrue(baseURL.waitForExistence(timeout: 30), "the base URL field is missing")
        reveal(baseURL)
        replaceText(baseURL, with: "ftp://example.com")
        reveal(app.buttons["Advanced"])
        app.buttons["Advanced"].tap()
        XCTAssertTrue(contextWindow.waitForExistence(timeout: 30),
                      "the context window field is missing")
        reveal(contextWindow)
        replaceText(contextWindow, with: "0")
        // A closed part opens for the error of its field.
        app.buttons["Advanced"].tap()
        XCTAssertTrue(contextWindow.waitForNonExistence(timeout: 10), "the advanced part did not close")
        reveal(app.buttons["provider-save"])
        app.buttons["provider-save"].tap()

        XCTAssertTrue(app.staticTexts["provider-base-url-error"].waitForExistence(timeout: 30),
                      "the invalid base URL has no field guidance")
        XCTAssertTrue(app.staticTexts["provider-context-window-tokens-error"]
            .waitForExistence(timeout: 30),
                      "the invalid context window has no field guidance")
        XCTAssertTrue(waitForState("provision=0,boot=0,session=0,requests=0"),
                      "invalid setup touched the guest")
    }

    /// A replacement is read from the Keychain on the next launch without an
    /// in-memory provider override.
    func testProviderSettingsReplacementIsReadAfterRelaunch() {
        launch(["-leghost-fixture", "success", "-leghost-provider-reset"])
        XCTAssertTrue(app.secureTextFields["provider-api-key"].waitForExistence(timeout: 60),
                      "the provider setup form is missing")
        fillProviderForm()
        app.buttons["provider-save"].tap()
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the initial provider did not start the guest")

        app.buttons["provider-settings"].tap()
        let model = app.textFields["provider-model"]
        XCTAssertTrue(model.waitForExistence(timeout: 30), "the provider settings form is missing")
        replaceText(model, with: "claude-ios-fixture-replaced")
        reveal(app.buttons["Advanced"])
        app.buttons["Advanced"].tap()
        let contextWindow = app.textFields["provider-context-window"]
        XCTAssertTrue(contextWindow.waitForExistence(timeout: 30), "the context window field is missing")
        reveal(contextWindow)
        replaceText(contextWindow, with: "100000")
        reveal(app.buttons["provider-save"])
        app.buttons["provider-save"].tap()
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: 30),
                      "saving the replacement stopped the current guest")

        app.terminate()
        // Deliberately omit -leghost-provider: this launch must read B from
        // the persisted item rather than receiving an in-memory override.
        app.launchArguments = ["-leghost-fixture", "success"]
        app.launch()
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the relaunch did not read the saved provider")
        app.buttons["provider-settings"].tap()
        let relaunchedModel = app.textFields["provider-model"]
        XCTAssertTrue(relaunchedModel.waitForExistence(timeout: 30),
                      "the provider settings did not reopen after relaunch")
        XCTAssertEqual(relaunchedModel.value as? String, "claude-ios-fixture-replaced",
                       "the relaunch did not read replacement configuration B")
        XCTAssertFalse(contextWindow.exists, "the advanced part is open at first")
        app.buttons["Advanced"].tap()
        XCTAssertTrue(contextWindow.waitForExistence(timeout: 30), "the context window field is missing")
        XCTAssertEqual(contextWindow.value as? String, "100000", "the relaunch lost the context window")
        app.buttons["provider-cancel"].tap()
    }

    /// Cancelling the edit sheet leaves the currently loaded configuration alone.
    func testProviderSettingsCancelKeepsTheSavedConfiguration() {
        launch(["-leghost-fixture", "success", "-leghost-provider", "anthropic"])
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        app.buttons["provider-settings"].tap()
        let model = app.textFields["provider-model"]
        XCTAssertTrue(model.waitForExistence(timeout: 30), "the provider settings form is missing")
        let original = model.value as? String
        app.buttons["provider-cancel"].tap()
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: 30),
                      "cancelling settings stopped the guest")

        app.buttons["provider-settings"].tap()
        XCTAssertTrue(model.waitForExistence(timeout: 30), "the provider settings did not reopen")
        XCTAssertEqual(model.value as? String, original, "cancel changed the saved configuration")
        app.buttons["provider-cancel"].tap()
    }

    /// Clearing the item leaves the current run alive but blocks its next launch.
    func testClearingProviderSettingsBlocksTheNextLaunch() {
        launch(["-leghost-fixture", "success", "-leghost-provider-reset"])
        XCTAssertTrue(app.secureTextFields["provider-api-key"].waitForExistence(timeout: 60),
                      "the provider setup form is missing")
        fillProviderForm()
        app.buttons["provider-save"].tap()
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the saved provider did not start the guest")

        app.buttons["provider-settings"].tap()
        XCTAssertTrue(app.buttons["provider-clear"].waitForExistence(timeout: 30),
                      "the clear control is missing")
        app.buttons["provider-clear"].tap()
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: 30),
                      "clearing settings interrupted the current guest")

        app.terminate()
        app.launchArguments = ["-leghost-fixture", "success"]
        app.launch()
        XCTAssertTrue(waitForStatus("IOS_PROVIDER_CONFIG_MISSING", timeout: startTimeout),
                      "the next launch did not read the cleared provider item")
        XCTAssertTrue(waitForState("provision=0,boot=0,session=0"),
                      "the next launch touched the guest after clear")
    }

    /// The two OpenAI wire variants are refused at the same boundary as a
    /// missing configuration.
    func testTheOpenAIProvidersAreRefusedBeforeTheGuestIsProvisioned() {
        for provider in ["openai-chat-completions", "openai-responses"] {
            app.terminate()
            launch(["-leghost-fixture", "success", "-leghost-provider", provider])

            XCTAssertTrue(waitForStatus("IOS_PROVIDER_CONFIG_UNSUPPORTED", timeout: startTimeout),
                          "the unsupported provider diagnostic is not in the status of the host for \(provider)")
            XCTAssertTrue(waitForState("provision=0,boot=0,session=0"),
                          "the host provisioned the guest for \(provider)")
            XCTAssertTrue(waitForState("requests=0"), "the fixture accepted a request for \(provider)")
            XCTAssertTrue(waitForState("listener=0"), "the host started the fixture for \(provider)")
        }
    }

    /// The relaunch keeps the workspace, the trail and the requests.
    ///
    /// The first launch starts from a known state and completes one turn.
    /// The second launch starts without the reset control: it reuses the
    /// verified root, the guest program finds the session of the turn in its
    /// catalog and does not ask for a workspace again, the trail of the turn
    /// is still there, and the durable ledger holds the requests of the first
    /// launch only, so the turn was not sent again.
    func testTheRelaunchKeepsTheWorkspaceTheTrailAndTheRequests() {
        launch(["-leghost-fixture", "success", "-leghost-provider", "anthropic"])
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        driveOneTurn()

        XCTAssertTrue(waitForState("requests=2"), "the fixture did not accept two requests")
        XCTAssertTrue(waitForTerminalText("context left"), "the composer did not come up")
        let firstTrail = trailCount(in: app.staticTexts["guest-fixture-state"].label)
        XCTAssertNotNil(firstTrail, "the host does not publish the trail of the turn")
        XCTAssertGreaterThan(firstTrail ?? 0, 0, "the trail of the turn is empty")

        app.terminate()
        launch(["-leghost-fixture", "success", "-leghost-provider", "anthropic"], reset: false)

        let root = app.staticTexts["guest-root-state"]
        XCTAssertTrue(root.waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")
        XCTAssertEqual(root.label, "reused verified root")
        XCTAssertTrue(waitForState("requests=2"), "the relaunch changed the number of requests")
        let secondTrail = trailCount(in: app.staticTexts["guest-fixture-state"].label) ?? 0
        XCTAssertGreaterThanOrEqual(secondTrail, firstTrail ?? 0,
                                    "the relaunch lost the trail of the turn")

        // The catalog of the guest program survived: the relaunch finds the
        // session of the turn instead of asking for a workspace again.
        XCTAssertTrue(waitForTerminalText("Enter reopen", timeout: 60),
                      "the picker of the sessions did not come up after the relaunch")
        XCTAssertFalse(terminalShows("Enter a path and press Enter to select it."),
                       "the relaunch asked for a workspace again")
        focusGuest()
        app.typeText("\n")
        // The TUI of the guest shows the workspace of the session in its
        // status line, below the composer: `model: … · <n>% context left ·
        // <workspace>`. The session of the first run comes back with its
        // workspace of `/tmp` on that line.
        XCTAssertTrue(waitForTerminalText("context left", timeout: 60),
                      "the composer of the reopened session did not come up")
        XCTAssertTrue(waitForTerminalText("context left /tmp", timeout: 60),
                      "the workspace of the first run did not come back after the relaunch")
    }

    /// The background interrupts the turn and keeps the trail.
    ///
    /// The fixture holds its answer back, so the turn is still running when
    /// the app goes to the background. iOS does not run the guest in the
    /// background, so the host stops the session at the boundary it
    /// controls, shows the interruption with the recovery guidance and keeps
    /// the trail of the turn. The request the fixture accepted is not
    /// repeated, so the durable ledger does not grow.
    func testTheBackgroundInterruptsTheTurnAndKeepsTheTrail() {
        launch(["-leghost-fixture", "delayed", "-leghost-provider", "anthropic"])
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        driveOneTurn()

        XCTAssertTrue(waitForState("requests=1"), "the fixture did not accept the request")
        XCTAssertTrue(waitForTrail(), "the trail of the turn is empty")
        let trailBefore = trailCount(in: app.staticTexts["guest-fixture-state"].label) ?? 0

        // The app goes to the background in the middle of the turn and comes
        // back to the foreground. The app needs a moment to leave the
        // foreground: an activation that comes while the app is still
        // leaving it is dropped, and the app stays in the background.
        XCUIDevice.shared.press(.home)
        sleep(5)
        app.activate()

        XCTAssertTrue(waitForStatus("IOS_SESSION_INTERRUPTED", timeout: startTimeout),
                      "the interruption is not in the status of the host")
        XCTAssertTrue(app.staticTexts["guest-interrupted"].waitForExistence(timeout: 60),
                      "the host does not show the interrupted state")
        XCTAssertTrue(waitForState("requests=1"), "the interrupted turn was sent again")
        let trailAfter = trailCount(in: app.staticTexts["guest-fixture-state"].label) ?? 0
        XCTAssertGreaterThanOrEqual(trailAfter, trailBefore,
                                    "the trail of the interrupted turn was lost")
    }

    /// The background stops a session whose guest program sleeps.
    ///
    /// The guest program sleeps for a long time and does nothing else, so
    /// the only thing the session does is sleep. iOS does not run the guest
    /// in the background, so the host stops the session at the boundary it
    /// controls: the sleep of the guest ends with the kill, the guest stops,
    /// and the host shows the interrupted state.
    ///
    /// A host that cannot stop the guest reports `IOS_SESSION_NOT_STOPPED`
    /// instead, the guest of the session stays alive, and the host shows
    /// that the guest could not start.
    func testTheBackgroundStopsAGuestThatSleeps() {
        launch(["-leghost-provider", "anthropic",
                "-leghost-program", "/bin/sh",
                "-leghost-program-script-base64", Self.sleepScriptBase64])
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        // The guest sleeps only after it says that it does: the sleep has
        // to run before the app goes to the background, or the test would
        // pass without testing the sleep.
        XCTAssertTrue(waitForTerminalText("IOS_GUEST_SLEEPING", timeout: startTimeout),
                      "the guest program did not start its sleep")

        // The app goes to the background while the guest sleeps and comes
        // back to the foreground.
        XCUIDevice.shared.press(.home)
        sleep(5)
        app.activate()

        let status = app.staticTexts["guest-status-detail"]
        XCTAssertTrue(waitForStatus("IOS_SESSION_INTERRUPTED", timeout: 120),
                      "the host does not report IOS_SESSION_INTERRUPTED; the host shows: "
                      + (status.exists ? status.label : "no status"))
        XCTAssertTrue(app.staticTexts["guest-interrupted"].waitForExistence(timeout: 60),
                      "the host does not show the interrupted state; the host shows: "
                      + (status.exists ? status.label : "no status"))
    }

    /// The retry after an interruption keeps the state of the stopped turn.
    ///
    /// The run interrupts the session on its own as soon as the fixture
    /// accepts the request of the turn: the path is the one of the
    /// background, so the session is stopped at the boundary the host
    /// controls and the trail of the stopped turn is written out. The
    /// control keeps the run off the activation of a simulator, which a
    /// loaded simulator drops now and then.
    ///
    /// The reset control belongs to the launch, so the retry does not clear
    /// the durable ledger of the requests and does not delete the catalog and
    /// the trail of the guest again: the evidence of the stopped turn stays
    /// where it is, and the guest finds its session again.
    func testTheRetryAfterAnInterruptionKeepsTheStateOfTheTurn() {
        launch(["-leghost-fixture", "delayed", "-leghost-provider", "anthropic",
                "-leghost-interrupt-after-request"])
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        driveOneTurn()

        XCTAssertTrue(waitForState("requests=1"), "the fixture did not accept the request")
        XCTAssertTrue(waitForTrail(), "the trail of the turn is empty")
        let trailBefore = trailCount(in: app.staticTexts["guest-fixture-state"].label) ?? 0

        XCTAssertTrue(waitForStatus("IOS_SESSION_INTERRUPTED", timeout: startTimeout),
                      "the interruption is not in the status of the host")
        XCTAssertTrue(app.staticTexts["guest-interrupted"].waitForExistence(timeout: 60),
                      "the host does not show the interrupted state")
        XCTAssertTrue(waitForState("requests=1"), "the interrupted turn was sent again")

        let retry = app.buttons["guest-retry"]
        XCTAssertTrue(retry.waitForExistence(timeout: 60), "the retry control is missing")
        retry.tap()

        // The host runs the chain again on the verified root. The reset
        // belongs to the launch, so the ledger of the requests and the trail
        // of the stopped turn stay.
        let root = app.staticTexts["guest-root-state"]
        XCTAssertTrue(root.waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state again")
        XCTAssertEqual(root.label, "reused verified root")
        XCTAssertTrue(waitForState("requests=1"), "the retry cleared the ledger of the requests")
        let trailAfter = trailCount(in: app.staticTexts["guest-fixture-state"].label) ?? 0
        XCTAssertGreaterThanOrEqual(trailAfter, trailBefore,
                                    "the retry lost the trail of the stopped turn")

        // The catalog of the guest survived: the retry finds the session of
        // the stopped turn instead of asking for a workspace again.
        XCTAssertTrue(waitForTerminalText("Enter reopen", timeout: 120),
                      "the retry cleared the catalog of the guest")
        XCTAssertFalse(terminalShows("Enter a path and press Enter to select it."),
                       "the retry asked for a workspace again")
    }

    /// The guest of the stopped session cannot write after the retry.
    ///
    /// The run interrupts the session on its own as soon as the fixture
    /// accepts the request of the turn, so the guest of the session is
    /// stopped in the middle of the turn, while it waits for the answer of
    /// the provider. The host stops the guest and waits for it to end, so
    /// the guest of the stopped session does not run any more: it cannot
    /// write to the trail of the guest and it cannot send another request to
    /// the provider. The retry starts a new session on the same root, and
    /// that session runs a guest of its own.
    func testTheStoppedGuestCannotWriteAfterTheRetry() {
        launch(["-leghost-fixture", "delayed", "-leghost-provider", "anthropic",
                "-leghost-interrupt-after-request"])
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        driveOneTurn()

        XCTAssertTrue(waitForState("requests=1"), "the fixture did not accept the request")
        XCTAssertTrue(waitForTrail(), "the trail of the turn is empty")
        let trailBefore = trailCount(in: app.staticTexts["guest-fixture-state"].label) ?? 0

        XCTAssertTrue(waitForStatus("IOS_SESSION_INTERRUPTED", timeout: startTimeout),
                      "the interruption is not in the status of the host")
        XCTAssertTrue(app.staticTexts["guest-interrupted"].waitForExistence(timeout: 60),
                      "the host does not show the interrupted state")
        // The host counted the tasks of the guest when it stopped the
        // session: the guest of the stopped session does not run any more.
        XCTAssertTrue(waitForState("tasks=0"), "the guest of the stopped session still runs")

        // The retry starts a new session on the same root.
        let retry = app.buttons["guest-retry"]
        XCTAssertTrue(retry.waitForExistence(timeout: 60), "the retry control is missing")
        retry.tap()
        XCTAssertTrue(waitForState("session=2", timeout: startTimeout),
                      "the retry did not start a new session")

        // The guest of the stopped session had the time to write to the
        // trail of the guest and to send another request to the provider, if
        // it were still alive.
        sleep(20)
        XCTAssertTrue(waitForState("requests=1"), "the guest of the stopped session sent a request")
        let trailAfter = trailCount(in: app.staticTexts["guest-fixture-state"].label) ?? 0
        XCTAssertEqual(trailAfter, trailBefore,
                       "the guest of the stopped session wrote to the trail of the guest")
    }

    /// The stop of a session and the retry after it can happen many times.
    ///
    /// The host stops the guest of the session and waits for it to end, and
    /// the guest of the stopped session must not write to the trail of the
    /// guest and must not run next to the session that comes next. The
    /// allocator of the host scribbles the memory it frees, so a use of
    /// memory that is gone shows itself.
    func testTheStoppedGuestCannotWriteAfterManyRetries() {
        // The allocator of the host scribbles the memory it frees: the
        // memory of a task of the guest is freed when the task exits, and a
        // host that reads it afterwards reads a scribbled page.
        app.launchEnvironment["MallocScribble"] = "1"
        app.launchEnvironment["MallocPreScribble"] = "1"
        launch(["-leghost-fixture", "delayed", "-leghost-provider", "anthropic",
                "-leghost-interrupt-after-request"])
        XCTAssertTrue(app.staticTexts["guest-root-state"].waitForExistence(timeout: startTimeout),
                      "the host did not reach the running state")

        for turn in 1...3 {
            driveOneTurn()

            XCTAssertTrue(waitForState("requests=\(turn)"),
                          "the fixture did not accept the request of the turn")
            XCTAssertTrue(waitForStatus("IOS_SESSION_INTERRUPTED", timeout: startTimeout),
                          "the interruption is not in the status of the host")
            // The host counted the tasks of the guest when it stopped the
            // session: the guest of the stopped session does not run any more.
            XCTAssertTrue(waitForState("tasks=0"), "the guest of the stopped session still runs")
            let trailBefore = trailCount(in: app.staticTexts["guest-fixture-state"].label) ?? 0

            // The retry starts a new session on the same root.
            let retry = app.buttons["guest-retry"]
            XCTAssertTrue(retry.waitForExistence(timeout: 60), "the retry control is missing")
            retry.tap()
            XCTAssertTrue(waitForState("session=\(turn + 1)", timeout: startTimeout),
                          "the retry did not start a new session")

            // The guest of the stopped session had the time to write to the
            // trail of the guest and to send another request to the provider,
            // if it were still alive.
            sleep(20)
            XCTAssertTrue(waitForState("requests=\(turn)"),
                          "the guest of the stopped session sent a request")
            let trailAfter = trailCount(in: app.staticTexts["guest-fixture-state"].label) ?? 0
            XCTAssertEqual(trailAfter, trailBefore,
                           "the guest of the stopped session wrote to the trail of the guest")
        }
    }

    /// The faults of the device are reported before the guest is touched.
    ///
    /// Every fault has its own identifier and its own remediation, and the
    /// host stops before it provisions, boots, starts a session or starts
    /// the fixture.
    func testTheDeviceFaultsAreReportedBeforeTheGuestIsProvisioned() {
        let faults: [(control: String, identifier: String, remediation: String)] = [
            ("-leghost-runtime-missing", "IOS_RUNTIME_FILES_MISSING",
             "the pinned guest runtime files are not in the app bundle"),
            ("-leghost-runtime-corrupt", "IOS_RUNTIME_FILES_CORRUPT",
             "does not match its pinned digest"),
            ("-leghost-unsupported-architecture", "IOS_ARCHITECTURE_UNSUPPORTED",
             "which the pinned guest runtime does not support"),
            ("-leghost-low-storage", "IOS_STORAGE_INSUFFICIENT",
             "the import of the guest root needs"),
        ]
        for fault in faults {
            app.terminate()
            launch(["-leghost-fixture", "success", "-leghost-provider", "anthropic",
                    fault.control])

            XCTAssertTrue(waitForStatus(fault.identifier, timeout: startTimeout),
                          "the diagnostic of \(fault.control) is not in the status of the host")
            XCTAssertTrue(waitForStatus(fault.remediation, timeout: startTimeout),
                          "the remediation of \(fault.control) is not in the status of the host")
            XCTAssertTrue(waitForState("provision=0,boot=0,session=0"),
                          "the host touched the guest for \(fault.control)")
            XCTAssertTrue(waitForState("listener=0"),
                          "the host started the fixture for \(fault.control)")
            XCTAssertTrue(waitForState("requests=0"),
                          "the fixture accepted a request for \(fault.control)")
        }
    }

    // MARK: - Helpers

    /// Replaces the contents of a text field through the simulator keyboard.
    private func replaceText(_ field: XCUIElement, with text: String) {
        // Tap the trailing edge so the delete keys start at the end even when
        // the field already contains a saved value.
        field.coordinate(withNormalizedOffset: CGVector(dx: 0.98, dy: 0.5)).tap()
        let current = field.value as? String ?? ""
        // The number pad calls the key "Delete".
        let delete = app.keys.matching(NSPredicate(format: "label ==[c] 'delete'")).firstMatch
        for _ in current {
            delete.tap()
        }
        field.typeText(text)
    }

    /// Scrolls the form until the element can be tapped.
    ///
    /// A field guidance line makes the form taller, so a field that was on
    /// the screen before the guidance can be below it afterwards.
    private func reveal(_ element: XCUIElement) {
        for _ in 0..<3 where !element.isHittable {
            app.swipeUp()
        }
    }

    /// Ensures the credential is not present in the host's visible diagnostics.
    ///
    /// Keep these reads scoped to the diagnostic elements. A full application
    /// accessibility snapshot also walks the live terminal, which can wedge
    /// the simulator accessibility server during a fixture turn.
    private func assertCredentialIsAbsentFromUIDiagnostics() {
        for identifier in ["guest-status-detail", "guest-fixture-state", "provider-save-error"] {
            let element = app.staticTexts[identifier]
            if element.exists {
                XCTAssertFalse(element.label.contains(Self.fixtureCredential),
                               "the UI diagnostic \(identifier) exposed the fixture credential")
            }
        }
    }

    /// Fills the deterministic fixture configuration without ever asserting
    /// or printing the credential value.
    ///
    /// The model field carries the default model, so it is replaced instead of
    /// added to.
    private func fillProviderForm() {
        let apiKey = app.secureTextFields["provider-api-key"]
        let model = app.textFields["provider-model"]
        XCTAssertTrue(apiKey.waitForExistence(timeout: 30), "the API key field is missing")
        XCTAssertTrue(model.waitForExistence(timeout: 30), "the model field is missing")
        apiKey.tap()
        apiKey.typeText(Self.fixtureCredential)
        reveal(model)
        replaceText(model, with: "claude-ios-fixture")
    }

    /// Starts the app with the given launch arguments.
    ///
    /// The reset control makes the run start from a known state: the guest
    /// catalog, the exchange trail and the durable ledger of the requests
    /// are cleared. A run without it keeps the state of the run before it.
    private func launch(_ arguments: [String], reset: Bool = true) {
        app.launchArguments = (reset ? ["-leghost-fixture-reset"] : []) + arguments
        app.launch()
    }

    /// Drives one turn in the guest program: the composer is opened and primed
    /// with the prompt (see `GuestScreen.openComposer`), then the prompt is
    /// sent with the send control.
    private func driveOneTurn() {
        GuestScreen.openComposer(app, input: prompt)
        let submit = app.buttons["guest-key-submit"]
        XCTAssertTrue(submit.waitForExistence(timeout: 30), "the send control is missing")
        submit.tap()
    }

    /// Gives the keyboard to the guest.
    ///
    /// The keyboard goes into a hidden text field under the terminal, so the
    /// terminal has to be tapped to give the field the focus. The tap can be
    /// swallowed by the terminal page, so it is repeated until the tree shows
    /// the field holding the focus.
    private func focusGuest() {
        GuestKeyboard.focus(app)
    }

    /// Waits for the host state to hold `text`.
    private func waitForState(_ text: String, timeout: TimeInterval = 120) -> Bool {
        let state = app.staticTexts["guest-fixture-state"]
        guard state.waitForExistence(timeout: timeout) else { return false }
        let expectation = XCTNSPredicateExpectation(
            predicate: NSPredicate(format: "label CONTAINS %@", text),
            object: state)
        return XCTWaiter().wait(for: [expectation], timeout: timeout) == .completed
    }

    /// Waits for the terminal to show `text`.
    ///
    /// The terminal is the screen of the guest program, so the text of a turn
    /// is read from there and not from the screen of the host. The terminal
    /// draws a line as several elements, so a phrase can be split over them
    /// and the gap between two words can hold more than one space. The
    /// terminal is read as one string and the words are looked for in order,
    /// so a phrase does not have to sit in one element.
    private func waitForTerminalText(_ text: String, timeout: TimeInterval = 120) -> Bool {
        GuestScreen.waitFor(text, in: app, timeout: timeout)
    }

    /// Waits for the status of the host to show `text`.
    ///
    /// The status of the host holds the diagnostics the host produces itself:
    /// the configuration of the provider and the runtime of the guest.
    private func waitForStatus(_ text: String, timeout: TimeInterval = 120) -> Bool {
        let detail = app.staticTexts["guest-status-detail"]
        guard detail.waitForExistence(timeout: timeout) else { return false }
        let expectation = XCTNSPredicateExpectation(
            predicate: NSPredicate(format: "label CONTAINS %@", text),
            object: detail)
        return XCTWaiter().wait(for: [expectation], timeout: timeout) == .completed
    }

    /// The number of records the trail of the guest holds, as the host
    /// publishes it.
    private func trailCount(in summary: String) -> Int? {
        guard let range = summary.range(of: "trail=") else { return nil }
        let digits = summary[range.upperBound...].prefix { $0.isNumber }
        return Int(digits)
    }

    /// Waits for the trail of the guest to hold a record.
    private func waitForTrail(timeout: TimeInterval = 120) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if let count = trailCount(in: app.staticTexts["guest-fixture-state"].label),
               count > 0 {
                return true
            }
            usleep(1_000_000)
        }
        return false
    }

    /// Whether the terminal shows `text` right now.
    private func terminalShows(_ text: String) -> Bool {
        GuestScreen.shows(text, in: GuestScreen.text(app))
    }
}

/// The keyboard of the host, which forwards it to the guest program.
///
/// The keyboard goes into a hidden text field under the terminal, so the
/// terminal has to be tapped to give the field the focus. The tap can be
/// swallowed by the terminal page, and a simulator under load swallows it
/// more often, so the tap is repeated until the tree shows the field holding
/// the focus.
enum GuestKeyboard {
    /// Gives the keyboard to the guest program.
    static func focus(_ app: XCUIApplication) {
        let terminal = app.otherElements["guest-terminal"]
        let top = terminal.coordinate(withNormalizedOffset: CGVector(dx: 0.5, dy: 0.05))
        for _ in 0..<6 {
            if hasFocus(app) { return }
            top.tap()
            usleep(700_000)
        }
    }

    /// Whether the hidden input field holds the keyboard focus.
    ///
    /// The accessibility tree marks the element that holds the focus, so the
    /// field is looked for in it. The tree of the field is read and not the
    /// tree of the app: the terminal of the guest holds a thousand elements,
    /// and reading them all made the accessibility server of the simulator
    /// give up in the middle of a long run.
    private static func hasFocus(_ app: XCUIApplication) -> Bool {
        app.textFields["guest-input"].debugDescription.contains("Focused")
    }
}

/// The screen of the guest program, read through the accessibility tree.
enum GuestScreen {
    /// A line of the picker of the sessions.
    static let pickerPrompt = "Enter reopen"
    /// A line of the screen that asks for a workspace.
    static let workspacePrompt = "Enter a path and press Enter to select it."
    /// A line of the first-run warning.
    static let warningPrompt = "Press Enter to acknowledge and open the composer."

    /// The text of the guest terminal.
    ///
    /// The terminal is read as one snapshot of its own tree. The guest
    /// program draws while the terminal is read, so the elements of the tree
    /// are resolved one by one against a tree that changes under the reader,
    /// and the read fails on a screen that moves. The snapshot of the
    /// terminal holds the labels of the terminal as one string.
    static func text(_ app: XCUIApplication) -> String {
        app.otherElements["guest-terminal"].debugDescription
    }

    /// Whether `text` shows up in `screen`.
    ///
    /// The words of `text` have to show up in order, but not next to each
    /// other: the terminal draws the words of a line as they are written. A
    /// word can be split over two rows, because the terminal is narrow.
    static func shows(_ text: String, in screen: String) -> Bool {
        let joined = joinedRows(of: screen)
        var rest = joined[...]
        for word in text.split(separator: " ", omittingEmptySubsequences: true) {
            guard let range = rest.range(of: word) else { return false }
            rest = rest[range.upperBound...]
        }
        return true
    }

    /// The rows of `screen` as one string, without white space and without the
    /// borders of the guest program, so a word that is split over two rows is
    /// whole again.
    ///
    /// The snapshot has one line per element. The element at the cursor has
    /// its text a second time, as the value after the label.
    private static func joinedRows(of screen: String) -> String {
        var rows = ""
        for line in screen.split(separator: "\n") where line.contains("StaticText, ") {
            guard let start = line.range(of: "label: '") else { continue }
            let label = line[start.upperBound...]
            guard let end = label.range(of: "', value: ") ?? label.range(of: "'", options: .backwards)
            else { continue }
            rows += label[..<end.lowerBound]
        }
        return rows.filter { !$0.isWhitespace && $0 != "│" }
    }

    /// Waits for the terminal to show `text`. The terminal is read every third
    /// second, so a long wait does not keep the accessibility server busy.
    static func waitFor(_ text: String, in app: XCUIApplication, timeout: TimeInterval) -> Bool {
        let deadline = Date().addingTimeInterval(timeout)
        while Date() < deadline {
            if shows(text, in: self.text(app)) { return true }
            usleep(3_000_000)
        }
        return false
    }

    /// Opens the composer of the guest TUI.
    ///
    /// The guest program opens the picker of the sessions when the catalog of
    /// the guest holds a session, and a new session made there gets the start
    /// directory as its workspace. With an empty catalog it opens a draft in
    /// the start directory and shows the first-run warning. The helper leaves
    /// that warning with Esc to choose `/tmp` as the workspace, acknowledges
    /// the warning, and verifies the caller's draft input.
    ///
    /// The screen of the guest is read in one loop, so the terminal is read
    /// once per round and not once per screen that is waited for: the
    /// terminal of the guest holds a thousand elements, and reading them all
    /// made the accessibility server of the simulator give up in the middle
    /// of a long run.
    ///
    /// The screen of the session that came before is still on the terminal
    /// when a session starts, so the loop waits for the screen the guest
    /// opens with before it looks for the composer.
    static func openComposer(_ app: XCUIApplication, input: String) {
        let terminal = app.otherElements["guest-terminal"]
        XCTAssertTrue(terminal.waitForExistence(timeout: 60), "the terminal is missing")

        let deadline = Date().addingTimeInterval(180)
        var created = false
        var leftWarning = false
        var asked = false
        var warningSubmitted = false
        var onboardingReady = false
        while !onboardingReady && Date() < deadline {
            let screen = text(app)
            if shows(pickerPrompt, in: screen) {
                if !created {
                    GuestKeyboard.focus(app)
                    app.typeText("n")
                    created = true
                }
            } else if shows(workspacePrompt, in: screen) {
                if leftWarning && !asked {
                    GuestKeyboard.focus(app)
                    app.typeText("/tmp")
                    app.typeText("\n")
                    asked = true
                }
            } else if shows(warningPrompt, in: screen) {
                if !created && !asked {
                    if !leftWarning {
                        app.buttons["guest-key-escape"].tap()
                        leftWarning = true
                    }
                } else if !warningSubmitted {
                    GuestKeyboard.focus(app)
                    app.typeText("\n")
                    warningSubmitted = true
                }
            } else if created || asked {
                // The warning is a modal drawn over the conversation. Its
                // background still shows the status line of the session, so
                // the screen alone cannot prove that the composer is active.
                onboardingReady = true
            }
            if !onboardingReady { usleep(3_000_000) }
        }
        XCTAssertTrue(created || leftWarning,
                      "the guest program did not open on the sessions or on the first-run warning")
        XCTAssertTrue(created || asked, "Esc on the first-run warning did not ask for a workspace")
        XCTAssertTrue(onboardingReady, "the guest onboarding did not finish")
        guard onboardingReady else { return }

        // Prove that the hidden keyboard is attached to the live composer,
        // rather than merely seeing the conversation header behind a modal.
        GuestKeyboard.focus(app)
        app.typeText(input)
        var inputReachedDraft = false
        var screen = ""
        let inputDeadline = Date().addingTimeInterval(30)
        while Date() < inputDeadline {
            screen = text(app)
            if shows(input, in: screen) {
                inputReachedDraft = true
                break
            }
            usleep(1_000_000)
        }
        if !inputReachedDraft {
            print("[GuestScreen] no draft input \"\(input)\"; the terminal last showed:\n\(screen)")
        }
        XCTAssertTrue(inputReachedDraft, "the composer did not accept draft input")
    }
}
