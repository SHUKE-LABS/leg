import Foundation
import XCTest
import notify
@testable import LegHost

/// The lifecycle of the guest session.
///
/// The test drives the machine with a host it controls, so the gate of the
/// lifecycle is checked without a guest: two starts must not run two chains,
/// an interruption must release the session exactly once, and a retry must
/// run a new chain.
@MainActor
final class GuestHostLifecycleTests: XCTestCase {
    /// The host the test drives the lifecycle with.
    ///
    /// The host counts the operations it is asked for and can hold the chain
    /// at a gate, so the test decides when the chain goes on.
    private final class FakeHost: GuestHostLifecycleDelegate {
        var prepares = 0
        var provisions = 0
        var boots = 0
        var sessions = 0
        var teardowns = 0
        var persistedTrails = 0
        /// Called when the session started.
        var onSessionStarted: (() -> Void)?
        /// The gate the chain waits at, when the test set one.
        var gate: Gate?
        /// Whether the first operation fails.
        var fails = false
        /// Whether the release of the session fails.
        var releaseFails = false
        /// The gate that can hold resource release while a retry is requested.
        var teardownGate: Gate?

        func prepareHost() async throws {
            prepares += 1
            if fails {
                throw GuestHostError(message: "the host could not start")
            }
            await gate?.wait()
        }

        func provisionGuest() async throws {
            provisions += 1
            await gate?.wait()
        }

        func bootGuest() async throws {
            boots += 1
            await gate?.wait()
        }

        func startGuestSession() async throws {
            sessions += 1
            await gate?.wait()
            // The callback fires once, so a second chain does not fulfil the
            // same expectation twice.
            let callback = onSessionStarted
            onSessionStarted = nil
            callback?()
        }

        func teardownGuest() async throws {
            teardowns += 1
            await teardownGate?.wait()
            if releaseFails {
                throw GuestHostError(message: "the guest of the session did not stop")
            }
        }

        func persistGuestTrail() async {
            persistedTrails += 1
        }
    }

    /// The gate the chain of the test waits at.
    ///
    /// The gate holds the chain until the test opens it, so the test can
    /// interrupt a chain that is still running. A cancelled chain lets the
    /// gate go as well, so the chain can unwind instead of hanging in the
    /// gate while the interruption waits for it.
    private final class Gate {
        private let lock = NSLock()
        private var waiters: [CheckedContinuation<Void, Never>] = []
        private var isOpen = false
        private var isCancelled = false

        /// Lets every waiter go on.
        func open() {
            lock.lock()
            isOpen = true
            let waiting = waiters
            waiters = []
            lock.unlock()
            for waiter in waiting {
                waiter.resume()
            }
        }

        /// Waits until the gate is open.
        func wait() async {
            await withTaskCancellationHandler {
                await withCheckedContinuation { continuation in
                    lock.lock()
                    if isOpen || isCancelled {
                        lock.unlock()
                        continuation.resume()
                        return
                    }
                    waiters.append(continuation)
                    lock.unlock()
                }
            } onCancel: {
                self.lock.lock()
                self.isCancelled = true
                let waiting = self.waiters
                self.waiters = []
                self.lock.unlock()
                for waiter in waiting {
                    waiter.resume()
                }
            }
        }
    }

    /// Two starts run one chain.
    func testTwoStartsRunOneChain() async throws {
        let host = FakeHost()
        let lifecycle = GuestHostLifecycle()
        lifecycle.delegate = host
        let started = expectation(description: "the session started")
        host.onSessionStarted = { started.fulfill() }

        lifecycle.start()
        lifecycle.start()

        await fulfillment(of: [started], timeout: 5)
        // A second chain would have time to start here.
        try await Task.sleep(nanoseconds: 200_000_000)

        XCTAssertEqual(host.prepares, 1)
        XCTAssertEqual(host.provisions, 1)
        XCTAssertEqual(host.boots, 1)
        XCTAssertEqual(host.sessions, 1)
        XCTAssertEqual(lifecycle.state, .running)
    }

    /// A start after the session is up does not run a second chain.
    func testAStartAfterTheSessionIsUpIsRefused() async throws {
        let host = FakeHost()
        let lifecycle = GuestHostLifecycle()
        lifecycle.delegate = host
        let started = expectation(description: "the session started")
        host.onSessionStarted = { started.fulfill() }

        lifecycle.start()
        await fulfillment(of: [started], timeout: 5)
        lifecycle.start()
        try await Task.sleep(nanoseconds: 200_000_000)

        XCTAssertEqual(host.sessions, 1)
        XCTAssertEqual(lifecycle.state, .running)
    }

