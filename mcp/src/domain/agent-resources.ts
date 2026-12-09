import { Data, Effect } from 'effect';
import type { RuntimeEngine, ToolSpec } from '../contracts/engine.ts';
import type { Database } from '../contracts/sql.ts';
import { listClaims } from './claims.ts';
import { getTask } from './plan.ts';

export class StateError extends Data.TaggedError('StateError')<{ readonly uri: string; readonly cause: unknown }> {}

export type McpEngine = Pick<RuntimeEngine, 'toolCatalog' | 'runTool' | 'abandonTool' | 'read' | 'write'> & {
  readonly turn?: RuntimeEngine['turn'];
};

/** `catalog` reshapes the tools an agent is shown, for a CLI that declares only part of a long list (Antigravity). */
export type Target = {
  readonly engine: McpEngine;
  readonly db: Database;
  readonly conversationId: number;
  readonly catalog?: (tools: readonly ToolSpec[]) => ToolSpec[] | Promise<ToolSpec[]>;
  /** Custom server instructions returned by `initialize` (defaults to Lumen's research-tools prompt). */
  readonly instructions?: string;
  /** Whether workspace `lumen://state/*` resources are advertised and readable (defaults to `true`). */
  readonly resources?: boolean;
};

const KNOWLEDGE = 'lumen://state/knowledge';
export const RESOURCES = [
  {
    uri: 'lumen://state/task',
    name: 'task',
    description: 'Your research task, its objective and the state of each required variable.',
  },
  { uri: KNOWLEDGE, name: 'knowledge', description: 'The newest claims in this workspace, with ids to cite.' },
  { uri: 'lumen://state/agent', name: 'agent', description: 'Your mode, notebook, kernel and assigned task or idea.' },
].map((r) => ({ ...r, mimeType: 'text/markdown' }));

const task = ({ engine, db, conversationId }: Target) =>
  Effect.gen(function* () {
    const agent = yield* Effect.promise(() => engine.read('lumen.agent-state', conversationId));
    const t = agent?.task ? yield* Effect.promise(() => getTask(db, agent.task!)) : undefined;
    if (!t) return 'No research task is assigned to you.';
    const vars = t.variables.map(
      (v) => `- ${v.name}: ${v.state}${v.capture ? ` (${v.capture})` : ''}${v.reason ? `, ${v.reason}` : ''}`,
    );
    return [
      `# ${t.id} ${t.title}`,
      `Status: ${t.status}`,
      '',
      t.objective,
      '',
      '## Required variables',
      ...(vars.length ? vars : ['none']),
    ].join('\n');
  });

// Kept in the transcript, so the ids it hands a vendor agent count as returned in this chat (goals/numbers.ts).
// A chat the person set to run without workspace knowledge (knowledge.context) gets none here either.
const blind = (db: Database, conversationId: number) =>
  db.get('SELECT 1 AS hit FROM lm_knowledge_blind WHERE conversation = ?', conversationId).then(
    (row) => row !== undefined,
    () => false,
  );
const knowledge = ({ db, engine, conversationId }: Target) =>
  Effect.promise(async () => ((await blind(db, conversationId)) ? undefined : await listClaims(db, 20))).pipe(
    Effect.map((claims) =>
      !claims
        ? 'This chat runs without workspace knowledge.'
        : claims.items.length
          ? [
              '# Newest claims',
              ...claims.items.map((c) => `- [[claim:${c.id}]] ${c.kind}, ${c.review}: ${c.statement}`),
            ].join('\n')
          : 'No claims yet.',
    ),
    Effect.tap((text) =>
      Effect.promise(() =>
        engine
          .write(conversationId, {
            kind: 'lumen.acp',
            data: { kind: 'tool', text, toolCallId: null, title: `Read ${KNOWLEDGE}`, status: 'completed' },
          })
          .catch(() => {}),
      ),
    ),
  );

const agent = ({ engine, conversationId }: Target) =>
  Effect.promise(() => engine.read('lumen.agent-state', conversationId)).pipe(
    Effect.map((a) =>
      a
        ? [
            `Mode: ${a.mode}`,
            `Notebook: ${a.notebook ?? 'none'}`,
            `Kernel: ${a.kernel ?? 'none'}`,
            `Task: ${a.task ?? 'none'}`,
            `Idea: ${a.idea ?? 'none'}`,
          ].join('\n')
        : 'No agent state.',
    ),
  );

const readers = new Map<string, (target: Target) => Effect.Effect<string>>([
  ['lumen://state/task', task],
  [KNOWLEDGE, knowledge],
  ['lumen://state/agent', agent],
]);

export const readResource = (target: Target, uri: string) => {
  const read = readers.get(uri);
  return read
    ? read(target).pipe(
        Effect.catchDefect((cause) => Effect.fail(new StateError({ uri, cause }))),
        Effect.map((text) => ({ contents: [{ uri, mimeType: 'text/markdown', text }] })),
      )
    : Effect.fail(new StateError({ uri, cause: 'unknown resource' }));
};
