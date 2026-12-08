"""Private Pilot v0 protocol peer for the dedicated release fixture."""
import asyncio
import json
import ssl
from pathlib import Path

from websockets.legacy.server import serve

IDENTITY = {"account_id": "[fixture account]", "pilot_id": "alpha13-metal"}
EXPECTED_URI = "spiffe://paperplanes/account/[fixture account]/pilot/alpha13-metal"
HEALTH_REQUEST = "fixture-health"


async def pilot_session(peer, path):
    if path != "/v0" or peer.subprotocol != "paperplanes.pilot.v0":
        await peer.close(code=1008)
        return
    certificate = peer.transport.get_extra_info("ssl_object").getpeercert()
    if ("URI", EXPECTED_URI) not in certificate.get("subjectAltName", ()):
        await peer.close(code=1008)
        return
    hello = json.loads(await asyncio.wait_for(peer.recv(), timeout=10))
    if (hello.get("type") != "hello" or hello.get("identity") != IDENTITY
            or "v0" not in hello.get("versions", [])):
        await peer.close(code=1008)
        return
    await peer.send(json.dumps({"type": "hello_ack", "version": "v0"}))
    import time
    await peer.send(json.dumps({
        "type": "request",
        "request": {"id": HEALTH_REQUEST, "op": "runtime.health", "params": {},
                    "deadline_ms": time.time_ns() // 1_000_000 + 15_000},
    }))
    print("accepted authenticated Pilot v0 session", flush=True)
    async for payload in peer:
        message = json.loads(payload)
        if message.get("type") == "heartbeat":
            await peer.send(json.dumps({"type": "heartbeat_ack", "seq": message["seq"]}))
        if message.get("type") == "response":
            response = message.get("response", {})
            if response.get("id") == HEALTH_REQUEST and response.get("status") == "ok":
                if response.get("result") == {"status": "ok"}:
                    Path("pilot-health-ok").write_text("runtime.health authenticated successfully\n")
                    print("verified Pilot runtime.health response", flush=True)


async def main():
    context = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
    context.minimum_version = ssl.TLSVersion.TLSv1_2
    context.verify_mode = ssl.CERT_REQUIRED
    context.load_cert_chain("console.pem", "console.key")
    context.load_verify_locations("pilot-client-ca.pem")
    async with serve(pilot_session, "0.0.0.0", 8443, ssl=context,
                     subprotocols=["paperplanes.pilot.v0"], max_size=256 * 1024):
        await asyncio.Future()


if __name__ == "__main__":
    asyncio.run(main())
