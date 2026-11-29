# SPDX-License-Identifier: MIT
{ pkgs, ftlproxy, ... }:
let
  inherit (ftlproxy.legacyPackages.${pkgs.stdenv.hostPlatform.system}.lib)
    stableKernelPackagesAttribute
    ;
in
{
  imports = [ ftlproxy.nixosModules.guest ];

  boot.kernelPackages = pkgs.${stableKernelPackagesAttribute};

  hardware.ftlproxy = {
    enable = true;
    vendorDrivers.enable = true;
  };
}
