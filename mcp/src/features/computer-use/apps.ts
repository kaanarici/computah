import type { AppInfo } from './driver.ts';
import { normalizeAppId } from './policy.ts';

const stripAppSuffix = (raw: string) => raw.replace(/#\d+$/, '').replace(/\.(?:app|exe)$/i, '');
const stripWindowTitleDisambiguator = (raw: string) => {
  const idx = raw.indexOf(' — ');
  return idx > 0 ? raw.slice(0, idx).trim() : raw;
};
const stripLinuxAppSuffix = (raw: string) => raw.replace(/(?:[-_](?:browser|desktop)|\s+web\s+browser)$/i, '').trim();
const GENERIC_RUNTIME_STEMS = new Set(['electron', 'python', 'python2', 'python3', 'java', 'javaw', 'node']);
const isGenericRuntimeAppId = (idStem: string, idTail: string | undefined) =>
  GENERIC_RUNTIME_STEMS.has(idStem) || (idTail !== undefined && GENERIC_RUNTIME_STEMS.has(idTail));
const bundleTail = (id: string) => {
  const dot = id.lastIndexOf('.');
  return dot > 0 && dot < id.length - 1 ? id.slice(dot + 1) : undefined;
};

function matchesAppList(
  app: Pick<AppInfo, 'id' | 'name'>,
  list: readonly string[],
  mode: 'allow' | 'deny',
): boolean {
  if (list.length === 0) return false;
  const idNorm = normalizeAppId(app.id);
  const nameNorm = normalizeAppId(app.name);
  const idBase = idNorm.replace(/#\d+$/, '');
  const idStem = stripAppSuffix(idBase);
  const idTail = bundleTail(idStem);
  const idWords = normalizeAppWords(idStem);
  const idBare = normalizeAppWords(stripLinuxAppSuffix(idStem));
  const nameStem = stripAppSuffix(nameNorm);
  const nameWords = normalizeAppWords(nameStem);
  const nameBare = normalizeAppWords(stripLinuxAppSuffix(nameStem));
  const nameBase = stripAppSuffix(stripWindowTitleDisambiguator(nameNorm));
  const nameBaseWords = normalizeAppWords(nameBase);
  const genericRuntime = isGenericRuntimeAppId(idStem, idTail);

  for (const entry of list) {
    const want = normalizeAppId(entry);
    if (!want) continue;
    const wantBase = want.replace(/#\d+$/, '');
    const wantStem = stripAppSuffix(wantBase);
    const wantWords = normalizeAppWords(wantStem);
    if (
      want === idNorm ||
      wantBase === idBase ||
      wantStem === idStem ||
      (wantWords.length >= 2 && (wantWords === idWords || wantWords === idBare))
    ) {
      return true;
    }
    if (!want.includes('.') && wantStem.length >= 2 && idTail !== undefined && idTail === wantStem) return true;
    // On `--deny-app`, match full and disambiguator-stripped names; on `--app`, never let generic
    // runtime hosts (Python/Electron/Java/Node) spoof an allowed app via untrusted window titles.
    if (
      (mode === 'deny' || !genericRuntime) &&
      (want === nameNorm ||
        wantStem === nameStem ||
        (mode === 'deny' && wantStem === nameBase) ||
        (wantWords.length >= 2 &&
          (wantWords === nameWords || wantWords === nameBare || (mode === 'deny' && wantWords === nameBaseWords))))
    ) {
      return true;
    }
  }
  return false;
}

/**
 * Exact, non-substring allowlist matcher across macOS display names/bundle IDs, Linux app IDs, and Windows exe names.
 * When `allowedApps` is `undefined`, every app is allowed by the allowlist (the safety floor still applies).
 * When `allowedApps` is an empty array, no app matches (fail closed).
 */
export function matchesAllowedApp(
  app: Pick<AppInfo, 'id' | 'name'>,
  allowedApps: readonly string[] | undefined,
): boolean {
  return allowedApps === undefined || matchesAppList(app, allowedApps, 'allow');
}

export function isAppPermitted(
  app: Pick<AppInfo, 'id' | 'name'>,
  allowedApps: readonly string[] | undefined,
  deniedApps: readonly string[] | undefined,
): boolean {
  if (deniedApps && matchesAppList(app, deniedApps, 'deny')) return false;
  return matchesAllowedApp(app, allowedApps);
}

export function stripPidSuffix(id: string): string {
  const hash = id.lastIndexOf('#');
  return hash > 0 && /^\d+$/.test(id.slice(hash + 1)) ? id.slice(0, hash) : id;
}

const normalizeAppWords = (raw: string) => normalizeAppId(raw).replace(/[-_\s]+/g, ' ').trim();
const stripBinSuffix = (base: string) => base.replace(/\.(?:bin|exe)$/i, '');

export function matchRunningApp(
  all: readonly AppInfo[],
  wanted: string,
): AppInfo | { readonly ambiguous: readonly AppInfo[] } | undefined {
  const byId = all.find((a) => normalizeAppId(a.id) === wanted);
  if (byId) return byId;
  const pick = (match: (a: AppInfo) => boolean) => {
    const hits = all.filter(match);
    return hits.length > 1 ? { ambiguous: hits } : hits[0];
  };
  const exact =
    pick((a) => normalizeAppId(a.name) === wanted) ??
    pick((a) => {
      const base = stripPidSuffix(a.id);
      return normalizeAppId(base) === wanted || normalizeAppId(stripBinSuffix(base)) === wanted;
    });
  if (exact) return exact;
  const wantWords = normalizeAppWords(wanted);
  if (!wantWords) return;
  return pick((app) => {
    const base = stripPidSuffix(app.id);
    return normalizeAppWords(app.name) === wantWords ||
      normalizeAppWords(base) === wantWords ||
      normalizeAppWords(stripBinSuffix(base)) === wantWords;
  });
}

export class AppCatalog {
  readonly #known = new Map<string, AppInfo>();
  readonly #allow?: readonly string[];
  #deny?: readonly string[];
  #current?: { at: number; apps: readonly AppInfo[] };

  constructor(allow?: readonly string[], deny?: readonly string[]) {
    this.#allow = allow;
    this.#deny = deny;
  }

  addDeniedApps(apps: readonly string[] | undefined) {
    if (!apps || apps.length === 0) return;
    const merged = [...new Set([...(this.#deny ?? []), ...apps])];
    if (merged.length !== (this.#deny?.length ?? 0)) {
      this.#deny = merged;
      this.#current = undefined;
    }
  }

  get unrestricted() {
    return this.#allow === undefined && !this.#deny?.length;
  }

  private permits(app: AppInfo) {
    return isAppPermitted(app, this.#allow, this.#deny);
  }

  canDispatch(app: AppInfo) {
    const current = this.#known.get(normalizeAppId(app.id));
    return this.permits(app) && (!current || current === app || this.permits(current));
  }

  remember(app: AppInfo) {
    this.#known.set(normalizeAppId(app.id), app);
  }

  /** An app this session has seen running. The driver can reopen one it closed even when no launcher exists. */
  seen(wanted: string) {
    const hit = matchRunningApp([...this.#known.values()].filter((app) => this.permits(app)), wanted);
    return hit && !('ambiguous' in hit) ? hit : undefined;
  }

  refresh(all: readonly AppInfo[], at: number) {
    for (const app of all) this.remember(app);
    const apps = all.filter((app) => this.canDispatch(app));
    this.#current = { at, apps };
    return apps;
  }

  invalidate() {
    this.#current = undefined;
  }

  cached(wanted: string, now: number) {
    if (!this.#current || now - this.#current.at >= 2000) return;
    const hit = matchRunningApp(this.#current.apps, wanted);
    return hit && !('ambiguous' in hit) ? hit : undefined;
  }

  canonicalId(raw: string) {
    return this.seen(normalizeAppId(raw))?.id ?? raw.trim();
  }

  blocked(name: string) {
    if (!this.#allow && !this.#deny) return;
    if (this.#deny && matchesAppList({ id: name, name }, this.#deny, 'deny')) return name;
    for (const app of this.#known.values()) {
      if (matchesAppList(app, [name], 'allow') && !this.permits(app)) return app.name;
    }
  }
}
