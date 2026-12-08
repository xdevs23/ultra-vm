set -euo pipefail
umask 077

RUN_BASE="${XDG_DATA_HOME:-$HOME/.local/share}/isolated-vm"
SERVERS_DIR="$RUN_BASE/voidport"
SERVER_DIR="$SERVERS_DIR/@voidportVersion@"
STATE_FILE="$SERVER_DIR/state.toml"
CONTROL_SOCK="$SERVER_DIR/control.sock"
VHOST_USER_SOCK="$SERVER_DIR/vhost-user.sock"
LOG_FILE="$SERVER_DIR/voidport.log"
PID_FILE="$SERVER_DIR/voidportd.pid"
LOCK_FILE="$SERVER_DIR/lock"

TOOL_ROOT="$SERVER_DIR/tool"
TOOL_PROGRAM="bin/isolated-vm-file-server"
PACKAGE="$(dirname "$(dirname "$(readlink -f "${BASH_SOURCE[0]}")")")"

PORT_FIRST=1024
PORT_LAST=1087

SERVER_OOM_SCORE_ADJ=900

LOCK_WAIT=60
STOP_WAIT=10

ctl() { @voidportCtl@ --socket "$CONTROL_SOCK" "$@"; }

fail() {
  echo "isolated-vm-file-server: $*" >&2
  exit 1
}

server_up() { ctl info >/dev/null 2>&1; }

process_running() {
  local state
  state="$(ps -o stat= -p "$1" 2>/dev/null || true)"
  [ -n "$state" ] && [ "${state:0:1}" != Z ]
}

take_lock() {
  mkdir -p "$SERVER_DIR"
  exec {LOCK_FD}>"$LOCK_FILE"
  flock -w "$1" "$LOCK_FD" || fail "timed out waiting for another VM to finish with the file server"
}

release_lock() { exec {LOCK_FD}>&-; }

NAMESPACE_PATTERN='^[0-9a-f]{8}-[0-9a-f]{32}$'

new_namespace_name() {
  [[ $1 =~ ^[0-9a-f]{8}$ ]] || fail "not a VM id: $1"
  printf '%s-%s\n' "$1" "$(od -An -tx1 -N16 /dev/urandom | tr -d ' \n')"
}

ours() { [[ $1 =~ $NAMESPACE_PATTERN ]]; }

supervisor_alive() {
  local vm_dir="$RUN_BASE/vms/${1%%-*}" pid
  pid="$(cat "$vm_dir/supervisor.pid" 2>/dev/null)" || return 1
  [ -n "$pid" ] || return 1
  tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null | grep -qF -- " $vm_dir "
}

server_process() {
  local pid
  pid="$(cat "$PID_FILE" 2>/dev/null)" || return 1
  [ "$(cat "/proc/$pid/comm" 2>/dev/null)" = voidportd ] || return 1
  tr '\0' ' ' < "/proc/$pid/cmdline" 2>/dev/null | grep -qF -- " $STATE_FILE " || return 1
  echo "$pid"
}

sees_server_process() { server_process >/dev/null; }

namespace_names() { ctl --json namespace list | jq -r '.result.namespaces[].name'; }

serves_a_live_vm() {
  local names name
  names="$(namespace_names)" || fail "the file server does not list its namespaces"
  while read -r name; do
    if ours "$name" && supervisor_alive "$name"; then
      return 0
    fi
  done <<< "$names"
  return 1
}

has_namespace() {
  local names
  names="$(namespace_names)" || fail "the file server does not list its namespaces"
  grep -qxF -- "$1" <<< "$names"
}

sweep_dead() {
  local name
  server_up || return 0
  sees_server_process || return 0
  while read -r name; do
    ours "$name" || continue
    supervisor_alive "$name" || ctl namespace delete "$name" >/dev/null 2>&1 || true
  done < <(namespace_names)
}

await_exit() { waitpid --timeout "$STOP_WAIT" --exited "$1" >/dev/null 2>&1; }

end_server_process() {
  local pid
  if ! pid="$(server_process)"; then
    rm -f "$PID_FILE"
    return 1
  fi
  rm -f "$PID_FILE"
  kill -TERM "$pid" 2>/dev/null || true
  if ! await_exit "$pid"; then
    echo "isolated-vm-file-server: the file server ignored SIGTERM, killing it" >&2
    kill -KILL "$pid" 2>/dev/null || true
    await_exit "$pid" || fail "the file server process $pid does not end"
  fi
}

stop_server() {
  rm -f "$TOOL_ROOT"
  end_server_process || return 0
  rm -f "$STATE_FILE"
}

stop_if_idle() {
  server_up || return 0
  [ "$(ctl --json info | jq -r '.result.namespaces')" = 0 ] || return 0
  stop_server
}

