import assert from 'node:assert/strict';
import { spawnSync } from 'node:child_process';
import fs from 'node:fs';
import net from 'node:net';
import os from 'node:os';
import path from 'node:path';
import { test } from 'node:test';
import {
  expandViewerIncludes,
  listenPath,
  normalizeWindowsPath,
  stripWindowsVerbatim,
  viewerPage,
  windowsPathKey,
  windowsPipeName,
} from './page.mjs';

test('strip_windows_verbatim_handles_drive_unc_and_device_paths', () => {
  assert.equal(stripWindowsVerbatim('\\\\?\\C:\\Users\\me\\ctl.sock'), 'C:\\Users\\me\\ctl.sock');
  assert.equal(stripWindowsVerbatim('\\\\?\\c:/Users/me/ctl.sock'), 'c:/Users/me/ctl.sock');
  assert.equal(stripWindowsVerbatim('\\\\?\\UNC\\Server\\Share\\dir\\ctl.sock'), '\\\\Server\\Share\\dir\\ctl.sock');
  assert.equal(stripWindowsVerbatim('\\\\?\\unc\\server\\share\\ctl.sock'), '\\\\server\\share\\ctl.sock');
  assert.equal(stripWindowsVerbatim('C:\\Users\\me\\ctl.sock'), 'C:\\Users\\me\\ctl.sock');

  // Raw volume/device/malformed verbatim prefixes stay untouched (mirrors `ictl_fs::strip_windows_verbatim`).
  for (const unchanged of [
    '\\\\?\\Volume{1234}\\foo',
    '\\\\?\\C:',
    '\\\\.\\pipe\\ictl-123',
    '\\\\?\\UNCLES\\share',
    '\\\\?\\你好',
  ]) {
    assert.equal(stripWindowsVerbatim(unchanged), unchanged, unchanged);
  }
});

