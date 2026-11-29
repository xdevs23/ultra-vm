import type { SpaceVolume, Volume } from "./storage";
import type { MemoryUse } from "./usage";

export interface Memory {
  total: number;
  available: number;
  free: number;
}

export interface Stall {
  some: number;
  full: number | null;
}

export interface CpuUsage {
  user: number;
  nice: number;
  system: number;
  idle: number;
  iowait: number;
  irq: number;
  softirq: number;
  steal: number;
  seconds: number;
}

export interface Load {
  one: number;
  five: number;
  fifteen: number;
}

export interface Rank {
  position: number;
  of: number;
}

export interface Released {
  id: number;
  before: number;
  after: number;
}

export interface HostStatus {
  memory: Memory;
  cpu: CpuUsage | null;
  cores: number | null;
  load: Load | null;
  pressure: { cpu: Stall | null; memory: Stall | null; io: Stall | null };
  vm: {
    resident: number;
    memory: number;
    ballooned: number | null;
    rank: Rank | null;
  };
  release: { pending: number | null; last: Released | null };
  disks: SpaceVolume[];
}

export interface GuestFacts {
  vcpus: number | null;
  memory: Memory | null;
  store: Volume | null;
  usage: MemoryUse;
}

export interface Published {
  receivedAt: number;
  host: HostStatus;
  guest: GuestFacts;
}

const STALE_AFTER_MS = 30_000;

export type StatusRead =
  | { outcome: "current"; published: Published }
  | { outcome: "absent" }
  | { outcome: "stale"; ageSeconds: number };

export function describeMissingStatus(
  read: Exclude<StatusRead, { outcome: "current" }>,
): string {
  switch (read.outcome) {
    case "absent":
      return "The host has sent no status yet. Its management service starts with the VM, so try again shortly.";
    case "stale":
      return `The host has sent no status for ${read.ageSeconds} s: its management service is not running.`;
  }
}

export function judgeStatus(text: string | undefined, now: number): StatusRead {
  if (text === undefined) {
    return { outcome: "absent" };
  }
  const published = JSON.parse(text) as Published;
  const age = now - published.receivedAt;
  if (age > STALE_AFTER_MS) {
    return { outcome: "stale", ageSeconds: Math.round(age / 1000) };
  }
  return { outcome: "current", published };
}
