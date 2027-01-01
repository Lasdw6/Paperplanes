"""Read the boot-time egress mode from the module's EC2 user data."""
import base64
import gzip
import json
import re
import sys

query = json.load(sys.stdin)
user_data = gzip.decompress(base64.b64decode(query["user_data"])).decode()
if re.search(r'^ *"path": "/etc/systemd/system/paperplanes-node.service.d/30-managed-guest-access\.conf"$', user_data, re.M):
    mode = "managed"
else:
    bootstrap = re.search(
        r'^- "content": (.+)\n(?:(?!^- )[^\n]+\n)*?^  "path": "/etc/paperplanes-bootstrap\.json"$',
        user_data,
        re.M,
    )
    mode = json.loads(json.loads(bootstrap[1])).get("guest_egress", "runtime-profile") if bootstrap else "unknown"
if mode != query["requested"]:
    sys.exit("The running server was set up with different sandbox internet settings. "
             "Review a plan with -replace=module.host.aws_instance.host to change them.")
print("{}")
