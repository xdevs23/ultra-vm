USAGE = """auxiliary-port.py <name>          → prints the port
       auxiliary-port.py --free <port>   → exits 0 when the port can be bound"""

import hashlib
import socket
import sys

FIRST = 40000
COUNT = 20000


def free(port: int) -> bool:
    probe = socket.socket(socket.AF_INET, socket.SOCK_STREAM)
    probe.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1)
    try:
        probe.bind(("0.0.0.0", port))
    except OSError:
        return False
    finally:
        probe.close()
    return True


def main() -> int:
    match sys.argv[1:]:
        case ["--free", port]:
            return 0 if free(int(port)) else 1
        case [name]:
            print(FIRST + int(hashlib.sha256(name.encode()).hexdigest(), 16) % COUNT)
            return 0
    print(USAGE, file=sys.stderr)
    return 2


if __name__ == "__main__":
    sys.exit(main())
