import SQLite3
import XCTest
@testable import LegHost

/// The checks of the guest runtime that need the kernel of the emulator.
///
/// The app carries the kernel of the emulator and hosts these tests, so the
/// tests can drive the kernel of the emulator itself.
final class GuestRuntimeKernelTests: XCTestCase {
    /// The cleanup of a session that failed and the walk of the files of the
    /// tasks must not race.
    ///
    /// The host lets a session that failed go, and the walk of the files of
    /// the tasks runs at the same time: the walk must not see the files of a
    /// task that is let go. The check lets a task go while the walk runs and
    /// repeats it: a walk that sees the files of a task that is let go keeps
    /// a table that is gone, and the run ends in a crash.
    func testTheCleanupOfAFailedSessionDoesNotRaceTheWalkOfTheTasks() {
        #if DEBUG
        XCTAssertEqual(guest_runtime_check_cleanup_walk_race(100, 3), 100,
                       "the check of the cleanup and the walk did not run")
        #endif
    }

    /// The exit of a task and the walk of its files by the /proc must not
    /// race.
    ///
    /// A task that exits lets its files go, and the /proc walks the files of
    /// a task: the walk must not see the files of a task that is let go. The
    /// check lets a task go while the /proc walks its files and repeats it:
    /// a walk that sees the files of a task that is let go reads a table that
    /// is gone, and the run ends in a crash.
    func testTheExitOfATaskDoesNotRaceTheWalkOfItsFiles() {
        #if DEBUG
        XCTAssertEqual(guest_runtime_check_exit_walk_race(100, 3), 100,
                       "the check of the exit and the walk did not run")
        #endif
    }

    /// A host name longer than the guest's fixed uname field is truncated
    /// safely instead of overflowing the runtime's stack buffer.
    func testTheUnameHostnameIsBounded() {
        #if DEBUG
        XCTAssertEqual(guest_runtime_check_uname_hostname_bounds(), 1)
        #endif
    }

    #if DEBUG
    /// The errno values of a Linux guest, which differ from the ones of the host.
    private enum GuestErrno {
        static let again: Int32 = -11
        static let badFile: Int32 = -9
        static let interrupted: Int32 = -4
        static let invalid: Int32 = -22
        static let noSystemCall: Int32 = -38
        static let timedOut: Int32 = -110
    }

    /// Makes one match-any `FUTEX_WAIT_BITSET` call, changed by `configure`,
    /// and returns its result and the milliseconds it took.
    private func futexWait(
        _ configure: (inout guest_futex_wait_check) -> Void
    ) -> (result: Int32, milliseconds: Double) {
        var check = guest_futex_wait_check()
        check.bitset = 0xffff_ffff
        configure(&check)
        var elapsed: Int64 = 0
        let result = guest_runtime_check_futex_wait_bitset(check, &elapsed)
        return (result, Double(elapsed) / 1_000_000)
    }

    /// The deadline is absolute on the clock the guest names, and the call
    /// does not return before it.
    func testAFutexWaitEndsAtItsDeadline() {
        for realtime in [false, true] {
            let wait = futexWait {
                $0.realtime = realtime
                $0.deadline_ms = 200
            }
            XCTAssertEqual(wait.result, GuestErrno.timedOut, "realtime: \(realtime)")
            XCTAssertGreaterThanOrEqual(wait.milliseconds, 200, "realtime: \(realtime)")
            XCTAssertLessThan(wait.milliseconds, 1000, "realtime: \(realtime)")
        }
    }

    func testAFutexWaitWithAPassedDeadlineDoesNotWait() {
        for realtime in [false, true] {
            let wait = futexWait {
                $0.realtime = realtime
                $0.deadline_ms = -1000
            }
            XCTAssertEqual(wait.result, GuestErrno.timedOut, "realtime: \(realtime)")
            XCTAssertLessThan(wait.milliseconds, 200, "realtime: \(realtime)")
        }
    }

