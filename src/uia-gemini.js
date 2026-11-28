import fs from 'node:fs';
import path from 'node:path';
import { AuthRequiredError, SIGN_IN_HINT } from './auth.js';
import { settleConversation } from './conversation-settle.js';
import { humanize, jitter, recordPrompt, sleep, stateDir, waitForPromptGap, withFileLock } from './pacing.js';
import { UiaClient } from './uia-client.js';

function normalizeText(value) {
  return String(value ?? '').replace(/\s+/g, ' ').trim();
}

export class UiaGeminiApp {
  constructor({ log = () => {} } = {}) {
    this.log = log;
    this.client = new UiaClient();
    this.queue = Promise.resolve();
  }

  serialize(task, { lock = false } = {}) {
    const execute = () => (lock ? withFileLock(task) : task());
    const run = this.queue.then(execute, execute);
    this.queue = run.catch(() => {});
    return run;
  }

  locked(task) {
    return this.serialize(task, { lock: true });
  }

  read(task) {
    return this.serialize(task, { lock: false });
  }

  async call(op, args = {}, options) {
    try {
      return await this.client.call(op, args, options);
    } catch (error) {
      const msg = error?.message || String(error);
      if (msg.startsWith('SIGN_IN_REQUIRED:')) {
        const url = msg.slice('SIGN_IN_REQUIRED:'.length) || null;
        throw new AuthRequiredError(`Gemini is not signed in (${url || 'sign-in screen'}). ${SIGN_IN_HINT}`, { url });
      }
      throw error;
    }
  }

  async snapshot() {
    const snap = await this.call('snapshot');
    if (snap.authState === 'sign-in-required') {
      throw new AuthRequiredError(`Gemini is asking for a Google sign-in (${snap.url}). ${SIGN_IN_HINT}`, {
        url: snap.url,
      });
    }
    return snap;
  }

  async rawSnapshot() {
    return this.call('snapshot');
  }

  async ready({ timeoutMs = 25000 } = {}) {
    const deadline = Date.now() + timeoutMs;
    let last = null;
    while (Date.now() < deadline) {
      const snap = await this.rawSnapshot().catch((error) => {
        last = error;
        return null;
      });
      if (snap) {
        if (snap.authState === 'sign-in-required' || /accounts\.google\.com|\/sign_in\//.test(snap.url || '')) {
          throw new AuthRequiredError(`Gemini is asking for a Google sign-in (${snap.url}). ${SIGN_IN_HINT}`, {
            url: snap.url,
          });
        }
        if (snap.editorText !== null) return snap;
        last = new Error(`Gemini page not ready (url: ${snap.url}).`);
      }
      await sleep(400);
    }
    throw new Error(`Gemini composer did not appear. ${last ? last.message : ''}`.trim());
  }

  async authStatusImpl() {
    let snap;
    try {
      snap = await this.rawSnapshot();
    } catch (error) {
      return { state: 'unreachable', url: null, targets: [], account: null, composerReady: false, hint: error.message };
    }
    const base = {
      state: snap.authState || 'unknown',
      url: snap.url || null,
      targets: snap.targets || [],
    };
    if (base.state !== 'signed-in') {
      return {
        ...base,
        account: null,
        composerReady: false,
        hint: base.state === 'sign-in-required' ? SIGN_IN_HINT : null,
      };
    }
    return {
      ...base,
      account: snap.account || null,
      conversationId: snap.conversationId || null,
      composerReady: snap.editorText !== null,
      hint: null,
    };
  }

  authStatus() {
    return this.read(() => this.authStatusImpl());
  }

