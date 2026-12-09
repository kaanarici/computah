export type WirePermissionState = 'granted' | 'denied' | 'not_determined' | 'unknown' | 'unsupported';
export type ControlPlaceKind = 'local' | 'remote';
export type ForegroundControl = {
  readonly active: boolean;
  readonly targetApp?: string;
  readonly bundleId?: string;
  readonly place?: string;
  readonly placeKind?: ControlPlaceKind;
  readonly conversation?: number;
  readonly action?: string;
};
import type { Json } from '../../contracts/json.ts';

/** Exact NDJSON stdio RPC methods spoken by the `computah` helper. */
export const HELPER_METHODS = [
  'status',
  'displays',
  'create_display',
  'remove_display',
  'apps',
  'windows',
  'start',
  'stop',
  'keepalive',
  'update_permissions',
  'observe',
  'act',
  'preview',
  'foreground',
  'end_foreground',
  'health',
  'shutdown',
] as const;

export type HelperMethod = (typeof HELPER_METHODS)[number];

export type PlaceKind = ControlPlaceKind;
export type ForegroundState = ForegroundControl;

export type WindowId = number | string;

export function readWindowId(value: Json | undefined): WindowId | undefined {
  if (typeof value === 'number') return Number.isSafeInteger(value) && value > 0 ? value : undefined;
  if (typeof value !== 'string' || !/^[1-9][0-9]{0,19}$/.test(value)) return undefined;
  const n = BigInt(value);
  if (n > 18446744073709551615n) return undefined;
  return n <= BigInt(Number.MAX_SAFE_INTEGER) ? Number(n) : value;
}

export type Permission = 'granted' | 'missing' | 'not-checked' | 'unsupported';

export function toWirePermission(value: Permission | WirePermissionState): WirePermissionState {
  if (value === 'granted') return 'granted';
  if (value === 'missing' || value === 'denied') return 'denied';
  if (value === 'unsupported') return 'unsupported';
  return 'unknown';
}

type EvidenceKind =
  | 'value_readback'
  | 'checked_flipped'
  | 'focus_changed'
  | 'window_opened'
  | 'window_state_changed'
  | 'menu_opened'
  | 'tree_mutated'
  | 'selection_changed'
  | 'scroll_changed'
  | 'url_changed'
  | 'tree_diff';

type ReceiptEvidence = {
  readonly kind: EvidenceKind;
  readonly detail: string;
};

type RefusalCode =
  | 'stale_snapshot'
  | 'stale_element'
  | 'window_moved'
  | 'user_active'
  | 'human_activity_yield'
  | 'background_unavailable'
  | 'surface_identity_unproven'
  | 'blocked_app'
  | 'secure_input'
  | 'secure_input_active'
  | 'password_field'
  | 'lease_revoked'
  | 'screen_locked'
  | 'non_replayable_write_failed'
  | 'blocked_key_chord'
  | 'sensitive_field'
  | 'title_bar_click'
  | 'covered_target'
  | 'app_identity_changed'
  | 'permission_denied'
  | 'unsupported_platform'
  | 'foreground_busy'
  | 'invalid_coordinate'
  | 'invalid_action'
  | 'blocked';

type ConfirmedReceipt = {
  readonly effect: 'confirmed';
  readonly evidence: ReceiptEvidence;
  readonly snapshot_id?: string;
  readonly summary?: string;
};

type PartialReceipt = {
  readonly effect: 'partial';
  readonly delivered_count: number;
  readonly total_count?: number;
  readonly snapshot_id?: string;
  readonly summary?: string;
};

type UnverifiableReceipt = {
  readonly effect: 'unverifiable';
  readonly snapshot_id?: string;
  readonly summary?: string;
  /** True when delivery itself was uncertain (RPC timeout or malformed helper reply), not a normal clean dispatch. */
  readonly deliveryUncertain?: true;
};

type SuspectedNoopReceipt = {
  readonly effect: 'suspected_noop';
  readonly snapshot_id?: string;
  readonly summary?: string;
};

type RefusedReceipt = {
  readonly effect: 'refused';
  readonly reason: string;
  readonly code?: RefusalCode;
  readonly snapshot_id?: string;
};

export type ActionReceipt =
  | ConfirmedReceipt
  | PartialReceipt
  | UnverifiableReceipt
  | SuspectedNoopReceipt
  | RefusedReceipt;

type ReceiptValidationResult =
  | { readonly ok: true; readonly receipt: ActionReceipt }
  | { readonly ok: false; readonly reason: string };

const EVIDENCE_KINDS: ReadonlySet<string> = new Set<EvidenceKind>([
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
]);

const REFUSAL_CODES: ReadonlySet<string> = new Set<RefusalCode>([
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
  'non_replayable_write_failed',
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
]);

type JsonObject = { readonly [key: string]: Json | undefined };

function asJsonObject(raw: Json | undefined): JsonObject | undefined {
  if (typeof raw !== 'object' || raw === null || Array.isArray(raw)) return undefined;
  return raw;
}

