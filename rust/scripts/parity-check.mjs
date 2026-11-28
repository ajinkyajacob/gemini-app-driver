import { spawnSync } from 'node:child_process';
import assert from 'node:assert/strict';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const SCRIPT_DIR = path.dirname(fileURLToPath(import.meta.url));
const REPO_ROOT = path.resolve(SCRIPT_DIR, '..', '..');
const RUST_EXE = path.join(REPO_ROOT, 'rust', 'target', 'release', 'gemini-app-driver.exe');

// Resolve Node entry from env, local UIA-capable checkout, or main checkout sibling under .t3/projects.
function resolveNodeEntry() {
  if (process.env.GEMINI_NODE_ENTRY) return process.env.GEMINI_NODE_ENTRY;
  if (fs.existsSync(path.join(REPO_ROOT, 'src', 'uia-gemini.js'))) {
    return path.join(REPO_ROOT, 'bin', 'gemini-app-driver.js');
  }
  const mainRepo = path.resolve(REPO_ROOT, '..', '..', '..', 'projects', 'gemini-app-driver', 'bin', 'gemini-app-driver.js');
  return fs.existsSync(mainRepo) ? mainRepo : path.join(REPO_ROOT, 'bin', 'gemini-app-driver.js');
}
const NODE_ENTRY = resolveNodeEntry();

const IS_LIVE = process.argv.includes('--live');
const USE_ISOLATED_STATE = process.argv.includes('--isolated-state');
const TEMP_STATE = USE_ISOLATED_STATE ? fs.mkdtempSync(path.join(os.tmpdir(), 'gemini-parity-state-')) : null;

function envWithState() {
  if (!TEMP_STATE) return process.env;
  return { ...process.env, GEMINI_DRIVER_STATE_DIR: TEMP_STATE };
}

function runNode(args, input = null) {
  return spawnSync('node', [NODE_ENTRY, ...args], {
    input,
    encoding: 'utf8',
    windowsHide: true,
    timeout: 60000,
    env: envWithState(),
  });
}

function runRust(args, input = null) {
  return spawnSync(RUST_EXE, args, {
    input,
    encoding: 'utf8',
    windowsHide: true,
    timeout: 60000,
    env: envWithState(),
  });
}

function sortedKeys(obj) {
  if (Array.isArray(obj)) return obj.map(sortedKeys);
  if (obj && typeof obj === 'object') {
    const out = {};
    for (const k of Object.keys(obj).sort()) out[k] = sortedKeys(obj[k]);
    return out;
  }
  return obj;
}

function runMcpLines(runner, lines) {
  const res = runner(['mcp'], lines.join('\n') + '\n');
  assert.equal(res.status, 0, `mcp exited with ${res.status}: ${res.stderr}`);
  // Strict NDJSON check: LF-only framing and every non-empty line must parse cleanly as JSON-RPC 2.0.
  assert.ok(!res.stdout.includes('\r'), 'stdout must use LF-only NDJSON without CR');
  const rawLines = res.stdout.split('\n').filter(Boolean);
  return rawLines.map((line) => {
    const parsed = JSON.parse(line);
    assert.equal(parsed.jsonrpc, '2.0', `missing jsonrpc 2.0 on line: ${line}`);
    return parsed;
  });
}

function byId(list, id) {
  const item = list.find((r) => r.id === id);
  assert.ok(item, `missing response id=${JSON.stringify(id)}`);
  return item;
}

function check(name, fn) {
  try {
    fn();
    console.log(`PASS ${name}`);
  } catch (err) {
    console.error(`FAIL ${name}: ${err.message}`);
    process.exitCode = 1;
  }
}

assert.ok(fs.existsSync(RUST_EXE), `Missing release binary: ${RUST_EXE}`);
assert.ok(fs.existsSync(NODE_ENTRY), `Missing Node entry: ${NODE_ENTRY}`);