  async loginImpl({ timeoutMs = 300000 } = {}) {
    await this.call('bring_to_front').catch(() => {});
    const deadline = Date.now() + timeoutMs;
    let last = await this.authStatusImpl();

    while (Date.now() < deadline) {
      last = await this.authStatusImpl();
      if (last.state === 'signed-in') {
        try {
          const snap = await this.ready({ timeoutMs: 30000 });
          return { signedIn: true, url: snap.url, account: snap.account, hint: null };
        } catch (error) {
          if (!(error instanceof AuthRequiredError)) throw error;
          last = { state: 'sign-in-required', url: error.url || last.url };
        }
      }
      await sleep(1500);
    }

    return {
      signedIn: false,
      state: last.state,
      url: last.url,
      hint: last.state === 'sign-in-required' ? SIGN_IN_HINT : 'Gemini page did not become usable in time.',
    };
  }

  login(options) {
    return this.locked(() => this.loginImpl(options));
  }

  async clearComposer() {
    const res = await this.call('set_prompt', { text: '' });
    if (!res.editorEmpty) throw new Error('Could not clear the Gemini composer before typing.');
  }

  async typePrompt(prompt) {
    const text = String(prompt);
    const res = await this.call('set_prompt', { text });
    if (humanize) await sleep(jitter(Math.min(1200, Math.max(250, text.length * 4)), 0.4));
    if (normalizeText(res.editorText) !== normalizeText(text)) {
      throw new Error(`Composer did not accept the full prompt (got: "${normalizeText(res.editorText).slice(0, 120)}").`);
    }
  }

  async waitForSent(baselineMessages, timeoutMs) {
    const deadline = Date.now() + timeoutMs;
    while (Date.now() < deadline) {
      const snap = await this.snapshot();
      if (snap.messages.length > baselineMessages) return true;
      await sleep(250);
    }
    return false;
  }

  async waitForAnswer(baselineMessages, { timeoutMs = 180000 } = {}) {
    const deadline = Date.now() + timeoutMs;
    let lastText = null;
    let stableSince = 0;
    let stoppedSince = null;
    let snapshot = null;

    while (Date.now() < deadline) {
      await sleep(700);
      snapshot = await this.snapshot();
      const last = snapshot.messages[snapshot.messages.length - 1];
      const hasModelMessage = snapshot.messages.length >= baselineMessages + 2 && last?.role === 'model';
      const hasContent = Boolean(last?.text) || Boolean(last?.images);
      if (!hasModelMessage || !hasContent) {
        if (!snapshot.streaming && snapshot.messages.length > baselineMessages) {
          stoppedSince ??= Date.now();
          if (Date.now() - stoppedSince >= 6000) {
            return {
              text: hasModelMessage ? last.text : '',
              images: hasModelMessage ? last.images || 0 : 0,
              timedOut: false,
              stopped: true,
              url: snapshot.url,
              conversationId: snapshot.conversationId,
              notebookId: snapshot.notebookId,
              streaming: false,
            };
          }
        } else {
          stoppedSince = null;
        }
        continue;
      }
      stoppedSince = null;
      if (last.text !== lastText) {
        lastText = last.text;
        stableSince = Date.now();
      }
      if (!snapshot.streaming && Date.now() - stableSince >= 1200) {
        return {
          text: last.text,
          images: last.images || 0,
          imageDetails: last.imageDetails || [],
          citations: last.citations || [],
          timedOut: false,
          url: snapshot.url,
          conversationId: snapshot.conversationId,
          notebookId: snapshot.notebookId,
          streaming: false,
        };
      }
    }

    const last = snapshot?.messages[snapshot.messages.length - 1];
    if (last?.role === 'model' && (last.text || last.images)) {
      return {
        text: last.text,
        images: last.images || 0,
        imageDetails: last.imageDetails || [],
        citations: last.citations || [],
        timedOut: true,
        url: snapshot.url,
        conversationId: snapshot.conversationId,
        notebookId: snapshot.notebookId,
        streaming: snapshot.streaming,
      };
    }
    throw new Error(`Gemini did not return an answer within ${Math.round(timeoutMs / 1000)}s.`);
  }

