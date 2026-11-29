
import fcntl
import os
import socket
import struct
import sys

VHOST_VSOCK_SET_GUEST_CID = 0x4008AF60

FIRST_CID = 3
LAST_CID = 512

DEVICE = "/dev/vhost-vsock"


def ports_are_free(cid: int, bases: list) -> bool:
    for base in bases:
        probe = socket.socket(socket.AF_VSOCK, socket.SOCK_STREAM)
        try:
            probe.bind((socket.VMADDR_CID_ANY, base + cid))
        except OSError:
            return False
        finally:
            probe.close()
    return True


def main() -> int:
    claimed = set()
    bases = []
    arguments = sys.argv[1:]
    while arguments:
        arg = arguments.pop(0)
        if arg == "--port-base":
            if not arguments:
                print("--port-base takes a number", file=sys.stderr)
                return 1
            bases.append(int(arguments.pop(0)))
            continue
        try:
            claimed.add(int(arg))
        except ValueError:
            pass

    for cid in range(FIRST_CID, LAST_CID):
        if cid in claimed:
            continue
        try:
            fd = os.open(DEVICE, os.O_RDWR)
        except OSError as exc:
            print(f"cannot open {DEVICE}: {exc}", file=sys.stderr)
            return 1
        try:
            fcntl.ioctl(fd, VHOST_VSOCK_SET_GUEST_CID, struct.pack("Q", cid))
        except OSError:
            continue
        else:
            if not ports_are_free(cid, bases):
                continue
            print(cid)
            return 0
        finally:
            os.close(fd)

    print(
        f"no free vsock context id in {FIRST_CID}..{LAST_CID - 1}",
        file=sys.stderr,
    )
    return 1


if __name__ == "__main__":
    sys.exit(main())
