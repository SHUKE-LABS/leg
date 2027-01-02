import Foundation
import UIKit
import WebKit
#if DEBUG
import notify
#endif

/// The phases the guest host goes through.
enum GuestHostPhase: Equatable {
    case preparing
    /// The host needs a provider item before it may touch the guest root.
    case providerSetupRequired
    case provisioning
    case booting
    case running
    case exited(Int)
    case failed(String)
    /// The app went to the background while the session ran, so the session
    /// was stopped at the boundary of the host.
    case interrupted
}

/// The size the guest terminal has, in character cells.
struct GuestTerminalSize: Equatable {
    /// The smallest terminal the guest program works in.
    static let minimumColumns = 48
    static let minimumRows = 24

    var columns = 0
    var rows = 0

    var isEmpty: Bool { columns <= 0 || rows <= 0 }
}

/// The keys a terminal program reads, but the software keyboard cannot send.
///
/// The host offers them in a row above the terminal, so the guest program
/// can be driven without a hardware keyboard.
enum GuestTerminalKey {
    static let escape = "\u{1b}"
    static let tab = "\t"
    static let up = "\u{1b}[A"
    static let down = "\u{1b}[B"
    static let right = "\u{1b}[C"
    static let left = "\u{1b}[D"
    /// The interrupt.
    static let interrupt = "\u{3}"
    /// The send: the guest TUI submits the composer with Enter.
    static let submit = "\r"
}

/// The terminal the guest output is written to.
@MainActor
protocol GuestTerminalSink: AnyObject {
    func write(_ text: String)
    func reportSize()
}

/// A failure the host can show to the user.
struct GuestHostError: LocalizedError {
    let message: String

    var errorDescription: String? { message }
}

/// The launch controls of one run of the host.
///
/// Every control is DEBUG-only: a Release build reads no launch argument.
/// Provider overrides configure one run in memory; the separate provider-reset
/// control clears the host-owned item once for a UI test.
struct HostLaunchOptions {
    /// The fixture scenario, when the run is a fixture run.
    var fixtureScenario: LoopbackFixture.Scenario?
    /// The provider the run is configured for.
    var provider: HostProvider?
    /// Whether the run has no provider configuration at all.
    var hasNoProvider = false
    /// Whether a DEBUG test launch clears the persisted provider item first.
    var resetProvider = false
    /// Whether the run removes the guest root and imports it again.
    var resetGuest = false
    /// The guest program the session runs.
    var program = HostLaunchOptions.defaultProgram
    /// The program of the session API, which runs next to the guest TUI.
    var webProgram = HostLaunchOptions.webProgram
    /// The arguments the guest program gets after its own, in order.
    ///
    /// The control is DEBUG-only: the simulator tests start a program of the
    /// pinned bundle with arguments, such as `leg-bridge --help`.
    var programArguments: [String] = []
    /// A shell command the DEBUG fixture asks the host to run with `/bin/sh`.
    ///
    /// The `-c` argument is injected after the app launch arguments have been
    /// parsed because XCTest drops a bare `-c` from that boundary.
    var programScript: String?
#if DEBUG
    /// Whether DEBUG drives frequent host resizes while the guest runs.
    ///
    /// The simulator regression uses this to make the tty/pids lock ordering
    /// race reproducible without making a user rotate the device.
    var resizeRace = false
#endif
    /// Whether the run reports the runtime files as missing.
    var runtimeFilesMissing = false
    /// Whether the run reports the runtime files as corrupt.
    var runtimeFilesCorrupt = false
    /// Whether the run reports an architecture the guest cannot run on.
    var unsupportedArchitecture = false
    /// Whether the run reports the container as too small for the import.
    var lowStorage = false
    /// Whether the start of the guest waits for a `SlowStartHold`.
    ///
    /// The control is DEBUG-only: a test types while the guest starts, and
    /// neither a fast Mac nor a slow one may decide what comes first.
    var slowStart = false
    /// Whether the run resets the state of the fixture.
    var fixtureReset = false
    /// Whether the start directory of the session is missing.
    ///
    /// The control is DEBUG-only: the host imports a root without `/root`
    /// again before a session starts, so a test cannot remove the directory.
    var startDirectoryMissing = false
    /// Whether the run starts the session without the capability bridge.
    ///
    /// The control is DEBUG-only: the simulator tests check what the guest
    /// bridge answers when the host configured no transport.
    var bridgeOff = false
    /// The `ISH_BRIDGE_SOCKET_FAULT_*` bits the hook of the bridge endpoint
    /// takes in this run: `hold` fails the start after the runtime made the
    /// endpoint, `race` and `replace` put a socket the hook did not make at
    /// the endpoint before or after it made its own and fail the start,
    /// `cleanup-lookup` fails the lookup of the cleanup that follows, and
    /// `cleanup-retry` then puts such a socket at the endpoint and runs the
    /// cleanup again.
    ///
    /// The control is DEBUG-only: the simulator tests check that a failed
    /// start removes the endpoint it made and only that, or keeps its record
    /// of it.
    var bridgeEndpointFaults: Int32 = 0
    /// Whether the listener of the capability bridge fails its setup.
    ///
    /// The control is DEBUG-only: the simulator tests check that a listener
    /// that cannot start fails the session with `IOS_BRIDGE_LISTENER_ERROR`
    /// before the guest program starts.
    var bridgeListenerFailure = false
    /// Whether the run interrupts the session on its own.
    ///
    /// The control belongs to the simulator tests: they interrupt the
    /// session without the app going to the background, so the recovery of a
    /// stopped turn is tested on a run that does not wait for the
    /// activation of a simulator.
    var interruptAfterRequest = false
    /// Whether DEBUG should replace the Shortcuts confirmation and opener with
    /// the deterministic callback fixture used by the guest bridge UI test.
    var shortcutsFixture = false
    /// The scenario the image sources answer with instead of Photos, Files
    /// and the pasteboard.
    ///
    /// The control is DEBUG-only: the simulator tests cannot drive the
    /// system pickers.
    var imageFixture: FixtureImageAttachmentSources.Scenario?

    /// The guest program the host runs.
    static let defaultProgram = "/usr/local/bin/leg-tui"
    /// The guest program that is not there, for the runtime failure run.
    static let missingProgram = "/usr/local/bin/leg-missing-fixture-program"
    /// The provider program of the pinned bundle.
    static let legProgram = "/usr/local/bin/leg"
    /// The session API program of the pinned bundle.
    static let webProgram = "/usr/local/bin/leg-web"
    /// The supervisor program of the pinned bundle.
    static let supervisorProgram = "/usr/local/bin/leg-ui-supervisor"

    /// Whether the app opens on the terminal instead of the chat.
    ///
    /// The control is DEBUG-only and an environment variable, so the terminal
    /// tests set it once for all their launches.
    static var opensTerminal: Bool {
        #if DEBUG
        return ProcessInfo.processInfo.environment["LEGHOST_TERMINAL"] == "1"
        #else
        return false
        #endif
    }

    /// The fault bits of a comma-separated list of fault names.
    static func endpointFaults(_ names: String) -> Int32 {
        names.split(separator: ",").reduce(0) { faults, name in
            switch name {
            case "hold": return faults | Int32(ISH_BRIDGE_SOCKET_FAULT_HOLD)
            case "race": return faults | Int32(ISH_BRIDGE_SOCKET_FAULT_RACE)
            case "replace": return faults | Int32(ISH_BRIDGE_SOCKET_FAULT_REPLACE)
            case "cleanup-lookup": return faults | Int32(ISH_BRIDGE_SOCKET_FAULT_CLEANUP_LOOKUP)
            case "cleanup-retry": return faults | Int32(ISH_BRIDGE_SOCKET_FAULT_CLEANUP_RETRY)
            default: return faults
            }
        }
    }

    /// The options of the current run.
    static func current(arguments: [String] = ProcessInfo.processInfo.arguments) -> HostLaunchOptions {
        var options = HostLaunchOptions()
        var index = 0
        while index < arguments.count {
            let argument = arguments[index]
            var consumed = 1
            switch argument {
            #if DEBUG
            case "-leghost-program":
                if index + 1 < arguments.count {
                    options.program = arguments[index + 1]
                    consumed = 2
                }
            case "-leghost-reset":
                options.resetGuest = true
            case "-leghost-program-arg":
                if index + 1 < arguments.count {
                    options.programArguments.append(arguments[index + 1])
                    consumed = 2
                }
            case "-leghost-program-script":
                if index + 1 < arguments.count {
                    options.programScript = arguments[index + 1]
                    consumed = 2
                }
            case "-leghost-program-script-base64":
                if index + 1 < arguments.count {
                    let encoded = arguments[index + 1]
                    if let data = Data(base64Encoded: encoded),
                       let script = String(data: data, encoding: .utf8) {
                        options.programScript = script
                    }
                    consumed = 2
                }
            case "-leghost-resize-race":
                options.resizeRace = true
            case "-leghost-no-provider":
                options.hasNoProvider = true
            case "-leghost-provider-reset":
                options.resetProvider = true
            case "-leghost-provider":
                if index + 1 < arguments.count {
                    options.provider = HostProvider(rawValue: arguments[index + 1])
                    consumed = 2
                }
            case "-leghost-fixture":
                if index + 1 < arguments.count {
                    options.fixtureScenario = LoopbackFixture.Scenario(rawValue: arguments[index + 1])
                    consumed = 2
                }
            case "-leghost-runtime-failure":
                options.program = HostLaunchOptions.missingProgram
            case "-leghost-start-directory-missing":
                options.startDirectoryMissing = true
            case "-leghost-runtime-missing":
                options.runtimeFilesMissing = true
            case "-leghost-runtime-corrupt":
                options.runtimeFilesCorrupt = true
            case "-leghost-unsupported-architecture":
                options.unsupportedArchitecture = true
            case "-leghost-low-storage":
                options.lowStorage = true
            case "-leghost-slow-start":
                options.slowStart = true
            case "-leghost-fixture-reset":
                options.fixtureReset = true
            case "-leghost-interrupt-after-request":
                options.interruptAfterRequest = true
            case "-leghost-shortcuts-fixture":
                options.shortcutsFixture = true
            case "-leghost-image-fixture":
                if index + 1 < arguments.count {
                    options.imageFixture = FixtureImageAttachmentSources.Scenario(rawValue: arguments[index + 1])
                    consumed = 2
                }
            case "-leghost-bridge-off":
                options.bridgeOff = true
            case "-leghost-bridge-endpoint-failure":
                if index + 1 < arguments.count {
                    options.bridgeEndpointFaults = HostLaunchOptions.endpointFaults(arguments[index + 1])
                    consumed = 2
                }
            case "-leghost-bridge-listener-failure":
                options.bridgeListenerFailure = true
            #endif
            default:
                break
            }
            index += consumed
        }
        return options
    }
}

