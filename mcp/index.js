#!/usr/bin/env node
import { StdioServerTransport } from '@modelcontextprotocol/sdk/server/stdio.js';
import { createServer, apiRoot } from './server.js';
import { httpApp } from './http.js';

const root = apiRoot(process.env.SLONBASE_URL);
const mode = process.env.SLONBASE_MODE ?? 'read';
if (process.argv[2] === '--http') {
  if (!['read', 'write', 'admin'].includes(mode)) throw Error('Invalid SLONBASE_MODE');
  httpApp({ root, mode }).listen(3010, '127.0.0.1');
} else {
  const server = createServer({ root, mode, token: process.env.SLONBASE_TOKEN });
  await server.connect(new StdioServerTransport());
}
