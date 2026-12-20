# SPDX-License-Identifier: MIT
{
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs?ref=master";

    nixpkgs-guest.url = "github:nixos/nixpkgs/nixos-unstable";

    microvm = {
      url = "github:microvm-nix/microvm.nix";
      inputs.nixpkgs.follows = "nixpkgs-guest";
    };

    voidport = {
      url = "github:xdevs23/voidport/v2.0.0-beta25";
      inputs.nixpkgs.follows = "nixpkgs-guest";
    };

    foundrix = {
      url = "git+https://codeberg.org/xdevs23/foundrix.git";
      inputs.nixpkgs.follows = "nixpkgs-guest";
    };

    ftlproxy = {
      url = "github:xdevs23/ftlproxy";
      inputs.nixpkgs.follows = "nixpkgs-guest";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      nixpkgs-guest,
      microvm,
      voidport,
      foundrix,
      ftlproxy,
      ...
    }@flakeArgs:
    let
      lib = nixpkgs.lib;
      systems = [ "x86_64-linux" ];

      voidportVirtio = {
        socket = "voidport.sock";
        tag = "voidport-0";
        queues = 2;
        vqSize = 128;
        daxWindow = 256 * 1024 * 1024;
      };

      outputsFor =
        system:
        let
          pkgs = import nixpkgs { inherit system; };

          voidportPackage = voidport.packages.${system}.default.overrideAttrs {
            doCheck = false;
            cargoBuildFlags = map (name: "--package=${name}") [
              "voidportd"
              "voidport"
              "voidport-ctl"
              "voidport-keeper"
            ];
            postInstall = ''
              ln -s voidport "$out/bin/mount.voidport"
            '';
          };

          crates = import ./crates {
            inherit pkgs;
            voidport = voidportPackage;
          };

          substituted =
            {
              name,
              script,
              runtimeInputs,
              substitutions,
            }:
            pkgs.writeShellApplication {
              inherit name runtimeInputs;
              text =
                builtins.replaceStrings (builtins.attrNames substitutions) (builtins.attrValues substitutions)
                  (builtins.readFile script);
            };

          ftlproxyPackages = ftlproxy.legacyPackages.${system};

          qemuPackage = ftlproxyPackages.qemu.overrideAttrs (old: {
            patches = old.patches ++ [
              ./patches/qemu-kvm-ioapic-eoi-bql.patch
              ./patches/qemu-vhost-user-fs-dax-shmem.patch
              ./patches/qemu-virtio-shmem-readonly-mapping.patch
              ./patches/qemu-vhost-user-test-device-msix.patch
            ];
          });
          gpuSocket = "ftlproxy.sock";
          displayRedeemSocket = "ftlproxy-display.sock";
          relayLauncher = lib.getExe' ftlproxyPackages.ftlproxy-relay-launcher "ftlproxy-relay-launcher";
          validDisplayPolicies = [
            "off"
            "ask"
            "on"
          ];
          assertDisplayPolicy =
            policy:
            if builtins.elem policy validDisplayPolicies then
              policy
            else
              throw "isolated-vm: defaultDisplayPolicy must be one of ${lib.concatStringsSep ", " validDisplayPolicies}, got ${builtins.toJSON policy}";
          assertBool =
            name: value:
            if builtins.isBool value then
              value
            else
              throw "isolated-vm: ${name} must be a boolean, got ${builtins.toJSON value}";

          gpuRelay = substituted {
            name = "isolated-vm-gpu-relay";
            script = ./host/gpu-relay.sh;
            runtimeInputs = [ pkgs.bubblewrap ];
            substitutions."@relayLauncher@" = relayLauncher;
          };

          fileServer = substituted {
            name = "isolated-vm-file-server";
            script = ./host/file-server.sh;
            runtimeInputs = [
              pkgs.coreutils
              pkgs.util-linux
              pkgs.gnugrep
              pkgs.jq
              pkgs.procps
            ];
            substitutions = {
              "@voidportd@" = "${voidportPackage}/bin/voidportd";
              "@voidportCtl@" = "${voidportPackage}/bin/voidport-ctl";
              "@voidportVersion@" = voidportPackage.version;
            };
          };
          fileServerTool = lib.getExe' fileServer "isolated-vm-file-server";

          supervise = substituted {
            name = "isolated-vm-supervise";
            script = ./host/supervise.sh;
            runtimeInputs = [
              pkgs.coreutils
              pkgs.util-linux
              pkgs.gawk
              pkgs.procps
              voidportPackage
              pkgs.iproute2
            ];
            substitutions = {
              "@fileServer@" = fileServerTool;
              "@voidportKeeper@" = "${voidportPackage}/bin/voidport-keeper";
              "@voidportSocket@" = voidportVirtio.socket;
              "@voidportTag@" = voidportVirtio.tag;
              "@voidportQueues@" = toString voidportVirtio.queues;
              "@voidportDaxWindow@" = toString voidportVirtio.daxWindow;
              "@setpriv@" = lib.getExe' pkgs.util-linux "setpriv";
              "@hostService@" = lib.getExe' crates.service "isolated-vm-host-service";
              "@hostdoBroker@" = lib.getExe' crates.hostdo "hostdo-broker";
              "@shareBroker@" = lib.getExe' crates.auxiliary "isolated-vm-share-broker";
              "@socketBinder@" = lib.getExe' pkgs.s6 "s6-ipcserver-socketbinder";
              "@gpuRelay@" = lib.getExe gpuRelay;
              "@gpuSocket@" = gpuSocket;
              "@displayBroker@" = lib.getExe' crates.display-host "isolated-vm-display-broker";
              "@displayHost@" = lib.getExe' crates.display-host "isolated-vm-display-host";
              "@bwrap@" = lib.getExe pkgs.bubblewrap;
              "@displayRedeemSocket@" = displayRedeemSocket;
              "@vmLogs@" = lib.getExe crates.vm-logs;
            };
          };

          guest =
            {
              guestModules,
              specialArgs,
            }:
            let
              nixos = nixpkgs-guest.lib.nixosSystem {
                inherit system;
                specialArgs = self.nixosModules.foundrixSpecialArgs // specialArgs // { inherit ftlproxy; };
                modules = [
                  microvm.nixosModules.microvm
                  self.nixosModules.guest
                  ./guest/gpu.nix
                  {
                    isolatedVm = {
                      voidport = voidportPackage;
                      voidportTag = voidportVirtio.tag;
                      qemu = qemuPackage;
                    };
                  }
                ]
                ++ guestModules;
              };
              regInfo = nixos.pkgs.closureInfo { rootPaths = [ nixos.config.system.build.toplevel ]; };
            in
            {
              runner = nixos.config.microvm.declaredRunner;
              inherit regInfo;
              storePaths = "${regInfo}/store-paths";
              inherit (nixos.config.isolatedVm) hostStore reservedPaths writableStore;
              gitEnabled = nixos.config.isolatedVm.git.enable;
              mountProject = nixos.config.isolatedVm.project.mount;
            };

          toolset =
            {
              configName,
              legacyConfigNames ? [ ],
              defaultDisplayPolicy ? "off",
              enableGit ? true,
              mountProject ? true,
              writableStore ? true,
            }:
            let
              toolsetDefaultDisplayPolicy = assertDisplayPolicy defaultDisplayPolicy;
              toolsetEnableGit = assertBool "enableGit" enableGit;
              toolsetMountProject = assertBool "mountProject" mountProject;
              toolsetWritableStore = assertBool "writableStore" writableStore;
              configTool = pkgs.writeShellScriptBin "isolated-vm-config" ''
                exec ${pkgs.python3}/bin/python3 ${./host/agent-config.py} \
                  ${
                    lib.escapeShellArgs (
                      [
                        "--name"
                        configName
                      ]
                      ++ lib.concatMap (name: [
                        "--legacy-name"
                        name
                      ]) legacyConfigNames
                    )
                  } "$@"
              '';

              attach = crates.attach {
                inherit configName;
                inherit (plain.guestSystem) reservedPaths;
              };

              manager = pkgs.symlinkJoin {
                name = "isolated-vm-manager";
                paths = [ crates.manager ];
                nativeBuildInputs = [ pkgs.makeWrapper ];
                postBuild = ''
                  wrapProgram $out/bin/isolated-vm-manager \
                    --prefix PATH : ${
                      lib.makeBinPath [
                        pkgs.virtiofsd
                        fileServer
                        configTool
                        pkgs.gh
                        pkgs.git
                        pkgs.openssh
                        pkgs.socat
                      ]
                    }
                '';
                meta.mainProgram = "isolated-vm-manager";
              };

              launcher =
                {
                  name,
                  role,
                  guest,
                  launchExtension,
                  defaultDisplayPolicy ? toolsetDefaultDisplayPolicy,
                  enableGit ? guest.gitEnabled,
                }:
                let
                  checkedEnableGit = assertBool "enableGit" enableGit;
                  mountProject = assertBool "mountProject" guest.mountProject;
                  writableStore = assertBool "writableStore" guest.writableStore;
                in
                substituted {
                  inherit name;
                  script = ./host/launcher.sh;
                  runtimeInputs = [
                    pkgs.nix
                    pkgs.git
                    pkgs.gnupg
                    pkgs.gawk
                    pkgs.gnused
                    pkgs.gnugrep
                    pkgs.coreutils
                    pkgs.openssh
                    pkgs.python3
                    pkgs.socat
                    pkgs.util-linux
                    pkgs.e2fsprogs
                    pkgs.ncurses
                    pkgs.iproute2
                  ];
                  substitutions = {
                    "@role@" = role;
                    "@name@" = name;
                    "@launchExtension@" = launchExtension;
                    "@defaultDisplayPolicy@" = assertDisplayPolicy defaultDisplayPolicy;
                    "@enableGit@" = if checkedEnableGit then "1" else "0";
                    "@mountProject@" = if mountProject then "1" else "0";
                    "@writableStore@" = if writableStore then "1" else "0";
                    "@runner@" = "${guest.runner}";
                    "@regInfo@" = "${guest.regInfo}";
                    "@storePaths@" = guest.storePaths;
                    "@hostStore@" = guest.hostStore;
                    "@storeDir@" = builtins.storeDir;
                    "@reservedPaths@" = lib.escapeShellArgs guest.reservedPaths;
                    "@attach@" = lib.getExe attach;
                    "@supervise@" = lib.getExe supervise;
                    "@cidProbe@" = "${./host/vsock-cid.py}";
                    "@socat@" = lib.getExe pkgs.socat;
                    "@configTool@" = lib.getExe configTool;
                    "@fileServer@" = fileServerTool;
                    "@auxPort@" = "${./host/auxiliary-port.py}";
                    "@gpuDeviceConfig@" = "${ftlproxyPackages.lib.transportDeviceConfig gpuSocket}";
                    "@relayLauncher@" = relayLauncher;
                    "@voidportSocket@" = voidportVirtio.socket;
                    "@voidportTag@" = voidportVirtio.tag;
                    "@voidportQueues@" = toString voidportVirtio.queues;
                    "@voidportVqSize@" = toString voidportVirtio.vqSize;
                    "@vmLogs@" = lib.getExe crates.vm-logs;
                  };
                };

              stack =
                {
                  name,
                  guestModules ? [ ],
                  specialArgs ? { },
                  launchExtension ? null,
                  defaultDisplayPolicy ? toolsetDefaultDisplayPolicy,
                  enableGit ? toolsetEnableGit,
                  mountProject ? toolsetMountProject,
                  writableStore ? toolsetWritableStore,
                }:
                let
                  checkedDisplayPolicy = assertDisplayPolicy defaultDisplayPolicy;
                  checkedEnableGit = assertBool "enableGit" enableGit;
                  checkedMountProject = assertBool "mountProject" mountProject;
                  checkedWritableStore = assertBool "writableStore" writableStore;
                  built = guest {
                    guestModules = [
                      {
                        isolatedVm = {
                          git.enable = lib.mkDefault checkedEnableGit;
                          project.mount = lib.mkDefault checkedMountProject;
                          writableStore = lib.mkDefault checkedWritableStore;
                        };
                      }
                    ]
                    ++ guestModules;
                    inherit specialArgs;
                  };
                in
                {
                  guest = built.runner;
                  guestSystem = built;
                  launcher = launcher {
                    inherit name;
                    guest = built;
                    role = "project";
                    launchExtension = lib.optionalString (launchExtension != null) (lib.getExe launchExtension);
                    defaultDisplayPolicy = checkedDisplayPolicy;
                    enableGit = built.gitEnabled;
                  };
                };

              plain = stack { name = "isolated-vm"; };
            in
            {
              inherit stack;
              packages = {
                isolated-vm = plain.launcher;
                isolated-vm-guest = plain.guest;
                isolated-vm-lend = launcher {
                  name = "isolated-vm-lend";
                  role = "auxiliary";
                  guest = plain.guestSystem;
                  launchExtension = "";
                };
                isolated-vm-attach = attach;
                isolated-vm-config = configTool;
                isolated-vm-manager = manager;
                isolated-vm-file-server = fileServer;
                isolated-vm-auxiliary = crates.auxiliary;
                voidport = voidportPackage;
                qemu = qemuPackage;
              };
            };

          own = toolset { configName = "isolated-vm"; };
        in
        {
          inherit toolset;
          packages = own.packages // {
            default = own.packages.isolated-vm;
          };
        };

      perSystem = lib.genAttrs systems outputsFor;
    in
    foundrix.nixosModules.pluggedInTo flakeArgs {
      lib = lib.mapAttrs (_: built: { inherit (built) toolset; }) perSystem;

      packages = lib.mapAttrs (_: built: built.packages) perSystem;

      nixosModules.guest = {
        disabledModules = [ "${microvm}/nixos-modules/microvm/mounts.nix" ];
        imports = [
          voidport.nixosModules.guest
          ./guest/mounts.nix
          ./guest/module.nix
        ];
      };

      formatter = lib.genAttrs systems (system: nixpkgs.legacyPackages.${system}.nixfmt);
    };
}
