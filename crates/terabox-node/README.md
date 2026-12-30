# `@han-media-space/terabox-node`

Native Node.js (Node-API / `napi-rs`) bindings for `terabox-core` (from [terabox-rs](https://github.com/AnhNhan/terabox-rs)) — move files in and out of a TeraBox drive in-process, with zero Electron or OpenSSL dependencies.

## Supported Prebuilt Platforms

- Linux x64 glibc (`@han-media-space/terabox-node-linux-x64-gnu` — Debian 12+ / Ubuntu 22.04+ / NixOS)
- Linux arm64 glibc (`@han-media-space/terabox-node-linux-arm64-gnu` — Debian 12+ / Ubuntu 22.04+)
- Linux x64 musl (`@han-media-space/terabox-node-linux-x64-musl` — Alpine Linux)
- Linux arm64 musl (`@han-media-space/terabox-node-linux-arm64-musl` — Alpine Linux)
- Windows x64 (`@han-media-space/terabox-node-win32-x64-msvc`)

## Install (GitLab npm registry)

```bash
npm config set @han-media-space:registry https://git.nellman.net/api/v4/packages/npm/
npm install @han-media-space/terabox-node
```

## Usage

```js
const { TeraBoxClient, TeraBoxError } = require('@han-media-space/terabox-node');

const client = await TeraBoxClient.create({
  configDir: '/var/lib/terabox/config',
  stateDir: '/var/lib/terabox/state',
  noKeyring: true, // forces 0600 file store without mutating process.env
});

// Sign in programmatically with email + password
const login = await client.authLogin(email, password, { asName: 'backup' });
// login.status === 'authenticated' | 'needs_code' | 'needs_captcha'

// List a folder (uses the shared encrypted read cache when fresh)
const listing = await client.ls('/Media');

// Download with live progress + AbortSignal cancellation
const ac = new AbortController();
const report = await client.get('/Media/video.mp4', {
  to: './downloads',
  signal: ac.signal,
  onProgress: (ev) => console.log(ev.event, ev),
});

// Server-side copy / move (coreutils semantics, single or multi-source)
await client.cp(['/a.txt', '/b.txt'], '/Archive');
await client.mv('/Archive/a.txt', '/Archive/a-moved.txt');
```

Typed errors reject as `TeraBoxError` with `err.code` matching `terabox-core::error::TeraBoxError::kind()` (`AuthRequired`, `NoSuchPath`, `TargetExists`, `DriveRoot`, `RateLimited`, `ShareExpired`, etc.).

## Disclaimer

Unofficial client — not affiliated with, endorsed by, or sponsored by TeraBox or Flextech, and built against TeraBox's undocumented web API. Provided **"as is"**, without warranty of any kind — **use at your own risk**. The authors assume no responsibility for data loss, rate limits, account restrictions, or Terms of Service consequences. Keep independent backups of important files.
