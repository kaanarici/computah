import { Schema } from 'effect';
import { refuse } from '../contracts/host.ts';
import type {
  AssociationKind,
  Author,
  Claim,
  ClaimKind,
  Priority,
  Quote,
  ReviewState,
  SourceStatus,
} from '../contracts/records.ts';
import type { Sql } from '../contracts/sql.ts';

// The JSON columns of lm_claims, as records.ts's Quote and Author.
const decodeQuote = Schema.decodeUnknownSync(
  Schema.fromJsonString(
    Schema.Union([
      Schema.Struct({
        path: Schema.String,
        lines: Schema.NullOr(Schema.mutable(Schema.Tuple([Schema.Number, Schema.Number]))),
        page: Schema.NullOr(Schema.Number),
        text: Schema.String,
        fileSha: Schema.String,
        revalidatedSha: Schema.optionalKey(Schema.String),
      }),
      Schema.Struct({
        conversation: Schema.Number,
        message: Schema.Number,
        text: Schema.String,
        messageSha: Schema.String,
      }),
      Schema.Struct({ paper: Schema.String, page: Schema.Number, text: Schema.String, sha: Schema.String }),
    ]),
  ),
);
const decodeAuthor = Schema.decodeUnknownSync(
  Schema.fromJsonString(
    Schema.Union([
      Schema.Struct({ kind: Schema.Literal('person') }),
      Schema.Struct({ kind: Schema.Literal('agent'), conversation: Schema.Number, callId: Schema.String }),
    ]),
  ),
);
import { newId } from './ids.ts';

export const FINDING_MIN_SOURCES = 2;

type Row = {
  id: string;
  kind: ClaimKind;
  statement: string;
  review: ReviewState;
  priority: Priority;
  requested_priority: Priority | null;
  source_status: SourceStatus;
  quote: string | null;
  notes: string;
  author: string;
  research_task: string | null;
  created_at: number;
  updated_at: number;
};

const row = async (tx: Sql, id: string): Promise<Row> =>
  (await tx.get<Row>('SELECT * FROM lm_claims WHERE id = ?', id)) ?? refuse(`unknown claim ${id}`);

const sourcesOf = async (tx: Sql, id: string): Promise<string[]> =>
  (await tx.all<{ source: string }>('SELECT source FROM lm_claim_sources WHERE finding = ? ORDER BY rowid', id)).map(
    (r) => r.source,
  );

async function wouldCycle(tx: Sql, id: string, sources: string[]): Promise<boolean> {
  const hit = await tx.get(
    `WITH RECURSIVE up(id) AS (SELECT value FROM json_each(?) UNION SELECT s.source FROM lm_claim_sources s JOIN up ON s.finding = up.id)
     SELECT 1 AS hit FROM up WHERE id = ? LIMIT 1`,
    JSON.stringify(sources),
    id,
  );
  return hit !== undefined;
}

async function checkSources(tx: Sql, id: string, sources: string[], min: number): Promise<void> {
  if (new Set(sources).size < min) refuse(`a finding needs at least ${min} distinct source claims`);
  for (const s of sources) if ((await row(tx, s)).review === 'retracted') refuse(`source ${s} is retracted`);
  if (await wouldCycle(tx, id, sources)) refuse('these sources would make a provenance cycle');
}

export type ClaimInput = {
  kind: ClaimKind;
  statement: string;
  captures: string[];
  quote: Quote | null;
  sources: string[];
  notes: string;
  author: Author;
  priority: Priority;
  researchTask: string | null;
};

