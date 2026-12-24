import type { AppInfo, Node } from './driver.ts';
import { stripPidSuffix } from './apps.ts';
import { plain } from './policy.ts';

const tabGroups = new Set(['AXTabGroup', 'AXTabBar', 'AXRadioGroup', 'tab_group', 'page tab list']);
const tabRoles = new Set(['AXRadioButton', 'AXTab', 'tab', 'page tab']);
const sheetGroup = (n?: Node) => /\b(?:work)?sheets?\b/i.test(n?.label ?? '');

export function sheetName(tab: Node, scrub: (s: string) => string) {
  return JSON.stringify(scrub(plain(tab.label, 240)));
}

// AX can flatten the tab strip into the window. UIA also exposes the ribbon as tabs.
// Prefer an identified sheet strip and never combine separate groups.
export function sheetStrip(app: AppInfo, nodes: Iterable<Node>) {
  const id = stripPidSuffix(app.id).toLowerCase();
  const calc = /^(org\.libreoffice\.script|libreoffice(-calc)?|soffice(\.bin|\.exe)?)$/.test(id);
  const numbers = /^com\.apple\.(iwork\.)?numbers$/.test(id);
  if (!calc && !numbers && id !== 'excel.exe' && id !== 'com.microsoft.excel') return;

  const ancestors: Node[] = [];
  const groups = new Map<Node | undefined, Node[]>();
  const grids = new Set<string>();
  for (const node of nodes) {
    // A tabbed dialog, such as Format Cells, has no worksheets.
    if (!groups.size && !ancestors.length && /dialog/i.test(node.role)) return;
    while (ancestors.length && ancestors.at(-1)!.depth >= node.depth) ancestors.pop();
    const parent = ancestors.findLast(n => tabGroups.has(n.role)) ?? ancestors.at(-1);
    ancestors.push(node);
    if (node.secure || node.sensitive || !node.label.trim()) continue;
    if (calc && (node.role === 'AXTable' || node.role === 'AXGrid')) grids.add(node.label);
    if (!tabRoles.has(node.role) && !(numbers && node.role === 'AXButton' &&
      (sheetGroup(parent) || parent?.role === 'AXTabBar' || parent?.role === 'AXTabGroup'))) continue;
    if (/\bribbon\b/i.test(parent?.label ?? '') || (parent?.role === 'AXToolbar' && !numbers)) continue;
    const group = groups.get(parent) ?? [];
    group.push(node);
    groups.set(parent, group);
  }

  const candidates = [...groups].filter(([parent, tabs]) => sheetGroup(parent) ||
    tabGroups.has(parent?.role ?? '') || numbers || tabs.some(n => n.role !== 'AXRadioButton' || grids.has(n.label)) ||
    (calc && /\bcalc\b/i.test(parent?.label ?? '')));
  const named = candidates.filter(([parent]) => sheetGroup(parent));
  const choices = named.length ? named : candidates;
  if (choices.length !== 1) return;
  const tabs = choices[0]![1];
  const selected = tabs.filter(n => n.flags?.some(f => f === 'selected' || f === 'checked'));
  // Calc can omit selection flags but expose the active worksheet as a named grid.
  const matches = selected.length ? selected : tabs.filter(n => grids.has(n.label) && !n.flags?.includes('unchecked'));
  return { tabs, active: matches.length === 1 ? matches[0] : undefined };
}

const columnNumber = (name: string) => [...name].reduce((n, c) => n * 26 + c.charCodeAt(0) - 64, 0);
const columnName = (n: number): string => n > 0 ? columnName(Math.floor((n - 1) / 26)) + String.fromCharCode(65 + (n - 1) % 26) : '';

/**
 * Spreadsheets give accessibility only the cells on screen. Say so when the data runs up to the edge, or an agent takes
 * the part it sees for the whole sheet: one overwrote a row whose "do not alter" note was a few columns further on.
 */
export function cellsBeyond(nodes: Iterable<Node>): string {
  const cells: { column: number; row: number; filled: boolean }[] = [];
  for (const { role, label, value } of nodes) {
    const at = /text ?field|cell|data ?item/i.test(role) && /^([A-Z]{1,3})([1-9]\d{0,6})$/.exec(label);
    if (at) cells.push({ column: columnNumber(at[1]!), row: Number(at[2]), filled: !!value?.trim() });
  }
  if (cells.length < 4) return '';
  const columns = cells.map(c => c.column), rows = cells.map(c => c.row);
  const [left, right, top, bottom] = [Math.min(...columns), Math.max(...columns), Math.min(...rows), Math.max(...rows)];
  const more = [
    ...(cells.some(c => c.column === right && c.filled) ? [columnName(right + 1) + top] : []),
    ...(cells.some(c => c.row === bottom && c.filled) ? [columnName(left) + (bottom + 1)] : []),
  ];
  const shown = `Only ${columnName(left)}${top}:${columnName(right)}${bottom} is on screen and listed.`;
  return more.length ? `${shown} The data reaches the edge: jump to ${more.join(' and ')} and read again before editing.` : '';
}
