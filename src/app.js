import { execFile, spawn } from 'node:child_process';
import { promisify } from 'node:util';
import { GeminiApp } from './gemini.js';
import { applyGuard, guardStatus, restoreGuard } from './guard.js';
import { resolveInstall } from './paths.js';
import { UiaClient } from './uia-client.js';
import { UiaGeminiApp } from './uia-gemini.js';

const execFileAsync = promisify(execFile);

export const DEFAULT_PORT = Number(process.env.GEMINI_DRIVER_PORT || 9333);
const CDP_HOST = '127.0.0.1';

export function cdpUrl(port, pathname = '/json/version') {
  return `http://${CDP_HOST}:${port}${pathname}`;
}

export async function fetchJson(url, timeoutMs = 1500) {
  const response = await fetch(url, { signal: AbortSignal.timeout(timeoutMs) });
  if (!response.ok) throw new Error(`HTTP ${response.status} for ${url}`);
  return response.json();
}

export async function listTargets(port) {
  return fetchJson(cdpUrl(port, '/json/list'), 3000);
}

export async function findGeminiTarget(port) {
  const targets = await listTargets(port);
  return targets.find((target) => target.type === 'page' && target.url.startsWith('https://gemini.google.com')) || null;
}

export function classifyTargets(targets) {
  const pages = (targets || []).filter((target) => target.type === 'page');
  return {
    pages,
    gemini: pages.find((target) => target.url.startsWith('https://gemini.google.com')) || null,
    signIn: pages.find((target) => /\/sign_in\//.test(target.url)) || null,
    accounts: pages.find((target) => target.url.startsWith('https://accounts.google.com')) || null,
    appPage: pages.find((target) => target.url.startsWith('app://bundle')) || null,
  };
}

export function authFromTargets(classified) {
  if (classified.gemini) return 'signed-in';
  if (classified.signIn || classified.accounts) return 'sign-in-required';
  return 'unknown';
}

export async function getAuthState(port) {
  let classified;
  try {
    classified = classifyTargets(await listTargets(port));
  } catch {
    return { state: 'unreachable', url: null, targets: [] };
  }
  return {
    state: authFromTargets(classified),
    url: classified.gemini?.url || classified.signIn?.url || classified.accounts?.url || null,
    targets: classified.pages.map((target) => target.url),
  };
}

export async function isCdpAlive(port) {
  try {
    const version = await fetchJson(cdpUrl(port), 1500);
    if (!version?.webSocketDebuggerUrl) return false;
    const classified = classifyTargets(await listTargets(port));
    return Boolean(classified.gemini || classified.signIn || classified.accounts || classified.appPage);
  } catch {
    return false;
  }
}

export function resolveTransport(install = resolveInstall(), guard = guardStatus(install)) {
  const forced = (process.env.GEMINI_DRIVER_MODE || 'auto').trim().toLowerCase();
  if (forced === 'cdp' || forced === 'uia') return forced;
  return guard.integrityProtected ? 'uia' : 'cdp';
}

export function createDriver({ transport = 'cdp', port = DEFAULT_PORT, log = () => {} } = {}) {
  return transport === 'uia' ? new UiaGeminiApp({ log }) : new GeminiApp({ port, log });
}

export async function isUiaAlive() {
  const client = new UiaClient();
  try {
    const probe = await client.call('probe', {}, { timeoutMs: 8000 });
    if (!probe?.found) return false;
    const docs = probe.docs || [];
    return docs.some((doc) => /^https:\/\/(gemini|accounts)\.google\.com|\/sign_in\//i.test(doc.url || ''));
  } catch {
    return false;
  } finally {
    client.close();
  }
}

async function getUiaAuthState() {
  const client = new UiaClient();
  try {
    const snap = await client.call('snapshot', {}, { timeoutMs: 10000 });
    return { state: snap.authState || 'unknown', url: snap.url || null };
  } catch {
    return { state: 'unreachable', url: null };
  } finally {
    client.close();
  }
}

async function portOwner(port) {
  try {
    const version = await fetchJson(cdpUrl(port), 1000);
    return version?.Browser || 'another debugger';
  } catch {
    return null;
  }
}

async function assertPortAvailable(port) {
  const owner = await portOwner(port);
  if (!owner) return;
  throw new Error(
    `Port ${port} is already in use by ${owner}. Set GEMINI_DRIVER_PORT to a free port and retry.`,
  );
}

export async function isRunning() {
  try {
    const { stdout } = await execFileAsync('tasklist', ['/FI', 'IMAGENAME eq Gemini.exe', '/FO', 'CSV', '/NH'], {
      windowsHide: true,
    });
    return stdout.toLowerCase().includes('gemini.exe');
  } catch {
    return false;
  }
}

async function taskkill(args) {
  try {
    await execFileAsync('taskkill', args, { windowsHide: true });
  } catch {
    // Already gone or not permitted; the running check below decides.
  }
}

export async function quitApp({ timeoutMs = 15000 } = {}) {
  if (!(await isRunning())) return { stopped: true, forced: false };

  await taskkill(['/IM', 'Gemini.exe', '/T']);
  const started = Date.now();
  while (Date.now() - started < 4000) {
    if (!(await isRunning())) return { stopped: true, forced: false };
    await sleep(250);
  }

  await taskkill(['/IM', 'Gemini.exe', '/T', '/F']);
  const forceStart = Date.now();
  while (Date.now() - forceStart < timeoutMs) {
    if (!(await isRunning())) return { stopped: true, forced: true };
    await sleep(200);
  }
  throw new Error('Gemini did not exit. Close it manually and retry.');
}

export function launch(port = DEFAULT_PORT, install = resolveInstall()) {
  const child = spawn(install.launcherExe, [`--remote-debugging-port=${port}`], {
    cwd: install.root,
    detached: true,
    stdio: 'ignore',
    windowsHide: false,
  });
  child.unref();
  return child.pid;
}

export function launchUia(install = resolveInstall()) {
  const child = spawn(install.launcherExe, ['--force-renderer-accessibility'], {
    cwd: install.root,
    detached: true,
    stdio: 'ignore',
    windowsHide: false,
  });
  child.unref();
  return child.pid;
}

export async function waitForCdp(port, { timeoutMs = 45000 } = {}) {
  const started = Date.now();
  let lastError = null;
  while (Date.now() - started < timeoutMs) {
    try {
      const version = await fetchJson(cdpUrl(port), 1500);
      if (version?.webSocketDebuggerUrl) {
        const classified = classifyTargets(await listTargets(port));
        if (classified.gemini || classified.signIn || classified.accounts) {
          return {
            version,
            target: classified.gemini || classified.signIn || classified.accounts,
            auth: authFromTargets(classified),
          };
        }
        lastError = new Error('Gemini window is still loading.');
      }
    } catch (error) {
      lastError = error;
    }
    await sleep(400);
  }
  throw new Error(
    `Timed out waiting for Gemini's DevTools endpoint on port ${port}. ${lastError ? lastError.message : ''} ` +
      'If Gemini is asking you to sign in, sign in once in the app window, then run "login" (or retry).',
  );
}

export async function waitForUia({ timeoutMs = 45000 } = {}) {
  const client = new UiaClient();
  const started = Date.now();
  let lastError = null;
  try {
    while (Date.now() - started < timeoutMs) {
      try {
        const snap = await client.call('snapshot', {}, { timeoutMs: 8000 });
        if (snap.authState === 'signed-in' || snap.authState === 'sign-in-required') {
          return { auth: snap.authState, url: snap.url || null };
        }
        lastError = new Error('Gemini window is still loading.');
      } catch (error) {
        lastError = error;
      }
      await sleep(500);
    }
  } finally {
    client.close();
  }
  throw new Error(
    `Timed out waiting for Gemini UI Automation to become ready. ${lastError ? lastError.message : ''} ` +
      'If Gemini is asking you to sign in, sign in once in the app window, then run "login" (or retry).',
  );
}

async function ensureCleanAsarForIntegrity(install, guard, log) {
  if (!guard.integrityProtected || guard.state !== 'patched') return;
  if (await isRunning()) await quitApp();
  const restored = restoreGuard(install);
  if (restored.changed) {
    log(`restored clean app.asar for integrity-protected v${install.version}`);
  }
}

export async function ensureDriver({ port = DEFAULT_PORT, restart = true, log = () => {} } = {}) {
  const install = resolveInstall();
  const guard = guardStatus(install);
  const transport = resolveTransport(install, guard);

  if (transport !== 'uia' && (await isCdpAlive(port))) {
    const auth = await getAuthState(port);
    return { transport: 'cdp', port, restarted: false, install, guard, auth: auth.state, url: auth.url };
  }

  if (transport === 'uia') {
    await ensureCleanAsarForIntegrity(install, guard, log);
    const liveAuth = await getUiaAuthState();
    if (liveAuth.state === 'signed-in' || liveAuth.state === 'sign-in-required') {
      return {
        transport: 'uia',
        port,
        restarted: false,
        install,
        guard: guardStatus(install),
        auth: liveAuth.state,
        url: liveAuth.url,
      };
    }

    if (!restart) {
      throw new Error('Gemini desktop window is not ready for UIA. Run "setup" to start Gemini.');
    }

    if (await isRunning()) {
      log('surfacing Gemini window for UI Automation');
      launchUia(install);
      try {
        const ready = await waitForUia({ timeoutMs: 8000 });
        return {
          transport: 'uia',
          port,
          restarted: false,
          install,
          guard: guardStatus(install),
          auth: ready.auth,
          url: ready.url,
        };
      } catch {
        log('restarting Gemini with UI Automation enabled');
        await quitApp();
      }
    } else {
      log('starting Gemini with UI Automation enabled');
    }

    launchUia(install);
    const ready = await waitForUia();
    return {
      transport: 'uia',
      port,
      restarted: true,
      install,
      guard: guardStatus(install),
      auth: ready.auth,
      url: ready.url,
    };
  }

  if (guard.integrityProtected) {
    applyGuard(install);
  }

  if (!restart) {
    throw new Error('Gemini is not exposing a DevTools endpoint. Run "setup" to restart it in debug mode.');
  }

  await assertPortAvailable(port);

  const wasRunning = await isRunning();
  if (wasRunning) {
    log('restarting Gemini with remote debugging enabled');
    await quitApp();
  } else {
    log('starting Gemini with remote debugging enabled');
  }

  // The archive can only be replaced while the app is not holding it open.
  const applied = applyGuard(install);
  if (applied.changed) log(`patched app.asar for v${install.version}`);

  launch(port, install);
  const ready = await waitForCdp(port);
  return {
    transport: 'cdp',
    port,
    restarted: true,
    install,
    guard: guardStatus(install),
    auth: ready.auth,
    url: ready.target?.url || null,
  };
}

export const ensureCdp = ensureDriver;

export async function setup({ port = DEFAULT_PORT, log = () => {} } = {}) {
  const install = resolveInstall();
  const guard = guardStatus(install);
  const transport = resolveTransport(install, guard);

  if (transport === 'uia') {
    await ensureCleanAsarForIntegrity(install, guard, log);
    const liveAuth = await getUiaAuthState();
    if (liveAuth.state === 'signed-in' || liveAuth.state === 'sign-in-required') {
      return {
        transport: 'uia',
        port,
        install,
        guard: guardStatus(install),
        auth: liveAuth.state,
        url: liveAuth.url,
      };
    }
    if (await isRunning()) {
      await quitApp();
    }
    launchUia(install);
    const ready = await waitForUia();
    return {
      transport: 'uia',
      port,
      install,
      guard: guardStatus(install),
      auth: ready.auth,
      url: ready.url,
    };
  }

  if (guard.integrityProtected || guard.state === 'unknown') {
    applyGuard(install);
  }
  if (!(await isCdpAlive(port))) await assertPortAvailable(port);
  await quitApp();
  const applied = applyGuard(install);
  launch(port, install);
  const ready = await waitForCdp(port);
  return { transport: 'cdp', port, install, guard: applied, auth: ready.auth, url: ready.target?.url || null };
}

export async function restore({ port = DEFAULT_PORT, restart = true, log = () => {} } = {}) {
  const install = resolveInstall();
  await quitApp();
  const result = restoreGuard(install);
  if (restart) {
    spawn(install.launcherExe, [], { cwd: install.root, detached: true, stdio: 'ignore' }).unref();
    log(result.changed ? 'restored original app.asar and restarted Gemini normally' : 'restarted Gemini normally');
  }
  return { ...result, port };
}

export function sleep(ms) {
  return new Promise((resolve) => setTimeout(resolve, ms));
}
