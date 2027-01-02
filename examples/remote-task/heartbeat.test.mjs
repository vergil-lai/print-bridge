import { test } from 'node:test';
import assert from 'node:assert/strict';
import { spawn, execFileSync } from 'node:child_process';
import { once } from 'node:events';
import { mkdtempSync, rmSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { createServer } from 'node:net';
import { setTimeout as wait } from 'node:timers/promises';

for (const language of ['php', 'node', 'go']) {
  test(language + ' shared and independent endpoints', async (t) => {
    const tmp = mkdtempSync(join(tmpdir(), 'heartbeat-'));
    const socket = createServer().listen(0, '127.0.0.1');
    await once(socket, 'listening');
    const { port } = socket.address();
    socket.close();
    await once(socket, 'close');
    const address = '127.0.0.1:' + port;
    const env = { ...process.env, PORT: String(port), DEVICE_ID: 'warehouse-01', HEARTBEAT_DB: join(tmp, 'demo.db') };
    if (language === 'php') env.PRINT_PROFILE = 'product-label';
    const options = { cwd: import.meta.dirname, env };
    const php = 'php/remote-task-server.php';
    const binary = join(tmp, 'server');
    if (language === 'go') execFileSync('go', ['build', '-o', binary, 'go/remote-task-server.go'], options);
    const [command, ...args] = language === 'php' ? ['php', '-S', address, php]
      : language === 'node' ? [process.execPath, 'node/remote-task-server.mjs'] : [binary];
    const server = spawn(command, args, options);
    t.after(() => { server.kill(); rmSync(tmp, { recursive: true, force: true }); });
    const status = () => JSON.parse(execFileSync('php', [php], options));
    const sample = { observed_at: new Date().toISOString(), stale: false, reasons: ['paper_out'] };
    const packet = { event: 'heartbeat', schema_version: 1, device_id: env.DEVICE_ID,
      session_id: 'one', event_id: 'a', seq: 1, interval_seconds: 30, printers_included: true,
      snapshot_complete: true, printers: [{ printer_id: 'q', name: 'Label', queue: sample, device: sample }] };
    const send = async (path, token, body, probe = false) => {
      const response = await fetch('http://' + address + path, {
        method: body ? 'POST' : 'GET',
        headers: { Authorization: 'Bearer ' + token, 'X-PrintBridge-Device-Id': env.DEVICE_ID,
          'X-PrintBridge-Test': String(probe), 'Content-Type': 'application/json' },
        body: JSON.stringify(body),
      });
      await response.text();
      return response.status;
    };
    for (let i = 0; i < 100; ++i) {
      if (await send('/print-task', 'dev-token', undefined, true).catch(() => false)) break;
      await wait(30);
    }
    assert.equal(await send('/print-task', 'dev-token', undefined, true), 204);
    assert.equal(await send('/print-task', 'dev-token'), language === 'php' ? 204 : 200);
    assert.equal(await send('/heartbeat', 'monitor-token'), 405);
    for (const event of ['connection_test', 'status', 'job_status']) {
      assert.equal(await send('/print-task', 'dev-token', { event, event_id: 'p', seq: 1, attempt_id: 'x' }, event === 'connection_test'), 204);
    }
    const post = body => send('/heartbeat', 'monitor-token', body);
    assert.equal(await send('/heartbeat', 'dev-token', packet, true), 401);
    assert.equal(await send('/print-task', 'monitor-token', packet, true), 401);
    assert.equal(await send('/heartbeat', 'monitor-token', { ...packet, seq: 0 }, true), 204);
    assert.equal(await post({ ...packet, device_id: 'other' }), 400);
    if (language === 'php') assert.equal(status().online, 'unknown');
    assert.equal(await send('/print-task', 'dev-token', packet), 204);
    assert.equal(await post({ ...packet, seq: 3, event_id: 'b', snapshot_complete: false, printers: [] }), 204);
    if (language !== 'php') return;
    assert.equal(status().printers.q.missing, 0);
    const current = { ...packet, session_id: 'two', event_id: 'c', printers: [] };
    assert.equal(await post(current), 204);
    assert.equal(status().printers.q.missing, 1);
    execFileSync('php', ['-r', `$db=new PDO("sqlite:".getenv("HEARTBEAT_DB"));
      $db->exec("UPDATE agents SET state=json_set(state,'$.last_seen_at',1)");`], options);
    const old = status();
    assert.equal(old.online, 'timeout');
    assert.equal(old.printers.q.device.stale, true);
    await post({ ...current, seq: 2 });
    await post({ ...current, event_id: 'd' });
    await post({ ...packet, event_id: 'e', seq: 50 });
    await send('/heartbeat', 'monitor-token', { ...current, event_id: 'f', seq: 2 }, true);
    assert.deepEqual(status(), old);
    await post({ ...current, event_id: 'g', seq: 2, printers_included: false });
    assert.equal(status().online, 'online');
    assert.equal(status().printers.q.missing, 1);
    await post({ ...current, event_id: 'h', seq: 3 });
    assert.equal(status().printers.q.listed, false);
    await post({ ...packet, session_id: 'two', event_id: 'i', seq: 4, interval_seconds: 10 });
    assert.equal(status().printers.q.device.stale, false);
    execFileSync('php', ['-r', `$db=new PDO("sqlite:".getenv("HEARTBEAT_DB"));
      $db->exec("UPDATE agents SET state=json_set(state,'$.printers.q.seen',unixepoch()-300)");`], options);
    await post({ ...current, event_id: 'j', seq: 5, interval_seconds: 3600, printers_included: false });
    assert.equal(status().online, 'online');
    assert.equal(status().printers.q.device.stale, true);

    const profile = { id: 'Product-Label', name: '商品标签', available: true };
    const snapshot = { ...current, printers_included: false, seq: 6, event_id: 'k', profiles: [profile] };
    for (const profiles of [null, {}, [profile, { ...profile, id: 'product-label' }],
        [{ ...profile, available: 'true' }], [{ ...profile, printer_name: 'private' }],
        [{ ...profile, error_code: {} }], [{ ...profile, available: false }]]) {
      assert.equal(await post({ ...snapshot, profiles }), 400);
    }
    assert.equal(await send('/print-task', 'dev-token', snapshot), 204);
    await post({ ...current, seq: 7, event_id: 'l', printers_included: false });
    assert.deepEqual(status().profiles, [profile]);
    const poll = id => fetch('http://' + address + '/print-task', {
      headers: { Authorization: 'Bearer dev-token', 'X-PrintBridge-Device-Id': id },
    });
    assert.equal((await poll('other')).status, 403);
    assert.equal((await (await poll(env.DEVICE_ID)).json()).profile, profile.id);
    const missing = { ...profile, available: false, error_code: 'PRINTER_NOT_FOUND' };
    await post({ ...snapshot, seq: 8, event_id: 'm', profiles: [missing] });
    await post({ ...snapshot, event_id: 'late' });
    assert.deepEqual(status().profiles, [missing]);
    assert.equal(await send('/print-task', 'dev-token'), 204);
    await post({ ...snapshot, seq: 9, event_id: 'n', profiles: [] });
    assert.deepEqual(status().profiles, []);
    assert.equal(await send('/print-task', 'dev-token'), 204);
  });
}
