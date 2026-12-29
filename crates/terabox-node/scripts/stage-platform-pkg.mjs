#!/usr/bin/env node
// Stages a platform-specific npm package directory for @han-media-space/terabox-node-<platform>.
// Usage: node scripts/stage-platform-pkg.mjs <platform-key> <binary-path> <out-dir> <version>

import { copyFileSync, mkdirSync, writeFileSync } from 'node:fs';
import { join } from 'node:path';

const PLATFORMS = {
  'linux-x64-gnu': { os: ['linux'], cpu: ['x64'], libc: ['glibc'] },
  'linux-arm64-gnu': { os: ['linux'], cpu: ['arm64'], libc: ['glibc'] },
  'linux-x64-musl': { os: ['linux'], cpu: ['x64'], libc: ['musl'] },
  'linux-arm64-musl': { os: ['linux'], cpu: ['arm64'], libc: ['musl'] },
  'win32-x64-msvc': { os: ['win32'], cpu: ['x64'] },
};

const [key, binaryPath, outDir, version] = process.argv.slice(2);
if (!key || !binaryPath || !outDir || !version) {
  console.error(
    'Usage: stage-platform-pkg.mjs <platform-key> <binary-path> <out-dir> <version>'
  );
  process.exit(1);
}
const meta = PLATFORMS[key];
if (!meta) {
  console.error(`Unknown platform key: ${key}`);
  process.exit(1);
}

const nodeFilename = `terabox-node.${key}.node`;
mkdirSync(outDir, { recursive: true });
copyFileSync(binaryPath, join(outDir, nodeFilename));

const pkg = {
  name: `@han-media-space/terabox-node-${key}`,
  version,
  description: `Prebuilt native Node-API binary for @han-media-space/terabox-node (${key})`,
  main: nodeFilename,
  files: [nodeFilename],
  os: meta.os,
  cpu: meta.cpu,
  ...(meta.libc ? { libc: meta.libc } : {}),
  license: 'MIT OR Apache-2.0',
  repository: {
    type: 'git',
    url: 'https://git.nellman.net/han-media-space/terabox-rs.git',
    directory: 'crates/terabox-node',
  },
};

writeFileSync(join(outDir, 'package.json'), JSON.stringify(pkg, null, 2) + '\n');
console.log(`Staged ${pkg.name}@${version} -> ${outDir}/${nodeFilename}`);
