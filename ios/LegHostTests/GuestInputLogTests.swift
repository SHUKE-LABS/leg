import XCTest
@testable import LegHost

/// The log line of the input that was sent to the guest.
///
/// The message is built from the counts of the write alone, so the text of
/// the input cannot reach the log: a write that went through whole has no
/// message, a short write names the two counts, and a failed write names the
/// error code of the runtime.
final class GuestInputLogTests: XCTestCase {
    func testACompleteWriteHasNoMessage() {
        XCTAssertNil(GuestInputLog.message(written: 4, requested: 4))
    }

    func testAShortWriteNamesBothCounts() {
        XCTAssertEqual(
            GuestInputLog.message(written: 2, requested: 4),
            "[LegHost] forwarded 2 of 4 bytes to the guest")
    }

    func testAFailedWriteNamesTheErrorCode() {
        // The runtime answers a write it could not take with the error code
        // of the kernel: ENOTTY is 25.
        XCTAssertEqual(
            GuestInputLog.message(written: -25, requested: 4),
            "[LegHost] the terminal input was not forwarded: error -25")
    }
}