    /// An interruption releases the session once and writes the trail out.
    func testAnInterruptionReleasesTheSessionOnce() async throws {
        let host = FakeHost()
        let lifecycle = GuestHostLifecycle()
        lifecycle.delegate = host
        let started = expectation(description: "the session started")
        host.onSessionStarted = { started.fulfill() }

        lifecycle.start()
        await fulfillment(of: [started], timeout: 5)

        await lifecycle.interrupt()
        XCTAssertEqual(host.teardowns, 1)
        XCTAssertEqual(host.persistedTrails, 1)
        XCTAssertEqual(lifecycle.state, .interrupted)

        // A second interruption releases nothing a second time.
        await lifecycle.interrupt()
        XCTAssertEqual(host.teardowns, 1)
        XCTAssertEqual(host.persistedTrails, 1)
    }

    /// An interruption of a chain that is still running releases the session
    /// once, and the chain does not go on.
    func testAnInterruptionOfARunningChainStopsTheChain() async throws {
        let host = FakeHost()
        let gate = Gate()
        host.gate = gate
        let lifecycle = GuestHostLifecycle()
        lifecycle.delegate = host

        lifecycle.start()
        // The chain waits in the first operation.
        try await Task.sleep(nanoseconds: 100_000_000)
        XCTAssertEqual(host.prepares, 1)
        XCTAssertEqual(host.provisions, 0)

        await lifecycle.interrupt()
        gate.open()
        try await Task.sleep(nanoseconds: 200_000_000)

        XCTAssertEqual(host.teardowns, 1)
        XCTAssertEqual(host.persistedTrails, 1)
        XCTAssertEqual(lifecycle.state, .interrupted)
        // The chain did not go on: the operations after the gate never ran.
        XCTAssertEqual(host.provisions, 0)
        XCTAssertEqual(host.sessions, 0)
    }

    /// A retry after an interruption runs a new chain.
    func testARetryAfterAnInterruptionRunsANewChain() async throws {
        let host = FakeHost()
        let lifecycle = GuestHostLifecycle()
        lifecycle.delegate = host
        let started = expectation(description: "the session started")
        host.onSessionStarted = { started.fulfill() }

        lifecycle.start()
        await fulfillment(of: [started], timeout: 5)
        await lifecycle.interrupt()

        let retried = expectation(description: "the session started again")
        host.onSessionStarted = { retried.fulfill() }
        lifecycle.retry()
        await fulfillment(of: [retried], timeout: 5)

        XCTAssertEqual(host.sessions, 2)
        XCTAssertEqual(lifecycle.state, .running)

        await lifecycle.interrupt()
        XCTAssertEqual(host.teardowns, 2)
    }

    /// A retry requested while a failure is releasing resources starts after
    /// that release, rather than being lost to the lifecycle gate.
    func testARetryDuringFailureReleaseRunsAfterTheRelease() async throws {
        let host = FakeHost()
        host.fails = true
        let teardownGate = Gate()
        host.teardownGate = teardownGate
        let lifecycle = GuestHostLifecycle()
        lifecycle.delegate = host

        lifecycle.start()
        try await Task.sleep(nanoseconds: 100_000_000)
        XCTAssertEqual(host.prepares, 1)
        XCTAssertEqual(host.teardowns, 1)
        XCTAssertEqual(lifecycle.state, .failed)

        lifecycle.retry()
        XCTAssertEqual(host.prepares, 1, "the retry started before release")
        teardownGate.open()
        try await Task.sleep(nanoseconds: 200_000_000)

        XCTAssertEqual(host.prepares, 2, "the queued retry was lost")
        XCTAssertEqual(host.teardowns, 2)
        XCTAssertEqual(lifecycle.state, .failed)
    }

    /// A retry before anything ran is refused.
    func testARetryBeforeAnythingRanIsRefused() async throws {
        let host = FakeHost()
        let lifecycle = GuestHostLifecycle()
        lifecycle.delegate = host

        lifecycle.retry()
        try await Task.sleep(nanoseconds: 100_000_000)

        XCTAssertEqual(host.prepares, 0)
        XCTAssertEqual(lifecycle.state, .idle)
    }

