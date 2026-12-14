{
  config,
  lib,
  pkgs,
  utils,
  ...
}:

let
  volume = "/nix/.rw-store";

  directories = [
    "/var/lib/systemd"
    "/var/lib/docker"
  ];

  source = directory: "${volume}${directory}";
  mountUnit = directory: "${utils.escapeSystemdPath directory}.mount";
in
lib.mkIf config.isolatedVm.writableStore {
  fileSystems = lib.genAttrs directories (directory: {
    device = source directory;
    fsType = "none";
    options = [ "bind" ];
  });

  systemd.services = lib.listToAttrs (
    map (
      directory:
      lib.nameValuePair "isolated-vm-disk-${utils.escapeSystemdPath directory}" {
        requiredBy = [ (mountUnit directory) ];
        before = [ (mountUnit directory) ];
        unitConfig = {
          DefaultDependencies = false;
          RequiresMountsFor = volume;
        };
        serviceConfig = {
          Type = "oneshot";
          ExecStart = "${pkgs.coreutils}/bin/mkdir -p -m 0755 ${source directory}";
        };
      }
    ) directories
  );
}
