import type { ExecMode } from "../sandbox.js";

import type { CoreModuleBytes } from "./component-imports.js";
import type { EnvVar } from "../env.js";
import type { SecretBinding } from "../secrets.js";
import type { WireNetworkPolicy } from "../network.js";
import type { MountEntry } from "../mounts.js";
import type { WireTraceOptions } from "../trace.js";

export interface WorkerInit {
    kind: "init";
    componentUrl: string | null;
    coreModules?: CoreModuleBytes;
    channels?: Record<string, SharedArrayBuffer>;
}

export interface ExecutionResult {
    stdout: string;
    stderr: string;
    exitCode: number;
}

export interface SliceOutput {
    stdout: string;
    stderr: string;
    exitCode?: number;
}

export interface PullResult {
    snapshotPath: string;
    id: string;
    byteLength: number;
    source: "opfs" | "disk" | "network";
    fetchMilliseconds: number;
    verifyMilliseconds: number;
    storeMilliseconds: number;
}

export interface SnapshotMount {
    snapshotPath: string;
    byteLength: number;
}

export interface SuspendResult {
    deltaBytes: ArrayBuffer;
    byteLength: number;
}

export type WorkerCall =
    | {
          kind: "pull-snapshot";
          name?: string;
          registryUrl?: string;
          apiKey?: string;
          force?: boolean;
      }
    | { kind: "storage-quota" }
    | { kind: "fetch-snapshot"; url: string; name?: string }
    | { kind: "mount-snapshot"; name: string; bytes: ArrayBuffer }
    | {
          kind: "session-start";
          snapshotPath: string;
          command: string;
          prompt: string;
          mounts: MountEntry[];
          env: EnvVar[];
          secrets: SecretBinding[];
          network: WireNetworkPolicy;
      }
    | {
          kind: "session-exec";
          handle: bigint;
          code: string;
          timeoutSeconds: bigint | null;
      }
    | {
          kind: "session-exec-slice";
          handle: bigint;
          code: string | null;
          timeoutSeconds: bigint | null;
          sliceNanos: bigint;
          mode: ExecMode;
      }
    | { kind: "session-interrupt"; handle: bigint }
    | { kind: "session-stdin"; handle: bigint; data: Uint8Array }
    | { kind: "session-close"; handle: bigint }
    | { kind: "session-suspend"; handle: bigint }
    | {
          kind: "session-resume";
          snapshotPath: string;
          deltaBytes: ArrayBuffer;
          command: string;
          prompt: string;
          mounts: MountEntry[];
          env: EnvVar[];
          secrets: SecretBinding[];
          network: WireNetworkPolicy;
      }
    | { kind: "trace-supported" }
    | { kind: "session-trace-start"; handle: bigint; options: WireTraceOptions }
    | { kind: "session-trace-drain"; handle: bigint; maxBytes: number }
    | { kind: "session-trace-stop"; handle: bigint }
    | { kind: "poll-stats" }
    | { kind: "component-load-milliseconds" }
    | { kind: "enable-network"; port: MessagePort; allowedPorts?: number[] };

export interface WorkerRequest {
    id: number;
    call: WorkerCall;
}

export type WorkerReply =
    | { id: number; ok: true; value: unknown }
    | { id: number; ok: false; error: string };

export interface WorkerReady {
    kind: "ready";
    componentLoadMilliseconds: number;
}

export type WorkerMessage = WorkerReply | WorkerReady;

export function describeThrown(thrown: unknown): string {
    if (thrown instanceof Error) {
        return thrown.stack ?? thrown.message;
    }
    return String((thrown as { payload?: unknown })?.payload ?? thrown);
}
