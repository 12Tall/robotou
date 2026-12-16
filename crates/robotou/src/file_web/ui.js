(() => {
  'use strict';

  const APPLY_DELAY_MS = 350;
  const POLL_DELAY_MS = 3000;
  const TEXT_KINDS = new Set(['markdown', 'html']);
  const ACTIVE_KINDS = new Set(['markdown', 'html']);
  const BINARY_KINDS = new Set(['pdf', 'image', 'audio', 'video', 'unsupported']);

  const i18nBootstrap = (() => {
    try {
      const node = document.getElementById('file-web-i18n');
      return node ? JSON.parse(node.textContent || '{}') : {};
    } catch (_) { return {}; }
  })();
  const strings = i18nBootstrap && typeof i18nBootstrap.strings === 'object' ? i18nBootstrap.strings : {};
  const t = key => typeof strings[key] === 'string' ? strings[key] : key;

  function localizeShell(root = document) {
    if (typeof i18nBootstrap.language === 'string') document.documentElement.lang = i18nBootstrap.language;
    root.querySelectorAll('[data-i18n]').forEach(element => setText(element, t(element.dataset.i18n)));
    root.querySelectorAll('[data-i18n-aria-label]').forEach(element => {
      element.setAttribute('aria-label', t(element.dataset.i18nAriaLabel));
    });
    root.querySelectorAll('[data-i18n-title]').forEach(element => {
      element.setAttribute('title', t(element.dataset.i18nTitle));
    });
  }

  function consumeFragmentToken(locationObject = window.location, historyObject = window.history) {
    const raw = locationObject.hash.startsWith('#') ? locationObject.hash.slice(1) : '';
    historyObject.replaceState(null, '', `${locationObject.pathname}${locationObject.search}`);
    if (!raw.startsWith('token=')) return raw;
    try { return decodeURIComponent(raw.slice(6)); } catch (_) { return ''; }
  }

  // The capability exists only in this closure. It is removed from the URL before any request.
  const sessionToken = consumeFragmentToken();

  function operationId(prefix) {
    const random = new Uint8Array(16);
    crypto.getRandomValues(random);
    return `${prefix}-${Array.from(random, byte => byte.toString(16).padStart(2, '0')).join('')}`;
  }

  function setText(element, value) {
    element.textContent = value == null ? '' : String(value);
  }

  function setValue(element, value) {
    element.value = value == null ? '' : String(value);
  }

  function isObject(value) {
    return value !== null && typeof value === 'object' && !Array.isArray(value);
  }

  function outcomeIsUncertain(error) {
    return !error || !error.status || (isObject(error.body) && error.body.state === 'unknown');
  }

  class HttpApi {
    constructor(token, fetchImpl = window.fetch.bind(window)) {
      this.token = token;
      this.fetchImpl = fetchImpl;
    }

    async request(path, options = {}) {
      const headers = new Headers(options.headers || {});
      headers.set('X-Robotou-Token', this.token);
      headers.set('Accept', 'application/json');
      const response = await this.fetchImpl(path, {
        ...options,
        credentials: 'omit',
        cache: 'no-store',
        redirect: 'error',
        referrerPolicy: 'no-referrer',
        headers,
      });
      if (!response.ok) {
        const error = new Error(`Local preview service returned HTTP ${response.status}.`);
        error.status = response.status;
        try {
          const body = await response.json();
          if (body && typeof body.error === 'string') error.message = body.error;
          error.body = body;
        } catch (_) {
          // Error bodies are optional and never rendered as markup.
        }
        throw error;
      }
      if (response.status === 204) return null;
      const type = response.headers.get('content-type') || '';
      return type.includes('application/json') ? response.json() : null;
    }

    document() { return this.request('/api/document'); }
    state() { return this.request('/api/document/state'); }
    apply(documentId, epoch, id, text) {
      return this.request(`/api/documents/${encodeURIComponent(documentId)}/draft`, {
        method: 'PUT',
        headers: {
          'Content-Type': 'text/plain; charset=utf-8',
          'X-Robotou-Expected-Epoch': String(epoch),
          'X-Robotou-Operation-Id': id,
        },
        body: text,
      });
    }
    save(documentId, epoch, id) {
      return this.request(`/api/documents/${encodeURIComponent(documentId)}/save`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ operationId: id, epoch }),
      });
    }
    refresh(documentId, generation, id) {
      return this.request(`/api/documents/${encodeURIComponent(documentId)}/refresh`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ operationId: id, generation }),
      });
    }
    resolveConflict(documentId, conflictId, action, observedVersion, epoch, id) {
      return this.request(`/api/documents/${encodeURIComponent(documentId)}/conflicts/${encodeURIComponent(conflictId)}`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ operationId: id, epoch, action, observedVersion }),
      });
    }
    operation(documentId, id) {
      return this.request(`/api/documents/${encodeURIComponent(documentId)}/operations/${encodeURIComponent(id)}`);
    }
    close(documentId) {
      return this.request(`/api/documents/${encodeURIComponent(documentId)}/close`, {
        method: 'POST', headers: { 'Content-Type': 'application/json' }, body: '{}', keepalive: true,
      });
    }
  }

  class FileWebController {
    constructor(root, api) {
      this.root = root;
      this.api = api;
      this.elements = this.collectElements();
      this.document = null;
      this.epoch = null;
      this.previewGeneration = 0;
      this.currentViewer = null;
      this.lastAcknowledgedText = '';
      this.editSequence = 0;
      this.acknowledgedSequence = 0;
      this.draftBaseEpoch = null;
      this.savedSequence = 0;
      this.applyTimer = null;
      this.applyPromise = null;
      this.applyInFlight = null;
      this.applyUnknown = null;
      this.saveUnknown = null;
      this.saveInFlight = false;
      this.composing = false;
      this.conflict = null;
      this.conflictReturnFocus = null;
      this.closeDecision = null;
      this.pollTimer = null;
      this.closed = false;
    }

    collectElements() {
      const byId = id => {
        const element = this.root.querySelector(`#${id}`);
        if (!element) throw new Error(`Missing FileWeb element: ${id}`);
        return element;
      };
      return {
        app: byId('app'), appTitle: byId('app-title'), format: byId('format-label'), location: byId('location-label'),
        workspace: byId('workspace-label'), path: byId('path-label'), tabs: byId('view-tabs'), sourceTab: byId('source-tab'),
        splitTab: byId('split-tab'), previewTab: byId('preview-tab'), sourcePanel: byId('source-panel'), previewPanel: byId('preview-panel'),
        editor: byId('source-editor'), save: byId('save-button'), refresh: byId('refresh-button'),
        trust: byId('trust-banner'), resourceButton: byId('resource-details-button'), resourceDetails: byId('resource-details'),
        previewHeading: byId('preview-heading'), previewDescription: byId('preview-description'), previewGeneration: byId('preview-generation'),
        previewStage: byId('preview-stage'), placeholder: byId('preview-placeholder'), frame: byId('preview-frame'),
        saveStatus: byId('save-status'),
        draftStatus: byId('draft-status'), detailsButton: byId('status-details-button'), details: byId('status-details'),
        reconnect: byId('reconnect-button'), close: byId('close-button'), backdrop: byId('conflict-backdrop'),
        dialog: byId('conflict-dialog'), conflictTitle: byId('conflict-title'), conflictDescription: byId('conflict-description'),
        conflictPath: byId('conflict-path'), conflictVersion: byId('conflict-version'), overwrite: byId('conflict-overwrite-button'),
        skip: byId('conflict-skip-button'), cancel: byId('conflict-cancel-button'), fatal: byId('fatal-overlay'),
        epochActions: byId('epoch-conflict-actions'), epochReview: byId('epoch-review-button'),
        epochBackdrop: byId('epoch-conflict-backdrop'), epochDialog: byId('epoch-conflict-dialog'),
        epochVersion: byId('epoch-conflict-version'), epochDraft: byId('epoch-conflict-draft'), epochCopy: byId('epoch-copy-button'),
        epochReload: byId('epoch-reload-button'), epochReapply: byId('epoch-reapply-button'), epochDefer: byId('epoch-defer-button'),
        closeBackdrop: byId('close-confirm-backdrop'), closeDialog: byId('close-confirm-dialog'),
        closeLeave: byId('close-confirm-leave-button'), closeCancel: byId('close-confirm-cancel-button'),
        fatalTitle: byId('fatal-title'), fatalMessage: byId('fatal-message'), fatalDraft: byId('fatal-draft'), fatalCopy: byId('fatal-copy-button'),
      };
    }

    async start() {
      localizeShell(this.root);
      this.bindEvents();
      if (!sessionToken) {
        this.failSession('Preview session unavailable', 'This URL has no in-memory session capability. Reopen the document from robotou.');
        return;
      }
      try {
        const snapshot = await this.api.document();
        this.loadSnapshot(snapshot, { initial: true });
        this.schedulePoll();
      } catch (error) {
        this.handleConnectionError(error, 'Could not open this document.');
      }
    }

    bindEvents() {
      this.elements.tabs.addEventListener('click', event => {
        const button = event.target.closest('[data-mode]');
        if (button) this.setMode(button.dataset.mode, true);
      });
      this.elements.tabs.addEventListener('keydown', event => this.handleTabKeys(event));
      this.elements.editor.addEventListener('compositionstart', () => {
        this.composing = true;
        clearTimeout(this.applyTimer);
        this.applyTimer = null;
      });
      this.elements.editor.addEventListener('compositionend', () => { this.composing = false; this.noteInput(); });
      this.elements.editor.addEventListener('input', () => { if (!this.composing) this.noteInput(); });
      this.elements.save.addEventListener('click', () => { void this.save(); });
      this.elements.refresh.addEventListener('click', () => { void this.refresh(); });
      this.elements.resourceButton.addEventListener('click', () => this.toggleDetails(this.elements.resourceButton, this.elements.resourceDetails));
      this.elements.detailsButton.addEventListener('click', () => this.toggleDetails(this.elements.detailsButton, this.elements.details));
      this.elements.reconnect.addEventListener('click', () => { void this.reconnect(); });
      this.elements.close.addEventListener('click', () => { void this.close(); });
      this.elements.overwrite.addEventListener('click', () => { void this.resolveConflict('overwrite'); });
      this.elements.skip.addEventListener('click', () => { void this.resolveConflict('skip'); });
      this.elements.cancel.addEventListener('click', () => { void this.resolveConflict('cancel'); });
      this.elements.epochReview.addEventListener('click', () => this.openEpochConflict());
      this.elements.epochReload.addEventListener('click', () => { void this.resolveEpochConflict('reload'); });
      this.elements.epochReapply.addEventListener('click', () => { void this.resolveEpochConflict('reapply'); });
      this.elements.epochDefer.addEventListener('click', () => this.deferEpochConflict());
      this.elements.epochCopy.addEventListener('click', () => { void this.copyTextArea(this.elements.epochDraft); });
      this.elements.closeLeave.addEventListener('click', () => this.finishCloseConfirmation(true));
      this.elements.closeCancel.addEventListener('click', () => this.finishCloseConfirmation(false));
      this.elements.fatalCopy.addEventListener('click', () => { void this.copyPreservedDraft(); });
      this.elements.dialog.addEventListener('keydown', event => this.trapDialogFocus(event));
      this.elements.epochDialog.addEventListener('keydown', event => this.trapEpochDialogFocus(event));
      this.elements.closeDialog.addEventListener('keydown', event => this.trapCloseDialogFocus(event));
      document.addEventListener('keydown', event => {
        if ((event.ctrlKey || event.metaKey) && event.key.toLowerCase() === 's' && !event.altKey) {
          if (this.isEditable()) {
            event.preventDefault();
            if (!this.elements.app.inert) void this.save();
          }
        }
      });
      window.addEventListener('beforeunload', event => {
        if (this.hasUnacknowledgedDraft()) {
          event.preventDefault();
          event.returnValue = '';
        }
      });
      window.addEventListener('pagehide', () => {
        if (!this.closed && this.document) {
          this.closed = true;
          clearTimeout(this.pollTimer);
          void this.api.close(this.document.id);
        }
      });
    }

    loadSnapshot(snapshot, options = {}) {
      if (!isObject(snapshot) || !isObject(snapshot.document)) throw new Error('The preview service returned an invalid document snapshot.');
      const next = snapshot.document;
      if (this.document && next.id !== this.document.id) {
        this.failSession('Document identity changed', 'This window cannot switch to another document. Reopen the preview from robotou.');
        return;
      }
      const previousEpoch = this.epoch;
      const incomingEpoch = Number(snapshot.epoch);
      const staleSnapshot = Number.isFinite(incomingEpoch) && this.epoch != null && incomingEpoch < this.epoch;
      this.document = next;
      if (!staleSnapshot) {
        this.epoch = snapshot.epoch;
        this.previewGeneration = Number(snapshot.previewGeneration || 0);
      }
      this.renderIdentity();
      this.renderResources(snapshot.resources);
      if (options.initial || this.elements.app.dataset.kindValue !== String(next.kind)) {
        this.configureKind(snapshot);
        this.elements.app.dataset.kindValue = String(next.kind);
      }
      if (!staleSnapshot && !this.hasLocalDraft() && !this.saveInFlight && !this.applyUnknown && !this.saveUnknown) {
        this.renderSaveState(snapshot.save || { state: 'unsaved' });
      }
      this.renderDetails(snapshot);

      if (this.isEditable()) {
        const serverText = typeof snapshot.source === 'string' ? snapshot.source : '';
        if (options.initial) {
          setValue(this.elements.editor, serverText);
          this.lastAcknowledgedText = serverText;
          this.acknowledgedSequence = this.editSequence;
        } else if (!staleSnapshot && previousEpoch !== this.epoch && this.hasLocalDraft()) {
          const submittedApply = this.applyUnknown || this.applyInFlight;
          const matchesSubmittedApply = submittedApply && serverText === submittedApply.text;
          if (!matchesSubmittedApply) this.showEpochConflict(snapshot);
        } else if (!staleSnapshot && !this.hasLocalDraft() && !this.conflict) {
          setValue(this.elements.editor, serverText);
          this.lastAcknowledgedText = serverText;
          this.draftBaseEpoch = this.epoch;
        }
        this.elements.editor.disabled = false;
        this.elements.save.disabled = Boolean(this.conflict || this.saveUnknown || this.applyUnknown || this.saveInFlight);
      }
      if (!snapshot.conflict) this.deferredConflictId = null;
      if (snapshot.conflict && !this.conflict && snapshot.conflict.id !== this.deferredConflictId) {
        this.showSaveConflict(snapshot.conflict);
      }
      if (!staleSnapshot) this.mountPreview(snapshot.viewer);
      this.elements.refresh.disabled = false;
      this.elements.reconnect.hidden = !(this.applyUnknown || this.saveUnknown);
    }

    renderIdentity() {
      const doc = this.document;
      const label = doc.formatLabel || doc.kind || 'File';
      setText(this.elements.format, label);
      setText(this.elements.location, doc.locationLabel || t('This machine'));
      setText(this.elements.workspace, doc.workspaceLabel || t('Workspace'));
      setText(this.elements.path, doc.path || t('Unnamed document'));
      setText(this.elements.appTitle, doc.name ? `${t('Preview')}: ${doc.name}` : t('Document preview'));
      document.title = doc.name ? `${doc.name} · robotou Preview` : 'robotou Preview';
    }

    configureKind(snapshot) {
      const kind = String(this.document.kind || 'unsupported').toLowerCase();
      const editable = TEXT_KINDS.has(kind) && this.document.editable !== false;
      const binary = BINARY_KINDS.has(kind) || !TEXT_KINDS.has(kind);
      this.elements.app.dataset.documentKind = binary ? 'binary' : 'text';
      this.elements.tabs.hidden = binary;
      this.elements.save.hidden = !editable;
      this.elements.editor.disabled = !editable;
      this.elements.trust.hidden = !ACTIVE_KINDS.has(kind);
      if (binary) this.setMode('preview', false);
      else if (!this.elements.app.dataset.mode || this.elements.app.dataset.documentKind === 'loading') this.setMode(snapshot.preferredMode || 'split', false);
      if (kind === 'pdf') {
        setText(this.elements.previewHeading, t('Native PDF viewer'));
        setText(this.elements.previewDescription, t('Browser viewer controls remain available in the PDF-only origin.'));
      } else if (['audio', 'video'].includes(kind)) {
        setText(this.elements.previewHeading, t('Media preview'));
        setText(this.elements.previewDescription, t('Read-only browser media controls; playback never starts automatically.'));
      } else if (kind === 'image') {
        setText(this.elements.previewHeading, t('Image preview'));
        setText(this.elements.previewDescription, t('Read-only image preview. No image editing tools are provided.'));
      } else {
        setText(this.elements.previewHeading, t('Live preview'));
        setText(this.elements.previewDescription, t('The preview runs in a separate, untrusted origin.'));
      }
    }

    renderResources(resources) {
      const data = isObject(resources) ? resources : {};
      const allowed = Number(data.allowed || 0);
      const blocked = Number(data.blocked || 0);
      const lines = [`${t('Allowed local assets')}: ${allowed}`, `${t('Blocked local assets')}: ${blocked}`];
      if (Array.isArray(data.details)) lines.push(...data.details.map(item => String(item)));
      setText(this.elements.resourceDetails, lines.join('\n'));
      this.elements.resourceButton.hidden = allowed === 0 && blocked === 0 && !data.details;
    }

    mountPreview(viewer, force = false) {
      if (!isObject(viewer) || typeof viewer.url !== 'string') {
        this.showPreviewError(viewer && viewer.error ? viewer.error : 'Preview is not available for this file.');
        return;
      }
      let url;
      try { url = new URL(viewer.url, window.location.href); } catch (_) { this.showPreviewError('The preview URL is invalid.'); return; }
      const loopback = url.hostname === '127.0.0.1' || url.hostname === '[::1]' || url.hostname === '::1';
      if (!loopback || !['http:', 'https:'].includes(url.protocol) || url.origin === window.location.origin || url.username || url.password || (sessionToken && url.href.includes(sessionToken))) {
        this.showPreviewError('The preview service refused an unsafe content origin.');
        return;
      }
      const type = viewer.type || this.document.kind;
      const viewerKey = `${url.href}\n${type}\n${this.previewGeneration}`;
      if (!force && this.currentViewer && this.currentViewer.key === viewerKey) return;
      this.currentViewer = { ...viewer, key: viewerKey };
      if (type === 'pdf') {
        this.elements.frame.removeAttribute('sandbox');
        this.elements.frame.title = 'Native PDF document viewer';
      } else {
        this.elements.frame.setAttribute('sandbox', 'allow-scripts');
        this.elements.frame.title = ['audio', 'video'].includes(type) ? 'Isolated media preview with browser controls' : 'Isolated document preview';
      }
      this.elements.frame.setAttribute('allow', 'fullscreen');
      this.elements.frame.src = url.href;
      this.elements.frame.hidden = false;
      this.elements.placeholder.hidden = true;
      this.elements.previewStage.setAttribute('aria-busy', 'false');
      setText(this.elements.previewGeneration, this.previewGeneration ? `${t('Preview generation')} ${this.previewGeneration}` : '');
    }

    showPreviewError(reason) {
      this.elements.frame.removeAttribute('src');
      this.elements.frame.hidden = true;
      this.elements.placeholder.hidden = false;
      this.elements.previewStage.setAttribute('aria-busy', 'false');
      const kind = this.document ? this.document.kind : '';
      let suffix = ' Your source and original file are kept.';
      if (['audio', 'video'].includes(kind)) suffix = ' This media codec or format may be unsupported. Download or open the file outside.';
      if (kind === 'pdf') suffix = ' Download the original or use text preview; no substitute PDF engine is used.';
      setText(this.elements.placeholder, `${reason}${suffix}`);
    }

    setMode(mode, focusPanel) {
      if (!['source', 'split', 'preview'].includes(mode)) return;
      this.elements.app.dataset.mode = mode;
      for (const tab of [this.elements.sourceTab, this.elements.splitTab, this.elements.previewTab]) {
        tab.setAttribute('aria-selected', String(tab.dataset.mode === mode));
        tab.tabIndex = tab.dataset.mode === mode ? 0 : -1;
      }
      if (focusPanel) this.restoreViewFocus();
    }

    canReceiveFocus(target) {
      if (!target?.isConnected || target === document.body || target === document.documentElement || target.disabled || target.getAttribute?.('aria-disabled') === 'true') return false;
      for (let node = target; node; node = node.parentElement) {
        if (node.hidden || node.inert) return false;
        const style = window.getComputedStyle(node);
        if (style.display === 'none' || style.visibility === 'hidden' || style.visibility === 'collapse') return false;
      }
      return true;
    }

    hasVisibleIntersection(target) {
      if (!this.canReceiveFocus(target)) return false;
      const rect = target.getBoundingClientRect();
      if (rect.width <= 0 || rect.height <= 0) return false;
      let left = Math.max(0, rect.left);
      let top = Math.max(0, rect.top);
      let right = Math.min(window.innerWidth, rect.right);
      let bottom = Math.min(window.innerHeight, rect.bottom);
      for (let node = target.parentElement; node && right > left && bottom > top; node = node.parentElement) {
        const style = window.getComputedStyle(node);
        const clipsX = ['auto', 'scroll', 'hidden', 'clip'].includes(style.overflowX);
        const clipsY = ['auto', 'scroll', 'hidden', 'clip'].includes(style.overflowY);
        if (!clipsX && !clipsY) continue;
        const clip = node.getBoundingClientRect();
        if (clipsX) {
          left = Math.max(left, clip.left);
          right = Math.min(right, clip.right);
        }
        if (clipsY) {
          top = Math.max(top, clip.top);
          bottom = Math.min(bottom, clip.bottom);
        }
      }
      const requiredWidth = Math.min(rect.width, 24);
      const requiredHeight = Math.min(rect.height, 24);
      return right - left >= requiredWidth && bottom - top >= requiredHeight;
    }

    focusIfAvailable(target) {
      if (!this.canReceiveFocus(target)) return false;
      if (!this.hasVisibleIntersection(target)) {
        try { target.scrollIntoView({ block: 'nearest', inline: 'nearest' }); } catch (_) { target.scrollIntoView(); }
      }
      if (!this.hasVisibleIntersection(target)) return false;
      target.focus();
      return document.activeElement === target && this.hasVisibleIntersection(target);
    }

    restoreViewFocus(preferred = null) {
      if (this.closed || this.elements.app.inert) return false;
      // The floating status details may cover an otherwise visible editor.
      if (!this.elements.details.hidden) this.toggleDetails(this.elements.detailsButton, this.elements.details);
      const mode = this.elements.app.dataset.mode;
      const viewTargets = mode === 'preview'
        ? [this.elements.previewPanel, this.elements.previewTab]
        : [this.elements.editor, mode === 'source' ? this.elements.sourceTab : this.elements.splitTab, this.elements.previewPanel];
      const candidates = preferred ? [preferred, ...viewTargets] : viewTargets;
      return candidates.some(target => this.focusIfAvailable(target));
    }

    handleTabKeys(event) {
      const tabs = [this.elements.sourceTab, this.elements.splitTab, this.elements.previewTab].filter(tab => !tab.hidden);
      const current = tabs.indexOf(document.activeElement);
      if (current < 0) return;
      let index = current;
      if (event.key === 'ArrowRight') index = (current + 1) % tabs.length;
      else if (event.key === 'ArrowLeft') index = (current - 1 + tabs.length) % tabs.length;
      else if (event.key === 'Home') index = 0;
      else if (event.key === 'End') index = tabs.length - 1;
      else return;
      event.preventDefault();
      tabs[index].focus();
      this.setMode(tabs[index].dataset.mode, false);
    }

    noteInput() {
      this.editSequence += 1;
      if (this.draftBaseEpoch == null) this.draftBaseEpoch = this.epoch;
      clearTimeout(this.applyTimer);
      if (!this.composing && !this.conflict) {
        this.applyTimer = window.setTimeout(() => { void this.flushApply(); }, APPLY_DELAY_MS);
      }
      this.renderSaveState({ state: 'draft' });
      setText(this.elements.draftStatus, t('Draft not yet received by robotou. Preview is not up to date.'));
    }

    hasLocalDraft() {
      return this.isEditable() && (this.elements.editor.value !== this.lastAcknowledgedText || this.editSequence !== this.acknowledgedSequence);
    }

    hasUnacknowledgedDraft() {
      return this.hasLocalDraft() || Boolean(this.applyPromise || this.applyUnknown);
    }

    async flushApply() {
      clearTimeout(this.applyTimer);
      this.applyTimer = null;
      if (this.composing || this.conflict) return false;
      if (!this.isEditable() || !this.hasLocalDraft() || this.applyUnknown) return !this.applyUnknown;
      if (this.applyPromise) {
        await this.applyPromise;
        if (this.hasLocalDraft() && !this.applyUnknown) return this.flushApply();
        return !this.applyUnknown;
      }
      const text = this.elements.editor.value;
      const sequence = this.editSequence;
      const epoch = this.draftBaseEpoch ?? this.epoch;
      const id = operationId('apply');
      const operation = { id, epoch, text, sequence };
      this.applyInFlight = operation;
      const run = async () => {
        try {
          const result = await this.api.apply(this.document.id, epoch, id, text);
          if (!isObject(result) || result.operationId !== id) throw new Error('Draft acknowledgement did not match the requested operation.');
          if (result.state === 'stale' || result.accepted === false) {
            this.epoch = result.currentEpoch ?? this.epoch;
            this.showEpochConflict(result);
            return false;
          }
          if (!Number.isFinite(Number(result.epoch))) throw new Error('Draft acknowledgement had no accepted epoch.');
          this.epoch = Number(result.epoch);
          this.draftBaseEpoch = this.epoch;
          this.lastAcknowledgedText = text;
          this.acknowledgedSequence = sequence;
          this.applyUnknown = null;
          if (this.elements.editor.value === text) {
            this.renderSaveState({ state: 'unsaved' });
            setText(this.elements.draftStatus, t('Applied to editor; not saved.'));
          }
          if (result.viewer) this.mountPreview(result.viewer);
          return true;
        } catch (error) {
          if (outcomeIsUncertain(error)) {
            this.applyUnknown = { ...operation, error: error.message };
            this.handleConnectionError(error, 'Draft acknowledgement was not received. Your browser draft is kept.');
          } else if (isObject(error.body) && error.body.state === 'refused') {
            const retry = error.body.retryable ? ` ${t('Try Apply or Save again.')}` : '';
            this.renderSaveState({ state: 'unsaved', message: `${error.message}${retry}` });
            this.elements.save.disabled = false;
          } else {
            this.renderSaveState({ state: 'error', message: error.message });
          }
          return false;
        } finally {
          this.applyInFlight = null;
          this.applyPromise = null;
        }
      };
      this.applyPromise = run();
      return this.applyPromise;
    }

    async save() {
      if (this.composing || this.conflict) return;
      if (!this.isEditable() || this.saveInFlight || this.saveUnknown || this.applyUnknown) return;
      const applied = await this.flushApply();
      if (!applied || this.hasLocalDraft()) return;
      const id = operationId('save');
      const epoch = this.epoch;
      const sequence = this.acknowledgedSequence;
      this.saveInFlight = true;
      this.elements.save.disabled = true;
      this.renderSaveState({ state: 'saving' });
      try {
        const result = await this.api.save(this.document.id, epoch, id);
        if (!isObject(result) || result.operationId !== id) throw new Error('Save acknowledgement did not match the requested operation.');
        this.applySaveResult(result, { sequence, epoch });
      } catch (error) {
        if (outcomeIsUncertain(error)) {
          this.saveUnknown = { id, epoch, sequence, error: error.message };
          this.renderSaveState({ state: 'unknown', message: t('Save outcome unknown. Check status before retrying.') });
          this.elements.reconnect.hidden = false;
        } else {
          this.renderSaveState({ state: 'error', message: error.message });
        }
      } finally {
        this.saveInFlight = false;
        this.elements.save.disabled = Boolean(this.saveUnknown || this.applyUnknown);
      }
    }

    applySaveResult(result, operation = null) {
      if (result.conflict) {
        this.renderSaveState({ state: 'conflict' });
        this.showSaveConflict(result.conflict, operation);
        return;
      }
      this.saveUnknown = null;
      const resultEpoch = Number(result.epoch);
      if (Number.isFinite(resultEpoch) && resultEpoch >= Number(this.epoch || 0)) this.epoch = resultEpoch;
      const current = !operation || (operation.sequence === this.acknowledgedSequence && operation.epoch === this.epoch);
      if (current && !this.hasLocalDraft()) {
        this.savedSequence = operation ? operation.sequence : this.acknowledgedSequence;
        this.renderSaveState(result.save || result);
      } else {
        this.renderSaveState({ state: 'unsaved' });
        setText(this.elements.draftStatus, t('Unsaved changes'));
      }
    }

    renderSaveState(save) {
      const state = save.state || 'unsaved';
      const labels = {
        loading: t('Opening…'), draft: t('Browser draft'), unsaved: t('Unsaved changes'), saving: t('Saving…'),
        saved_local: t('Saved on this machine'), sending: t('Saved here; sending to host'), saved_host: t('Saved on host'),
        conflict: t('Kept here; destination changed'), offline: t('Kept here; host is offline'), failed: t('Kept here; host save failed'), unknown: t('Save outcome unknown'), error: t('Save failed'),
      };
      const cssState = {
        draft: 'unsaved', unsaved: 'unsaved', saving: 'sending', saved_local: 'saved-local', sending: 'sending',
        saved_host: 'saved-host', conflict: 'conflict', offline: 'offline', failed: 'error', unknown: 'unknown', error: 'error',
      }[state] || state;
      this.elements.saveStatus.dataset.state = cssState;
      setText(this.elements.saveStatus, labels[state] || save.label || state);
      if (save.message) setText(this.elements.draftStatus, save.message);
      else if (state === 'saved_local') setText(this.elements.draftStatus, 'The document is saved on this machine.');
      else if (state === 'sending') setText(this.elements.draftStatus, t('The local save is confirmed; host confirmation is still pending.'));
      else if (state === 'saved_host') setText(this.elements.draftStatus, t('This document version is confirmed on the host.'));
      else if (state === 'conflict') setText(this.elements.draftStatus, t('Use remote overwrite or remote revert in robotou to resolve the host conflict.'));
      else if (state === 'offline') setText(this.elements.draftStatus, t('The saved local copy is retained for recovery.'));
      else if (state === 'failed') setText(this.elements.draftStatus, t('The saved local copy is retained; use remote push to retry.'));
      else if (state === 'unknown') setText(this.elements.draftStatus, t('Do not repeat this save until its operation status is checked.'));
    }

    showEpochConflict(data) {
      clearTimeout(this.applyTimer);
      this.applyTimer = null;
      const currentEpoch = data.currentEpoch ?? data.epoch ?? this.epoch;
      this.conflict = {
        kind: 'epoch',
        baseEpoch: this.draftBaseEpoch,
        currentEpoch,
        currentText: typeof data.currentText === 'string' ? data.currentText : (typeof data.source === 'string' ? data.source : null),
      };
      this.renderSaveState({ state: 'conflict', message: t('The editor changed. Your browser draft is preserved for review.') });
      this.elements.save.disabled = true;
      this.elements.epochActions.hidden = false;
      this.openEpochConflict();
    }

    openEpochConflict() {
      if (!this.conflict || this.conflict.kind !== 'epoch') return;
      this.conflictReturnFocus = document.activeElement;
      setText(this.elements.epochVersion, `${t('Editor version')}: ${this.conflict.currentEpoch}`);
      setValue(this.elements.epochDraft, this.elements.editor.value);
      this.elements.app.inert = true;
      this.elements.epochBackdrop.hidden = false;
      this.elements.epochDefer.focus();
    }

    deferEpochConflict() {
      if (!this.conflict || this.conflict.kind !== 'epoch') return;
      this.elements.epochBackdrop.hidden = true;
      this.elements.app.inert = false;
      this.restoreConflictFocus();
    }

    async resolveEpochConflict(action) {
      if (!this.conflict || this.conflict.kind !== 'epoch') return;
      const conflict = this.conflict;
      for (const button of [this.elements.epochReload, this.elements.epochReapply, this.elements.epochDefer]) button.disabled = true;
      try {
        if (action === 'reload') {
          let text = conflict.currentText;
          let epoch = conflict.currentEpoch;
          if (text == null) {
            const snapshot = await this.api.state();
            text = typeof snapshot.source === 'string' ? snapshot.source : '';
            epoch = snapshot.epoch;
          }
          if (this.closed || this.conflict !== conflict) return;
          setValue(this.elements.editor, text);
          this.epoch = epoch;
          this.lastAcknowledgedText = text;
          this.acknowledgedSequence = this.editSequence;
          this.draftBaseEpoch = epoch;
          this.conflict = null;
          this.elements.epochBackdrop.hidden = true;
          this.elements.epochActions.hidden = true;
          this.renderSaveState({ state: 'unsaved' });
          this.elements.app.inert = false;
          this.elements.save.disabled = false;
          this.restoreViewFocus();
          return;
        }
        this.conflict = null;
        this.elements.epochBackdrop.hidden = true;
        this.elements.epochActions.hidden = true;
        this.elements.app.inert = false;
        this.epoch = conflict.currentEpoch;
        this.draftBaseEpoch = conflict.currentEpoch;
        this.editSequence += 1;
        await this.flushApply();
        if (!this.conflict && !this.closed) {
          this.elements.save.disabled = Boolean(this.applyUnknown || this.saveUnknown || this.saveInFlight);
          this.restoreViewFocus();
        }
      } catch (error) {
        this.conflict = conflict;
        this.elements.epochActions.hidden = false;
        this.deferEpochConflict();
        this.handleConnectionError(error, t('The current editor version could not be loaded. Your browser draft is still kept.'));
      } finally {
        for (const button of [this.elements.epochReload, this.elements.epochReapply, this.elements.epochDefer]) button.disabled = false;
        // A reapply can itself encounter a newer epoch while these buttons were disabled.
        if (!this.closed && !this.elements.epochBackdrop.hidden) this.elements.epochDefer.focus();
      }
    }

    showSaveConflict(conflict, operation = null) {
      if (!isObject(conflict) || !conflict.id) return;
      this.conflict = { ...conflict, kind: 'save', operation };
      this.conflictReturnFocus = document.activeElement;
      this.elements.dialog.dataset.conflictKind = 'document-save';
      setText(this.elements.conflictTitle, conflict.title || t('The destination changed'));
      setText(this.elements.conflictDescription, conflict.message || t('Your draft is kept. Overwrite applies only to the displayed document version.'));
      setText(this.elements.conflictPath, conflict.path || this.document.path || 'Current document');
      setText(this.elements.conflictVersion, conflict.observedVersionLabel || String(conflict.observedVersion || 'Unknown version'));
      this.elements.app.inert = true;
      this.elements.backdrop.hidden = false;
      this.elements.cancel.focus();
    }

    async resolveConflict(action) {
      if (!this.conflict || this.conflict.kind !== 'save' || this.elements.cancel.disabled) return;
      const conflict = this.conflict;
      const id = operationId(`conflict-${action}`);
      for (const button of [this.elements.overwrite, this.elements.skip, this.elements.cancel]) button.disabled = true;
      try {
        const result = await this.api.resolveConflict(this.document.id, conflict.id, action, conflict.observedVersion, this.epoch, id);
        if (!isObject(result) || result.operationId !== id) throw new Error('Conflict acknowledgement did not match the requested operation.');
        this.hideConflict();
        this.applySaveResult(result, conflict.operation);
      } catch (error) {
        if (outcomeIsUncertain(error)) {
          this.saveUnknown = {
            id,
            conflictId: conflict.id,
            epoch: conflict.operation ? conflict.operation.epoch : this.epoch,
            sequence: conflict.operation ? conflict.operation.sequence : this.editSequence,
            error: error.message,
          };
          this.hideConflict();
          this.renderSaveState({ state: 'unknown', message: t('Conflict action outcome unknown. Check status before retrying.') });
          this.elements.reconnect.hidden = false;
        } else {
          // A rejected Cancel must never strand the user behind a disabled editor.
          // Defer this prompt locally; only an explicit Save may reopen the same one.
          this.deferredConflictId = conflict.id;
          this.hideConflict();
          this.handleConnectionError(error, t('Save failed'));
        }
      } finally {
        for (const button of [this.elements.overwrite, this.elements.skip, this.elements.cancel]) button.disabled = false;
      }
    }

    hideConflict() {
      this.elements.backdrop.hidden = true;
      this.elements.app.inert = false;
      this.conflict = null;
      this.restoreConflictFocus();
    }

    restoreConflictFocus() {
      const target = this.conflictReturnFocus;
      this.conflictReturnFocus = null;
      this.restoreViewFocus(target);
    }

    trapDialogFocus(event) {
      if (event.key === 'Escape') { event.preventDefault(); void this.resolveConflict('cancel'); return; }
      this.trapFocus(event, [this.elements.cancel, this.elements.skip, this.elements.overwrite]);
    }

    trapEpochDialogFocus(event) {
      if (event.key === 'Escape') {
        event.preventDefault();
        if (!this.elements.epochDefer.disabled) this.deferEpochConflict();
        return;
      }
      this.trapFocus(event, [this.elements.epochDraft, this.elements.epochDefer, this.elements.epochCopy, this.elements.epochReapply, this.elements.epochReload]);
    }

    trapCloseDialogFocus(event) {
      if (event.key === 'Escape') { event.preventDefault(); this.finishCloseConfirmation(false); return; }
      this.trapFocus(event, [this.elements.closeCancel, this.elements.closeLeave]);
    }

    trapFocus(event, candidates) {
      if (event.key !== 'Tab') return;
      const controls = candidates.filter(control => this.canReceiveFocus(control));
      if (!controls.length) { event.preventDefault(); return; }
      const index = controls.indexOf(document.activeElement);
      if (event.shiftKey && index <= 0) { event.preventDefault(); controls[controls.length - 1].focus(); }
      else if (!event.shiftKey && index === controls.length - 1) { event.preventDefault(); controls[0].focus(); }
    }

    async refresh() {
      if (!this.document || this.elements.refresh.disabled) return;
      this.elements.refresh.disabled = true;
      setText(this.elements.draftStatus, this.document.kind === 'html' ? t('Refreshing preview; content scripts will run again.') : t('Refreshing preview…'));
      try {
        const result = await this.api.refresh(this.document.id, this.previewGeneration, operationId('refresh'));
        if (result) this.loadSnapshot(result);
      } catch (error) {
        this.handleConnectionError(error, t('Preview refresh failed. Your source and original file are kept.'));
      } finally {
        this.elements.refresh.disabled = false;
      }
    }

    async reconnect() {
      if (!this.document) return;
      this.elements.reconnect.disabled = true;
      try {
        if (this.applyUnknown) {
          const result = await this.api.operation(this.document.id, this.applyUnknown.id);
          if (result.state === 'accepted') {
            this.epoch = result.epoch;
            this.draftBaseEpoch = result.epoch;
            this.lastAcknowledgedText = this.applyUnknown.text;
            this.acknowledgedSequence = this.applyUnknown.sequence;
            this.applyUnknown = null;
          } else if (result.state === 'stale' || result.accepted === false) {
            const uncertain = this.applyUnknown;
            this.applyUnknown = null;
            this.epoch = result.currentEpoch ?? result.epoch ?? this.epoch;
            this.draftBaseEpoch = uncertain.epoch;
            this.showEpochConflict(result);
          } else if (result.state === 'rejected') {
            this.applyUnknown = null;
            this.renderSaveState({ state: 'error', message: result.error });
          }
        }
        if (this.saveUnknown) {
          const result = await this.api.operation(this.document.id, this.saveUnknown.id);
          if (result.state !== 'pending' && result.state !== 'unknown') {
            const uncertain = this.saveUnknown;
            this.saveUnknown = null;
            this.applySaveResult(result.result || result, {
              sequence: uncertain.sequence,
              epoch: uncertain.epoch,
            });
          }
        }
        const snapshot = await this.api.state();
        this.loadSnapshot(snapshot);
        this.elements.reconnect.hidden = !(this.applyUnknown || this.saveUnknown);
      } catch (error) {
        this.handleConnectionError(error, 'Status could not be confirmed. No unknown operation was repeated.');
      } finally {
        this.elements.reconnect.disabled = false;
      }
    }

    renderDetails(snapshot) {
      const lines = [
        `Document: ${this.document.path || this.document.name || 'unknown'}`,
        `Document ID: ${this.document.id}`,
        `Editor epoch: ${snapshot.epoch == null ? 'unknown' : snapshot.epoch}`,
        `Preview generation: ${snapshot.previewGeneration == null ? 'unknown' : snapshot.previewGeneration}`,
      ];
      if (snapshot.connection && snapshot.connection.label) lines.push(`Connection: ${snapshot.connection.label}`);
      if (Array.isArray(snapshot.notices)) lines.push(...snapshot.notices.map(notice => String(notice)));
      setText(this.elements.details, lines.join('\n'));
    }

    toggleDetails(button, panel) {
      const opening = panel.hidden;
      panel.hidden = !opening;
      button.setAttribute('aria-expanded', String(opening));
    }

    handleConnectionError(error, prefix) {
      this.renderSaveState({ state: 'offline', message: `${prefix} ${error.message}` });
      this.elements.reconnect.hidden = false;
      if (error.status === 401 || error.status === 403 || error.status === 410) {
        this.failSession(t('Preview session expired'), t('Session expired. Reopen from robotou; copy any unreceived draft first.'));
      }
    }

    failSession(title, message) {
      clearTimeout(this.applyTimer);
      clearTimeout(this.pollTimer);
      this.closed = true;
      setText(this.elements.fatalTitle, title);
      setText(this.elements.fatalMessage, message);
      setValue(this.elements.fatalDraft, this.elements.editor.value);
      this.elements.fatal.hidden = false;
      this.elements.editor.disabled = false;
      this.elements.editor.readOnly = true;
      this.elements.save.disabled = true;
      this.elements.refresh.disabled = true;
      this.elements.fatalCopy.focus();
    }

    async copyPreservedDraft() {
      this.elements.fatalDraft.focus();
      this.elements.fatalDraft.select();
      try { await navigator.clipboard.writeText(this.elements.fatalDraft.value); } catch (_) { /* Selection remains available for keyboard copy. */ }
    }

    async copyTextArea(textarea) {
      textarea.focus();
      textarea.select();
      try { await navigator.clipboard.writeText(textarea.value); } catch (_) { /* Selection remains available for keyboard copy. */ }
    }

    schedulePoll() {
      clearTimeout(this.pollTimer);
      if (this.closed) return;
      this.pollTimer = window.setTimeout(async () => {
        try {
          if (!this.saveInFlight && !this.elements.app.inert) {
            const snapshot = await this.api.state();
            if (!this.closed && !this.elements.app.inert) this.loadSnapshot(snapshot);
          }
        } catch (error) {
          this.handleConnectionError(error, 'The local preview service is unavailable.');
        } finally {
          this.schedulePoll();
        }
      }, POLL_DELAY_MS);
    }

    requestCloseConfirmation() {
      if (this.closeDecision) return this.closeDecision.promise;
      let resolveDecision;
      const promise = new Promise(resolve => { resolveDecision = resolve; });
      const returnFocus = this.canReceiveFocus(document.activeElement) ? document.activeElement : this.elements.close;
      this.closeDecision = { promise, resolve: resolveDecision, returnFocus };
      this.elements.app.inert = true;
      this.elements.closeBackdrop.hidden = false;
      this.elements.closeCancel.focus();
      return promise;
    }

    finishCloseConfirmation(leave) {
      if (!this.closeDecision) return;
      const decision = this.closeDecision;
      this.closeDecision = null;
      this.elements.closeBackdrop.hidden = true;
      this.elements.app.inert = false;
      decision.resolve(leave);
      if (!leave) this.restoreViewFocus(decision.returnFocus);
    }

    async close() {
      if (this.closed || this.closeDecision || this.elements.app.inert) return;
      if (this.hasLocalDraft()) await this.flushApply();
      if (this.closed || this.closeDecision || this.elements.app.inert) return;
      if (this.hasUnacknowledgedDraft() && !(await this.requestCloseConfirmation())) return;
      this.closed = true;
      clearTimeout(this.pollTimer);
      try { if (this.document) await this.api.close(this.document.id); } catch (_) { /* Lease expiry remains the server fallback. */ }
      window.close();
      setText(this.elements.draftStatus, t('Preview session closed.'));
    }

    isEditable() {
      return Boolean(this.document && TEXT_KINDS.has(String(this.document.kind).toLowerCase()) && this.document.editable !== false);
    }
  }

  function createController(root = document, options = {}) {
    const api = options.api || new HttpApi(options.token || sessionToken, options.fetchImpl);
    return new FileWebController(root, api);
  }

  window.RobotouFileWeb = Object.freeze({
    createController,
    consumeFragmentToken,
    HttpApi,
    FileWebController,
    constants: Object.freeze({ APPLY_DELAY_MS, POLL_DELAY_MS }),
  });

  document.addEventListener('DOMContentLoaded', () => {
    const controller = createController();
    void controller.start();
  }, { once: true });
})();