function readOptionalNonEmptyString(obj: JsonObject, key: string): string | undefined {
  const value = obj[key];
  return typeof value === 'string' && value.trim().length > 0 ? value : undefined;
}

function summarizeEvidenceItem(obj: JsonObject, kind: EvidenceKind): string | undefined {
  const detail = readOptionalNonEmptyString(obj, 'detail');
  if (detail) return detail;
  const parts: string[] = [];
  for (const [key, val] of Object.entries(obj)) {
    if (key === 'kind' || val === undefined || val === null) continue;
    if (typeof val === 'string' || typeof val === 'number' || typeof val === 'boolean') {
      parts.push(`${key}=${String(val)}`);
    }
  }
  return parts.length > 0 ? parts.join(', ') : kind === 'focus_changed' ? 'focus changed' : undefined;
}

function parseSingleEvidence(raw: Json | undefined): ReceiptEvidence | undefined {
  const obj = asJsonObject(raw);
  if (!obj) return undefined;
  const kind = obj.kind;
  if (typeof kind !== 'string' || !EVIDENCE_KINDS.has(kind)) return undefined;
  // SAFETY: `kind` was checked against `EVIDENCE_KINDS` directly above.
  const typedKind = kind as EvidenceKind;
  const detail = summarizeEvidenceItem(obj, typedKind);
  if (!detail) return undefined;
  return { kind: typedKind, detail };
}

function parseEvidence(raw: Json | undefined): ReceiptEvidence | undefined {
  if (Array.isArray(raw)) {
    if (raw.length === 0) return undefined;
    const parsed: ReceiptEvidence[] = [];
    for (const item of raw) {
      const one = parseSingleEvidence(item);
      if (!one) return undefined;
      parsed.push(one);
    }
    const first = parsed[0]!;
    if (parsed.length === 1) return first;
    return { kind: first.kind, detail: parsed.map((e) => `${e.kind}(${e.detail})`).join('; ') };
  }
  return parseSingleEvidence(raw);
}

/**
 * Schema-validates every action receipt returned by the computer-use helper:
 * - Rejects `confirmed` without non-empty `evidence` (`{ kind, detail }`).
 * - Rejects `partial` without positive integer `delivered_count` (and rejects `delivered_count >= total_count`).
 * - Rejects `refused` without non-empty `reason`.
 */
