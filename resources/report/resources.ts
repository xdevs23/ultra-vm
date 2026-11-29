import type { Published } from "./status";
import { Space, type Volume, filesInMemoryTotal } from "./storage";

function disk(space: Space, { path, size, available }: Volume) {
  return { space, path, size, used: size - available, available };
}

export function resourcesAsData({ host, guest }: Published) {
  const { memory, vm, cpu, pressure } = host;
  const mounts = guest.usage.memoryMounts;
  const filesInMemory =
    mounts === null ? null : { used: filesInMemoryTotal(mounts), mounts };
  return {
    vm: {
      vcpus: guest.vcpus,
      memory: {
        launched: vm.memory,
        heldBack: vm.ballooned,
        available: guest.memory?.available ?? null,
      },
      disks: [
        ...(guest.store === null ? [] : [disk(Space.Vm, guest.store)]),
        ...host.disks.map(({ space, volume }) => disk(space, volume)),
      ],
      filesInMemory,
      hostMemoryHeld: vm.resident,
    },
    memory: {
      host: {
        total: memory.total,
        used: memory.total - memory.available,
        available: memory.available,
        free: memory.free,
      },
      pressure: pressure.memory,
      vmHeld: vm.resident,
      rank: vm.rank,
      filesInMemory,
      largestProcesses: guest.usage.largest,
    },
    cpu: {
      usage:
        cpu === null ? null : { ...cpu, busy: 100 - cpu.idle - cpu.iowait },
      cores: host.cores,
      load: host.load,
      pressure: { cpu: pressure.cpu, io: pressure.io },
    },
  };
}
