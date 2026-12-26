"""The first answer of a subscription, over graphql-transport-ws.

A WebSocket client of the few frames this needs, because the standard library
has none and the harness is to run without installing anything.
"""

import base64
import json
import os
import socket
import struct
import urllib.parse

from common import Written


class Closed(Exception):
    pass


class Socket:
    def __init__(self, url, protocol, timeout=20):
        at = urllib.parse.urlsplit(url)
        self.stream = socket.create_connection((at.hostname, at.port or 80), timeout)
        key = base64.b64encode(os.urandom(16)).decode()
        self.stream.sendall(
            (
                f"GET {at.path} HTTP/1.1\r\nHost: {at.netloc}\r\nUpgrade: websocket\r\n"
                f"Connection: Upgrade\r\nSec-WebSocket-Key: {key}\r\n"
                f"Sec-WebSocket-Version: 13\r\nSec-WebSocket-Protocol: {protocol}\r\n\r\n"
            ).encode()
        )
        self.reader = self.stream.makefile("rb")
        status = self.reader.readline().decode()
        if " 101 " not in status:
            raise Closed(status.strip())
        while self.reader.readline() not in (b"\r\n", b""):
            pass

    def _frame(self, opcode, payload):
        mask = os.urandom(4)
        size = len(payload)
        if size < 126:
            head = struct.pack("!BB", 0x80 | opcode, 0x80 | size)
        elif size < 65536:
            head = struct.pack("!BBH", 0x80 | opcode, 0x80 | 126, size)
        else:
            head = struct.pack("!BBQ", 0x80 | opcode, 0x80 | 127, size)
        masked = bytes(byte ^ mask[i % 4] for i, byte in enumerate(payload))
        self.stream.sendall(head + mask + masked)

    def send(self, message):
        self._frame(1, json.dumps(message).encode())

    def receive(self):
        whole = b""
        while True:
            head = self.reader.read(2)
            if len(head) < 2:
                raise Closed("the connection ended")
            final, opcode, size = head[0] & 0x80, head[0] & 0x0F, head[1] & 0x7F
            if size == 126:
                (size,) = struct.unpack("!H", self.reader.read(2))
            elif size == 127:
                (size,) = struct.unpack("!Q", self.reader.read(8))
            payload = self.reader.read(size)
            if opcode == 8:
                code = struct.unpack("!H", payload[:2])[0] if len(payload) >= 2 else None
                raise Closed(f"closed with {code}: {payload[2:].decode('utf-8', 'replace')}")
            if opcode == 9:
                self._frame(10, payload)
                continue
            if opcode == 10:
                continue
            whole += payload
            if final:
                return json.loads(whole, parse_float=Written)

    def close(self):
        self.reader.close()
        self.stream.close()


def first_answer(url, body, headers):
    """`(200, body)` as a POST would have given it, of the first message that
    is an answer. What closes the connection is an error with no code."""
    connection = None
    try:
        connection = Socket(url, "graphql-transport-ws")
        connection.send({"type": "connection_init", "payload": {"headers": headers}})
        while True:
            message = connection.receive()
            kind = message.get("type")
            if kind == "connection_ack":
                connection.send({"id": "1", "type": "subscribe", "payload": body})
            elif kind == "next":
                return 200, message["payload"]
            elif kind == "error":
                return 200, {"errors": message["payload"]}
            elif kind == "ping":
                connection.send({"type": "pong"})
            elif kind == "complete":
                return 200, {"errors": [{"message": "completed without an answer"}]}
    except (Closed, OSError) as problem:
        return 0, {"errors": [{"message": str(problem)}]}
    finally:
        if connection:
            connection.close()
