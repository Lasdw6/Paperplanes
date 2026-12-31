#!/usr/bin/env python3
"""Apply the real fleet module to Moto and validate the provider's refreshed plan.

Run with Moto 5.1.17, Terraform 1.14.3 and the module's locked AWS provider.
No command receives account credentials or an endpoint outside loopback.
"""
from copy import deepcopy
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from unittest.mock import patch

import boto3
from moto.server import ThreadedMotoServer
from moto.elbv2.models import FakeLoadBalancer
from moto.ec2.responses import nat_gateways

from plan import MODULE
from fleet_contract import CAPACITIES, computed_fleet_drift, describe_drift, fleet_nodes, fleet_reduction, prior_values


def exercise(root, endpoint):
    for name in list(os.environ):
        if name.startswith(("AWS_", "TF_CLI_ARGS")):
            del os.environ[name]
    os.environ.update(AWS_ENDPOINT_URL=endpoint, AWS_ACCESS_KEY_ID="fixture-access",
                      AWS_SECRET_ACCESS_KEY="fixture-secret", AWS_EC2_METADATA_DISABLED="true",
                      AWS_MAX_ATTEMPTS="2", AWS_DEFAULT_REGION="us-east-2",
                      AWS_CONFIG_FILE="/dev/null", AWS_SHARED_CREDENTIALS_FILE="/dev/null",
                      PYTHONDONTWRITEBYTECODE="1", CHECKPOINT_DISABLE="1")

    def client(service):
        return boto3.client(service, endpoint_url=endpoint)

    def terraform(*args):
        return subprocess.check_output(["terraform", *args], cwd=root, text=True, timeout=180)

    entry = root / "main.tf"
    source = entry.read_text().replace('  backend "s3" {\n    encrypt = true\n  }\n', "")
    source = source.replace("  allowed_account_ids = [var.deployment.account_id]", """
  skip_credentials_validation = true
  allowed_account_ids        = [var.deployment.account_id]
  skip_metadata_api_check     = true
  skip_region_validation      = true
""")
    entry.write_text(source)
    hostname = "runtime.example.test"
    with patch("moto.route53.models.create_route53_zone_id", return_value="ZPPRFIXTURE"):
        zone = client("route53").create_hosted_zone(Name=hostname, CallerReference="mixed-fleet")["HostedZone"]["Id"].split("/")[-1]
    lookup = root / "zone_fixture.py"
    lookup.write_text("import json, sys\n"
                      f"assert json.load(sys.stdin)['zone_id'] == {zone!r}\n"
                      f"print(json.dumps({{'name': {hostname!r}, 'private': 'false'}}))\n")
    program = json.dumps([sys.executable, str(lookup)])
    (root.parent / "zone_override.tf").write_text(
        f'data "external" "managed_public_zone" {{\n  program = {program}\n}}\n')
    deployment = json.loads((root.parent / "deployment-v1.example.json").read_text())["deployment"]
    ami = client("ec2").register_image(Name="ubuntu-x86-64", Architecture="x86_64",
                                       RootDeviceName="/dev/sda1", VirtualizationType="hvm")["ImageId"]
    deployment.update(contract_version=2, host_count=2, fleet_identity="dd7670e4-beb1-4d82-bd3f-00336a151111",
                      ami_id=ami, instance_type="c8i.2xlarge", virtualization="nested",
                      **CAPACITIES["c8i.2xlarge"], availability_zones=["us-east-2a", "us-east-2b"],
                      additional_nodes={"n02": {"instance_type": "c7i.metal-24xl", "virtualization": "metal",
                                                **CAPACITIES["c7i.metal-24xl"]}},
                      managed_guest_egress=True, endpoint={"mode": "public", "hostname": hostname,
                          "certificate_mode": "acm-dns", "public_zone_id": zone, "managed_public_zone": True})
    def save(name, doc):
        path = root / name
        path.write_text(json.dumps({"deployment": doc}))
        return path
    original = save("original.tfvars.json", deployment)
    reduced = save("reduced.tfvars.json", {**deployment, "fleet_active_nodes": ["n01"]})
    assert json.loads(terraform("version", "-json"))["terraform_version"] == "1.14.3"
    terraform("init", "-input=false", "-lockfile=readonly", "-no-color")
    assert json.loads(terraform("version", "-json"))["provider_selections"]["registry.terraform.io/hashicorp/aws"] == "6.33.0"
    options = ("-input=false", "-no-color", "-parallelism=4")
    terraform("plan", *options, "-var-file=" + str(original), "-out=approved.tfplan")
    terraform("apply", *options, "approved.tfplan")
    terraform("plan", *options, "-var-file=" + str(reduced), "-out=reduced.tfplan")
    reduction = json.loads(terraform("show", "-json", "reduced.tfplan"))
    if directory := os.environ.get("PPR_TEST_FLEET_REFRESH_ARTIFACTS"):
        artifact = Path(directory)
        artifact.mkdir(parents=True, exist_ok=True)
        for name, document in (("deployment", deployment), ("reduction", reduction),
                               ("approved", json.loads(terraform("show", "-json", "approved.tfplan")))):
            (artifact / f"{name}.json").write_text(json.dumps(document))
    observed = describe_drift(reduction)
    print("Observed provider refresh:", json.dumps(observed), flush=True)
    prior = dict(prior_values(reduction["prior_state"]["values"]["root_module"]))
    nodes = [node["node_id"] for node in fleet_nodes(deployment)]
    expected = {"module.host.aws_security_group.host", "module.host.aws_security_group.public[0]",
                "module.host.aws_eip.nat[0]", "module.host.aws_acm_certificate.public[0]",
                "module.host.aws_iam_role.host"}
    observed_expected = {row["address"]: row for row in reduction["resource_drift"] if row["address"] in expected}
    assert observed_expected.keys() == expected, observed_expected.keys()
    for address, row in observed_expected.items():
        assert computed_fleet_drift(row, prior, nodes, deployment), address
    assert all("egress" in item["attributes"] for item in observed
               if item["address"] in expected and ".aws_security_group." in item["address"])

    # Make the observation and refreshed state agree on the widened rule.
    # The contract must still reject it based on the pinned managed rules.
    group_address = "module.host.aws_security_group.host"
    widened = deepcopy(observed_expected[group_address])
    widened["change"]["after"]["egress"][0]["to_port"] = 65535
    assert not computed_fleet_drift(widened, {**prior, group_address: widened["change"]["after"]}, nodes, deployment)

    # Moto can lose properties such as empty tag sets when it refreshes an
    # instance. Keep the complete unedited plan and assert that any unrelated
    # changes are rejected by the same reduction validator used for execution.
    mutation = any(row["change"]["actions"] not in (["no-op"], ["delete"]) for row in reduction["resource_changes"]
                   if row["mode"] == "managed")
    unexpected_drift = any(not computed_fleet_drift(row, prior, nodes, deployment)
                           for row in reduction.get("resource_drift", []))
    if mutation or unexpected_drift:
        try:
            fleet_reduction(deployment, reduction)
        except ValueError:
            print("Refused the mock's unrelated plan changes.", flush=True)
        else:
            raise AssertionError("The actual saved plan included unapproved changes.")
    else:
        result = fleet_reduction(deployment, reduction)
        assert [node["node_id"] for node in result["removed_nodes"]] == ["n02"]


