"""Traffic endpoints for the isolated Rust network test. No external calls."""

import asyncio
from concurrent.futures import ThreadPoolExecutor
import selectors
import socket
import struct
import subprocess
import sys
import time

PUBLIC = "93.184.216.5"
DNS = "1.1.1.1"
BLOCKED = (
    "0.0.0.2", "10.1.0.2", "100.64.0.2", "127.0.0.2", "169.254.169.254",
    "172.16.0.2", "192.0.0.2", "192.0.2.20", "192.88.99.2", "192.168.0.2",
    "198.18.0.6", "198.51.100.2", "203.0.113.2", "224.0.0.2", "240.0.0.2",
    "192.0.2.1", "172.30.0.1",
)


def dns_answer(query, stream):
    # The private-answer fixture forces TCP fallback. Burst queries use
    # ordinary UDP responses, as a public A lookup normally would.
    private = query[12:].startswith(b"\x07private")
    truncated = private and not stream
    address = "10.1.0.2" if private else PUBLIC
    return (query[:2] + struct.pack("!5H", 0x8380 if truncated else 0x8180, 1,
        int(not truncated), 0, 0) + query[12:] + (
        b"\xc0\x0c" + struct.pack("!2HIH", 1, 1, 60, 4) + socket.inet_aton(address) if not truncated else b""))


def peer():
    addresses = {PUBLIC, DNS, *BLOCKED} - {"192.0.2.1", "172.30.0.1", "224.0.0.2", "198.18.0.6"}
    for address in addresses:
        subprocess.run(["ip", "addr", "add", address + "/32", "dev", "lo"], check=True)
    with selectors.DefaultSelector() as selector:
        for address, port in [(DNS, 53), ("0.0.0.0", 443), ("0.0.0.0", 25), (PUBLIC, 8443)]:
            for kind in (socket.SOCK_STREAM, socket.SOCK_DGRAM):
                listener = socket.socket(type=kind)
                listener.bind((address, port))
                if kind == socket.SOCK_STREAM:
                    listener.listen(1024)
                selector.register(listener, selectors.EVENT_READ, port)
        print("ready", flush=True)
        while events := selector.select(20):
            for key, _ in events:
                listener, port = key.fileobj, key.data
                if listener.type == socket.SOCK_DGRAM:
                    data, address = listener.recvfrom(4096)
                    listener.sendto(dns_answer(data, False) if port == 53 else data, address)
                else:
                    connection, _ = listener.accept()
                    with connection, connection.makefile("rb") as reader:
                        connection.settimeout(1)
                        if port == 53:
                            size = struct.unpack("!H", reader.read(2))[0]
                            response = dns_answer(reader.read(size), True)
                            connection.sendall(struct.pack("!H", len(response)) + response)
                        else:
                            connection.sendall(b"ok")


def request(address, port, stream, payload=b"ok"):
    with socket.socket(type=socket.SOCK_STREAM if stream else socket.SOCK_DGRAM) as connection:
        connection.settimeout(0.4)
        connection.connect((address, port))
        if not stream or port == 53:
            connection.sendall(struct.pack("!H", len(payload)) + payload if stream else payload)
        if stream and port == 53:
            with connection.makefile("rb") as reader:
                return reader.read(struct.unpack("!H", reader.read(2))[0])
        return connection.recv(4096)


def blocked(target):
    try:
        request(*target)
    except OSError:
        return
    raise AssertionError(f"traffic reached blocked target {target}")


def check_connection_limit(cap):
    with selectors.DefaultSelector() as selector:
        flows = [socket.socket(type=socket.SOCK_DGRAM) for _ in range(cap + 16)]
        try:
            for flow in flows:
                flow.connect((PUBLIC, 8443))
                selector.register(flow, selectors.EVENT_READ)
                flow.send(b"limit")
            received = 0
            deadline = time.monotonic() + 2
            while remaining := max(0, deadline - time.monotonic()):
                for key, _ in selector.select(remaining):
                    assert key.fileobj.recv(16) == b"limit"
                    selector.unregister(key.fileobj)
                    received += 1
            assert received == cap, (received, cap)
            print(f"udp {received}/{len(flows)} admitted at cap", flush=True)
            # An established flow continues working with the table full.
            flows[0].send(b"kept")
            flows[0].settimeout(1)
            assert flows[0].recv(16) == b"kept"
        finally:
            for flow in flows:
                flow.close()