export function validateActionReceipt(raw: Json | undefined): ReceiptValidationResult {
  const obj = asJsonObject(raw);
  if (!obj) return { ok: false, reason: 'Action receipt must be a JSON object.' };
  const effect = obj.effect;
  const snapshotId = readOptionalNonEmptyString(obj, 'snapshot_id');
  const summary = readOptionalNonEmptyString(obj, 'summary') ?? readOptionalNonEmptyString(obj, 'reason');

  if (effect === 'confirmed') {
    const evidence = parseEvidence(obj.evidence);
    if (!evidence) {
      return {
        ok: false,
        reason: 'Protocol violation: receipt with effect "confirmed" must include non-empty typed evidence.',
      };
    }
    return {
      ok: true,
      receipt: {
        effect: 'confirmed',
        evidence,
        ...(snapshotId !== undefined ? { snapshot_id: snapshotId } : {}),
        ...(summary !== undefined ? { summary } : {}),
      },
    };
  }

  if (effect === 'partial') {
    const delivered = obj.delivered_count;
    if (typeof delivered !== 'number' || !Number.isInteger(delivered) || delivered < 1) {
      return {
        ok: false,
        reason: 'Protocol violation: receipt with effect "partial" must include positive integer delivered_count.',
      };
    }
    const total = obj.total_count;
    if (total !== undefined) {
      if (typeof total !== 'number' || !Number.isInteger(total) || total <= delivered) {
        return {
          ok: false,
          reason: 'Protocol violation: partial receipt total_count must be an integer greater than delivered_count.',
        };
      }
    }
    return {
      ok: true,
      receipt: {
        effect: 'partial',
        delivered_count: delivered,
        ...(typeof total === 'number' ? { total_count: total } : {}),
        ...(snapshotId !== undefined ? { snapshot_id: snapshotId } : {}),
        ...(summary !== undefined ? { summary } : {}),
      },
    };
  }

  if (effect === 'unverifiable' || effect === 'suspected_noop') {
    return {
      ok: true,
      receipt: {
        effect,
        ...(snapshotId !== undefined ? { snapshot_id: snapshotId } : {}),
        ...(summary !== undefined ? { summary } : {}),
      },
    };
  }

  if (effect === 'refused') {
    const reason = readOptionalNonEmptyString(obj, 'reason');
    if (!reason) {
      return {
        ok: false,
        reason: 'Protocol violation: receipt with effect "refused" must include a non-empty reason.',
      };
    }
    const rawCode = obj.code;
    if (rawCode !== undefined && (typeof rawCode !== 'string' || !REFUSAL_CODES.has(rawCode))) {
      return {
        ok: false,
        reason: 'Protocol violation: refused receipt contains an unknown refusal code.',
      };
    }
    // SAFETY: `rawCode` was validated against `REFUSAL_CODES` above when present.
    const code = rawCode as RefusalCode | undefined;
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

  return {
    ok: false,
    reason: `Protocol violation: unsupported receipt effect "${String(effect)}".`,
  };
}

export type HelperRequest = {
  readonly request_id: string;
  readonly method: HelperMethod;
  readonly params?: { readonly [key: string]: Json };
};

type HelperSelfTestPermissions = {
  readonly accessibility_trusted?: boolean;
  readonly screen_recording_trusted?: boolean;
  readonly input_monitoring_trusted?: boolean;
  readonly screen_locked?: boolean;
  readonly secure_input_active?: boolean;
  readonly responsible_self?: boolean;
};

type HelperSelfTestReply = {
  readonly ok: true;
  readonly protocol_version: number;
  readonly platform?: 'macos' | 'windows' | 'linux';
  readonly capabilities?: JsonObject;
  readonly permissions?: HelperSelfTestPermissions;
  readonly elapsed_ms?: number;
};

export type HelperPushEventKind = 'foreground_ended' | 'lease_stopped' | 'shutdown_ack';

export type HelperPushEvent = {
  readonly type: 'event';
  readonly event: HelperPushEventKind;
  readonly lease_id?: string;
  readonly foreground_id?: string;
  readonly reason?: string;
};

const VALID_PUSH_EVENTS: ReadonlySet<string> = new Set<HelperPushEventKind>([
  'foreground_ended',
  'lease_stopped',
  'shutdown_ack',
]);

function parseHelperPlatform(raw: Json | undefined): 'macos' | 'windows' | 'linux' | undefined {
  if (raw === 'macos' || raw === 'windows' || raw === 'linux') return raw;
  return undefined;
}

export function parseHelperPushEvent(raw: Json | undefined): HelperPushEvent | undefined {
  const obj = asJsonObject(raw);
  if (!obj) return undefined;
  if (obj.type !== 'event') return undefined;
  if (typeof obj.event !== 'string' || !VALID_PUSH_EVENTS.has(obj.event)) return undefined;
  // SAFETY: `obj.event` was checked against `VALID_PUSH_EVENTS` directly above.
  const event = obj.event as HelperPushEventKind;
  const leaseId = readOptionalNonEmptyString(obj, 'lease_id');
  const foregroundId = readOptionalNonEmptyString(obj, 'foreground_id');
  const reason = readOptionalNonEmptyString(obj, 'reason');
  return {
    type: 'event',
    event,
    ...(leaseId !== undefined ? { lease_id: leaseId } : {}),
    ...(foregroundId !== undefined ? { foreground_id: foregroundId } : {}),
    ...(reason !== undefined ? { reason } : {}),
  };
}

export function parseHelperSelfTest(stdout: string): HelperSelfTestReply | undefined {
  let parsed: Json;
  try {
    // SAFETY: JSON.parse returns valid JSON matching `Json`; structure is validated right below.
    parsed = JSON.parse(stdout.trim()) as Json;
  } catch {
    return undefined;
  }
  const obj = asJsonObject(parsed);
  if (!obj || obj.ok !== true) return undefined;
  if (typeof obj.protocol_version !== 'number' || !Number.isInteger(obj.protocol_version) || obj.protocol_version < 1) {
    return undefined;
  }
  const platform = parseHelperPlatform(obj.platform);
  const capabilities = asJsonObject(obj.capabilities);
  const rawPerms = asJsonObject(obj.permissions);
  const permissions: HelperSelfTestPermissions | undefined = rawPerms
    ? {
        ...(typeof rawPerms.accessibility_trusted === 'boolean'
          ? { accessibility_trusted: rawPerms.accessibility_trusted }
          : {}),
        ...(typeof rawPerms.screen_recording_trusted === 'boolean'
          ? { screen_recording_trusted: rawPerms.screen_recording_trusted }
          : {}),
        ...(typeof rawPerms.input_monitoring_trusted === 'boolean'
          ? { input_monitoring_trusted: rawPerms.input_monitoring_trusted }
          : {}),
        ...(typeof rawPerms.screen_locked === 'boolean' ? { screen_locked: rawPerms.screen_locked } : {}),
        ...(typeof rawPerms.secure_input_active === 'boolean'
          ? { secure_input_active: rawPerms.secure_input_active }
          : {}),
        ...(typeof rawPerms.responsible_self === 'boolean' ? { responsible_self: rawPerms.responsible_self } : {}),
      }
    : undefined;
  const elapsedMs = typeof obj.elapsed_ms === 'number' && Number.isFinite(obj.elapsed_ms) ? obj.elapsed_ms : undefined;
  return {
    ok: true,
    protocol_version: obj.protocol_version,
    ...(platform !== undefined ? { platform } : {}),
    ...(capabilities !== undefined ? { capabilities } : {}),
    ...(permissions !== undefined ? { permissions } : {}),
    ...(elapsedMs !== undefined ? { elapsed_ms: elapsedMs } : {}),
  };
}