export async function recordClaim(
  tx: Sql,
  input: ClaimInput,
  now: number,
  minSources = FINDING_MIN_SOURCES,
): Promise<string> {
  const id = newId('C');
  if (!input.statement.trim()) refuse('a claim needs a statement');
  if (input.kind === 'note' && input.author.kind !== 'person') refuse('only a person can record a note');
  if (input.kind === 'quote' && !input.quote) refuse('a quote claim needs a quote the service read');
  if (input.kind !== 'quote' && input.quote) refuse(`a ${input.kind} claim carries no quote`);
  if (input.kind === 'finding') await checkSources(tx, id, input.sources, minSources);
  else if (input.sources.length) refuse(`a ${input.kind} claim has no source claims`);
  if (input.kind === 'value' || input.kind === 'figure' || input.kind === 'table') {
    if (input.captures.length !== 1) refuse(`a ${input.kind} claim cites exactly one capture`);
    const capture = input.captures[0]!;
    const found = await tx.get<{ type: string }>('SELECT type FROM lm_captures WHERE id = ?', capture);
    if (!found) refuse(`unknown capture ${capture}`);
    const fits =
      input.kind === 'value' ? found!.type !== 'figure' && found!.type !== 'table' : found!.type === input.kind;
    if (!fits) refuse(`capture ${capture} is a ${found!.type}, not evidence for a ${input.kind} claim`);
  } else if (input.captures.length) refuse(`a ${input.kind} claim cites no captures`);
  const priority = input.author.kind === 'agent' && input.priority === 'high' ? 'medium' : input.priority;
  await tx.run(
    `INSERT INTO lm_claims (id, kind, statement, review, priority, requested_priority, source_status, quote, notes, author,
       conversation, research_task, created_at, updated_at)
     VALUES (?, ?, ?, 'unreviewed', ?, ?, 'ok', ?, ?, ?, ?, ?, ?, ?)`,
    id,
    input.kind,
    input.statement,
    priority,
    priority === input.priority ? null : input.priority,
    input.quote ? JSON.stringify(input.quote) : null,
    input.notes,
    JSON.stringify(input.author),
    input.author.kind === 'agent' ? input.author.conversation : null,
    input.researchTask,
    now,
    now,
  );
  for (const c of input.captures) await tx.run('INSERT INTO lm_claim_captures (claim, capture) VALUES (?, ?)', id, c);
  for (const s of new Set(input.sources))
    await tx.run('INSERT INTO lm_claim_sources (finding, source) VALUES (?, ?)', id, s);
  return id;
}

export async function getClaim(tx: Sql, id: string): Promise<Claim | undefined> {
  const r = await tx.get<Row>('SELECT * FROM lm_claims WHERE id = ?', id);
  if (!r) return undefined;
  const captures = await tx.all<{ capture: string }>('SELECT capture FROM lm_claim_captures WHERE claim = ?', id);
  return {
    id: r.id,
    kind: r.kind,
    statement: r.statement,
    review: r.review,
    priority: r.priority,
    requestedPriority: r.requested_priority,
    sourceStatus: r.source_status,
    quote: r.quote ? decodeQuote(r.quote) : null,
    notes: r.notes,
    author: decodeAuthor(r.author),
    researchTask: r.research_task,
    captures: captures.map((c) => c.capture),
    sources: await sourcesOf(tx, id),
    createdAt: r.created_at,
    updatedAt: r.updated_at,
  };
}

const touch = (tx: Sql, id: string, fields: string, now: number, ...values: (string | null)[]) =>
  tx.run(`UPDATE lm_claims SET ${fields}, updated_at = ? WHERE id = ?`, ...values, now, id);

export async function setSources(
  tx: Sql,
  id: string,
  sources: string[],
  now: number,
  minSources = FINDING_MIN_SOURCES,
): Promise<void> {
  if ((await row(tx, id)).kind !== 'finding') refuse(`${id} is not a finding`);
  await checkSources(tx, id, sources, minSources);
  await tx.run('DELETE FROM lm_claim_sources WHERE finding = ?', id);
  for (const s of new Set(sources)) await tx.run('INSERT INTO lm_claim_sources (finding, source) VALUES (?, ?)', id, s);
  await tx.run('UPDATE lm_claims SET updated_at = ? WHERE id = ?', now, id);
}

export async function relate(
  tx: Sql,
  x: string,
  y: string,
  kind: AssociationKind,
  note: string,
  now: number,
): Promise<void> {
  if (x === y) refuse('a claim cannot relate to itself');
  await row(tx, x);
  await row(tx, y);
  const [a, b] = x < y ? [x, y] : [y, x];
  await tx.run('INSERT OR IGNORE INTO lm_associations (a, b, kind, note) VALUES (?, ?, ?, ?)', a, b, kind, note);
  if (kind !== 'contradicts') return;
  await tx.run(
    "UPDATE lm_claims SET review = 'contested', updated_at = ? WHERE id IN (?, ?) AND review NOT IN ('retracted', 'stale')",
    now,
    a,
    b,
  );
}

