import type { Node, Tree } from './driver.ts';

const QUIET_MS = 400;
/** A place still changing after this long is a clock or a ticker, not an answer on its way. */
const RESTLESS_MS = 2000;

const text = (n: Node) => (n.value || n.label).trim();
const working = (n: Node) => /busyindicator|progress/i.test(n.role) ||
  (/static|^(text|label|status|paragraph)$/i.test(n.role) && text(n).length <= 40 && /(…|\.\.\.)$/.test(text(n)));

/** Tells when a window has stopped changing. `before` holds the nodes the agent last saw. */
export class Stillness {
  readonly #known: Set<string>;
  /** First change by place in the tree: a page that redraws its clock gives the text a new id each time. */
  readonly #changes = new Map<number, number>();
  #last: string[] | undefined;
  #since = 0;

  constructor(before: Iterable<Node> = []) {
    this.#known = new Set([...before].filter(working).map(text));
  }

  still(tree: Tree, now: number): boolean {
    const next = tree.nodes.map(n => JSON.stringify([n.role, n.label, n.value, n.flags]));
    const last = this.#last;
    this.#last = next;
    let moved = !last;
    if (last) {
      let start = 0, tail = 0;
      const shared = Math.min(last.length, next.length);
      while (start < shared && last[start] === next[start]) start++;
      while (tail < shared - start && last.at(-1 - tail) === next.at(-1 - tail)) tail++;
      for (let i = start; i < Math.max(last.length, next.length) - tail; i++) {
        if (last.length === next.length && last[i] === next[i]) continue;
        const first = this.#changes.get(i) ?? now;
        this.#changes.set(i, first);
        moved ||= now - first < RESTLESS_MS;
      }
    }
    if (moved || tree.incompleteReason === 'web content still loading') this.#since = now;
    // "Loading…" or a spinner that this action brought up. Many at once are shortened titles in a list.
    const fresh = tree.nodes.filter(n => working(n) && !this.#known.has(text(n)));
    return now - this.#since >= QUIET_MS && (fresh.length === 0 || fresh.length > 2);
  }
}
