# SPDX-License-Identifier: MIT
RENDER_NODE="$1"

exec bwrap --unshare-all --die-with-parent --new-session \
  --ro-bind /nix/store /nix/store \
  --ro-bind /sys /sys \
  --proc /proc \
  --dev /dev \
  --dev-bind "$RENDER_NODE" "$RENDER_NODE" \
  @relayLauncher@ relay --render-node "$RENDER_NODE"