    func testAFutexWaitOnAChangedValueDoesNotWait() {
        let wait = futexWait {
            $0.value = 1
            $0.deadline_ms = 5000
        }
        XCTAssertEqual(wait.result, GuestErrno.again)
        XCTAssertLessThan(wait.milliseconds, 5000)
    }

    func testAFutexWakeEndsAFutexWait() {
        let wait = futexWait {
            $0.deadline_ms = 5000
            $0.wake = true
        }
        XCTAssertEqual(wait.result, 0)
        XCTAssertLessThan(wait.milliseconds, 5000)
    }

    func testAFutexWaitRefusesABitsetItCannotMatch() {
        XCTAssertEqual(futexWait { $0.bitset = 0 }.result, GuestErrno.invalid)
        XCTAssertEqual(futexWait { $0.bitset = 1 }.result, GuestErrno.noSystemCall)
    }

    func testAFutexWaitRefusesAnInvalidDeadline() {
        let minusOne = UInt32(bitPattern: -1)
        for (sec, nsec) in [(0, minusOne), (0, 1_000_000_000), (minusOne, 0)] as [(UInt32, UInt32)] {
            let wait = futexWait {
                $0.raw_deadline = true
                $0.raw_sec = sec
                $0.raw_nsec = nsec
            }
            XCTAssertEqual(wait.result, GuestErrno.invalid, "sec: \(sec), nsec: \(nsec)")
        }
    }

    /// Makes one `SYS_nanosleep` call, changed by `configure`, and returns its
    /// result, the milliseconds it took and the nanoseconds that were left of
    /// the sleep.
    private func nanosleep(
        _ configure: (inout guest_nanosleep_check) -> Void
    ) -> (result: Int32, milliseconds: Double, remaining: Int64) {
        var check = guest_nanosleep_check()
        configure(&check)
        var elapsed: Int64 = 0
        var remaining: Int64 = 0
        let result = guest_runtime_check_nanosleep(check, &elapsed, &remaining)
        return (result, Double(elapsed) / 1_000_000, remaining)
    }

    /// A sleep of the guest ends when the time of the sleep has passed.
    func testASleepOfTheGuestEndsWhenTheTimePasses() {
        let sleep = nanosleep {
            $0.request_nsec = 200_000_000
        }
        XCTAssertEqual(sleep.result, 0)
        XCTAssertGreaterThanOrEqual(sleep.milliseconds, 200)
        XCTAssertLessThan(sleep.milliseconds, 1000)
    }

    /// A sleep of the guest ends when a signal of the guest arrives.
    ///
    /// The signal ends the wait of the kernel, so the sleep answers EINTR
    /// and the guest is told how much of the sleep is left.
    func testASleepOfTheGuestEndsWhenASignalArrives() {
        let sleep = nanosleep {
            $0.request_sec = 5
            $0.signal = true
        }
        XCTAssertEqual(sleep.result, GuestErrno.interrupted)
        // The sleep ended before its time was over, and the time that was
        // left of it was written to the guest.
        XCTAssertLessThan(sleep.milliseconds, 5000)
        XCTAssertGreaterThan(sleep.remaining, 0)
        XCTAssertLessThanOrEqual(sleep.remaining, 5_000_000_000)
    }

    /// A sleep of the guest that asks for a time that is not a time is
    /// refused: the seconds of the guest are a signed 32-bit value.
    func testASleepOfTheGuestRefusesATimeThatIsNotATime() {
        let minusOne = UInt32(bitPattern: -1)
        for (sec, nsec) in [(minusOne, 0), (0, 1_000_000_000), (0, minusOne)] as [(UInt32, UInt32)] {
            let sleep = nanosleep {
                $0.request_sec = sec
                $0.request_nsec = nsec
            }
            XCTAssertEqual(sleep.result, GuestErrno.invalid, "sec: \(sec), nsec: \(nsec)")
        }
    }

