import { z } from 'zod';

const segment = z
  .string()
  .min(1)
  .max(512)
  .regex(/^[^/\\?#%\x00-\x1f]+$/)
  .refine((v) => v !== '.' && v !== '..');
const text = z.string().max(8192);
const object = z.record(z.string(), z.unknown());
const file = z.object({
  filename: segment,
  base64: z
    .string()
    .min(4)
    .max(1_500_000)
    .regex(/^[A-Za-z0-9+/]+={0,2}$/)
    .refine((s) => s.length % 4 === 0),
  type: z
    .string()
    .regex(/^[\w.+-]+\/[\w.+-]+$/)
    .optional(),
});
const page = {
  page: z.number().int().positive().optional(),
  perPage: z.number().int().min(1).max(100).default(30),
  filter: text.optional().describe('Slonbase filter expression. Never interpolate untrusted text.'),
  sort: text.optional().describe('Comma-separated fields. Prefix with - to descend.'),
};
const projection = { fields: text.optional(), expand: text.optional() };
const codecs = {
  none: {},
  list: { ...page, ...projection },
  record: projection,
  aggregate: { ...page, aggregate: text.default('count()'), groupBy: text.optional() },
  binary: { protected: z.boolean().optional().describe('Request a short-lived file token internally.') },
  stream: { collection: segment, id: segment.optional() },
  json: { body: object },
  optional: { body: object.optional() },
  schema: { collections: z.array(object), deleteMissing: z.boolean().default(false) },
  data: {
    data: object,
    files: z
      .array(file.extend({ field: segment }))
      .max(10)
      .optional(),
  },
  file: { file },
  bulk: {
    format: z.enum(['csv', 'ndjson']),
    content: z.string().min(1).max(1_500_000),
    atomic: z.boolean().default(true),
  },
  sql: { queryText: text.min(1), maxRows: z.number().int().positive().max(1000).default(100) },
  batch: {
    requests: z
      .array(
        z.object({
          method: z.enum(['POST', 'PATCH', 'PUT', 'DELETE']),
          url: z.string().regex(/^\/api\/collections\/[\w-]+\/records(?:\/[\w-]+)?$/),
          body: object.optional(),
        }),
      )
      .min(1)
      .max(100),
  },
  email: { email: z.string().email() },
};

export function schema(tool) {
  if (!Object.hasOwn(codecs, tool.codec)) throw Error('Unknown codec');
  const shape = { ...codecs[tool.codec] };
  for (const [, key] of tool.path.matchAll(/\{(\w+)\}/g)) shape[key] = segment;
  if (tool.codec !== 'stream') {
    shape.query = z
      .record(z.string().regex(/^[a-zA-Z][\w.-]*$/), z.union([text, z.number(), z.boolean()]))
      .optional()
      .describe('Additional Slonbase query parameters, e.g. onConflict, cursor or thumb.');
  }
  if (tool.method !== 'GET')
    shape.confirm = z.literal(true).describe('Only after explicit user confirmation.');
  return z.object(shape).strict();
}

export function encode(tool, args) {
  const params = new URLSearchParams(args.query);
  params.delete('token');
  if (tool.name === 'delete_project') params.set('confirm', args.name);
  for (const key of [
    'page',
    'perPage',
    'sort',
    'filter',
    'fields',
    'expand',
    'aggregate',
    'groupBy',
    'format',
    'atomic',
  ]) {
    if (args[key] !== undefined) params.set(key, args[key]);
  }
  const path = tool.path.replace(/\{(\w+)\}/g, (_, key) => encodeURIComponent(args[key]));
  let body = tool.codec === 'optional' ? (args.body ?? {}) : args.body;
  const headers = {};
  switch (tool.codec) {
    case 'email':
      body = { email: args.email };
      break;
    case 'sql':
      body = { query: args.queryText, maxRows: args.maxRows };
      break;
    case 'schema':
      body = { collections: args.collections, deleteMissing: args.deleteMissing };
      break;
    case 'batch':
      body = { requests: args.requests };
      break;
    case 'bulk':
      headers['content-type'] = args.format === 'csv' ? 'text/csv' : 'application/x-ndjson';
      return { path, params, headers, body: args.content };
    case 'data':
    case 'file': {
      const files = args.file ? [{ ...args.file, field: 'file' }] : args.files;
      if (!files?.length) {
        body = args.data;
        break;
      }
      const form = new FormData();
      if (args.data) form.append('@jsonPayload', JSON.stringify(args.data));
      for (const { field, base64, type, filename } of files) {
        form.append(field, new Blob([Buffer.from(base64, 'base64')], { type }), filename);
      }
      return { path, params, headers, body: form };
    }
  }
  if (body !== undefined) headers['content-type'] = 'application/json';
  return { path, params, headers, body: JSON.stringify(body) };
}
