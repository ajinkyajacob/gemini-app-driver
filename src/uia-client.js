import { execFileSync, spawn } from 'node:child_process';
import crypto from 'node:crypto';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
import { fileURLToPath } from 'node:url';

const __dirname = path.dirname(fileURLToPath(import.meta.url));
const CS_SOURCE = path.join(__dirname, 'uia', 'GeminiUiaHelper.cs');

const STATE_DIR = process.env.GEMINI_DRIVER_STATE_DIR
  || path.join(process.env.LOCALAPPDATA || os.homedir(), 'gemini-driver');
const BIN_DIR = path.join(STATE_DIR, 'bin');

function findCsc() {
  const roots = [
    path.join(process.env.WINDIR || 'C:\\Windows', 'Microsoft.NET', 'Framework64'),
    path.join(process.env.WINDIR || 'C:\\Windows', 'Microsoft.NET', 'Framework'),
  ];
  for (const root of roots) {
    if (!fs.existsSync(root)) continue;
    const versions = fs
      .readdirSync(root, { withFileTypes: true })
      .filter((entry) => entry.isDirectory() && /^v4\./.test(entry.name))
      .map((entry) => path.join(root, entry.name, 'csc.exe'))
      .filter((candidate) => fs.existsSync(candidate))
      .sort()
      .reverse();
    if (versions.length > 0) return versions[0];
  }
  throw new Error('Could not locate .NET Framework csc.exe to build the Windows UIA helper.');
}

export function ensureUiaHelper() {
  const source = fs.readFileSync(CS_SOURCE);
  const hash = crypto.createHash('sha256').update(source).digest('hex').slice(0, 12);
  const exePath = path.join(BIN_DIR, `GeminiUiaHelper-${hash}.exe`);
  if (fs.existsSync(exePath)) return exePath;

  fs.mkdirSync(BIN_DIR, { recursive: true });
  const csc = findCsc();
  const fwDir = path.dirname(csc);
  const wpfDir = path.join(fwDir, 'WPF');
  const refPath = (dll) => {
    const inWpf = path.join(wpfDir, dll);
    return fs.existsSync(inWpf) ? inWpf : dll;
  };
  const tmpExe = path.join(BIN_DIR, `GeminiUiaHelper-${hash}.${process.pid}.tmp.exe`);
  try {
    execFileSync(
      csc,
      [
        '/nologo',
        '/optimize+',
        '/target:exe',
        `/out:${tmpExe}`,
        `/reference:${refPath('UIAutomationClient.dll')}`,
        `/reference:${refPath('UIAutomationTypes.dll')}`,
        `/reference:${refPath('WindowsBase.dll')}`,
        '/reference:System.Drawing.dll',
        '/reference:System.Web.Extensions.dll',
        CS_SOURCE,
      ],
      { windowsHide: true, encoding: 'utf8' },
    );
    fs.renameSync(tmpExe, exePath);
  } catch (error) {
    fs.rmSync(tmpExe, { force: true });
    throw new Error(`Failed to compile GeminiUiaHelper.exe: ${error.stderr || error.stdout || error.message}`);
  }
  return exePath;
}

export class UiaClient {
  constructor() {
    this.proc = null;
    this.nextId = 0;
    this.pending = new Map();
    this.buffer = '';
  }

  ensureStarted() {
    if (this.proc && !this.proc.killed && this.proc.exitCode === null) return;
    const exePath = ensureUiaHelper();
    this.proc = spawn(exePath, ['--stdio'], {
      windowsHide: true,
      stdio: ['pipe', 'pipe', 'pipe'],
    });
    this.buffer = '';
    this.stderr = '';
    this.proc.stderr.setEncoding('utf8');
    this.proc.stderr.on('data', (chunk) => {
      this.stderr += chunk;
    });
    this.proc.stdout.setEncoding('utf8');
    this.proc.stdout.on('data', (chunk) => {
      this.buffer += chunk;
      let idx = this.buffer.indexOf('\n');
      while (idx !== -1) {
        const line = this.buffer.slice(0, idx).trim();
        this.buffer = this.buffer.slice(idx + 1);
        if (line) this.handleLine(line);
        idx = this.buffer.indexOf('\n');
      }
    });
    this.proc.on('exit', (code, signal) => {
      const detail = this.stderr.trim();
      const reason = detail
        ? `UIA helper process exited (${code ?? signal}): ${detail}`
        : `UIA helper process exited unexpectedly (${code ?? signal}).`;
      for (const [, entry] of this.pending) {
        clearTimeout(entry.timer);
        entry.reject(new Error(reason));
      }
      this.pending.clear();
      this.proc = null;
    });
    this.proc.on('error', (error) => {
      for (const [, entry] of this.pending) {
        clearTimeout(entry.timer);
        entry.reject(error);
      }
      this.pending.clear();
      this.proc = null;
    });
  }

  handleLine(line) {
    let msg;
    try {
      msg = JSON.parse(line);
    } catch {
      return;
    }
    const entry = this.pending.get(msg.id);
    if (!entry) return;
    this.pending.delete(msg.id);
    clearTimeout(entry.timer);
    if (msg.ok) entry.resolve(msg.result);
    else entry.reject(new Error(msg.error || 'UIA operation failed.'));
  }

  call(op, args = {}, { timeoutMs = 45000 } = {}) {
    this.ensureStarted();
    return new Promise((resolve, reject) => {
      const id = ++this.nextId;
      const timer = setTimeout(() => {
        this.pending.delete(id);
        reject(new Error(`UIA call timed out: ${op}`));
      }, timeoutMs);
      this.pending.set(id, { resolve, reject, timer });
      this.proc.stdin.write(`${JSON.stringify({ id, op, args })}\n`);
    });
  }

  close() {
    if (!this.proc) return;
    try {
      this.proc.stdin.end();
      this.proc.kill();
    } catch {
      // ignore
    }
    this.proc = null;
  }
}
