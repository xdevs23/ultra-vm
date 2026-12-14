set -euo pipefail

ROLE="@role@"
PROG="@name@"
LAUNCH_EXTENSION="@launchExtension@"
ENABLE_GIT="@enableGit@"
MOUNT_PROJECT="@mountProject@"
WRITABLE_STORE="@writableStore@"
AUX_NAME=""
AUX_PORT=""
AUX_FILE_PORT=""
AUX_DETACH=""
if [ "$ROLE" = auxiliary ]; then
  _usage="usage: $PROG --name <name> [--port <port>] [--file-port <port>] [--detach]"
  while [ "$#" -gt 0 ]; do
    case "$1" in
      --detach) AUX_DETACH=1; shift ;;
      --name) AUX_NAME="${2-}"; shift 2 || shift ;;
      --name=*) AUX_NAME="${1#--name=}"; shift ;;
      --port) AUX_PORT="${2-}"; shift 2 || shift ;;
      --port=*) AUX_PORT="${1#--port=}"; shift ;;
      --file-port) AUX_FILE_PORT="${2-}"; shift 2 || shift ;;
      --file-port=*) AUX_FILE_PORT="${1#--file-port=}"; shift ;;
      *) echo "$_usage" >&2; exit 2 ;;
    esac
  done
  for _p in "$AUX_PORT" "$AUX_FILE_PORT"; do
    if [ -n "$_p" ] && ! { [[ $_p =~ ^[0-9]{1,5}$ ]] && [ "$_p" -ge 1 ] && [ "$_p" -le 65535 ]; }; then
      echo "$_usage, where a port is a number from 1 to 65535" >&2
      exit 2
    fi
  done
  if ! [[ $AUX_NAME =~ ^[A-Za-z0-9][A-Za-z0-9-]{0,62}$ ]]; then
    echo "usage: $PROG --name <name>, with 1 to 63 letters, digits and dashes" >&2
    exit 2
  fi
fi

check_path() {
  case "$1" in
    *[!A-Za-z0-9/._-]*)
      echo "$PROG: ERROR: $2 '$1' contains characters outside [A-Za-z0-9/._-]." >&2
      exit 1 ;;
  esac
}

PROJECT=""
LAUNCH_CWD=""
if [ "$ROLE" = project ]; then
  _raw_cwd="$(pwd -P; printf x)"
  LAUNCH_CWD="${_raw_cwd%$'\n'x}"
  case "$LAUNCH_CWD" in
    *[[:cntrl:]]*)
      echo "$PROG: ERROR: working directory contains control characters." >&2
      exit 1 ;;
  esac
  if [ "$MOUNT_PROJECT" = 1 ]; then
    PROJECT="$LAUNCH_CWD"
    check_path "$PROJECT" "project path"
    if [ "$PROJECT" = "/" ] || [ "$PROJECT" = "$HOME" ]; then
      echo "$PROG: ERROR: refusing to isolate '$PROJECT' — run from a project directory." >&2
      exit 1
    fi
  fi
fi

if [ ! -e /dev/kvm ]; then
  echo "$PROG: ERROR: /dev/kvm is not available, and $PROG requires hardware" >&2
  echo "  virtualization. Load the kvm module for your CPU (kvm_intel / kvm_amd) and make" >&2
  echo "  sure your user can open /dev/kvm." >&2
  exit 1
fi

RUN_BASE="${XDG_DATA_HOME:-$HOME/.local/share}/isolated-vm"
check_path "$RUN_BASE" "runtime base dir"
if [ -n "$AUX_NAME" ] && python3 -c '
import glob, json, sys
for f in glob.glob(sys.argv[1] + "/vms/*.json"):
    try:
        if json.load(open(f)).get("name") == sys.argv[2]:
            sys.exit(0)
    except Exception:
        pass
sys.exit(1)
' "$RUN_BASE" "$AUX_NAME"; then
  echo "$PROG: ERROR: an auxiliary named $AUX_NAME is already running." >&2
  exit 1
fi
mkdir -p "$RUN_BASE/vms"
chmod 700 "$RUN_BASE" "$RUN_BASE/vms"
@vmLogs@ prune "$RUN_BASE/vms" || true

VM_ID=""
VM_DIR=""
while :; do
  VM_ID="$(od -An -tx1 -N4 /dev/urandom | tr -d ' \n')"
  VM_DIR="$RUN_BASE/vms/$VM_ID"
  if [ ! -e "$RUN_BASE/vms/$VM_ID.json" ] && mkdir -m 700 "$VM_DIR" 2>/dev/null; then
    break
  fi
  if [ ! -e "$VM_DIR" ] && [ ! -L "$VM_DIR" ] && [ ! -e "$RUN_BASE/vms/$VM_ID.json" ]; then
    echo "$PROG: ERROR: could not create VM directory '$VM_DIR'." >&2
    exit 1
  fi
done
DATA_DIR="$VM_DIR/data"
check_path "$DATA_DIR" "runtime data dir"
mkdir -m 700 "$DATA_DIR"

