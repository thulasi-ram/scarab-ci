// The design records (docs/adr, synced to tech/adr), in order.
import { getCollection } from 'astro:content';
import { DOCS_BASE } from './docs-env.mjs';

const MONTH = new Intl.DateTimeFormat('en', { month: 'long', year: 'numeric', timeZone: 'UTC' });

const field = (body: string, name: string) => {
  const value = new RegExp(`^- \\*\\*${name}:\\*\\* (.+(?:\\n  .+)*)`, 'm').exec(body)?.[1];
  if (!value) throw new Error(`records: a design record has no "${name}"`);
  return value;
};

/** What a reader should know before opening it, if it is not simply accepted. */
const mark = (status: string) => {
  if (!status.startsWith('Accepted')) return /^\w+/.exec(status)![0];
  return /superseded/.test(status) ? 'Partly superseded' : undefined;
};

export const RECORDS = `${DOCS_BASE}tech/adr/readme/`;

export const records = (await getCollection('docs', ({ id }) => id.startsWith('tech/adr/')))
  .sort((a, b) => a.id.localeCompare(b.id))
  .map(({ id, body = '', data }) => {
    const [, number = '', title = data.title] = /^(\d{4})\.\s+(.+)$/.exec(data.title) ?? [];
    return {
      href: `${DOCS_BASE}${id}/`,
      number,
      title: title.replace(/[`*]/g, ''),
      label: data.title.replace(/[`*]/g, ''),
      month: MONTH.format(new Date(field(body, 'Date').slice(0, 10))),
      mark: mark(field(body, 'Status')),
    };
  });
