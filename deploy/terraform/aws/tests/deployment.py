#!/usr/bin/env python3
"""Exercise scoped policy rendering and teardown guards without AWS."""
import contextlib
from copy import deepcopy
import io
import json
from pathlib import Path
import sys
import tempfile
from types import SimpleNamespace
from unittest.mock import patch

MODULE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(MODULE))
import deployment as commands
from provisioning_policy import policies


def check_policy(deployment):
    deployment["ami_id"] = "ami-0123456789abcdef0"
    deployment["state"]["bucket"] = "fixture-bucket"
    deployment["state"]["dynamodb_table"] = "fixture-locks"
    name, account = deployment["name"], deployment["account_id"]
    deployment["endpoint"]["private_zone_id"] = "ZPRIVATE1"
    deployment["existing_network"] = {"vpc_id": "vpc-01234", "host_subnet_id": "subnet-01234"}
    deployment["runtime_permissions_boundary_arn"] = f"arn:aws:iam::{account}:policy/{name}-runtime-boundary"
    rendered = policies(deployment)
    statement = rendered["provisioner"]["Statement"]
    role = next(row for row in statement if row["Action"] == "iam:PassRole")
    assert role["Resource"] == f"arn:aws:iam::{account}:role/{name}-runtime"
    assert role["Condition"]["StringEquals"]["iam:PassedToService"] == "ec2.amazonaws.com"
    dns = [row["Resource"] for row in statement if row["Action"] == "route53:ChangeResourceRecordSets"]
    assert dns == ["arn:aws:route53:::hostedzone/ZPRIVATE1"]
    bucket_path = f"{deployment['state']['bucket']}/{deployment['state']['key']}"
    locks = next(row for row in statement if "dynamodb:GetItem" in row["Action"])
    assert locks["Condition"]["ForAllValues:StringEquals"]["dynamodb:LeadingKeys"] == [bucket_path, bucket_path + "-md5"]
    assert [row["Resource"] for row in statement if row["Action"] == "ssm:StartSession"] == [
        f"arn:aws:ec2:us-east-2:{account}:instance/*", "arn:aws:ssm:us-east-2::document/AWS-StartSSHSession"
    ]
    assert len(json.dumps(rendered["provisioner"], separators=(",", ":"))) <= 10240


def check_receipt(deployment, files):
    account, region, name = (deployment[key] for key in ("account_id", "region", "name"))
    deployed = {
        "version": 4, "lineage": "test-lineage", "serial": 20,
        "resources": [{"mode": "managed", "type": "aws_instance", "instances": [{"attributes": {
            "arn": f"arn:aws:ec2:{region}:{account}:instance/i-fixture", "id": "i-fixture",
            "tags": {commands.TAG: name}, "root_block_device": [{"volume_id": "vol-root"}],
            "ebs_block_device": [{"volume_id": "vol-sandbox"}], "primary_network_interface_id": "eni-fixture",
        }}]}],
    }
    manifest = files / "manifest.json"
    manifest.write_text(json.dumps({"deployment": deployment}))
    with patch.object(commands, "current_backend", return_value=deployment["state"]), \
         patch.object(commands, "deployed_state", return_value=deployed), \
         contextlib.redirect_stdout(io.StringIO()) as output:
        commands.receipt(SimpleNamespace(manifest=manifest))
    receipt = files / "receipt.json"
    receipt.write_text(output.getvalue())
    document = json.loads(output.getvalue())
    assert document["ids"]["aws_ebs_volume"] == ["vol-root", "vol-sandbox"]

    def fake_aws(_, service, operation, *args):
        if service == "sts":
            return {"Account": account}
        if service == "resourcegroupstaggingapi":
            return {"ResourceTagMappingList": []}
        if service == "route53":
            return {"HostedZones": []}
        if operation == "describe-spot-instance-requests":
            return {"SpotInstanceRequests": []}
        if operation == "describe-instances":
            return {"Reservations": []}
        for operation_name, items, _, _ in commands.EC2_INVENTORY.values():
            if operation == operation_name:
                if operation == "describe-volumes" and "Name=volume-id,Values=vol-root,vol-sandbox" in args:
                    return {items: [{"VolumeId": "vol-sandbox", "State": "available"}]}
                return {items: []}
        raise AssertionError((service, operation, args))

    post = {"lineage": "test-lineage", "serial": 21, "resources": []}
    with patch.object(commands, "current_backend", return_value=deployment["state"]), \
         patch.object(commands, "deployed_state", return_value=post), \
         patch.object(commands, "aws", side_effect=fake_aws), \
         contextlib.redirect_stdout(io.StringIO()) as output:
        try:
            commands.verify_empty(SimpleNamespace(receipt=receipt))
        except SystemExit as error:
            assert error.code == 1
        else:
            raise AssertionError("The verifier ignored an untagged volume from the receipt.")
        assert json.loads(output.getvalue())["remaining"] == ["vol-sandbox"]
        post["lineage"] = "different"
        try:
            commands.verify_empty(SimpleNamespace(receipt=receipt))
        except ValueError as error:
            assert "same lineage" in str(error)
        else:
            raise AssertionError("The verifier accepted a different state lineage.")


if __name__ == "__main__":
    case = json.loads((MODULE / "root/deployment.example.tfvars.json").read_text())["deployment"]
    check_policy(case)
    public = deepcopy(case)
    public["endpoint"] = {"mode": "public", "hostname": "runtime.example.com", "public_zone_id": "ZPUBLIC1"}
    public["purchase"] = "spot"
    del public["existing_network"]
    assert len(json.dumps(policies(public)["provisioner"], separators=(",", ":"))) <= 10240
    with tempfile.TemporaryDirectory() as temp:
        check_receipt(case, Path(temp))
    print("Provisioning policy and teardown receipt fixtures passed.")