    /// An interruption of a machine that never ran changes nothing.
    func testAnInterruptionOfAnIdleMachineChangesNothing() async throws {
        let host = FakeHost()
        let lifecycle = GuestHostLifecycle()
        lifecycle.delegate = host

        let interrupted = await lifecycle.interrupt()

        XCTAssertFalse(interrupted, "a machine that never ran was interrupted")
        XCTAssertEqual(lifecycle.state, .idle)
        XCTAssertEqual(host.teardowns, 0)
        XCTAssertEqual(host.persistedTrails, 0)
    }

    /// An interruption after a failure keeps the failure.
    func testAnInterruptionAfterAFailureKeepsTheFailure() async throws {
        let host = FakeHost()
        host.fails = true
        let lifecycle = GuestHostLifecycle()
        lifecycle.delegate = host

        lifecycle.start()
        try await Task.sleep(nanoseconds: 200_000_000)
        XCTAssertEqual(lifecycle.state, .failed)

        let interrupted = await lifecycle.interrupt()

        XCTAssertFalse(interrupted, "a failed machine was interrupted")
        XCTAssertEqual(lifecycle.state, .failed)
        // The failure released the session once, and the interruption did
        // not release it a second time.
        XCTAssertEqual(host.teardowns, 1)
        XCTAssertEqual(host.persistedTrails, 0)
    }

    /// A callback of a chain that was stopped does not release the session
    /// of the chain that runs now.
    ///
    /// The callback of the guest that was stopped can arrive after the retry
    /// began. It must not tear down the new session.
    func testAStaleCallbackDoesNotEndTheNewSession() async throws {
        let host = FakeHost()
        let lifecycle = GuestHostLifecycle()
        lifecycle.delegate = host
        let started = expectation(description: "the session started")
        host.onSessionStarted = { started.fulfill() }

        lifecycle.start()
        await fulfillment(of: [started], timeout: 5)
        await lifecycle.interrupt()

        let retried = expectation(description: "the session started again")
        host.onSessionStarted = { retried.fulfill() }
        lifecycle.retry()
        await fulfillment(of: [retried], timeout: 5)

        // The callback of the chain that was stopped arrives late.
        let ended = await lifecycle.endSession(generation: lifecycle.generation - 1)

        XCTAssertFalse(ended, "a stale callback ended the new session")
        XCTAssertEqual(lifecycle.state, .running)
        XCTAssertEqual(host.teardowns, 1)
    }

    /// The reset control belongs to the launch.
    ///
    /// The first chain of a launch uses it, and a chain that starts again -
    /// a retry after an interruption - keeps the state of the run that was
    /// stopped.
    func testTheResetControlIsUsedOncePerLaunch() {
        var control = FixtureResetControl()

        XCTAssertTrue(control.consume(true), "the reset of the launch was not used")
        XCTAssertFalse(control.consume(true), "the reset was used a second time")
        XCTAssertFalse(control.consume(false), "a launch without the reset asked for one")
    }

    /// A slow start that is never released goes on at its limit.
    func testASlowStartWithoutAReleaseEndsAtItsLimit() async throws {
        let hold = SlowStartHold(name: "com.shukelabs.leg.tests.\(UUID().uuidString)")
        let start = ProcessInfo.processInfo.systemUptime

        let released = try await hold.wait(limit: 1)

        XCTAssertFalse(released, "a hold nobody released was released")
        XCTAssertGreaterThanOrEqual(ProcessInfo.processInfo.systemUptime - start, 1)
    }

    /// A release ends a wait that is under way.
    func testAReleaseEndsTheWaitOfASlowStart() async throws {
        let name = "com.shukelabs.leg.tests.\(UUID().uuidString)"
        let hold = SlowStartHold(name: name)
        let waiting = Task { try await hold.wait(limit: 60) }
        try await Task.sleep(nanoseconds: 300_000_000)

        XCTAssertEqual(notify_post(name), 0)

        let released = try await waiting.value
        XCTAssertTrue(released, "the release did not end the wait")
    }

    /// A release before the wait is not lost, and a chain that starts again
    /// does not wait for another one.
    func testAReleaseBeforeTheWaitCountsForEveryWait() async throws {
        let name = "com.shukelabs.leg.tests.\(UUID().uuidString)"
        let hold = SlowStartHold(name: name)
        XCTAssertEqual(notify_post(name), 0)

        let first = try await hold.wait(limit: 5)
        let second = try await hold.wait(limit: 0)

        XCTAssertTrue(first, "the early release was lost")
        XCTAssertTrue(second, "the second wait needed another release")
    }

