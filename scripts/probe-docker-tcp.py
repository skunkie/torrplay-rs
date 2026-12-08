#!/usr/bin/env python3
# SPDX-FileCopyrightText: 2026 TorrPlay
#
# SPDX-License-Identifier: MIT

"""Assert the TCP connection result inside the bridge test client."""

import argparse
from ipaddress import IPv4Address
import socket


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("expected", choices=("reachable", "isolated"))
    parser.add_argument("address", type=IPv4Address)
    parser.add_argument("port", type=int)
    args = parser.parse_args()
    destination = (str(args.address), args.port)
    with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as client:
        client.settimeout(3)
        try:
            client.connect(destination)
        except (ConnectionRefusedError, TimeoutError):
            if args.expected == "isolated":
                return
            raise
    if args.expected == "isolated":
        raise SystemExit(f"The off-bridge client connected to {args.address}:{args.port}.")


if __name__ == "__main__":
    main()
