import { test } from 'node:test';
import assert from 'node:assert/strict';
import { Client } from '@modelcontextprotocol/sdk/client/index.js';
import { InMemoryTransport } from '@modelcontextprotocol/sdk/inMemory.js';
import { StdioClientTransport } from '@modelcontextprotocol/sdk/client/stdio.js';
import { StreamableHTTPClientTransport } from '@modelcontextprotocol/sdk/client/streamableHttp.js';
import { readFileSync } from 'node:fs';
import { once } from 'node:events';
import { catalog } from './catalog.js';
import { apiRoot, createServer } from './server.js';
import { httpApp } from './http.js';

const root = apiRoot('https://example.org/p/blog/');
const client = () => new Client({ name: 'test', version: '1' });
const invoke = (c, name, args) => c.callTool({ name, arguments: args });
const call = (c, operation, { confirm, ...args } = {}) => {
  const read = catalog.find((t) => t.name === operation).method === 'GET';
  return invoke(c, read ? 'slonbase_read' : 'slonbase_write', {
    operation,
    args,
    ...(confirm === undefined ? {} : { confirm }),
  });
};
const value = (result) => {
  assert.ok(!result.isError, result.content[0].text);
  return JSON.parse(result.content[0].text);
};

async function connect(t, mode, handler) {
  const [a, b] = InMemoryTransport.createLinkedPair();
  const c = client();
  t.after(() => c.close());
  if (handler) t.mock.method(globalThis, 'fetch', handler);
  await createServer({ root, token: 'test-key', mode }).connect(a);
  await c.connect(b);
  return c;
}

test('every catalog route exists in the Rust server and has a unique name', () => {
  const routes = readFileSync(new URL('../src/server.rs', import.meta.url), 'utf8').split('.route(');
  assert.equal(new Set(catalog.map((t) => t.name)).size, catalog.length);
  for (const { path, method } of catalog) {
    const route = routes.find((r) => r.trimStart().startsWith('"/api/' + path + '"'));
    assert.ok(route?.includes(method.toLowerCase() + '('), method + ' ' + path);
  }
});

test('stdio starts read-only', async (t) => {
  const c = client();
  t.after(() => c.close());
  await c.connect(new StdioClientTransport({ command: process.execPath, args: ['index.js'], env: {} }));
  const { tools } = await c.listTools();
  assert.deepEqual(
    tools.map((t) => t.name),
    ['slonbase_find', 'slonbase_read'],
  );
  assert.ok(tools.every((t) => t.annotations.readOnlyHint));
});

test('unsafe endpoint, path, missing confirmation and out-of-mode tool never reach Slonbase', async (t) => {
  for (const url of ['http://example.org', 'https://x:y@example.org', 'file:///tmp'])
    assert.throws(() => apiRoot(url));
  const c = await connect(t, 'write', () => assert.fail());
  for (const collection of ['..', 'a/b', '%2e%2e', 'a?b', 'a\\b']) {
    assert.ok((await call(c, 'list_records', { collection })).isError);
  }
  assert.ok((await call(c, 'delete_record', { collection: 'posts', id: 'one' })).isError);
  assert.ok((await call(c, 'execute_sql', { queryText: 'SELECT 1', confirm: true })).isError);
  assert.equal(fetch.mock.callCount(), 0);
});

test('project URL, pagination, filter encoding and redaction', async (t) => {
  const c = await connect(t, 'read', () =>
    Response.json({ items: [{ password: 'hidden', title: 'test-key' }] }),
  );
  const result = value(await call(c, 'list_records', { collection: 'posts', filter: 'title="a&b"' }));
  const [url, opts] = fetch.mock.calls[0].arguments;
  assert.equal(url, root + 'collections/posts/records?perPage=30&filter=title%3D%22a%26b%22');
  assert.equal(opts.headers.authorization, 'test-key');
  assert.equal(opts.redirect, 'error');
  assert.deepEqual(result.items[0], { password: '[redacted]', title: '[redacted]' });
});

