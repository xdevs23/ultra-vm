# SPDX-License-Identifier: MIT
{
  config,
  lib,
  pkgs,
  modulesPath,
  utils,
  foundrixModules,
  ...
}:

let
  cfg = config.isolatedVm;
  voidport = cfg.voidport;

  stack = import ../crates { inherit pkgs voidport; };

  runtimeTag = "ivm-runtime";
  deviceTag = cfg.voidportTag;
  runtimeDir = cfg.runtimeDir;
  runtimeMountOptions = [
    "trans=virtio"
    "version=9p2000.L"
    "msize=65536"
    "ro"
  ];

  reportDir = "/run/isolated-vm";
  guestEnvFile = "/run/isolated-vm/env";
  terminfoDirs = "/run/host-terminfo:/run/current-system/sw/share/terminfo";
  rootRuntimeDir = "/run/user/0";
  reportVariables = lib.mapAttrs (_: name: "${reportDir}/${name}.json") {
    ISOLATED_VM_MEMORY_REPORT = "memory-report";
    ISOLATED_VM_CPU_REPORT = "cpu-report";
    ISOLATED_VM_RESCUE_REPORT = "rescue-report";
    ISOLATED_VM_STORAGE_REPORT = "storage-report";
    ISOLATED_VM_CLEANUP_REPORT = "cleanup-report";
    ISOLATED_VM_HOST_STATUS = "host-status";
    ISOLATED_VM_RELEASE_REQUEST = "release-request";
  };

  loadEnv = ''
    if [ -r ${runtimeDir}/env ]; then
      set -a
      . ${runtimeDir}/env
      set +a
    fi
  '';

  wlPasteShim = pkgs.writeScriptBin "wl-paste" ''
    #!${pkgs.python3}/bin/python3
    ${builtins.readFile ./wl-paste-shim.py}
  '';

  xdgOpenShim = pkgs.writeShellScriptBin "xdg-open" ''
    exec ${stack.hostdo}/bin/hostdo \
      --description "Open a file or link with the host's default application" \
      --reason "A program in the VM called xdg-open" \
      -- xdg-open "$@"
  '';

  auxiliaryNameFile = "${runtimeDir}/auxiliary-name";

  resourcesCommand =
    pkgs.runCommand "isolated-vm-resources"
      {
        nativeBuildInputs = [ pkgs.esbuild ];
        src = ../resources;
      }
      ''
        mkdir -p $out/bin
        esbuild $src/main.ts --bundle --platform=node --format=esm \
          --banner:js='#!${pkgs.nodejs}/bin/node' --outfile=$out/bin/isolated-vm-resources
        chmod +x $out/bin/isolated-vm-resources
      '';

  shell = pkgs.writeShellScript "isolated-vm-shell" ''
    if [ "$#" -eq 0 ]; then
      exec ${pkgs.bashInteractive}/bin/bash -l
    fi
    exec ${pkgs.bashInteractive}/bin/bash -lc 'exec "$@"' isolated-vm-shell "$@"
  '';

  extraArgsScript = pkgs.writeShellScript "isolated-vm-qemu-args" ''
    if [ -r qemu-args ]; then
      ${pkgs.coreutils}/bin/cat qemu-args
    fi
    exit 0
  '';

  signingKeyHome = "/run/isolated-vm-gnupg";

  guestEnvJson =
    (pkgs.formats.json { }).generate "isolated-vm-guest-env.json"
      config.environment.variables;

  setupScript = pkgs.writeShellScript "isolated-vm-setup" ''
    set -eu

    ${loadEnv}

    ${lib.optionalString cfg.writableStore ''
      if ! ${pkgs.util-linux}/bin/mountpoint -q /root; then
        mkdir -p /nix/.rw-store/root
        cp -a /root/. /nix/.rw-store/root/ 2>/dev/null || true
        chmod 700 /nix/.rw-store/root
        ${pkgs.util-linux}/bin/mount --bind /nix/.rw-store/root /root
      fi

      if ! ${pkgs.util-linux}/bin/mountpoint -q /tmp; then
        mkdir -p /nix/.rw-store/tmp
        cp -a /tmp/. /nix/.rw-store/tmp/ 2>/dev/null || true
        chmod 1777 /nix/.rw-store/tmp
        ${pkgs.util-linux}/bin/mount --bind /nix/.rw-store/tmp /tmp
      fi
    ''}

    if [ -n "''${ISOLATED_VM_HOSTNAME:-}" ]; then
      echo "$ISOLATED_VM_HOSTNAME" > /proc/sys/kernel/hostname
    fi
    if ! ${pkgs.util-linux}/bin/mountpoint -q /etc/hosts; then
      {
        cat /etc/hosts
        if [ -n "''${ISOLATED_VM_HOSTNAME:-}" ]; then
          echo "127.0.0.2 $ISOLATED_VM_HOSTNAME"
        fi
        if [ -r ${runtimeDir}/hosts ]; then
          cat ${runtimeDir}/hosts
        fi
      } > /run/isolated-vm-hosts
      ${pkgs.util-linux}/bin/mount --bind /run/isolated-vm-hosts /etc/hosts
    fi

    if [ -d ${runtimeDir}/ssh ]; then
      mkdir -p /etc/ssh /root/.ssh
      chmod 700 /root/.ssh
      cp ${runtimeDir}/ssh/ssh_host_*_key* /etc/ssh/
      chmod 600 /etc/ssh/ssh_host_*_key
      cp ${runtimeDir}/ssh/authorized_keys /root/.ssh/authorized_keys
      chmod 600 /root/.ssh/authorized_keys
    fi

    ${lib.optionalString cfg.git.enable ''
      if [ -n "''${GIT_AUTHOR_NAME:-}" ]; then
        ${pkgs.git}/bin/git config --global -- user.name "$GIT_AUTHOR_NAME"
      fi
      if [ -n "''${GIT_AUTHOR_EMAIL:-}" ]; then
        ${pkgs.git}/bin/git config --global -- user.email "$GIT_AUTHOR_EMAIL"
      fi
      if [ -s ${runtimeDir}/gpg-key.asc ] && [ -n "''${ISOLATED_VM_GPG_SIGNINGKEY:-}" ]; then
        export GNUPGHOME=${signingKeyHome}
        mkdir -p "$GNUPGHOME"
        chmod 700 "$GNUPGHOME"
        if ${pkgs.gnupg}/bin/gpg --batch --quiet --import ${runtimeDir}/gpg-key.asc; then
          printf '%s:6:\n' "$ISOLATED_VM_GPG_SIGNINGKEY" \
            | ${pkgs.gnupg}/bin/gpg --batch --import-ownertrust || true
          ${pkgs.gnupg}/bin/gpgconf --kill all || true
          ${pkgs.git}/bin/git config --global commit.gpgsign true
          ${pkgs.git}/bin/git config --global tag.gpgsign true
          ${pkgs.git}/bin/git config --global user.signingkey "$ISOLATED_VM_GPG_SIGNINGKEY"
          ${pkgs.git}/bin/git config --global gpg.program ${pkgs.gnupg}/bin/gpg
        else
          echo "isolated-vm: WARNING: GPG signing key import failed; continuing without signing." >&2
          ${pkgs.gnupg}/bin/gpgconf --kill all || true
          rm -rf "$GNUPGHOME"
        fi
      fi
    ''}

    if [ -r ${runtimeDir}/port-maps ]; then
      _n=0
      while read -r _gaddr _gport _hport; do
        [ -n "$_gaddr" ] || continue
        if ! ${pkgs.systemd}/bin/systemd-run \
               --unit="isolated-vm-portmap-$_n" \
               --collect \
               --property=Restart=always \
               --property=RestartSec=2 \
               --description="isolated-vm port map $_gaddr:$_gport -> host:$_hport" \
               ${pkgs.socat}/bin/socat \
                 "TCP-LISTEN:$_gport,bind=$_gaddr,fork,reuseaddr" \
                 "TCP:10.0.2.2:$_hport"; then
          echo "isolated-vm: WARNING: could not start port map $_gaddr:$_gport -> host:$_hport" >&2
        fi
        _n=$((_n + 1))
      done < ${runtimeDir}/port-maps
    fi

    ${pkgs.coreutils}/bin/env -i ${pkgs.python3}/bin/python3 -I ${./write-guest-env.py} \
      --bash ${pkgs.bash}/bin/bash \
      --env-bin ${pkgs.coreutils}/bin/env \
      --guest-env-json ${guestEnvJson} \
      --host-env ${runtimeDir}/env \
      --gnupg-home ${signingKeyHome} \
      --terminfo-dirs ${lib.escapeShellArg terminfoDirs} \
      --output ${guestEnvFile}
  '';

  reservedPathFunction = ''
    _reserved() {
      for _store_path in ${lib.escapeShellArgs cfg.reservedPaths}; do
        case "$1" in "$_store_path" | "$_store_path"/*) return 0 ;; esac
        case "$_store_path" in "$1"/*) return 0 ;; esac
      done
      [ "$1" = / ]
    }
  '';

  voidportMountScript = pkgs.writeShellScript "isolated-vm-voidport-mount" ''
    set -eu

    ${loadEnv}

    : "''${ISOLATED_VM_NAMESPACE:?the bootstrap env did not carry a namespace}"
    url="voidport+virtio://${deviceTag}/@''${ISOLATED_VM_NAMESPACE}"

    if [ ! -r ${runtimeDir}/voidport-mounts ]; then
      echo "isolated-vm: no mount table on the bootstrap share" >&2
      exit 1
    fi

    ${pkgs.systemd}/bin/udevadm settle --timeout=30 \
      || echo "isolated-vm: udev did not settle within 30 seconds" >&2
    set -- /sys/bus/virtio/drivers/voidport/virtio*
    if [ ! -e "$1" ]; then
      echo "isolated-vm: udev settled, but no virtio device is bound to the voidport module;" \
        "the host did not attach the ${deviceTag} device or 60-voidport.rules did not bind it" >&2
      exit 1
    fi

    _view_opts="--read-only"
    [ "''${ISOLATED_VM_DIRECT_IO:-none}" != "none" ] && _view_opts="$_view_opts --direct-io"
    mkdir -p /run/isolated-vm-ns
    if ! ${pkgs.util-linux}/bin/mountpoint -q /run/isolated-vm-ns; then
      ${voidport}/bin/voidport mount $_view_opts "$url" /run/isolated-vm-ns
    fi

    _n=0
    while read -r _subpath _mountpoint _caching _type _mode; do
      [ -n "$_subpath" ] || continue
      if ${pkgs.util-linux}/bin/mountpoint -q "$_mountpoint"; then
        _n=$((_n + 1)); continue
      fi
      _opts=""
      [ "$_caching" = "direct" ] && _opts="--direct-io"
      [ "$_mode" = "ro" ] && _opts="$_opts --read-only"
      if [ "$_type" = file ]; then
        _target="${fileShareStaging}/launch-$_n"
        mkdir -p "$_target" "$(dirname "$_mountpoint")"
        [ -e "$_mountpoint" ] || : > "$_mountpoint"
        if ${pkgs.util-linux}/bin/mountpoint -q "$_target"; then
          ${pkgs.util-linux}/bin/umount -l "$_target"
        fi
        ${voidport}/bin/voidport mount $_opts "$url$(dirname "$_subpath")" "$_target"
        if ! ${pkgs.util-linux}/bin/mount --bind "$_target/$(basename "$_subpath")" "$_mountpoint"; then
          ${pkgs.util-linux}/bin/umount -l "$_target" || true
          echo "isolated-vm: could not bind $_subpath onto $_mountpoint" >&2
          exit 1
        fi
      else
        mkdir -p "$_mountpoint"
        ${voidport}/bin/voidport mount $_opts "$url$_subpath" "$_mountpoint"
      fi
      _n=$((_n + 1))
    done < ${runtimeDir}/voidport-mounts
  '';

  fileShareStaging = "/run/isolated-vm-file-shares";

  reconcileScript = pkgs.writeShellScript "isolated-vm-reconcile" ''
    set -u

    ${loadEnv}

    : "''${ISOLATED_VM_VSOCK_PORT:?the bootstrap env did not carry a vsock port}"
    : "''${ISOLATED_VM_NAMESPACE:?the bootstrap env did not carry a namespace}"
    subscribe_url="voidport+vsock://2:''${ISOLATED_VM_VSOCK_PORT}/@''${ISOLATED_VM_NAMESPACE}"
    mount_url="voidport+virtio://${deviceTag}/@''${ISOLATED_VM_NAMESPACE}"

    _dio=""
    [ "''${ISOLATED_VM_DIRECT_IO:-none}" != "none" ] && _dio="--direct-io"

    ${reservedPathFunction}

    _declared() {
      _reserved "$1" && return 0
      while read -r _sub _ _; do
        [ -n "$_sub" ] || continue
        [ "$1" = "$_sub" ] && return 0
        case "$1" in "$_sub"/*) return 0 ;; esac
      done < ${runtimeDir}/voidport-mounts
      return 1
    }

    _unit_for() {
      printf 'isolated-vm-share-%s.service\n' \
        "$(${pkgs.systemd}/bin/systemd-escape --path "$1")"
    }

    _held() {
      ${pkgs.systemd}/bin/systemctl list-units --all --no-legend --plain \
        'isolated-vm-share-*.service' 2>/dev/null \
      | ${pkgs.gawk}/bin/awk '{print $1}' \
      | while read -r _u; do
          _u=''${_u#isolated-vm-share-}
          ${pkgs.systemd}/bin/systemd-escape --path -u "''${_u%.service}"
        done
    }

    _is_file() {
      case "$1" in
        file) return 0 ;;
        directory) return 1 ;;
      esac
      [ -f "/run/isolated-vm-ns$2" ]
    }

    _mount() {
      _p=$1
      [ "$_p" = "/" ] && return 0
      _declared "$_p" && return 0
      ${pkgs.util-linux}/bin/mountpoint -q "$_p" && return 0
      _ro=""
      [ "$2" = "ro" ] && _ro="--read-only"
      if _is_file "$3" "$_p"; then
        _mount_file "$_p"
        return 0
      fi
      if ! mkdir -p "$_p" 2>/dev/null; then
        echo "isolated-vm: cannot place runtime share $_p" >&2
        return 0
      fi
      ${pkgs.systemd}/bin/systemd-run \
        --unit="$(_unit_for "$_p")" \
        --collect \
        --property=Type=oneshot \
        --property=RemainAfterExit=yes \
        --property=TimeoutStartSec=30 \
        --property="ExecStartPre=-${voidport}/bin/voidport umount $_p" \
        --property="ExecStopPost=-${pkgs.util-linux}/bin/umount -l $_p" \
        --description="isolated-vm runtime share $_p" \
        ${voidport}/bin/voidport mount $_ro $_dio "$mount_url$_p" "$_p" \
        >/dev/null 2>&1 \
        || echo "isolated-vm: could not mount runtime share $_p" >&2
    }

    _mount_file() {
      _stage="${fileShareStaging}$1"
      if ! mkdir -p "$_stage" "$(dirname "$1")" 2>/dev/null; then
        echo "isolated-vm: cannot place runtime share $1" >&2
        return 0
      fi
      if [ ! -e "$1" ] && ! : 2>/dev/null > "$1"; then
        echo "isolated-vm: cannot place runtime share $1" >&2
        return 0
      fi
      ${pkgs.systemd}/bin/systemd-run \
        --unit="$(_unit_for "$1")" \
        --collect \
        --property=Type=oneshot \
        --property=RemainAfterExit=yes \
        --property=TimeoutStartSec=30 \
        --property="ExecStartPre=-${voidport}/bin/voidport umount $_stage" \
        --property="ExecStartPost=${pkgs.util-linux}/bin/mount --bind $_stage/$(basename "$1") $1" \
        --property="ExecStopPost=-${pkgs.util-linux}/bin/umount -l $1" \
        --property="ExecStopPost=-${pkgs.util-linux}/bin/umount -l $_stage" \
        --description="isolated-vm runtime share $1" \
        ${voidport}/bin/voidport mount $_ro $_dio \
          "$mount_url$(dirname "$1")" "$_stage" \
        >/dev/null 2>&1 \
        || echo "isolated-vm: could not mount runtime share $1" >&2
    }

    _umount() {
      _reserved "$1" && return 0
      ${pkgs.systemd}/bin/systemctl stop "$(_unit_for "$1")" >/dev/null 2>&1 || true
      for _mounted in "$1" "${fileShareStaging}$1"; do
        if ${pkgs.util-linux}/bin/mountpoint -q "$_mounted"; then
          ${pkgs.util-linux}/bin/umount -l "$_mounted" || true
        fi
      done
      rmdir "$1" 2>/dev/null || true
      if [ -f "$1" ] && [ ! -s "$1" ] \
        && ! ${pkgs.util-linux}/bin/mountpoint -q "$1"; then
        rm -f "$1"
      fi
      rmdir "${fileShareStaging}$1" 2>/dev/null || true
    }

    ${voidport}/bin/voidport subscribe "$subscribe_url" | while IFS= read -r _line; do
      _event=$(printf '%s' "$_line" | ${pkgs.jq}/bin/jq -r '.event // empty' 2>/dev/null)
      case "$_event" in
        snapshot)
          _wanted=$(printf '%s' "$_line" | ${pkgs.jq}/bin/jq -r '.entries[]?.path')
          _held | while read -r _p; do
            [ -n "$_p" ] || continue
            printf '%s\n' "$_wanted" | grep -qxF "$_p" || _umount "$_p"
          done
          printf '%s' "$_line" \
            | ${pkgs.jq}/bin/jq -r '.entries[]? | "\(.path) \(.mode) \(.kind)"' \
            | while read -r _p _m _k; do
                [ -n "$_p" ] && _mount "$_p" "$_m" "$_k"
              done
          ;;
        added)
          _mount \
            "$(printf '%s' "$_line" | ${pkgs.jq}/bin/jq -r '.path')" \
            "$(printf '%s' "$_line" | ${pkgs.jq}/bin/jq -r '.mode')" \
            "$(printf '%s' "$_line" | ${pkgs.jq}/bin/jq -r '.kind')"
          ;;
        changed)
          _p=$(printf '%s' "$_line" | ${pkgs.jq}/bin/jq -r '.path')
          _umount "$_p"
          _mount "$_p" \
            "$(printf '%s' "$_line" | ${pkgs.jq}/bin/jq -r '.mode')" \
            "$(printf '%s' "$_line" | ${pkgs.jq}/bin/jq -r '.kind')"
          ;;
        removed)
          _umount "$(printf '%s' "$_line" | ${pkgs.jq}/bin/jq -r '.path')"
          ;;
        ended)
          echo "isolated-vm: share stream ended, redialling" >&2
          exit 1
          ;;
      esac
    done
  '';

  trimScript = pkgs.writeShellScript "isolated-vm-trim" ''
    set -eu
    ${pkgs.util-linux}/bin/fstrim /nix/.rw-store 2>/dev/null || true
  '';

  hostStoreMountScript = ''
    _bootstrap=/run/ivm-bootstrap
    /bin/mkdir -p "$_bootstrap"
    trap '/bin/umount "$_bootstrap" 2>/dev/null || true; /bin/rmdir "$_bootstrap" 2>/dev/null || true' EXIT
    /bin/mount -t 9p -o ${lib.concatStringsSep "," runtimeMountOptions} ${runtimeTag} "$_bootstrap"
    _store_namespace=$(. "$_bootstrap/env" && printf '%s' "''${ISOLATED_VM_STORE_NAMESPACE-}")
    : "''${_store_namespace:?the bootstrap env did not carry a store namespace}"
    /bin/umount "$_bootstrap"

    /bin/udevadm settle || echo "isolated-vm: udev did not settle" >&2
    # systemd loads virtiofs in PID 1 of a QEMU guest, before udevd listens, and
    # coldplug cannot replay the add event of a virtiofs instance, so the device
    # is probed again to hand the event to 60-voidport.rules.
    for _instance in /sys/fs/virtiofs/*; do
      [ -r "$_instance/tag" ] || continue
      read -r _tag < "$_instance/tag"
      [ "$_tag" = ${deviceTag} ] || continue
      _device=$(cd -P "$_instance/device" && printf '%s' "''${PWD##*/}")
      echo "$_device" > /sys/bus/virtio/drivers/virtiofs/unbind
      echo "$_device" > /sys/bus/virtio/drivers/virtiofs/bind
    done
    /bin/udevadm settle || echo "isolated-vm: udev did not settle" >&2
    set -- /sys/bus/virtio/drivers/voidport/virtio*
    if [ ! -e "$1" ]; then
      echo "isolated-vm: no virtio device is bound to the voidport module;" \
        "the host did not attach the ${deviceTag} device or 60-voidport.rules did not bind it" >&2
      exit 1
    fi

    /bin/mkdir -p /sysroot${cfg.hostStore}
    /bin/mount -i -t voidport "$_store_namespace" /sysroot${cfg.hostStore} \
      -o tag=${deviceTag},path=${cfg.hostStore},immutable
  '';

  sessionScript = pkgs.writeShellScript "isolated-vm-session" ''
    ${loadEnv}

    unset SSH_CONNECTION SSH_CLIENT SSH_TTY
    export HOME=/root
    export WLPROXY_SOCKET=/run/wlproxy/wlproxy.sock

    session_args=()
    if [ -s ${runtimeDir}/session-args ]; then
      mapfile -t session_args < ${runtimeDir}/session-args
    fi

    cd "''${ISOLATED_VM_PROJECT_DIR:-/root}" || cd /root

    set -m
    _start="$(date +%s)"
    ${cfg.session.command} "''${session_args[@]}"
    _rc=$?
    while [ -n "$(jobs -sp)" ]; do
      fg >/dev/null
      _rc=$?
    done
    _elapsed="$(( $(date +%s) - _start ))"

    if [ "$_rc" -ne 0 ] && [ "$_elapsed" -lt 10 ]; then
      if [ "''${ISOLATED_VM_DETACHED:-0}" = 1 ]; then
        echo "${cfg.session.name} exited immediately with status $_rc in detached mode — powering off the VM."
        exec ${pkgs.systemd}/bin/systemctl poweroff
      fi
      echo "${cfg.session.name} exited immediately with status $_rc — dropping to a shell so this can be"
      echo "diagnosed (run '${cfg.session.name}' to retry, or 'systemctl poweroff' to stop the VM)."
      exec ${pkgs.bashInteractive}/bin/bash -l
    fi

    echo "${cfg.session.name} exited (status $_rc) — powering off the VM."
    echo "(To leave ${cfg.session.name} running next time, DETACH with ^\\ instead of quitting.)"
    exec ${pkgs.systemd}/bin/systemctl poweroff
  '';

  sessionSocket = "/tmp/session.dtach";

  sessionStart = pkgs.writeShellScript "isolated-vm-session-start" ''
    exec ${pkgs.systemd}/bin/systemctl start isolated-vm-session.service
  '';
