# SPDX-License-Identifier: MIT
{
  config,
  lib,
  utils,
  ...
}:

let
  inherit (config.microvm) writableStoreOverlay;
  hostStore = config.isolatedVm.hostStore;

  isRwStoreVirtiofsShare = builtins.any (
    { mountPoint, proto, ... }: mountPoint == writableStoreOverlay && proto == "virtiofs"
  ) config.microvm.shares;

  volumesWithDriveLetters = map ({ fst, snd }: fst // { letter = snd; }) (
    lib.zipLists config.microvm.volumes lib.strings.lowerChars
  );
in
lib.mkIf config.microvm.guest.enable {
  assertions = [
    {
      assertion = !config.microvm.storeOnDisk;
      message = "ultra-vm uses the voidport host store and does not support microvm.storeOnDisk = true.";
    }
  ];

  fileSystems = lib.mkMerge [
    (lib.optionalAttrs (writableStoreOverlay != null) {
      ${builtins.storeDir} = {
        neededForBoot = true;
        overlay = {
          lowerdir = lib.mkForce [ hostStore ];
          upperdir = "${writableStoreOverlay}/store";
          workdir = "${writableStoreOverlay}/work";
        };
        options = lib.mkIf isRwStoreVirtiofsShare [ "userxattr" ];
      };
    })
    (lib.optionalAttrs (writableStoreOverlay == null) {
      ${builtins.storeDir} = {
        device = hostStore;
        fsType = "none";
        options = [
          "ro"
          "bind"
        ];
        neededForBoot = true;
      };
    })
    {
      "/" = lib.mkDefault {
        device = "rootfs";
        fsType = "tmpfs";
        options = [
          "size=50%"
          "mode=0755"
        ];
        neededForBoot = true;
      };
    }
    (builtins.foldl' (
      result:
      {
        label,
        mountPoint,
        letter,
        fsType ? "ext4",
        ...
      }:
      result
      // lib.optionalAttrs (mountPoint != null) {
        "${mountPoint}" = {
          inherit fsType;
          device = if label != null then "/dev/disk/by-label/${label}" else "/dev/vd${letter}";
        }
        // lib.optionalAttrs (mountPoint == writableStoreOverlay) {
          neededForBoot = true;
        };
      }
    ) { } volumesWithDriveLetters)
    (builtins.foldl' (
      result:
      {
        mountPoint,
        tag,
        proto,
        source,
        dax,
        ...
      }:
      result
      // {
        "${mountPoint}" = {
          device = tag;
          fsType = proto;
          options =
            {
              "virtiofs" = [
                "defaults"
                "x-systemd.after=systemd-modules-load.service"
              ]
              ++ lib.optional dax "dax=always";
              "9p" = [
                "trans=virtio"
                "version=9p2000.L"
                "msize=65536"
                "x-systemd.after=systemd-modules-load.service"
              ];
            }
            .${proto};
        }
        // lib.optionalAttrs (source == builtins.storeDir || mountPoint == writableStoreOverlay) {
          neededForBoot = true;
        };
      }
    ) { } config.microvm.shares)
  ];

  systemd.units = lib.mkIf (writableStoreOverlay == null) {
    "${utils.escapeSystemdPath builtins.storeDir}.mount.d/10-keep-on-shutdown.conf".text = ''
      [Unit]
      DefaultDependencies=false
    '';
  };
}
