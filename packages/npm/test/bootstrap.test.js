'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { spawnSync } = require('node:child_process');
const { DEFAULT_BASE, cacheDirectory, parseChecksum, releaseBase, resolveInstaller, runCli, sha256 } = require('../lib/bootstrap');
const manifest = require('../package.json');

const executable = Buffer.from('fixture executable bytes');
const digest = sha256(executable);

function releaseMock(asset = 'contextclip-installer.exe', bytes = executable, checksum = sha256(bytes)) {
  const requests = [];
  const fetchImpl = async (url) => {
    requests.push(url);
    if (url === `${DEFAULT_BASE}/${asset}.sha256`) return new Response(`${checksum}  ${asset}\n`, { status: 200 });
    if (url === `${DEFAULT_BASE}/${asset}`) return new Response(bytes, { status: 200 });
    return new Response('not found', { status: 404 });
  };
  return { requests, fetchImpl };
}

function temporaryCache(t) {
  const directory = fs.mkdtempSync(path.join(os.tmpdir(), 'vp-npm-test-'));
  t.after(() => fs.rmSync(directory, { recursive: true, force: true }));
  return directory;
}

test('checksum files require one plausible SHA-256 digest', () => {
  assert.equal(parseChecksum(`${digest}  contextclip-installer.exe\n`), digest);
  assert.throws(() => parseChecksum('not-a-digest  file'), /malformed/);
  assert.throws(() => parseChecksum(''), /malformed/);
});

test('release endpoints require HTTPS and allow loopback HTTP for fixtures', () => {
  assert.equal(releaseBase({}), 'https://github.com/JoseGomis299/contextclip/releases/latest/download');
  assert.equal(releaseBase({ CONTEXTCLIP_RELEASE_BASE_URL: 'http://127.0.0.1:8080/' }), 'http://127.0.0.1:8080');
  assert.throws(() => releaseBase({ CONTEXTCLIP_RELEASE_BASE_URL: 'http://example.com/' }), /HTTPS/);
  assert.throws(() => releaseBase({ CONTEXTCLIP_RELEASE_BASE_URL: 'file:///tmp/release' }), /HTTPS/);
});

test('downloads, verifies and reuses a content-addressed installer', async (t) => {
  const cacheDir = temporaryCache(t);
  const { requests, fetchImpl } = releaseMock();
  const fixture = { fetchImpl, cacheDir, env: {}, platform: 'win32' };
  const first = await resolveInstaller(fixture);
  assert.equal(path.basename(first), `contextclip-installer-${digest}.exe`);
  assert.deepEqual(fs.readFileSync(first), executable);
  assert.equal(requests.length, 2);
  assert.equal(await resolveInstaller(fixture), first);
  assert.equal(requests.length, 3, 'cached bytes skip the executable download but refresh latest checksum');
  assert.match(requests[2], /\.sha256$/);
  assert.deepEqual(fs.readdirSync(cacheDir), [`contextclip-installer-${digest}.exe`]);
});

test('rejects a mismatched download without caching or spawning', async (t) => {
  const cacheDir = temporaryCache(t);
  const fetchImpl = async (url) => new Response(
    url.endsWith('.sha256') ? `${digest}  binary\n` : Buffer.from('tampered bytes'),
    { status: 200 },
  );
  let spawned = false;
  await assert.rejects(runCli([], { env: {}, cacheDir, fetchImpl, platform: 'win32', spawn: () => { spawned = true; return { status: 0 }; } }), /SHA-256 mismatch/);
  assert.equal(spawned, false);
  assert.deepEqual(fs.readdirSync(cacheDir), []);
});

test('repairs corrupted cached bytes and forwards arguments and exit status', async (t) => {
  const cacheDir = temporaryCache(t);
  const cached = path.join(cacheDir, `contextclip-installer-${digest}.exe`);
  fs.writeFileSync(cached, 'corrupt');
  const { requests, fetchImpl } = releaseMock();
  let invocation;
  const code = await runCli(['--check', '--dry-run'], {
    env: {}, cacheDir, fetchImpl, platform: 'win32',
    spawn(file, args, options) {
      invocation = { file, args, options };
      return { status: 7 };
    },
  });
  assert.equal(code, 7);
  assert.equal(requests.filter((url) => url.endsWith('.exe')).length, 1);
  assert.deepEqual(fs.readFileSync(cached), executable);
  assert.equal(invocation.file, cached);
  assert.deepEqual(invocation.args, ['--check', '--dry-run']);
  assert.deepEqual(invocation.options, { stdio: 'inherit', windowsHide: false });
});

test('reports spawn errors on Windows', async (t) => {
  const cacheDir = temporaryCache(t);
  const { fetchImpl } = releaseMock();
  await assert.rejects(runCli([], { env: {}, cacheDir, fetchImpl, platform: 'win32', spawn: () => ({ error: new Error('spawn denied') }) }), /spawn denied/);
});

test('npm metadata permits Windows and Linux', () => {
  assert.deepEqual(manifest.os, ['win32', 'linux']);
});