    /// The vector instructions that build a string of the guest move the lanes
    /// a processor moves.
    ///
    /// The lanes of xmm0 are 0 to 3 and the lanes of the source are 4 to 7.
    func testAVectorMoveTakesTheLanesOfItsOperands() {
        let cases: [(name: String, code: [UInt8], lanes: [UInt32])] = [
            ("movlhps xmm0, xmm1", [0x0f, 0x16, 0xc1], [0, 1, 4, 5]),
            ("movhlps xmm0, xmm1", [0x0f, 0x12, 0xc1], [6, 7, 2, 3]),
            ("movhps xmm0, [eax]", [0x0f, 0x16, 0x00], [0, 1, 4, 5]),
            ("movlps xmm0, [eax]", [0x0f, 0x12, 0x00], [4, 5, 2, 3]),
            ("shufps xmm0, xmm1, 0x52", [0x0f, 0xc6, 0xc1, 0x52], [2, 0, 5, 5]),
            ("shufps xmm0, xmm0, 0x1b", [0x0f, 0xc6, 0xc0, 0x1b], [3, 2, 1, 0]),
        ]
        for (name, code, lanes) in cases {
            var destination: [UInt32] = [0, 1, 2, 3]
            let result = guest_runtime_check_vector_instruction(
                code, code.count, [4, 5, 6, 7], &destination)
            XCTAssertEqual(result, 0, name)
            XCTAssertEqual(destination, lanes, name)
        }
    }

    /// Reads `/proc/<pid>/stat` of a process that ignores SIGHUP and catches
    /// SIGUSR1, and returns the fields of the line.
    private func procStat(leaderEnded: Bool) -> (pid: Int32, fields: [Substring], cwd: Int32) {
        var pid: Int32 = 0
        var cwd: Int32 = 0
        var line = [CChar](repeating: 0, count: 1024)
        let result = guest_runtime_check_proc_stat(leaderEnded, &pid, &line, line.count, &cwd)
        XCTAssertEqual(result, 0)
        return (pid, String(cString: line).split(whereSeparator: \.isWhitespace), cwd)
    }

    /// The main thread ended and another thread lives: `ps` reads the process,
    /// and its signal handlers and its working directory are gone.
    func testTheProcReadsAProcessWhoseMainThreadEnded() {
        let stat = procStat(leaderEnded: true)
        XCTAssertEqual(stat.fields.first, "\(stat.pid)")
        XCTAssertEqual(stat.fields.dropFirst(32).prefix(2), ["0", "0"])
        XCTAssertLessThan(stat.cwd, 0)
    }

    func testTheProcShowsTheSignalsOfANormalProcess() {
        let stat = procStat(leaderEnded: false)
        XCTAssertEqual(stat.fields.first, "\(stat.pid)")
        XCTAssertEqual(stat.fields.dropFirst(32).prefix(2), ["\(1 << 1)", "\(1 << 10)"])
    }

    /// Runs `sql` on the database at `url` and returns the rows, with the
    /// columns of a row joined by spaces.
    @discardableResult
    private func rows(_ url: URL, _ sql: String) throws -> [String] {
        var database: OpaquePointer?
        defer { sqlite3_close(database) }
        XCTAssertEqual(sqlite3_open(url.path, &database), SQLITE_OK)
        var rows: [String] = []
        let status = withUnsafeMutablePointer(to: &rows) { rows in
            sqlite3_exec(database, sql, { context, count, values, _ in
                let row = (0..<Int(count)).map { values?[$0].map { String(cString: $0) } ?? "" }
                context!.assumingMemoryBound(to: [String].self).pointee.append(row.joined(separator: " "))
                return 0
            }, rows, nil)
        }
        XCTAssertEqual(status, SQLITE_OK, String(cString: sqlite3_errmsg(database)))
        return rows
    }