check('cli help parity', () => {
  const n = runNode(['help']);
  const r = runRust(['help']);
  assert.equal(n.status, 0);
  assert.equal(r.status, 0);
  assert.equal(r.stdout.replace(/\r\n/g, '\n').trim(), n.stdout.replace(/\r\n/g, '\n').trim());
});

check('mcp offline strict NDJSON, 25 tool schemas & error codes', () => {
  const lines = [
    JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'initialize', params: {} }),
    JSON.stringify({ jsonrpc: '2.0', method: 'notifications/initialized' }),
    JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'tools/list' }),
    '{bad json',
    JSON.stringify({ jsonrpc: '2.0', id: 3, method: 'no/such/method' }),
    JSON.stringify({ jsonrpc: '2.0', id: 4, method: 'tools/call', params: { name: 'unknown_tool', arguments: {} } }),
  ];
  const n = runMcpLines(runNode, lines);
  const r = runMcpLines(runRust, lines);
  assert.equal(r.length, n.length, `response count ${r.length} != ${n.length}`);
  assert.deepEqual(sortedKeys(byId(r, 1)), sortedKeys(byId(n, 1)), 'initialize mismatch');
  assert.deepEqual(sortedKeys(byId(r, 2)), sortedKeys(byId(n, 2)), 'tools/list schema mismatch');
  assert.equal(byId(r, null).error.code, byId(n, null).error.code);
  assert.equal(byId(r, 3).error.code, byId(n, 3).error.code);
  assert.equal(byId(r, 4).result.isError, byId(n, 4).result.isError);
});

check('cli status JSON key parity', () => {
  const n = runNode(['status']);
  const r = runRust(['status']);
  assert.equal(n.status, 0, n.stderr);
  assert.equal(r.status, 0, r.stderr);
  const nj = JSON.parse(n.stdout);
  const rj = JSON.parse(r.stdout);
  assert.deepEqual(Object.keys(rj).sort(), Object.keys(nj).sort(), 'status keys mismatch');
  assert.equal(rj.installedVersion, nj.installedVersion);
  assert.equal(rj.installRoot, nj.installRoot);
  assert.equal(rj.transport, nj.transport);
  assert.equal(rj.integrityProtected, nj.integrityProtected);
  assert.equal(rj.guardState, nj.guardState);
});

