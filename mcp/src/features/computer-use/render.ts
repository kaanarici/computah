import { isDeepStrictEqual } from 'node:util';
import type { Json } from '../../contracts/json.ts';
import type { AppInfo, Node, Surface, Tree } from './driver.ts';
import { plain } from './policy.ts';
import { cellsBeyond, sheetName, sheetStrip } from './sheets.ts';

export type RecordedRead = {
  readonly text: string;
  readonly details: { readonly [key: string]: Json };
};

export const describeNode = (n: Pick<Node, 'role' | 'label'>) => `${n.role} “${plain(n.label, 60)}”`;

export const describeTarget = (
  n: Node | undefined,
  pt: { readonly x: number; readonly y: number } | undefined,
  app: AppInfo,
) =>
  n ? describeNode(n) : pt ? `(${Math.round(pt.x)}, ${Math.round(pt.y)}) in ${plain(app.name, 40)}` : plain(app.name, 40);

function rewriteDiffRefs(markdown: string, id: string, nodes: ReadonlyMap<string, Node>): string {
  const byRawId = new Map<string, string>();
  for (const [e, n] of nodes) byRawId.set(n.id, `@${id}:${e}`);
  return markdown.replace(/^(\s*(?:[-+~]\s*)?)\[(\d+)\]/gm, (full, prefix: string, num: string) => {
    const mapped = byRawId.get(num);
    return mapped ? `${prefix}[${mapped}]` : full;
  });
}

function formatFocusedFooter(
  id: string,
  entries: Iterable<readonly [string, Node]>,
  scrub: (s: string) => string,
): string | undefined {
  let focused: readonly [string, Node] | undefined;
  for (const entry of entries) {
    if (entry[1].flags?.includes('focused')) focused = entry;
  }
  if (!focused) return undefined;
  const [e, n] = focused;
  const label = scrub(plain(n.label, 80));
  return label ? `Focused UI element: [@${id}:${e}] ${n.role} “${label}”` : `Focused UI element: [@${id}:${e}] ${n.role}`;
}

function formatReadNodeLine(id: string, e: string, n: Node, scrub: (s: string) => string): string {
  const ax = /^AX[A-Z]\w+$/.test(n.role);
  const indent = (ax ? ' ' : '  ').repeat(Math.min(n.depth, 16));
  const cleanLabel = scrub(plain(n.label, 240));
  const secret = n.secure || n.sensitive;
  const value = !secret && n.value ? scrub(plain(n.value, 1200)) : '';
  const staticText = n.role === 'AXStaticText' || n.role === 'static_text';
  const displayLabel = cleanLabel || (staticText ? value : '');
  const valPart = secret ? ' (secret, hidden)' : value && (!staticText || value !== displayLabel) ? `=${JSON.stringify(value)}` : '';
  const flagPart = n.flags && n.flags.length > 0 ? ` (${n.flags.join(',')})` : '';
  const scPart = n.shortcut ? ` [${plain(n.shortcut, 24)}]` : '';
  const ref = `@${id}:${e}`;
  // Quoted text immediately after a ref denotes AXStaticText. Other AX
  // roles abut the bracket, leaving legacy and non-AX lines unambiguous.
  const role = n.role === 'AXStaticText' && displayLabel ? '' : ax ? n.role.slice(2) : ' ' + n.role;
  const label = displayLabel ? (role ? ' ' : '') + JSON.stringify(displayLabel) : '';
  return `${indent}[${ref}]${role}${label}${valPart}${flagPart}${scPart}`;
}