REGISTRY_FILE=""
HANDOFF=""
SSH_UP=""
VM_PID=""
EXIT_REASON="boot-failed"
CLEANING_UP=0
cleanup() {
  local rc=$?
  CLEANING_UP=1
  trap '' INT TERM
  [ -n "$HANDOFF" ] && return 0
  if [ -s "$VM_DIR/serial.log" ]; then
    echo "$PROG: guest boot failed — last serial log lines:" >&2
    tail -20 "$VM_DIR/serial.log" >&2 || true
  fi
  if [ -s "$VM_DIR/gpu-relay.log" ]; then
    echo "$PROG: last GPU relay log lines:" >&2
    tail -20 "$VM_DIR/gpu-relay.log" >&2 || true
  fi
  if [ -s "$VM_DIR/voidport-keeper.log" ]; then
    echo "$PROG: last voidport keeper log lines:" >&2
    tail -20 "$VM_DIR/voidport-keeper.log" >&2 || true
  fi
  if [ -s "$VM_DIR/supervise.log" ]; then
    echo "$PROG: last supervisor log lines:" >&2
    tail -20 "$VM_DIR/supervise.log" >&2 || true
  fi
  if [ -n "$VM_PID" ]; then
    kill -- "-$VM_PID" 2>/dev/null || true
    wait "$VM_PID" 2>/dev/null || true
  fi
  [ -n "$REGISTRY_FILE" ] && rm -f "$REGISTRY_FILE" || true
  @vmLogs@ retain "$VM_DIR" \
    --vm-id "$VM_ID" --project "$PROJECT" --role "$ROLE" \
    --status "$rc" --reason "$EXIT_REASON" \
    || rm -f "$VM_DIR/gc-root" || true
}
on_signal() {
  local sig=$1
  if [ "$CLEANING_UP" -eq 1 ]; then return 0; fi
  trap '' INT TERM
  EXIT_REASON="terminated"
  exit $((128 + sig))
}
trap cleanup EXIT
trap 'on_signal 2' INT
trap 'on_signal 15' TERM

LAUNCHER="$(readlink -f "${BASH_SOURCE[0]}")"
nix-store --realise "$(dirname "$(dirname "$LAUNCHER")")" \
  --add-root "$VM_DIR/gc-root" --indirect >/dev/null

ENV_FILE="$DATA_DIR/env"
: > "$ENV_FILE"
chmod 600 "$ENV_FILE"

assignment() {
  printf "%s='%s'\n" "$1" "$(printf '%s' "$2" | sed "s/'/'\\\\''/g")"
}

emit_env() {
  assignment "$1" "$2" >> "$ENV_FILE"
}

: > "$DATA_DIR/session-args"
chmod 600 "$DATA_DIR/session-args"
for _arg in "$@"; do
  printf '%s\n' "$_arg" >> "$DATA_DIR/session-args"
done

git_name="" git_email="" _id_src="" signing_key="" CONFIG_DISPLAY_POLICY=""
CONFIG_MOUNTS=()
CONFIG_PATHS=()
CONFIG_PORT_MAPPINGS=()
CONFIG_ADD_HOSTS=()
CONFIG_LOGINS=()
AUX_FOLDERS=()
AUX_KEYS=()
if [ "$ROLE" = auxiliary ]; then
  _config_port="" _config_file_port=""
  while read -r _tag _value; do
    case "$_tag" in
      mount) AUX_FOLDERS+=("$_value") ;;
      authorized-key) AUX_KEYS+=("$_value") ;;
      port) _config_port="$_value" ;;
      file-port) _config_file_port="$_value" ;;
      config-path) CONFIG_PATHS+=("$_value") ;;
    esac
  done < <(@configTool@ --label "$PROG" --auxiliary "$AUX_NAME" || true)
  AUX_PORT="${AUX_PORT:-${_config_port:-$(python3 @auxPort@ "$AUX_NAME")}}"
  AUX_FILE_PORT="${AUX_FILE_PORT:-${_config_file_port:-$((AUX_PORT + 1))}}"
  if [ "$AUX_PORT" = "$AUX_FILE_PORT" ]; then
    echo "$PROG: ERROR: the port and the file port are both $AUX_PORT." >&2
    exit 1
  fi
  for _p in "$AUX_PORT" "$AUX_FILE_PORT"; do
    if ! python3 @auxPort@ --free "$_p"; then
      echo "$PROG: ERROR: port $_p is in use on this host. Choose another with --port or --file-port, or with \"auxiliaries.$AUX_NAME\" in the auxiliary config." >&2
      exit 1
    fi
  done
fi
if [ "$ROLE" = project ]; then
  while read -r _tag _value; do
    case "$_tag" in
      identity-name) git_name="$_value" ;;
      identity-email) git_email="$_value" ;;
      identity-source) _id_src="$_value" ;;
      signing-key) signing_key="$_value" ;;
      display-policy) CONFIG_DISPLAY_POLICY="$_value" ;;
      mount) CONFIG_MOUNTS+=("$_value") ;;
      port-mapping) CONFIG_PORT_MAPPINGS+=("$_value") ;;
      add-host) CONFIG_ADD_HOSTS+=("$_value") ;;
      login) CONFIG_LOGINS+=("$_value") ;;
      config-path) CONFIG_PATHS+=("$_value") ;;
    esac
  done < <(@configTool@ --label "$PROG" || true)
  if [ "$ENABLE_GIT" = 1 ]; then
    if [ -n "$git_name" ] && [ -n "$git_email" ]; then
      echo "[$PROG] guest git identity: $git_name <$git_email> (source: $_id_src)" >&2
      emit_env GIT_AUTHOR_NAME "$git_name"
      emit_env GIT_AUTHOR_EMAIL "$git_email"
      emit_env GIT_COMMITTER_NAME "$git_name"
      emit_env GIT_COMMITTER_EMAIL "$git_email"
    else
      echo "[$PROG] guest git identity: none (no agent config, no host git config)" >&2
    fi
  fi
  if [ "${#CONFIG_LOGINS[@]}" -gt 0 ]; then
    echo "[$PROG] stored logins, read-only: ${CONFIG_LOGINS[*]}" >&2
  fi
fi

DISPLAY_POLICY="${ISOLATED_VM_DISPLAY:-${CONFIG_DISPLAY_POLICY:-@defaultDisplayPolicy@}}"
case "$DISPLAY_POLICY" in
  off|ask|on) ;;
  *)
    echo "$PROG: ERROR: ISOLATED_VM_DISPLAY must be one of off, ask, on." >&2
    exit 1 ;;
