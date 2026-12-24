import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { catalog } from '../catalog.js';
import { randomBytes } from 'node:crypto';
import { setTimeout as delay } from 'node:timers/promises';
import assert from 'node:assert/strict';

import { execFileSync } from 'node:child_process';
import { once } from 'node:events';
import { StreamableHTTPClientTransport } from '@modelcontextprotocol/sdk/client/streamableHttp.js';
import { httpApp } from '../http.js';
import { apiRoot } from '../server.js';

assert.match(process.env.COMPOSE_PROJECT_NAME ?? '', /^slonmcp[a-f0-9]{12}$/);
const compose = (...args) =>
  execFileSync('docker', ['compose', '-f', 'integration/compose.yaml', ...args], {
    encoding: 'utf8',
  }).trim();
const address = compose('port', 'slonbase', '8090');
assert.match(address, /^127[.]0[.]0[.]1:[0-9]+$/);
const SLONBASE_URL = 'http://' + address;
const login = await fetch(SLONBASE_URL + '/api/collections/_superusers/auth-with-password', {
  method: 'POST',
  headers: { 'content-type': 'application/json' },
  body: JSON.stringify({
    identity: process.env.SLONBASE_SUPERUSER_EMAIL,
    password: process.env.SLONBASE_SUPERUSER_PASSWORD,
  }),
});
assert.ok(login.ok);
const { token: SLONBASE_TOKEN } = await login.json();
const c = new Client({ name: 'live', version: '1' });
let app;
if (process.argv.includes('--http')) {
  app = httpApp({ root: apiRoot(SLONBASE_URL), mode: 'admin' }).listen(0, '127.0.0.1');
  await once(app, 'listening');
  await c.connect(
    new StreamableHTTPClientTransport(new URL('http://127.0.0.1:' + app.address().port + '/mcp'), {
      requestInit: { headers: { authorization: 'Bearer ' + SLONBASE_TOKEN } },
    }),
  );
} else {
  await c.connect(
    new StdioClientTransport({
      command: process.execPath,
      args: ['index.js'],
      env: { SLONBASE_URL, SLONBASE_TOKEN, SLONBASE_MODE: 'admin' },
    }),
  );
}
const done = new Set();
async function run(name, args = {}, options) {
  const discovery = await c.callTool({ name: 'slonbase_find', arguments: { query: name } });
  const { tool, operation } = JSON.parse(discovery.content[0].text);
  assert.equal(operation, name);
  const res = await c.callTool(
    {
      name: tool,
      arguments: { operation, args, ...(tool === 'slonbase_write' ? { confirm: true } : {}) },
    },
    undefined,
    options,
  );
  assert.ok(!res.isError, name + ' ' + res.content[0].text.slice(0, 120));
  done.add(name);
  console.log('OK', name);
  return JSON.parse(res.content[0].text);
}
try {
  for (const tool of catalog.filter(
    (t) => t.method === 'GET' && !t.path.includes('{') && t.codec !== 'stream',
  ))
    await run(tool.name);
  const guest = await fetch(SLONBASE_URL + '/api/collections');
  assert.ok([401, 403].includes(guest.status));
  await run('update_settings', {
    body: { batch: { enabled: true, maxRequests: 10 }, rateLimits: { enabled: false } },
  });
  await run('create_collection', { body: { name: 'users', type: 'auth' } });
  await run('update_settings', {
    body: { smtp: { enabled: true, host: '127.0.0.1', port: 1025, tls: false } },
  });
  const collection = 'articles',
    common = { collection };
  await run('create_collection', {
    body: {
      name: collection,
      type: 'base',
      history: {},
      fields: [
        { name: 'title', type: 'text' },
        { name: 'cover', type: 'file' },
      ],
    },
  });
  await run('get_collection', common);
  await run('update_collection', { collection, body: { listRule: 'id != ""' } });
  const file = {
    filename: 'pixel.png',
    type: 'image/png',
    base64:
      'iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAQAAAC1HAwCAAAAC0lEQVR42mNk+A8AAQUBAScY42YAAAAASUVORK5CYII=',
  };
  const { id, cover } = await run('create_record', {
    collection,
    data: { title: 'Hello' },
    files: [{ ...file, field: 'cover' }],
  });
  assert.equal(
    (await run('download_file', { collection, record: id, filename: cover, protected: true })).base64,
    file.base64,
  );
  assert.equal((await run('get_record', { collection, id })).title, 'Hello');
  // The first progress event follows Slonbase accepting the subscription.
  const ready = Promise.withResolvers();
  const watch = run(
    'watch_records',
    { collection, id },
    {
      onprogress: ({ message }) => {
        if (message === 'Subscribed') ready.resolve();
      },
    },
  );
  await Promise.race([ready.promise, watch.then(() => assert.fail('Unexpected early event'))]);
  await run('update_record', { collection, id, data: { title: 'Second' } });
  const event = await watch;
  assert.equal(event.data.record.title, 'Second');
  await run('upsert_record', { collection, data: { id, title: 'Third' } });
  await run('record_history', { collection, id });
  await run('batch_records', {
    requests: [{ method: 'POST', url: '/api/collections/articles/records', body: { title: 'Batch' } }],
  });
  await run('import_records', { collection, format: 'ndjson', content: '{"title":"Import"}\n' });
  assert.equal((await run('list_records', { collection, filter: 'title="Third"' })).items.length, 1);
  assert.equal((await run('aggregate_records', { collection, aggregate: 'count()' })).items[0].count, 3);
  const query = 'SELECT id, title FROM articles';
  await run('execute_sql', { queryText: query });
  await run('preview_view', { body: { query } });
  await run('create_collection', {
    body: { name: 'articleview', type: 'view', materialized: true, viewQuery: query },
  });
  await run('refresh_view', { collection: 'articleview' });
  await run('delete_collection', { collection: 'articleview' });
  await run('import_collections', {
    collections: [{ name: 'testimport', type: 'base', fields: [{ name: 'label', type: 'text' }] }],
  });
  const job = {
    name: 'Fetch',
    expression: '0 0 * * *',
    type: 'steps',
    enabled: true,
    config: { steps: [{ name: 'find', type: 'query', config: { collection } }] },
  };
  await run('preview_cron', { body: job });
  const automation = await run('create_automation', { body: job });
  await run('update_automation', { id: automation.id, body: { name: 'Updated' } });
  await run('run_automation', { id: automation.id });
  await run('delete_automation', { id: automation.id });
  await run('delete_record', { collection, id });
  await run('truncate_collection', { collection });
  await run('delete_collection', { collection });
  await run('explain_rate_limits', { body: { method: 'GET', path: '/api/health', audience: '@auth' } });
  await run('clear_thumbnails');
  await run('update_settings', {
    body: {
      s3: {
        enabled: true,
        endpoint: 'http://s3mock:9090',
        region: 'us-east-1',
        bucket: 'sample',
        accessKey: 'dummy',
        secret: 'dummy',
        forcePathStyle: true,
      },
    },
  });
  await run('test_s3', { body: { filesystem: 'storage' } });
  await run('update_settings', { body: { s3: { enabled: false } } });
  await run('update_extension', { name: 'demo', body: { values: { count: 2 } } });
  const asset = await run('upload_asset', { file });
  await run('download_asset', { id: asset.id });
  await run('rename_asset', { id: asset.id, body: { name: 'test' } });
  await run('delete_asset', { id: asset.id });
  const email = 'test@example.invalid';
  const template = { name: 'Welcome', subject: 'Hi', body: '<p>Hello</p>' };
  await run('preview_template', { body: template });
  const tpl = await run('create_template', { body: template });
  await run('update_template', { id: tpl.id, body: { subject: 'Updated' } });
  await run('test_template', { id: tpl.id, body: { email } });
  await run('send_template', { id: tpl.id, body: { to: email } });
  await run('delete_template', { id: tpl.id });
  await run('preview_mail', { body: { collection: 'users', template: 'verification' } });
  await run('test_email', { body: { email, template: 'verification' } });
  const users = { collection: 'users' };
  await run('auth_methods', users);
  const password = randomBytes(20).toString('hex');
  const user = await run('create_record', {
    ...users,
    data: { email, password, passwordConfirm: password },
  });
  const account = { ...users, id: user.id };
  // Seed a synthetic GitHub link without contacting an OAuth provider.
  assert.match(user.id, /^[a-z0-9]+$/);
  assert.match(user.collectionId, /^[a-zA-Z0-9_]+$/);
  compose(
    'exec',
    '-T',
    'postgres',
    'psql',
    '-U',
    'slonbase',
    '-c',
    `INSERT INTO slonbase."_externalAuths" (id,"collectionRef","recordRef",provider,"providerId",created,updated) VALUES ('link00000000001','${user.collectionId}','${user.id}','github','fixture',now(),now())`,
  );
  assert.equal((await run('list_external_auths', account)).length, 1);
  await run('unlink_external_auth', { ...account, provider: 'github' });
  assert.equal((await run('list_external_auths', account)).length, 0);
  await run('request_password_reset', { ...users, email });
  await run('request_verification', { ...users, email });
  await run('request_email_change', {
    collection: '_superusers',
    body: { newEmail: 'other@example.invalid' },
  });
  await run('revoke_tokens', account);
  const admin = await run('create_record', {
    collection: '_superusers',
    data: { email, password, passwordConfirm: password },
  });
  await run('set_member_role', { id: admin.id, body: { role: 'viewer' } });
  const grant = await fetch(SLONBASE_URL + '/api/team/keys', {
    method: 'POST',
    headers: { authorization: SLONBASE_TOKEN, 'content-type': 'application/json' },
    body: JSON.stringify({ name: 'Test', role: 'viewer' }),
  }).then((r) => r.json());
  await run('revoke_api_key', { id: grant.id });
  const name = 'demo';
  await run('create_project', { body: { name, superuserEmail: email, superuserPassword: password } });
  await run('get_project', { name });
  await run('update_project', { name, body: { hosts: [] } });
  await run('project_settings', { name });
  await run('update_project_settings', { name, body: { meta: { appName: 'Demo' } } });
  await run('restart_project', { name });
  await run('delete_project', { name });
  await delay(1500);
  const logs = await run('list_logs');
  await run('get_log', { id: logs.items?.[0]?.id });
  await run('clear_logs');
  const key = 'test.zip';
  await run('create_backup', { body: { name: key } });
  const backup = await run('download_backup', { key });
  assert.ok(backup.base64);
  await run('upload_backup', { file: { filename: 'copy.zip', base64: backup.base64 } });
  await run('delete_backup', { key: 'copy.zip' });
  // Prove the restore reinstates actual data, beyond accepting the request.
  await run('delete_collection', { collection: 'testimport' });
  await run('restore_backup', { key });
  assert.equal((await run('get_collection', { collection: 'testimport' })).name, 'testimport');
  assert.deepEqual(
    catalog.filter((t) => !done.has(t.name)),
    [],
  );
  console.log(done.size, 'operations passed');
} finally {
  app?.close();
  await c.close();
}
