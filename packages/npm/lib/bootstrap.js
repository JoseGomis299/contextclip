'use strict';

const { createHash } = require('node:crypto');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const { spawnSync } = require('node:child_process');

const DEFAULT_BASE = 'https://github.com/JoseGomis299/contextclip/releases/latest/download';
const MAX_BYTES = 64 * 1024 * 1024;
const DIGEST = /^[a-f0-9]{64}$/i;

function releaseBase(env = process.env) {
  const value = env.CONTEXTCLIP_RELEASE_BASE_URL || DEFAULT_BASE;
  const url = new URL(value);
  if (url.protocol !== 'https:' && !(url.protocol === 'http:' && url.hostname === '127.0.0.1')) {
    throw new Error('Release base URL must use HTTPS');
  }
  return value.replace(/\/+$/, '');
}

function supportedPlatform(platform) {
  return platform === 'win32' || platform === 'linux';
}

function rejection(platform, arch) {
  if (!supportedPlatform(platform) || (platform === 'linux' && arch !== 'x64')) {
    throw new Error('ContextClip requires Windows 11 or Linux x64');
  }
}

function cacheDirectory(env = process.env, platform = process.platform) {
  if (env.CONTEXTCLIP_CACHE_DIR) return env.CONTEXTCLIP_CACHE_DIR;
  if (platform === 'linux') {
    const xdg = env.XDG_CACHE_HOME;
    const base = xdg && path.isAbsolute(xdg) ? xdg : path.join(env.HOME || os.homedir(), '.cache');
    return path.join(base, 'contextclip', 'npm-cache');
  }
  return path.join(
    env.LOCALAPPDATA || path.join(os.homedir(), 'AppData', 'Local'),
    'contextclip', 'npm-cache',
  );
}

function assetName(platform) {
  return platform === 'linux' ? 'contextclip-installer-linux-x64' : 'contextclip-installer.exe';
}

function cachedFilename(platform, digest) {
  return platform === 'linux' ? `contextclip-installer-linux-x64-${digest}` : `contextclip-installer-${digest}.exe`;
}

function ownedPrivate(file, metadata, platform, executable) {
  if (platform !== 'linux') return true;
  if (metadata.uid !== process.getuid()) return false;
  const mode = metadata.mode & 0o7777;
  return metadata.isFile() && (executable ? mode === 0o700 : (mode & 0o077) === 0);
}

function prepareCache(directory, platform) {
  fs.mkdirSync(directory, { recursive: true, mode: 0o700 });
  if (platform !== 'linux') return;
  const metadata = fs.lstatSync(directory);
  if (!metadata.isDirectory() || metadata.uid !== process.getuid()) {
    throw new Error('Installer cache must be an owned directory');
  }
  if ((metadata.mode & 0o077) !== 0) fs.chmodSync(directory, 0o700);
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

function matches(file, digest, platform, executable) {
  let descriptor;
  try {
    const stat = fs.lstatSync(file);
    if (!stat.isFile() || stat.size > MAX_BYTES || !ownedPrivate(file, stat, platform, executable)) return false;
    descriptor = fs.openSync(file, fs.constants.O_RDONLY | (fs.constants.O_NOFOLLOW || 0));
    const opened = fs.fstatSync(descriptor);
    if (!opened.isFile() || opened.ino !== stat.ino || opened.dev !== stat.dev
      || opened.size > MAX_BYTES || !ownedPrivate(file, opened, platform, executable)) return false;
    return createHash('sha256').update(fs.readFileSync(descriptor)).digest('hex') === digest;
  } catch {
    return false;
  } finally {
    if (descriptor !== undefined) fs.closeSync(descriptor);
  }
}

/** Resolve one verified installer from the latest release into a content-addressed cache. */
async function resolveInstaller(options = {}) {
  const env = options.env || process.env;
  const platform = options.platform || process.platform;
  const arch = options.arch || process.arch;
  rejection(platform, arch);
  const fetchImpl = options.fetchImpl || fetch;
  const base = releaseBase(env);
  const directory = options.cacheDir || cacheDirectory(env, platform);
  const asset = assetName(platform);
  const checksumUrl = `${base}/${asset}.sha256`;
  const digest = parseChecksum(decode(await fetchBytes(checksumUrl, fetchImpl), 'Checksum file'));
  const executable = path.join(directory, cachedFilename(platform, digest));
  if (matches(executable, digest, platform, true)) return executable;

  const bytes = await fetchBytes(`${base}/${asset}`, fetchImpl);
  if (sha256(bytes) !== digest) throw new Error('Installer SHA-256 mismatch; it was not executed');

  prepareCache(directory, platform);
  const temporary = path.join(directory, `.download-${process.pid}-${Date.now()}-${Math.random().toString(16).slice(2)}.tmp`);
  try {
    fs.writeFileSync(temporary, bytes, { flag: 'wx', mode: 0o700 });
    if (platform === 'linux') {
      if ((fs.lstatSync(temporary).mode & 0o7777) !== 0o700) fs.chmodSync(temporary, 0o700);
      fs.renameSync(temporary, executable);
    } else {
      try {
        fs.linkSync(temporary, executable);
      } catch (error) {
        if (error.code !== 'EEXIST') throw error;
        if (!matches(executable, digest, platform, true)) {
          fs.rmSync(executable, { force: true });
          fs.renameSync(temporary, executable);
        }
      }
    }
  } finally {
    try { fs.rmSync(temporary, { force: true }); } catch { /* best effort cleanup */ }
  }
  if (!matches(executable, digest, platform, true)) throw new Error('Cached installer verification failed');
  return executable;
}

async function runCli(argv, options = {}) {
  const platform = options.platform || process.platform;
  const arch = options.arch || process.arch;
  rejection(platform, arch);
  const executable = await resolveInstaller({ ...options, platform, arch });
  const spawn = options.spawn || spawnSync;
  const spawnOptions = platform === 'windows' || platform === 'win32'
    ? { stdio: 'inherit', windowsHide: false }
    : { stdio: 'inherit' };
  const result = spawn(executable, argv, spawnOptions);
  if (result.error) throw result.error;
  if (result.signal) throw new Error(`Installer terminated by ${result.signal}`);
  return typeof result.status === 'number' ? result.status : 1;
}

module.exports = { DEFAULT_BASE, MAX_BYTES, assetName, cacheDirectory, parseChecksum, releaseBase, resolveInstaller, runCli, sha256, supportedPlatform };