export async function associations(tx: Sql, id: string) {
  return tx.all<{ a: string; b: string; kind: AssociationKind; note: string }>(
    'SELECT a, b, kind, note FROM lm_associations WHERE a = ? OR b = ? ORDER BY a, b, kind',
    id,
    id,
  );
}

export async function setReview(
  tx: Sql,
  id: string,
  review: Exclude<ReviewState, 'retracted'>,
  now: number,
): Promise<void> {
  if ((await row(tx, id)).review === 'retracted') refuse(`${id} is retracted; restore it first`);
  await touch(tx, id, 'review = ?', now, review);
}

export async function retract(tx: Sql, id: string, now: number): Promise<void> {
  await row(tx, id);
  await touch(tx, id, "review = 'retracted'", now);
}

export async function restore(tx: Sql, id: string, now: number): Promise<void> {
  const r = await row(tx, id);
  if (r.review !== 'retracted') refuse(`${id} is not retracted`);
  await touch(tx, id, 'review = ?', now, r.source_status === 'ok' ? 'unreviewed' : 'stale');
}

export async function setSourceStatus(tx: Sql, id: string, status: SourceStatus, now: number): Promise<void> {
  const r = await row(tx, id);
  const review = status !== 'ok' && r.review !== 'retracted' ? 'stale' : r.review;
  await touch(tx, id, 'source_status = ?, review = ?', now, status, review);
}

export async function setPriority(tx: Sql, id: string, priority: Priority, author: Author, now: number): Promise<void> {
  await row(tx, id);
  if (author.kind === 'agent' && priority === 'high') await touch(tx, id, "requested_priority = 'high'", now);
  else await touch(tx, id, 'priority = ?, requested_priority = NULL', now, priority);
}

export async function effectiveReview(tx: Sql, id: string, seen = new Set<string>()): Promise<ReviewState> {
  const r = await row(tx, id);
  if (r.kind !== 'finding' || r.review === 'retracted' || seen.has(id)) return r.review;
  seen.add(id);
  const inherited: ReviewState[] = [];
  for (const s of await sourcesOf(tx, id)) inherited.push(await effectiveReview(tx, s, seen));
  if (inherited.some((s) => s === 'stale' || s === 'retracted')) return 'stale';
  if (inherited.includes('contested')) return 'contested';
  return r.review;
}

export type ClaimLine = {
  id: string;
  kind: ClaimKind;
  statement: string;
  review: ReviewState;
  priority: Priority;
  createdAt: number;
};
const LINE = 'c.id, c.kind, c.statement, c.review, c.priority, c.created_at AS createdAt';

export async function searchClaims(tx: Sql, query: string, limit = 20): Promise<ClaimLine[]> {
  const words = query.match(/[\p{L}\p{N}_]+/gu) ?? [];
  if (!words.length) return [];
  const match = words.map((w) => `"${w}"`).join(' OR ');
  return tx.all<ClaimLine>(
    `SELECT ${LINE} FROM lm_claims_fts f JOIN lm_claims c ON c.rowid = f.rowid
     WHERE lm_claims_fts MATCH ? AND c.review <> 'retracted' ORDER BY bm25(lm_claims_fts), c.created_at DESC LIMIT ?`,
    match,
    limit,
  );
}

export type ClaimCursor = { createdAt: number; id: string };

export async function listClaims(
  tx: Sql,
  limit: number,
  after?: ClaimCursor,
): Promise<{ items: ClaimLine[]; next: ClaimCursor | null }> {
  const items = after
    ? await tx.all<ClaimLine>(
        `SELECT ${LINE} FROM lm_claims c WHERE (c.created_at, c.id) < (?, ?) ORDER BY c.created_at DESC, c.id DESC LIMIT ?`,
        after.createdAt,
        after.id,
        limit,
      )
    : await tx.all<ClaimLine>(`SELECT ${LINE} FROM lm_claims c ORDER BY c.created_at DESC, c.id DESC LIMIT ?`, limit);
  const last = items.at(-1);
  return { items, next: items.length === limit && last ? { createdAt: last.createdAt, id: last.id } : null };
}
