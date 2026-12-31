#!/usr/bin/env python3
"""Print a tagged RunInstances request. Does not call AWS."""

import argparse
import base64
import json
import re


def launch_request(run, subnet, group, session_profile, minutes):
    tags = [{"Key": "BenchmarkRun", "Value": run}, {"Key": "Name", "Value": run + "-client"}]
    init = f"""#!/bin/sh
set -eu
/usr/sbin/shutdown -h +{minutes}
agent=snap.amazon-ssm-agent.amazon-ssm-agent.service
if systemctl cat "$agent" >/dev/null 2>&1; then
    systemctl enable --now "$agent"
else
    systemctl enable --now amazon-ssm-agent.service
fi
"""
    return {
        "ImageId": "resolve:ssm:/aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id",
        "InstanceType": "c7i.large",
        "MinCount": 1,
        "MaxCount": 1,
        "ClientToken": run + "-client",
        "IamInstanceProfile": {"Name": session_profile},
        "InstanceInitiatedShutdownBehavior": "terminate",
        "MetadataOptions": {"HttpTokens": "required", "HttpEndpoint": "enabled", "HttpPutResponseHopLimit": 1},
        "NetworkInterfaces": [{
            "DeviceIndex": 0, "SubnetId": subnet, "Groups": [group],
            "AssociatePublicIpAddress": True, "DeleteOnTermination": True,
        }],
        "BlockDeviceMappings": [{
            "DeviceName": "/dev/sda1",
            "Ebs": {"VolumeType": "gp3", "VolumeSize": 24, "Encrypted": True, "DeleteOnTermination": True},
        }],
        "TagSpecifications": [{"ResourceType": kind, "Tags": tags}
                              for kind in ("instance", "volume", "network-interface")],
        "UserData": base64.b64encode(init.encode()).decode(),
    }


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("run")
    parser.add_argument("subnet")
    parser.add_argument("group")
    parser.add_argument("session_profile")
    parser.add_argument("minutes", type=int, choices=range(1, 421), metavar="MINUTES")
    args = parser.parse_args()
    if not re.fullmatch(r"ppbench-[a-z0-9-]{8,48}", args.run):
        parser.error("run must be a unique ppbench identifier")
    if not re.fullmatch(r"subnet-[0-9a-f]+", args.subnet):
        parser.error("expected the new temporary VPC's client subnet ID")
    if not re.fullmatch(r"sg-[0-9a-f]+", args.group):
        parser.error("expected the new temporary client security group ID")
    request = launch_request(args.run, args.subnet, args.group, args.session_profile, args.minutes)
    print(json.dumps(request, indent=2))


if __name__ == "__main__":
    main()
