import { sleep } from './app.js';
import { AuthRequiredError, SIGN_IN_HINT } from './auth.js';

function hashMessage(msg) {
  if (!msg) return '';
  return `${msg.role}|${msg.images || 0}|${msg.text || ''}`;
}

function fingerprintOf(snap) {
  const msgs = snap?.messages || [];
  return {
    conversationId: snap?.conversationId || null,
    len: msgs.length,
    first: msgs.length > 0 ? hashMessage(msgs[0]) : null,
    last: msgs.length > 0 ? hashMessage(msgs[msgs.length - 1]) : null,
  };
}

function sameMessages(a, b) {
  return a.len === b.len && a.first === b.first && a.last === b.last;
}

function sameFingerprint(a, b) {
  return a.conversationId === b.conversationId && sameMessages(a, b);
}

function stateKeyOf(snap) {
  const msgs = snap?.messages || [];
  const last = msgs[msgs.length - 1];
  return `${snap?.conversationId || ''}|${msgs.length}|${last?.text?.length || 0}|${last?.images || 0}|${Boolean(snap?.streaming)}`;
}

function hasEmptyModelSkeleton(snap) {
  const msgs = snap?.messages || [];
  const last = msgs[msgs.length - 1];
  return Boolean(last && last.role === 'model' && !String(last.text || '').trim() && !(last.images > 0));
}

export async function settleConversation(
  snapshotFn,
  before,
  found,
  { timeoutMs = 15000, pollMs = 350, requireEditor = false } = {},
) {
  const beforeFp = fingerprintOf(before);
  const deadline = Date.now() + timeoutMs;
  let prevKey = null;
  let stableSince = 0;
  let lastSnap = null;
  let staleDom = false;
  let firstPoll = true;

  while (true) {
    const snap = await snapshotFn();
    if (/accounts\.google\.com|\/sign_in\//i.test(snap?.url || '')) {
      throw new AuthRequiredError(`Gemini is asking for a Google sign-in (${snap.url}). ${SIGN_IN_HINT}`, {
        url: snap.url,
      });
    }

    const snapFp = fingerprintOf(snap);
    const targetMatches = snap?.conversationId === found.id;
    staleDom = Boolean(
      beforeFp.conversationId !== found.id && beforeFp.len > 0 && sameMessages(snapFp, beforeFp),
    );
    const emptyModelSkeleton = hasEmptyModelSkeleton(snap);
    const editorOk = !requireEditor || snap?.editorText !== null;

    if (
      firstPoll &&
      beforeFp.conversationId === found.id &&
      targetMatches &&
      sameFingerprint(snapFp, beforeFp) &&
      !snap.streaming &&
      !emptyModelSkeleton &&
      editorOk
    ) {
      return snap;
    }
    firstPoll = false;

    const now = Date.now();
    if (targetMatches && !staleDom && !snap.streaming && !emptyModelSkeleton && editorOk) {
      const key = stateKeyOf(snap);
      if (key !== prevKey) {
        prevKey = key;
        stableSince = now;
      }
      const len = (snap.messages || []).length;
      const quiesceMs = len >= 2 ? 450 : len === 1 ? 1600 : 2500;
      if (now - stableSince >= quiesceMs) {
        return snap;
      }
    } else {
      prevKey = null;
      stableSince = 0;
    }

    lastSnap = snap;
    if (Date.now() >= deadline) {
      if (lastSnap?.conversationId === found.id && !staleDom) {
        return lastSnap;
      }
      throw new Error(
        `Timed out waiting for conversation "${found.title}" (${found.id}) to open (current url: ${lastSnap?.url || 'unknown'}).`,
      );
    }
    await sleep(pollMs);
  }
}
