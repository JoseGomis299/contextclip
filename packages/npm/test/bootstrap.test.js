'use strict';

const assert = require('node:assert/strict');
const fs = require('node:fs');
const os = require('node:os');
const path = require('node:path');
const test = require('node:test');
const { parseChecksum, releaseBase, resolveInstaller, runCli, sha256 } = require('../lib/bootstrap');

const executable = Buffer.from('fixture executable bytes');
const digest = sha256(executable);

function releaseMock() {
  const requests = [];
  const fetchImpl = async (url) => {
    requests.push(url);
    if (url.endsWith('.sha256')) return new Response(`${digest}  video-prompting-installer.exe\n`, { status: 200 });
    if (url.endsWith('video-prompting-installer.exe')) return new Response(executable, { status: 200 });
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
  assert.equal(parseChecksum(`${digest}  video-prompting-installer.exe\n`), digest);
  assert.throws(() => parseChecksum('not-a-digest  file'), /malformed/);
  assert.throws(() => parseChecksum(''), /malformed/);
});

test('release endpoints require HTTPS and allow loopback HTTP for fixtures', () => {
  assert.equal(releaseBase({}), 'https://github.com/JoseGomis299/video-prompting/releases/latest/download');
  assert.equal(releaseBase({ VIDEO_PROMPTING_RELEASE_BASE_URL: 'http://127.0.0.1:8080/' }), 'http://127.0.0.1:8080');
  assert.throws(() => releaseBase({ VIDEO_PROMPTING_RELEASE_BASE_URL: 'http://example.com/' }), /HTTPS/);
  assert.throws(() => releaseBase({ VIDEO_PROMPTING_RELEASE_BASE_URL: 'file:///tmp/release' }), /HTTPS/);
});

test('downloads, verifies and reuses a content-addressed installer', async (t) => {
  const cacheDir = temporaryCache(t);
  const { requests, fetchImpl } = releaseMock();
  const fixture = { fetchImpl, cacheDir, env: {} };
  const first = await resolveInstaller(fixture);
  assert.equal(path.basename(first), `video-prompting-installer-${digest}.exe`);
  assert.deepEqual(fs.readFileSync(first), executable);
  assert.equal(requests.length, 2);
  assert.equal(await resolveInstaller(fixture), first);
  assert.equal(requests.length, 3, 'cached bytes skip the executable download but refresh latest checksum');
  assert.match(requests[2], /\.sha256$/);
  assert.deepEqual(fs.readdirSync(cacheDir), [`video-prompting-installer-${digest}.exe`]);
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
  const cached = path.join(cacheDir, `video-prompting-installer-${digest}.exe`);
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

test('reports spawn errors and non-Windows platforms', async (t) => {
  const cacheDir = temporaryCache(t);
  const { fetchImpl } = releaseMock();
  await assert.rejects(runCli([], { env: {}, cacheDir, fetchImpl, platform: 'darwin', spawn: () => assert.fail() }), /requires Windows 11/);
  await assert.rejects(runCli([], { env: {}, cacheDir, fetchImpl, platform: 'win32', spawn: () => ({ error: new Error('spawn denied') }) }), /spawn denied/);
});
