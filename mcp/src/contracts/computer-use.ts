/**
 * Shared wire contract for opt-in Experimental Computer Use (`CONNECTION_OPS` + push events).
 * Aligned with the desktop UI bridge: never uses reserved envelope keys (`id`, `op`, `token`, `seq`, `channel`, `app`).
 */

export const COMPUTER_USE_OPS = {
  status: 'computer-use.status',
  set: 'computer-use.set',
  grants: 'computer-use.grants',
  revoke: 'computer-use.revoke',
  stop: 'computer-use.stop',
} as const;

export const COMPUTER_USE_EVENTS = {
  foreground: 'computer-use.foreground',
  changed: 'computer-use.changed',
} as const;

export const SCREENSHOT_DROPPED_PREFIX = '[screenshot bytes dropped after turn:';

export type WirePermissionState = 'granted' | 'denied' | 'unknown' | 'unsupported';

export type WirePermissions = {
  readonly accessibility: WirePermissionState;
  readonly screenRecording: WirePermissionState;
};

export type ControlPlaceKind = 'local' | 'remote' | 'cloud';

export type ForegroundControl = {
  readonly active: boolean;
  readonly targetApp?: string;
  readonly bundleId?: string;
  readonly place?: string;
  readonly placeKind?: ControlPlaceKind;
  readonly conversation?: number;
  readonly action?: string;
};

export type AppGrantView = {
  readonly targetApp: string;
  readonly bundleId?: string;
  readonly displayName?: string;
  readonly scope?: string;
  readonly grantedAt?: number;
};

export type ComputerUseStatusReply = {
  readonly enabled: boolean;
  readonly platform: string;
  readonly permissions: WirePermissions;
  readonly foreground: ForegroundControl | null;
};

export type ComputerUseGrantsReply = {
  readonly grants: readonly AppGrantView[];
};

export type ComputerUseRevokeReply = {
  readonly revoked: boolean;
  readonly targetApp: string;
  readonly grants: readonly AppGrantView[];
};

export type ComputerUseStopReply = {
  readonly stopped: boolean;
  readonly targetApp?: string;
  readonly leaseId?: string;
};
