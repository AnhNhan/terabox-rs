'use strict';

const { existsSync, readFileSync } = require('node:fs');
const { join } = require('node:path');

function isMusl() {
  if (process.platform !== 'linux') return false;
  // Node.js >= 12 exposes glibc version in process.report when linked against glibc.
  try {
    const report = process.report && process.report.getReport();
    if (report && report.header && report.header.glibcVersionRuntime) {
      return false;
    }
  } catch {
    // Fall through to filesystem probe.
  }
  if (
    existsSync('/lib/ld-musl-x86_64.so.1') ||
    existsSync('/lib/ld-musl-aarch64.so.1')
  ) {
    return true;
  }
  try {
    const ldd = readFileSync('/usr/bin/ldd', 'utf8');
    if (ldd.includes('musl')) return true;
  } catch {
    // Ignore when /usr/bin/ldd is absent.
  }
  return false;
}

function platformKey() {
  const { platform, arch } = process;
  if (platform === 'linux') {
    const libc = isMusl() ? 'musl' : 'gnu';
    if (arch === 'x64' || arch === 'arm64') {
      return `linux-${arch}-${libc}`;
    }
  } else if (platform === 'win32' && arch === 'x64') {
    return 'win32-x64-msvc';
  }
  throw new Error(
    `Unsupported platform for @han-media-space/terabox-node: ${platform}/${arch}`
  );
}

function loadNativeBinding() {
  const key = platformKey();
  const binaryName = `terabox-node.${key}.node`;
  const pkgName = `@han-media-space/terabox-node-${key}`;
  const candidates = [
    process.env.TERABOX_NODE_BINARY,
    join(__dirname, binaryName),
    join(__dirname, '..', '..', 'target', 'release', 'libterabox_node.so'),
    join(__dirname, '..', '..', 'target', 'debug', 'libterabox_node.so'),
    join(__dirname, '..', '..', 'target', 'release', 'terabox_node.dll'),
    join(__dirname, '..', '..', 'target', 'debug', 'terabox_node.dll'),
  ].filter(Boolean);

  let lastErr = null;
  for (const candidate of candidates) {
    if (existsSync(candidate)) {
      try {
        if (candidate.endsWith('.node')) {
          return require(candidate);
        }
        const mod = { exports: {} };
        process.dlopen(mod, candidate);
        return mod.exports;
      } catch (e) {
        lastErr = e;
      }
    }
  }

  try {
    return require(pkgName);
  } catch (e) {
    lastErr = e;
  }

  throw new Error(
    `Failed to load native binding for @han-media-space/terabox-node (${pkgName} / ${binaryName}).` +
      (lastErr ? ` Cause: ${lastErr.message}` : '')
  );
}

const native = loadNativeBinding();
const { NativeClient, CancelToken } = native;

const ERR_PREFIX = 'TERABOX_ERROR::';

class TeraBoxError extends Error {
  constructor(code, message) {
    super(message);
    this.name = 'TeraBoxError';
    this.code = code;
  }
}

function wrapError(err) {
  if (err && typeof err.message === 'string' && err.message.startsWith(ERR_PREFIX)) {
    const rest = err.message.slice(ERR_PREFIX.length);
    const sep = rest.indexOf('::');
    if (sep !== -1) {
      return new TeraBoxError(rest.slice(0, sep), rest.slice(sep + 2));
    }
  }
  return err;
}

async function runAsync(promise) {
  try {
    return await promise;
  } catch (err) {
    throw wrapError(err);
  }
}

function runSync(fn) {
  try {
    return fn();
  } catch (err) {
    throw wrapError(err);
  }
}

function normalizeIds(ids) {
  return ids.map((id) => String(id));
}

function bridgeCancel(options) {
  if (!options) return { token: undefined, cleanup: () => {} };
  if (options.cancelToken) {
    return { token: options.cancelToken, cleanup: () => {} };
  }
  if (options.signal) {
    const signal = options.signal;
    const token = new CancelToken();
    if (signal.aborted) {
      token.cancel();
      return { token, cleanup: () => {} };
    }
    const onAbort = () => token.cancel();
    signal.addEventListener('abort', onAbort, { once: true });
    return {
      token,
      cleanup: () => signal.removeEventListener('abort', onAbort),
    };
  }
  return { token: undefined, cleanup: () => {} };
}

class TeraBoxClient {
  constructor(inner) {
    this._inner = inner;
  }

  static async create(options) {
    const inner = await runAsync(NativeClient.create(options));
    return new TeraBoxClient(inner);
  }

  authLogin(email, password, options) {
    return runAsync(this._inner.authLogin(email, password, options));
  }

