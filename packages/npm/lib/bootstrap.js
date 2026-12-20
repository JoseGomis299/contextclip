'use strict';

const { createHash } = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const DEFAULT_BASE = 'https://github.com/JoseGomis299/video-prompting/releases/latest/download';
const MAX_BYTES = 64 * 1024 * 1024;
const DIGEST = /^[a-f0-9]{64}$/i;

function releaseBase(env = process.env) {
  const value = env.VIDEO_PROMPTING_RELEASE_BASE_URL || DEFAULT_BASE;
  const url = new URL(value);
  if (url.protocol !== 'https:' && !(url.protocol === 'http:' && url.hostname === '127.0.0.1')) {
    throw new Error('Release base URL must use HTTPS');
  }
  return value.replace(/\/+$/, '');
}

function cacheDirectory(env = process.env) {
  return env.VIDEO_PROMPTING_CACHE_DIR || path.join(
    env.LOCALAPPDATA || path.join(os.homedir(), 'AppData', 'Local'),
    'video-prompting', 'npm-cache',
  );
}

function decode(bytes, label) {
  if (bytes.length > 1024 * 1024) throw new Error(`${label} is too large`);
  return new TextDecoder().decode(bytes);
}

function parseChecksum(text) {
  const digest = text.trim().split(/\s+/)[0]?.toLowerCase();
  if (!digest || !DIGEST.test(digest)) throw new Error('Published installer SHA-256 is malformed');
  return digest;
}

async function fetchBytes(url, fetchImpl) {
  const response = await fetchImpl(url, { redirect: 'follow' });
  if (!response.ok) throw new Error(`Download failed for ${url} (HTTP ${response.status})`);
  const length = Number(response.headers.get('content-length') || 0);
  if (length > MAX_BYTES) throw new Error(`Download exceeds ${MAX_BYTES} bytes`);
  const bytes = new Uint8Array(await response.arrayBuffer());
  if (!bytes.length || bytes.length > MAX_BYTES) throw new Error('Download is empty or too large');
  return bytes;
}

function sha256(bytes) {
  return createHash('sha256').update(bytes).digest('hex');
}

function matches(file, digest) {
  try {
    const stat = fs.statSync(file);
    if (!stat.isFile() || stat.size > MAX_BYTES) return false;
    return createHash('sha256').update(fs.readFileSync(file)).digest('hex') === digest;
  } catch {
    return false;
  }
}

/** Resolve one verified installer from the latest release into a content-addressed cache. */
async function resolveInstaller(options = {}) {
  const env = options.env || process.env;
  const fetchImpl = options.fetchImpl || fetch;
  const base = releaseBase(env);
  const directory = options.cacheDir || cacheDirectory(env);
  const checksumUrl = `${base}/video-prompting-installer.exe.sha256`;
  const digest = parseChecksum(decode(await fetchBytes(checksumUrl, fetchImpl), 'Checksum file'));
  const executable = path.join(directory, `video-prompting-installer-${digest}.exe`);
  if (matches(executable, digest)) return executable;

  const bytes = await fetchBytes(`${base}/video-prompting-installer.exe`, fetchImpl);
  if (sha256(bytes) !== digest) throw new Error('Installer SHA-256 mismatch; it was not executed');

  fs.mkdirSync(directory, { recursive: true });
  const temporary = path.join(directory, `.download-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}.tmp`);
  try {
    fs.writeFileSync(temporary, bytes, { flag: 'wx', mode: 0o700 });
    try {
      fs.linkSync(temporary, executable);
    } catch (error) {
      if (error.code !== 'EEXIST') throw error;
      if (!matches(executable, digest)) {
        fs.rmSync(executable, { force: true });
        fs.renameSync(temporary, executable);
      }
    }
  } finally {
    try { fs.rmSync(temporary, { force: true }); } catch { /* best effort cleanup */ }
  }
  if (!matches(executable, digest)) throw new Error('Cached installer verification failed');
  return executable;
}

async function runCli(argv, options = {}) {
  const platform = options.platform || process.platform;
  if (platform !== 'win32') {
    throw new Error('Video Prompting requires Windows 11');
  }
  const executable = await resolveInstaller(options);
  const spawn = options.spawn || spawnSync;
  const result = spawn(executable, argv, { stdio: 'inherit', windowsHide: false });
  if (result.error) throw result.error;
  if (result.signal) throw new Error(`Installer terminated by ${result.signal}`);
  return typeof result.status === 'number' ? result.status : 1;
}

module.exports = { DEFAULT_BASE, MAX_BYTES, cacheDirectory, parseChecksum, releaseBase, resolveInstaller, runCli, sha256 };
