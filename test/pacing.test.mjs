import test from 'node:test';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';

test('withFileLock recovers immediately from lock held by a dead PID', async () => {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-pacing-test-'));
  process.env.GEMINI_DRIVER_STATE_DIR = dir;
  try {
    const { withFileLock } = await import(`../src/pacing.js?t=${Date.now()}`);
    const lockPath = path.join(dir, 'action.lock');
    // PID 99999999 is not an active process; recovery should not wait 10 minutes.
    fs.writeFileSync(lockPath, JSON.stringify({ pid: 99999999, at: Date.now() }));
    const started = Date.now();
    const res = await withFileLock(async () => 'ok', { timeoutMs: 5000 });
    assert.equal(res, 'ok');
    assert.ok(Date.now() - started < 2000, 'should recover dead-PID lock promptly');
    assert.equal(fs.existsSync(lockPath), false);
  } finally {
    fs.rmSync(dir, { recursive: true, force: true });
  }
});