def public_dns_query(n):
    return (struct.pack("!H", n)
            + b"\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x05burst\x07example\x00\x00\x01\x00\x01")


def verify_dns(query, answer):
    return answer[:2] == query[:2] and answer[-4:] == socket.inet_aton(PUBLIC)


def sequential_dns(count):
    started = time.monotonic()
    for lookup in range(count):
        query = public_dns_query(lookup)
        with socket.socket(type=socket.SOCK_DGRAM) as connection:
            # Use a different tuple for every lookup so DNS must recycle slots.
            connection.bind(("", 20000 + lookup))
            connection.settimeout(0.4)
            connection.sendto(query, (DNS, 53))
            answer, _ = connection.recvfrom(4096)
            assert verify_dns(query, answer), lookup
        # Exercise sustained resolution with 100 newly opened sockets per second.
        time.sleep(max(0, started + (lookup + 1) / 100 - time.monotonic()))
    print(f"sequential dns {count}/{count} completed in {time.monotonic() - started:.3f}s", flush=True)


async def burst(mode, count):
    loop = asyncio.get_running_loop()

    async def probe(n):
        kind = socket.SOCK_DGRAM if mode == "dns" else socket.SOCK_STREAM
        with socket.socket(type=kind) as connection:
            connection.setblocking(False)
            if mode == "dns":
                connection.connect((DNS, 53))
                query = public_dns_query(n)
                await loop.sock_sendall(connection, query)
                answer = await loop.sock_recv(connection, 4096)
                return verify_dns(query, answer)
            await loop.sock_connect(connection, (PUBLIC, 443))
            return await loop.sock_recv(connection, 2) == b"ok"

    async def bounded(n):
        try:
            return await asyncio.wait_for(probe(n), 0.8)
        except OSError:
            return False

    started = time.monotonic()
    completed = sum(await asyncio.gather(*(bounded(n) for n in range(count))))
    print(f"{mode} {completed}/{count} completed in {time.monotonic() - started:.3f}s", flush=True)


def guest():
    dns_query = b"\x12\x34\x01\x00\x00\x01\x00\x00\x00\x00\x00\x00\x07private\x07example\x00\x00\x01\x00\x01"
    if sys.argv[1] == "off":
        for target in [(PUBLIC, 443, True), (PUBLIC, 8443, False), (DNS, 53, False)]:
            blocked(target)
        return
    assert request(PUBLIC, 443, True) == b"ok"
    assert request(PUBLIC, 8443, False) == b"ok"
    assert request(DNS, 53, False, dns_query)[2] & 0x02
    answer = request(DNS, 53, True, dns_query)
    assert answer[:2] == dns_query[:2]
    private_answer = socket.inet_ntoa(answer[-4:])
    assert private_answer == "10.1.0.2"
    assert socket.gethostbyname("private.example") == private_answer
    with ThreadPoolExecutor(max_workers=8) as pool:
        list(pool.map(blocked, [(address, 443, stream)
            for address in (*BLOCKED, private_answer) for stream in (True, False)]
            + [(PUBLIC, 25, True), (PUBLIC, 25, False)]))


if sys.argv[1] == "peer":
    peer()
elif sys.argv[1] in {"dns-200", "tcp-64", "tcp-500"}:
    mode, count = sys.argv[1].split("-")
    asyncio.run(burst(mode, int(count)))
elif sys.argv[1] == "dns-sequential":
    sequential_dns(2000)
elif sys.argv[1] == "cap":
    check_connection_limit(int(sys.argv[2]))
elif sys.argv[1] == "udp":
    assert request(PUBLIC, 8443, False) == b"ok"
else:
    guest()
