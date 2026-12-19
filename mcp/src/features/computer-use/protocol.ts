import { isJsonObject, type Json } from '../../contracts/json.ts';

export type ForegroundState = {
  readonly active: boolean;
  readonly targetApp?: string;
  readonly bundleId?: string;
  readonly action?: string;
};

/** Exact NDJSON stdio RPC methods spoken by the `computah` helper. */
export const HELPER_METHODS = [
  'status',
  'displays',
  'create_display',
  'remove_display',
  'apps',
  'windows',
  'watch',
  'unwatch',
  'start',
  'stop',
  'keepalive',
  'observe',
  'read_text',
  'act',
  'preview',
  'foreground',
  'end_foreground',
  'health',
  'shutdown',
] as const;

export type HelperMethod = (typeof HELPER_METHODS)[number];

export type WindowId = number | string;

const MAX_U64 = 18446744073709551615n;
const MAX_SAFE_WINDOW_ID = BigInt(Number.MAX_SAFE_INTEGER);

export function readWindowId(value: Json | undefined): WindowId | undefined {
  if (typeof value === 'number') return Number.isSafeInteger(value) && value > 0 ? value : undefined;
  if (typeof value !== 'string' || !/^[1-9][0-9]{0,19}$/.test(value)) return undefined;
  const n = BigInt(value);
  if (n > MAX_U64) return undefined;
  return n <= MAX_SAFE_WINDOW_ID ? Number(n) : value;
}

export type Permission = 'granted' | 'missing' | 'not-checked' | 'unsupported';

const EVIDENCE_KINDS = [
  'value_readback',
  'checked_flipped',
  'focus_changed',
  'window_opened',
  'window_state_changed',
  'menu_opened',
  'tree_mutated',
  'selection_changed',
  'scroll_changed',
  'url_changed',
  'tree_diff',
] as const;

type EvidenceKind = (typeof EVIDENCE_KINDS)[number];
const isEvidenceKind = memberOf(EVIDENCE_KINDS);

type ReceiptEvidence = {
  readonly kind: EvidenceKind;
  readonly detail: string;
};

const REFUSAL_CODES = [
  'stale_snapshot',
  'stale_element',
  'window_moved',
  'user_active',
  'human_activity_yield',
  'background_unavailable',
  'surface_identity_unproven',
  'blocked_app',
  'secure_input',
  'secure_input_active',
  'password_field',
  'lease_revoked',
  'screen_locked',
  'blocked_key_chord',
  'sensitive_field',
  'title_bar_click',
  'covered_target',
  'app_identity_changed',
  'permission_denied',
  'unsupported_platform',
  'foreground_busy',
  'invalid_coordinate',
  'invalid_action',
  'blocked',
] as const;

type RefusalCode = (typeof REFUSAL_CODES)[number];
const isRefusalCode = memberOf(REFUSAL_CODES);

type Settlement = { status: 'quiet' | 'timed_out' | 'closed' | 'unavailable'; changes: WindowChange[]; waited_ms: number };
export type ActionReceipt = { readonly snapshot_id?: string; readonly summary?: string; readonly settle?: Settlement } & (
  | { readonly effect: 'confirmed'; readonly evidence: ReceiptEvidence }
  | { readonly effect: 'partial'; readonly delivered_count: number; readonly total_count?: number }
  | { readonly effect: 'unverifiable'; readonly deliveryUncertain?: true }
  | { readonly effect: 'suspected_noop' }
  | { readonly effect: 'refused'; readonly reason: string; readonly code?: RefusalCode }
);

type ReceiptValidationResult =
  | { readonly ok: true; readonly receipt: ActionReceipt }
  | { readonly ok: false; readonly reason: string };

type JsonObject = { readonly [key: string]: Json | undefined };

const asJsonObject = (raw: Json | undefined): JsonObject | undefined => (isJsonObject(raw) ? raw : undefined);

function memberOf<T extends string>(values: readonly T[]) {
  const set = new Set<string>(values);
  return (value: Json | undefined): value is T => typeof value === 'string' && set.has(value);
}

function readOptionalNonEmptyString(obj: JsonObject, key: string): string | undefined {
  const value = obj[key];
  return typeof value === 'string' && value.trim().length > 0 ? value : undefined;
}

function parseSingleEvidence(raw: Json | undefined): ReceiptEvidence | undefined {
  const obj = asJsonObject(raw);
  if (!obj || !isEvidenceKind(obj.kind)) return undefined;
  let detail = readOptionalNonEmptyString(obj, 'detail');
  if (!detail) {
    const parts = Object.entries(obj).flatMap(([key, val]) =>
      key !== 'kind' && (typeof val === 'string' || typeof val === 'number' || typeof val === 'boolean')
        ? [`${key}=${String(val)}`]
        : [],
    );
    detail = parts.length > 0 ? parts.join(', ') : obj.kind === 'focus_changed' ? 'focus changed' : undefined;
  }
  return detail ? { kind: obj.kind, detail } : undefined;
}

function parseEvidence(raw: Json | undefined): ReceiptEvidence | undefined {
  const items = Array.isArray(raw) ? raw : [raw];
  if (items.length === 0) return undefined;
  const parsed: ReceiptEvidence[] = [];
  for (const item of items) {
    const one = parseSingleEvidence(item);
    if (!one) return undefined;
    parsed.push(one);
  }
  const first = parsed[0]!;
  return parsed.length === 1
    ? first
    : { kind: first.kind, detail: parsed.map((e) => `${e.kind}(${e.detail})`).join('; ') };
}