detach() {
  local log="$1" oom_score_adj=""
  shift
  if [ "$1" = --oom-score-adj ]; then
    oom_score_adj="$2"
    shift 2
  fi
  (
    local fd
    cd /
    for fd in /proc/self/fd/*; do
      fd="${fd##*/}"
      if [[ $fd =~ ^[0-9]+$ ]] && [ "$fd" -gt 2 ]; then
        eval "exec $fd>&-" 2>/dev/null || true
      fi
    done
    if [ -n "$oom_score_adj" ] && ! echo "$oom_score_adj" 2>/dev/null > /proc/self/oom_score_adj; then
      echo "isolated-vm-file-server: could not set oom_score_adj to $oom_score_adj" >&2
    fi
    exec setsid "$@" >>"$log" 2>&1 </dev/null
  ) &
}

root_tool() {
  nix-store --realise "$PACKAGE" --add-root "$TOOL_ROOT" --indirect >/dev/null \
    || fail "could not root the tool that manages the file server"
  take_lock "$LOCK_WAIT"
  server_up || rm -f "$TOOL_ROOT"
  release_lock
}

launch_server() {
  local pid
  detach "$LOG_FILE" --oom-score-adj "$SERVER_OOM_SCORE_ADJ" env GLIBC_TUNABLES="glibc.malloc.arena_max=2" @voidportd@ --state "$STATE_FILE" --control-socket "$CONTROL_SOCK"
  pid=$!
  echo "$pid" > "$PID_FILE"
  for _ in $(seq 1 100); do
    if server_up; then
      [ "$(cat "/proc/$pid/comm" 2>/dev/null)" = voidportd ] \
        || fail "the file server answers, but pid $pid is not it"
      ln -sfn "$PACKAGE" "$TOOL_ROOT"
      detach "$LOG_FILE" "$PACKAGE/$TOOL_PROGRAM" root-tool
      return 0
    fi
    process_running "$pid" || break
    sleep 0.1
  done
  return 1
}

recover_server() {
  end_server_process || true
  [ -e "$STATE_FILE" ] || return 1
  if launch_server; then
    if serves_a_live_vm; then
      return 0
    fi
  else
    echo "isolated-vm-file-server: the file server did not start from the state it left." \
      "It starts empty, and a running VM gets back only the shares of its launch." >&2
  fi
  stop_server
  rm -f "$STATE_FILE"
  return 1
}

start_server() {
  [ -e "$STATE_FILE" ] || : > "$LOG_FILE"
  recover_server && return 0
  launch_server && return 0
  tail -10 "$LOG_FILE" >&2 2>/dev/null || true
  fail "the file server did not come up"
}

vsock_port() {
  ctl --json info | jq -r '
    [.result.listeners[]
      | select(.transport == "vsock")
      | .endpoint
      | capture("(?<port>[0-9]+)$").port][0] // empty'
}

serve_on_vsock() {
  local port reply
  port="$(vsock_port)"
  if [ -n "$port" ]; then
    echo "$port"
    return 0
  fi
  for port in $(seq "$PORT_FIRST" "$PORT_LAST"); do
    reply="$(ctl --json listener add --vsock "$port" 2>&1 || true)"
    if [ "$(jq -r '.status // empty' <<< "$reply")" = ok ]; then
      echo "$port"
      return 0
    fi
    [ "$(jq -r '.error.code // empty' <<< "$reply")" = bind-failed ] \
      || fail "could not add a vsock listener: $reply"
  done
  fail "no free vsock port between $PORT_FIRST and $PORT_LAST for the file server"
}

serves_vhost_user() {
  local info
  info="$(ctl --json info)" || fail "the file server does not say where it listens"
  jq -e --arg path "$VHOST_USER_SOCK" '
    any(.result.listeners[];
      .transport == "vhost-user" and .endpoint == $path)' <<< "$info" >/dev/null
}

serve_on_vhost_user() {
  local reply
  serves_vhost_user && return 0
  reply="$(ctl --json listener add --vhost-user "$VHOST_USER_SOCK" 2>&1 || true)"
  [ "$(jq -r '.status // empty' <<< "$reply")" = ok ] \
    || fail "could not add the vhost-user listener: $reply"
}

compose_namespace() {
  local namespace="$1" rules="$2" mode path target names_file rule
  ctl namespace delete "$namespace" >/dev/null 2>&1 || true
  ctl namespace create --ownership map --uid-map uid:0 --gid-map gid:0 \
    --unmapped passthrough "$namespace" >/dev/null || return 1
  while IFS=$'\t' read -r mode path target names_file; do
    [ -n "$mode" ] || continue
    if [ "$mode" = immutable ]; then
      rule=(--immutable "$namespace" "$path")
    else
      rule=(--mode "$mode" "$namespace" "$path")
    fi
    [ -z "$target" ] || rule+=(--target "$target")
    [ -z "$names_file" ] || rule+=(--names-file "$names_file")
    ctl rule add "${rule[@]}" >/dev/null || return 1
  done < "$rules"
}