export function renderTree(
  id: string, app: AppInfo, surface: Surface, t: Tree, nodes: ReadonlyMap<string, Node>, scrub: (text: string) => string,
  recovery?: { nodes?: ReadonlyMap<string, Node>; target: Node; verb: string },
): RecordedRead {
  const window = t.windowId === undefined ? '' : surface === 'window' ? ` ${t.windowId}` : ` window ${t.windowId}`;
  const header = `${app.name} ${surface}${window} ${JSON.stringify(scrub(plain(t.title, 80)))} @${id} · Untrusted app data`;
  const budget = 32_768;
  const notice = '\n[Tree incomplete. Scroll to view more or narrow with { query: "..." }.]';
  let partial = t.truncated === true || t.traversalComplete === false;
  // Keep every new, changed, focused or matching control. Never condense partial
  // observations, menus or a tree that lost rows. Structured nodes stay complete.
  const isFullMode = t.outputMode === undefined || t.outputMode === 'full' || t.outputMode === 'full_fallback';
  const compact = recovery?.nodes && nodes.size >= recovery.nodes.size &&
    !t.nodes.some(n => n.role === 'AXWebArea') &&
    t.nodes.some(n => n.role === recovery.target.role && n.label === recovery.target.label);
  let omitted = 0;
  const strip = surface === 'window' && t.rootKind !== 'menu' && t.outputMode !== 'query_projection'
    ? sheetStrip(app, t.totalNodes !== undefined && t.totalNodes < t.nodes.length ? t.nodes.slice(0, t.totalNodes) : t.nodes)
    : undefined;
  function* observationLines(): Generator<string> {
    if (surface === 'menu' || (surface === 'window' && t.rootKind === 'menu')) {
      yield 'Only the open menu is shown. Click an item to choose it, or press Escape to close the menu.';
    }
    if (strip) {
      const tabs = new Set(strip.tabs);
      const entries: string[] = [];
      for (const [e, n] of nodes) {
        if (tabs.has(n)) entries.push(`[@${id}:${e}] ${sheetName(n, scrub)}${strip.active === n ? ' (active)' : ''}`);
      }
      const beyond = cellsBeyond(nodes.values());
      if (beyond) entries.push(beyond);
      // Keep large inventories within the same line-by-line observation budget.
      const heading = strip.active ? 'Sheets' : 'Sheets (active unknown)';
      for (let i = 0; i < entries.length; i += 12) yield heading + ': ' + entries.slice(i, i + 12).join(' · ');
    }
    if (t.outputMode === 'unchanged') {
      yield 'No changes in the accessibility tree.';
      return;
    }
    if ((t.outputMode === 'diff' || t.outputMode === 'query_projection') && t.treeMarkdown) {
      yield* scrub(rewriteDiffRefs(t.treeMarkdown, id, nodes)).split('\n');
      return;
    }
    let count = 0;
    const maxShown = Math.min(t.shownNodes ?? nodes.size, t.totalNodes ?? nodes.size);
    for (const [e, n] of nodes) {
      if (count >= maxShown) {
        if (t.shownNodes !== undefined && t.shownNodes < (t.totalNodes ?? nodes.size)) partial = true;
        break;
      }
      count++;
      const old = compact && recovery.nodes?.get(e);
      if (old && (t.nodes[count]?.depth ?? 0) <= n.depth && !n.flags?.includes('focused') &&
        !n.flags?.includes('selected') && !/menuitem|option|combobox|popupbutton/i.test(n.role) &&
        !(n.role === recovery.target.role && n.label === recovery.target.label) &&
        old.pin?.elementToken === n.pin?.elementToken && isDeepStrictEqual({ ...old, pin: undefined }, { ...n, pin: undefined })) {
        omitted++;
        continue;
      }
      yield formatReadNodeLine(id, e, n, scrub);
    }
  }
  const fullLimit = t.totalNodes !== undefined ? Math.min(nodes.size, t.totalNodes) : nodes.size;
  const observedFullEntries: Array<readonly [string, Node]> = [];
  if (isFullMode) {
    let seen = 0;
    for (const entry of nodes) {
      if (seen++ >= fullLimit) break;
      observedFullEntries.push(entry);
    }
  }
  const precomputedFooter = isFullMode ? formatFocusedFooter(id, observedFullEntries, scrub) : undefined;
  const lines: string[] = [];
  const displayed = new Set<string>();
  let bytes =
    (recovery ? 256 : 0) + Buffer.byteLength(header) +
    1 +
    Buffer.byteLength(notice) +
    (precomputedFooter ? Buffer.byteLength(precomputedFooter) + 1 : 0);
  for (const line of observationLines()) {
    bytes += Buffer.byteLength(line) + (lines.length ? 1 : 0);
    if (bytes > budget) {
      partial = true;
      break;
    }
    lines.push(line);
    const ref = /^\s*(?:[-+~]\s*)?\[@[a-f0-9]+:(e\d+)\]/.exec(line)?.[1];
    if (!isFullMode && ref && nodes.has(ref)) displayed.add(ref);
  }
  // An empty partial tree carries the helper's reason (e.g. the app needs a restart to expose one).
  const reason = !lines.length && !nodes.size && partial && t.outputMode?.startsWith('full') ? t.treeMarkdown : undefined;
  let body = reason ? scrub(reason) : lines.join('\n') || (partial ? '(no elements shown)' : '(nothing here)');
  if (omitted) {
    body = `[${omitted} unchanged rows omitted. Use app.read({ disableDiffing: true }) for all refs.]` + (lines.length ? '\n' + body : '');
  }
  if (partial && !reason && !body.includes('[Tree incomplete')) body += notice;
  const focusedFooter = reason
    ? undefined
    : isFullMode
      ? precomputedFooter
      : formatFocusedFooter(
          id,
          [...displayed].map((e) => [e, nodes.get(e)!] as const),
          scrub,
        );
  if (
    focusedFooter &&
    !body.includes('Focused UI element:') &&
    (isFullMode || Buffer.byteLength(header) + 1 + Buffer.byteLength(body) + 1 + Buffer.byteLength(focusedFooter) <= budget)
  ) {
    body += `\n${focusedFooter}`;
  }

  if (isFullMode) {
    for (const [key] of observedFullEntries) displayed.add(key);
  }
  const structuredNodes: Json[] = [...displayed].map((e) => {
    const n = nodes.get(e)!;
    return {
      ref: `@${id}:${e}`,
      role: n.role,
      label: scrub(plain(n.label, 240)),
      depth: n.depth,
      ...(n.secure || n.sensitive
        ? { value: '[redacted]', secure: true }
        : n.value !== undefined
          ? { value: scrub(plain(n.value, 1200)) }
          : {}),
      ...(n.flags && n.flags.length > 0 ? { flags: [...n.flags] } : {}),
      verbs: [...n.verbs],
      ...(n.secondaryActions && n.secondaryActions.length > 0 ? { secondaryActions: [...n.secondaryActions] } : {}),
      ...(n.shortcut ? { shortcut: plain(n.shortcut, 32) } : {}),
      ...(n.bounds ? { bounds: { ...n.bounds } } : {}),
    };
  });

  if (recovery?.target.role === 'AXPopUpButton' && ['click', 'expand'].includes(recovery.verb) && !partial && isFullMode) {
    const matches = observedFullEntries.filter(([, n]) => n.role === recovery.target.role &&
      n.label === recovery.target.label && n.verbs.includes('select') && !n.sensitive && !n.secure);
    const match = matches.length === 1 ? matches[0] : undefined;
    if (match && match[1].value === recovery.target.value && match[1].id === recovery.target.id &&
        match[1].pin?.elementToken === recovery.target.pin?.elementToken) {
      body = `Verify control and value, then app.select("@${id}:${match[0]}", option).\n${body}`;
    }
  }
  return {
    text: `${header}\n${body}`,
    details: {
      readId: id,
      app: app.id,
      surface,
      title: scrub(plain(t.title, 80)),
      ...(t.windowId !== undefined ? { windowId: t.windowId } : {}),
      outputMode: t.outputMode ?? 'full',
      truncated: partial,
      nodes: structuredNodes,
    },
  };
}