/// What the host did in one run.
///
/// The state holds counts and the fixture validation result. It carries no
/// request data and no credential, so it can be shown on the screen and read
/// by the tests.
struct HostState: Equatable {
    /// The number of times the guest root was provisioned.
    var provisions = 0
    /// The number of times the guest was booted.
    var boots = 0
    /// The number of times a guest session was started.
    var sessions = 0
    /// The number of times the loopback fixture was started.
    var listeners = 0
    /// The number of requests the durable ledger of the fixture holds.
    var requests = 0
    /// The HTTP statuses the fixture answered with, in order.
    var statuses: [Int] = []
    /// The fixture validation result.
    var validation = "none"
    /// The number of records the exchange trail of the guest holds.
    var trail = 0
    /// The number of tasks of the guest that run.
    ///
    /// The count is read when the session starts and when it stops, so it
    /// says whether the guest of a session is gone: a guest that was
    /// stopped does not run any more.
    var guestTasks = 0
    /// The state of the capability bridge listener: `off`, `listening`, or
    /// `closed`.
    var bridge = "off"
    /// The number of replies the bridge listener wrote.
    var bridgeReplies = 0
    /// The status of the most recent bridge replies, bounded for the screen
    /// diagnostic so a long-lived session cannot grow it without limit.
    var bridgeReplyStatuses: [String] = []
    /// The number of replies the bridge listener could not write: the guest
    /// was gone before the answer could reach it.
    var bridgeReplyErrors = 0
    /// What the install of the bundled Skill did.
    var skill = "none"
    /// Whether the endpoint hook still records an endpoint it made after the
    /// listener closed: `none` or `kept`.
    var endpoint = "none"
    /// The number of socket directories in the socket root of the bridge.
    var sockets = 0
    /// The number of stale socket directories the last listener start
    /// removed from the socket root.
    var swept = 0
    /// The number of images staged and waiting to be inserted.
    var attachments = 0
    /// The number of images handed to the guest in this run.
    var handoffs = 0

    /// The state as the tests read it.
    var summary: String {
        let statuses = self.statuses.isEmpty
            ? ""
            : self.statuses.map(String.init).joined(separator: ",")
        return "provision=\(provisions),boot=\(boots),session=\(sessions),requests=\(requests),"
            + "statuses=\(statuses),validation=\(validation),listener=\(listeners),trail=\(trail),"
            + "tasks=\(guestTasks),bridge=\(bridge),replies=\(bridgeReplies),"
            + "reply_statuses=\(bridgeReplyStatuses.joined(separator: ",")),"
            + "reply_errors=\(bridgeReplyErrors),skill=\(skill),"
            + "sockets=\(sockets),swept=\(swept),endpoint=\(endpoint),"
            + "attachments=\(attachments),handoffs=\(handoffs)"
    }
}

/// Keeps C strings alive for as long as the C structures that point at them.
final class CStringStorage {
    private var buffers: [UnsafeMutablePointer<CChar>] = []

    func cString(_ text: String) -> UnsafePointer<CChar> {
        let bytes = Array(text.utf8CString)
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: bytes.count)
        buffer.update(from: bytes, count: bytes.count)
        buffers.append(buffer)
        return UnsafePointer(buffer)
    }

    /// A copy of the bytes of `text` with a NUL at the end. The text may hold
    /// NUL characters itself, which is how the argument vector and the
    /// environment are passed to the kernel.
    func cBuffer(_ text: String) -> UnsafePointer<CChar> {
        var bytes = Array(text.utf8).map { CChar(bitPattern: $0) }
        bytes.append(0)
        let buffer = UnsafeMutablePointer<CChar>.allocate(capacity: bytes.count)
        buffer.update(from: bytes, count: bytes.count)
        buffers.append(buffer)
        return UnsafePointer(buffer)
    }

    deinit {
        for buffer in buffers {
            buffer.deallocate()
        }
    }
}

/// The pinned inputs, as they are written down in the manifest.
struct HostPins {
    struct Input {
        let name: String
        let url: String
        let filename: String
        let sha256: String
    }

    struct Compatibility {
        let bundleKind: String
        let legVersion: String
        let target: String
        let architecture: String
        let os: String
        let libc: String
        let alpineRelease: String
        let dockerPlatform: String
    }

    let inputs: [Input]
    let compatibility: Compatibility

    /// Reads the pin manifest that ships in the app bundle.
    static func load() throws -> HostPins {
        guard let url = Bundle.main.url(forResource: "PinnedInputs", withExtension: "plist"),
              let data = try? Data(contentsOf: url),
              let plist = try? PropertyListSerialization.propertyList(from: data, format: nil) as? [String: Any],
              let rawInputs = plist["inputs"] as? [[String: Any]],
              let rawCompatibility = plist["compatibility"] as? [String: Any]
        else {
            throw GuestHostError(message: "The pinned input manifest is missing from the app bundle.")
        }

        let inputs = try rawInputs.map { entry -> Input in
            guard let name = entry["name"] as? String,
                  let url = entry["url"] as? String,
                  let filename = entry["filename"] as? String,
                  let sha256 = entry["sha256"] as? String
            else {
                throw GuestHostError(message: "The pinned input manifest has an incomplete entry.")
            }
            return Input(name: name, url: url, filename: filename, sha256: sha256)
        }
        guard inputs.count == Int(GUEST_INPUT_COUNT) else {
            throw GuestHostError(message: "The pinned input manifest does not list both guest inputs.")
        }

        func value(_ key: String) throws -> String {
            guard let text = rawCompatibility[key] as? String else {
                throw GuestHostError(message: "The pinned input manifest has no \(key).")
            }
            return text
        }

        let compatibility = Compatibility(
            bundleKind: try value("bundle_kind"),
            legVersion: try value("leg_version"),
            target: try value("target"),
            architecture: try value("architecture"),
            os: try value("os"),
            libc: try value("libc"),
            alpineRelease: try value("alpine_release"),
            dockerPlatform: try value("docker_platform"))
        return HostPins(inputs: inputs, compatibility: compatibility)
    }

    /// The file of a pinned input in the app bundle.
    static func embeddedInputURL(named filename: String) throws -> URL {
        guard let url = Bundle.main.url(forResource: filename, withExtension: nil,
                                        subdirectory: "PinnedInputs")
                ?? Bundle.main.url(forResource: filename, withExtension: nil) else {
            throw GuestHostError(message: "The pinned input \(filename) is missing from the app bundle.")
        }
        return url
    }

    /// Runs `body` with the pins in the shape the provisioner expects.
    func withCPins<R>(_ body: (UnsafePointer<guest_pins>) -> R) -> R {
        let storage = CStringStorage()
        var cInputs = inputs.map { input in
            guest_pinned_input(name: storage.cString(input.name),
                               url: storage.cString(input.url),
                               filename: storage.cString(input.filename),
                               sha256: storage.cString(input.sha256))
        }
        var cCompatibility = guest_compatibility(
            bundle_kind: storage.cString(compatibility.bundleKind),
            leg_version: storage.cString(compatibility.legVersion),
            target: storage.cString(compatibility.target),
            architecture: storage.cString(compatibility.architecture),
            os: storage.cString(compatibility.os),
            libc: storage.cString(compatibility.libc),
            alpine_release: storage.cString(compatibility.alpineRelease),
            docker_platform: storage.cString(compatibility.dockerPlatform))
        var cPins = guest_pins(inputs: nil, compatibility: nil)
        return withExtendedLifetime(storage) {
            cInputs.withUnsafeMutableBufferPointer { inputBuffer in
                withUnsafePointer(to: &cCompatibility) { compatibilityPointer in
                    cPins.inputs = UnsafePointer(inputBuffer.baseAddress!)
                    cPins.compatibility = compatibilityPointer
                    return withUnsafePointer(to: &cPins) { body($0) }
                }
            }
        }
    }
}

/// Turns the bytes the guest wrote into the string the terminal expects.
///
/// hterm decodes the string it receives as UTF-8, so every byte has to reach
/// the terminal as one character with the same value. The bytes are therefore
/// kept as they are and not decoded here.
enum GuestOutputText {
    static func latin1(_ bytes: [UInt8]) -> String {
        String(bytes: bytes, encoding: .isoLatin1) ?? ""
    }
}

/// The context of the exit callback of the runtime.
///
/// The callback of the runtime is a C function pointer and cannot capture
/// anything, so the chain the callback belongs to travels with it in the
/// context of the callback.
private final class GuestExitContext {
    /// The host the callback reports to.
    unowned let controller: GuestHostController
    /// The chain the callback belongs to.
    let generation: Int

    init(controller: GuestHostController, generation: Int) {
        self.controller = controller
        self.generation = generation
    }
}

/// The flag that tells the output thread of a session to leave its loop.
///
/// The flag is a box of its own, so the thread of an earlier session cannot
/// see the flag of a later one and keeps on reading the ring buffer.
private final class GuestOutputFlag {
    private let lock = NSLock()
    private var running = true

    var isRunning: Bool {
        lock.lock()
        defer { lock.unlock() }
        return running
    }

    func stop() {
        lock.lock()
        running = false
        lock.unlock()
    }
}

/// The one-time reset control of the fixture.
///
/// The control belongs to the launch: the first chain of the process uses
/// it, and a chain that starts again - a retry after an interruption - keeps
/// the catalog, the trail and the ledger of the run that was stopped. The
/// evidence of a stopped turn is not thrown away by a retry.
struct FixtureResetControl {
    /// Whether the control was already used by this process.
    private var isUsed = false

    /// Whether the next chain resets the state of the fixture.
    ///
    /// The control is used once: the first chain that asks for it gets it,
    /// every later chain does not.
    mutating func consume(_ requested: Bool) -> Bool {
        guard requested, !isUsed else { return false }
        isUsed = true
        return true
    }
}

#if DEBUG
/// Holds the start of the guest until a UI test releases it.
///
/// The test runs in another process of the same simulator, so the release is
/// a Darwin notification. One release counts for every later wait.
@MainActor
final class SlowStartHold {
    /// The notification that releases the hold. `ChatUITests` posts the same
    /// name.
    static let releaseName = "com.shukelabs.leg.slow-start.release"
    /// The time after which a start without a release goes on.
    static let limit: TimeInterval = 120

    private let token: Int32
    private var isReleased = false

    /// Registers for the release. Only a post after this call counts.
    init(name: String = SlowStartHold.releaseName) {
        var token: Int32 = -1
        notify_register_check(name, &token)
        // The first check of a token reports a post that did not happen.
        var ignored: Int32 = 0
        notify_check(token, &ignored)
        self.token = token
    }

    deinit {
        notify_cancel(token)
    }

    /// Waits for the release, but not longer than `limit`, and returns
    /// whether it came. A cancelled wait throws, even after a release.
    @discardableResult
    func wait(limit: TimeInterval = SlowStartHold.limit) async throws -> Bool {
        let deadline = ProcessInfo.processInfo.systemUptime + limit
        while true {
            try Task.checkCancellation()
            var posted: Int32 = 0
            notify_check(token, &posted)
            if posted != 0 { isReleased = true }
            if isReleased { return true }
            if ProcessInfo.processInfo.systemUptime >= deadline { return false }
            try await Task.sleep(nanoseconds: 100_000_000)
        }
    }
}
#endif

