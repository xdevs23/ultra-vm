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
      url = "github:xdevs23/voidport/v2.0.0-beta5";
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

      stackFor =
        system:
        let
          pkgs = import nixpkgs { inherit system; };

          voidportPackage = voidport.packages.${system}.default.overrideAttrs {
            doCheck = false;
            cargoBuildFlags = map (name: "--package=${name}") [
              "voidportd"
              "voidport"
              "voidport-ctl"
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
          gpuSocket = "ftlproxy.sock";
          relayLauncher = lib.getExe' ftlproxyPackages.ftlproxy-relay-launcher "ftlproxy-relay-launcher";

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
              "@setpriv@" = lib.getExe' pkgs.util-linux "setpriv";
              "@hostService@" = lib.getExe' crates.service "isolated-vm-host-service";
              "@hostdoBroker@" = lib.getExe' crates.hostdo "hostdo-broker";
              "@shareBroker@" = lib.getExe' crates.auxiliary "isolated-vm-share-broker";
              "@socketBinder@" = lib.getExe' pkgs.s6 "s6-ipcserver-socketbinder";
              "@gpuRelay@" = lib.getExe gpuRelay;
              "@gpuSocket@" = gpuSocket;
            };
          };

          agentConfig = pkgs.writeShellScriptBin "isolated-agent-config" ''
            exec ${pkgs.python3}/bin/python3 ${./host/agent-config.py} "$@"
          '';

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
                    agentConfig
                    pkgs.gh
                    pkgs.git
                    pkgs.openssh
                    pkgs.socat
                  ]
                }
            '';
            meta.mainProgram = "isolated-vm-manager";
          };

          guest =
            {
              guestModules,
              specialArgs,
            }:
            (nixpkgs-guest.lib.nixosSystem {
              inherit system;
              specialArgs = self.nixosModules.foundrixSpecialArgs // specialArgs // { inherit ftlproxy; };
              modules = [
                microvm.nixosModules.microvm
                ./guest/module.nix
                ./guest/gpu.nix
                { isolatedVm.voidport = voidportPackage; }
              ]
              ++ guestModules;
            }).config.microvm.declaredRunner;

          launcher =
            {
              name,
              role,
              runner,
              launchExtension,
            }:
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
                "@runner@" = "${runner}";
                "@attach@" = lib.getExe crates.attach;
                "@supervise@" = lib.getExe supervise;
                "@cidProbe@" = "${./host/vsock-cid.py}";
                "@socat@" = lib.getExe pkgs.socat;
                "@agentConfig@" = "${./host/agent-config.py}";
                "@fileServer@" = fileServerTool;
                "@auxPort@" = "${./host/auxiliary-port.py}";
                "@gpuDeviceConfig@" = "${ftlproxyPackages.lib.transportDeviceConfig gpuSocket}";
                "@relayLauncher@" = relayLauncher;
              };
            };

          stack =
            {
              name,
              guestModules ? [ ],
              specialArgs ? { },
              launchExtension ? null,
            }:
            let
              runner = guest { inherit guestModules specialArgs; };
            in
            {
              guest = runner;
              launcher = launcher {
                inherit name runner;
                role = "project";
                launchExtension = lib.optionalString (launchExtension != null) (lib.getExe launchExtension);
              };
            };

          plain = stack { name = "isolated-vm"; };
        in
        {
          inherit stack;
          packages = {
            default = plain.launcher;
            isolated-vm = plain.launcher;
            isolated-vm-guest = plain.guest;
            isolated-vm-lend = launcher {
              name = "isolated-vm-lend";
              role = "auxiliary";
              runner = plain.guest;
              launchExtension = "";
            };
            isolated-vm-attach = crates.attach;
            isolated-vm-manager = manager;
            isolated-vm-file-server = fileServer;
            isolated-vm-auxiliary = crates.auxiliary;
            voidport = voidportPackage;
          };
        };

      stacks = lib.genAttrs systems stackFor;
    in
    foundrix.nixosModules.pluggedInTo flakeArgs {
      lib = lib.mapAttrs (_: built: { inherit (built) stack; }) stacks;

      packages = lib.mapAttrs (_: built: built.packages) stacks;

      nixosModules.guest = ./guest/module.nix;

      formatter = lib.genAttrs systems (system: nixpkgs.legacyPackages.${system}.nixfmt);
    };
}
