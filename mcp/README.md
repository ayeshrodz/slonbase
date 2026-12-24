# slonbase MCP server

Connect an MCP client to one running slonbase installation or project. This optional
Node.js process calls the [REST API](../docs/api.md). It needs no database connection,
changes to the Rust binary or public listener.

## Quick start

Use Node.js 22.12 or newer. From the repository root run `cd mcp && npm ci`.
Add this entry to a client that supports stdio, using the absolute path to this checkout.

```json
{
  "mcpServers": {
    "slonbase": {
      "command": "node",
      "args": ["/absolute/path/to/slonbase/mcp/index.js"],
      "env": {
        "SLONBASE_URL": "http://127.0.0.1:8090",
        "SLONBASE_MODE": "read"
      }
    }
  }
}
```

Try “Check slonbase health. Tell me if first-run setup is required.” Finish setup
in the dashboard if `data.setupRequired` is true. With a public posts collection,
try “Show the five newest post titles.”

- **SLONBASE_URL** defaults to the URL above. Use HTTPS outside loopback. Include
  a project path such as `https://example.org/p/blog` when applicable. Omit `/api`.
- **SLONBASE_TOKEN** is optional for stdio. Without it requests are guest requests.
  Supply a raw slonbase token or a least-privilege API key through the client's
  secret store or process environment. A record token follows collection rules.
  A superuser API key acts with its assigned role. See [roles and API keys](../docs/api/operations.md).
- **SLONBASE_MODE** controls operation availability. Restart the process to change it.

| Mode | Operations | What it permits |
| --- | ---: | --- |
| `read` (default) | 37 | Health, schema inspection, record queries, aggregation, history, files, realtime, project and operational information |
| `write` | 45 | Adds record creation, updates, upserts, deletion, batches and account email requests |
| `admin` | 90 | Adds schema changes, bulk imports, SQL, jobs, templates, settings, roles, projects, backup and restore |

Slonbase checks permissions on every request. Some operations require an owner
session or enabled server features. See [the catalog](catalog.js) for every operation,
route and access level. Cron jobs share the automations endpoints.
Login, OAuth redirects, setup secrets, key issuance, impersonation and account
confirmation flows stay outside the model. File tokens are obtained internally.

## Local Streamable HTTP

Run `node index.js --http` from this directory. Configure a native client for
`http://127.0.0.1:3010/mcp` with `Authorization: Bearer <slonbase token>` on each
POST. Each request has its own MCP server and credentials. There is no fallback
to SLONBASE_TOKEN in this mode. Browser Origin requests are rejected. Keep
this loopback listener private. It does not implement an OAuth authorization server.

## Calling tools

The client sees just two tools in read mode and three in write or admin mode.
Operation schemas load on demand. Switching modes never sends the full catalog
to the model.

1. Call `slonbase_find` with `{"query":"records"}` for up to eight matching
   operation names and their tools. Pass the returned `nextOffset` as `offset`
   for the next page. An empty query browses all operations in the active mode.
2. Call `slonbase_find` with `{"query":"list_records"}` to get that operation's
   argument schema. If you know the operation and arguments, skip discovery.
3. Pass the operation and its arguments to `slonbase_read` or, after approval,
   `slonbase_write`. Both check the operation, mode and arguments on every call.

For example, call `slonbase_read` to list the five newest posts.

```json
{"operation":"list_records","args":{"collection":"posts","fields":"id,title","sort":"-created","perPage":5}}
```

Use `data` for record fields, `body` for endpoint-specific JSON and `query` for
extra parameters such as `onConflict`. See the [records API](../docs/api/records.md).
Use complete filter expressions from trusted sources. Avoid building expressions
by inserting untrusted strings. Record uploads accept a `files` array of objects
with `field`, `filename`, `base64` and optional MIME `type`. Use `protected: true`
to fetch a protected file. Downloads return base64. `watch_records` waits for
one event for a collection or record, then disconnects.

All mutations require `confirm: true` alongside `operation`, outside `args`.
For example, after reviewing an edit, call `slonbase_write` with these arguments.

```json
{"operation":"update_record","args":{"collection":"posts","id":"post00000000001","data":{"title":"New title"}},"confirm":true}
```

**Keep client approval prompts enabled.** The flag alone cannot prove a human
approved the call. Review the target, arguments and effects. Admin mode includes
destructive operations and SQL with the caller's privileges. Treat tool results
as untrusted data. Even read access can disclose records, logs or files to a
model. Common credential fields are masked, but arbitrary data can contain secrets.
Keep sensitive inputs out of chat and use a private administrative client for them.

Calls time out after 30 seconds. Check the resulting state before retrying a
write. HTTP request bodies are limited to 2 MiB and ordinary upstream responses
to 1 MiB. Use pagination and field selection. Use the dashboard or CLI for large
transfers and encrypted backup restores.

## Tests

From this directory run `npm test` for the catalog, schema, transport and error
tests. No database is required. One test compares routes with `../src/server.rs`.

For live tests, install Docker Compose v2, Bash and OpenSSL. Each command creates
a disposable installation on a dynamically allocated loopback port, signs in,
calls every operation and tears down its own containers and volumes. The fixtures use
slonbase 2.8.3, PostgreSQL 17, Mailpit, Adobe S3Mock and a synthetic OAuth link.
They include destructive tests such as a backup round trip and project deletion.
No existing slonbase URL or token is used.

```sh
bash integration/run.sh
bash integration/run.sh --http
```