test('windows_pipe_name_matches_rust_path_key_across_short_verbatim_unc_and_case', () => {
  const canon = candidate => {
    const lower = candidate.toLowerCase();
    if (lower === 'c:\\users\\runner~1\\appdata\\local\\temp' || lower === 'c:\\users\\runneradmin\\appdata\\local\\temp') {
      return '\\\\?\\C:\\Users\\runneradmin\\AppData\\Local\\Temp';
    }
    if (lower === 'c:\\users') return '\\\\?\\C:\\Users';
    if (lower === 'c:\\') return '\\\\?\\C:\\';
    if (lower === '\\\\server\\share\\dir') return '\\\\?\\UNC\\SERVER\\Share\\dir';
    return null;
  };

  // Exact byte-for-byte parity with Rust `ictl_fs::path_key` + `ictl_protocol::ipc::pipe_name`.
  const expectedNorm = 'C:\\Users\\runneradmin\\AppData\\Local\\Temp\\uncreated\\ctl.sock';
  const expectedKey = 'c:\\users\\runneradmin\\appdata\\local\\temp\\uncreated\\ctl.sock';
  const expectedPipe = '\\\\.\\pipe\\ictl-cea23daa75272642ba438096fd7993d4166341a6e019d69eb43849ccabf54aa6';

  for (const variant of [
    'C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\uncreated\\ctl.sock',
    '\\\\?\\C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\uncreated\\ctl.sock',
    '\\\\?\\C:\\Users\\runneradmin\\AppData\\Local\\Temp\\uncreated\\ctl.sock',
    'c:/users/runneradmin/appdata/local/temp/uncreated/sub/.././ctl.sock',
  ]) {
    assert.equal(normalizeWindowsPath(variant, canon), expectedNorm, variant);
  }

  for (const variant of [
    'C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\uncreated\\ctl.sock',
    '\\\\?\\C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\UNCREATED\\CTL.SOCK',
    'c:/users/runneradmin/AppData/Local/Temp/uncreated/ctl.sock',
    '\\\\?\\c:\\Users\\runneradmin\\AppData\\Local\\Temp\\uncreated\\a\\..\\ctl.sock',
  ]) {
    assert.equal(windowsPathKey(variant, canon), expectedKey, variant);
    assert.equal(windowsPipeName(variant, { canonicalize: canon }), expectedPipe, variant);
    assert.equal(
      listenPath(variant, { platform: 'win32', createMarker: false, canonicalize: canon }),
      expectedPipe,
      `listenPath(win32) ${variant}`,
    );
  }

  // Relative path resolved against a short-path CWD produces the exact same pipe name.
  const relPipe = windowsPipeName('uncreated\\ctl.sock', {
    resolve: p => path.win32.resolve('C:\\Users\\RUNNER~1\\AppData\\Local\\Temp', p),
    canonicalize: canon,
  });
  assert.equal(relPipe, expectedPipe);

  // Trailing separators are trimmed except on a drive root (`C:\`).
  assert.equal(normalizeWindowsPath('C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\', canon), 'C:\\Users\\runneradmin\\AppData\\Local\\Temp');
  assert.equal(normalizeWindowsPath('C:\\Users\\RUNNER~1\\AppData\\Local\\Temp\\uncreated\\', canon), 'C:\\Users\\runneradmin\\AppData\\Local\\Temp\\uncreated');
  assert.equal(normalizeWindowsPath('\\\\?\\C:\\', canon), 'C:\\');
  assert.equal(windowsPathKey('c:/', canon), 'c:\\');
  assert.equal(windowsPathKey('\\\\?\\C:\\', canon), 'c:\\');

  // UNC verbatim (`\\?\UNC\`) vs standard `\\` vs forward-slash `//` (both online and offline).
  const uncKey = '\\\\server\\share\\dir\\ctl.sock';
  const uncPipe = '\\\\.\\pipe\\ictl-968ffc78afa129f440454e15c68b8b105ea706b7db7a0b79cc9cc9dc33187672';
  for (const variant of [
    '\\\\?\\UNC\\Server\\Share\\dir\\ctl.sock',
    '\\\\?\\unc\\server\\share\\dir\\CTL.SOCK',
    '\\\\server\\share\\dir\\sub\\..\\ctl.sock',
    '//SERVER/Share/dir/./ctl.sock',
  ]) {
    assert.equal(windowsPathKey(variant, canon), uncKey, variant);
    assert.equal(windowsPathKey(variant, null), uncKey, `offline ${variant}`);
    assert.equal(windowsPipeName(variant, { canonicalize: canon }), uncPipe, variant);
    assert.equal(windowsPipeName(variant, { canonicalize: null }), uncPipe, `offline pipe ${variant}`);
  }
  assert.equal(normalizeWindowsPath('\\\\?\\UNC\\server\\share\\dir\\ctl.sock', canon), '\\\\SERVER\\Share\\dir\\ctl.sock');

  // Unicode case folding and distinct non-ASCII names match `ictl_protocol::ipc::tests::every_path_has_a_pipe_of_its_own`.
  const unicodePipe = '\\\\.\\pipe\\ictl-36e5ba4a83315465ae9f4b4255da0cf015d49caac5098850811dcf096ef782c0';
  assert.equal(windowsPipeName('C:\\Users\\Ánh\\ctl.sock', { canonicalize: canon }), unicodePipe);
  assert.equal(windowsPipeName('c:/users/ánh/CTL.sock', { canonicalize: canon }), unicodePipe);
  assert.notEqual(
    windowsPipeName('C:\\Users\\张三\\ctl.sock', { canonicalize: canon }),
    windowsPipeName('C:\\Users\\李四\\ctl.sock', { canonicalize: canon }),
  );
  assert.notEqual(
    windowsPipeName('C:\\a b\\ctl.sock', { canonicalize: canon }),
    windowsPipeName('C:\\a_b\\ctl.sock', { canonicalize: canon }),
  );

  // `..` never escapes drive root or UNC share root; 400-char paths stay under Windows' 256-char pipe limit.
  assert.equal(normalizeWindowsPath('C:\\..\\..\\foo', canon), 'C:\\foo');
  assert.equal(normalizeWindowsPath('\\\\server\\share\\..\\..\\foo', null), '\\\\server\\share\\foo');
  assert.equal(normalizeWindowsPath('\\\\?\\Volume{1234}\\foo', null), '\\\\?\\Volume{1234}\\foo');
  assert.equal(normalizeWindowsPath('', null), '');
  assert.ok(windowsPipeName(`C:\\${'x'.repeat(400)}\\ctl.sock`, { canonicalize: null }).length < 256);

  // Non-Windows platforms pass the Unix socket path straight through `listenPath`.
  assert.equal(listenPath('/tmp/ictl/ctl.sock', { platform: 'linux' }), '/tmp/ictl/ctl.sock');
  assert.equal(listenPath('/tmp/ictl/ctl.sock', { platform: 'darwin' }), '/tmp/ictl/ctl.sock');
});

test('viewer_page_expands_includes_with_lf_and_crlf', () => {
  const parts = new Map([
    ['viewer.css', 'body { color: red; }\n'],
    ['js/app.js', 'console.log("ok");\n'],
  ]);
  const load = rel => {
    assert.ok(parts.has(rel), `unexpected include: ${rel}`);
    return parts.get(rel);
  };
  const lf = '<!doctype html>\n<style>\n@include viewer.css\n</style>\n<script>\n@include js/app.js\n</script>\n';
  const crlf = lf.replaceAll('\n', '\r\n');
  const fromLf = expandViewerIncludes(lf, load);
  const fromCrlf = expandViewerIncludes(crlf, load);

  assert.doesNotMatch(fromLf, /^@include /m);
  assert.doesNotMatch(fromCrlf, /^@include /m);
  assert.equal(fromCrlf.replaceAll('\r\n', '\n'), fromLf);

  const realHtml = viewerPage();
  assert.doesNotMatch(realHtml, /^@include /m, 'viewerPage() must expand every @include directive');
  assert.ok(realHtml.includes('<script>') && realHtml.includes('</script>'));
});

if (process.platform === 'win32') {
  test('windows_live_listen_path_binds_and_connects_via_short_and_verbatim_paths', async () => {
    const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), 'ictl-pipe-'));
    try {
      const longDir = path.join(tmpDir, 'long directory name for pipe test');
      fs.mkdirSync(longDir, { recursive: true });
      const canonDir = fs.realpathSync.native(longDir);
      const plainDir = stripWindowsVerbatim(canonDir);
      const verbatimDir = plainDir.startsWith('\\\\')
        ? `\\\\?\\UNC\\${plainDir.slice(2)}`
        : `\\\\?\\${plainDir}`;

      const shortRes = spawnSync(
        'cmd.exe',
        ['/d', '/c', 'for %I in ("%ICTL_LONG_DIR%") do @echo %~sI'],
        {
          env: { ...process.env, ICTL_LONG_DIR: plainDir },
          encoding: 'utf8',
          windowsVerbatimArguments: true,
        },
      );
      assert.equal(shortRes.status, 0, `cmd 8.3 lookup failed: ${shortRes.stderr}`);
      const shortDir = shortRes.stdout.trim();
      assert.ok(shortDir.length > 0 && fs.existsSync(shortDir), `invalid 8.3 short dir: ${shortDir}`);
      assert.equal(
        stripWindowsVerbatim(fs.realpathSync.native(shortDir)).toLowerCase(),
        plainDir.toLowerCase(),
        `8.3 short dir did not resolve back to long dir: ${shortDir}`,
      );

      const longSock = path.join(plainDir, 'pending', 'ctl.sock');
      const rawSock = path.join(longDir, 'pending', 'ctl.sock');
      const shortSock = path.join(shortDir, 'pending', 'ctl.sock');
      const verbatimSock = path.join(verbatimDir, 'pending', 'ctl.sock');
      const forwardLower = longSock.replaceAll('\\', '/').toLowerCase();
      const upperSock = longSock.toUpperCase();

      // Before `pending\ctl.sock` exists on disk, all spellings produce the exact same pipe name.
      const expected = windowsPipeName(longSock);
      assert.match(expected, /^\\\\\.\\pipe\\ictl-[0-9a-f]{64}$/);
      for (const variant of [rawSock, shortSock, verbatimSock, forwardLower, upperSock]) {
        assert.equal(windowsPipeName(variant), expected, `before bind: ${variant}`);
      }

      // Bind a real Windows named pipe server via `listenPath(longSock)` and connect via short + verbatim paths.
      fs.mkdirSync(path.dirname(longSock), { recursive: true });
      const pipe = listenPath(longSock);
      assert.equal(pipe, expected);
      assert.ok(fs.existsSync(longSock), 'listenPath must create the marker file on Windows');
      assert.equal(fs.statSync(longSock).size, 0);

      for (const variant of [longSock, rawSock, shortSock, verbatimSock, forwardLower, upperSock]) {
        assert.equal(windowsPipeName(variant), expected, `after bind: ${variant}`);
      }

      const sockets = new Set();
      const server = net.createServer(sock => {
        sockets.add(sock);
        sock.once('close', () => sockets.delete(sock));
        let req = '';
        sock.on('data', buf => {
          req += buf.toString('utf8');
          if (req.includes('\n')) {
            sock.end(req.toUpperCase());
          }
        });
      });
      await new Promise((resolve, reject) => {
        server.once('error', reject);
        server.listen(pipe, resolve);
      });
      try {
        for (const variant of [rawSock, shortSock, verbatimSock]) {
          const reply = await new Promise((resolve, reject) => {
            const client = net.createConnection(windowsPipeName(variant), () => {
              client.write('ping\n');
            });
            let data = '';
            client.on('data', chunk => { data += chunk.toString('utf8'); });
            client.once('end', () => {
              client.destroy();
              resolve(data);
            });
            client.once('error', reject);
          });
          assert.equal(reply, 'PING\n', `round-trip failed via ${variant}`);
        }
      } finally {
        for (const sock of sockets) sock.destroy();
        await new Promise(resolve => server.close(() => resolve()));
      }
    } finally {
      fs.rmSync(tmpDir, { recursive: true, force: true, maxRetries: 5, retryDelay: 100 });
    }
  });
}
