#!/usr/bin/env python3
"""Ask the resolver in argv[1] for dns.iroh.link over UDP; exit 1 on no reply."""
import socket
import sys

name = b"".join(bytes([len(p)]) + p.encode() for p in "dns.iroh.link".split("."))
query = b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00" + name + b"\x00\x00\x01\x00\x01"
sock = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
sock.settimeout(5)
sock.sendto(query, (sys.argv[1], 53))
print("dns reply bytes:", len(sock.recvfrom(512)[0]))
