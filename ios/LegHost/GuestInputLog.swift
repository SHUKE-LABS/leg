import Foundation

/// The log line of the input that was sent to the guest.
///
/// The input of the user is the text of the keyboard, so it holds whatever
/// the user types — a password, a token, a line of a prompt. The message is
/// built from the counts of the write alone, so the text of the input cannot
/// reach the log: a write that went through whole is not worth a line, a
/// short write is reported with the two counts, and a write that failed is
/// reported with the error code of the runtime.
enum GuestInputLog {
    /// The message of the write, or nothing when the write went through whole.
    ///
    /// `written` is the number of the bytes the runtime took, or a negative
    /// value when it took none. `requested` is the number of the bytes the
    /// host asked the runtime to write.
    static func message(written: Int, requested: Int) -> String? {
        if written < 0 {
            return "[LegHost] the terminal input was not forwarded: error \(written)"
        }
        if written < requested {
            return "[LegHost] forwarded \(written) of \(requested) bytes to the guest"
        }
        return nil
    }
}