/**
 * Schema-validates every action receipt returned by the computer-use helper:
 * - Rejects `confirmed` without non-empty `evidence` (`{ kind, detail }`).
 * - Rejects `partial` without positive integer `delivered_count` (and rejects `delivered_count >= total_count`).
 * - Rejects `refused` without non-empty `reason`.
 */
export function validateActionReceipt(raw: Json | undefined): ReceiptValidationResult {
  const fail = (reason: string): ReceiptValidationResult => ({ ok: false, reason });
  const obj = asJsonObject(raw);
  if (!obj) return fail('Action receipt must be a JSON object.');

  const snapshotId = readOptionalNonEmptyString(obj, 'snapshot_id');
  const summary = readOptionalNonEmptyString(obj, 'summary') ?? readOptionalNonEmptyString(obj, 'reason');
  let settle: Settlement | undefined;
  if (obj.settle !== undefined) {
    const { status, changes, waited_ms } = asJsonObject(obj.settle) ?? {};
    if (!isSettleStatus(status) || !Array.isArray(changes) || !changes.every(isWindowChange)
        || typeof waited_ms !== 'number' || !Number.isSafeInteger(waited_ms) || waited_ms < 0)
      return fail('Invalid window settlement.');
    settle = { status, changes, waited_ms };
  }
  const common = {
    ...(settle ? { settle } : {}),
    ...(snapshotId !== undefined ? { snapshot_id: snapshotId } : {}),
    ...(summary !== undefined ? { summary } : {}),
  };

  switch (obj.effect) {
    case 'confirmed': {
      const evidence = parseEvidence(obj.evidence);
      if (!evidence) {
        return fail('Protocol violation: receipt with effect "confirmed" must include non-empty typed evidence.');
      }
      return { ok: true, receipt: { effect: 'confirmed', evidence, ...common } };
    }
    case 'partial': {
      const delivered = obj.delivered_count;
      if (typeof delivered !== 'number' || !Number.isInteger(delivered) || delivered < 1) {
        return fail('Protocol violation: receipt with effect "partial" must include positive integer delivered_count.');
      }
      const total = obj.total_count;
      if (total !== undefined && (typeof total !== 'number' || !Number.isInteger(total) || total <= delivered)) {
        return fail('Protocol violation: partial receipt total_count must be an integer greater than delivered_count.');
      }
      return {
        ok: true,
        receipt: {
          effect: 'partial',
          delivered_count: delivered,
          ...(total !== undefined ? { total_count: total } : {}),
          ...common,
        },
      };
    }
    case 'unverifiable':
    case 'suspected_noop':
      return {
        ok: true,
        receipt: {
          effect: obj.effect,
          ...(obj.effect === 'unverifiable' && obj.delivery_uncertain === true
            ? { deliveryUncertain: true as const }
            : {}),
          ...common,
        },
      };
    case 'refused': {
      const reason = readOptionalNonEmptyString(obj, 'reason');
      if (!reason) {
        return fail('Protocol violation: receipt with effect "refused" must include a non-empty reason.');
      }
      const code = obj.code;
      if (code !== undefined && !isRefusalCode(code)) {
        return fail('Protocol violation: refused receipt contains an unknown refusal code.');
      }
      return {
        ok: true,
        receipt: {
          effect: 'refused',
          reason,
          ...(code !== undefined ? { code } : {}),
          ...(snapshotId !== undefined ? { snapshot_id: snapshotId } : {}),
        },
      };
    }
    default:
      return fail(`Protocol violation: unsupported receipt effect "${String(obj.effect)}".`);
  }
}

export type HelperRequest = {
  readonly request_id: string;
  readonly method: HelperMethod;
  readonly params?: { readonly [key: string]: Json };
};

const WINDOW_CHANGES = ['modal', 'closed', 'unavailable', 'focus', 'bounds', 'title', 'frame'] as const;
export type WindowChange = (typeof WINDOW_CHANGES)[number];
const isWindowChange = memberOf(WINDOW_CHANGES);
const isSettleStatus = memberOf(['quiet', 'timed_out', 'closed', 'unavailable'] as const);

const PUSH_EVENTS = ['window_changed', 'foreground_ended', 'lease_stopped', 'shutdown_ack'] as const;

export type HelperPushEventKind = (typeof PUSH_EVENTS)[number];

const isPushEvent = memberOf(PUSH_EVENTS);

export type HelperPushEvent = {
  readonly type: 'event';
  readonly event: HelperPushEventKind;
  readonly window_id?: WindowId;
  readonly change?: WindowChange;
  readonly lease_id?: string;
  readonly foreground_id?: string;
  readonly reason?: string;
};

export function parseHelperPushEvent(raw: Json | undefined): HelperPushEvent | undefined {
  const obj = asJsonObject(raw);
  if (!obj || obj.type !== 'event' || !isPushEvent(obj.event)) return undefined;
  const leaseId = readOptionalNonEmptyString(obj, 'lease_id');
  if (obj.event === 'window_changed') {
    const window_id = readWindowId(obj.window_id);
    if (!leaseId || window_id === undefined || !isWindowChange(obj.change)) return undefined;
    return { type: 'event', event: obj.event, lease_id: leaseId, window_id, change: obj.change };
  }
  const foregroundId = readOptionalNonEmptyString(obj, 'foreground_id');
  const reason = readOptionalNonEmptyString(obj, 'reason');
  return {
    type: 'event',
    event: obj.event,
    ...(leaseId !== undefined ? { lease_id: leaseId } : {}),
    ...(foregroundId !== undefined ? { foreground_id: foregroundId } : {}),
    ...(reason !== undefined ? { reason } : {}),
  };
}