    /// A cancelled start does not go on, neither after a release nor at the
    /// limit.
    func testACancelledWaitOfASlowStartThrows() async throws {
        for (isReleased, limit) in [(true, 60.0), (false, 0.0)] {
            let name = "com.shukelabs.leg.tests.\(UUID().uuidString)"
            let hold = SlowStartHold(name: name)
            if isReleased { XCTAssertEqual(notify_post(name), 0) }
            // The task shares the actor of the test, so it is cancelled before
            // it runs.
            let waiting = Task { try await hold.wait(limit: limit) }
            waiting.cancel()

            do {
                _ = try await waiting.value
                XCTFail("the cancelled wait returned, released: \(isReleased)")
            } catch is CancellationError {}
        }
    }

    func testTheGuestGetsTheOffsetOfThePhoneAsAPOSIXZone() throws {
        let rows = [
            ("Pacific/Auckland", "2026-01-15T00:00:00Z", "TZ=<+13>-13"),
            ("Pacific/Auckland", "2026-07-15T00:00:00Z", "TZ=<+12>-12"),
            ("Asia/Kolkata", "2026-01-15T00:00:00Z", "TZ=<+0530>-5:30"),
            ("America/St_Johns", "2026-01-15T00:00:00Z", "TZ=<-0330>3:30"),
            ("America/Los_Angeles", "2026-01-15T00:00:00Z", "TZ=<-08>8"),
            ("GMT", "2026-01-15T00:00:00Z", "TZ=<+00>-0"),
        ]
        for (name, text, expected) in rows {
            let zone = try XCTUnwrap(TimeZone(identifier: name), name)
            let date = try XCTUnwrap(BridgeValidation.parseRFC3339(text), text)
            XCTAssertEqual(GuestHostController.timeZoneVariable(zone, at: date), expected, name)
        }
    }

    /// The program arguments of a launch keep their order, and a control
    /// without its value is dropped.
    func testTheProgramArgumentsKeepTheirOrder() {
        let options = HostLaunchOptions.current(arguments: [
            "LegHost",
            "-leghost-program", "/usr/local/bin/leg-bridge",
            "-leghost-program-arg", "--help",
            "-leghost-program-arg", "-leghost-reset",
            "-leghost-program-script", "printf script",
            "-leghost-program-arg",
        ])

        XCTAssertEqual(options.program, "/usr/local/bin/leg-bridge")
        XCTAssertEqual(options.programArguments, ["--help", "-leghost-reset"])
        XCTAssertEqual(options.programScript, "printf script")
        XCTAssertEqual(HostLaunchOptions.current(arguments: ["LegHost"]).programArguments, [])
        XCTAssertNil(HostLaunchOptions.current(arguments: ["LegHost", "-leghost-program-script"]).programScript)

        let preservedScript = "request='{\"x\":1}'; printf '%s\\n' \"$request\""
        let encodedScript = Data(preservedScript.utf8).base64EncodedString()
        let encodedOptions = HostLaunchOptions.current(arguments: [
            "LegHost", "-leghost-program-script-base64", encodedScript,
        ])
        XCTAssertEqual(encodedOptions.programScript, preservedScript)
        XCTAssertNil(HostLaunchOptions.current(arguments: [
            "LegHost", "-leghost-program-script-base64", "not-base64",
        ]).programScript)
    }

    /// A session that could not be released is not retried.
    ///
    /// The guest of the session is still alive when the release fails, so
    /// another session must not run next to it. The interruption does not
    /// report a session that is still there as interrupted either: the host
    /// shows the failure of the release instead.
    func testASessionThatCouldNotBeReleasedIsNotRetried() async throws {
        let host = FakeHost()
        host.releaseFails = true
        let lifecycle = GuestHostLifecycle()
        lifecycle.delegate = host
        let started = expectation(description: "the session started")
        host.onSessionStarted = { started.fulfill() }

        lifecycle.start()
        await fulfillment(of: [started], timeout: 5)

        let interrupted = await lifecycle.interrupt()

        XCTAssertFalse(interrupted, "a session that could not be released was interrupted")
        XCTAssertEqual(lifecycle.state, .failed)
        XCTAssertEqual(host.teardowns, 1)

        // The retry is refused: the guest of the stopped session is still
        // alive, and a session must not run next to it.
        lifecycle.retry()
        try await Task.sleep(nanoseconds: 200_000_000)

        XCTAssertEqual(host.sessions, 1, "a session ran next to a guest that is still alive")
        XCTAssertEqual(lifecycle.state, .failed)
    }
}