test('admin tools, multipart files, import and empty delete response', async (t) => {
  const c = await connect(t, 'admin', () => new Response(null, { status: 204 }));
  const { tools } = await c.listTools();
  assert.equal(tools.length, 3);
  const common = { collection: 'posts', confirm: true };
  value(
    await call(c, 'create_record', {
      ...common,
      data: { title: 'Hello' },
      files: [{ field: 'cover', filename: 'hello.txt', base64: 'aGk=' }],
    }),
  );
  value(await call(c, 'import_records', { ...common, format: 'csv', content: 'title\nHello' }));
  value(await call(c, 'delete_record', { ...common, id: 'one' }));
  const [create, bulk, del] = fetch.mock.calls.map((c) => c.arguments);
  assert.equal(await create[1].body.get('cover').text(), 'hi');
  assert.equal(create[1].body.get('@jsonPayload'), '{"title":"Hello"}');
  assert.ok(bulk[0].endsWith('/import?format=csv&atomic=true'));
  assert.equal(bulk[1].body, 'title\nHello');
  assert.equal(del[1].method, 'DELETE');
});

test('protected download uses a short-lived grant and hides upstream errors', async (t) => {
  const responses = [
    Response.json({ token: 'grant' }),
    new Response('hi'),
    new Response('private', { status: 403 }),
  ];
  const c = await connect(t, 'admin', () => responses.shift());
  assert.equal(value(await call(c, 'download_backup', { key: 'blog.zip' })).base64, 'aGk=');
  assert.equal(fetch.mock.calls[1].arguments[0], root + 'backups/blog.zip?token=grant');
  const error = await call(c, 'list_team');
  assert.ok(error.isError);
  assert.match(error.content[0].text, /403/);
  assert.doesNotMatch(error.content[0].text, /private/);
});

test('realtime subscribes after the handshake and returns the first change', async (t) => {
  const c = await connect(t, 'read', (_, options) =>
    options.method === 'POST'
      ? new Response(null, { status: 204 })
      : new Response(
          'event: PB_CONNECT\ndata: {"clientId":"abc"}\n\nevent: posts/*\ndata: {"action":"create"}\n\n',
        ),
  );
  assert.equal(value(await call(c, 'watch_records', { collection: 'posts' })).data.action, 'create');
  assert.deepEqual(JSON.parse(fetch.mock.calls[1].arguments[1].body), {
    clientId: 'abc',
    subscriptions: ['posts/*'],
  });
});

test('HTTP isolates simultaneous callers and rejects missing bearer', async (t) => {
  const app = httpApp({ root }).listen(0, '127.0.0.1');
  t.after(() => app.close());
  await once(app, 'listening');
  const url = new URL('http://127.0.0.1:' + app.address().port + '/mcp');
  assert.equal((await fetch(url, { method: 'POST' })).status, 401);
  const realFetch = fetch;
  t.mock.method(globalThis, 'fetch', (target, opts) =>
    String(target).startsWith(root)
      ? Response.json({ member: opts.headers.authorization === 'first' ? 1 : 2 })
      : realFetch(target, opts),
  );
  await Promise.all(
    ['first', 'second'].map(async (token, i) => {
      const c = client();
      t.after(() => c.close());
      await c.connect(
        new StreamableHTTPClientTransport(url, {
          requestInit: { headers: { authorization: 'Bearer ' + token } },
        }),
      );
      assert.equal(value(await call(c, 'current_member')).member, i + 1);
    }),
  );
});

test('all operations enforce their declared access and transport contract', async (t) => {
  const c = await connect(t, 'admin', (url, opts) => {
    if (url.endsWith('files/token')) return Response.json({ token: 'grant' });
    if (url.endsWith('realtime')) return new Response('event: posts/*\ndata: {"action":"update"}\n\n');
    return Response.json({ success: true });
  });
  const fields = {
    list: { perPage: 10 },
    data: { data: { title: 'Title' } },
    json: { body: { name: 'x' } },
    schema: { collections: [] },
    sql: { queryText: 'select 1' },
    bulk: { format: 'csv', content: 'name\na' },
    file: { file: { filename: 'example.txt', base64: 'YQ==' } },
    email: { email: 'test@example.org' },
    batch: { requests: [{ method: 'POST', url: '/api/collections/posts/records', body: {} }] },
    stream: { collection: 'posts' },
  };
  const listed = (await c.listTools()).tools;
  for (const tool of catalog) {
    const args = { ...fields[tool.codec] };
    const expected = tool.path.replace(/\{(\w+)\}/g, (_, key) => (args[key] = 'sample'));
    const details = value(await invoke(c, 'slonbase_find', { query: tool.name }));
    assert.equal(details.operation, tool.name);
    assert.equal(details.argsSchema.type, 'object');
    const advertised = listed.find((t) => t.name === details.tool);
    assert.equal(advertised.annotations.readOnlyHint, tool.method === 'GET', tool.name);
    const start = fetch.mock.callCount();
    if (tool.method !== 'GET') {
      assert.notEqual(tool.access, 'read');
      assert.ok((await call(c, tool.name, args)).isError, tool.name);
      assert.equal(fetch.mock.callCount(), start);
      args.confirm = true;
    }
    value(await call(c, tool.name, args));
    const [url, options] = fetch.mock.calls.at(-1).arguments;
    assert.equal(url.split('?')[0], root + expected, tool.name);
    assert.equal(options.method, tool.method, tool.name);
    assert.equal(options.headers.authorization, 'test-key', tool.name);
  }
});

