import crypto from 'node:crypto';
import fs from 'node:fs';
import { resolveInstall } from './paths.js';

// The desktop app refuses to start when a debugging switch such as
// --remote-debugging-port is present on the command line. This is a single
// boolean check in the bundled main process:
//
//   var X = guard(h.app.isPackaged && ENV!=="dev", process.argv, process.execArgv);
//   X ? (log + app.exit(1)) : start()
//
// Names change between releases (1.18 used wg/h/P, 1.19 used zm/h/k, 1.21 used vw/w/N),
// so match the stable shape instead of exact identifiers. On builds without
// Electron ASAR integrity validation (<=1.19), we flip the condition to false
// with a byte-for-byte, same-length replacement.
//
// Starting in 1.21.1, Gemini.exe embeds an ElectronAsar PE integrity manifest
// and validates SHA-256 hashes of app.asar at startup, so patching app.asar
// fails immediately with "ASAR Integrity Violation". Those builds must use the
// non-patching Windows UI Automation (UIA) transport instead.
const GUARD_PATTERN = /[A-Za-z_$][\w$]*\.app\.isPackaged&&[A-Za-z_$][\w$]*!=="dev"/g;
const PATCHED_PATTERN = /!1 {2,},process\.argv,process\.execArgv\)/;

function readAsar(file) {
  return fs.readFileSync(file);
}

export function readAsarHeader(asarPath) {
  const fd = fs.openSync(asarPath, 'r');
  try {
    const prefix = Buffer.alloc(16);
    if (fs.readSync(fd, prefix, 0, 16, 0) < 16) return null;
    const headerSize = prefix.readUInt32LE(12);
    if (headerSize === 0 || headerSize > 32 * 1024 * 1024) return null;
    const headerBuf = Buffer.alloc(headerSize);
    if (fs.readSync(fd, headerBuf, 0, headerSize, 16) < headerSize) return null;
    const headerStr = headerBuf.toString('utf8');
    const baseOffset = 16 + ((headerSize + 3) & ~3);
    return {
      headerSize,
      headerStr,
      header: JSON.parse(headerStr),
      headerSha256: crypto.createHash('sha256').update(headerBuf).digest('hex'),
      baseOffset,
    };
  } catch {
    return null;
  } finally {
    fs.closeSync(fd);
  }
}

// Electron embeds ASAR integrity metadata in the Windows PE .rsrc section as
// JSON like: [{"file":"resources\\app.asar","alg":"SHA256","value":"<hex>"}].
// Reading only the .rsrc section keeps this check under ~2 ms on a 250 MB exe.
export function readExeAsarIntegrity(exePath) {
  if (!exePath || !fs.existsSync(exePath)) return null;
  const fd = fs.openSync(exePath, 'r');
  try {
    const hdr = Buffer.alloc(4096);
    const bytesRead = fs.readSync(fd, hdr, 0, hdr.length, 0);
    if (bytesRead < 64 || hdr.readUInt16LE(0) !== 0x5a4d) return null; // MZ
    const peOff = hdr.readUInt32LE(0x3c);
    if (peOff + 24 >= bytesRead || hdr.toString('ascii', peOff, peOff + 4) !== 'PE\0\0') return null;

    const numSec = hdr.readUInt16LE(peOff + 6);
    const optSize = hdr.readUInt16LE(peOff + 20);
    const secTable = peOff + 24 + optSize;

    let rsrcPtr = 0;
    let rsrcSize = 0;
    for (let i = 0; i < numSec; i += 1) {
      const off = secTable + i * 40;
      if (off + 40 > bytesRead) break;
      const name = hdr.slice(off, off + 8).toString('utf8').replace(/\0+$/, '');
      if (name === '.rsrc') {
        rsrcSize = hdr.readUInt32LE(off + 16);
        rsrcPtr = hdr.readUInt32LE(off + 20);
        break;
      }
    }
    if (!rsrcPtr || !rsrcSize || rsrcSize > 16 * 1024 * 1024) return null;

    const rsrc = Buffer.alloc(rsrcSize);
    fs.readSync(fd, rsrc, 0, rsrcSize, rsrcPtr);
    const marker = Buffer.from('"resources\\\\app.asar"', 'utf8');
    const idx = rsrc.indexOf(marker);
    if (idx < 0) return null;

    const start = rsrc.lastIndexOf(0x5b /* '[' */, idx);
    const end = rsrc.indexOf(0x5d /* ']' */, idx);
    if (start < 0 || end < start || end - start > 4096) return null;

    const entries = JSON.parse(rsrc.slice(start, end + 1).toString('utf8'));
    return entries.find((entry) => /app\.asar$/i.test(entry?.file || '')) || entries[0] || null;
  } catch {
    return null;
  } finally {
    fs.closeSync(fd);
  }
}

