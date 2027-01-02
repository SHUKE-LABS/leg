import UIKit

/// The one question the host puts to the user before it runs a Shortcut or
/// copies a file: an alert with **Allow** and **Don't allow**.
///
/// The decision is made here, and not by the guest or the model. One question
/// is open at a time.
@MainActor
enum BridgeConfirmation {
    private struct Question {
        let id: UUID
        let alert: UIAlertController
        let continuation: CheckedContinuation<Bool, Error>
    }

    private static var current: Question?

    /// Shows `review` and waits for the answer; true is **Allow**.
    ///
    /// A question that cannot be shown throws `unavailable`. Cancelling the
    /// task closes the question.
    static func ask(_ review: BridgeReview) async throws -> Bool {
        let id = UUID()
        return try await withTaskCancellationHandler {
            try await withCheckedThrowingContinuation { continuation in
                show(review, id: id, continuation)
            }
        } onCancel: {
            Task { @MainActor in
                if current?.id == id { close(.cancelled) }
            }
        }
    }

    /// Closes the open question, if there is one, with `failure`.
    static func close(_ failure: BridgeFailure) {
        guard let question = current else { return }
        current = nil
        question.alert.dismiss(animated: true)
        question.continuation.resume(throwing: failure)
    }

    private static func show(_ review: BridgeReview, id: UUID, _ continuation: CheckedContinuation<Bool, Error>) {
        // A cancellation from here on finds the question open.
        guard !Task.isCancelled else {
            continuation.resume(throwing: BridgeFailure.cancelled)
            return
        }
        guard current == nil else {
            continuation.resume(throwing: unavailable("another question is open"))
            return
        }
        guard UIApplication.shared.applicationState != .background else {
            continuation.resume(throwing: unavailable("the app is in the background"))
            return
        }
        guard let presenter = topViewController() else {
            continuation.resume(throwing: unavailable("the app has no window to ask the user in"))
            return
        }
        let alert = UIAlertController(title: review.title, message: review.message, preferredStyle: .alert)
        alert.addAction(UIAlertAction(title: String(localized: "Don't allow"), style: .cancel) { _ in
            Task { @MainActor in answer(id, false) }
        })
        alert.addAction(UIAlertAction(title: String(localized: "Allow"), style: .default) { _ in
            Task { @MainActor in answer(id, true) }
        })
        current = Question(id: id, alert: alert, continuation: continuation)
        presenter.present(alert, animated: true)
    }

    private static func answer(_ id: UUID, _ allowed: Bool) {
        guard let question = current, question.id == id else { return }
        current = nil
        question.continuation.resume(returning: allowed)
    }

    /// The failure of a question the user could not answer.
    static func unavailable(_ why: String) -> BridgeFailure {
        .unavailable("picker_unavailable", "\(why), and nothing ran")
    }

    /// The view controller a question or a picker is shown over.
    static func topViewController() -> UIViewController? {
        let window = UIApplication.shared.connectedScenes
            .compactMap { $0 as? UIWindowScene }
            .flatMap(\.windows)
            .first { $0.isKeyWindow }
        var top = window?.rootViewController
        while let presented = top?.presentedViewController, !presented.isBeingDismissed {
            top = presented
        }
        return top
    }
}
