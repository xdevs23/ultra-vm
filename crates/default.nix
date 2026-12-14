# SPDX-License-Identifier: MIT
{ pkgs, voidport }:
let
  inherit (pkgs) lib;

  source = import ./source.nix { inherit lib; };

  crate =
    {
      name,
      crates,
      meta ? { },
      postFixup ? "",
      env ? { },
    }:
    pkgs.rustPlatform.buildRustPackage {
      pname = name;
      version = "0.1.0";
      src = source crates;
      sourceRoot = "source/${builtins.head crates}";
      cargoLock.lockFile = ./. + "/${builtins.head crates}/Cargo.lock";
      doCheck = false;
      nativeBuildInputs = lib.optional (postFixup != "") pkgs.makeWrapper;
      inherit meta postFixup env;
    };
in
{
  hostdo = crate {
    name = "hostdo";
    crates = [
      "hostdo"
      "channel"
      "log"
    ];
  };

  service = crate {
    name = "isolated-vm-service";
    crates = [
      "service"
      "channel"
      "log"
    ];
  };

  auxiliary = crate {
    name = "isolated-vm-auxiliary";
    crates = [
      "auxiliary"
      "channel"
      "log"
    ];
    meta.mainProgram = "isolated-vm-auxiliary";
    postFixup = ''
      wrapProgram $out/bin/isolated-vm-auxiliary \
        --suffix PATH : ${
          lib.makeBinPath [
            pkgs.openssh
            voidport
          ]
        }
    '';
  };

  attach =
    { configName, reservedPaths }:
    crate {
      name = "isolated-vm-attach";
      crates = [
        "attach"
        "service"
        "channel"
        "hostdo"
        "dialog"
        "auxiliary"
        "log"
        "registry"
      ];
      meta.mainProgram = "isolated-vm-attach";
      env = {
        ISOLATED_VM_CONFIG_NAME = configName;
        ISOLATED_VM_RESERVED_PATHS = lib.concatStringsSep ":" reservedPaths;
      };
    };

  display-host = crate {
    name = "isolated-vm-display-host";
    crates = [
      "display-host"
      "display-wire"
      "hostdo"
      "channel"
      "log"
    ];
  };

  display-guest = crate {
    name = "isolated-vm-display-guest";
    crates = [
      "display-guest"
      "display-wire"
      "channel"
      "log"
    ];
  };

  manager = crate {
    name = "isolated-vm-manager";
    crates = [
      "manager"
      "service"
      "channel"
      "log"
      "registry"
      "display-wire"
    ];
    meta.mainProgram = "isolated-vm-manager";
  };

  vm-logs = crate {
    name = "isolated-vm-logs";
    crates = [ "registry" ];
    meta.mainProgram = "isolated-vm-logs";
  };
}