export function verifyAsarIntegrity(install = resolveInstall()) {
  const manifest = readExeAsarIntegrity(install.appExe);
  const parsed = readAsarHeader(install.asarPath);
  if (!parsed) return { protected: Boolean(manifest), valid: false, reason: 'invalid app.asar header' };
  if (!manifest) return { protected: false, valid: true, reason: null };

  const expectedHeaderHash = String(manifest.value || '').toLowerCase();
  if (expectedHeaderHash && parsed.headerSha256 !== expectedHeaderHash) {
    return {
      protected: true,
      valid: false,
      expectedHeaderHash,
      actualHeaderHash: parsed.headerSha256,
      reason: 'app.asar header hash does not match Gemini.exe integrity manifest',
    };
  }

  const buf = readAsar(install.asarPath);
  const checkNode = (node, rel = '') => {
    if (node.files) {
      for (const [k, v] of Object.entries(node.files)) {
        const err = checkNode(v, rel ? `${rel}/${k}` : k);
        if (err) return err;
      }
      return null;
    }
    if (!node.unpacked && node.integrity?.hash) {
      const start = parsed.baseOffset + Number(node.offset);
      const slice = buf.subarray(start, start + node.size);
      const actual = crypto.createHash('sha256').update(slice).digest('hex');
      if (actual !== node.integrity.hash) {
        return `${rel}: hash mismatch (got ${actual}, expected ${node.integrity.hash})`;
      }
    }
    return null;
  };
  const fileErr = checkNode(parsed.header);
  if (fileErr) return { protected: true, valid: false, reason: fileErr };
  return { protected: true, valid: true, expectedHeaderHash, actualHeaderHash: parsed.headerSha256, reason: null };
}

export function guardStatus(install = resolveInstall()) {
  const integrityManifest = readExeAsarIntegrity(install.appExe);
  const integrityProtected = Boolean(integrityManifest);
  const text = readAsar(install.asarPath).toString('latin1');
  PATCHED_PATTERN.lastIndex = 0;
  if (PATCHED_PATTERN.test(text)) {
    return { state: 'patched', integrityProtected, integrityManifest, ...install };
  }
  GUARD_PATTERN.lastIndex = 0;
  if (GUARD_PATTERN.test(text)) {
    return { state: 'unpatched', integrityProtected, integrityManifest, ...install };
  }
  return { state: 'unknown', integrityProtected, integrityManifest, ...install };
}

export function applyGuard(install = resolveInstall()) {
  const status = guardStatus(install);
  if (status.integrityProtected) {
    throw new Error(
      `Gemini v${install.version} enforces Electron ASAR integrity validation in Gemini.exe; ` +
        'app.asar cannot be patched without triggering an ASAR Integrity Violation. Use UIA mode instead.',
    );
  }
  if (status.state === 'patched') return { changed: false, ...status };
  if (status.state === 'unknown') {
    throw new Error(
      `Unsupported Gemini build ${install.version}: the debug-switch guard signature was not found in app.asar. ` +
        'Update gemini-app-driver for this version.',
    );
  }

  const buf = readAsar(install.asarPath);
  GUARD_PATTERN.lastIndex = 0;
  const matches = [...buf.toString('latin1').matchAll(GUARD_PATTERN)];
  if (matches.length === 0) throw new Error('Guard signature disappeared while patching.');
  if (matches.length > 1) throw new Error('Guard signature is not unique; refusing to patch.');

  const { index, 0: signature } = matches[0];
  const replacement = `!1${' '.repeat(signature.length - 2)}`;

  const backupPath = `${install.asarPath}.driver-backup`;
  if (!fs.existsSync(backupPath)) {
    fs.copyFileSync(install.asarPath, backupPath);
  }

  const patched = Buffer.from(buf);
  patched.write(replacement, index, 'latin1');
  const tmp = `${install.asarPath}.driver-tmp`;
  try {
    fs.writeFileSync(tmp, patched);
    fs.renameSync(tmp, install.asarPath);
  } catch (error) {
    fs.rmSync(tmp, { force: true });
    throw new Error(
      `Could not patch app.asar (${error.message}). Close Gemini completely and retry.`,
    );
  }

  return { changed: true, state: 'patched', offset: index, backupPath, ...install };
}

export function restoreGuard(install = resolveInstall()) {
  const backupPath = `${install.asarPath}.driver-backup`;
  if (!fs.existsSync(backupPath)) {
    return { changed: false, state: guardStatus(install).state, ...install };
  }
  const tmp = `${install.asarPath}.driver-tmp`;
  try {
    fs.copyFileSync(backupPath, tmp);
    fs.renameSync(tmp, install.asarPath);
  } catch (error) {
    fs.rmSync(tmp, { force: true });
    throw new Error(
      `Could not restore app.asar (${error.message}). Close Gemini completely and retry.`,
    );
  }
  fs.rmSync(backupPath, { force: true });
  return { changed: true, state: 'unpatched', ...install };
}
