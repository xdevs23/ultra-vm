# SPDX-License-Identifier: MIT
RENDER_NODE="$1"
DISPLAY_EXPORT_FD="${2:-}"

DISPLAY_ARGS=()
if [ -n "$DISPLAY_EXPORT_FD" ]; then
  DISPLAY_ARGS=(--display-export-fd "$DISPLAY_EXPORT_FD")
fi

exec bwrap --unshare-all --die-with-parent --new-session \
  --ro-bind /nix/store /nix/store \
  --ro-bind /sys /sys \
  --proc /proc \
  --dev /dev \
  --dev-bind "$RENDER_NODE" "$RENDER_NODE" \
  @relayLauncher@ relay --render-node "$RENDER_NODE" "${DISPLAY_ARGS[@]}"
