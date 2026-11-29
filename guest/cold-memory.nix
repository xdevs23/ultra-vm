{ ... }:

let
  second = 1000000;
in
{
  zramSwap.enable = true;

  boot.kernelParams = map (parameter: "damon_reclaim.${parameter}") [
    "min_age=${toString (30 * second)}"
    "quota_ms=50"
    "quota_sz=${toString (1024 * 1024 * 1024)}"
    "wmarks_high=1000"
    "wmarks_mid=999"
    "wmarks_low=0"
    "enabled=Y"
  ];
}