def main():
    # The provider v6.33 writes the optional ALB health-check log attributes.
    # AWS reports a zonal NAT gateway explicitly. Moto omits the new enum,
    # so the AWS provider otherwise reads no primary binding from its reply.
    for name in ("CREATE_NAT_GATEWAY", "DESCRIBE_NAT_GATEWAYS_RESPONSE"):
        template = getattr(nat_gateways, name)
        setattr(nat_gateways, name, template.replace("<state>", "<availabilityMode>zonal</availabilityMode><state>"))
    FakeLoadBalancer.VALID_ATTRS.update({"health_check_logs.s3.enabled", "health_check_logs.s3.bucket",
                                         "health_check_logs.s3.prefix"})
    server = ThreadedMotoServer(ip_address="127.0.0.1", port=0, verbose=False)
    server.start()
    try:
        with tempfile.TemporaryDirectory(prefix="paperplanes-fleet-refresh-") as work:
            target = Path(work) / "module"
            shutil.copytree(MODULE, target, ignore=shutil.ignore_patterns(
                ".terraform", "*.tfplan", "*.tfstate*", "__pycache__", "*auto.tfvars*"))
            host, port = server.get_host_and_port()
            exercise(target / "root", f"http://{host}:{port}")
    finally:
        server.stop()


if __name__ == "__main__":
    main()
