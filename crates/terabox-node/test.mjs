import test from 'node:test';
import assert from 'node:assert/strict';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import {
  TeraBoxClient,
  TeraBoxError,
  CancelToken,
  platformKey,
} from './index.js';

function withSandbox(fn) {
  const dir = mkdtempSync(join(tmpdir(), 'terabox-node-test-'));
  return Promise.resolve()
    .then(() => fn(dir))
    .finally(() => rmSync(dir, { recursive: true, force: true }));
}

test('platformKey detects supported host platform', () => {
  const key = platformKey();
  assert.match(key, /^(linux-(x64|arm64)-(gnu|musl)|win32-x64-msvc)$/);
});

test('TeraBoxClient creates in isolated sandbox and lists empty profiles/transfers', async () => {
  await withSandbox(async (dir) => {
    const client = await TeraBoxClient.create({
      configDir: join(dir, 'config'),
      stateDir: join(dir, 'state'),
    });
    assert.deepEqual(client.authList(), []);
    assert.deepEqual(client.transfersList(), []);
  });
});

test('typed TeraBoxError carries .code matching TeraBoxError::kind()', async () => {
  await withSandbox(async (dir) => {
    const client = await TeraBoxClient.create({
      configDir: join(dir, 'config'),
      stateDir: join(dir, 'state'),
    });

    await assert.rejects(
      () => client.del('/'),
      (err) => {
        assert.ok(err instanceof TeraBoxError, `expected TeraBoxError, got ${err}`);
        assert.equal(err.code, 'DriveRoot');
        return true;
      }
    );

    await assert.rejects(
      () => client.cp('/', '/dest'),
      (err) => {
        assert.ok(err instanceof TeraBoxError);
        assert.equal(err.code, 'DriveRoot');
        return true;
      }
    );

    await assert.rejects(
      () => client.ls('/'),
      (err) => {
        assert.ok(err instanceof TeraBoxError);
        assert.equal(err.code, 'AuthRequired');
        return true;
      }
    );
  });
});

test('CancelToken tracks cancellation state', () => {
  const tok = new CancelToken();
  assert.equal(tok.isCancelled(), false);
  tok.cancel();
  assert.equal(tok.isCancelled(), true);
});

test('noKeyring creates an isolated client without touching process.env', async () => {
  await withSandbox(async (dir) => {
    const client = await TeraBoxClient.create({
      configDir: join(dir, 'config'),
      stateDir: join(dir, 'state'),
      noKeyring: true,
    });
    assert.deepEqual(client.authList(), []);
  });
});

test('authPending and authResumeCode reject with AuthRequired in empty sandbox', async () => {
  await withSandbox(async (dir) => {
    const client = await TeraBoxClient.create({
      configDir: join(dir, 'config'),
      stateDir: join(dir, 'state'),
    });
    assert.equal(typeof client.authLogin, 'function');
    assert.equal(typeof client.authCaptcha, 'function');

    await assert.rejects(
      () => client.authPending(),
      (err) => err instanceof TeraBoxError && err.code === 'AuthRequired'
    );
    await assert.rejects(
      () => client.authResumeCode('123456'),
      (err) => err instanceof TeraBoxError && err.code === 'AuthRequired'
    );
  });
});
