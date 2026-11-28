import test from 'node:test';
import assert from 'node:assert/strict';
import { settleConversation } from '../src/conversation-settle.js';

function snap(id, messages, streaming = false) {
  return {
    url: id ? `https://gemini.google.com/app/${id}` : 'https://gemini.google.com/app',
    conversationId: id,
    notebookId: null,
    editorText: '',
    editorEmpty: true,
    streaming,
    messages,
  };
}

test('rejects stale DOM from previous conversation until new messages load', async () => {
  const oldMsgs = [
    { role: 'user', text: 'old q', images: 0 },
    { role: 'model', text: 'old a', images: 0 },
  ];
  const newMsgs = [
    { role: 'user', text: 'new q', images: 0 },
    { role: 'model', text: 'new a', images: 0 },
  ];
  const queue = [
    snap('target1', oldMsgs, false),
    snap('target1', newMsgs, false),
  ];
  const res = await settleConversation(
    async () => (queue.length > 1 ? queue.shift() : queue[0]),
    snap('old1', oldMsgs, false),
    { id: 'target1', title: 'Target' },
    { pollMs: 20, timeoutMs: 3000 },
  );
  assert.equal(res.messages[0].text, 'new q');
  assert.equal(res.messages[1].text, 'new a');
});

test('waits past 600ms for slow model response then settles on both messages', async () => {
  const oneMsg = [{ role: 'user', text: 'slow q', images: 0 }];
  const twoMsgs = [
    { role: 'user', text: 'slow q', images: 0 },
    { role: 'model', text: 'slow a', images: 0 },
  ];
  let polls = 0;
  const res = await settleConversation(
    async () => {
      polls += 1;
      return polls <= 4 ? snap('target1', oneMsg, false) : snap('target1', twoMsgs, false);
    },
    snap(null, [], false),
    { id: 'target1', title: 'Target' },
    { pollMs: 250, timeoutMs: 5000 },
  );
  assert.equal(res.messages.length, 2);
  assert.equal(res.messages[1].text, 'slow a');
});

test('does not settle while streaming or empty model skeleton placeholder is present', async () => {
  const queue = [
    snap('target1', [{ role: 'user', text: 'q', images: 0 }, { role: 'model', text: '', images: 0 }], true),
    snap('target1', [{ role: 'user', text: 'q', images: 0 }, { role: 'model', text: '', images: 0 }], false),
    snap('target1', [{ role: 'user', text: 'q', images: 0 }, { role: 'model', text: 'real answer', images: 0 }], false),
  ];
  const res = await settleConversation(
    async () => (queue.length > 1 ? queue.shift() : queue[0]),
    snap(null, [], false),
    { id: 'target1', title: 'Target' },
    { pollMs: 20, timeoutMs: 4000 },
  );
  assert.equal(res.messages[1].text, 'real answer');
});

test('throws timeout error when conversationId never switches to target', async () => {
  await assert.rejects(
    () =>
      settleConversation(
        async () => snap('other', [], false),
        snap('other', [], false),
        { id: 'target1', title: 'Target' },
        { pollMs: 20, timeoutMs: 120 },
      ),
    /Timed out waiting for conversation "Target" \(target1\)/,
  );
});
