set -euo pipefail

VM_DIR="$1"
DATA_DIR="$2"
RUNNER="$3"
REGISTRY_FILE="$4"
VM_ID="$5"
PROJECT="$6"
VSOCK_CID="$7"
HOSTDO_PORT="$8"
NAMESPACE="$9"
STORE_NAMESPACE="${10}"
ROLE="${11}"
SHARE_PORT="${12}"
SHARE_LISTEN="${13}"
DISPLAY_PORT="${14:-}"
DISPLAY_POLICY="${15:-off}"
EXPORT_RECORD=("${@:16:1}")

cd "$VM_DIR"

HOSTDO_PID=""
SHARE_PID=""
QEMU_PID=""
QEMU_REAL_PID=""
SERVICE_PID=""
KEEPER_PID=""
VOIDPORT_KEEPER_PID=""
GPU_RELAY_PID=""
DISPLAY_BROKER_PID=""
NAMESPACE_JOINED=""
EXIT_STATUS=""
EXIT_REASON="exited"
REAPING=0

QEMU_OOM_SCORE_ADJ=500

handed_off() {
  [ -n "$QEMU_PID" ] && [ -f "$VM_DIR/handed-off" ]
}

reap() {
  local rc=$?
  REAPING=1
  trap '' INT TERM
  [ -n "$SERVICE_PID" ] && kill "$SERVICE_PID" 2>/dev/null || true
  [ -n "$QEMU_PID" ] && kill "$QEMU_PID" 2>/dev/null || true
  [ -n "$QEMU_REAL_PID" ] && is_qemu "$QEMU_REAL_PID" && kill "$QEMU_REAL_PID" 2>/dev/null || true
  [ -n "$VOIDPORT_KEEPER_PID" ] && kill "$VOIDPORT_KEEPER_PID" 2>/dev/null || true
  [ -n "$HOSTDO_PID" ] && kill "$HOSTDO_PID" 2>/dev/null || true
  [ -n "$SHARE_PID" ] && kill "$SHARE_PID" 2>/dev/null || true
  [ -n "$KEEPER_PID" ] && kill "$KEEPER_PID" 2>/dev/null || true
  [ -n "$GPU_RELAY_PID" ] && kill "$GPU_RELAY_PID" 2>/dev/null || true
  [ -n "$DISPLAY_BROKER_PID" ] && kill "$DISPLAY_BROKER_PID" 2>/dev/null || true

  local pid
  for pid in "$SERVICE_PID" "$QEMU_PID" "$VOIDPORT_KEEPER_PID" "$HOSTDO_PID" \
             "$SHARE_PID" "$KEEPER_PID" "$GPU_RELAY_PID" "$DISPLAY_BROKER_PID"; do
    [ -n "$pid" ] && wait "$pid" 2>/dev/null || true
  done

  if handed_off; then
    [ -n "$REGISTRY_FILE" ] && rm -f "$REGISTRY_FILE" 2>/dev/null || true
  fi

  if [ -n "$NAMESPACE_JOINED" ]; then
    NAMESPACE_JOINED=""
    @fileServer@ leave "$NAMESPACE" "$STORE_NAMESPACE" || true
  fi

  if handed_off; then
    case "$VM_DIR" in
      */vms/*)
        cd /
        local status="${EXIT_STATUS:-$rc}"
        @vmLogs@ retain "$VM_DIR" --vm-id "$VM_ID" --project "$PROJECT" --role "$ROLE" \
          --status "$status" --reason "$EXIT_REASON" \
          || rm -f "$VM_DIR/gc-root" || true
        @vmLogs@ prune "$(dirname "$VM_DIR")" || true
        ;;
      *)
        echo "supervise: refusing to remove '$VM_DIR' — not a VM directory" >&2
        ;;
    esac
  fi
}

finish_exit() {
  local reason=$1 status=$2
  trap '' INT TERM
  EXIT_REASON="$reason"
  EXIT_STATUS="$status"
  exit "$status"
}

on_signal() {
  local sig=$1
  if [ "$REAPING" -eq 1 ]; then return 0; fi
  trap '' INT TERM
  EXIT_REASON="terminated"
  EXIT_STATUS=$((128 + sig))
  exit "$EXIT_STATUS"
}
trap reap EXIT
trap 'on_signal 2' INT
trap 'on_signal 15' TERM

echo "$$" > "$VM_DIR/supervisor.pid"

exit_not_up() {
  local name=$1 log=$2
  echo "supervise: the $name did not come up" >&2
  tail -10 "$log" >&2 2>/dev/null || true
  exit 1
}

FILE_SERVER_PORT="$(@fileServer@ join "$VM_DIR" \
  "$NAMESPACE" "$VM_DIR/namespace-rules" "$STORE_NAMESPACE" "$VM_DIR/store-rules")" || {
  echo "supervise: the file server did not come up" >&2
  @fileServer@ log 10 >&2
  exit 1
}
NAMESPACE_JOINED=1
printf "ISOLATED_VM_VSOCK_PORT='%s'\n" "$FILE_SERVER_PORT" >> "$DATA_DIR/env"

start_file_server_keeper() {
  @setpriv@ --pdeathsig=TERM @fileServer@ keep \
    "$NAMESPACE" "$VM_DIR/namespace-rules" "$FILE_SERVER_PORT" \
    "$STORE_NAMESPACE" "$VM_DIR/store-rules" \
    >/dev/null 2>>"$VM_DIR/file-server.log" &
  KEEPER_PID=$!
}
start_file_server_keeper

@setpriv@ --pdeathsig=TERM @voidportKeeper@ \
  --vm @voidportSocket@ --server "$(@fileServer@ vhost-user-socket)" \
  --tag @voidportTag@ --queues @voidportQueues@ --dax-window @voidportDaxWindow@ \
  >>"$VM_DIR/voidport-keeper.log" 2>&1 &
VOIDPORT_KEEPER_PID=$!
for _ in $(seq 1 100); do
  [ -S "$VM_DIR/@voidportSocket@" ] && break
  kill -0 "$VOIDPORT_KEEPER_PID" 2>/dev/null || break
  sleep 0.1
done
[ -S "$VM_DIR/@voidportSocket@" ] || exit_not_up "voidport keeper" "$VM_DIR/voidport-keeper.log"

start_hostdo_broker() {
  @setpriv@ --pdeathsig=TERM @hostdoBroker@ \
    "$VM_DIR" "$VM_ID" "$PROJECT" "$VSOCK_CID" "$HOSTDO_PORT" \
    >>"$VM_DIR/hostdo.log" 2>&1 &
  HOSTDO_PID=$!
}

if [ "$ROLE" = project ]; then
  start_hostdo_broker

  for _ in $(seq 1 100); do
    [ -f "$VM_DIR/hostdo/ready" ] && break
    kill -0 "$HOSTDO_PID" 2>/dev/null || break
    sleep 0.1
  done
  [ -f "$VM_DIR/hostdo/ready" ] || exit_not_up "host command broker" "$VM_DIR/hostdo.log"
fi

start_share_broker() {
  @setpriv@ --pdeathsig=TERM @shareBroker@ \
    "$VM_DIR" "$NAMESPACE" "$(@fileServer@ socket)" "$VSOCK_CID" "$SHARE_PORT" "$SHARE_LISTEN" \
    ${EXPORT_RECORD[@]+"${EXPORT_RECORD[@]}"} \
    >>"$VM_DIR/share-broker.log" 2>&1 &
  SHARE_PID=$!
}
start_share_broker

start_gpu_relay() {
  local listening="$VM_DIR/gpu-relay.listening"
  mkfifo "$listening"
  @setpriv@ --pdeathsig=TERM @socketBinder@ -B @gpuSocket@ \
    "$BASH" -c "echo >&3 && exec \"\$@\" 3>&-" gpu-relay \
    @displayBroker@ bind-seqpacket "$VM_DIR/@displayRedeemSocket@" -- \
    @gpuRelay@ "$(cat "$VM_DIR/gpu-render-node")" "{FD}" \
    3>"$listening" >>"$VM_DIR/gpu-relay.log" 2>&1 &
  GPU_RELAY_PID=$!
  read -r _ <"$listening" || exit_not_up "GPU relay socket" "$VM_DIR/gpu-relay.log"
  rm "$listening"
}
[ -f "$VM_DIR/gpu-render-node" ] && start_gpu_relay

start_display_broker() {
  local redeem_args=()
  [ -f "$VM_DIR/gpu-render-node" ] && redeem_args=(--redeem-socket "$VM_DIR/@displayRedeemSocket@")
  @setpriv@ --pdeathsig=TERM @displayBroker@ serve \
    --vm-dir "$VM_DIR" --vm-id "$VM_ID" --project "$PROJECT" \
    --cid "$VSOCK_CID" --port "$DISPLAY_PORT" --policy "$DISPLAY_POLICY" \
    --display-host @displayHost@ --bwrap @bwrap@ \
    ${redeem_args[@]+"${redeem_args[@]}"} \
    >>"$VM_DIR/display-broker.log" 2>&1 &
  DISPLAY_BROKER_PID=$!
}
if [ "$ROLE" = project ] && [ -n "$DISPLAY_PORT" ]; then
  start_display_broker
fi

(
  echo "$QEMU_OOM_SCORE_ADJ" 2>/dev/null > /proc/self/oom_score_adj \
    || echo "supervise: could not set oom_score_adj to $QEMU_OOM_SCORE_ADJ" >&3
  exec @setpriv@ --pdeathsig=TERM "$RUNNER/bin/microvm-run" 3>&-
) 3>&2 </dev/null >"$VM_DIR/serial.log" 2>&1 &
QEMU_PID=$!

is_qemu() {
  local comm
  comm="$(cat "/proc/$1/comm" 2>/dev/null)" || return 1
  case "${comm#.}" in qemu*) return 0 ;; esac
  return 1
}

find_qemu() {
  local parent=$1 child grandchild
  is_qemu "$parent" && { echo "$parent"; return 0; }
  for child in $(pgrep -P "$parent" 2>/dev/null); do
    is_qemu "$child" && { echo "$child"; return 0; }
    for grandchild in $(pgrep -P "$child" 2>/dev/null); do
      is_qemu "$grandchild" && { echo "$grandchild"; return 0; }
    done
  done
  return 1
}

MEM_MIB="$(awk '/^-m$/{getline; gsub(/M$/,"",$0); v=$0} END{print v}' "$VM_DIR/qemu-args" 2>/dev/null || true)"
for _ in $(seq 1 60); do
  QEMU_REAL_PID="$(find_qemu "$QEMU_PID" || true)"
  [ -n "$QEMU_REAL_PID" ] && break
  kill -0 "$QEMU_PID" 2>/dev/null || break
  sleep 0.5
done
if [ -z "${QEMU_REAL_PID:-}" ]; then
  echo "supervise: could not locate the qemu process; no management service" >&2
elif [ -z "$MEM_MIB" ]; then
  echo "supervise: no memory ceiling in qemu-args; no management service" >&2
else
  echo "$QEMU_REAL_PID" > "$VM_DIR/qemu.pid"
  start_host_service() {
    @setpriv@ --pdeathsig=TERM @hostService@ \
      "$VM_DIR/control.socket" "$QEMU_REAL_PID" "$MEM_MIB" "$VSOCK_CID" "$REGISTRY_FILE" \
      >>"$VM_DIR/host-service.log" 2>&1 &
    SERVICE_PID=$!
  }
  start_host_service
fi

start_again() {
  local name=$1 status=$2 start=$3
  echo "supervise: the $name exited with status $status; starting it again" >&2
  sleep 2 &
  wait $! || exit
  "$start"
}

start_again_unless_refused() {
  local name=$1 status=$2
  if [ "$status" -eq 2 ]; then
    echo "supervise: the $name refused to start" >&2
    return
  fi
  start_again "$@"
}

while :; do
  STATUS=0
  wait -n -p ENDED "$QEMU_PID" ${HOSTDO_PID:+"$HOSTDO_PID"} ${SHARE_PID:+"$SHARE_PID"} \
    ${SERVICE_PID:+"$SERVICE_PID"} ${KEEPER_PID:+"$KEEPER_PID"} \
    ${VOIDPORT_KEEPER_PID:+"$VOIDPORT_KEEPER_PID"} ${GPU_RELAY_PID:+"$GPU_RELAY_PID"} \
    ${DISPLAY_BROKER_PID:+"$DISPLAY_BROKER_PID"} || STATUS=$?
  case "${ENDED:-}" in
    "")
      finish_exit "$EXIT_REASON" "$STATUS"
      ;;
    "$QEMU_PID")
      finish_exit "qemu-exit" "$STATUS"
      ;;
    "$HOSTDO_PID")
      HOSTDO_PID=""
      start_again_unless_refused "host command broker" "$STATUS" start_hostdo_broker
      ;;
    "$SHARE_PID")
      SHARE_PID=""
      start_again_unless_refused "share broker" "$STATUS" start_share_broker
      ;;
    "$SERVICE_PID")
      SERVICE_PID=""
      [ "$STATUS" -eq 0 ] \
        || start_again_unless_refused "management service" "$STATUS" start_host_service
      ;;
    "$KEEPER_PID")
      KEEPER_PID=""
      start_again "file server keeper" "$STATUS" start_file_server_keeper
      ;;
    "$VOIDPORT_KEEPER_PID")
      VOIDPORT_KEEPER_PID=""
      if [ "$STATUS" -ne 0 ]; then
        echo "supervise: the voidport keeper exited with status $STATUS; stopping the VM, whose shares are gone" >&2
        tail -10 "$VM_DIR/voidport-keeper.log" >&2 2>/dev/null || true
        finish_exit "voidport-keeper-exit" "$STATUS"
      fi
      ;;
    "$GPU_RELAY_PID")
      GPU_RELAY_PID=""
      if [ "$STATUS" -ne 0 ]; then
        echo "supervise: the GPU relay exited with status $STATUS; the VM gets its GPU back at its next launch" >&2
        tail -10 "$VM_DIR/gpu-relay.log" >&2 2>/dev/null || true
      fi
      ;;
    "$DISPLAY_BROKER_PID")
      DISPLAY_BROKER_PID=""
      start_again_unless_refused "display broker" "$STATUS" start_display_broker
      ;;
  esac
done