test('uses the platform cache home and preserves the explicit cache override', (t) => {
  const home = temporaryCache(t);
  const xdg = path.join(home, 'xdg');
  const localAppData = path.join(home, 'local');
  const override = path.join(home, 'override');
  const suffix = ['contextclip', 'npm-cache'];
  assert.equal(cacheDirectory({ HOME: home, LOCALAPPDATA: localAppData, XDG_CACHE_HOME: xdg }, 'win32'), path.join(localAppData, ...suffix));
  assert.equal(cacheDirectory({ HOME: home, XDG_CACHE_HOME: xdg }, 'linux'), path.join(xdg, ...suffix));
  assert.equal(cacheDirectory({ HOME: home }, 'linux'), path.join(home, '.cache', ...suffix));
  assert.equal(cacheDirectory({ HOME: home, XDG_CACHE_HOME: 'relative' }, 'linux'), path.join(home, '.cache', ...suffix));
  assert.equal(cacheDirectory({ HOME: home, XDG_CACHE_HOME: xdg, CONTEXTCLIP_CACHE_DIR: override }, 'linux'), override);
});

test('rejects unsupported OS and Linux architectures before download, caching or spawn', async (t) => {
  const cacheDir = temporaryCache(t);
  for (const [platform, arch] of [['darwin', 'x64'], ['linux', 'arm64']]) {
    const options = { env: {}, cacheDir, platform, arch, fetchImpl: () => assert.fail('downloaded'), spawn: () => assert.fail('spawned') };
    await assert.rejects(runCli([], options), { message: 'ContextClip requires Windows 11 or Linux x64' });
  }
  assert.deepEqual(fs.readdirSync(cacheDir), []);
});

const linuxAsset = 'contextclip-installer-linux-x64';
const linuxOnly = { skip: process.platform !== 'linux' };

test('Linux executes only the verified standalone installer, with forwarded arguments and exit status', linuxOnly, async (t) => {
  const bytes = Buffer.from('#!/bin/sh\nprintf "%s\\n" "$@"\nprintf "fixture stderr\\n" >&2\nexit 7\n');
  const { requests, fetchImpl } = releaseMock(linuxAsset, bytes);
  const home = temporaryCache(t);
  const xdg = path.join(home, 'xdg');
  const cache = path.join(xdg, 'contextclip', 'npm-cache');
  const filename = `${linuxAsset}-${sha256(bytes)}`;
  const args = ['--check', 'two words'];
  const options = {
    platform: 'linux', arch: 'x64', env: { HOME: home, XDG_CACHE_HOME: xdg }, fetchImpl,
    spawn(file, argv, spawnOptions) {
      assert.equal(file, path.join(cache, filename));
      assert.deepEqual(argv, args);
      assert.equal(spawnOptions.stdio, 'inherit');
      const result = spawnSync(file, argv, { encoding: 'utf8' });
      assert.equal(result.stdout, '--check\ntwo words\n');
      assert.equal(result.stderr, 'fixture stderr\n');
      return result;
    },
  };
  assert.equal(await runCli(args, options), 7);
  assert.equal(await runCli(args, options), 7);
  assert.deepEqual(requests, [`.sha256`, '', `.sha256`].map((suffix) => `${DEFAULT_BASE}/${linuxAsset}${suffix}`));
  assert.equal(fs.statSync(cache).mode & 0o777, 0o700);
  assert.equal(fs.statSync(path.join(cache, filename)).mode & 0o7777, 0o700);
  assert.deepEqual(fs.readdirSync(cache), [filename]);
});

test('Linux does not cache or spawn a mismatched installer', linuxOnly, async (t) => {
  const cacheDir = temporaryCache(t);
  const { requests, fetchImpl } = releaseMock(linuxAsset, Buffer.from('tampered'), digest);
  await assert.rejects(runCli([], { platform: 'linux', arch: 'x64', cacheDir, env: {}, fetchImpl, spawn: () => assert.fail('spawned') }), {
    message: 'Installer SHA-256 mismatch; it was not executed',
  });
  assert.deepEqual(requests, [`${DEFAULT_BASE}/${linuxAsset}.sha256`, `${DEFAULT_BASE}/${linuxAsset}`]);
  assert.deepEqual(fs.readdirSync(cacheDir), []);
});

test('Linux replaces an unsafe cached entry without following a symlink or changing its target', linuxOnly, async (t) => {
  const cacheDir = temporaryCache(t);
  const outsideCache = temporaryCache(t);
  const target = path.join(outsideCache, 'target');
  const filename = `${linuxAsset}-${digest}`;
  const cached = path.join(cacheDir, filename);
  fs.writeFileSync(target, executable);
  fs.chmodSync(target, 0o700);
  fs.symlinkSync(target, cached);
  const { requests, fetchImpl } = releaseMock(linuxAsset);
  const options = { platform: 'linux', arch: 'x64', cacheDir, env: {}, fetchImpl };
  assert.equal(await resolveInstaller(options), cached);
  assert.equal(fs.lstatSync(cached).isFile(), true);
  assert.equal(fs.statSync(cached).mode & 0o7777, 0o700);
  fs.chmodSync(cached, 0o666);
  assert.equal(await resolveInstaller(options), cached);
  assert.equal(fs.statSync(cached).mode & 0o7777, 0o700);
  assert.deepEqual(fs.readFileSync(target), executable);
  assert.equal(fs.statSync(target).mode & 0o7777, 0o700);
  assert.deepEqual(fs.readdirSync(cacheDir), [filename]);
  assert.equal(requests.filter((url) => url === `${DEFAULT_BASE}/${linuxAsset}`).length, 2);
});