esac

DETACH=0
case "${ISOLATED_VM_DETACH:-0}" in
  1|true) DETACH=1 ;;
  0|false) ;;
  *)
    echo "$PROG: ERROR: ISOLATED_VM_DETACH must be 0, 1, false, or true." >&2
    exit 1 ;;
esac
if [ "$ROLE" = project ] && [ "$DETACH" = 1 ]; then
  emit_env ISOLATED_VM_DETACHED 1
fi

_cv_id="$(od -An -tx1 -N6 /dev/urandom 2>/dev/null | tr -d ' \n')"
[ -n "$_cv_id" ] || _cv_id="$(printf '%04x%04x%04x' "$RANDOM" "$RANDOM" "$RANDOM")"
_cv_host="$(cat /proc/sys/kernel/hostname 2>/dev/null || true)"
_cv_host="${_cv_host%%.*}"
_cv_host="${_cv_host//[^A-Za-z0-9-]/-}"
if [ -n "$_cv_host" ]; then
  emit_env ISOLATED_VM_HOSTNAME "${_cv_id}-${_cv_host}"
else
  emit_env ISOLATED_VM_HOSTNAME "$_cv_id"
fi

[ -n "${TERM-}" ] && emit_env TERM "$TERM"
[ -n "${COLORTERM-}" ] && emit_env COLORTERM "$COLORTERM"
if [ -t 0 ]; then
  _size="$(stty size </dev/tty 2>/dev/null || true)"
  if [ -n "$_size" ]; then
    emit_env ISOLATED_VM_TTY_ROWS "${_size%% *}"
    emit_env ISOLATED_VM_TTY_COLS "${_size##* }"
  fi
fi
TI_ROOT=""
if [ -n "${TERM-}" ]; then
  _entry=""
  while read -r _d; do
    for _sub in "$TERM" "${TERM%%-*}"; do
      [ -n "$_sub" ] || continue
      _cand="$_d/${_sub:0:1}/$_sub"
      if [ -e "$_cand" ]; then _entry="$(readlink -f "$_cand")"; break 2; fi
    done
  done < <(infocmp -D 2>/dev/null || true)
  if [ -n "$_entry" ]; then
    TI_ROOT="$(dirname "$(dirname "$_entry")")"
  fi
fi

tz=""
if [ -n "${TZ-}" ]; then
  tz="$TZ"
elif [ -L /etc/localtime ]; then
  lt="$(readlink -f /etc/localtime 2>/dev/null || true)"
  case "$lt" in */zoneinfo/*) tz="${lt##*/zoneinfo/}" ;; esac
elif [ -r /etc/timezone ]; then
  tz="$(tr -d '[:space:]' < /etc/timezone 2>/dev/null || true)"
fi
[ -n "$tz" ] && emit_env TZ "$tz"

for _pv in "${!ISOLATED_VM_PASSTHROUGH_@}"; do
  _name="${_pv#ISOLATED_VM_PASSTHROUGH_}"
  case "$_name" in
    ''|*[!A-Za-z0-9_]*) continue ;;
  esac
  emit_env "$_name" "${!_pv}"
done

if [ "$ENABLE_GIT" = 1 ] && [ -n "$signing_key" ]; then
  gpg_tmp="$DATA_DIR/gpg-key.asc"
  if ! gpg --batch --quiet --export-secret-subkeys "${signing_key}!" \
         > "$gpg_tmp" 2>/dev/null || [ ! -s "$gpg_tmp" ]; then
    echo "$PROG: ERROR: could not export signing subkey '$signing_key' from the host keyring (no such key, or no secret subkey?). Aborting." >&2
    exit 1
  fi
  chmod 600 "$gpg_tmp"
  if ! gpg --list-packets "$gpg_tmp" 2>/dev/null | awk '
        /^:secret key packet:/ { inprim=1; ok=0; next }
        /^:secret sub key packet:/ { inprim=0; next }
        /^:/ { if (inprim && !ok) { bad=1 } ; inprim=0 ; next }
        { if (inprim && $0 ~ /gnu-dummy/) ok=1 }
        END { if (inprim && !ok) bad=1; exit (bad?1:0) }
      '; then
    echo "$PROG: ERROR: refusing to proceed — the exported blob contains REAL primary secret key material. Your main key would enter the VM. Aborting." >&2
    exit 1
  fi
  emit_env ISOLATED_VM_GPG_SIGNINGKEY "$signing_key"
fi