if (IS_LIVE) {
  check('rust setup', () => {
    const s = runRust(['setup']);
    assert.equal(s.status, 0, s.stderr || s.stdout);
    const j = JSON.parse(s.stdout);
    assert.equal(j.ok, true);
    assert.equal(j.auth, 'signed-in');
  });

  let targetConv = process.env.GEMINI_PARITY_CONV || null;
  if (!targetConv) {
    const convs = runRust(['conversations', '--limit', '1', '--json']);
    assert.equal(convs.status, 0, convs.stderr || convs.stdout);
    const list = JSON.parse(convs.stdout).conversations || [];
    assert.ok(list.length > 0, 'no sidebar conversations available for live open parity check');
    targetConv = list[0].id;
  }
  check(`rust open ${targetConv}`, () => {
    const o = runRust(['open', targetConv, '--json']);
    assert.equal(o.status, 0, o.stderr || o.stdout);
    const j = JSON.parse(o.stdout);
    assert.equal(j.conversation?.id, targetConv);
    assert.ok(Array.isArray(j.messages));
  });

  const sleep = (ms) => Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, ms);

  for (const [label, args] of [
    ['model --json', ['model', '--json']],
    ['thinking --json', ['thinking', '--json']],
    ['tools --json', ['tools', '--json']],
    ['conversations --limit 5 --json', ['conversations', '--limit', '5', '--json']],
    ['notebooks --limit 5 --json', ['notebooks', '--limit', '5', '--json']],
    ['read --json', ['read', '--json']],
  ]) {
    check(`live CLI parity: ${label}`, () => {
      const n = runNode(args);
      sleep(400);
      const r = runRust(args);
      sleep(400);
      assert.equal(n.status, 0, `node ${label}: ${n.stderr}`);
      assert.equal(r.status, 0, `rust ${label}: ${r.stderr}`);
      assert.deepEqual(Object.keys(JSON.parse(r.stdout)).sort(), Object.keys(JSON.parse(n.stdout)).sort());
    });
  }

  check('live stdio MCP parity (sequential JS -> Rust & Rust -> JS): status, open, read, screenshot', () => {
    const seq = [
      JSON.stringify({ jsonrpc: '2.0', id: 1, method: 'initialize', params: {} }),
      JSON.stringify({ jsonrpc: '2.0', id: 2, method: 'tools/call', params: { name: 'gemini_status', arguments: {} } }),
      JSON.stringify({ jsonrpc: '2.0', id: 3, method: 'tools/call', params: { name: 'gemini_open', arguments: { conversation: targetConv } } }),
      JSON.stringify({ jsonrpc: '2.0', id: 4, method: 'tools/call', params: { name: 'gemini_read', arguments: {} } }),
      JSON.stringify({ jsonrpc: '2.0', id: 5, method: 'tools/call', params: { name: 'gemini_screenshot', arguments: {} } }),
    ];
    const n = runMcpLines(runNode, seq);
    sleep(400);
    const r = runMcpLines(runRust, seq);
    sleep(400);
    const r2 = runMcpLines(runRust, seq.slice(0, 3));
    sleep(400);
    const n2 = runMcpLines(runNode, seq.slice(0, 3));

    assert.equal(n.length, 5);
    assert.equal(r.length, 5);
    assert.equal(r2.length, 3);
    assert.equal(n2.length, 3);

    const ns = JSON.parse(byId(n, 2).result.content[0].text);
    const rs = JSON.parse(byId(r, 2).result.content[0].text);
    assert.deepEqual(Object.keys(rs).sort(), Object.keys(ns).sort());
    assert.equal(rs.uia, true);

    const no = JSON.parse(byId(n, 3).result.content[0].text);
    const ro = JSON.parse(byId(r, 3).result.content[0].text);
    assert.equal(ro.conversation.id, targetConv);
    assert.equal(no.conversation.id, targetConv);
    assert.equal(ro.messages.length, no.messages.length);

    const nr = JSON.parse(byId(n, 4).result.content[0].text);
    const rr = JSON.parse(byId(r, 4).result.content[0].text);
    assert.deepEqual(Object.keys(rr).sort(), Object.keys(nr).sort());
    assert.equal(rr.messages.length, nr.messages.length);

    const nShot = byId(n, 5).result.content;
    const rShot = byId(r, 5).result.content;
    assert.equal(rShot[0].type, 'image');
    assert.equal(rShot[0].mimeType, nShot[0].mimeType);
    assert.ok(rShot[0].data.length > 5000);
    const nMeta = JSON.parse(nShot[1].text);
    const rMeta = JSON.parse(rShot[1].text);
    assert.deepEqual(Object.keys(rMeta).sort(), Object.keys(nMeta).sort());

    assert.equal(byId(r2, 2).result.isError, undefined);
    assert.equal(byId(n2, 2).result.isError, undefined);
    assert.equal(byId(r2, 3).result.isError, undefined);
    assert.equal(byId(n2, 3).result.isError, undefined);
    const r2Open = JSON.parse(byId(r2, 3).result.content[0].text);
    const n2Open = JSON.parse(byId(n2, 3).result.content[0].text);
    assert.equal(r2Open.conversation.id, targetConv);
    assert.equal(n2Open.conversation.id, targetConv);
    assert.equal(r2Open.messages.length, n2Open.messages.length);
  });
}

if (TEMP_STATE) {
  fs.rmSync(TEMP_STATE, { recursive: true, force: true });
}