/// The guest host: it provisions the pinned root, boots the vendored iSH
/// runtime and keeps the terminal in sync with the guest.
@MainActor
final class GuestHostController: NSObject, ObservableObject, WKScriptMessageHandler,
                                 GuestHostLifecycleDelegate {
    @Published private(set) var phase: GuestHostPhase = .preparing
    @Published private(set) var detail: String = ""
    @Published private(set) var reusedVerifiedRoot = false
    /// The size the guest terminal was told about, in character cells.
    @Published private(set) var terminalSize = GuestTerminalSize()
    /// What the host did in this run.
    @Published private(set) var state = HostState()
    /// The images staged for the running session, in the order they were
    /// picked.
    @Published private(set) var attachments: [StagedImageAttachment] = []
    /// The small previews of the staged images, by id.
    @Published private(set) var attachmentPreviews: [String: UIImage] = [:]
    /// What the last image action did, or what to do next.
    @Published private(set) var attachmentStatus = ""
    /// Whether a picker or a paste is reading an image.
    @Published private(set) var isAcquiringAttachment = false
    /// The image whose handoff waits for the receiver.
    @Published private(set) var insertingAttachment: String?
    /// Whether the terminal is in front of the chat.
    @Published var showsTerminal = HostLaunchOptions.opensTerminal {
        didSet {
            // The hidden field of the terminal must not keep the keyboard.
            UIApplication.shared.sendAction(#selector(UIResponder.resignFirstResponder),
                                            to: nil, from: nil, for: nil)
        }
    }
    /// Whether a provider was saved that the running guest does not use yet.
    private(set) var hasNewProvider = false

    /// The stable diagnostic the host shows when the guest runtime cannot run
    /// the guest program.
    nonisolated static let runtimeErrorDiagnostic = "IOS_GUEST_RUNTIME_ERROR"
    /// The stable diagnostic the host shows when the system interrupted the
    /// session.
    nonisolated static let interruptionDiagnostic = "IOS_SESSION_INTERRUPTED"
    /// The stable diagnostic the host shows when the guest of a session did
    /// not stop.
    ///
    /// The session is not released then, and no other session starts: a guest
    /// that is still alive would run next to the session that comes next.
    nonisolated static let sessionNotStoppedDiagnostic = "IOS_SESSION_NOT_STOPPED"
    /// The stable diagnostic the host shows when the capability bridge
    /// listener or its guest endpoint could not be set up.
    nonisolated static let bridgeListenerDiagnostic = BridgeListenerError.diagnostic

    /// The machine that runs the chain of operations of one session.
    private let lifecycle = GuestHostLifecycle()

    private weak var sink: GuestTerminalSink?
    private let outputSignal = DispatchSemaphore(value: 0)
    private var outputThread: Thread?
    /// The flag of the thread that drains the guest output.
    private var outputFlag: GuestOutputFlag?
    /// The signal the thread of the output gives when it left its loop.
    ///
    /// The teardown waits for it, so the thread of a session that was
    /// stopped does not read the ring of the runtime while the next session
    /// runs.
    private var outputFinished: DispatchSemaphore?
#if DEBUG
    /// The bounded DEBUG-only host resize loop used by the tty lock regression.
    private var resizeRaceTask: Task<Void, Never>?
    /// The hold of a slow start. It is made with the host, so it exists before
    /// the first screen a test can act on.
    private let slowStartHold: SlowStartHold?
#endif
    private var terminalReady = false
    /// The output the guest produced before the terminal was ready. It is
    /// written to the terminal as soon as it loads, so the first screen of
    /// the guest program is not lost.
    private var pendingOutput = ""

    /// Whether the size changed and the guest wrote nothing since then.
    private var repeatsSizeAfterOutput = false

    /// The time after which the host repeats the report of a size.
    private static let sizeRepeatDelay: TimeInterval = 1

    /// The launch controls of this run.
    private var options: HostLaunchOptions
    /// The controls a test gave this host instead of the ones of the launch.
    private let fixedOptions: HostLaunchOptions?

    /// The session API of the guest.
    let sessionService = GuestSessionService()
    /// The client of the session API. It stays valid when the session starts
    /// again.
    var sessionClient: GuestSessionClient { GuestSessionClient(service: sessionService) }

    /// The host-owned list of exact Shortcuts the guest may invoke.
    private(set) lazy var shortcutRegistry: ShortcutRegistrationStore = {
        #if DEBUG
        if options.fixtureScenario == .chat && options.shortcutsFixture {
            let suite = "LegHost.ChatShortcutFixture"
            let defaults = UserDefaults(suiteName: suite)!
            defaults.removePersistentDomain(forName: suite)
            return ShortcutRegistrationStore(defaults: defaults)
        }
        #endif
        return ShortcutRegistrationStore()
    }()
    /// The native adapter behind the fixed capability bridge.
    private lazy var shortcutsAdapter: ShortcutsAdapter = {
        #if DEBUG
        guard options.shortcutsFixture else {
            return ShortcutsAdapter(registry: shortcutRegistry)
        }
        return ShortcutsAdapter(
            registry: shortcutRegistry,
            opener: { [weak self] url in
                guard let self,
                      let callback = Self.shortcutsFixtureCallback(from: url) else {
                    return false
                }
                Task { @MainActor [weak self] in
                    self?.handleOpenURL(callback)
                }
                return true
            })
        #else
        return ShortcutsAdapter(registry: shortcutRegistry)
        #endif
    }()
    /// Holds the interruption back while a question to the user or an approved
    /// Shortcut run is pending.
    private lazy var shortcutHold: ShortcutBackgroundHold = ShortcutBackgroundHold(
        interrupt: { [weak self] in await self?.interruptSession() })
    /// Whether the run still has to interrupt the session on its own.
    ///
    /// The control is the one of the simulator tests: the run stops the
    /// session as soon as the fixture accepts the request of the turn, so the
    /// recovery of a stopped turn is tested without the app going to the
    /// background.
    private var interruptsOnItsOwn = false

    /// Whether the run is a fixture run.
    ///
    /// A fixture run offers the send control on the screen, so a test sends
    /// the composer with one tap.
    var isFixtureRun: Bool { options.fixtureScenario != nil }
    /// The provider configuration this run uses.
    private var configuration: ProviderConfiguration?
    /// The pins of the guest inputs this run uses.
    private var pins: HostPins?
    /// The root the guest runs in.
    private var activeRoot = ""
    /// The name servers of the guest, once the runtime is booted.
    private var nameServers: GuestNameServers?
    /// The loopback fixture, in a fixture run.
    private var fixture: LoopbackFixture?
    /// The durable ledger of the requests the fixture accepted.
    private var ledger: FixtureRequestLedger?
    /// The one-time reset control of the fixture.
    ///
    /// The control belongs to the launch: the first chain of the process
    /// uses it, and a chain that starts again keeps the state of the run
    /// that was stopped.
    private var fixtureReset = FixtureResetControl()
    /// The one-time provider reset control of a DEBUG UI test launch.
    private var providerReset = FixtureResetControl()
    /// Whether the current controller cleared the persisted item.
    private var providerWasCleared = false
    /// Whether the chain of this run resets the state of the fixture.
    private var resetsFixtureState = false
    /// The file the raw terminal output is written to, in a fixture run.
    private var transcriptHandle: FileHandle?
    /// The watcher of the guest's exchange trail, in a fixture run.
    private var trailWatcher: DispatchSourceTimer?
    /// The context of the exit callback of the runtime.
    private var exitContext: GuestExitContext?
    /// The capability bridge listener of the running session.
    private var bridgeListener: BridgeListener?
    /// The staging of the images picked for the running session.
    private var attachmentStore: ImageAttachmentStore?
    /// The guest directory the images of the running session are handed
    /// through; nil when the session has none.
    private var attachmentHandoff: ImageAttachmentHandoff?
    /// Where images are read from.
    private lazy var attachmentSources: ImageAttachmentSources = {
        #if DEBUG
        if let scenario = options.imageFixture {
            return FixtureImageAttachmentSources(scenario: scenario)
        }
        #endif
        return LiveImageAttachmentSources(documents: LiveDocumentPresenter())
    }()

    /// The environment every guest session gets.
    private static let baseEnvironment = [
        "TERM=xterm-256color",
        "HOME=/root",
        "PATH=/usr/local/bin:/usr/bin:/bin",
        "SHELL=/bin/sh",
    ]

    /// The values a fixture run pins, so the turn is deterministic.
    ///
    /// The zero retry budget makes the number of provider requests the same
    /// on every run, and the short timeouts keep a stuck turn from outliving
    /// the test.
    private static let fixtureEnvironment = [
        "LEG_MAX_TOKENS=256",
        "LEG_MAX_TOOL_ROUNDS=1",
        "LEG_MAX_RETRIES=0",
        "LEG_RETRY_BASE_DELAY_MS=0",
        "LEG_TIMEOUT_SECS=5",
        "LEG_STREAM_IDLE_TIMEOUT_SECS=5",
        "LEG_BASH_TIMEOUT_SECS=5",
        "LEG_EVENT_LOG=/tmp/leg-ios-fixture/exchange.jsonl",
        "NO_COLOR=1",
    ]

    init(launchOptions: HostLaunchOptions? = nil) {
        let launchControls = launchOptions ?? HostLaunchOptions.current()
        fixedOptions = launchOptions
        options = launchControls
        #if DEBUG
        slowStartHold = launchControls.slowStart ? SlowStartHold() : nil
        #endif
        super.init()
    }

    // MARK: - Lifecycle

    /// Provisions the guest and starts the session.
    func start() {
        lifecycle.delegate = self
        lifecycle.start()
    }

    /// Starts the session again after a failure, a stop or an interruption.
    ///
    /// The turn that was running is not sent again: the guest program is
    /// started from the state it kept, and the user sends the turn again.
    func retry() {
        lifecycle.delegate = self
        lifecycle.retry()
    }

    /// Starts the guest again because the chat needs it.
    ///
    /// A guest that runs is interrupted first; the root view then starts it
    /// again, as it does after the background.
    func restartForChat() {
        switch phase {
        case .running: Task { await interruptSession() }
        case .exited, .failed: retry()
        default: break
        }
    }

    /// The values the provider form should show without writing them anywhere.
    var providerDraft: ProviderConfigurationDraft {
        if !providerWasCleared,
           let saved = try? ProviderConfigurationStore.load(
               providerOverride: nil,
               hasNoProvider: false) {
            return ProviderConfigurationDraft(configuration: saved)
        }
        if !providerWasCleared, let configuration {
            return ProviderConfigurationDraft(configuration: configuration)
        }
        return .empty
    }

    /// Validates and persists a provider form.
    ///
    /// When the first launch stopped at the setup boundary, the normal
    /// lifecycle retry reads the item again and continues through preflight.
    func saveProviderConfiguration(_ draft: ProviderConfigurationDraft) throws {
        _ = try ProviderConfigurationStore.save(draft)
        providerWasCleared = false
        switch phase {
        case .providerSetupRequired:
            retry()
        case .failed(let message) where message.hasPrefix("IOS_PROVIDER_CONFIG_UNSUPPORTED"):
            retry()
        default:
            // The chat starts the guest again before the next prompt.
            hasNewProvider = true
        }
    }

    /// Removes the persisted provider item. A running guest keeps its already
    /// loaded configuration until the next launch.
    func clearProviderConfiguration() throws {
        try ProviderConfigurationStore.clear()
        providerWasCleared = true
    }

    /// Saves one exact Shortcut registration and its declared input kind.
    func saveShortcutRegistration(name: String, inputKind: ShortcutInputKind) throws {
        try shortcutRegistry.save(name: name, inputKind: inputKind)
    }

    /// Removes one exact Shortcut registration.
    func removeShortcutRegistration(name: String) throws {
        try shortcutRegistry.remove(name: name)
    }

    /// Routes an x-callback URL back to the pending native Shortcut request.
    func handleOpenURL(_ url: URL) {
        // iOS delivers the URL before the scene is active again.
        shortcutHold.cameForward()
        shortcutsAdapter.handleCallback(url)
    }

    /// The app went to the background.
    ///
    /// The session is interrupted, at once or, while an approved Shortcut run
    /// is pending, when that run ends without bringing the app back. An open
    /// question closes, and the guest gets that answer before the
    /// interruption.
    func handleBackground() {
        shortcutHold.enteredBackground()
        BridgeConfirmation.close(BridgeConfirmation.unavailable("the app went to the background"))
    }

    /// Asks the user whether an operation of the guest may run.
    private func ask(_ question: BridgeQuestion) async throws -> Bool {
        #if DEBUG
        // The fixture that returns a fixed result has no one to tap.
        if options.shortcutsFixture, options.fixtureScenario != .chat,
           question.capability == ShortcutsAdapter.capability {
            return try await shortcutHold.ask(question) { _ in true }
        }
        #endif
        return try await shortcutHold.ask(question) { try await BridgeConfirmation.ask($0) }
    }

    /// Interrupts the session.
    ///
    /// iOS does not run the guest in the background, so the session stops at
    /// a boundary the host controls: the chain is cancelled, the trail of the
    /// stopped turn is written out, and the runtime and the callbacks of the
    /// session are released exactly once.
    private func interruptSession() async {
        lifecycle.delegate = self
        // A run that never started, that failed or that stopped already
        // keeps the state it has: the interruption is only shown for a
        // session that was running.
        if await lifecycle.interrupt() {
            publishInterruption()
        }
    }

    /// The app came back to the foreground.
    ///
    /// The session stays where the interruption left it. The host shows the
    /// interrupted state and the trail of the stopped turn, and the user
    /// starts a new session with the retry control. The prompt of the turn
    /// that was running is not sent again.
    func handleForeground() {
        shortcutHold.cameForward()
        refreshFixtureState()
    }

    /// Shows the interruption of the session.
    private func publishInterruption() {
        phase = .interrupted
        detail = "\(Self.interruptionDiagnostic): the session was stopped when the app went to "
            + "the background. iOS does not run the guest in the background, so the turn that was "
            + "running was not finished and its prompt is not sent again. The exchange trail of "
            + "the stopped turn was kept with \(state.trail) records. Start the host again to "
            + "reopen the verified root."
    }

    // MARK: - The chain of the lifecycle

    /// Reads the configuration of the run and checks the device.
    ///
    /// The provider configuration is read before the host touches the guest
    /// root: a missing or an unsupported configuration has to be reported
    /// before anything is provisioned. The preflight runs next and reports
    /// the state of the device the same way.
    func prepareHost() async throws {
        phase = .preparing
        options = fixedOptions ?? HostLaunchOptions.current()
        // The reset control belongs to the launch: the first chain of the
        // process uses it, and a chain that starts again keeps the state of
        // the run that was stopped.
        resetsFixtureState = fixtureReset.consume(options.fixtureReset)
        if resetsFixtureState { ChatModel.forgetSession() }
        hasNewProvider = false
        #if DEBUG
        interruptsOnItsOwn = options.interruptAfterRequest
        #endif
        do {
            #if DEBUG
            if ProcessInfo.processInfo.arguments.contains("-leghost-chat-paste") {
                UIPasteboard.general.string = "chat clipboard"
            }
            try configureShortcutsFixtureIfNeeded()
            if providerReset.consume(options.resetProvider) {
                try ProviderConfigurationStore.clear()
            }
            #endif
            detail = "Reading the provider configuration"
            let configuration = try ProviderConfigurationStore.load(
                providerOverride: options.provider,
                hasNoProvider: options.hasNoProvider)
            if options.fixtureScenario == nil && configuration.baseURL.isEmpty {
                throw ProviderConfigurationError.missing
            }
            self.configuration = configuration

            detail = "Checking the guest runtime files"
            let pins: HostPins
            do {
                pins = try HostPins.load()
            } catch {
                // The manifest of the pins is one of the runtime files: a
                // manifest that cannot be read means the runtime files are
                // not there.
                throw HostPreflightDiagnostic.runtimeFilesMissing
            }
            try HostPreflight.check(HostPreflightProviders.live(options: options, pins: pins))
            self.pins = pins
            openLedger()
        } catch let error as ProviderConfigurationError where error == .missing {
            phase = .providerSetupRequired
            detail = error.localizedDescription ?? error.diagnostic
            throw error
        } catch {
            publishFailure(error)
            throw error
        }
    }

    #if DEBUG
    /// The exact registration used by the cross-boundary bridge fixture.
    private static let shortcutsFixtureName = "LegHost bridge fixture"

    /// The deterministic object returned by the fixture Shortcut callback.
    private static let shortcutsFixtureResult =
        "{\"count\":2,\"ok\":true,\"source\":\"ios-shortcuts-fixture\"}"

    /// Seeds the fixture registration without changing the production setup
    /// flow. The adapter still performs its normal exact-name lookup for every
    /// request.
    private func configureShortcutsFixtureIfNeeded() throws {
        guard options.shortcutsFixture, options.fixtureScenario != .chat,
              shortcutRegistry.registration(named: Self.shortcutsFixtureName) == nil else {
            return
        }
        try shortcutRegistry.save(name: Self.shortcutsFixtureName, inputKind: .json)
    }

    /// Converts the public success callback in the opened URL into the fixed
    /// callback a deterministic test Shortcut would return.
    private static func shortcutsFixtureCallback(from url: URL) -> URL? {
        guard let callbackString = URLComponents(url: url,
                                                 resolvingAgainstBaseURL: false)?
            .queryItems?.first(where: { $0.name == "x-success" })?.value,
              var callback = URLComponents(string: callbackString),
              callback.host == "success",
              callback.queryItems?.contains(where: { $0.name == "state" }) == true else {
            return nil
        }
        callback.queryItems = (callback.queryItems ?? [])
            .filter { $0.name != "result" }
            + [URLQueryItem(name: "result", value: shortcutsFixtureResult)]
        return callback.url
    }
    #endif

    /// Provisions the guest root.
    func provisionGuest() async throws {
        do {
            try resetGuestRootIfRequested()
            phase = .provisioning
            detail = "Verifying the pinned guest inputs"
            #if DEBUG
            try await slowStartHold?.wait()
            #endif
            guard let pins else {
                throw HostPreflightDiagnostic.runtimeFilesMissing
            }
            let provisioned = try await provisionRoot(pins)
            activeRoot = provisioned.activeRoot
            state.provisions += 1
            reusedVerifiedRoot = provisioned.reused
            detail = provisioned.reused ? "Reusing the verified guest root" : "Imported the guest root"
        } catch {
            publishFailure(error)
            throw error
        }
    }

    /// Boots the guest runtime and starts the fixture.
    func bootGuest() async throws {
        do {
            phase = .booting
            detail = "Booting the guest"
            if options.fixtureScenario != nil {
                // The guest appends its exchange trail to a file, so the
                // directory of the trail has to be there before the session
                // starts.
                try prepareFixtureState(root: activeRoot)
                watchExchangeTrail(root: activeRoot)
            }
            try await bootRuntime(root: activeRoot)
            await writeNameServers()
            state.boots += 1
            watchGuestExit()

            // The fixture is the provider the guest talks to. It starts after
            // the configuration is accepted and before the session, so the
            // guest reaches it from its first request.
            if let scenario = options.fixtureScenario, let configuration {
                try startFixture(scenario: scenario, configuration: configuration)
            }
        } catch {
            publishFailure(error)
            throw error
        }
    }

    /// Starts the guest session.
    func startGuestSession() async throws {
        do {
            try startBridge()
            publishShortcutSkill()
            installBundledSkill()
            beginAttachments()
            try await startSession()
            state.sessions += 1
            state.guestTasks = Int(guest_runtime_running_tasks())
            startSessionService()
            startOutputPump()
            phase = .running
            detail = reusedVerifiedRoot ? "Guest running (reused root)" : "Guest running"
        } catch {
            // A start that failed removed the guest endpoint already, in the
            // task context of the session.
            await stopBridge()
            publishFailure(error)
            throw error
        }
    }

    /// Ends the session and releases the runtime.
    ///
    /// The teardown runs exactly once per chain of the lifecycle: the
    /// callbacks of the runtime are detached, the thread of the output is
    /// joined, the guest of the session is stopped and waited for, the
    /// fixture and the watcher of the trail are stopped, and the runtime
    /// releases the terminal of the guest.
    ///
    /// The teardown fails when the thread of the output did not stop or when
    /// the guest of the session did not stop. A guest that is still alive
    /// would write to the trail of the guest and would run next to the
    /// session that comes next, so the session is not released then and no
    /// other session starts.
    func teardownGuest() async throws {
#if DEBUG
        await stopResizeRace()
#endif
        guest_runtime_set_output_notify(nil, nil)
        guest_runtime_set_exit_notify(nil, nil)
        exitContext = nil
        BridgeConfirmation.close(.cancelled)
        shortcutsAdapter.cancelAll()

        // A start of the session API that is under way ends first: a program
        // that starts after the kill below would outlive the session.
        await sessionService.stop()

        // The work of the bridge adapters ends before the guest does: a
        // picker or a copy of the session must not outlive it.
        bridgeListener?.beginShutdown()

        // The thread of the output is joined before the next session starts:
        // a late read of the ring of the runtime would show the text of the
        // session that was stopped in the terminal of the new one. The wait
        // is checked: a thread that did not stop keeps reading the ring of
        // the runtime.
        let pumpStopped = await stopOutputPump()

        // The guest of the session is killed before the fixture is stopped:
        // the kill is delivered before the guest runs another instruction,
        // so a guest that waits for the answer of the provider cannot write
        // to the trail of the guest anymore.
        guest_runtime_kill_guest()

        // The fixture is stopped in every case: a guest that is still alive
        // must not do provider work anymore. The connections of the fixture
        // are closed here, so a guest that waits for the answer of the
        // provider ends its wait.
        fixture?.stop()
        fixture = nil
        trailWatcher?.cancel()
        trailWatcher = nil

        // The guest of the session is stopped and waited for before the next
        // session starts: a guest that is still alive would write to the
        // trail of the guest and would run next to the session that comes
        // next.
        let guestStopped = await stopGuestSession()
        state.guestTasks = Int(guest_runtime_running_tasks())
        // The guest stopped, and the runtime removed the guest endpoint with
        // it: the mapping, the socket and the staging of the session go now.
        await stopBridge()
        endAttachments()

        guard pumpStopped, guestStopped else {
            let reason = pumpStopped
                ? "the guest of the session did not stop"
                : "the thread of the output of the guest did not stop"
            let error = GuestHostError(message: "\(Self.sessionNotStoppedDiagnostic): \(reason), "
                + "so the session is not released and no other session starts next to it.")
            publishFailure(error)
            throw error
        }

        // The output of the session that stopped belongs to that session: it
        // is cleared now that the guest and the thread of the output are
        // quiet, so the pump of the session that comes next does not read
        // the text of the session that was stopped.
        guest_runtime_clear_output()
        guest_runtime_shutdown()
    }

#if DEBUG
    /// Starts the DEBUG-only resize loop away from the main actor.
    private func startResizeRaceIfRequested() {
        guard options.resizeRace, resizeRaceTask == nil else { return }
        let deadline = Date().addingTimeInterval(45)
        resizeRaceTask = Task.detached(priority: .userInitiated) {
            var index = 0
            while !Task.isCancelled && Date() < deadline {
                let columns: Int32 = index.isMultiple(of: 2) ? 80 : 81
                let rows: Int32 = index.isMultiple(of: 2) ? 24 : 25
                _ = guest_runtime_resize(columns, rows)
                index += 1
                try? await Task.sleep(nanoseconds: 100_000)
            }
        }
    }

    /// Stops the resize loop before the runtime releases its tty.
    private func stopResizeRace() async {
        guard let task = resizeRaceTask else { return }
        resizeRaceTask = nil
        task.cancel()
        await task.value
    }
#endif

    /// Stops the thread of the output and waits for it to leave its loop.
    ///
    /// The result says whether the thread stopped. A thread that did not
    /// stop keeps reading the ring of the runtime, so the session is not
    /// released then.
    private func stopOutputPump() async -> Bool {
        let finished = outputFinished
        outputFlag?.stop()
        outputFlag = nil
        outputThread = nil
        outputFinished = nil
        guard let finished else { return true }
        return await withCheckedContinuation { (continuation: CheckedContinuation<Bool, Never>) in
            DispatchQueue.global(qos: .userInitiated).async {
                let result = finished.wait(timeout: .now() + .seconds(2))
                continuation.resume(returning: result == .success)
            }
        }
    }

    /// Stops the guest of the session and waits for it to end.
    ///
    /// The result says whether the guest stopped. A guest that is still
    /// alive writes to the trail of the guest and runs next to the session
    /// that comes next, so the session is not released then.
    private func stopGuestSession() async -> Bool {
        await withCheckedContinuation { (continuation: CheckedContinuation<Bool, Never>) in
            DispatchQueue.global(qos: .userInitiated).async {
                let status = guest_runtime_stop_session()
                continuation.resume(returning: status == 0)
            }
        }
    }

    /// Writes the trail of the session out.
    ///
    /// The trail of the guest lives in the guest root. It is copied into the
    /// test artifacts of the app container, so the trail of a turn that was
    /// interrupted is kept outside the guest root as well.
    func persistGuestTrail() async {
        guard let trail = exchangeTrailURL(), let data = try? Data(contentsOf: trail) else { return }
        state.trail = data.split(separator: 0x0A).count
        guard let destination = try? Self.persistedTrailURL() else { return }
        try? data.write(to: destination, options: .atomic)
    }

    /// Shows a failure of the run.
    private func publishFailure(_ error: Error) {
        // A failure that arrives after the interruption belongs to a chain
        // that was stopped: the session is gone, so the interruption stays
        // what the user is shown.
        guard phase != .interrupted else { return }
        let message = error.localizedDescription
        // The diagnostic of the guest runtime belongs in the terminal as
        // well: the guest program never ran, so the terminal is the only
        // place where the run can show what went wrong. The transcript of
        // a fixture run holds it as well.
        if message.contains(Self.runtimeErrorDiagnostic) || message.contains(Self.bridgeListenerDiagnostic) {
            writeToTerminal("\r\n\(message)\r\n")
        }
        phase = .failed(message)
        detail = message
    }

    // MARK: - Provisioning

    private struct Provisioned {
        let reused: Bool
        let activeRoot: String
    }

    private func provisionRoot(_ pins: HostPins) async throws -> Provisioned {
        let bundle = try HostPins.embeddedInputURL(named: pins.inputs[GUEST_INPUT_LEG_BUNDLE].filename)
        let alpine = try HostPins.embeddedInputURL(named: pins.inputs[GUEST_INPUT_ALPINE_ROOT].filename)
        guard let shortcutSkill = HostBundle.shortcutSkillURL else {
            throw GuestHostError(message: "The mobile Shortcut Skill is missing from the app bundle.")
        }
        let roots = try Self.rootsDirectory()

        return try await withCheckedThrowingContinuation { continuation in
            DispatchQueue.global(qos: .userInitiated).async {
                var result = guest_provision_result()
                var message = [CChar](repeating: 0, count: 1024)
                let status = pins.withCPins { pinsPointer in
                    bundle.path.withCString { bundlePointer in
                        alpine.path.withCString { alpinePointer in
                            roots.path.withCString { rootsPointer in
                                shortcutSkill.path.withCString { skillPointer in
                                    var provisionOptions = guest_provision_options(
                                        simulate_import_failure: false,
                                        shortcut_skill_path: skillPointer)
                                    return guest_provision(pinsPointer, bundlePointer, alpinePointer,
                                                           rootsPointer, &provisionOptions, &result,
                                                           &message, message.count)
                                }
                            }
                        }
                    }
                }
                guard status == Int32(GUEST_PROVISION_OK.rawValue) else {
                    let reason = String(cString: message)
                    continuation.resume(throwing: GuestHostError(
                        message: reason.isEmpty ? String(cString: guest_provision_status_string(status)) : reason))
                    return
                }
                let activeRoot = withUnsafeBytes(of: result.active_root) { raw -> String in
                    String(cString: raw.bindMemory(to: CChar.self).baseAddress!)
                }
                let skillError = withUnsafeBytes(of: result.skill_error) { raw -> String in
                    String(cString: raw.bindMemory(to: CChar.self).baseAddress!)
                }
                if !skillError.isEmpty {
                    NSLog("[LegHost] the Shortcut Skill was not restored: %@", skillError)
                }
                continuation.resume(returning: Provisioned(reused: result.reused, activeRoot: activeRoot))
            }
        }
    }

    private static func rootsDirectory() throws -> URL {
        let support = try FileManager.default.url(for: .applicationSupportDirectory, in: .userDomainMask,
                                                 appropriateFor: nil, create: true)
        let roots = support.appendingPathComponent("LegHost/roots", isDirectory: true)
        try FileManager.default.createDirectory(at: roots, withIntermediateDirectories: true)
        return roots
    }

    /// The directory the artifacts of a run are written to.
    static func testArtifactsDirectory() throws -> URL {
        let support = try FileManager.default.url(for: .applicationSupportDirectory, in: .userDomainMask,
                                                 appropriateFor: nil, create: true)
        let artifacts = support.appendingPathComponent("LegHost/test-artifacts", isDirectory: true)
        try FileManager.default.createDirectory(at: artifacts, withIntermediateDirectories: true)
        return artifacts
    }

    /// The file the trail of the session is written to.
    static func persistedTrailURL() throws -> URL {
        try testArtifactsDirectory().appendingPathComponent("exchange-trail.jsonl")
    }

    /// The file the durable ledger of the requests is written to.
    static func requestLedgerURL() throws -> URL {
        try testArtifactsDirectory().appendingPathComponent("request-ledger.jsonl")
    }

    /// Removes the provisioned root when the user asked for it in About, or
    /// when a test launch did.
    ///
    /// A runtime that booted keeps the root mounted until the process ends,
    /// so a retry after that leaves the root and the request alone.
    private func resetGuestRootIfRequested() throws {
        guard state.boots == 0 else { return }
        try GuestReset.perform(roots: Self.rootsDirectory(), sentPhotos: SentPhotoStore.standard.root,
                               forced: options.resetGuest)
    }

    /// Opens the durable ledger of the requests the fixture accepts.
    ///
    /// The ledger is cleared on the reset launch only. An ordinary relaunch
    /// counts on top of the requests of the run before it, so a run that
    /// starts again cannot hide a duplicate behind a fresh counter. A retry
    /// after an interruption is such a run: the requests of the turn that
    /// was stopped stay in the ledger.
    private func openLedger() {
        guard options.fixtureScenario != nil else { return }
        guard let url = try? Self.requestLedgerURL() else { return }
        let ledger = FixtureRequestLedger(url: url)
        if resetsFixtureState {
            try? ledger.clear()
        }
        self.ledger = ledger
        refreshFixtureState()
    }

    // MARK: - Runtime

    /// The state a fixture run starts from.
    ///
    /// The state the guest program keeps between runs is the catalog of the
    /// guest program, so it starts with a new draft, and the exchange
    /// trail of the last run. Both are removed on the reset launch only: an
    /// ordinary relaunch and a retry after an interruption keep the
    /// workspace and the trail of the run before them, so a session can be
    /// picked up where it stopped.
    private func prepareFixtureState(root: String) throws {
        let data = URL(fileURLWithPath: root).appendingPathComponent("data")
        let trailDirectory = data
            .appendingPathComponent("tmp")
            .appendingPathComponent("leg-ios-fixture")
        let trail = trailDirectory.appendingPathComponent("exchange.jsonl")
        if resetsFixtureState {
            let guestState = data
                .appendingPathComponent("root")
                .appendingPathComponent(".local")
                .appendingPathComponent("state")
                .appendingPathComponent("leg-ui")
            if FileManager.default.fileExists(atPath: guestState.path) {
                try FileManager.default.removeItem(at: guestState)
            }
            if FileManager.default.fileExists(atPath: trail.path) {
                try FileManager.default.removeItem(at: trail)
            }
        }
        // The guest appends to the trail file and does not make its
        // directory, so the directory is there before the session starts.
        try FileManager.default.createDirectory(at: trailDirectory, withIntermediateDirectories: true)
    }

    /// The trail of the exchange of the guest.
    private func exchangeTrailURL() -> URL? {
        guard !activeRoot.isEmpty else { return nil }
        return URL(fileURLWithPath: activeRoot)
            .appendingPathComponent("data")
            .appendingPathComponent("tmp")
            .appendingPathComponent("leg-ios-fixture")
            .appendingPathComponent("exchange.jsonl")
    }

    /// Watches the exchange trail of the guest for the failure of the turn.
    ///
    /// The guest program writes the trail as it goes, so the host sees the
    /// failure of a turn while the run is still going, and the number of
    /// records the trail holds. The watcher stops when it finds the failure,
    /// or when the run ends.
    private func watchExchangeTrail(root: String) {
        let trail = URL(fileURLWithPath: root)
            .appendingPathComponent("data")
            .appendingPathComponent("tmp")
            .appendingPathComponent("leg-ios-fixture")
            .appendingPathComponent("exchange.jsonl")
        let seen = GuestTrailCounter()
        // The watcher belongs to the chain it was made for: a record of the
        // trail of a session that was stopped belongs to a session that is
        // gone, and is not published in the session that runs now.
        let generation = lifecycle.generation
        let timer = DispatchSource.makeTimerSource(queue: DispatchQueue.global(qos: .utility))
        timer.schedule(deadline: .now() + .milliseconds(200), repeating: .milliseconds(200))
        timer.setEventHandler { [weak self, weak timer] in
            let snapshot = GuestHostController.trailSnapshot(in: trail)
            if let failure = snapshot.failure {
                timer?.cancel()
                DispatchQueue.main.async { [weak self] in
                    guard let self, self.isCurrentGeneration(generation) else { return }
                    self.reportTurnFailure(failure)
                }
                return
            }
            guard seen.update(snapshot.records) else { return }
            DispatchQueue.main.async { [weak self] in
                guard let self, self.isCurrentGeneration(generation) else { return }
                self.publishTrailRecords(snapshot.records)
            }
        }
        trailWatcher = timer
        timer.resume()
    }

    /// Whether the chain that runs now is the chain a callback belongs to.
    ///
    /// The workers of a session - the thread of the output and the watcher
    /// of the trail - belong to the chain they were made for. A callback of
    /// a chain that was stopped belongs to a session that is gone, and is
    /// ignored.
    private func isCurrentGeneration(_ generation: Int) -> Bool {
        lifecycle.generation == generation
    }

    /// Publishes the number of records the trail of the guest holds.
    private func publishTrailRecords(_ records: Int) {
        // A trail that was written out at the boundary of the session stays
        // as it was: a watcher that is still running must not change it.
        guard phase != .interrupted else { return }
        state.trail = records
    }

    /// Writes the failure the guest reported for the turn into the terminal.
    ///
    /// The guest program of the pinned bundle does not render the failure of
    /// a turn in the iOS host: the turn never ends there. The guest does
    /// report the failure, in its exchange trail, and the host writes that
    /// report into the terminal, where the guest speaks. The transcript of
    /// the run holds it as well, because the transcript records what the
    /// terminal showed.
    private func reportTurnFailure(_ failure: String) {
        writeToTerminal("\r\n\(failure)\r\n")
    }

    /// What the host reads out of the exchange trail of the guest.
    nonisolated private struct TrailSnapshot {
        /// The number of records the trail holds.
        var records: Int
        /// The failure the guest reported, when it reported one.
        var failure: String?
    }

    /// Reads the trail of the guest.
    ///
    /// The trail holds one JSON object per line. A failed turn records a
    /// `response_error` line, and that line holds the message the guest
    /// reported.
    nonisolated private static func trailSnapshot(in trail: URL) -> TrailSnapshot {
        guard let data = try? Data(contentsOf: trail),
              let text = String(data: data, encoding: .utf8) else {
            return TrailSnapshot(records: 0, failure: nil)
        }
        let lines = text.split(separator: "\n")
        var failure: String?
        for line in lines {
            guard let record = try? JSONSerialization.jsonObject(with: Data(line.utf8)) as? [String: Any],
                  record["event"] as? String == "response_error",
                  let message = record["message"] as? String, !message.isEmpty else { continue }
            failure = message
        }
        return TrailSnapshot(records: lines.count, failure: failure)
    }

    private func bootRuntime(root: String) async throws {
        let dataDirectory = root + "/data"
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            DispatchQueue.global(qos: .userInitiated).async {
                let status = dataDirectory.withCString { guest_runtime_boot($0) }
                if status < 0 {
                    continuation.resume(throwing: GuestHostError(
                        message: "The guest root could not be mounted (error \(status))."))
                } else {
                    continuation.resume()
                }
            }
        }
    }

    /// Gives the guest the name servers of iOS before its session starts, and
    /// again whenever the network path changes.
    ///
    /// The runtime mounts one root per process, so one writer serves every
    /// session of it.
    private func writeNameServers() async {
        let servers = nameServers ?? GuestNameServers(
            activeRoot: URL(fileURLWithPath: activeRoot, isDirectory: true), adopt: Self.adoptGuestTree)
        nameServers = servers
        await servers.update()
        servers.followNetworkPath()
    }

    /// Reports the end of the guest program to the user.
    ///
    /// The callback of the runtime is a C function pointer, so it cannot
    /// capture anything: the chain the callback belongs to travels with it
    /// in the context of the callback.
    private func watchGuestExit() {
        let context = GuestExitContext(controller: self, generation: lifecycle.generation)
        exitContext = context
        guest_runtime_set_exit_notify({ status, pointer in
            guard let pointer else { return }
            let context = Unmanaged<GuestExitContext>.fromOpaque(pointer).takeUnretainedValue()
            DispatchQueue.main.async {
                context.controller.guestDidExit(Int(status), generation: context.generation)
            }
        }, Unmanaged.passUnretained(context).toOpaque())
    }

    /// The guest program ended. `status` is the wait status of the process: an
    /// exit code in the high byte, or the signal that stopped it.
    ///
    /// A callback of a session that was stopped belongs to a session that is
    /// gone, so it is ignored.
    fileprivate func guestDidExit(_ status: Int, generation: Int) {
        guard generation == lifecycle.generation else { return }
        let exitCode = status >> 8
        let signal = status & 0x7f
        Task { [weak self] in
            guard let self else { return }
            // The generation is checked again inside the lifecycle, right
            // before the session is released: the callback can have been
            // scheduled before a teardown, and a retry can have begun
            // since.
            guard await self.lifecycle.endSession(generation: generation) else { return }
            // A failure of the release of the session is shown as it is: the
            // guest of the session did not stop.
            if case .failed = self.phase { return }
            if exitCode != 0 {
                self.phase = .exited(status)
                self.detail = "The guest program exited with code \(exitCode)."
            } else if signal != 0 {
                self.phase = .exited(status)
                self.detail = "The guest program was stopped by signal \(signal)."
            } else {
                self.phase = .exited(status)
                self.detail = "The guest program exited."
            }
        }
    }

    private func startSession() async throws {
        let program = options.program
        let guestArguments = self.guestArguments(for: program)
        let guestEnvironment = self.guestEnvironment()
        #if DEBUG
        if options.startDirectoryMissing {
            guest_runtime_lose_start_directory()
        }
        #endif
        try await withCheckedThrowingContinuation { (continuation: CheckedContinuation<Void, Error>) in
            DispatchQueue.global(qos: .userInitiated).async {
                // The kernel takes the argument vector and the environment as
                // one buffer of NUL separated strings each. The buffers have
                // to stay alive until the kernel has copied them into the new
                // process, so they are built inside the closure that runs the
                // session.
                let storage = CStringStorage()
                let arguments = storage.cBuffer(guestArguments.joined(separator: "\0") + "\0")
                let environment = storage.cBuffer(guestEnvironment.joined(separator: "\0") + "\0")

                let status = withExtendedLifetime(storage) {
                    program.withCString { programPointer in
                        guest_runtime_start_session(programPointer, arguments,
                                                   guestArguments.count, environment)
                    }
                }
                if status == GUEST_RUNTIME_BRIDGE_ERROR {
                    continuation.resume(throwing: GuestHostError(
                        message: "\(Self.bridgeListenerDiagnostic): the guest endpoint of the capability "
                            + "bridge could not be made."))
                } else if status < 0 {
                    continuation.resume(throwing: GuestHostError(
                        message: "\(Self.runtimeErrorDiagnostic): the guest program could not be "
                            + "started (error \(status))."))
                } else {
                    continuation.resume()
                }
            }
        }
    }

    /// Starts the session API next to the guest TUI.
    ///
    /// The terminal does not wait for it, and a failure stays with the
    /// service. A run of another guest program has no session API.
    private func startSessionService() {
        guard options.program == HostLaunchOptions.defaultProgram else { return }
        sessionService.start(launch: GuestSessionService.guestLaunch(
            program: options.webProgram,
            arguments: [options.webProgram, "--bind", "127.0.0.1:0", "--no-open",
                        "--leg-bin", HostLaunchOptions.legProgram,
                        "--supervisor-bin", HostLaunchOptions.supervisorProgram],
            environment: guestEnvironment()))
    }

    // MARK: - Capability bridge

    /// Starts the capability bridge listener of the session.
    ///
    /// The listener sweeps the stale endpoints of an earlier process out of
    /// the socket root, binds a fresh private socket, and maps the guest
    /// endpoint onto it before the session starts; the runtime then makes
    /// the endpoint in the guest, in the task context of the session. Any
    /// failure here is an `IOS_BRIDGE_LISTENER_ERROR`, and the guest program
    /// does not start.
    private func startBridge() throws {
        state.bridge = "off"
        guard !options.bridgeOff else { return }
        do {
            try startListener()
        } catch let error as BridgeListenerError {
            throw error
        } catch {
            throw BridgeListenerError(message: "the bridge staging could not be made")
        }
        state.sockets = BridgeListener.socketDirectories(in: BridgeListener.defaultSocketParent).count
    }

    private func startListener() throws {
        _ = ChatMediaSnapshot.directory // Sweep previews left behind by a previous process.
        let caches = try FileManager.default.url(for: .cachesDirectory, in: .userDomainMask,
                                                 appropriateFor: nil, create: true)
        let stagingRoot = caches.appendingPathComponent("LegHost/BridgeStaging", isDirectory: true)
        // One generation runs at a time, so the staging of an earlier one is
        // what a crash left behind.
        try? FileManager.default.removeItem(at: stagingRoot)
        try FileManager.default.createDirectory(at: stagingRoot, withIntermediateDirectories: true)
        // The injected failure is a socket root too long for a socket path,
        // which the listener refuses before it makes anything.
        let socketParent = options.bridgeListenerFailure
            ? BridgeListener.defaultSocketParent.appendingPathComponent(String(repeating: "x", count: 104))
            : BridgeListener.defaultSocketParent
        let presenter = LiveDocumentPresenter()
        let photos = PhotosAdapter(library: LivePhotoLibrary(), presenter: presenter)
        let files = FilesAdapter(presenter: presenter)
        let listener = BridgeListener(
            generation: UInt64.random(in: 1 ... .max),
            adapters: ["photos.search": photos, "photos.export": photos,
                       "files.import": files, "files.export": files,
                       ShortcutsAdapter.capability: shortcutsAdapter],
            registrar: IshBridgeEndpointRegistrar(),
            socketParent: socketParent,
            stagingRoot: stagingRoot,
            managedRoot: chatRoot,
            guestAdopter: { path in path.withCString { guest_runtime_adopt_host_tree($0) } == 0 },
            ask: { [weak self] question in
                guard let self else { throw BridgeFailure.cancelled }
                return try await self.ask(question)
            })
        listener.onReply = { [weak self] status in
            DispatchQueue.main.async {
                guard let self else { return }
                self.state.bridgeReplies += 1
                self.state.bridgeReplyStatuses.append(status)
                if self.state.bridgeReplyStatuses.count > 8 {
                    self.state.bridgeReplyStatuses.removeFirst()
                }
            }
        }
        listener.onReplyFailure = { [weak self] errno in
            // The guest was gone before the answer could reach it. The count
            // says how often it happened, and the log says why.
            NSLog("LegHost: the bridge could not write a reply: errno %d", errno)
            DispatchQueue.main.async {
                self?.state.bridgeReplyErrors += 1
            }
        }
        shortcutsAdapter.onRunStarted = { [weak self] in self?.shortcutHold.runStarted($0) }
        listener.onSettled = { [weak self] operationID in
            DispatchQueue.main.async { self?.shortcutHold.runSettled(operationID) }
        }
        try listener.start()
        if options.bridgeEndpointFaults != 0 {
            ish_bridge_socket_inject_faults(options.bridgeEndpointFaults)
        }
        bridgeListener = listener
        state.swept = listener.sweptEndpoints.count
        state.bridge = "listening"
    }

    /// Stops the capability bridge listener, after the guest stopped.
    private func stopBridge() async {
        guard let listener = bridgeListener else { return }
        bridgeListener = nil
        listener.beginShutdown()
        // The workers are joined off the main actor: a worker that answers
        // a request may be waiting for it.
        await withCheckedContinuation { (continuation: CheckedContinuation<Void, Never>) in
            DispatchQueue.global(qos: .userInitiated).async {
                listener.finishShutdown()
                continuation.resume()
            }
        }
        var hook = ish_bridge_socket_state()
        ish_bridge_socket_get_state(&hook)
        state.endpoint = hook.endpoint_recorded != 0 ? "kept" : "none"
        state.sockets = BridgeListener.socketDirectories(in: BridgeListener.defaultSocketParent).count
        state.bridge = "closed"
    }

    /// Shows the guest the Shortcut Skill the provisioner may have written.
    ///
    /// It runs at every start, so a host that stopped between the write and
    /// this step makes up for it. A failure does not stop the session.
    private func publishShortcutSkill() {
        let adopted = GUEST_SHORTCUT_SKILL_PATH.withCString { guest_runtime_adopt_host_tree($0) }
        if adopted != 0 {
            NSLog("[LegHost] the guest cannot see the Shortcut Skill: error %d", adopted)
        }
    }

    /// The installed Skill package as the guest names it.
    private static let skillGuestPath = "/root/.agents/skills/mobile-media-files"

    /// Installs the bundled Skill of the capability bridge into the guest.
    ///
    /// A failure does not stop the session: the guest runs without the
    /// bundled Skill, and a package the host does not own is left alone.
    private func installBundledSkill() {
        guard let resources = Bundle.main.resourceURL else {
            state.skill = "missing"
            return
        }
        let installer = GuestSkillInstaller(
            bundledPackage: resources.appendingPathComponent("skills/mobile-media-files", isDirectory: true),
            activeRoot: URL(fileURLWithPath: activeRoot, isDirectory: true))
        do {
            let outcome: String
            switch try installer.install() {
            case .installed: outcome = "installed"
            case .updated: outcome = "updated"
            case .unchanged: outcome = "unchanged"
            case .olderBundled: outcome = "kept"
            }
            // The guest sees what the host wrote only once its fakefs has an
            // entry for it. A package a host without the entries installed
            // gets them now as well.
            let adopted = Self.skillGuestPath.withCString { guest_runtime_adopt_host_tree($0) }
            state.skill = adopted == 0 ? outcome : "unpublished"
        } catch let error as GuestSkillInstallError {
            state.skill = error.reason
        } catch {
            state.skill = "io_failure"
        }
    }

    // MARK: - Image attachments

    func pickForChat(photo: Bool) async throws -> ChatPreview {
        let item: ImageAttachmentCandidate
        if photo { item = try await attachmentSources.pickPhoto() }
        else {
            do { item = try await attachmentSources.pickFile() }
            catch let failure as ImageAttachmentFailure where failure == .tooLarge(.shared) {
                throw ImageAttachmentFailure.chatFileTooLarge
            }
        }
        return try ChatPreview.picked(item, photo: photo)
    }

    var chatRoot: URL {
        URL(fileURLWithPath: activeRoot).appendingPathComponent("data" + BridgeListener.managedGuestPath)
    }

    /// Commit once per preview. Resending uses the same guest path.
    private var pendingCopy: String?

    func publishChatFile(_ data: Data, name: String, id: String) throws {
        guard phase == .running else { throw GuestSessionError.notRunning }
        if pendingCopy == id,
           (try? BridgeFileSystem.withManagedCopy(managedRoot: chatRoot, copyID: id, name: name, { $0.size })) != nil {
            return
        }
        let staging = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        let transfer = try BridgeTransfer(staging: staging)
        defer { transfer.discard() }
        try transfer.append(data)
        try BridgeCommit.commitToManagedRoot(transfer.finish(), managedRoot: chatRoot, copyID: id, name: name,
                                              publish: { copy in
            let path = BridgeListener.managedGuestPath + "/" + copy
            guard path.withCString({ guest_runtime_adopt_host_tree($0) }) == 0 else {
                throw BridgeFailure.error("io_failure", "Could not publish the file.")
            }
        }, beforeCommit: nil)
        pendingCopy = id
    }

    func discardChatFile(_ name: String, id: String) {
        guard pendingCopy == id, !activeRoot.isEmpty,
              let root = try? BridgeFileSystem.openManagedRoot(chatRoot, create: false) else { return }
        defer { close(root) }
        let folder = openat(root, id, O_RDONLY | O_DIRECTORY | O_NOFOLLOW | O_CLOEXEC)
        guard folder >= 0 else { return }
        defer { close(folder) }
        unlinkat(folder, name, 0)
        unlinkat(root, id, AT_REMOVEDIR)
        pendingCopy = nil
    }

    /// Starts the image staging and the guest handoff directory of a new
    /// session.
    ///
    /// Both sweep what an earlier session, a crash or a termination left
    /// behind. A handoff directory that cannot be made leaves the session
    /// without a receiver: the guest gets no variable and images stay here.
    private func beginAttachments() {
        let generation = ImageAttachmentStore.newGeneration()
        if attachmentStore == nil, let root = try? ImageAttachmentStore.defaultRoot() {
            attachmentStore = ImageAttachmentStore(root: root)
        }
        attachmentStore?.begin(generation: generation)
        let handoff = ImageAttachmentHandoff(generation: generation,
                                             activeRoot: URL(fileURLWithPath: activeRoot, isDirectory: true))
        attachmentHandoff = (try? handoff.prepare(adopt: Self.adoptGuestTree)) == nil ? nil : handoff
        publishAttachments(status: "")
    }

    /// Removes the staged images and the handoffs of the session that ended.
    private func endAttachments() {
        attachmentStore?.end()
        attachmentHandoff?.clear()
        attachmentHandoff = nil
        isAcquiringAttachment = false
        insertingAttachment = nil
        publishAttachments(status: "")
    }

    /// Reads one image from `source` and stages it for the running session.
    ///
    /// The draft of the guest is not touched: the image waits here with its
    /// preview until it is inserted or removed. A cancelled or failed read
    /// stages nothing.
    func attachImage(from source: ImageAttachmentSource) {
        guard phase == .running, !isAcquiringAttachment,
              let store = attachmentStore, let generation = store.generation else {
            if !isAcquiringAttachment { attachmentStatus = ImageAttachmentFailure.sessionEnded.message }
            return
        }
        isAcquiringAttachment = true
        let sources = attachmentSources
        Task { [weak self] in
            let outcome: Result<ImageAttachmentCandidate, Error>
            do {
                switch source {
                case .photos: outcome = .success(try await sources.pickPhoto())
                case .files: outcome = .success(try await sources.pickFile())
                case .pasteboard: outcome = .success(try sources.readPasteboard())
                }
            } catch {
                outcome = .failure(error)
            }
            // A pick that outlived its session leaves the next one alone.
            guard let self, self.attachmentStore?.generation == generation else { return }
            self.isAcquiringAttachment = false
            do {
                let candidate = try outcome.get()
                // A session that ended while the picker was up does not
                // take the image: the store refuses its generation.
                let staged = try store.stage(candidate, source: source, generation: generation)
                self.attachmentPreviews[staged.id] = candidate.thumbnail
                self.publishAttachments(status: "\(staged.label) is ready to insert.")
            } catch {
                self.publishAttachments(status: (error as? ImageAttachmentFailure ?? .unreadable).message)
            }
        }
    }

    /// Hands a staged image to the guest program, which adds it to its draft
    /// at the cursor.
    ///
    /// Only the notice crosses the terminal, and only while a receiver
    /// announces itself. The image stays here until the receiver takes its
    /// handoff file; a handoff not taken in time is retracted with the
    /// receiver marker, and the image waits for a receiver again.
    func insertAttachment(id: String) {
        guard phase == .running, insertingAttachment == nil, let store = attachmentStore,
              let attachment = store.pending.first(where: { $0.id == id }) else {
            if insertingAttachment == nil { attachmentStatus = ImageAttachmentFailure.sessionEnded.message }
            return
        }
        guard let handoff = attachmentHandoff, handoff.isReceiverReady else {
            attachmentStatus = ImageAttachmentFailure.receiverUnavailable.message
            return
        }
        do {
            let notice = try handoff.publish(store.fileURL(for: attachment), attachment: attachment,
                                             adopt: Self.adoptGuestTree)
            let written = writeGuestInput(notice)
            guard written == notice.count else {
                // A notice cut short still ends its paste, so the guest
                // refuses it and takes the keys that follow as keys.
                if written > Self.pasteStart.count { _ = writeGuestInput(Self.pasteEnd) }
                handoff.discard(attachment)
                throw ImageAttachmentFailure.handoffFailed
            }
        } catch {
            publishAttachments(status: (error as? ImageAttachmentFailure ?? .handoffFailed).message)
            return
        }
        insertingAttachment = id
        let timeout = Self.handoffTimeout
        Task { [weak self] in
            let taken = await handoff.waitUntilTaken(attachment, timeout: timeout)
            // A session that ended meanwhile already swept both sides.
            guard let self, self.attachmentHandoff?.generation == handoff.generation else { return }
            self.insertingAttachment = nil
            if taken {
                store.remove(id: id)
                self.state.handoffs += 1
                self.publishAttachments(status: "Handed \(attachment.label) to the guest program.")
            } else {
                handoff.retract(attachment)
                self.publishAttachments(status: ImageAttachmentFailure.receiverGone.message)
            }
        }
    }

    /// How long the receiver has to take a handoff.
    private static let handoffTimeout: TimeInterval = 3

    /// Removes a staged image and its file.
    func removeAttachment(id: String) {
        guard insertingAttachment != id, let store = attachmentStore,
              let attachment = store.pending.first(where: { $0.id == id }) else { return }
        store.remove(id: id)
        publishAttachments(status: "Removed \(attachment.label).")
    }

    private func publishAttachments(status: String) {
        let pending = attachmentStore?.pending ?? []
        attachments = pending
        attachmentPreviews = attachmentPreviews.filter { id, _ in pending.contains { $0.id == id } }
        attachmentStatus = status
        state.attachments = pending.count
    }

    /// Makes a tree the host wrote visible to the guest.
    nonisolated private static func adoptGuestTree(_ path: String) -> Bool {
        path.withCString { guest_runtime_adopt_host_tree($0) } == 0
    }

    private static let pasteStart = Array("\u{1b}[200~".utf8)
    private static let pasteEnd = Array("\u{1b}[201~".utf8)

    /// Writes `bytes` to the guest terminal and returns how many it took.
    ///
    /// The input buffer of the terminal is bounded, so a write the guest has
    /// not read yet is retried for a short while. Nothing of the bytes is
    /// logged.
    private func writeGuestInput(_ bytes: [UInt8]) -> Int {
        var offset = 0
        var attempts = 0
        while offset < bytes.count {
            let written = bytes[offset...].withUnsafeBytes { raw in
                guest_runtime_write_input(raw.baseAddress, raw.count)
            }
            if written > 0 {
                offset += Int(written)
                continue
            }
            attempts += 1
            // -11 is the guest's EAGAIN: the input buffer is full.
            guard written == 0 || written == -11, attempts < 50 else { return offset }
            usleep(10_000)
        }
        return offset
    }

    // MARK: - Environment

    /// The arguments the guest program runs with.
    ///
    /// The guest program finds its companion programs next to its own
    /// executable, and it looks for its own executable through
    /// `/proc/self/exe`. The emulator cannot answer that read for the process
    /// it runs, and the answer takes the whole host down, so the host names the
    /// two programs of the pinned bundle instead. A guest program that is
    /// not the guest TUI takes only the arguments of the launch.
    private func guestArguments(for program: String) -> [String] {
        #if DEBUG
        if let script = options.programScript {
            return [program, "-c", script] + options.programArguments
        }
        #endif
        guard program == HostLaunchOptions.defaultProgram else {
            return [program] + options.programArguments
        }
        return [program,
                "--leg-bin", HostLaunchOptions.legProgram,
                "--supervisor-bin", HostLaunchOptions.supervisorProgram] + options.programArguments
    }

    /// The environment the guest session runs with.
    ///
    /// The list is an allowlist. The guest gets the terminal settings, the
    /// offset of the time zone of the phone, the provider configuration and,
    /// in a fixture run, the values that pin the turn down. Nothing else of
    /// the host environment reaches the guest, and the credential is never
    /// written down.
    private func guestEnvironment() -> [String] {
        // The guest names the endpoint inside the guest; the host path of the
        // listener never reaches it.
        let bridge = bridgeListener == nil
            ? []
            : ["\(BridgeListener.environmentVariable)=\(BridgeListener.guestEndpoint)"]
        // The guest names the handoff directory by its guest path only.
        let attachments = attachmentHandoff.map { [$0.environment] } ?? []
        let base = Self.baseEnvironment + [Self.timeZoneVariable(.autoupdatingCurrent, at: Date())]
        guard let configuration else { return base + bridge + attachments }
        let isFixture = options.fixtureScenario != nil
        let baseURL = fixture?.baseURL ?? configuration.baseURL
        let model = isFixture ? ProviderConfigurationStore.fixtureModel : configuration.model
        let window = isFixture
            ? ProviderConfigurationStore.fixtureContextWindowTokens
            : configuration.contextWindowTokens
        var environment = base + bridge + attachments
        environment.append("LEG_PROVIDER=\(configuration.provider.rawValue)")
        environment.append("ANTHROPIC_API_KEY=\(configuration.apiKey)")
        environment.append("ANTHROPIC_BASE_URL=\(baseURL)")
        environment.append("LEG_MODEL=\(model)")
        environment.append("LEG_CONTEXT_WINDOW_TOKENS=\(window)")
        if isFixture {
            environment.append(contentsOf: Self.fixtureEnvironment(for: options.fixtureScenario))
        }
        return environment
    }

    /// The `TZ` of the guest: the offset `zone` has at `date`.
    ///
    /// The guest has no zone files, so the value is a POSIX zone without a
    /// rule for a clock change. Its offset counts west of Greenwich, so the
    /// sign is the opposite of the one in the name: `<+0530>-5:30`.
    nonisolated static func timeZoneVariable(_ zone: TimeZone, at date: Date) -> String {
        let minutes = zone.secondsFromGMT(for: date) / 60
        let (hour, minute) = (abs(minutes) / 60, abs(minutes) % 60)
        let name = String(format: minute == 0 ? "%02d" : "%02d%02d", hour, minute)
        let offset = minute == 0 ? "\(hour)" : String(format: "%d:%02d", hour, minute)
        return minutes < 0 ? "TZ=<-\(name)>\(offset)" : "TZ=<+\(name)>-\(offset)"
    }

    /// The values that pin a fixture turn down.
    ///
    /// The delayed and the chat scenario hold an answer back, so the turn has
    /// to outlast the timeout of the guest as well.
    private static func fixtureEnvironment(for scenario: LoopbackFixture.Scenario?) -> [String] {
        var environment = fixtureEnvironment
        guard scenario == .delayed || scenario == .chat else { return environment }
        environment.removeAll { $0.hasPrefix("LEG_TIMEOUT_SECS=")
            || $0.hasPrefix("LEG_STREAM_IDLE_TIMEOUT_SECS=") }
        if scenario == .chat {
            // A request that waits for the user asks for 300000 ms, so the
            // bash call that carries it has to outlast that deadline.
            environment.removeAll { $0.hasPrefix("LEG_BASH_TIMEOUT_SECS=") }
            environment.append("LEG_BASH_TIMEOUT_SECS=330")
        }
        environment.append("LEG_TIMEOUT_SECS=120")
        environment.append("LEG_STREAM_IDLE_TIMEOUT_SECS=120")
        return environment
    }

    // MARK: - Fixture

    /// Starts the loopback fixture and the terminal transcript.
    private func startFixture(scenario: LoopbackFixture.Scenario,
                               configuration: ProviderConfiguration) throws {
        let fixture = LoopbackFixture(scenario: scenario,
                                      expectedAPIKey: configuration.apiKey,
                                      ledger: ledger)
        try fixture.start()
        fixture.onObservationChanged = { [weak self] in
            DispatchQueue.main.async { self?.refreshFixtureState() }
        }
        self.fixture = fixture
        state.listeners += 1
        try openTranscript()
        refreshFixtureState()
    }

    /// Reads the fixture observation into the published state.
    private func refreshFixtureState() {
        // The number of requests is the number the durable ledger holds: a
        // run that starts again counts the requests of the run before it.
        state.requests = ledger?.count ?? fixture?.currentObservation.acceptedRequests ?? 0
        guard let fixture else { return }
        let observation = fixture.currentObservation
        state.statuses = observation.statuses
        state.validation = observation.validation
        interruptOnItsOwnIfAsked()
    }

    /// Stops the session on its own when the run asked for it.
    ///
    /// The control of the run stops the session as soon as the fixture
    /// accepts the request of the turn, so the test sees the interruption of
    /// a session that was running without the app having to go to the
    /// background. The path is the one of the background: the chain is
    /// cancelled, the trail of the stopped turn is written out and the
    /// interrupted state is shown.
    private func interruptOnItsOwnIfAsked() {
        #if DEBUG
        guard interruptsOnItsOwn else { return }
        guard state.requests > 0, phase == .running else { return }
        interruptsOnItsOwn = false
        Task { await interruptSession() }
        #endif
    }

    /// Opens the file the raw terminal output is written to.
    ///
    /// The transcript is written in a fixture run only. It holds the bytes the
    /// guest produced, so it is written the way the guest produced them.
    private func openTranscript() throws {
        let transcript = try Self.testArtifactsDirectory()
            .appendingPathComponent("terminal-transcript.log")
        FileManager.default.createFile(atPath: transcript.path, contents: nil)
        transcriptHandle = try FileHandle(forWritingTo: transcript)
    }

    /// Writes the raw guest output to the transcript.
    private func writeToTranscript(_ text: String) {
        guard let transcriptHandle, let data = text.data(using: .isoLatin1) else { return }
        transcriptHandle.seekToEndOfFile()
        try? transcriptHandle.write(contentsOf: data)
    }

    // MARK: - Output

    private func startOutputPump() {
        let flag = GuestOutputFlag()
        outputFlag = flag
        let finished = DispatchSemaphore(value: 0)
        outputFinished = finished
        // The pump belongs to the chain it was made for: the text of a
        // session that was stopped belongs to a session that is gone, and
        // is not shown in the terminal of the session that runs now.
        let generation = lifecycle.generation
        guest_runtime_set_output_notify({ context in
            guard let context else { return }
            let semaphore = Unmanaged<DispatchSemaphore>.fromOpaque(context).takeUnretainedValue()
            semaphore.signal()
        }, Unmanaged.passUnretained(outputSignal).toOpaque())

        let signal = outputSignal
        let thread = Thread { [weak self] in
            var buffer = [UInt8](repeating: 0, count: 16 * 1024)
            while flag.isRunning {
                let length = guest_runtime_read_output(&buffer, buffer.count)
                if length == 0 {
                    _ = signal.wait(timeout: .now() + .milliseconds(100))
                    continue
                }
                let text = GuestOutputText.latin1(Array(buffer[0..<length]))
                guard !text.isEmpty else { continue }
                DispatchQueue.main.async { [weak self] in
                    guard let self, self.isCurrentGeneration(generation) else { return }
                    self.writeToTerminal(text)
                }
            }
            finished.signal()
        }
        thread.stackSize = 512 * 1024
        outputThread = thread
        thread.start()
    }

    private func writeToTerminal(_ text: String) {
        writeToTranscript(text)
        if repeatsSizeAfterOutput {
            repeatsSizeAfterOutput = false
            repeatSize()
        }
        guard terminalReady else {
            // The terminal is not ready yet: hold the output back, so the
            // first screen of the guest program is not lost.
            pendingOutput += text
            return
        }
        sink?.write(text)
    }

    // MARK: - Input

    /// Writes the bytes of an input to the guest. The tests replace it.
    var writeInput: (UnsafeRawPointer?, Int) -> Int32 = { guest_runtime_write_input($0, $1) }

    /// Sends text to the guest, the way the software keyboard does.
    func sendInput(_ text: String) {
#if DEBUG
        // Start when the barrier input is submitted, so the loop overlaps the
        // shell's child-reaping loop instead of running while it is in read().
        if text.contains("\n") || text.contains("\r") {
            startResizeRaceIfRequested()
        }
#endif
        let bytes = Array(text.replacingOccurrences(of: "\n", with: "\r").utf8)
        if bytes.isEmpty { return }
        // The input can hold a NUL, which Ctrl-Space sends, so it goes to the
        // guest with its count and not as a C string.
        let written = bytes.withUnsafeBytes { raw in
            writeInput(raw.baseAddress, raw.count)
        }
        // The text of the input is the text of the keyboard, so it holds
        // whatever the user types. The log keeps the counts of the write and
        // nothing else.
        if let message = GuestInputLog.message(written: Int(written), requested: bytes.count) {
            NSLog("%@", message)
        }
    }

    /// Reports the terminal size to the guest.
    ///
    /// The software keyboard covers half of the screen, so the terminal can be
    /// smaller than the guest program can work in. The guest keeps the
    /// smallest terminal it can use, so a program that needs room does not
    /// stop working while the keyboard is up.
    func resize(columns: Int, rows: Int) {
        guard columns > 0, rows > 0 else { return }
        let guestColumns = max(columns, GuestTerminalSize.minimumColumns)
        let guestRows = max(rows, GuestTerminalSize.minimumRows)
        let size = GuestTerminalSize(columns: guestColumns, rows: guestRows)
        if size != terminalSize {
            repeatsSizeAfterOutput = true
            repeatSize()
        }
        terminalSize = size
        guest_runtime_resize(Int32(guestColumns), Int32(guestRows))
    }

    /// Reports the size of the terminal again after a short time.
    ///
    /// `leg-tui` reads the size, draws its first screen and only then handles
    /// SIGWINCH. The signal of a change in between is lost, and the screen
    /// would keep the old size until the next key. The host cannot see when
    /// the guest is ready, so it repeats a new size after the change and after
    /// the first output that follows it.
    private func repeatSize() {
        DispatchQueue.main.asyncAfter(deadline: .now() + Self.sizeRepeatDelay) { [weak self] in
            guard let self else { return }
            guest_runtime_resize(Int32(self.terminalSize.columns), Int32(self.terminalSize.rows))
        }
    }

    // MARK: - Terminal

    func attach(sink: GuestTerminalSink) {
        NSLog("[LegHost] the terminal was attached to the host")
        self.sink = sink
        // The terminal that is attached now is not the terminal that was
        // ready before: its page has to load before it can take the output
        // of the guest. The output is held back until it does, so the first
        // screen of the guest is not lost.
        terminalReady = false
    }

    func userContentController(_ userContentController: WKUserContentController,
                               didReceive message: WKScriptMessage) {
        switch message.name {
        case "load":
            NSLog("[LegHost] the terminal of the guest loaded")
            terminalReady = true
            if !pendingOutput.isEmpty {
                sink?.write(pendingOutput)
                pendingOutput = ""
            }
            sink?.reportSize()
        case "log":
            if let text = message.body as? String {
                NSLog("[hterm] %@", text)
            }

        case "sendInput":
            if let text = message.body as? String {
                sendInput(text)
            }
        case "resize":
            sink?.reportSize()
        case "focus" where !showsTerminal:
            break
        case "focus":
            NotificationCenter.default.post(name: .guestTerminalNeedsFocus, object: nil)
        case "propUpdate":
            break
        case "syncFocus", "newScrollHeight", "newScrollTop":
            break
        case "openLink":
            break
        default:
            break
        }
    }
}

/// The number of records the watcher of the trail saw last.
///
/// The watcher reads the trail on its own queue, so the number it compares
/// against is kept in a box of its own.
private final class GuestTrailCounter {
    private var records = -1

    /// Remembers the number of records and reports whether it changed.
    func update(_ records: Int) -> Bool {
        guard records != self.records else { return false }
        self.records = records
        return true
    }
}

extension Notification.Name {
    /// Posted when the terminal wants the keyboard, for example after a tap.
    static let guestTerminalNeedsFocus = Notification.Name("guestTerminalNeedsFocus")
}