in
{
  imports = [
    "${modulesPath}/profiles/minimal.nix"
    foundrixModules.config.security.all
    foundrixModules.config.virtualisation.docker
    ./disk-backed-state.nix
    ./cold-memory.nix
  ];

  options.isolatedVm = {
    voidport = lib.mkOption {
      type = lib.types.package;
      description = "voidport build whose client mounts the namespace of the VM.";
    };

    voidportTag = lib.mkOption {
      type = lib.types.str;
      default = "voidport-0";
      description = "Tag of the virtio device through which the VM mounts its namespace, as the host announces it.";
    };

    qemu = lib.mkOption {
      type = lib.types.package;
      description = "QEMU build that runs the VM, with the vhost-user-fs-pci DAX window, MSI-X for vhost-user devices and the IO-APIC EOI locking that the VM relies on.";
    };

    hostStore = lib.mkOption {
      type = lib.types.str;
      default = "/nix/.ro-store";
      readOnly = true;
      description = "Where the VM mounts the host store paths of its own closure, read-only and immutable, as the lower layer of the Nix store. The same path names them in the namespace of the VM.";
    };

    reservedPaths = lib.mkOption {
      type = lib.types.listOf lib.types.str;
      default = [
        builtins.storeDir
        cfg.hostStore
      ]
      ++ lib.optional (
        cfg.writableStore && config.microvm.writableStoreOverlay != null
      ) config.microvm.writableStoreOverlay;
      defaultText = lib.literalExpression "[ builtins.storeDir config.isolatedVm.hostStore ] ++ lib.optional (config.isolatedVm.writableStore && config.microvm.writableStoreOverlay != null) config.microvm.writableStoreOverlay";
      readOnly = true;
      description = "Paths that make up the Nix store of the VM. No share may be mounted at, beneath or above one of them.";
    };

    runtimeDir = lib.mkOption {
      type = lib.types.str;
      default = "/run/isolated-vm-host";
      readOnly = true;
      description = "Read-only bootstrap share: env, facts and session arguments written by the launcher.";
    };

    envFile = lib.mkOption {
      type = lib.types.str;
      default = guestEnvFile;
      readOnly = true;
      description = "Path to the systemd EnvironmentFile written by isolated-vm-setup combining guest environment.variables, the host bootstrap env, GNUPGHOME, and TERMINFO_DIRS. Services consuming it must order after isolated-vm-setup.service.";
    };

    reportLibrary = lib.mkOption {
      type = lib.types.path;
      default = ../resources/report;
      readOnly = true;
      description = "TypeScript modules that read and word the host status and the reports the guest service writes.";
    };

    loginCommand = lib.mkOption {
      type = lib.types.path;
      default = shell;
      readOnly = true;
      description = "Runs its arguments as a command in a login shell, or starts a login shell when it gets none.";
    };

    session = {
      name = lib.mkOption {
        type = lib.types.str;
        default = "bash";
        description = "Command name of the session program, shown in the messages when it exits.";
      };

      command = lib.mkOption {
        type = lib.types.path;
        default = cfg.loginCommand;
        defaultText = lib.literalExpression "config.isolatedVm.loginCommand";
        description = "Program the session runs, with the arguments given to the launcher.";
      };

      programs = lib.mkOption {
        type = lib.types.listOf lib.types.path;
        default = [ "${pkgs.bashInteractive}/bin/bash" ];
        description = "Executables of the session that the memory rescue never stops while they run under the session's dtach, unless one of them runs under another.";
      };
    };

    display = {
      enable = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Enable the guest Wayland display proxy daemon and display environment variables.";
      };

      xwayland = lib.mkOption {
        type = lib.types.bool;
        default = true;
        description = "Enable on-demand rootless Xwayland forwarding for X11 applications.";
      };
    };

    git.enable = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Install git and GnuPG and configure host git/GPG signing inside the guest.";
    };

    project.mount = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Whether the ultra-vm host launcher mounts the host working directory into the guest as the project directory.";
    };

    writableStore = lib.mkOption {
      type = lib.types.bool;
      default = true;
      description = "Attach a writable ext4 volume for /nix/.rw-store and disk-backed guest state.";
    };
  };

  config = {
    assertions = [
      {
        assertion = cfg.writableStore == (config.microvm.writableStoreOverlay != null);
        message = "isolatedVm.writableStore and microvm.writableStoreOverlay must stay consistent.";
      }
    ];

    networking.hostName = lib.mkDefault "isolated-vm";

    boot.kernelPackages = lib.mkDefault pkgs.linuxPackages_latest;

    hardware.voidport = {
      enable = true;
      package = voidport;
    };

    microvm = {
      hypervisor = "qemu";

      interfaces = [
        {
          type = "user";
          id = "u0";
          mac = "02:00:00:00:00:01";
        }
      ];

      storeOnDisk = false;

      registerClosure = false;

      shares = [ ];

      volumes = lib.optionals cfg.writableStore [
        {
          mountPoint = "/nix/.rw-store";
          image = "store-rw.img";
          size = 262144;
        }
      ];
      writableStoreOverlay = lib.mkIf cfg.writableStore "/nix/.rw-store";

      mem = 4096;
      vcpu = 4;

      balloon = false;

      cpu = null;

      socket = "control.socket";

      forwardPorts = [ ];

      extraArgsScript = "${extraArgsScript}";

      qemu = {
        package = cfg.qemu;

        machineOpts = {
          accel = "kvm:tcg";
          acpi = "on";
          pit = "off";
          pic = "off";
          pcie = "on";
          rtc = "on";
          usb = "off";
        };

        pcieRootPorts = [
          {
            id = "grant0";
            chassis = 10;
            slot = "10";
          }
          {
            id = "grant1";
            chassis = 11;
            slot = "11";
          }
          {
            id = "grant2";
            chassis = 12;
            slot = "12";
          }
          {
            id = "grant3";
            chassis = 13;
            slot = "13";
          }
        ];
      };
    };

    fileSystems = {
      ${runtimeDir} = {
        device = runtimeTag;
        fsType = "9p";
        options = runtimeMountOptions ++ [ "x-systemd.after=systemd-modules-load.service" ];
      };
    }
    // lib.optionalAttrs (cfg.writableStore && config.microvm.writableStoreOverlay != null) {
      ${config.microvm.writableStoreOverlay}.options = [ "noatime" ];
    };

    systemd.units."${utils.escapeSystemdPath cfg.hostStore}.mount.d/10-keep-on-shutdown.conf".text = ''
      [Unit]
      DefaultDependencies=false
    '';

    boot.initrd.kernelModules = [ "voidport" ];

    boot.initrd.services.udev.packages = config.boot.extraModulePackages;

    boot.initrd.systemd.services.isolated-vm-ro-store =
      let
        storeMount = "${utils.escapeSystemdPath "/sysroot${builtins.storeDir}"}.mount";
      in
      {
        description = "isolated-vm host store paths";
        unitConfig = {
          DefaultDependencies = false;
          RequiresMountsFor = [ "/sysroot" ];
        };
        after = [
          "sysroot.mount"
          "systemd-modules-load.service"
          "systemd-udev-trigger.service"
        ];
        before = [
          storeMount
          "initrd-find-nixos-closure.service"
        ];
        requiredBy = [
          storeMount
          "initrd-find-nixos-closure.service"
        ];
        serviceConfig = {
          Type = "oneshot";
          RemainAfterExit = true;
        };
        script = hostStoreMountScript;
      };

    boot.kernelModules = [ "ptp_kvm" ];

    services.udev.extraRules = ''
      KERNEL=="ptp[0-9]*", ATTR{clock_name}=="KVM virtual PTP", SYMLINK+="ptp_kvm"
    '';

    services.timesyncd.enable = false;
    services.chrony = {
      enable = true;
      servers = [ ];
      extraConfig = ''
        refclock PHC /dev/ptp_kvm poll 2 dpoll -2

        makestep 0.1 -1
      '';
    };

    services.openssh = {
      enable = true;
      settings = {
        PermitRootLogin = "prohibit-password";
        PasswordAuthentication = false;
        PerSourcePenaltyExemptList = "127.0.0.1";
      };
    };

    systemd.tmpfiles.rules = [
      "d /run/wlproxy 0700 root root -"
      "d /tmp/.X11-unix 1777 root root -"
    ]
    ++ lib.optional cfg.writableStore "d /nix/.rw-store/build 0755 root root -"
    ++ lib.optional cfg.display.enable "f /var/lib/systemd/linger/root 0644 root root -";

    systemd.services.isolated-vm-trim = lib.mkIf cfg.writableStore {
      description = "isolated-vm disk trim";
      unitConfig.RequiresMountsFor = [ "/nix/.rw-store" ];
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${trimScript}";
      };
    };

    systemd.timers.isolated-vm-trim = lib.mkIf cfg.writableStore {
      description = "isolated-vm disk trim";
      wantedBy = [ "timers.target" ];
      timerConfig = {
        OnBootSec = "5min";
        OnUnitActiveSec = "2min";
        AccuracySec = "30s";
      };
    };

    systemd.services.isolated-vm-guest-service = {
      description = "isolated-vm guest management service";
      wantedBy = [ "multi-user.target" ];
      environment =
        reportVariables
        // {
          ISOLATED_VM_SESSION_SOCKET = sessionSocket;
          ISOLATED_VM_SESSION_START = "${sessionStart}";
          ISOLATED_VM_SESSION_TOKEN = "${runtimeDir}/session-token";
          ISOLATED_VM_CLIPBOARD_SOCKET = "/run/wlproxy/wlproxy.sock";
          ISOLATED_VM_SYSTEMCTL = "${config.systemd.package}/bin/systemctl";
          ISOLATED_VM_SESSION_PROGRAMS = lib.concatStringsSep ":" cfg.session.programs;
          ISOLATED_VM_PROTECTED_PACKAGES = lib.concatStringsSep ":" [
            "${voidport}"
            "${config.services.openssh.package}"
          ];
        }
        // lib.optionalAttrs (cfg.writableStore && config.microvm.writableStoreOverlay != null) {
          ISOLATED_VM_NIX = "${config.nix.package}/bin/nix";
          ISOLATED_VM_STORE_VOLUME = config.microvm.writableStoreOverlay;
          ISOLATED_VM_TRIM = "${trimScript}";
        };
      serviceConfig = {
        ExecStart = "${stack.service}/bin/isolated-vm-guest-service";
        Restart = "always";
        RestartSec = "2s";
      };
    };

    systemd.services.isolated-vm-display-guest = lib.mkIf cfg.display.enable {
      description = "isolated-vm guest Wayland display proxy";
      wantedBy = [ "multi-user.target" ];
      wants = [ "user-runtime-dir@0.service" ];
      after = [
        "isolated-vm-setup.service"
        "user-runtime-dir@0.service"
      ];
      environment.XDG_RUNTIME_DIR = rootRuntimeDir;
      unitConfig = {
        RequiresMountsFor = [ runtimeDir ];
        ConditionPathExists = "${runtimeDir}/display-port";
      };
      serviceConfig = {
        Type = "notify";
        ExecStart = lib.concatStringsSep " " (
          [
            "${stack.display-guest}/bin/isolated-vm-display-guest"
            "--wayland-socket"
            "${rootRuntimeDir}/wayland-0"
          ]
          ++ lib.optionals cfg.display.xwayland [
            "--xwayland-bin"
            "${pkgs.xwayland}/bin/Xwayland"
            "--x11-display"
            "0"
          ]
        );
        Restart = "always";
        RestartSec = "2s";
      };
    };

    systemd.services.isolated-vm-auxiliary-manager = {
      description = "auxiliary manager";
      wantedBy = [ "multi-user.target" ];
      after = [ "isolated-vm-setup.service" ];
      unitConfig = {
        RequiresMountsFor = [ runtimeDir ];
        ConditionPathExists = auxiliaryNameFile;
      };
      path = [
        voidport
        pkgs.openssh
        pkgs.systemd
        pkgs.util-linux
        pkgs.coreutils
        pkgs.bash
      ];
      serviceConfig = {
        ExecStart = "${stack.auxiliary}/bin/isolated-vm-auxiliary-manager";
        Restart = "always";
        RestartSec = "2s";
      };
    };

    systemd.services.isolated-vm-session = {
      description = "isolated-vm session";
      wants = [
        "isolated-vm-setup.service"
        "isolated-vm-voidport.service"
      ]
      ++ lib.optional cfg.display.enable "isolated-vm-display-guest.service";
      after = [
        "isolated-vm-setup.service"
        "isolated-vm-voidport.service"
      ]
      ++ lib.optional cfg.display.enable "isolated-vm-display-guest.service";
      environment = {
        HOME = "/root";
        USER = "root";
        LOGNAME = "root";
      };
      serviceConfig.ExecStart = "${pkgs.bashInteractive}/bin/bash -l -c 'exec ${pkgs.dtach}/bin/dtach -N ${sessionSocket} -r winch ${sessionScript}'";
    };

    systemd.services.isolated-vm-voidport = {
      description = "isolated-vm namespace mounts";
      wantedBy = [ "multi-user.target" ];
      after = [
        "isolated-vm-setup.service"
        "systemd-udev-trigger.service"
      ];
      unitConfig.RequiresMountsFor = [ runtimeDir ];
      path = [
        pkgs.coreutils
        pkgs.util-linux
      ];
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${voidportMountScript}";
        RemainAfterExit = true;
      };
    };

    systemd.services.isolated-vm-reconcile = {
      description = "isolated-vm runtime share reconciler";
      wantedBy = [ "multi-user.target" ];
      after = [ "isolated-vm-voidport.service" ];
      unitConfig.RequiresMountsFor = [ runtimeDir ];
      path = [
        pkgs.coreutils
        pkgs.gnugrep
        pkgs.util-linux
      ];
      serviceConfig = {
        ExecStart = "${reconcileScript}";
        Restart = "always";
        RestartSec = 5;
      };
    };

    services.getty.autologinUser = "root";
    users.users.root.password = "";

    systemd.services.isolated-vm-setup = {
      description = "isolated-vm guest setup";
      wantedBy = [ "multi-user.target" ];
      environment.HOME = "/root";
      before = [
        "getty.target"
        "sshd.service"
        "sshd-keygen.service"
        "user-runtime-dir@0.service"
      ];
      path = [
        pkgs.coreutils
        pkgs.util-linux
      ];
      unitConfig.RequiresMountsFor = [
        runtimeDir
      ]
      ++ lib.optional cfg.writableStore "/nix/.rw-store";
      serviceConfig = {
        Type = "oneshot";
        ExecStart = "${setupScript}";
        RemainAfterExit = true;
      };
    };

    environment.loginShellInit = ''
      if [ -r ${runtimeDir}/env ]; then
        set -a
        . ${runtimeDir}/env
        set +a
      fi
      if [ -d ${signingKeyHome} ]; then
        export GNUPGHOME=${signingKeyHome}
      fi
      export TERMINFO_DIRS="${terminfoDirs}"
      case "$(tty 2>/dev/null)" in
        /dev/ttyS0|/dev/hvc0)
          if [ -n "''${ISOLATED_VM_TTY_ROWS:-}" ] && [ -n "''${ISOLATED_VM_TTY_COLS:-}" ]; then
            stty rows "$ISOLATED_VM_TTY_ROWS" cols "$ISOLATED_VM_TTY_COLS" 2>/dev/null || true
          fi
          ;;
      esac
      if [ -n "''${SSH_CONNECTION:-}" ] && [ -t 0 ] && [ ! -e ${auxiliaryNameFile} ]; then
        exec ${pkgs.dtach}/bin/dtach -A ${sessionSocket} -r winch ${sessionScript}
      fi
    '';

    environment.systemPackages = [
      wlPasteShim
      xdgOpenShim
      stack.hostdo
      resourcesCommand
      stack.auxiliary
      pkgs.dtach
      pkgs.ncurses
      pkgs.openssh
      pkgs.coreutils
      pkgs.findutils
      pkgs.gnugrep
      pkgs.gnused
      pkgs.gawk
      pkgs.which
      pkgs.util-linux
      pkgs.procps
      pkgs.gnutar
      pkgs.gzip
      pkgs.less
    ]
    ++ lib.optionals cfg.git.enable [
      pkgs.git
      pkgs.gnupg
    ];

    programs.nix-ld.enable = true;

    programs.git = lib.mkIf cfg.git.enable {
      enable = true;
      config.credential = lib.genAttrs [ "https://github.com" "https://gist.github.com" ] (_: {
        helper = "!${lib.getExe pkgs.gh} auth git-credential";
      });
    };

    networking.extraHosts = ''
      10.0.2.2 host.docker.internal host.internal
    '';

    networking.firewall.enable = lib.mkForce false;
    networking.nftables.enable = lib.mkForce false;

    foundrix.config.virtualisation.docker = {
      rootless.enable = false;
      autostart = false;
    };

    environment.variables =
      reportVariables
      // {
        SSL_CERT_FILE = "/etc/ssl/certs/ca-certificates.crt";
        NIX_SSL_CERT_FILE = "/etc/ssl/certs/ca-certificates.crt";
      }
      // lib.optionalAttrs cfg.display.enable (
        {
          XDG_RUNTIME_DIR = rootRuntimeDir;
          WAYLAND_DISPLAY = "wayland-0";
        }
        // lib.optionalAttrs cfg.display.xwayland {
          DISPLAY = ":0";
        }
      );

    nix.enable = lib.mkDefault cfg.writableStore;

    nix.settings.experimental-features = [
      "nix-command"
      "flakes"
    ];

    nix.settings.build-dir = lib.mkIf cfg.writableStore "/nix/.rw-store/build";

    systemd.services.isolated-vm-nix-db = lib.mkIf (config.nix.enable && cfg.writableStore) {
      description = "Register the store paths of the VM closure";
      unitConfig.RequiresMountsFor = [
        runtimeDir
        builtins.storeDir
      ];
      before = [
        "nix-daemon.service"
        "isolated-vm-guest-service.service"
        "isolated-vm-session.service"
        "multi-user.target"
      ];
      requiredBy = [ "nix-daemon.service" ];
      wantedBy = [ "multi-user.target" ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      script = ''
        ${config.nix.package.out}/bin/nix-store --load-db < ${runtimeDir}/registration
      '';
    };

    boot.kernel.sysctl = {
      "vm.dirty_background_bytes" = 256 * 1024 * 1024;
      "vm.dirty_bytes" = 1024 * 1024 * 1024;
    };

    networking.useDHCP = lib.mkDefault true;

    system.stateVersion = config.system.nixos.release;
  };
}
