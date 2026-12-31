import SwiftUI
import UIKit

/// What the app is, the licenses of what it carries, where data goes, and the
/// reset of the guest.
struct AboutView: View {
    @ObservedObject var controller: GuestHostController
    let onDismiss: () -> Void

    @State private var confirmingReset = false
    @State private var resetRequested = GuestReset.isRequested()

    private static let sourceURL = URL(string: "https://github.com/SHUKE-LABS/leg")!

    var body: some View {
        NavigationStack {
            List {
                Section {
                    LabeledContent("Version", value: HostBundle.version)
                        .accessibilityIdentifier("about-version")
                    LabeledContent("Guest leg", value: HostBundle.guestVersion ?? String(localized: "unknown"))
                    LabeledContent("iSH revision",
                                   value: String((HostBundle.ishRevision ?? String(localized: "unknown")).prefix(12)))
                    Link("Source code", destination: Self.sourceURL)
                        .accessibilityIdentifier("about-source")
                }

                Section {
                    NavigationLink("Diagnostics") { DiagnosticsView(controller: controller) }
                        .accessibilityIdentifier("about-diagnostics")
                }

                Section {
                    // The text takes the place of the button, so it shows
                    // where the user just tapped.
                    if resetRequested {
                        Text("The guest is reset the next time the app starts. Close the app in the app switcher and open it again.")
                            .accessibilityIdentifier("about-reset-pending")
                    } else {
                        Button("Reset guest", role: .destructive) { confirmingReset = true }
                            .accessibilityIdentifier("about-reset-guest")
                    }
                } footer: {
                    Text("Deletes every file, session and package in the guest and imports a fresh root. Provider settings and registered Shortcuts stay.")
                }

                Section {
                    ForEach(HostBundle.documents) { document in
                        NavigationLink(document.title) {
                            BundledDocumentView(document: document)
                        }
                        .accessibilityIdentifier("about-\(document.id)")
                    }
                } header: {
                    Text("Privacy and licenses")
                } footer: {
                    Text("This app is free software under the GNU General Public License, version 3, and comes with no warranty.")
                }
            }
            .navigationTitle("About")
            .navigationBarTitleDisplayMode(.inline)
            .toolbar {
                ToolbarItem(placement: .confirmationAction) {
                    Button("Done", action: onDismiss)
                        .accessibilityIdentifier("about-done")
                }
            }
            .alert("Reset the guest?", isPresented: $confirmingReset) {
                Button("Cancel", role: .cancel) {}
                Button("Reset", role: .destructive) {
                    GuestReset.request()
                    resetRequested = true
                }
            } message: {
                Text("Every file and session in the guest is deleted at the next start. This cannot be undone.")
            }
        }
    }
}

/// One bundled text, read when it is opened.
private struct BundledDocumentView: View {
    let document: BundledDocument

    var body: some View {
        PlainTextView(text: document.text ?? document.missingText)
            .navigationTitle(document.title)
            .navigationBarTitleDisplayMode(.inline)
    }
}

/// A read-only text view: it lays out only what is on the screen, which the
/// notices of the guest programs need at over one megabyte.
private struct PlainTextView: UIViewRepresentable {
    let text: String

    func makeUIView(context: Context) -> UITextView {
        let view = UITextView(usingTextLayoutManager: false)
        view.isEditable = false
        view.layoutManager.allowsNonContiguousLayout = true
        view.font = .preferredFont(forTextStyle: .footnote)
        view.adjustsFontForContentSizeCategory = true
        view.textContainerInset = UIEdgeInsets(top: 12, left: 12, bottom: 12, right: 12)
        view.accessibilityIdentifier = "about-document"
        view.text = text
        return view
    }

    func updateUIView(_ view: UITextView, context: Context) {}
}