  async extractResponseImages(messageIndex = -1) {
    try {
      const dir = path.join(stateDir, 'images');
      const res = await this.call('extract_images', { dir, messageIndex });
      return res?.images || [];
    } catch {
      return [];
    }
  }

  async askImpl(prompt, { timeoutMs = 180000, newChat = false, mode, attachments, tools, thinking } = {}) {
    if (newChat) await this.newChatImpl();
    await this.ready();
    if (mode) await this.setModeImpl(mode);
    if (thinking) await this.setThinkingImpl(thinking);
    if (tools && tools.length > 0) {
      for (const tool of tools) await this.setToolImpl(tool, true);
    }
    if (attachments && attachments.length > 0) await this.attachImpl(attachments);
    const before = await this.snapshot();
    await this.clearComposer();
    await this.typePrompt(prompt);

    await waitForPromptGap((line) => this.log(line));
    await sleep(jitter(450, 0.8));

    let sent = false;
    for (let attempt = 0; attempt < 3 && !sent; attempt += 1) {
      await this.call('send_prompt').catch(() => {});
      sent = await this.waitForSent(before.messages.length, 8000);
    }
    if (sent) recordPrompt();
    if (!sent) {
      throw new Error('Gemini did not accept the prompt (no new user message appeared). The composer text was left in place.');
    }
    const answer = await this.waitForAnswer(before.messages.length, { timeoutMs });
    if (answer.images > 0) {
      const captured = await this.extractResponseImages(-1);
      if (captured.length > 0) answer.imageDetails = captured;
    }
    return { ...answer, prompt, notebookId: answer.notebookId || before.notebookId || null };
  }

  ask(prompt, options) {
    return this.locked(() => this.askImpl(prompt, options));
  }

  async newChatImpl({ mode } = {}) {
    await this.call('new_chat');
    const deadline = Date.now() + 15000;
    let snap = await this.ready();
    while (Date.now() < deadline && (snap.conversationId || snap.notebookId)) {
      await sleep(250);
      snap = await this.ready();
    }
    if (mode) await this.setModeImpl(mode);
    return { url: snap.url, conversationId: snap.conversationId, mode: mode ? String(mode).toLowerCase() : null };
  }

  newChat(options) {
    return this.locked(() => this.newChatImpl(options));
  }

  async setModeImpl(mode) {
    await this.call('set_mode', { mode });
    const snap = await this.snapshot();
    const wanted = String(mode ?? '').trim().toLowerCase();
    if (snap.mode !== wanted) throw new Error(`Gemini did not switch to ${wanted} mode.`);
    return { mode: snap.mode, options: snap.modeOptions, placeholder: snap.editorPlaceholder };
  }

  setMode(mode) {
    return this.locked(() => this.setModeImpl(mode));
  }

  models() {
    return this.read(() => this.call('models'));
  }

  setModel(name) {
    return this.locked(() => this.call('set_model', { name }));
  }

  thinking() {
    return this.read(() => this.call('thinking'));
  }

  setThinkingImpl(level) {
    return this.call('set_thinking', { level });
  }

  setThinking(level) {
    return this.locked(() => this.setThinkingImpl(level));
  }

  tools() {
    return this.read(() => this.call('tools'));
  }

  setToolImpl(name, enabled = true) {
    return this.call('set_tool', { name, enabled: Boolean(enabled) });
  }

  setTool(name, enabled = true) {
    return this.locked(() => this.setToolImpl(name, enabled));
  }

  async attachImpl(paths) {
    const files = (Array.isArray(paths) ? paths : [paths]).filter(Boolean).map((file) => path.resolve(String(file)));
    if (files.length === 0) throw new Error('No files to attach.');
    for (const file of files) {
      if (!fs.existsSync(file)) throw new Error(`File not found: ${file}`);
    }
    return this.call('attach', { paths: files }, { timeoutMs: 60000 });
  }

  attach(paths) {
    return this.locked(() => this.attachImpl(paths));
  }