VM_STORE_PATHS=(@reservedPaths@)
overlaps_vm_store() {
  local _path _store_path
  _path="$(realpath -m -s -- "$1")"
  for _store_path in "${VM_STORE_PATHS[@]}"; do
    case "$_path" in "$_store_path" | "$_store_path"/*) return 0 ;; esac
    case "$_store_path" in "$_path"/*) return 0 ;; esac
  done
  [ "$_path" = / ]
}

SHARES=()
add_share() {
  check_path "$1" "graft source"
  check_path "$2" "graft mountpoint"
  check_path "${5:-$1}" "graft namespace path"
  if overlaps_vm_store "$2"; then
    echo "$PROG: ERROR: cannot mount $1 at $2, which overlaps the Nix store of the VM. Choose a destination outside it." >&2
    exit 1
  fi
  SHARES+=("$1|$2|$3|${4:-core}|${5:-$1}")
}

if [ -n "$TI_ROOT" ] && [ -d "$TI_ROOT" ]; then
  add_share "$TI_ROOT" /run/host-terminfo ro
fi

EXTENSION_RULES=()
if [ "$ROLE" = project ]; then
  if [ "$MOUNT_PROJECT" = 1 ]; then
    add_share "$PROJECT" "$PROJECT" rw
    emit_env ISOLATED_VM_PROJECT_DIR "$PROJECT"
  fi

  if [ -n "$LAUNCH_EXTENSION" ]; then
    _extension_lines="$(ISOLATED_VM_GUEST_CWD="${PROJECT:-/root}" "$LAUNCH_EXTENSION" "$LAUNCH_CWD" "$VM_DIR" "$DATA_DIR")" || {
      echo "$PROG: ERROR: the launch extension $LAUNCH_EXTENSION failed." >&2
      exit 1
    }
    while IFS=$'\t' read -r _tag _first _second _third _fourth; do
      case "$_tag" in
        '') ;;
        share) add_share "$_first" "$_second" "$_third" core "$_fourth" ;;
        rule) EXTENSION_RULES+=("$_first|$_second|$_third") ;;
        env) emit_env "$_first" "$_second" ;;
        *)
          echo "$PROG: ERROR: the launch extension printed a line of unknown kind '$_tag'." >&2
          exit 1
          ;;
      esac
    done <<< "$_extension_lines"
  fi

  add_extra_mount() {
    local _src="$1" _dst="$2" _mode="$3" _from="$4" _abs
    if [ ! -d "$_src" ] && [ ! -f "$_src" ]; then
      echo "$PROG: ERROR: mount source '$_src' ($_from) does not exist or is not a regular file or directory." >&2
      exit 1
    fi
    _abs="$(readlink -f "$_src")"
    add_share "$_abs" "${_dst:-$_abs}" "$_mode" extra
  }

  if [ -n "${ISOLATED_VM_MOUNTS-}" ]; then
    IFS=',' read -ra _mounts <<< "$ISOLATED_VM_MOUNTS"
    for m in "${_mounts[@]}"; do
      m="${m#"${m%%[![:space:]]*}"}"; m="${m%"${m##*[![:space:]]}"}"
      [ -n "$m" ] || continue
      _mmode=rw
      case "$m" in
        *:ro) _mmode=ro; m="${m%:ro}" ;;
        *:rw) m="${m%:rw}" ;;
      esac
      add_extra_mount "$m" "" "$_mmode" ISOLATED_VM_MOUNTS
    done
  fi

  for _cm in "${CONFIG_MOUNTS[@]}"; do
    IFS='|' read -r _cm_src _cm_dst _cm_mode <<< "$_cm"
    add_extra_mount "$_cm_src" "$_cm_dst" "$_cm_mode" "the agent config"
  done
fi

mapfile -t _claimed_cids < <(python3 -c '
import glob, json, sys
for f in glob.glob(sys.argv[1] + "/vms/*.json"):
    try:
        print(json.load(open(f)).get("vsockCid", 0))
    except Exception:
        pass
' "$RUN_BASE" 2>/dev/null)

CID_CLAIM_DIR="$RUN_BASE/cids"
mkdir -p "$CID_CLAIM_DIR"
chmod 700 "$CID_CLAIM_DIR"

VSOCK_CID=""
_rejected=()
while [ -z "$VSOCK_CID" ]; do
  if ! _candidate="$(python3 @cidProbe@ \
    --port-base 49152 --port-base 50176 --port-base 51200 \
    "${_claimed_cids[@]}" "${_rejected[@]}")"; then
    echo "$PROG: ERROR: no free vsock context id for the namespace channel." >&2
    exit 1
  fi
  exec {_claim_fd}>"$CID_CLAIM_DIR/$_candidate"
  if flock -n "$_claim_fd"; then
    VSOCK_CID="$_candidate"
  else
    exec {_claim_fd}>&-
    _rejected+=("$_candidate")
  fi
done

HOSTDO_PORT=$((49152 + VSOCK_CID))
SHARE_PORT=$((50176 + VSOCK_CID))
DISPLAY_PORT=""
if [ "$ROLE" = project ]; then
  DISPLAY_PORT=$((51200 + VSOCK_CID))
fi

NAMESPACE="$(@fileServer@ name "$VM_ID")"
VOIDPORT_CTL="$(@fileServer@ socket)"
emit_env ISOLATED_VM_NAMESPACE "$NAMESPACE"
STORE_NAMESPACE="$(@fileServer@ name "$VM_ID")"
emit_env ISOLATED_VM_STORE_NAMESPACE "$STORE_NAMESPACE"

rule_line() { printf '%s\t%s\t%s\t%s\n' "$1" "$2" "${3-}" "${4-}"; }

rule_line immutable @hostStore@ @storeDir@ "@storePaths@" > "$VM_DIR/store-rules"

RULES_FILE="$VM_DIR/namespace-rules"
: > "$RULES_FILE"
add_rule() { rule_line "$@" >> "$RULES_FILE"; }

cp "@regInfo@/registration" "$DATA_DIR/registration"
chmod 644 "$DATA_DIR/registration"

declare -A _graft_modes=()
for _s in "${SHARES[@]}"; do
  IFS='|' read -r _src _dst _mode _kind _ns <<< "$_s"
  if [ "${_graft_modes[$_ns]-}" != rw ]; then
    _graft_modes["$_ns"]="$_mode"
  fi
done
_rule_seen=""
for _s in "${SHARES[@]}"; do
  IFS='|' read -r _src _dst _mode _kind _ns <<< "$_s"
  case "$_rule_seen" in
    *"|$_ns|"*) continue ;;
  esac
  _rule_seen="$_rule_seen|$_ns|"
  add_rule "${_graft_modes[$_ns]}" "$_ns" "$_src"
done
for _er in "${EXTENSION_RULES[@]}"; do
  IFS='|' read -r _er_mode _er_path _er_target <<< "$_er"
  add_rule "$_er_mode" "$_er_path" "$_er_target"
done
for _cp in "${CONFIG_PATHS[@]}"; do
  add_rule hidden "$_cp"
done
add_rule hidden "$RUN_BASE/auxiliaries"
for _af in "${AUX_FOLDERS[@]}"; do
  IFS='|' read -r _af_src _ _af_mode <<< "$_af"
  if [ ! -d "$_af_src" ]; then
    echo "$PROG: WARNING: skipping the folder $_af_src: it is not a directory on this host." >&2
    continue
  fi
  if overlaps_vm_store "$_af_src" || overlaps_vm_store "$(readlink -f -- "$_af_src")"; then
    echo "$PROG: WARNING: skipping the folder $_af_src: it overlaps the Nix store of the VM." >&2
    continue
  fi
  add_rule "$_af_mode" "$_af_src" "$_af_src"
done

DIRECT_IO="${ISOLATED_VM_DIRECT_IO:-none}"
case "$DIRECT_IO" in
  bulk|all|none) ;;
  *)
    echo "$PROG: ERROR: ISOLATED_VM_DIRECT_IO must be one of bulk, all, none." >&2
    exit 1 ;;
esac

: > "$DATA_DIR/voidport-mounts"
chmod 600 "$DATA_DIR/voidport-mounts"
for _s in "${SHARES[@]}"; do
  IFS='|' read -r _src _dst _mode _kind _ns <<< "$_s"
  _caching=cached
  case "$DIRECT_IO" in
    all) _caching=direct ;;
    bulk) [ "$_kind" = "extra" ] && _caching=direct ;;
  esac
  _type=directory
  [ -f "$_src" ] && _type="file"
  printf '%s %s %s %s %s\n' "$_ns" "$_dst" "$_caching" "$_type" "$_mode" >> "$DATA_DIR/voidport-mounts"
done

HOSTFWDS=()
if [ -n "${ISOLATED_VM_PORTS-}" ]; then
  IFS=',' read -ra _ports <<< "$ISOLATED_VM_PORTS"
  for p in "${_ports[@]}"; do
    p="${p#"${p%%[![:space:]]*}"}"; p="${p%"${p##*[![:space:]]}"}"
    [ -n "$p" ] || continue
    _addr="" _hp="" _gp=""
    case "$p" in
      *:*:*) _addr="${p%%:*}"; _rest="${p#*:}"; _hp="${_rest%%:*}"; _gp="${_rest#*:}" ;;
      *:*)   _hp="${p%%:*}"; _gp="${p#*:}" ;;
      *)     _hp="$p"; _gp="$p" ;;
    esac
    case "$_hp$_gp" in
      ''|*[!0-9]*)
        echo "$PROG: ERROR: unsupported ISOLATED_VM_PORTS entry '$p' (expected PORT, HOST:GUEST or ADDR:HOST:GUEST)." >&2
        exit 1 ;;
    esac
    case "$_addr" in
      *[!0-9.]*)
        echo "$PROG: ERROR: host address in ISOLATED_VM_PORTS entry '$p' must be a bare IPv4 address." >&2
        exit 1 ;;
    esac
    HOSTFWDS+=("tcp:$_addr:$_hp-:$_gp")
  done
fi

: > "$DATA_DIR/hosts"
chmod 600 "$DATA_DIR/hosts"
_addhosts=("${CONFIG_ADD_HOSTS[@]}")
if [ "${ISOLATED_VM_ADD_HOSTS+x}" = x ]; then
  IFS=',' read -ra _addhosts <<< "$ISOLATED_VM_ADD_HOSTS"
fi
for h in "${_addhosts[@]}"; do
  h="${h#"${h%%[![:space:]]*}"}"; h="${h%"${h##*[![:space:]]}"}"
  [ -n "$h" ] || continue
  _hname="${h%%:*}"
  _hip="${h#*:}"
  if [ -z "$_hname" ] || [ -z "$_hip" ] || [ "$_hname" = "$h" ]; then
    echo "$PROG: ERROR: unsupported ISOLATED_VM_ADD_HOSTS entry '$h' (expected name:ip)." >&2
    exit 1
  fi
  case "$_hname$_hip" in
    *[!A-Za-z0-9.:_-]*)
      echo "$PROG: ERROR: ISOLATED_VM_ADD_HOSTS entry '$h' contains characters outside [A-Za-z0-9.:_-]." >&2
      exit 1 ;;
  esac
  printf '%s %s\n' "$_hip" "$_hname" >> "$DATA_DIR/hosts"
done

: > "$DATA_DIR/port-maps"
chmod 600 "$DATA_DIR/port-maps"
_maps=("${CONFIG_PORT_MAPPINGS[@]}")
if [ "${ISOLATED_VM_PORT_MAPPING+x}" = x ]; then
  IFS=',' read -ra _maps <<< "$ISOLATED_VM_PORT_MAPPING"
fi
for m in "${_maps[@]}"; do
  m="${m#"${m%%[![:space:]]*}"}"; m="${m%"${m##*[![:space:]]}"}"
  [ -n "$m" ] || continue
  IFS=':' read -r _hp _gaddr _gp _rest <<< "$m"
  if [ -z "$_hp" ] || [ -z "$_gaddr" ] || [ -z "$_gp" ] || [ -n "${_rest:-}" ]; then
    echo "$PROG: ERROR: unsupported ISOLATED_VM_PORT_MAPPING entry '$m' (expected HOSTPORT:GUESTADDR:GUESTPORT)." >&2
    exit 1
  fi
  case "$_hp$_gp" in
    ''|*[!0-9]*)
      echo "$PROG: ERROR: non-numeric port in ISOLATED_VM_PORT_MAPPING entry '$m'." >&2
      exit 1 ;;
  esac
  case "$_gaddr" in
    *[!0-9.]*)
      echo "$PROG: ERROR: GUESTADDR in '$m' must be a bare IPv4 address (it is bound inside the guest)." >&2
      exit 1 ;;
  esac
  printf '%s %s %s\n' "$_gaddr" "$_gp" "$_hp" >> "$DATA_DIR/port-maps"
done

mkdir -p "$DATA_DIR/ssh"
ssh-keygen -q -t ed25519 -N "" -f "$DATA_DIR/ssh/id"
HOST_KEY_DIR="$DATA_DIR/ssh"
if [ "$ROLE" = auxiliary ]; then
  HOST_KEY_DIR="$RUN_BASE/auxiliaries/$AUX_NAME"
  mkdir -p "$HOST_KEY_DIR"
  chmod 700 "$RUN_BASE/auxiliaries" "$HOST_KEY_DIR"
fi
for _type in ed25519 rsa ecdsa; do
  _key="$HOST_KEY_DIR/ssh_host_${_type}_key"
  if [ ! -s "$_key" ] || [ ! -s "$_key.pub" ]; then
    rm -f "$_key" "$_key.pub"
    _bits=()
    [ "$_type" = rsa ] && _bits=(-b 2048)
    ssh-keygen -q -t "$_type" "${_bits[@]}" -N "" -f "$_key"
  fi
  [ "$HOST_KEY_DIR" = "$DATA_DIR/ssh" ] || cp "$_key" "$_key.pub" "$DATA_DIR/ssh/"
done

{
  cat "$DATA_DIR/ssh/id.pub"
  for _key in "${AUX_KEYS[@]}"; do printf '%s\n' "$_key"; done
} > "$DATA_DIR/ssh/authorized_keys"
chmod 600 "$DATA_DIR/ssh/authorized_keys"

od -An -tx1 -N32 /dev/urandom | tr -d ' \n' > "$DATA_DIR/session-token"
chmod 600 "$DATA_DIR/session-token"

SSH_HOST="vsock-$VSOCK_CID"

SSH_PROXY="@socat@ - VSOCK-CONNECT:$VSOCK_CID:22"

emit_env ISOLATED_VM_HOSTDO_PORT "$HOSTDO_PORT"
printf '%s\n' "$HOSTDO_PORT" > "$DATA_DIR/hostdo-port"
chmod 600 "$DATA_DIR/hostdo-port"

printf '%s\n' "$SHARE_PORT" > "$DATA_DIR/share-port"
chmod 600 "$DATA_DIR/share-port"
if [ -n "$DISPLAY_PORT" ]; then
  emit_env ISOLATED_VM_DISPLAY_PORT "$DISPLAY_PORT"
  printf '%s\n' "$DISPLAY_PORT" > "$DATA_DIR/display-port"
  chmod 600 "$DATA_DIR/display-port"
fi
if [ "$ROLE" = auxiliary ]; then
  printf '%s\n' "$AUX_NAME" > "$DATA_DIR/auxiliary-name"
  chmod 600 "$DATA_DIR/auxiliary-name"
fi

emit_env ISOLATED_VM_DIRECT_IO "$DIRECT_IO"

printf '%s ssh-ed25519 %s\n' "$SSH_HOST" \
  "$(awk '{print $2}' "$DATA_DIR/ssh/ssh_host_ed25519_key.pub")" > "$DATA_DIR/known_hosts"
chmod 600 "$DATA_DIR/known_hosts"

MEM="${ISOLATED_VM_MEM:-$(awk '/MemTotal/ {printf "%d", $2/1024}' /proc/meminfo)}"
VCPU="${ISOLATED_VM_VCPU:-$(nproc)}"
BALLOON="${ISOLATED_VM_BALLOON:-true}"
case "$MEM$VCPU" in
  ''|*[!0-9]*)
    echo "$PROG: ERROR: ISOLATED_VM_MEM and ISOLATED_VM_VCPU must be plain numbers." >&2
    exit 1 ;;
esac

GPU_NODE=
if [ "${ISOLATED_VM_GPU:-true}" = "false" ] || [ "${ISOLATED_VM_GPU:-true}" = "0" ]; then
  :
elif GPU_NODE="$(@relayLauncher@ render-node)"; then
  printf '%s\n' "$GPU_NODE" > "$VM_DIR/gpu-render-node"
else
  GPU_NODE=
  echo "$PROG: the VM starts without a GPU, for the reason above." >&2
fi

QEMU_ARGS="$VM_DIR/qemu-args"
{
  printf -- '-m\n%sM\n' "$MEM"
  printf -- '-smp\n%s\n' "$VCPU"
  printf -- '-object\nmemory-backend-memfd,id=ram,size=%sM,share=on\n' "$MEM"
  printf -- '-machine\nmemory-backend=ram\n'
  if [ -n "$GPU_NODE" ]; then
    printf -- '-readconfig\n%s\n' "@gpuDeviceConfig@"
  fi
  if [ "$BALLOON" = "true" ]; then
    printf -- '-device\nvirtio-balloon-pci,free-page-reporting=on,id=balloon0,deflate-on-oom=on\n'
  fi
  printf -- '-fsdev\nlocal,id=ivmfs0,path=%s,security_model=none,readonly=on\n' "$DATA_DIR"
  printf -- '-device\nvirtio-9p-pci,fsdev=ivmfs0,mount_tag=ivm-runtime\n'
  printf -- '-device\nvhost-vsock-pci,guest-cid=%s\n' "$VSOCK_CID"
  printf -- '-chardev\nsocket,id=voidport,path=@voidportSocket@\n'
  printf -- '-device\nvhost-user-fs-pci,chardev=voidport,tag=@voidportTag@,num-request-queues=@voidportQueues@,queue-size=@voidportVqSize@\n'
} > "$QEMU_ARGS"

if [ -n "${ISOLATED_VM_STORE_RW_GB-}" ]; then
  if [ "$WRITABLE_STORE" != 1 ]; then
    echo "$PROG: ERROR: ISOLATED_VM_STORE_RW_GB cannot be used when writableStore is disabled." >&2
    exit 1
  fi
  case "$ISOLATED_VM_STORE_RW_GB" in
    ''|*[!0-9]*)
      echo "$PROG: ERROR: ISOLATED_VM_STORE_RW_GB must be a plain number of gigabytes." >&2
      exit 1 ;;
  esac
  touch "$VM_DIR/store-rw.img"
  chattr +C "$VM_DIR/store-rw.img" 2>/dev/null || true
  truncate -s "$((ISOLATED_VM_STORE_RW_GB * 1024))M" "$VM_DIR/store-rw.img"
  mkfs.ext4 -q "$VM_DIR/store-rw.img"
fi

if [ ! -e /dev/vhost-vsock ]; then
  echo "$PROG: ERROR: /dev/vhost-vsock is missing, so the guest has no channel to its" >&2
  echo "  filesystems. Load the vhost_vsock module (modprobe vhost_vsock) and make sure" >&2
  echo "  your user can open the device." >&2
  exit 1
fi

RUNNER="@runner@"

SHARE_LISTEN="127.0.0.1:0"
[ "$ROLE" = auxiliary ] && SHARE_LISTEN="0.0.0.0:$AUX_FILE_PORT"
EXPORT_RECORD=()
[ "$ROLE" = auxiliary ] && EXPORT_RECORD=("$RUN_BASE/auxiliaries/$AUX_NAME/exports.json")
_boot_target="${AUX_NAME:-$PROJECT}"
if [ -n "$_boot_target" ]; then
  echo "$PROG: booting $_boot_target (id $VM_ID) ..." >&2
else
  echo "$PROG: booting (id $VM_ID) ..." >&2
fi
setsid @supervise@ \
  "$VM_DIR" "$DATA_DIR" "$RUNNER" \
  "$RUN_BASE/vms/$VM_ID.json" "$VM_ID" "${PROJECT:-$PROG}" "$VSOCK_CID" \
  "$HOSTDO_PORT" "$NAMESPACE" "$STORE_NAMESPACE" "$ROLE" "$SHARE_PORT" "$SHARE_LISTEN" \
  "$DISPLAY_PORT" "$DISPLAY_POLICY" \
  ${EXPORT_RECORD[@]+"${EXPORT_RECORD[@]}"} \
  </dev/null >"$VM_DIR/supervise.log" 2>&1 &
VM_PID=$!

{
  assignment ISOLATED_VM_ID "$VM_ID"
  assignment ISOLATED_VM_HOST_PID "$VM_PID"
  assignment ISOLATED_VM_VSOCK_CID "$VSOCK_CID"
  assignment ISOLATED_VM_FILE_SERVER "@fileServer@"
} > "$DATA_DIR/facts"
chmod 600 "$DATA_DIR/facts"

for _ in $(seq 1 150); do
  [ -S "$VM_DIR/control.socket" ] && break
  kill -0 "$VM_PID" 2>/dev/null || break
  sleep 0.2
done
if ! kill -0 "$VM_PID" 2>/dev/null; then
  echo "$PROG: ERROR: the VM could not be started." >&2
  tail -10 "$VM_DIR/supervise.log" >&2 2>/dev/null || true
  exit 1
fi
if [ ! -S "$VM_DIR/control.socket" ]; then
  echo "$PROG: ERROR: qemu never created its control socket; serial boot log: $VM_DIR/serial.log" >&2
  exit 1
fi

REGISTRY_FILE="$RUN_BASE/vms/$VM_ID.json"
_project_json=""
if [ -n "$PROJECT" ]; then
  _project_json="\"project\":\"$PROJECT\","
fi
cat > "$REGISTRY_FILE" <<EOF
{"id":"$VM_ID","launcher":"$PROG",${_project_json}"name":"$AUX_NAME","pid":$VM_PID,"vmDir":"$VM_DIR","control":"$VM_DIR/control.socket","sshHost":"$SSH_HOST","voidportControl":"$VOIDPORT_CTL","fileServer":"@fileServer@","voidportNamespace":"$NAMESPACE","vsockCid":$VSOCK_CID}
EOF

for _ in $(seq 1 100); do
  [ -S "$VM_DIR/control.socket" ] && break
  kill -0 "$VM_PID" 2>/dev/null || break
  sleep 0.2
done
if [ ! -S "$VM_DIR/control.socket" ]; then
  echo "$PROG: ERROR: qemu never created its control socket; serial boot log: $VM_DIR/serial.log" >&2
  exit 1
fi

QMP_IN="$VM_DIR/qmp-in.json"
{
  printf '{"execute":"qmp_capabilities"}\n'
  for _fwd in ${HOSTFWDS[@]+"${HOSTFWDS[@]}"}; do
    printf '{"execute":"human-monitor-command","arguments":{"command-line":"hostfwd_add u0 %s"}}\n' "$_fwd"
  done
} > "$QMP_IN"
_qmp_out="$(socat -T3 - "UNIX:$VM_DIR/control.socket,shut-none" < "$QMP_IN" 2>&1 || true)"
if printf '%s' "$_qmp_out" | grep -q '"return": *"[^"]'; then
  echo "$PROG: ERROR: qemu refused a port forward:" >&2
  printf '%s\n' "$_qmp_out" | grep '"return": *"[^"]' >&2
  exit 1
fi

if [ "$ROLE" = auxiliary ]; then
  _reply="$(printf '{"execute":"qmp_capabilities"}\n{"execute":"human-monitor-command","arguments":{"command-line":"hostfwd_add u0 tcp:0.0.0.0:%s-:7400"}}\n' "$AUX_PORT" \
    | socat -T3 - "UNIX:$VM_DIR/control.socket,shut-none" 2>&1 || true)"
  if printf '%s' "$_reply" | grep -q '"return": *"[^"]'; then
    echo "$PROG: ERROR: port $AUX_PORT could not be forwarded to the auxiliary: $_reply" >&2
    exit 1
  fi
fi

echo "$PROG: waiting for the guest to come up on $SSH_HOST ..." >&2
for _ in $(seq 1 150); do
  if ssh -o BatchMode=yes -o ConnectTimeout=2 \
       -i "$DATA_DIR/ssh/id" -o IdentitiesOnly=yes \
       -o ProxyCommand="$SSH_PROXY" \
       -o UserKnownHostsFile="$DATA_DIR/known_hosts" \
       -o StrictHostKeyChecking=yes -o LogLevel=ERROR \
       "root@$SSH_HOST" true 2>/dev/null; then
    SSH_UP=1
    break
  fi
  kill -0 "$VM_PID" 2>/dev/null || break
  sleep 4
done

SSH_BASE=(-o BatchMode=yes -i "$DATA_DIR/ssh/id"
          -o IdentitiesOnly=yes -o ProxyCommand="$SSH_PROXY"
          -o UserKnownHostsFile="$DATA_DIR/known_hosts"
          -o StrictHostKeyChecking=yes -o LogLevel=ERROR)

if [ -n "$SSH_UP" ] && [ "$ROLE" = auxiliary ]; then
  _address="$(ip -j -4 route get 1.1.1.1 2>/dev/null | python3 -c '
import json, sys
print(json.load(sys.stdin)[0].get("prefsrc", ""))
' 2>/dev/null || true)"
  echo "$PROG: $AUX_NAME listens on TCP port $AUX_PORT and serves this host's folders on TCP port $AUX_FILE_PORT; a firewall here has to let both in" >&2
  echo "connect from a VM with:" >&2
  echo "  isolated-vm-auxiliary connect --target ${_address:-<this machine>}:$AUX_PORT --name $AUX_NAME" >&2
  : > "$VM_DIR/handed-off"
  HANDOFF=1
  if [ -n "$AUX_DETACH" ]; then
    echo "$PROG: running detached (attach with 'isolated-vm-attach $AUX_NAME', stop with 'isolated-vm-manager stop $AUX_NAME')" >&2
    exit 0
  fi
  echo "$PROG: attached (detach with ^\\, stop with 'isolated-vm-manager stop $AUX_NAME')" >&2
  exec @attach@ "$VM_ID"
fi

if [ -n "$SSH_UP" ]; then
  echo "$PROG: waiting for the guest to mount its filesystems ..." >&2
  _mounted=""
  for _ in $(seq 1 60); do
    if [ "$MOUNT_PROJECT" = 1 ]; then
      if ssh "${SSH_BASE[@]}" -o ConnectTimeout=4 "root@$SSH_HOST" \
           "test -d $(printf '%q' "$PROJECT") && mountpoint -q $(printf '%q' "$PROJECT")" 2>/dev/null; then
        _mounted=1
        break
      fi
    else
      _svc_out="$(ssh "${SSH_BASE[@]}" -o ConnectTimeout=4 "root@$SSH_HOST" \
        'systemctl show -p ActiveState -p Result --value isolated-vm-voidport.service' 2>/dev/null || true)"
      _svc_state="" _svc_result=""
      {
        IFS= read -r _svc_state || true
        IFS= read -r _svc_result || true
      } <<< "$_svc_out"
      case "$_svc_state:$_svc_result" in
        active:*)
          _mounted=1
          break
          ;;
        failed:*)
          break
          ;;
        *:""|*:success)
          ;;
        *)
          break
          ;;
      esac
    fi
    kill -0 "$VM_PID" 2>/dev/null || break
    sleep 2
  done
  if [ -z "$_mounted" ]; then
    if [ "$MOUNT_PROJECT" = 1 ]; then
      echo "$PROG: ERROR: the guest never mounted $PROJECT." >&2
    else
      echo "$PROG: ERROR: the guest never finished mounting its filesystems." >&2
    fi
    echo "  --- file server ---" >&2
    @fileServer@ log 15 >&2
    echo "  --- guest mount service and kernel log ---" >&2
    ssh "${SSH_BASE[@]}" -o ConnectTimeout=4 "root@$SSH_HOST" \
      'journalctl -u isolated-vm-voidport --no-pager -n 25; journalctl -k --grep voidport --no-pager -n 10 || true' >&2 2>/dev/null \
      || echo "  (could not reach the guest to read them)" >&2
    exit 1
  fi

  if [ "$DETACH" = 1 ]; then
    if ! ssh "${SSH_BASE[@]}" -o ConnectTimeout=4 "root@$SSH_HOST" \
         'systemctl start --no-block isolated-vm-session.service' 2>/dev/null; then
      echo "$PROG: ERROR: failed to start the guest session." >&2
      exit 1
    fi
    : > "$VM_DIR/handed-off"
    HANDOFF=1
    echo "$PROG: running detached (attach with 'isolated-vm-attach $VM_ID', stop with 'isolated-vm-manager stop $VM_ID')" >&2
    exit 0
  fi

  : > "$VM_DIR/handed-off"
  HANDOFF=1
  echo "$PROG: attached (detach with ^\\, stop with 'isolated-vm-manager stop $VM_ID')" >&2
  exec @attach@ "$VM_ID"
fi

if ! kill -0 "$VM_PID" 2>/dev/null; then
  echo "$PROG: the VM exited during boot." >&2
else
  echo "$PROG: the guest never came up." >&2
fi
false
