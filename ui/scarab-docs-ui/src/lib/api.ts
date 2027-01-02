// The API reference, read from the repo's /openapi.json. The pages are in
// src/pages/reference/api.
import { marked } from 'marked';
import spec from '../../../../openapi.json';
import { DOCS_BASE } from './docs-env.mjs';

export interface Schema {
  $ref?: string;
  type?: string | string[];
  description?: string;
  format?: string;
  properties?: Record<string, Schema>;
  required?: string[];
  items?: Schema;
  additionalProperties?: Schema | boolean;
  enum?: unknown[];
  const?: unknown;
  default?: unknown;
  example?: unknown;
  oneOf?: Schema[];
  anyOf?: Schema[];
  allOf?: Schema[];
}
interface Param {
  name: string;
  in: 'path' | 'query' | 'header';
  description?: string;
  required?: boolean;
  schema: Schema;
}
type Content = Record<string, { schema?: Schema }>;
interface Response {
  $ref?: string;
  description?: string;
  content?: Content;
  headers?: Record<string, { description?: string; schema: Schema }>;
}
interface RawOperation {
  tags: string[];
  summary: string;
  description?: string;
  operationId: string;
  parameters?: Param[];
  requestBody?: { description?: string; required?: boolean; content: Content };
  responses: Record<string, Response>;
  security?: Record<string, string[]>[];
}
export interface Operation extends RawOperation {
  method: string;
  path: string;
  title: string;
  href: string;
}

const paths = spec.paths as unknown as Record<string, Record<string, RawOperation>>;
const schemas = spec.components.schemas as unknown as Record<string, Schema>;
const responses = spec.components.responses as unknown as Record<string, Response>;

export const API = `${DOCS_BASE}reference/api/`;
export const slug = (name: string) => name.toLowerCase().replace(/[^a-z]+/g, '-');

const operations: Operation[] = Object.entries(paths).flatMap(([path, methods]) =>
  Object.entries(methods).map(([method, op]) => ({
    ...op,
    method: method.toUpperCase(),
    path,
    title: op.summary.replaceAll('`', '').replace(/\.$/, ''),
    href: `${API}operations/${op.operationId}/`,
  })),
);

export const groups = spec.tags.map(({ name, description }) => ({
  name,
  description,
  slug: slug(name),
  operations: operations.filter((op) => op.tags[0] === name),
}));

const lost = operations.filter((op) => !groups.some((g) => g.operations.includes(op)));
if (lost.length) throw new Error(`api: no group lists ${lost.map((op) => op.operationId).join(', ')}`);

const capital = (text: string) => text.replace(/^[a-z]/, (c) => c.toUpperCase());
/** A description, as HTML. */
export const markdown = (text = '') => marked.parse(capital(text), { async: false });

/** The schema a `$ref` names, with what is written beside the `$ref`. */
export function resolve(schema: Schema): Schema {
  if (!schema.$ref) return schema;
  const { $ref, ...beside } = schema;
  const named = schemas[$ref.split('/').pop()!];
  if (!named) throw new Error(`api: no schema ${$ref}`);
  return { ...resolve(named), ...beside };
}
export const resolveResponse = (response: Response): Response =>
  response.$ref ? responses[response.$ref.split('/').pop()!]! : response;

const isNull = (schema: Schema) => schema.type === 'null';
const types = (schema: Schema) => [schema.type ?? []].flat().filter((t) => t !== 'null');

/** The shapes a value may have, `null` left out. One, unless it is a union. */
export function variants(schema: Schema): Schema[] {
  const s = resolve(schema);
  const union = s.oneOf ?? s.anyOf;
  return union ? union.filter((v) => !isNull(v)).flatMap(variants) : [s];
}

/** The fields of an object, those of an `allOf` joined. */
export function fields(schema: Schema): { name: string; schema: Schema; required: boolean }[] {
  const s = resolve(schema);
  return [
    ...(s.allOf ?? []).flatMap(fields),
    ...Object.entries(s.properties ?? {}).map(([name, field]) => ({
      name,
      schema: field,
      required: s.required?.includes(name) ?? false,
    })),
  ];
}

/** The object inside lists and maps: `Run[]` has the fields of a Run. */
export function inner(schema: Schema): Schema {
  const s = resolve(schema);
  if (s.items) return inner(s.items);
  if (typeof s.additionalProperties === 'object' && !s.properties) return inner(s.additionalProperties);
  const only = variants(s);
  return only.length === 1 && only[0] !== s ? inner(only[0]!) : s;
}