test('oversize responses fail without returning partial data', async (t) => {
  const c = await connect(t, 'read', () => Response.json({ items: ['x'.repeat(1024 * 1024)] }));
  const response = await call(c, 'list_records', { collection: 'posts' });
  assert.ok(response.isError);
  assert.match(response.content[0].text, /1 MiB/);
});

test('local HTTP rejects browser origins, invalid JSON, oversized requests and GET', async (t) => {
  const app = httpApp({ root }).listen(0, '127.0.0.1');
  t.after(() => app.close());
  await once(app, 'listening');
  const url = 'http://127.0.0.1:' + app.address().port + '/mcp';
  const post = (body, headers = {}) =>
    fetch(url, { method: 'POST', body, headers: { 'content-type': 'application/json', ...headers } });
  assert.equal((await fetch(url)).status, 405);
  assert.equal((await post('{}', { origin: 'https://example.org' })).status, 403);
  assert.equal((await post('{')).status, 400);
  assert.equal((await post(JSON.stringify({ data: 'a'.repeat(2 ** 21) }))).status, 413);
});

test('invalid mode fails closed and only loopback may use plain HTTP', () => {
  assert.throws(() => createServer({ root, mode: 'everything' }));
  assert.equal(apiRoot(), 'http://127.0.0.1:8090/api/');
  assert.throws(() => apiRoot('http://localhost.example.org/'));
});

test('discovery is bounded, mode scoped and only returns a schema on exact lookup', async (t) => {
  for (const mode of ['read', 'write', 'admin']) {
    const c = await connect(t, mode);
    const { tools } = await c.listTools();
    assert.equal(tools.length, mode === 'read' ? 2 : 3);
    assert.ok(Buffer.byteLength(JSON.stringify(tools)) < 2048);
    let offset = 0;
    const found = [];
    do {
      const page = value(await invoke(c, 'slonbase_find', { offset }));
      assert.ok(page.items.length <= 8);
      for (const item of page.items) {
        assert.deepEqual(Object.keys(item), ['operation', 'tool']);
        found.push(item.operation);
      }
      offset = page.nextOffset;
    } while (offset !== undefined);
    const allowed = catalog.filter((t) => mode === 'admin' || t.access === 'read' || mode === t.access);
    assert.deepEqual(
      found,
      allowed.map((t) => t.name),
    );
    const records = value(await invoke(c, 'slonbase_find', { query: 'list records' }));
    assert.ok(records.items.some((i) => i.operation === 'list_records'));
    const details = value(await invoke(c, 'slonbase_find', { query: 'list_records' }));
    assert.deepEqual(details.argsSchema.required, ['collection']);
  }
});

test('read cannot dispatch mutations, and nested confirmation cannot authorize a write', async (t) => {
  const c = await connect(t, 'admin', () => assert.fail());
  const operation = 'delete_record';
  const args = { collection: 'posts', id: 'abc' };
  for (const [tool, input] of [
    ['slonbase_read', { operation, args }],
    ['slonbase_write', { operation: 'health', confirm: true }],
    ['slonbase_write', { operation, args: { ...args, confirm: true } }],
    ['slonbase_write', { operation, args, confirm: false }],
    ['slonbase_read', { operation: 'constructor' }],
    ['slonbase_read', { operation: '/api/settings' }],
  ])
    assert.ok((await invoke(c, tool, input)).isError);
  assert.equal(fetch.mock.callCount(), 0);
});
