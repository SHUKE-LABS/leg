import SwiftUI

/// The host-owned form for the provider configuration.
///
/// The form never prints the API key. It hands the draft to the controller,
/// which validates and writes it through the same Keychain store the guest
/// launch reads.
struct ProviderSetupView: View {
    @ObservedObject private var controller: GuestHostController
    private let required: Bool
    /// Whether the form shows the diagnostics of the host, as the terminal
    /// screen does.
    private let showsHostState: Bool
    private let onDismiss: (() -> Void)?
    private let onAbout: (() -> Void)?

    @State private var draft: ProviderConfigurationDraft
    @State private var fieldErrors: [ProviderConfigurationField: String] = [:]
    @State private var storeError = ""
    @State private var showsAdvanced = false

    init(controller: GuestHostController,
         required: Bool,
         showsHostState: Bool = false,
         onDismiss: (() -> Void)? = nil,
         onAbout: (() -> Void)? = nil) {
        self.controller = controller
        self.required = required
        self.showsHostState = showsHostState
        self.onDismiss = onDismiss
        self.onAbout = onAbout
        _draft = State(initialValue: controller.providerDraft)
    }

    var body: some View {
        ScrollView {
            VStack(alignment: .leading, spacing: 16) {
                Text("Provider setup")
                    .font(.largeTitle.bold())
                Text(required
                     ? "leg answers through your own Anthropic account. Add its key to start."
                     : "Replace or clear the provider leg uses.")
                    .font(.headline)
                if showsHostState && required && !controller.detail.isEmpty {
                    Text(controller.detail)
                        .font(.footnote)
                        .foregroundStyle(.secondary)
                        .textSelection(.enabled)
                        .accessibilityIdentifier("guest-status-detail")
                }
                if showsHostState {
                    Text(controller.state.summary)
                        .font(.caption2.monospaced())
                        .foregroundStyle(.secondary)
                        .accessibilityIdentifier("guest-fixture-state")
                }
                Text("The API key is stored only in this device's protected Keychain item and is never shown in host diagnostics.")
                    .font(.footnote)
                    .foregroundStyle(.secondary)

                providerField
                textField("API key", value: $draft.apiKey,
                          identifier: "provider-api-key", secure: true,
                          field: .apiKey)
                textField("Base URL", value: $draft.baseURL,
                          identifier: "provider-base-url", field: .baseURL)
                textField("Model", value: $draft.model,
                          identifier: "provider-model",
                          placeholder: ProviderConfigurationDraft.defaultModel,
                          field: .model)
                DisclosureGroup("Advanced", isExpanded: $showsAdvanced) {
                    textField("Context window (tokens)", value: $draft.contextWindowTokens,
                              identifier: "provider-context-window", field: .contextWindowTokens)
                        .keyboardType(.numberPad)
                        .padding(.top, 8)
                }

                if !storeError.isEmpty {
                    Text(storeError)
                        .font(.footnote)
                        .foregroundStyle(.red)
                        .accessibilityIdentifier("provider-save-error")
                }

                HStack(spacing: 12) {
                    if onDismiss != nil {
                        Button("Cancel") { onDismiss?() }
                            .accessibilityIdentifier("provider-cancel")
                    }
                    if let onAbout {
                        Button("About", action: onAbout)
                            .accessibilityIdentifier("about")
                    }
                    Spacer()
                    Button("Clear") { clear() }
                        .accessibilityIdentifier("provider-clear")
                    Button("Save") { save() }
                        .buttonStyle(.borderedProminent)
                        .accessibilityIdentifier("provider-save")
                }
            }
            .padding()
        }
        .frame(maxWidth: .infinity, maxHeight: .infinity, alignment: .topLeading)
    }

    /// The only provider protocol this host exposes.
    private var providerField: some View {
        VStack(alignment: .leading, spacing: 6) {
            Picker("Protocol", selection: $draft.provider) {
                Text(verbatim: "Anthropic Messages").tag(HostProvider.anthropic)
            }
            .accessibilityIdentifier("provider-choice")
            fieldError(.provider)
        }
    }

    /// A text or secure field with its field-level validation message.
    ///
    /// The placeholder of a field shows while it is empty. A model ID is not
    /// translated, so it is passed as it is.
    @ViewBuilder
    private func textField(_ title: LocalizedStringKey,
                           value: Binding<String>,
                           identifier: String,
                           secure: Bool = false,
                           placeholder: String? = nil,
                           field: ProviderConfigurationField) -> some View {
        VStack(alignment: .leading, spacing: 6) {
            Text(title)
                .font(.subheadline.weight(.semibold))
                .accessibilityHidden(true)
            Group {
                if secure {
                    SecureField("", text: value)
                        // iOS treats a secure field as a password of the app
                        // and offers to store it when the form goes away. The
                        // key is a token of a service, so the field takes the
                        // content type of a one-time code, which keeps it out
                        // of the password manager.
                        .textContentType(.oneTimeCode)
                } else {
                    TextField("", text: value, prompt: placeholder.map { Text(verbatim: $0) })
                        .textInputAutocapitalization(.never)
                        .autocorrectionDisabled()
                }
            }
            .textFieldStyle(.roundedBorder)
            .accessibilityLabel(title)
            .accessibilityIdentifier(identifier)
            fieldError(field)
        }
    }

    /// The message for one setup field, if validation failed there.
    @ViewBuilder
    private func fieldError(_ field: ProviderConfigurationField) -> some View {
        if let message = fieldErrors[field] {
            Text(message)
                .font(.footnote)
                .foregroundStyle(.red)
                .accessibilityIdentifier("provider-\(field.rawValue)-error")
        }
    }

    /// Validates and saves the draft without exposing its credential.
    private func save() {
        fieldErrors = [:]
        storeError = ""
        let validationErrors = ProviderConfigurationStore.validationErrors(draft)
        if !validationErrors.isEmpty {
            fieldErrors = Dictionary(uniqueKeysWithValues: validationErrors.map {
                ($0.field, $0.localizedDescription)
            })
            // The message of a closed part would not be seen.
            if fieldErrors[.contextWindowTokens] != nil { showsAdvanced = true }
            return
        }
        do {
            try controller.saveProviderConfiguration(draft)
            onDismiss?()
        } catch let error as ProviderConfigurationValidationError {
            fieldErrors[error.field] = error.localizedDescription
        } catch {
            storeError = error.localizedDescription
        }
    }

    /// Clears the persisted item and resets the form without logging its value.
    private func clear() {
        fieldErrors = [:]
        storeError = ""
        do {
            try controller.clearProviderConfiguration()
            draft = .empty
            onDismiss?()
        } catch {
            storeError = error.localizedDescription
        }
    }
}
