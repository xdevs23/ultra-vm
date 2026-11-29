import { gib } from "./figures";
import { type MemoryMount, filesInMemoryTotal } from "./storage";

export interface Resident {
  pid: number;
  binary: string | null;
  name: string | null;
  resident: number;
}

export interface MemoryUse {
  memoryMounts: MemoryMount[] | null;
  largest: Resident[] | null;
}

const MOUNT_NAMED_FROM = 0.05 * 1024 ** 3;

export function filesInMemory(mounts: MemoryMount[] | null): string {
  if (mounts === null) {
    return "Files kept in memory on tmpfs and ramfs in this VM: not read.";
  }
  const named = mounts
    .filter(({ used }) => used >= MOUNT_NAMED_FROM)
    .map(({ path, used }) => `${path} ${gib(used)} GiB`);
  const where = named.length === 0 ? "" : ` (${named.join(", ")})`;
  return `Files kept in memory on tmpfs and ramfs in this VM: ${gib(filesInMemoryTotal(mounts))} GiB${where}.`;
}

function describeProcess({ pid, binary, name, resident }: Resident): string {
  const what = binary ?? name ?? "exited since";
  return `- PID ${pid}, ${what}: ${gib(resident)} GiB`;
}

function largestProcesses(largest: Resident[] | null): string[] {
  if (largest === null) {
    return ["Largest processes in this VM: not read."];
  }
  return [
    "Largest processes in this VM by resident memory:",
    ...largest.map(describeProcess),
  ];
}

export function memoryUse({ memoryMounts, largest }: MemoryUse): string[] {
  return [filesInMemory(memoryMounts), ...largestProcesses(largest)];
}
