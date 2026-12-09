import type { JsonSchema } from './json.ts';
import type { MachineSpec } from './records.ts';

export type ExecHandle = {
  readonly stdout: AsyncIterable<Uint8Array>;
  readonly stderr: AsyncIterable<Uint8Array>;
  write(bytes: Uint8Array): void;
  readonly exit: Promise<number>;
  kill(): void;
};

export type ChunkManifest = {
  readonly path: string;
  readonly size: number;
  readonly chunkSize: number;
  readonly chunks: readonly string[];
};
export type SyncResult = { readonly sent: number; readonly kept: number };
export type PackageManifest = {
  readonly python: string | null;
  readonly packages: readonly { readonly name: string; readonly version: string }[];
};

type WorkspaceTransportMode = 'copy_sync' | 'host_mount';
export type WorkspaceTransport = {
  readonly mode: WorkspaceTransportMode;
  readonly sharedPosix: boolean;
  readonly requiresSyncOnExit: boolean;
  readonly workspacePath: string;
  readonly mountPoint?: string;
  readonly credentialsOnHost?: boolean;
  sync(local: ChunkManifest, chunk: (index: number) => Promise<Uint8Array>): Promise<SyncResult>;
  verify?(): Promise<boolean>;
};

export type HostCapacity = {
  readonly gpus: number;
  readonly cpuCores: number;
  readonly memoryGb: number;
  readonly diskGb: number;
  readonly gpuType?: string | null;
};

export type ResourceSlice = {
  readonly id: string;
  readonly gpuIndices: readonly number[];
  readonly cpuRange: readonly [number, number] | null;
  readonly cpuCores: number;
  readonly memoryGb: number;
  readonly diskGb: number;
  readonly pidsLimit: number;
  readonly tmpDir: string;
  readonly shmDir: string;
};

export type Machine = {
  readonly id: string;
  exec(argv: string[], options: { cwd?: string; env?: Record<string, string>; stdin?: boolean }): ExecHandle;
  put(path: string, bytes: Uint8Array): Promise<void>;
  get(path: string): Promise<Uint8Array>;
  manifest(path: string, chunkSize: number): Promise<ChunkManifest | undefined>;
  sync(local: ChunkManifest, chunk: (index: number) => Promise<Uint8Array>): Promise<SyncResult>;
  packages(): Promise<PackageManifest>;
  install(manifest: PackageManifest): Promise<void>;
  port(port: number): Promise<URL>;
  stop(): Promise<void>;
  cost(): { perHourUsd?: number; spentUsd?: number };
  readonly capacity?: HostCapacity;
  readonly transport?: WorkspaceTransport;
};

export type ProviderAvailability = boolean | { readonly ok: false; readonly reason: string };

export type ComputeProvider = {
  readonly id: string;
  readonly label: string;
  readonly settings: JsonSchema;
  start(spec: MachineSpec): Promise<Machine>;
  reattach(machineId: string): Promise<Machine | undefined>;
  canServe?(spec: MachineSpec): Promise<ProviderAvailability>;
};