    /// A root that an older LegHost imported holds mode 0755 for `/`, without
    /// a type. The first open adds the type and nothing else.
    func testOpeningARootRepairsARootEntryWithoutAType() throws {
        let root = FileManager.default.temporaryDirectory.appendingPathComponent(UUID().uuidString)
        defer { try? FileManager.default.removeItem(at: root) }
        let data = root.appendingPathComponent("data")
        try FileManager.default.createDirectory(at: data, withIntermediateDirectories: true)
        let note = data.appendingPathComponent("note")
        try Data("kept".utf8).write(to: note)

        // A stat is the mode, the owner, the group and the device, each as 32
        // little-endian bits.
        let untyped = "ED010000" + String(repeating: "0", count: 24)
        let directory = "ED410000" + String(repeating: "0", count: 24)
        let file = "A4810000" + String(repeating: "0", count: 24)
        let database = root.appendingPathComponent("meta.db")
        try rows(database, """
            create table meta (id integer unique default 0, db_inode integer);
            create table stats (inode integer primary key, stat blob);
            create table paths (path blob primary key, inode integer references stats(inode));
            create index inode_to_path on paths (inode, path);
            insert into stats values (1, x'\(untyped)'), (2, x'\(file)');
            insert into paths values (x'', 1), (cast('/note' as blob), 2);
            pragma user_version = 3;
            """)
        // With another inode the open rebuilds the database, as it does for a
        // root that was copied.
        let inode = try XCTUnwrap(
            FileManager.default.attributesOfItem(atPath: database.path)[.systemFileNumber] as? Int)
        try rows(database, "insert into meta (db_inode) values (\(inode))")

        for open in ["first", "second"] {
            var mode: UInt32 = 0
            XCTAssertEqual(guest_runtime_check_root_mode(data.path, &mode), 0, open)
            XCTAssertEqual(mode, 0o040755, open)
            XCTAssertEqual(
                try rows(database, "select inode, cast(path as text), hex(stat) from paths natural join stats order by inode"),
                ["1  \(directory)", "2 /note \(file)"], open)
            XCTAssertEqual(try String(contentsOf: note, encoding: .utf8), "kept", open)
        }
    }

    /// A guest that waits for data ends when its threads take the signal of
    /// the host.
    ///
    /// The kernel interrupts the thread of a task with SIGUSR1 of the host
    /// when a signal of the guest arrives for it, and a task that waits in a
    /// read of the host wakes up when the guest is killed. A thread of the
    /// host that blocks SIGUSR1 passes that mask to the threads it starts,
    /// and the threads of the guest are started by the thread that starts the
    /// guest: a guest thread that waits for data waits for ever when that
    /// thread blocks the signal.
    ///
    /// The check starts a guest from a thread that blocks SIGUSR1. The guest
    /// has a second thread that waits in a read on an open, empty pipe, and
    /// its main thread ends the group of the guest. The group of the guest
    /// ends when its last task is gone, so the parent sees the exit only
    /// when the reader died with the leader.
    func testAGuestThatWaitsForDataEndsWhenTheSignalIsBlocked() {
        XCTAssertEqual(guest_runtime_check_blocked_signal_exit(), 0,
                       "the guest did not end while its reader waited for data")
    }

    /// A process ends while its `/proc/<pid>/exe` and the other entries that
    /// use its memory are read: a read gets the path or ESRCH, and never the
    /// memory the exit let go of.
    func testTheExitOfAProcessDoesNotRaceTheReadsOfItsMemory() {
        XCTAssertEqual(guest_runtime_check_exit_exe_race(100), 100)
    }

    /// The threads of a process open, duplicate and mark files while the table
    /// they share grows: every file keeps its close-on-exec mark, and no thread
    /// writes to the table that was replaced.
    func testTheThreadsOfAProcessShareATableOfFilesThatGrows() {
        XCTAssertEqual(guest_runtime_check_files_race(300), 300)
    }

    /// A file is not duplicated to a negative number.
    func testAFileIsNotDuplicatedToANegativeNumber() {
        var dup3: Int32 = 0
        var dupfd: Int32 = 0
        XCTAssertEqual(guest_runtime_check_negative_dup(&dup3, &dupfd), 0)
        XCTAssertEqual(dup3, GuestErrno.badFile)
        XCTAssertEqual(dupfd, GuestErrno.invalid)
    }
    #endif
}
