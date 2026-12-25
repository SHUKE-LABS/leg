export function startController(view) {
  const tokenKey = "leg-web-launch-token";
  const sessionKey = "leg-web-current-session";
  const tabKey = "leg-web-tab-id";
  const workspaceKey = "leg-web-last-workspace";
  const draftPrefix = "leg-web-draft:";
  const pendingPrefix = "leg-web-pending:";
  const submittedPrefix = "leg-web-submitted:";
  const attachmentPrefix = "leg-web-attachments:";
  const MAX_BASE64_IMAGE_BYTES = 10_000_000;
  const MAX_RAW_IMAGE_BYTES = Math.floor(MAX_BASE64_IMAGE_BYTES / 4 * 3);
  const MAX_IMAGE_REQUEST_BYTES = 32_000_000;
  const SUPPORTED_IMAGE_TYPES = new Set(["image/jpeg", "image/png", "image/gif", "image/webp"]);
  const workspacePathHelp = "Enter an absolute path or use ~, ~/path, or ~\\path to choose a folder on the host computer.";
  const bootstrap = window.location.hash.slice(1);
  if (/^[0-9a-f]{64}$/i.test(bootstrap)) {
    window.sessionStorage.setItem(tokenKey, bootstrap);
    window.history.replaceState(null, "", window.location.pathname + window.location.search);
  }

  const token = window.sessionStorage.getItem(tokenKey);
  const tabId = window.sessionStorage.getItem(tabKey) || crypto.randomUUID().replaceAll("-", "");
  window.sessionStorage.setItem(tabKey, tabId);

  const features = view.features;

  const state = {
    sessionId: window.sessionStorage.getItem(sessionKey),
    sessions: [],
    listRefreshBusy: false,
    listRefreshAgain: false,
    listRefreshTimer: null,
    snapshot: null,
    active: null,
    cursor: 0,
    streamAbort: null,
    streamGeneration: 0,
    switchGeneration: 0,
    reconnecting: false,
    pending: null,
    // The AbortController of the one scheduled status check, or null.
    reconcileRetry: null,
    attachments: [],
    attachmentBusy: false,
    attachmentError: "",
    activeContent: null,
    connectionText: "",
    submitting: false,
    startBusy: false,
    renamingSessionId: null,
    renameDraft: "",
    renameError: "",
    showRecoveryForm: false,
    recoveryWorkspaceDraft: "",
    recoveryError: "",
    workspaceBrowser: {
      open: false,
      target: null,
      path: "",
      parent: null,
      directories: [],
      busy: false,
      error: "",
      generation: 0,
    },
    setupError: "",
    sendError: "",
    sessionListError: "",
    workspaceDraft: window.sessionStorage.getItem(workspaceKey) || "",
    draft: "",
    loadingSession: false,
    transcriptItems: [],
    preserveDraftRetry: null,
    // The last send this tab had accepted, kept until its outcome is known.
    submitted: null,
    settledStartupTurnId: null,
  };

  class HostError extends Error {
    constructor(code, status) {
      super(code);
      this.code = code;
      this.status = status;
    }
  }

  function storageKey(prefix, sessionId) {
    return `${prefix}${sessionId}`;
  }

  function sessionWorkspaceMissing(session) {
    return !session?.cwd || (session.warnings || []).some((warning) => /recorded workspace .* is missing/i.test(warning));
  }

  async function refreshSessionList({ quiet = false } = {}) {
    if (!token) return false;
    if (state.listRefreshBusy) {
      state.listRefreshAgain = true;
      return false;
    }
    state.listRefreshBusy = true;
    try {
      const payload = await api("/api/sessions");
      state.sessions = Array.isArray(payload?.sessions) ? payload.sessions : [];
      state.sessionListError = "";
      publishThemeModel();
      return true;
    } catch (error) {
      if (!quiet) {
        state.sessionListError = apiErrorText(error.code || "host_unavailable");
        publishThemeModel();
      }
      return false;
    } finally {
      state.listRefreshBusy = false;
      if (state.listRefreshAgain) {
        state.listRefreshAgain = false;
        void refreshSessionList({ quiet: true });
      }
    }
  }

  function saveCurrentSessionView() {
    if (!state.sessionId) return;
    saveDraft();
    savePending();
    saveAttachments();
    view.save();
  }

  function apiErrorText(code) {
    const messages = {
      unauthorized: "This tab is no longer authorized. Open the current launch URL to reconnect.",
      host_shutting_down: "The local host is shutting down. Your draft is kept in this tab.",
      session_busy: "This conversation is already running in another tab. Your message is still here.",
      workspace_required: "Choose an existing workspace folder for this session or start a new conversation.",
      workspace_must_be_absolute: workspacePathHelp,
      workspace_home_unresolved: "The host home directory could not be resolved. Enter an absolute path instead.",
      directory_not_found: "That folder could not be found. Check the path and try again.",
      directory_not_a_directory: "That path is not a folder.",
      directory_unreadable: "That folder cannot be read.",
      session_read_only: "This conversation cannot be changed because its saved trail could not be read.",
      retry_unavailable: "This recorded turn is no longer available for retry. Review the conversation and send the prompt again if needed.",
      submission_id_conflict: "This send ID is already associated with different text. Your draft is preserved; reload the conversation before sending again.",
      submission_id_stale: "This send ID has expired. Your draft is preserved; reload the conversation before sending again.",
      submission_id_unexpected: "Another tab advanced this conversation. Your draft is preserved; reload before sending again.",
      attachment_missing: "Choose an image before uploading it.",
      attachment_expired: "This staged image expired. Attach it again before sending.",
      attachment_mime_invalid: "The image MIME type does not match its bytes. Choose a JPEG, PNG, GIF, or WebP image.",
      attachment_invalid: "The image could not be validated. Choose a JPEG, PNG, GIF, or WebP image.",
      attachment_too_large: "That image is over the fixed 10 MB encoded limit.",
      attachment_unavailable: "The local host could not stage that image. Your text draft is preserved.",
      image_input_unsupported: "The selected provider/model does not accept image input. Remove the image or switch models explicitly.",
      catalog_unavailable: "The host could not start a Leg turn. Check that leg and leg-ui-supervisor are installed, then restart leg-web with --leg-bin and --supervisor-bin if needed. Provider settings come from the environment that starts leg-web.",
      invalid_request: "The host rejected this request. Check the entered value and try again.",
    };
    return messages[code] || `The local host reported ${code || "an error"}. Your draft is preserved.`;
  }

  async function api(path, { method = "GET", body } = {}) {
    if (!token) throw new HostError("unauthorized", 401);
    const headers = { Authorization: `Bearer ${token}` };
    const options = { method, headers, cache: "no-store", credentials: "same-origin" };
    if (body !== undefined) {
      headers["Content-Type"] = "application/json";
      options.body = JSON.stringify(body);
    }
    const response = await fetch(path, options);
    let payload = null;
    try {
      payload = await response.json();
    } catch {
      payload = null;
    }
    if (!response.ok) throw new HostError(payload?.error || "host_error", response.status);
    return payload;
  }

  async function uploadAttachment(file, sessionId) {
    if (!token) throw new HostError("unauthorized", 401);
    const form = new FormData();
    form.append("file", file, file.name || "pasted-image");
    const response = await fetch(
      `/api/sessions/${encodeURIComponent(sessionId)}/attachments`,
      {
        method: "POST",
        headers: { Authorization: `Bearer ${token}` },
        body: form,
        cache: "no-store",
        credentials: "same-origin",
      },
    );
    let payload = null;
    try {
      payload = await response.json();
    } catch {
      payload = null;
    }
    if (!response.ok) throw new HostError(payload?.error || "attachment_unavailable", response.status);
    return payload;
  }

  async function deleteStagedAttachment(sessionId, id) {
    if (!token || typeof id !== "string") return;
    await fetch(
      `/api/sessions/${encodeURIComponent(sessionId)}/attachments/${encodeURIComponent(id)}`,
      {
        method: "DELETE",
        headers: { Authorization: `Bearer ${token}` },
        cache: "no-store",
        credentials: "same-origin",
      },
    ).catch(() => {});
  }

  function setConnection(text, reconnecting = false) {
    state.reconnecting = reconnecting;
    state.connectionText = text;
    publishThemeModel();
  }

  function showStartError(message) {
    state.setupError = message;
    publishThemeModel();
  }

  function clearStartError() {
    state.setupError = "";
    publishThemeModel();
  }

  function showSendError(message) {
    state.sendError = message;
    publishThemeModel();
  }

  function saveDraft() {
    if (!state.sessionId) return;
    window.sessionStorage.setItem(storageKey(draftPrefix, state.sessionId), state.draft);
  }

  function cancelReconcileRetry() {
    state.reconcileRetry?.abort();
    state.reconcileRetry = null;
  }

  function savePending() {
    if (!state.pending) cancelReconcileRetry();
    if (!state.sessionId) return;
    if (state.pending) {
      window.sessionStorage.setItem(storageKey(pendingPrefix, state.sessionId), JSON.stringify(state.pending));
    } else {
      window.sessionStorage.removeItem(storageKey(pendingPrefix, state.sessionId));
    }
  }

  function recordSubmission(pending) {
    const names = new Map(state.attachments.map(({ id, name }) => [id, name]));
    state.submitted = {
      request_id: pending.request_id,
      prompt: pending.prompt,
      preserveDraft: Boolean(pending.preserveDraft),
      attachments: (pending.content || []).map(attachmentFromContent).filter(Boolean)
        .map((attachment) => ({ ...attachment, name: names.get(attachment.id) || attachment.name })),
    };
    saveSubmitted();
  }

  function saveSubmitted() {
    if (!state.sessionId) return;
    const key = storageKey(submittedPrefix, state.sessionId);
    try {
      if (state.submitted) window.sessionStorage.setItem(key, JSON.stringify(state.submitted));
      else window.sessionStorage.removeItem(key);
    } catch {
      // Without storage, only a reload before the outcome loses the prompt.
    }
  }

  function readSubmitted(sessionId) {
    try {
      const value = JSON.parse(window.sessionStorage.getItem(storageKey(submittedPrefix, sessionId)));
      return Number.isSafeInteger(value?.request_id) && typeof value.prompt === "string" &&
        Array.isArray(value.attachments) ? value : null;
    } catch {
      return null;
    }
  }

  function submittedFor(receipt) {
    return receipt && state.submitted?.request_id === receipt.request_id ? state.submitted : null;
  }

  function isStartupFailure(receipt) {
    return receipt?.outcome?.reason === "startup_failed";
  }

  // The outcome event can precede the snapshot this tab reads, so every
  // snapshot settles a startup failure, once per turn.
  function settleStartupFailure() {
    const last = state.snapshot?.last_submission;
    if (last?.status === "succeeded" && submittedFor(last)) {
      state.submitted = null;
      saveSubmitted();
    }
    if (!isStartupFailure(last) || state.pending || state.settledStartupTurnId === last.turn_id) return;
    state.settledStartupTurnId = last.turn_id;
    const submitted = submittedFor(last);
    let note = "";
    if (submitted?.preserveDraft) {
      note = "Your separate composer draft is preserved.";
    } else if (submitted && (!state.draft.trim() || state.draft === submitted.prompt)) {
      state.draft = submitted.prompt;
      if (!state.attachments.length) state.attachments = submitted.attachments;
      saveDraft();
      saveAttachments();
      note = "Your message is back in the composer; send it again once this is fixed.";
    } else if (submitted) {
      note = "Your newer draft is kept; the earlier message was not sent.";
    }
    state.submitted = null;
    saveSubmitted();
    const reason = last.outcome.message || "none was reported";
    showSendError(["Leg could not start the turn.", note, `Reason: ${reason}`].filter(Boolean).join(" "));
  }

  function attachmentContent(attachment) {
    return {
      type: "image",
      source: {
        type: "attachment",
        id: attachment.id,
        media_type: attachment.media_type,
        byte_len: attachment.byte_len,
        sha256: attachment.sha256,
      },
    };
  }

  function attachmentFromContent(block) {
    const source = block?.type === "image" && block.source?.type === "attachment"
      ? block.source
      : null;
    if (!source || typeof source.id !== "string" || typeof source.media_type !== "string" ||
      !Number.isSafeInteger(source.byte_len) || typeof source.sha256 !== "string") return null;
    return {
      id: source.id,
      media_type: source.media_type,
      byte_len: source.byte_len,
      sha256: source.sha256,
      name: "Attached image",
      preview_url: null,
    };
  }

  function readAttachments(sessionId) {
    try {
      const raw = window.sessionStorage.getItem(storageKey(attachmentPrefix, sessionId));
      if (!raw) return [];
      const parsed = JSON.parse(raw);
      if (!Array.isArray(parsed)) return [];
      return parsed.map((value) => {
        const attachment = attachmentFromContent({
          type: "image",
          source: {
            type: "attachment",
            id: value?.id,
            media_type: value?.media_type,
            byte_len: value?.byte_len,
            sha256: value?.sha256,
          },
        });
        return attachment && {
          ...attachment,
          name: typeof value?.name === "string" && value.name ? value.name.slice(0, 200) : "Attached image",
        };
      }).filter(Boolean);
    } catch {
      return [];
    }
  }

  function saveAttachments() {
    if (!state.sessionId) return;
    try {
      const persisted = state.attachments.map(({ id, media_type, byte_len, sha256, name }) => ({
        id, media_type, byte_len, sha256, name,
      }));
      window.sessionStorage.setItem(storageKey(attachmentPrefix, state.sessionId), JSON.stringify(persisted));
    } catch {
      // The browser may reject session storage; the host remains authoritative.
    }
  }

  function revokeAttachmentPreview(attachment) {
    if (attachment?.preview_url) URL.revokeObjectURL(attachment.preview_url);
  }

  function clearAttachments() {
    for (const attachment of state.attachments) revokeAttachmentPreview(attachment);
    state.attachments = [];
    saveAttachments();
  }

  function hydratePendingAttachments() {
    const saved = readAttachments(state.sessionId);
    if (saved.length) {
      state.attachments = saved;
      return;
    }
    const content = state.pending?.content;
    if (Array.isArray(content)) {
      state.attachments = content.map(attachmentFromContent).filter(Boolean);
      saveAttachments();
    } else {
      state.attachments = [];
    }
  }

  function absoluteWorkspace(value) {
    return value === "~" || /^~[\\/]/.test(value) || value.startsWith("/") ||
      /^[A-Za-z]:[\\/]/.test(value) || value.startsWith("\\\\");
  }

  let workspaceBrowserGeneration = 0;

  async function loadWorkspaceDirectory(path) {
    const generation = state.workspaceBrowser.generation;
    if (!state.workspaceBrowser.open || state.workspaceBrowser.busy) return;
    state.workspaceBrowser = { ...state.workspaceBrowser, busy: true, error: "" };
    publishThemeModel();
    try {
      const query = new URLSearchParams({ path });
      const listing = await api(`/api/fs/dirs?${query}`);
      if (!state.workspaceBrowser.open || state.workspaceBrowser.generation !== generation) return;
      state.workspaceBrowser = {
        ...state.workspaceBrowser,
        path: String(listing.path || ""),
        parent: listing.parent || null,
        directories: Array.isArray(listing.directories) ? listing.directories : [],
        busy: false,
      };
    } catch (error) {
      if (!state.workspaceBrowser.open || state.workspaceBrowser.generation !== generation) return;
      state.workspaceBrowser = {
        ...state.workspaceBrowser,
        busy: false,
        error: apiErrorText(error.code || "host_unavailable"),
      };
    }
    publishThemeModel();
  }

  function openWorkspaceBrowser(target) {
    if (target !== "welcome" && target !== "recovery") return;
    const generation = ++workspaceBrowserGeneration;
    state.workspaceBrowser = {
      open: true,
      target,
      path: "",
      parent: null,
      directories: [],
      busy: false,
      error: "",
      generation,
    };
    publishThemeModel();
    void loadWorkspaceDirectory("~");
  }

  function closeWorkspaceBrowser() {
    workspaceBrowserGeneration += 1;
    const target = state.workspaceBrowser.target;
    state.workspaceBrowser = { ...state.workspaceBrowser, open: false, busy: false };
    publishThemeModel();
    view.focus(target === "recovery" ? "recovery" : "workspace");
  }

  function navigateWorkspaceBrowser(name) {
    const { path, busy } = state.workspaceBrowser;
    if (!path || busy) return;
    const separator = path.includes("\\") && !path.includes("/") ? "\\" : "/";
    const childPath = /[\\/]$/.test(path) ? `${path}${name}` : `${path}${separator}${name}`;
    void loadWorkspaceDirectory(childPath);
  }

  function navigateWorkspaceBrowserUp() {
    const parent = state.workspaceBrowser.parent;
    if (parent && !state.workspaceBrowser.busy) void loadWorkspaceDirectory(parent);
  }

  function useWorkspaceBrowserPath() {
    const { path, target, busy } = state.workspaceBrowser;
    if (!path || busy) return;
    if (target === "recovery") {
      state.recoveryWorkspaceDraft = path;
      state.recoveryError = "";
    } else {
      state.workspaceDraft = path;
      state.setupError = "";
    }
    closeWorkspaceBrowser();
  }

  async function startConversation(workspace) {
    if (state.startBusy || state.attachmentBusy) return;
    const switchGeneration = state.switchGeneration;
    const cwd = String(workspace ?? state.workspaceDraft).trim();
    state.workspaceDraft = cwd;
    if (!absoluteWorkspace(cwd)) {
      showStartError(workspacePathHelp);
      view.focus("workspace");
      return;
    }
    state.startBusy = true;
    clearStartError();
    try {
      const session = await api("/api/sessions", { method: "POST", body: { cwd } });
      window.sessionStorage.setItem(workspaceKey, cwd);
      state.workspaceDraft = cwd;
      await refreshSessionList({ quiet: true });
      if (state.switchGeneration === switchGeneration) await activateSession(session.id);
    } catch (error) {
      showStartError(apiErrorText(error.code || "host_unavailable"));
    } finally {
      state.startBusy = false;
      publishThemeModel();
    }
  }

  async function activateSession(sessionId) {
    if (state.attachmentBusy && state.sessionId !== sessionId) return;
    if (state.sessionId && state.sessionId !== sessionId) saveCurrentSessionView();
    if (state.sessionId !== sessionId) {
      for (const attachment of state.attachments) revokeAttachmentPreview(attachment);
    }
    const switchGeneration = ++state.switchGeneration;
    cancelReconcileRetry();
    state.streamGeneration += 1;
    state.streamAbort?.abort();
    state.sessionId = sessionId;
    state.snapshot = null;
    state.active = null;
    state.cursor = 0;
    state.pending = readPending(sessionId);
    state.submitted = readSubmitted(sessionId);
    state.settledStartupTurnId = null;
    state.activeContent = null;
    hydratePendingAttachments();
    state.attachmentError = "";
    state.transcriptItems = [];
    state.loadingSession = true;
    state.renamingSessionId = null;
    state.renameDraft = "";
    state.renameError = "";
    state.showRecoveryForm = false;
    state.recoveryError = "";
    window.sessionStorage.setItem(sessionKey, sessionId);
    const savedDraft = window.sessionStorage.getItem(storageKey(draftPrefix, sessionId));
    state.draft = savedDraft !== null
      ? savedDraft
      : state.pending?.preserveDraft ? "" : state.pending?.prompt || "";
    state.sendError = "";
    setConnection("Opening conversation…");
    try {
      await api("/api/sessions/select", {
        method: "POST",
        body: { session_id: sessionId, tab_id: tabId },
      });
      const snapshot = await refreshSnapshot({ sessionId, switchGeneration });
      if (!snapshot || state.switchGeneration !== switchGeneration) return;
      state.loadingSession = false;
      renderAll();
      setConnection("Connected to local host.");
      connectEvents(state.cursor, state.sessionId, switchGeneration);
      if (state.pending) await reconcilePending({ sessionId: state.sessionId, switchGeneration });
      await refreshSessionList({ quiet: true });
    } catch (error) {
      if (state.switchGeneration !== switchGeneration || state.sessionId !== sessionId) return;
      if (error.status === 404) {
        cancelReconcileRetry();
        window.sessionStorage.removeItem(sessionKey);
        window.sessionStorage.removeItem(storageKey(pendingPrefix, sessionId));
        state.sessionId = null;
        state.pending = null;
        state.snapshot = null;
        state.loadingSession = false;
        setConnection("Conversation unavailable.");
        showStartError("This conversation is no longer available. Start a new conversation to continue.");
        return;
      }
      setConnection("Reconnecting…", true);
      state.loadingSession = false;
      renderAll();
      connectEvents(state.cursor);
      if (state.pending) void reconcilePending({ sessionId, switchGeneration });
    }
  }

  function readPending(sessionId) {
    try {
      const value = window.sessionStorage.getItem(storageKey(pendingPrefix, sessionId));
      if (!value) return null;
      const parsed = JSON.parse(value);
      if (!Number.isSafeInteger(parsed.request_id) || typeof parsed.prompt !== "string") return null;
      if (parsed.content !== undefined && parsed.content !== null && !Array.isArray(parsed.content)) return null;
      if (parsed.retry_turn_index !== undefined && parsed.retry_turn_index !== null
        && !Number.isSafeInteger(parsed.retry_turn_index)) return null;
      return parsed;
    } catch {
      return null;
    }
  }

  async function refreshSnapshot({ eventsArrived = false, sessionId = state.sessionId, switchGeneration = state.switchGeneration } = {}) {
    if (!sessionId) return null;
    const snapshot = await api(`/api/sessions/${encodeURIComponent(sessionId)}/snapshot`);
    if (state.sessionId !== sessionId || state.switchGeneration !== switchGeneration) return null;
    const savedId = state.sessionId;
    const boundSessionId = snapshot.session?.id !== savedId && !state.pending
      ? snapshot.session?.id
      : null;
    state.snapshot = snapshot;
    state.active = snapshot.active;
    state.cursor = Number(snapshot.cursor) || 0;
    if (boundSessionId) adoptBoundSession(savedId, boundSessionId, switchGeneration);
    settleStartupFailure();
    renderAll({ eventsArrived });
    return snapshot;
  }

  function bindSessionId(oldId, actualId) {
    if (!actualId || oldId === actualId) return;
    for (const prefix of [draftPrefix, pendingPrefix, submittedPrefix, attachmentPrefix]) {
      const oldKey = storageKey(prefix, oldId);
      const value = window.sessionStorage.getItem(oldKey);
      if (value !== null && window.sessionStorage.getItem(storageKey(prefix, actualId)) === null) {
        window.sessionStorage.setItem(storageKey(prefix, actualId), value);
      }
      window.sessionStorage.removeItem(oldKey);
    }
    view.rebindSessionId(oldId, actualId);
    state.sessionId = actualId;
    if (state.snapshot?.session?.id === oldId) state.snapshot.session.id = actualId;
    window.sessionStorage.setItem(sessionKey, actualId);
  }

  function adoptBoundSession(oldId, actualId, switchGeneration) {
    if (
      !oldId?.startsWith("draft-") ||
      !actualId ||
      actualId.startsWith("draft-") ||
      !isCurrentSession(oldId, switchGeneration)
    ) return false;
    bindSessionId(oldId, actualId);
    connectEvents(state.cursor, actualId, switchGeneration);
    void api("/api/sessions/select", {
      method: "POST",
      body: { session_id: actualId, tab_id: tabId },
    }).catch(() => {});
    void refreshSessionList({ quiet: true });
    return true;
  }

  function isCurrentSession(sessionId, switchGeneration) {
    return state.sessionId === sessionId && state.switchGeneration === switchGeneration;
  }

  function connectEvents(after, sessionId = state.sessionId, switchGeneration = state.switchGeneration) {
    if (!sessionId || !token) return;
    state.streamAbort?.abort();
    const controller = new AbortController();
    state.streamAbort = controller;
    const generation = ++state.streamGeneration;
    void eventLoop(sessionId, Number(after) || 0, controller, generation, switchGeneration);
  }

  async function eventLoop(sessionId, after, controller, generation, switchGeneration) {
    let delayMs = 400;
    while (!controller.signal.aborted && generation === state.streamGeneration && isCurrentSession(sessionId, switchGeneration)) {
      try {
        setConnection("Connected to local host.");
        const response = await fetch(
          `/api/sessions/${encodeURIComponent(sessionId)}/events?after=${encodeURIComponent(state.cursor || after)}`,
          {
            headers: { Authorization: `Bearer ${token}`, Accept: "text/event-stream" },
            cache: "no-store",
            credentials: "same-origin",
            signal: controller.signal,
          },
        );
        if (!response.ok || !response.body) throw new HostError("event_stream_unavailable", response.status);
        const reader = response.body.getReader();
        const decoder = new TextDecoder();
        let buffer = "";
        while (!controller.signal.aborted) {
          const { value, done } = await reader.read();
          if (done) break;
          buffer += decoder.decode(value, { stream: true });
          let boundary;
          while ((boundary = buffer.search(/\r?\n\r?\n/)) !== -1) {
            const frame = buffer.slice(0, boundary);
            const separator = buffer.slice(boundary).match(/^\r?\n\r?\n/)[0];
            buffer = buffer.slice(boundary + separator.length);
            handleSseFrame(frame, sessionId, switchGeneration);
          }
        }
        if (controller.signal.aborted || generation !== state.streamGeneration || !isCurrentSession(sessionId, switchGeneration)) return;
        throw new Error("The event stream ended.");
      } catch (error) {
        if (controller.signal.aborted || generation !== state.streamGeneration || !isCurrentSession(sessionId, switchGeneration)) return;
        setConnection("Reconnecting…", true);
        try {
          await refreshSnapshot({ sessionId, switchGeneration });
        } catch {
          // Keep the active snapshot and draft visible until the host returns.
        }
        await wait(delayMs, controller.signal);
        delayMs = Math.min(delayMs * 2, 5000);
      }
    }
  }

  function wait(milliseconds, signal) {
    return new Promise((resolve) => {
      const timeout = window.setTimeout(resolve, milliseconds);
      signal.addEventListener("abort", () => {
        window.clearTimeout(timeout);
        resolve();
      }, { once: true });
    });
  }

  function handleSseFrame(frame, sessionId, switchGeneration) {
    if (!isCurrentSession(sessionId, switchGeneration)) return;
    const fields = {};
    const dataLines = [];
    for (const line of frame.split(/\r?\n/)) {
      if (!line || line.startsWith(":")) continue;
      const colon = line.indexOf(":");
      if (colon < 0) continue;
      const key = line.slice(0, colon);
      const value = line.slice(colon + 1).replace(/^ /, "");
      if (key === "data") dataLines.push(value);
      else fields[key] = value;
    }
    if (!dataLines.length) return;
    let data;
    try {
      data = JSON.parse(dataLines.join("\n"));
    } catch {
      return;
    }
    if (fields.event === "reset") {
      const boundSessionId = data.session?.id;
      state.snapshot = data;
      state.active = data.active;
      state.cursor = Number(fields.id || data.cursor) || 0;
      if (!state.pending) adoptBoundSession(sessionId, boundSessionId, switchGeneration);
      settleStartupFailure();
      renderAll({ eventsArrived: true });
      if (state.pending) void reconcilePending();
      return;
    }
    if (fields.event !== "update") return;
    applyHostEvent(data, sessionId, switchGeneration);
  }

  function applyHostEvent(event, sessionId, switchGeneration) {
    if (!isCurrentSession(sessionId, switchGeneration)) return;
    const cursor = Number(event.cursor) || 0;
    if (cursor <= state.cursor) return;
    if (state.cursor && cursor > state.cursor + 1) {
      void refreshSnapshot({ eventsArrived: true, sessionId, switchGeneration }).catch(() => {});
      return;
    }
    state.cursor = cursor;
    const boundSessionId = event.kind === "stream" && event.data?.event === "turn_start"
      ? event.session_id
      : null;
    if (sessionId.startsWith("draft-") && boundSessionId && !boundSessionId.startsWith("draft-")) {
      adoptBoundSession(sessionId, boundSessionId, switchGeneration);
      if (state.pending) {
        // A check still running under the draft ID stops at the new ID.
        void reconcilePending({ sessionId: boundSessionId, switchGeneration });
      } else {
        void refreshSnapshot({ eventsArrived: true, sessionId: boundSessionId, switchGeneration })
          .catch(() => {});
      }
    }
    if (!state.active && event.kind === "accepted") {
      const requestId = Number(event.data?.request_id);
      const pendingPrompt = Number.isSafeInteger(requestId) && state.pending?.request_id === requestId
        ? state.pending.prompt
        : null;
      const provisional = {
        turn_id: event.turn_id,
        turn_index: null,
        prompt: pendingPrompt,
        text: "",
        status: "starting",
        started_at_ms: Date.now(),
        provider: null,
        model: null,
        active_tool: null,
        tools: [],
        tool_rounds: [],
        text_by_round: {},
      };
      state.active = provisional;
      if (pendingPrompt === null) {
        void refreshSnapshot({ eventsArrived: true, sessionId, switchGeneration }).then((snapshot) => {
          const snapshotSessionId = snapshot?.session?.id || sessionId;
          if (!snapshot || !isCurrentSession(snapshotSessionId, switchGeneration)) return;
          const receipt = snapshot.last_submission;
          const terminal = receipt?.request_id === requestId
            && !["accepted", "running"].includes(receipt.status);
          if (
            !snapshot.active
            && snapshot.turn_id === event.turn_id
            && !terminal
          ) {
            state.active = provisional;
            renderAll({ eventsArrived: true });
          }
        }).catch(() => {});
      }
    }
    if (event.kind === "stream" && event.data) applyStreamEvent(event.data);
    if (event.kind === "outcome") {
      void refreshSnapshot({ eventsArrived: true, sessionId, switchGeneration }).then((snapshot) => {
        if (snapshot && isCurrentSession(sessionId, switchGeneration)) {
          restoreFailedPrompt();
          void refreshSessionList({ quiet: true });
        }
      }).catch(() => {});
    } else {
      renderAll({ eventsArrived: event.kind === "stream" || event.kind === "accepted" });
    }
  }

  function applyStreamEvent(event) {
    if (!state.active) return;
    if (state.active.status !== "stopping") state.active.status = "running";
    // An event the host could not interpret carries only its raw `record`,
    // even when its name is a known one.
    if (event.record) return;
    if (event.event === "turn_start") {
      state.active.provider = event.provider || null;
      state.active.model = event.model || null;
      state.active.turn_index = Number.isSafeInteger(event.turn_index) ? event.turn_index : null;
      if (event.turn_index !== undefined && state.snapshot?.session?.display) {
        const metadata = state.snapshot.session.display["web.turn_metadata"] || {};
        metadata[String(event.turn_index)] = {
          ...metadata[String(event.turn_index)],
          provider: event.provider,
          model: event.model,
          started_at_ms: Date.now(),
        };
        state.snapshot.session.display["web.turn_metadata"] = metadata;
      }
    } else if (event.event === "route_switch") {
      state.active.model = event.to_model;
      state.active.route_switches = [...(state.active.route_switches || []), {
        from_model: event.from_model,
        to_model: event.to_model,
        reason: event.reason,
      }];
    } else if (event.event === "text_delta") {
      const text = event.text || "";
      state.active.text += text;
      const roundIndex = Number.isSafeInteger(event.round_index) ? event.round_index : 0;
      const blockIndex = Number.isSafeInteger(event.block_index) ? event.block_index : 0;
      state.active.text_by_round ||= {};
      const roundText = state.active.text_by_round[String(roundIndex)] ||= {};
      roundText[String(blockIndex)] = (roundText[String(blockIndex)] || "") + text;
      const round = state.active.tool_rounds?.[roundIndex];
      if (round && !round.canonical) {
        round.content = provisionalToolRoundContent(state.active, roundIndex);
      }
    } else if (event.event === "tool_round") {
      const roundIndex = Number.isSafeInteger(event.round_index)
        ? event.round_index
        : (state.active.tool_rounds || []).length;
      if (event.model) state.active.model = event.model;
      state.active.tool_rounds ||= [];
      state.active.tool_rounds[roundIndex] = {
        content: Array.isArray(event.content) ? event.content : [],
        canonical: true,
      };
    } else if (event.event === "tool_call") {
      const roundIndex = Number.isSafeInteger(event.round_index) ? event.round_index : 0;
      const tool = {
        tool_use_id: event.tool_use_id,
        tool_name: event.tool_name,
        input: event.input,
        status: "running",
        round_index: roundIndex,
        call_observed_at_ms: event.observed_at_ms,
      };
      state.active.tools ||= [];
      state.active.tools.push(tool);
      state.active.active_tool = tool;
      state.active.tool_rounds ||= [];
      const round = state.active.tool_rounds[roundIndex];
      if (!round || !round.canonical) {
        state.active.tool_rounds[roundIndex] = {
          content: provisionalToolRoundContent(state.active, roundIndex),
          canonical: false,
        };
      }
    } else if (event.event === "tool_result") {
      const tool = [...(state.active.tools || [])].reverse().find((candidate) => candidate.tool_use_id === event.tool_use_id);
      if (tool) {
        tool.status = event.status;
        tool.output = event.output;
        tool.result_observed_at_ms = event.observed_at_ms;
      }
      state.active.active_tool = null;
    } else if (event.event === "turn_end") {
      state.active.capped = Boolean(event.capped);
      const servingModel = event.response?.exchange?.exchange?.request?.model;
      if (servingModel) state.active.model = servingModel;
    }
  }

  function provisionalToolRoundContent(active, roundIndex) {
    const textBlocks = active.text_by_round?.[String(roundIndex)] || {};
    const content = Object.entries(textBlocks)
      .sort(([left], [right]) => Number(left) - Number(right))
      .filter(([, text]) => text)
      .map(([, text]) => ({ type: "text", text }));
    for (const tool of active.tools || []) {
      if (tool.round_index !== roundIndex) continue;
      content.push({
        type: "tool_use",
        id: tool.tool_use_id,
        name: tool.tool_name,
        input: tool.input,
      });
    }
    return content;
  }

  function liveReplyText(active, toolRounds = []) {
    const text = active?.text || "";
    const roundText = (toolRounds || [])
      .flatMap((round) => round.content || [])
      .filter((block) => block?.type === "text" && typeof block.text === "string")
      .map((block) => block.text)
      .join("");
    if (roundText && text.startsWith(roundText)) return text.slice(roundText.length);

    const textByRound = active?.text_by_round;
    if (!textByRound || typeof textByRound !== "object" || !Object.keys(textByRound).length) return text;
    const toolRoundIndices = new Set((toolRounds || []).map((round) => round.roundIndex));
    const parts = [];
    for (const [roundIndex, blocks] of Object.entries(textByRound)
      .sort(([left], [right]) => Number(left) - Number(right))) {
      if (toolRoundIndices.has(Number(roundIndex))) continue;
      parts.push(...Object.entries(blocks || {})
        .sort(([left], [right]) => Number(left) - Number(right))
        .map(([, text]) => text));
    }
    return parts.join("");
  }

  function currentStatus() {
    if (state.reconnecting) return { text: "Reconnecting", busy: Boolean(state.active) };
    if (state.submitting) return { text: "Starting", busy: true };
    if (state.active) {
      const activeStatus = state.active.status || "running";
      if (activeStatus === "stopping") return { text: "Stopping", busy: true };
      if (activeStatus === "starting") return { text: "Starting", busy: true };
      return { text: "Running", busy: true };
    }
    const last = state.snapshot?.last_submission;
    if (!last) return { text: "Idle", busy: false };
    if (state.snapshot?.recovery_required || last.status === "incomplete") return { text: "Incomplete", busy: false };
    if (last.status === "running" || last.status === "accepted") return { text: "Incomplete", busy: false };
    if (last.status === "succeeded" && last.outcome?.capped) return { text: "Capped", busy: false };
    if (last.status === "succeeded") return { text: "Succeeded", busy: false };
    if (last.status === "failed") return { text: "Failed", busy: false };
    if (last.status === "stopped") return { text: "Interrupted", busy: false };
    return { text: "Idle", busy: false };
  }

  function readOnly(value, cache = new WeakMap()) {
    if (!value || typeof value !== "object") return value;
    if (cache.has(value)) return cache.get(value);
    const proxy = new Proxy(value, {
      get(target, key, receiver) {
        return readOnly(Reflect.get(target, key, receiver), cache);
      },
      set() { throw new TypeError("Theme view models are read-only."); },
      deleteProperty() { throw new TypeError("Theme view models are read-only."); },
      defineProperty() { throw new TypeError("Theme view models are read-only."); },
    });
    cache.set(value, proxy);
    return proxy;
  }

  function publishThemeModel(renderOptions = {}) {
    if (typeof view?.render !== "function" || typeof viewActions === "undefined") return;
    const status = currentStatus();
    const session = state.snapshot?.session;
    const retryableTurnIndices = (session?.turns || [])
      .filter((turn) => canRetryTurn(turn))
      .map((turn) => Number(turn.turn_index));
    const model = readOnly({
      selectedSessionId: state.sessionId,
      sessions: state.sessions,
      session,
      snapshot: state.snapshot,
      transcript: state.transcriptItems,
      active: state.active,
      pending: state.pending,
      attachments: state.attachments,
      attachmentBusy: state.attachmentBusy,
      draft: state.draft,
      workspaceDraft: state.workspaceDraft,
      recoveryWorkspaceDraft: state.recoveryWorkspaceDraft,
      workspaceBrowser: state.workspaceBrowser,
      renameDraft: state.renameDraft,
      submitting: state.submitting,
      startBusy: state.startBusy,
      renamingSessionId: state.renamingSessionId,
      showRecoveryForm: state.showRecoveryForm,
      loadingSession: state.loadingSession,
      errors: {
        sessionList: state.sessionListError,
        setup: state.setupError,
        send: state.sendError,
        attachments: state.attachmentError,
        rename: state.renameError,
        recovery: state.recoveryError,
      },
      status,
      availability: {
        send: !status.busy && !state.reconnecting && !state.submitting && !state.pending && !state.attachmentBusy &&
          !sessionWorkspaceMissing(session) && !session?.read_only,
        attach: Boolean(state.sessionId && !status.busy && !state.reconnecting && !state.submitting &&
          !state.pending && !session?.read_only && !state.attachmentBusy),
        stop: Boolean(state.active && state.active.status !== "stopping" && !state.reconnecting),
        retrySameSend: Boolean(state.pending?.retryAllowed && !status.busy && !state.submitting && !state.attachmentBusy),
        createSession: !status.busy && !state.reconnecting && !state.submitting && !state.pending && !state.attachmentBusy,
      },
      connection: { text: state.connectionText, reconnecting: state.reconnecting },
      retryableTurnIndices,
      renderOptions,
      features,
    });
    view.render(model, viewActions);
  }

  function renderStatus() {
    publishThemeModel();
  }

  function renderAll(options = {}) {
    state.transcriptItems = buildTranscriptItems();
    publishThemeModel(options);
  }

  function actionableFailureMessage(turn) {
    const message = typeof turn.failure_message === "string" ? turn.failure_message : "";
    return message.includes("image_input_unsupported") &&
      !message.includes("Remove the image or switch models explicitly.")
      ? `${message} Remove the image or switch models explicitly.`
      : message;
  }

  function renderSessionList() {
    publishThemeModel();
  }

  function canRetryTurn(turn) {
    const session = state.snapshot?.session;
    const lastStatus = state.snapshot?.last_submission?.status;
    return Boolean(
      turn && ["failed", "interrupted"].includes(turn.outcome) &&
      state.snapshot && !state.snapshot.recovery_required && Number.isSafeInteger(state.snapshot.next_request_id) &&
      !["running", "accepted"].includes(lastStatus) &&
      !currentStatus().busy && !state.active && !state.reconnecting && !state.submitting && !state.pending &&
      !state.attachmentBusy &&
      !session?.read_only && !sessionWorkspaceMissing(session) &&
      session?.run_state !== "active" && !session?.pending_new_turn
    );
  }

  function buildTranscriptItems() {
    const session = state.snapshot?.session;
    if (!session) return [];
    const metadataByIndex = session.display?.["web.turn_metadata"] || {};
    const observationsByIndex = session.display?.["web.tool_observations"] || {};
    const turns = session.turns || [];
    const items = [];
    let activeAttached = false;

    for (const turn of turns) {
      const turnIndex = Number(turn.turn_index);
      const metadata = metadataByIndex[String(turn.turn_index)] || {};
      let live = null;
      if (state.active && Number.isSafeInteger(state.active.turn_index)) {
        live = state.active.turn_index === turnIndex ? state.active : null;
      } else if (
        state.active &&
        !activeAttached &&
        turn === turns.at(-1) &&
        turn.outcome === "incomplete" &&
        turn.prompt === state.active.prompt
      ) {
        live = state.active;
      }
      if (live) activeAttached = true;
      const key = `turn-${turn.turn_index}-user`;
      const toolRounds = mergeTurnToolRounds(turn, live);
      items.push({
        key,
        assistantKey: `turn-${turn.turn_index}-assistant`,
        turnIndex,
        prompt: turn.prompt || "",
        content: turn.content || (state.pending && state.pending.request_id === state.snapshot?.last_submission?.request_id
          ? state.pending.content
          : null),
        reply: (live ? liveReplyText(live, toolRounds) : "") || turn.reply || "",
        failureMessage: actionableFailureMessage(turn),
        outcome: turn.outcome || "incomplete",
        active: live,
        provider: live?.provider || metadata.provider,
        model: live?.model || metadata.model,
        capped: Boolean(live?.capped || metadata.capped),
        routeSwitches: (live ? live.route_switches : turn.route_switches) || [],
        toolRounds,
        tools: mergeTurnTools({
          sessionId: session.id,
          turnIndex,
          turn,
          live,
          toolRounds,
          observations: observationsByIndex[String(turn.turn_index)] || {},
        }),
      });
    }

    if (state.active && !activeAttached) {
      const turnIndex = Number.isSafeInteger(state.active.turn_index) ? state.active.turn_index : null;
      const metadata = turnIndex === null ? null : metadataByIndex[String(turnIndex)] || null;
      const observation = turnIndex === null ? {} : observationsByIndex[String(turnIndex)] || {};
      const toolRounds = mergeTurnToolRounds({ tool_rounds: [] }, state.active);
      items.push({
        key: turnIndex === null
          ? `active-${state.active.turn_id || "current"}-user`
          : `turn-${turnIndex}-user`,
        assistantKey: turnIndex === null
          ? `active-${state.active.turn_id || "current"}-assistant`
          : `turn-${turnIndex}-assistant`,
        turnIndex,
        prompt: state.active.prompt || "",
        content: state.active?.content || state.activeContent || state.pending?.content || null,
        reply: liveReplyText(state.active, toolRounds),
        failureMessage: "",
        outcome: "incomplete",
        active: state.active,
        provider: state.active.provider || metadata?.provider,
        model: state.active.model || metadata?.model,
        capped: Boolean(state.active.capped || metadata?.capped),
        routeSwitches: state.active.route_switches || [],
        toolRounds,
        tools: mergeTurnTools({
          sessionId: session.id,
          turnIndex: turnIndex ?? `active:${state.active.turn_id || "current"}`,
          turn: { tools: [] },
          live: state.active,
          toolRounds,
          observations: observation,
        }),
      });
    }
    return items;
  }

  function mergeTurnToolRounds(turn, live) {
    const byIndex = new Map();
    for (const [roundIndex, content] of (turn.tool_rounds || []).entries()) {
      if (Array.isArray(content)) byIndex.set(roundIndex, { roundIndex, content });
    }
    for (const [roundIndex, entry] of (live?.tool_rounds || []).entries()) {
      if (!entry) continue;
      const content = Array.isArray(entry) ? entry : entry.content;
      if (!Array.isArray(content)) continue;
      if (Array.isArray(entry) || entry.canonical || !byIndex.has(roundIndex)) {
        byIndex.set(roundIndex, { roundIndex, content });
      }
    }
    return [...byIndex.values()].sort((left, right) => left.roundIndex - right.roundIndex);
  }

  function mergeTurnTools({ sessionId, turnIndex, turn, live, toolRounds, observations }) {
    const toolsById = new Map();
    const outcome = turn.outcome || "incomplete";
    const currentlyRunning = Boolean(live && ["starting", "running", "stopping"].includes(live.status));
    for (const saved of turn.tools || []) {
      const id = String(saved.tool_use_id ?? "");
      const result = saved.result || null;
      const status = result?.status || (currentlyRunning
        ? "pending"
        : outcome === "interrupted"
          ? "interrupted"
          : ["incomplete", "failed"].includes(outcome)
            ? "missing"
            : "unavailable");
      const observation = observations && Object.hasOwn(observations, id) ? observations[id] : {};
      const failedResult = result && ["failed", "denied"].includes(result.status);
      toolsById.set(id, {
        id,
        name: saved.tool_name || "tool",
        input: saved.input,
        status,
        output: failedResult ? undefined : result?.result,
        error: result?.error ?? (failedResult ? result?.result : undefined),
        callObservedAt: observation.call_observed_at_ms,
        resultObservedAt: observation.result_observed_at_ms,
        identity: disclosureKey(sessionId, turnIndex, id),
      });
    }
    for (const streamed of live?.tools || []) {
      const id = String(streamed.tool_use_id ?? "");
      const previous = toolsById.get(id) || {
        id,
        name: streamed.tool_name || "tool",
        input: streamed.input,
        status: "pending",
        output: undefined,
        error: undefined,
        callObservedAt: undefined,
        resultObservedAt: undefined,
        identity: disclosureKey(sessionId, turnIndex, id),
      };
      const hasSavedResult = previous.status === "completed" || previous.status === "failed" || previous.status === "denied";
      const streamedStatus = streamed.status === "running" ? "pending" : streamed.status || previous.status;
      const streamedFailure = ["failed", "denied"].includes(streamedStatus);
      toolsById.set(id, {
        ...previous,
        name: streamed.tool_name || previous.name,
        input: streamed.input === undefined ? previous.input : streamed.input,
        status: hasSavedResult ? previous.status : streamedStatus,
        output: streamed.output === undefined || streamedFailure ? previous.output : streamed.output,
        error: streamed.error === undefined
          ? streamedFailure && streamed.output !== undefined ? streamed.output : previous.error
          : streamed.error,
        callObservedAt: streamed.call_observed_at_ms ?? previous.callObservedAt,
        resultObservedAt: streamed.result_observed_at_ms ?? previous.resultObservedAt,
      });
    }
    for (const round of toolRounds || []) {
      for (const block of round.content || []) {
        const id = String(block?.type === "tool_use" ? block.id ?? "" : "");
        if (!id || toolsById.has(id)) continue;
        toolsById.set(id, {
          id,
          name: block.name || "tool",
          input: block.input,
          status: currentlyRunning ? "pending" : "unavailable",
          output: undefined,
          error: undefined,
          callObservedAt: undefined,
          resultObservedAt: undefined,
          identity: disclosureKey(sessionId, turnIndex, id),
        });
      }
    }
    return [...toolsById.values()];
  }

  function disclosureKey(sessionId, turnIndex, toolUseId) {
    return JSON.stringify([sessionId, turnIndex, toolUseId]);
  }

  function promptHash(prompt, content = null) {
    const sortJson = (value) => {
      if (Array.isArray(value)) return value.map(sortJson);
      if (value && typeof value === "object") {
        return Object.fromEntries(Object.keys(value).sort().map((key) => [key, sortJson(value[key])]));
      }
      return value;
    };
    const canonicalContent = content === null ? null : content.map((block) => {
      switch (block?.type) {
        case "text":
          return { type: "text", text: block.text };
        case "image":
          return {
            type: "image",
            source: {
              type: "attachment",
              media_type: block.source?.media_type,
              byte_len: block.source?.byte_len,
              sha256: block.source?.sha256,
            },
          };
        case "thinking":
          return { type: "thinking", thinking: block.thinking, signature: block.signature };
        case "tool_use":
          return { type: "tool_use", id: block.id, name: block.name, input: sortJson(block.input) };
        case "tool_result": {
          const result = { type: "tool_result", tool_use_id: block.tool_use_id, content: block.content };
          if (block.is_error !== undefined && block.is_error !== null) result.is_error = block.is_error;
          return result;
        }
        default:
          return block;
      }
    });
    const canonical = content === null
      ? prompt
      : JSON.stringify({ prompt, content: canonicalContent });
    const bytes = new TextEncoder().encode(canonical);
    return crypto.subtle.digest("SHA-256", bytes).then((digest) =>
      [...new Uint8Array(digest)].map((value) => value.toString(16).padStart(2, "0")).join(""),
    );
  }

  async function submitPrompt({ retry = false, recordedPrompt = null, recordedContent = null, recordedTurnIndex = null, preserveDraft = false } = {}) {
    if (!state.sessionId || state.submitting || state.active || state.reconnecting || state.attachmentBusy) return;
    const sessionId = state.sessionId;
    const switchGeneration = state.switchGeneration;
    if (retry) {
      if (!state.pending?.retryAllowed) return;
    } else {
      const prompt = typeof recordedPrompt === "string" ? recordedPrompt : state.draft;
      if (!prompt.trim()) return;
      if (state.pending) return;
      if (sessionWorkspaceMissing(state.snapshot?.session)) {
        showSendError("Choose an existing workspace folder for this session before sending.");
        return;
      }
      const requestId = state.snapshot.next_request_id;
      if (!Number.isSafeInteger(requestId)) {
        showSendError("The host cannot provide a new send ID. Reload the conversation before sending.");
        return;
      }
      if (preserveDraft) saveDraft();
      state.preserveDraftRetry = preserveDraft ? { sessionId, requestId } : null;
      state.pending = {
        request_id: requestId,
        prompt,
        content: Number.isSafeInteger(recordedTurnIndex)
          ? null
          : Array.isArray(recordedContent)
            ? recordedContent
            : state.attachments.length ? state.attachments.map(attachmentContent) : null,
        retry_turn_index: Number.isSafeInteger(recordedTurnIndex) ? recordedTurnIndex : null,
        phase: "sending",
        retryAllowed: false,
        preserveDraft,
      };
      savePending();
    }

    const pending = state.pending;
    if (!pending) return;
    state.submitting = true;
    showSendError("");
    state.attachmentError = "";
    renderStatus();
    try {
      const attachmentIds = Array.isArray(pending.content)
        ? pending.content
          .map((block) => block?.type === "image" && block.source?.type === "attachment"
            ? block.source.id
            : null)
          .filter((id) => typeof id === "string")
        : null;
      const receipt = await api(`/api/sessions/${encodeURIComponent(sessionId)}/submit`, {
        method: "POST",
        body: Object.assign(
          { request_id: pending.request_id, prompt: pending.prompt },
          attachmentIds === null ? {} : { attachments: attachmentIds },
          Number.isSafeInteger(pending.retry_turn_index)
            ? { retry_turn_index: pending.retry_turn_index }
            : {},
        ),
      });
      if (!isCurrentSession(sessionId, switchGeneration)) return;
      await acceptSubmission(receipt, pending, { sessionId, switchGeneration });
    } catch (error) {
      // A reset event may already have settled this send.
      if (state.pending !== pending || !isCurrentSession(sessionId, switchGeneration)) return;
      if (error instanceof HostError) {
        if (error.code === "session_busy") {
          state.pending = null;
          savePending();
          clearAttachments();
          saveDraft();
          showSendError(apiErrorText(error.code));
          await refreshSnapshot({ sessionId, switchGeneration }).catch(() => {});
          await refreshSessionList({ quiet: true });
        } else if (error.code === "submission_id_conflict" || error.code === "submission_id_stale" || error.code === "submission_id_unexpected") {
          state.pending.phase = "conflict";
          state.pending.retryAllowed = false;
          savePending();
          clearAttachments();
          showSendError(apiErrorText(error.code));
        } else {
          state.pending = null;
          savePending();
          if (error.code.startsWith("attachment_") || error.code === "invalid_content") clearAttachments();
          showSendError(apiErrorText(error.code));
        }
      } else {
        state.pending.phase = "unknown";
        state.pending.retryAllowed = false;
        savePending();
        setConnection("Checking send status…", true);
        await reconcilePending({ sessionId, switchGeneration });
        if (state.pending === pending && !state.reconcileRetry && isCurrentSession(sessionId, switchGeneration)) {
          showSendError("The send response was lost. The host status was checked; use Retry same send only if it was not accepted.");
        }
      }
    } finally {
      state.submitting = false;
      renderStatus();
    }
  }

  async function acceptSubmission(receipt, pending, { sessionId, switchGeneration }) {
    const oldId = sessionId;
    if (!isCurrentSession(oldId, switchGeneration)) return;
    const actualId = receipt.session_id || oldId;
    if (actualId !== oldId) {
      state.streamGeneration += 1;
      state.streamAbort?.abort();
      bindSessionId(oldId, actualId);
    }
    const currentPending = state.pending;
    if (state.active && pending.content) state.active.content = pending.content;
    state.activeContent = pending.content || null;
    recordSubmission(pending);
    state.pending = null;
    savePending();
    if (!pending.preserveDraft) clearAttachments();
    if (!pending.preserveDraft && state.draft === pending.prompt) state.draft = "";
    saveDraft();
    await api("/api/sessions/select", {
      method: "POST",
      body: { session_id: actualId, tab_id: tabId },
    }).catch(() => {});
    if (!isCurrentSession(actualId, switchGeneration)) return;
    try {
      await refreshSnapshot({ sessionId: actualId, switchGeneration });
      if (!isCurrentSession(actualId, switchGeneration)) return;
      setConnection("Connected to local host.");
    } catch {
      setConnection("Reconnecting…", true);
    }
    connectEvents(state.cursor, actualId, switchGeneration);
    await refreshSessionList({ quiet: true });
    if (!isCurrentSession(actualId, switchGeneration)) return;
    const last = state.snapshot?.last_submission;
    if (last?.request_id === pending.request_id && isStartupFailure(last)) return;
    if (receipt.status === "failed" || receipt.status === "incomplete" || receipt.status === "stopped") {
      if (!pending.preserveDraft && !state.draft.trim()) state.draft = pending.prompt;
      saveDraft();
      showSendError(pending.preserveDraft
        ? "The retry did not complete. Your separate composer draft is preserved."
        : "The turn did not complete. Its prompt is kept so you can edit or send it again deliberately.");
    }
    if (currentPending?.request_id !== pending.request_id) return;
  }

  // Makes one attempt. A failed snapshot request schedules the next one, so
  // no caller waits for the backoff.
  async function reconcilePending({
    sessionId = state.sessionId,
    switchGeneration = state.switchGeneration,
    retryDelayMs = 400,
  } = {}) {
    if (!state.pending || !sessionId || !isCurrentSession(sessionId, switchGeneration)) return;
    const pending = state.pending;
    const isCurrent = () => state.pending === pending && isCurrentSession(sessionId, switchGeneration);
    cancelReconcileRetry();
    try {
      const snapshot = await refreshSnapshot({ sessionId, switchGeneration });
      if (!snapshot || !isCurrent()) return;
    } catch {
      if (!isCurrent()) return;
      setConnection("Reconnecting…", true);
      showSendError("The send response was lost and the host status check failed. Checking again…");
      cancelReconcileRetry();
      const retry = new AbortController();
      state.reconcileRetry = retry;
      void wait(retryDelayMs, retry.signal).then(() => {
        if (retry.signal.aborted || !isCurrent()) return;
        void reconcilePending({ sessionId, switchGeneration, retryDelayMs: Math.min(retryDelayMs * 2, 5000) });
      });
      return;
    }
    const snapshot = state.snapshot;
    const receipt = snapshot.last_submission;
    if (Number(snapshot.high_water) >= pending.request_id) {
      if (receipt?.request_id === pending.request_id) {
        const expectedHash = Number.isSafeInteger(pending.retry_turn_index)
          ? null
          : await promptHash(pending.prompt, pending.content ?? null);
        if (!isCurrent()) return;
        if (expectedHash !== null && receipt.prompt_sha256 !== expectedHash) {
          pending.phase = "conflict";
          pending.retryAllowed = false;
          savePending();
          clearAttachments();
          showSendError("This send ID was accepted with different text in another tab. Your draft is preserved; inspect the current conversation before sending again.");
          return;
        }
        const actualId = receipt.session_id || snapshot.session.id;
        if (actualId && actualId !== state.sessionId) {
          adoptBoundSession(state.sessionId, actualId, switchGeneration);
        }
        // An accepted send may still be starting, so its prompt and images stay
        // available until the outcome is known.
        recordSubmission(pending);
        if (isStartupFailure(receipt)) {
          state.pending = null;
          savePending();
          settleStartupFailure();
          setConnection("Connected to local host.");
          renderAll();
          return;
        }
        const completedWithError = ["failed", "incomplete", "stopped"].includes(receipt.status);
        state.pending = null;
        savePending();
        if (!pending.preserveDraft) clearAttachments();
        if (!pending.preserveDraft && !completedWithError && state.draft === pending.prompt) state.draft = "";
        if (!pending.preserveDraft && completedWithError && !state.draft.trim()) state.draft = pending.prompt;
        saveDraft();
        showSendError(completedWithError
          ? pending.preserveDraft
            ? "The retry did not complete. Your separate composer draft is preserved."
            : "The turn did not complete. Its prompt is kept so you can edit or send it again deliberately."
          : "");
        setConnection("Connected to local host.");
        renderAll();
        return;
      }
      pending.phase = "conflict";
      pending.retryAllowed = false;
      savePending();
      showSendError("Another send advanced this conversation before this one could be confirmed. Your draft is preserved; reload before sending again.");
      return;
    }
    if (Number(snapshot.next_request_id) === pending.request_id) {
      pending.phase = "unaccepted";
      pending.retryAllowed = true;
      savePending();
      setConnection("Connected to local host.");
      showSendError("The host has not accepted this send. You can retry it safely with the same ID and text.");
      renderAll();
      return;
    }
    pending.phase = "conflict";
    pending.retryAllowed = false;
    savePending();
    showSendError("The host could not confirm this send. Your draft is preserved; reload the conversation before sending again.");
  }

  function restoreFailedPrompt() {
    if (!state.snapshot || state.draft.trim()) return;
    const last = state.snapshot.last_submission;
    if (!last || !["failed", "incomplete", "stopped"].includes(last.status)) return;
    if (isStartupFailure(last)) return;
    if (state.preserveDraftRetry?.sessionId === state.sessionId && state.preserveDraftRetry.requestId === last.request_id) return;
    const turns = state.snapshot.session?.turns || [];
    // A send stopped before its turn started has no recorded turn, so the last
    // recorded one may belong to an earlier send.
    const prompt = submittedFor(last)?.prompt || turns[turns.length - 1]?.prompt;
    if (prompt) {
      state.draft = prompt;
      saveDraft();
      showSendError("The turn did not complete. Its prompt is kept so you can edit or send it again deliberately.");
    }
  }

  async function stopTurn() {
    if (!state.sessionId || !state.active || state.active.status === "stopping") return;
    const sessionId = state.sessionId;
    const switchGeneration = state.switchGeneration;
    state.active.status = "stopping";
    renderAll();
    try {
      await api(`/api/sessions/${encodeURIComponent(sessionId)}/stop`, { method: "POST", body: {} });
      await refreshSnapshot({ sessionId, switchGeneration });
      if (!isCurrentSession(sessionId, switchGeneration)) return;
      setConnection("Connected to local host.");
    } catch (error) {
      try {
        await refreshSnapshot({ sessionId, switchGeneration });
        if (!isCurrentSession(sessionId, switchGeneration)) return;
        setConnection("Connected to local host.");
      } catch {
        if (state.active) state.active.status = "running";
        renderAll();
        setConnection("Reconnecting…", true);
      }
      showSendError(apiErrorText(error.code || "host_unavailable"));
    }
  }

  function openNewConversation() {
    if (state.active || state.pending || state.submitting || state.attachmentBusy) return;
    saveCurrentSessionView();
    for (const attachment of state.attachments) revokeAttachmentPreview(attachment);
    state.attachments = [];
    state.attachmentError = "";
    state.attachmentBusy = false;
    state.switchGeneration += 1;
    cancelReconcileRetry();
    state.streamGeneration += 1;
    state.streamAbort?.abort();
    state.sessionId = null;
    state.snapshot = null;
    state.active = null;
    state.cursor = 0;
    state.pending = null;
    state.submitted = null;
    state.transcriptItems = [];
    window.sessionStorage.removeItem(sessionKey);
    state.renamingSessionId = null;
    state.renameDraft = "";
    state.renameError = "";
    state.showRecoveryForm = false;
    state.recoveryError = "";
    state.workspaceDraft = window.sessionStorage.getItem(workspaceKey) || "";
    state.draft = "";
    state.setupError = "";
    setConnection("Connected to local host.");
    view.focus("workspace");
  }

  async function renameSession(value) {
    const sessionId = state.renamingSessionId;
    if (!sessionId) return;
    const name = String(value ?? state.renameDraft).trim();
    state.renameDraft = name;
    if (!name) {
      state.renameError = "Enter a name for this session.";
      publishThemeModel();
      view.focus("rename");
      return;
    }
    try {
      await api(`/api/sessions/${encodeURIComponent(sessionId)}`, { method: "PATCH", body: { name } });
      state.renamingSessionId = null;
      state.renameError = "";
      await refreshSessionList();
      if (sessionId === state.sessionId) await refreshSnapshot();
    } catch (error) {
      state.renameError = apiErrorText(error.code || "host_unavailable");
      publishThemeModel();
    }
  }

  async function setSessionWorkspace(value) {
    const sessionId = state.sessionId;
    const switchGeneration = state.switchGeneration;
    if (!sessionId) return;
    const cwd = String(value ?? state.recoveryWorkspaceDraft).trim();
    state.recoveryWorkspaceDraft = cwd;
    if (!absoluteWorkspace(cwd)) {
      state.recoveryError = workspacePathHelp;
      publishThemeModel();
      view.focus("recovery");
      return;
    }
    try {
      await api(`/api/sessions/${encodeURIComponent(sessionId)}/workspace`, { method: "PUT", body: { cwd } });
      if (!isCurrentSession(sessionId, switchGeneration)) return;
      state.recoveryError = "";
      state.showRecoveryForm = false;
      state.recoveryWorkspaceDraft = "";
      window.sessionStorage.setItem(workspaceKey, cwd);
      state.workspaceDraft = cwd;
      await refreshSessionList({ quiet: true });
      await refreshSnapshot({ sessionId, switchGeneration });
    } catch (error) {
      if (!isCurrentSession(sessionId, switchGeneration)) return;
      state.recoveryError = apiErrorText(error.code || "host_unavailable");
      publishThemeModel();
    }
  }

  function updateDraft(value) {
    state.draft = String(value ?? "");
    saveDraft();
    renderStatus();
  }

  function normalizedImageType(value) {
    return String(value || "").split(";", 1)[0].trim().toLowerCase();
  }

  function encodedImageBytes(rawBytes) {
    return Math.ceil(rawBytes / 3) * 4;
  }

  async function selectAttachmentFiles(files) {
    if (!state.sessionId || state.attachmentBusy || state.active || state.pending || state.submitting) return;
    const sessionId = state.sessionId;
    const switchGeneration = state.switchGeneration;
    const selected = Array.from(files || []);
    if (!selected.length) return;
    const normalized = selected.map((file) => ({ file, mediaType: normalizedImageType(file.type) }));
    const invalid = normalized.find(({ file, mediaType }) => {
      return !SUPPORTED_IMAGE_TYPES.has(mediaType) || file.size > MAX_RAW_IMAGE_BYTES;
    });
    const currentEncoded = state.attachments.reduce(
      (total, attachment) => total + encodedImageBytes(Number(attachment.byte_len) || 0),
      0,
    );
    const selectedEncoded = normalized.reduce((total, { file }) => total + encodedImageBytes(file.size), 0);
    if (invalid || currentEncoded + selectedEncoded > MAX_IMAGE_REQUEST_BYTES) {
      state.attachmentError = invalid && !SUPPORTED_IMAGE_TYPES.has(invalid.mediaType)
        ? "Only JPEG, PNG, GIF, and WebP images can be attached."
        : invalid
          ? "That image is over the fixed 10 MB encoded limit."
          : "These images exceed the fixed 32 MB encoded request limit.";
      publishThemeModel();
      return;
    }
    state.attachmentBusy = true;
    state.attachmentError = "";
    publishThemeModel();
    try {
      for (const { file, mediaType } of normalized) {
        const reference = await uploadAttachment(file, sessionId);
        if (!reference || typeof reference.id !== "string" || reference.media_type !== mediaType ||
          !Number.isSafeInteger(reference.byte_len) || typeof reference.sha256 !== "string") {
          throw new HostError("attachment_invalid", 400);
        }
        if (!isCurrentSession(sessionId, switchGeneration)) {
          await deleteStagedAttachment(sessionId, reference.id);
          return;
        }
        state.attachments.push({
          id: reference.id,
          media_type: reference.media_type,
          byte_len: reference.byte_len,
          sha256: reference.sha256,
          name: file.name && file.name !== "blob" ? file.name.slice(0, 200) : "Pasted image",
          preview_url: URL.createObjectURL(file),
        });
        saveAttachments();
        publishThemeModel();
      }
    } catch (error) {
      if (isCurrentSession(sessionId, switchGeneration)) {
        state.attachmentError = apiErrorText(error.code || "attachment_unavailable");
      }
    } finally {
      state.attachmentBusy = false;
      if (isCurrentSession(sessionId, switchGeneration)) publishThemeModel();
    }
  }

  async function removeAttachment(index) {
    if (state.attachmentBusy || state.active || state.pending || state.submitting) return;
    const attachment = state.attachments[index];
    if (!attachment || !state.sessionId) return;
    state.attachmentBusy = true;
    state.attachmentError = "";
    publishThemeModel();
    try {
      await api(
        `/api/sessions/${encodeURIComponent(state.sessionId)}/attachments/${encodeURIComponent(attachment.id)}`,
        { method: "DELETE" },
      );
      revokeAttachmentPreview(attachment);
      state.attachments.splice(index, 1);
      saveAttachments();
    } catch (error) {
      state.attachmentError = apiErrorText(error.code || "attachment_unavailable");
    } finally {
      state.attachmentBusy = false;
      publishThemeModel();
    }
  }

  const viewActions = Object.freeze({
    startConversation: (cwd) => void startConversation(cwd),
    openWorkspaceBrowser,
    navigateWorkspaceBrowser,
    navigateWorkspaceBrowserUp,
    useWorkspaceBrowserPath,
    closeWorkspaceBrowser,
    openNewConversation,
    selectSession: (sessionId) => void activateSession(sessionId),
    beginRename(sessionId) {
      const session = state.sessions.find((item) => item.id === sessionId);
      if (!session) return;
      state.renamingSessionId = sessionId;
      state.renameDraft = session.name || "";
      state.renameError = "";
      publishThemeModel();
      view.focus("rename");
    },
    updateRenameDraft(value) { state.renameDraft = String(value ?? ""); },
    updateWorkspaceDraft(value) { state.workspaceDraft = String(value ?? ""); },
    updateRecoveryWorkspaceDraft(value) { state.recoveryWorkspaceDraft = String(value ?? ""); },
    renameSession: (value) => void renameSession(value),
    cancelRename() {
      state.renamingSessionId = null;
      state.renameDraft = "";
      state.renameError = "";
      publishThemeModel();
    },
    setSessionWorkspace: (cwd) => void setSessionWorkspace(cwd),
    cancelWorkspace() {
      state.showRecoveryForm = false;
      state.recoveryError = "";
      publishThemeModel();
    },
    showWorkspaceForm() {
      state.showRecoveryForm = true;
      state.recoveryError = "";
      publishThemeModel();
      view.focus("recovery");
    },
    submitPrompt: () => void submitPrompt(),
    updateDraft,
    selectAttachmentFiles: (files) => void selectAttachmentFiles(files),
    removeAttachment: (index) => void removeAttachment(index),
    retrySubmission: () => void submitPrompt({ retry: true }),
    stopTurn: () => void stopTurn(),
    retryRecordedTurn(turnIndex) {
      const turn = state.snapshot?.session?.turns?.find((item) => Number(item.turn_index) === Number(turnIndex));
      if (turn && canRetryTurn(turn)) {
        void submitPrompt({
          recordedPrompt: turn.prompt,
          recordedTurnIndex: Number(turn.turn_index),
          preserveDraft: true,
        });
      }
    },
    saveCurrentSessionView,
    online() {
      if (state.sessionId) {
        const sessionId = state.sessionId;
        const switchGeneration = state.switchGeneration;
        void refreshSnapshot({ sessionId, switchGeneration }).then((snapshot) => {
          if (snapshot && isCurrentSession(sessionId, switchGeneration)) {
            connectEvents(state.cursor, sessionId, switchGeneration);
          }
        }).catch(() => {});
      }
      void refreshSessionList({ quiet: true });
    },
  });
  view.bind(viewActions);

  if (!token) {
    setConnection("Open the launch URL to authorize this tab.");
    showStartError("Open the one-time launch URL printed by leg-web. The browser does not store provider credentials.");
  } else {
    setConnection("Connecting to local host…");
    void refreshSessionList().then((loaded) => {
      if (state.sessionId) {
        void activateSession(state.sessionId);
      } else if (loaded) {
        setConnection("Connected to local host.");
      } else {
        setConnection("Reconnecting…", true);
      }
    });
    state.listRefreshTimer = window.setInterval(() => void refreshSessionList({ quiet: true }), 2500);
  }
  return saveCurrentSessionView;
}