  async transcriptImpl() {
    const snap = await this.ready();
    const last = snap.messages[snap.messages.length - 1];
    if (last?.role === 'model' && last.images > 0) {
      const captured = await this.extractResponseImages(-1);
      if (captured.length > 0) last.imageDetails = captured;
    }
    return {
      url: snap.url,
      conversationId: snap.conversationId,
      notebookId: snap.notebookId,
      model: snap.model,
      streaming: snap.streaming,
      messages: snap.messages,
    };
  }

  transcript() {
    return this.read(() => this.transcriptImpl());
  }

  conversations(options = {}) {
    return this.read(() => this.call('conversations', { limit: options.limit || 50 }));
  }

  async openConversationImpl(query) {
    const before = await this.ready();
    const found = await this.call('open_conversation', { query });
    const snap = await settleConversation(() => this.snapshot(), before, found, { pollMs: 350 });
    const last = snap.messages[snap.messages.length - 1];
    if (last?.role === 'model' && last.images > 0) {
      const captured = await this.extractResponseImages(-1);
      if (captured.length > 0) last.imageDetails = captured;
    }
    return { conversation: found, messages: snap.messages, url: snap.url };
  }

  openConversation(query) {
    return this.locked(() => this.openConversationImpl(query));
  }

  notebooks(options = {}) {
    return this.read(() => this.call('notebooks', { limit: options.limit || 50 }));
  }

  async openNotebookImpl(query) {
    const found = await this.call('open_notebook', { query });
    const deadline = Date.now() + 15000;
    let snap = await this.ready();
    while (Date.now() < deadline && snap.notebookId !== found.id) {
      await sleep(350);
      snap = await this.ready();
    }
    await sleep(600);
    const chats = await this.call('notebook_chats').catch(() => ({ chats: [] }));
    return { notebook: found, url: snap.url, notebookId: snap.notebookId, pastChats: chats.chats || [] };
  }

  openNotebook(query) {
    return this.locked(() => this.openNotebookImpl(query));
  }

  async notebookChatsImpl() {
    const snap = await this.ready();
    if (!snap.notebookId) throw new Error('Open a notebook first (run open-notebook).');
    return this.call('notebook_chats');
  }

  notebookChats() {
    return this.read(() => this.notebookChatsImpl());
  }

  async openNotebookChatImpl(title) {
    await this.call('open_notebook_chat', { title });
    await sleep(1200);
    const after = await this.ready();
    return { url: after.url, conversationId: after.conversationId };
  }

  openNotebookChat(title) {
    return this.locked(() => this.openNotebookChatImpl(title));
  }

  newNotebook(name) {
    return this.locked(() => this.call('new_notebook', { name }, { timeoutMs: 60000 }));
  }

  renameNotebook(name) {
    return this.locked(() => this.call('rename_notebook', { name }));
  }

  deleteNotebook() {
    return this.locked(() => this.call('delete_notebook', {}, { timeoutMs: 45000 }));
  }

  async addToNotebookImpl(notebook, { conversation } = {}) {
    const nb = String(notebook ?? '').trim();
    if (!nb) throw new Error('notebook name or id is required');
    if (conversation && String(conversation).trim()) {
      await this.openConversationImpl(String(conversation).trim());
    }
    return this.call('add_to_notebook', { notebook: nb });
  }

  addToNotebook(notebook, options = {}) {
    return this.locked(() => this.addToNotebookImpl(notebook, options));
  }

  stop() {
    return this.locked(() => this.call('stop'));
  }

  async screenshotBuffer() {
    const res = await this.call('screenshot', {});
    return Buffer.from(res.data, 'base64');
  }

  async screenshotTo(filePath) {
    const target = path.resolve(filePath);
    const res = await this.call('screenshot', { path: target });
    return { path: res.path || target, bytes: res.bytes };
  }

  dispose() {
    this.client.close();
  }
}
