import { gib, percent } from "./figures";
import type { Published, Rank, Stall } from "./status";
import { Space, describeSpace, describeVolume } from "./storage";
import { filesInMemory, memoryUse } from "./usage";

function waiting(stall: Stall | null): string {
  if (stall === null) {
    return "not reported";
  }
  const full = stall.full === null ? "" : `, every task ${percent(stall.full)}`;
  return `some task ${percent(stall.some)}${full}`;
}

function standing(rank: Rank | null): string {
  if (rank === null) {
    return "";
  }
  if (rank.of === 1) {
    return ", and it is the only VM on this host";
  }
  const place = rank.position === 1 ? "the most" : `rank ${rank.position}`;
  return `, ${place} of the ${rank.of} VMs on this host by memory held`;
}

export function hostMemory({ host, guest }: Published): string {
  const { memory, vm } = host;
  const used = memory.total - memory.available;
  const share = Math.round((used / memory.total) * 100);
  return [
    `Host memory: ${share}% used (${gib(used)} of ${gib(memory.total)} GiB), ${gib(memory.available)} GiB available, ${gib(memory.free)} GiB free.`,
    `Waiting on memory over the last 10 s: ${waiting(host.pressure.memory)}.`,
    `This VM holds ${gib(vm.resident)} GiB of host memory${standing(vm.rank)}.`,
    ...memoryUse(guest.usage),
  ].join("\n");
}

export function hostCpu({ host }: Published): string {
  const { cpu, cores, load, pressure } = host;
  const lines: string[] = [];
  const onCores = cores === null ? "" : ` on ${cores} cores`;
  if (cpu === null) {
    lines.push(`Host CPU${onCores}: no usage measured yet.`);
  } else {
    const busy = 100 - cpu.idle - cpu.iowait;
    lines.push(
      `Host CPU over the last ${Math.round(cpu.seconds)} s: ${percent(busy)} busy${onCores}.`,
      `user ${percent(cpu.user)}, nice ${percent(cpu.nice)}, system ${percent(cpu.system)}, ` +
        `I/O wait ${percent(cpu.iowait)}, IRQ ${percent(cpu.irq)}, soft IRQ ${percent(cpu.softirq)}, ` +
        `steal ${percent(cpu.steal)}, idle ${percent(cpu.idle)}.`,
    );
  }
  if (load !== null) {
    lines.push(
      `Load average: ${load.one.toFixed(2)}, ${load.five.toFixed(2)}, ${load.fifteen.toFixed(2)} (1, 5 and 15 minutes).`,
    );
  }
  lines.push(
    `Waiting over the last 10 s: CPU ${waiting(pressure.cpu)}; I/O ${waiting(pressure.io)}.`,
  );
  return lines.join("\n");
}

export function vmResources({ host, guest }: Published): string {
  const { vm } = host;
  const lines: string[] = [];
  if (guest.vcpus !== null) {
    lines.push(`vCPUs: ${guest.vcpus}.`);
  }
  const heldBack =
    vm.ballooned === null
      ? "the balloon is off or not read yet"
      : `the host holds back ${gib(vm.ballooned)} GiB of it`;
  const available =
    guest.memory === null
      ? ""
      : `, ${gib(guest.memory.available)} GiB available inside the VM`;
  lines.push(
    `Memory: ${gib(vm.memory)} GiB given at launch, ${heldBack}${available}.`,
  );
  if (guest.store !== null) {
    lines.push(
      `${describeSpace(Space.Vm, guest.store)}: ${describeVolume(guest.store)}.`,
    );
  }
  for (const { space, volume } of host.disks) {
    lines.push(`${describeSpace(space, volume)}: ${describeVolume(volume)}.`);
  }
  lines.push(filesInMemory(guest.usage.memoryMounts));
  lines.push(`Host memory this VM holds: ${gib(vm.resident)} GiB.`);
  return lines.join("\n");
}