  authResumeCode(code, options) {
    return runAsync(this._inner.authResumeCode(code, options));
  }

  authCaptcha(password, answer, options) {
    return runAsync(this._inner.authCaptcha(password, answer, options));
  }

  authPending(options) {
    return runAsync(this._inner.authPending(options));
  }

  authStatus(options) {
    return runAsync(this._inner.authStatus(options));
  }

  authList() {
    return runSync(() => this._inner.authList());
  }

  authSwitch(name) {
    return runSync(() => this._inner.authSwitch(name));
  }

  authLogout(options) {
    return runSync(() => this._inner.authLogout(options));
  }

  ls(path, options) {
    return runAsync(this._inner.ls(path, options));
  }

  search(key, options) {
    return runAsync(this._inner.search(key, options));
  }

  link(link, options) {
    return runAsync(this._inner.link(link, options));
  }

  async get(source, options) {
    const opts = options ? { ...options } : undefined;
    const onProgress = opts ? opts.onProgress : undefined;
    const { token, cleanup } = bridgeCancel(opts);
    if (opts) {
      delete opts.onProgress;
      delete opts.signal;
      delete opts.cancelToken;
    }
    try {
      return await runAsync(this._inner.get(source, opts, onProgress, token));
    } finally {
      cleanup();
    }
  }

  async put(sources, to, options) {
    const list = Array.isArray(sources) ? sources : [sources];
    const opts = options ? { ...options } : undefined;
    const onProgress = opts ? opts.onProgress : undefined;
    const { token, cleanup } = bridgeCancel(opts);
    if (opts) {
      delete opts.onProgress;
      delete opts.signal;
      delete opts.cancelToken;
    }
    try {
      return await runAsync(this._inner.put(list, to, opts, onProgress, token));
    } finally {
      cleanup();
    }
  }

  mkdir(path, options) {
    return runAsync(this._inner.mkdir(path, options));
  }

  rename(path, newname, options) {
    return runAsync(this._inner.rename(path, newname, options));
  }

  mv(paths, dest, options) {
    const list = Array.isArray(paths) ? paths : [paths];
    return runAsync(this._inner.mv(list, dest, options));
  }

  cp(paths, dest, options) {
    const list = Array.isArray(paths) ? paths : [paths];
    return runAsync(this._inner.cp(list, dest, options));
  }

  del(paths, options) {
    const list = Array.isArray(paths) ? paths : [paths];
    return runAsync(this._inner.del(list, options));
  }

  shareCreate(paths, options) {
    const list = Array.isArray(paths) ? paths : [paths];
    return runAsync(this._inner.shareCreate(list, options));
  }

  async shareSave(link, to, options) {
    const opts = options ? { ...options } : undefined;
    const { token, cleanup } = bridgeCancel(opts);
    if (opts) {
      delete opts.signal;
      delete opts.cancelToken;
    }
    try {
      return await runAsync(this._inner.shareSave(link, to, opts, token));
    } finally {
      cleanup();
    }
  }

  shareList(options) {
    return runAsync(this._inner.shareList(options));
  }

  shareCancel(shareIds, options) {
    return runAsync(this._inner.shareCancel(normalizeIds(shareIds), options));
  }

  trashList(options) {
    return runAsync(this._inner.trashList(options));
  }

  trashRestore(fsIds, options) {
    return runAsync(this._inner.trashRestore(normalizeIds(fsIds), options));
  }

  trashDelete(fsIds, options) {
    return runAsync(this._inner.trashDelete(normalizeIds(fsIds), options));
  }

  trashClear(options) {
    return runAsync(this._inner.trashClear(options));
  }

  async du(path, options) {
    const opts = options ? { ...options } : undefined;
    const { token, cleanup } = bridgeCancel(opts);
    if (opts) {
      delete opts.signal;
      delete opts.cancelToken;
    }
    try {
      return await runAsync(this._inner.du(path, opts, token));
    } finally {
      cleanup();
    }
  }

  async dupes(path, options) {
    const opts = options ? { ...options } : undefined;
    const { token, cleanup } = bridgeCancel(opts);
    if (opts) {
      delete opts.signal;
      delete opts.cancelToken;
    }
    try {
      return await runAsync(this._inner.dupes(path, opts, token));
    } finally {
      cleanup();
    }
  }

  transfersList() {
    return runSync(() => this._inner.transfersList());
  }

  transfersClean(olderThanSecs, options) {
    return runSync(() => this._inner.transfersClean(olderThanSecs, options));
  }

  cacheClear(options) {
    return runSync(() => this._inner.cacheClear(options));
  }
}

module.exports = {
  TeraBoxClient,
  TeraBoxError,
  CancelToken,
  isMusl,
  platformKey,
};