function nameOf(schema: Schema): string {
  const s = resolve(schema);
  if (s.oneOf ?? s.anyOf) return [...new Set(variants(s).map(nameOf))].join(' or ');
  if (s.items) {
    const item = nameOf(s.items);
    return item.includes(' ') ? `list of ${item}` : `${item}[]`;
  }
  if (typeof s.additionalProperties === 'object' && !s.properties) {
    return `map of ${nameOf(s.additionalProperties)}`;
  }
  return types(s).join(' or ') || (s.properties || s.allOf ? 'object' : 'any');
}

/** The type in words: `string`, `object[]`, `integer or null`. */
export function typeName(schema: Schema): string {
  const s = resolve(schema);
  const nullable = [s.type ?? []].flat().includes('null') || (s.oneOf ?? s.anyOf)?.some(isNull);
  return nameOf(s) + (nullable ? ' or null' : '');
}

/** The values an enum allows. */
export const values = (schema: Schema): string[] => {
  const s = resolve(schema);
  const all = s.enum ?? (s.const === undefined ? [] : [s.const]);
  return all.filter((v) => v !== null).map(String);
};

/** An example value. `all` has the optional fields too. */
export function example(schema: Schema, all: boolean, name = ''): unknown {
  const s = variants(schema)[0] ?? {};
  if (s.example !== undefined) return s.example;
  const [value] = values(s);
  if (value !== undefined) return value;
  if (s.items) return [example(s.items, all, name)];
  const own = fields(s);
  if (own.length) {
    return Object.fromEntries(
      own.filter((f) => all || f.required).map((f) => [f.name, example(f.schema, all, f.name)]),
    );
  }
  if (typeof s.additionalProperties === 'object') return { name: example(s.additionalProperties, all) };
  switch (types(s)[0]) {
    case 'string':
      return '…';
    case 'boolean':
      return true;
    case 'integer':
    case 'number':
      return name.endsWith('_at') ? 1798761600000 : 1;
    default:
      return {};
  }
}

const json = (value: unknown) => JSON.stringify(value, null, 2);
const shellName = (name: string) => `$${name.replace(/\W/g, '_').toUpperCase()}`;

/** The request as a curl command. Path parameters are shell variables. */
export function curl(op: Operation): string {
  const required = (op.parameters ?? []).filter((p) => p.required);
  const query = required.filter((p) => p.in === 'query').map((p) => `${p.name}=${shellName(p.name)}`);
  const path = op.path.replace(/\{([^}]+)\}/g, (_, name: string) => shellName(name));
  const url = `https://scarab.example.com${path}${query.length ? `?${query.join('&')}` : ''}`;
  const [type, body] = Object.entries(op.requestBody?.content ?? {})[0] ?? [];
  const lines = [
    `curl${op.method === 'GET' ? '' : ` -X ${op.method}`}`,
    `"${url}"`,
    ...(op.security?.length ? ['-H "Authorization: Bearer $TOKEN"'] : []),
    ...required.filter((p) => p.in === 'header').map((p) => `-H "${p.name}: ${shellName(p.name)}"`),
    ...(type ? [`-H "Content-Type: ${type}"`] : []),
  ];
  if (type === 'application/json' && body?.schema) lines.push(`-d '${json(example(body.schema, false))}'`);
  else if (type) lines.push('--data-binary @file');
  return lines.join(' \\\n  ');
}

export interface Answer {
  status: string;
  description: string;
  headers: NonNullable<Response['headers']>;
  /** The JSON body's schema, if it has one. */
  body?: Schema;
  /** The type of a body that is not JSON. */
  other?: string;
}

/** What the operation answers: the answers, then the refusals. */
export function answers(op: Operation): { ok: Answer[]; errors: Answer[] } {
  const all = Object.entries(op.responses).map(([status, raw]): Answer => {
    const { description = '', headers = {}, content = {} } = resolveResponse(raw);
    return {
      status,
      description,
      headers,
      body: content['application/json']?.schema,
      other: Object.keys(content).find((type) => type !== 'application/json'),
    };
  });
  return { ok: all.filter((a) => a.status < '400'), errors: all.filter((a) => a.status >= '400') };
}

/** The refusal every operation may answer, which its page need not repeat. */
export const isPlainRefusal = (schema: Schema) => schema.$ref?.endsWith('/CodedError') ?? false;

export const security = spec.components.securitySchemes;
export { json };
