import express from 'express';
import { localhostHostValidation } from '@modelcontextprotocol/sdk/server/middleware/hostHeaderValidation.js';
import { StreamableHTTPServerTransport } from '@modelcontextprotocol/sdk/server/streamableHttp.js';
import { createServer } from './server.js';

export function httpApp({ root, mode }) {
  const app = express();
  app.use(localhostHostValidation());
  app.use(express.json({ limit: '2mb', inflate: false }));
  app.post('/mcp', async (req, res) => {
    if (req.headers.origin) return res.sendStatus(403);
    const token = /^Bearer (\S+)$/i.exec(req.headers.authorization ?? '')?.[1];
    if (!token) return res.sendStatus(401);
    const server = createServer({ root, mode, token });
    const transport = new StreamableHTTPServerTransport({ sessionIdGenerator: undefined });
    res.on('close', () => server.close());
    await server.connect(transport);
    await transport.handleRequest(req, res, req.body);
  });
  app.all('/mcp', (_, res) => res.sendStatus(405));
  // Express's default error handler can log request fragments on parse errors.
  app.use((error, _req, res, _next) => {
    if (!res.headersSent) res.sendStatus(error.status === 413 ? 413 : error.status === 400 ? 400 : 500);
    else res.end();
  });
  return app;
}
