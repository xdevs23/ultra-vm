#!/usr/bin/env bash
set -euo pipefail
base="$1"
vp="${VOIDPORT_TEST_BIN:?}"
pids=()
cleanup() {
  umount -l "$base/guest-parent/settings" "$base/guest-file-ro" "$base/guest-parent" "$base/guest-ro" "$base/guest-rw" "$base/guest-without-value" "$base/staging/launch-2" "$base/staging/launch-3" 2>/dev/null || true
  for pid in "${pids[@]}"; do kill "$pid" 2>/dev/null || true; done
  for pid in "${pids[@]}"; do wait "$pid" 2>/dev/null || true; done
}
trap cleanup EXIT
mkdir -p "$base/parent" "$base/shared" "$base/files"
printf 'file contents\n' > "$base/files/settings"
printf 'initial\n' > "$base/shared/value"
printf 'other\n' > "$base/shared/other"
shares=(
  "$base/parent|$base/guest-parent|rw|extra|$base/parent"
  "$base/shared|$base/guest-ro|ro|extra|$base/shared"
  "$base/files/settings|$base/guest-file-ro|ro|extra|$base/files/settings"
  "$base/files/settings|$base/guest-parent/settings|rw|extra|$base/files/settings"
  "$base/shared|$base/guest-rw|rw|extra|$base/shared"
  "$base/shared|$base/guest-without-value|ro|extra|$base/shared-without-value"
)
cat > "$base/state.toml" <<CONFIG
[server]
control_socket = "$base/control.sock"
[[server.listeners]]
transport = "unix"
path = "$base/data.sock"
CONFIG
"$vp/voidportd" --state "$base/state.toml" > "$base/server.log" 2>&1 &
pids+=("$!")
for ((i=0; i<100; i++)); do [ -S "$base/data.sock" ] && break; sleep .05; done
[ -S "$base/data.sock" ]
ctl() { "$vp/voidport-ctl" --socket "$base/control.sock" "$@"; }
RULES_FILE="$base/namespace-rules"
: > "$RULES_FILE"
# shellcheck source=/dev/null
source "$base/rules.sh"
share_rules "${shares[@]}"
add_rule hidden "$base/shared-without-value/value"
# shellcheck source=/dev/null
source "$base/compose.sh"
compose_namespace vm "$RULES_FILE" > /dev/null
socket="$base/data.sock"
url="voidport+unix://${socket//\//%2F}/@vm"
TEST_TABLE="$base/table"
cat > "$TEST_TABLE" <<TABLE
$base/parent $base/guest-parent direct directory rw
$base/shared $base/guest-ro direct directory ro
$base/files/settings $base/guest-file-ro direct file ro
$base/files/settings $base/guest-parent/settings direct file rw
$base/shared $base/guest-rw direct directory rw
$base/shared-without-value $base/guest-without-value direct directory ro
TABLE
bind_file() {
  for ((attempt=0; attempt<100; attempt++)); do mountpoint -q "$1" && break; sleep .05; done
  mount --bind "$1/$2" "$3"
}
start_mount() {
  local post="" target="${!#}"
  if [ "$target" = "$base/staging/launch-3" ]; then
    mountpoint -q "$base/guest-parent"
    mountpoint -q "$base/guest-ro"
    mountpoint -q "$base/guest-file-ro"
  fi
  while [ "$1" != voidport ]; do
    case "$1" in --property=ExecStartPost=*) post="${1#--property=ExecStartPost=}" ;; esac
    shift
  done
  shift
  (sleep .1; exec "$vp/voidport" "$@") > "$base/client-${#pids[@]}.log" 2>&1 &
  pids+=("$!")
  if [ -n "$post" ]; then
    read -ra post_command <<< "$post"
    "${post_command[@]}" &
    pids+=("$!")
  fi
}
# shellcheck source=/dev/null
source "$base/mount-loop.sh"
mount_shares "$url"
[ "$(cat "$base/guest-parent/settings")" = 'file contents' ]
printf 'changed\n' > "$base/guest-rw/value"
if (printf 'must fail\n' > "$base/guest-ro/value") 2>/dev/null; then
  echo 'read-only write unexpectedly succeeded' >&2
  exit 1
fi
[ "$(cat "$base/guest-ro/value")" = changed ]
if (printf 'must fail\n' > "$base/guest-file-ro") 2>/dev/null; then
  echo 'read-only file write unexpectedly succeeded' >&2
  exit 1
fi
printf 'changed file\n' > "$base/guest-parent/settings"
[ "$(cat "$base/guest-file-ro")" = 'changed file' ]
[ "$(cat "$base/guest-without-value/other")" = other ]
if [ -e "$base/guest-without-value/value" ]; then
  echo 'a file hidden in a second graft is visible' >&2
  exit 1
fi
printf 'PASS: mount ordering and independent permissions\n'