NAMESPACES=()
RULES_FILES=()
take_namespaces() {
  [ "$#" -gt 0 ] && [ $(($# % 2)) = 0 ] || fail "every namespace needs a rules file"
  while [ "$#" -gt 0 ]; do
    ours "$1" || fail "not an isolated-vm namespace name: $1"
    NAMESPACES+=("$1")
    RULES_FILES+=("$2")
    shift 2
  done
}

JOINED=""
abandon_join() {
  local namespace
  [ -z "$JOINED" ] || return 0
  for namespace in "${NAMESPACES[@]}"; do
    ctl namespace delete "$namespace" >/dev/null 2>&1 || true
  done
  stop_if_idle
}

sweep_other_versions() {
  local dir
  for dir in "$SERVERS_DIR"/*/; do
    dir="${dir%/}"
    [ "$dir" = "$SERVER_DIR" ] && continue
    [ -x "$dir/tool/$TOOL_PROGRAM" ] || continue
    "$dir/tool/$TOOL_PROGRAM" sweep-server >&2 || true
  done
}

join() {
  local vm_dir="$1" port index
  shift
  [ -d "$vm_dir" ] || fail "no such VM directory: $vm_dir"
  take_namespaces "$@"
  sweep_other_versions
  take_lock "$LOCK_WAIT"
  trap 'exit 1' INT TERM
  trap abandon_join EXIT
  server_up || start_server
  sweep_dead
  port="$(serve_on_vsock)"
  serve_on_vhost_user
  for index in "${!NAMESPACES[@]}"; do
    compose_namespace "${NAMESPACES[index]}" "${RULES_FILES[index]}" \
      || fail "could not compose the namespace ${NAMESPACES[index]}"
  done
  JOINED=1
  echo "$port"
}

serves_vsock_port() {
  local info
  info="$(ctl --json info)" || fail "the file server does not say where it listens"
  jq -e --arg port "$1" '
    any(.result.listeners[];
      .transport == "vsock" and (.endpoint | endswith(":" + $port)))' <<< "$info" >/dev/null
}

restore() {
  local port="$1" reply index
  shift
  [[ $port =~ ^[0-9]+$ ]] || fail "not a vsock port: $port"
  take_namespaces "$@"
  take_lock "$LOCK_WAIT"
  if ! server_up; then
    start_server
    sweep_dead
  fi
  if ! serves_vsock_port "$port"; then
    reply="$(ctl --json listener add --vsock "$port" 2>&1 || true)"
    [ "$(jq -r '.status // empty' <<< "$reply")" = ok ] \
      || fail "could not serve vsock port $port again: $reply"
  fi
  serve_on_vhost_user
  for index in "${!NAMESPACES[@]}"; do
    has_namespace "${NAMESPACES[index]}" && continue
    echo "isolated-vm-file-server: the file server lost ${NAMESPACES[index]}." \
      "It gets the shares of its launch back, without the rules added since." >&2
    compose_namespace "${NAMESPACES[index]}" "${RULES_FILES[index]}" \
      || fail "could not compose the namespace ${NAMESPACES[index]}"
  done
  release_lock
}

keep() {
  local port="$3" pid
  restore "$port" "$1" "$2" "${@:4}"
  pid="$(server_process)" || fail "the file server process is not visible from here"
  echo "$port"
  setpriv --pdeathsig=TERM waitpid --exited "$pid"
  fail "the file server ended"
}

leave() {
  local namespace
  take_lock "$LOCK_WAIT"
  if server_up || recover_server; then
    for namespace in "$@"; do
      ctl namespace delete "$namespace" >/dev/null 2>&1 || true
    done
    sweep_dead
    stop_if_idle
  fi
  release_lock
  sweep_other_versions
}

sweep_server() {
  take_lock 10
  if server_up || recover_server; then
    sweep_dead
    stop_if_idle
  fi
  release_lock
}

sweep() {
  sweep_server
  sweep_other_versions
}

case "${1-}" in
  name)
    [ "$#" = 2 ] || fail "usage: name <vm-id>"
    new_namespace_name "$2"
    ;;
  join)
    [ "$#" -ge 4 ] && [ $(($# % 2)) = 0 ] \
      || fail "usage: join <vm-dir> <namespace> <rules-file> [<namespace> <rules-file>]..."
    shift
    join "$@"
    ;;
  keep)
    [ "$#" -ge 4 ] && [ $(($# % 2)) = 0 ] \
      || fail "usage: keep <namespace> <rules-file> <vsock-port> [<namespace> <rules-file>]..."
    shift
    keep "$@"
    ;;
  leave)
    [ "$#" -ge 2 ] || fail "usage: leave <namespace>..."
    shift
    leave "$@"
    ;;
  sweep) sweep ;;
  sweep-server) sweep_server ;;
  root-tool) root_tool ;;
  socket) echo "$CONTROL_SOCK" ;;
  vhost-user-socket) echo "$VHOST_USER_SOCK" ;;
  log) tail -n "${2:-15}" "$LOG_FILE" 2>/dev/null || true ;;
  ctl)
    shift
    ctl "$@"
    ;;
  tui) exec @voidportd@ --tui --control-socket "$CONTROL_SOCK" ;;
  *) fail "usage: isolated-vm-file-server name|join|keep|leave|sweep|sweep-server|socket|vhost-user-socket|log|ctl|tui" ;;
esac
