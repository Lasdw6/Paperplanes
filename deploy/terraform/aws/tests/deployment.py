#!/usr/bin/env python3
"""Exercise scoped policy rendering and teardown guards without AWS."""
import contextlib
from copy import deepcopy
import hashlib
import io
import json
from pathlib import Path
from subprocess import CompletedProcess
import sys
import tempfile
from types import SimpleNamespace
from unittest.mock import patch

MODULE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(MODULE))
import deployment as commands
from private_zone import lookup
from public_certificate import lookup as lookup_certificate
from provisioning_policy import policies


def check_contract(files):
    example = json.loads((MODULE / "deployment-v1.example.json").read_text())
    manifest = files / "guided.json"
    manifest.write_text(json.dumps(example), encoding="utf-8")
    with contextlib.redirect_stdout(io.StringIO()) as output:
        commands.compile_manifest(SimpleNamespace(manifest=manifest))
    assert json.loads(output.getvalue()) == example

    for field, value in (
        ("contract_version", 2),
        ("host_count", 2),
        ("aws_secret_access_key", "fixture-secret"),
        ("state", {**example["deployment"]["state"], "key": "installations/other/terraform.tfstate"}),
    ):
        invalid = deepcopy(example)
        invalid["deployment"][field] = value
        manifest.write_text(json.dumps(invalid), encoding="utf-8")
        try:
            commands.compile_manifest(SimpleNamespace(manifest=manifest))
        except ValueError:
            pass
        else:
            raise AssertionError(f"The compiler accepted invalid {field}.")

    plan = files / "host.tfplan"
    plan.write_bytes(b"fixture")
    approved = hashlib.sha256(plan.read_bytes()).hexdigest()
    with patch.object(commands, "terraform") as terraform_call:
        try:
            commands.apply_approved(SimpleNamespace(plan=plan, sha256="0" * 64, receipt=None))
        except ValueError as error:
            assert "approved SHA-256" in str(error)
        else:
            raise AssertionError("Invalid approval digest was accepted.")
        terraform_call.assert_not_called()

    deployment = example["deployment"]
    terraform_plan = {
        "complete": True,
        "variables": {"deployment": {"value": deployment}},
        "resource_changes": [{"mode": "managed", "change": {"actions": ["delete", "create"]}}],
    }
    with patch.object(commands, "terraform", return_value=json.dumps(terraform_plan)), \
         patch.object(commands, "current_backend", return_value=commands.backend_config(deployment["state"])), \
         patch.object(commands, "aws", return_value={"Account": deployment["account_id"]}), \
         patch.object(commands.subprocess, "run") as apply_call:
        try:
            commands.apply_approved(SimpleNamespace(plan=plan, sha256=approved, receipt=None))
        except ValueError as error:
            assert "deletion or replacement" in str(error)
        else:
            raise AssertionError("A provisioning approval accepted a replacement.")
        apply_call.assert_not_called()

    terraform_plan["resource_changes"][0]["change"]["actions"] = ["create"]
    with patch.object(commands, "terraform", return_value=json.dumps(terraform_plan)), \
         patch.object(commands, "current_backend", return_value=commands.backend_config(deployment["state"])), \
         patch.object(commands, "aws", return_value={"Account": deployment["account_id"]}), \
         patch.object(commands.subprocess, "run") as apply_call, \
         contextlib.redirect_stdout(io.StringIO()) as output:
        commands.apply_approved(SimpleNamespace(plan=plan, sha256=approved, receipt=None))
        assert apply_call.call_args.args[0][:2] == ["terraform", "apply"]
        assert json.loads(output.getvalue())["applied"] is True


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
    s3_list = next(row for row in statement if row["Action"] == "s3:ListBucket")
    assert s3_list["Condition"] == {
        "StringEquals": {"s3:prefix": [deployment["state"]["key"], deployment["state"]["key"] + ".workspaces/"]},
        "Null": {"s3:prefix": "false"},
    }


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
    with patch.object(commands, "current_backend", return_value=commands.backend_config(deployment["state"])), \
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
            return {"ResourceTagMappingList": [
                {"ResourceARN": f"arn:aws:ec2:{region}:{account}:volume/vol-stale"},
                {"ResourceARN": f"arn:aws:ec2:{region}:{account}:spot-instances-request/sir-stale"},
            ]}
        if service == "route53":
            return {"HostedZones": []}
        if operation == "describe-spot-instance-requests":
            return {"SpotInstanceRequests": []}
        if operation == "describe-security-group-rules":
            return {"SecurityGroupRules": []}
        if operation == "describe-launch-templates":
            return {"LaunchTemplates": []}
        if operation == "describe-instances":
            return {"Reservations": []}
        for operation_name, items, _, _ in commands.EC2_INVENTORY.values():
            if operation == operation_name:
                if operation == "describe-volumes" and "Name=volume-id,Values=vol-root,vol-sandbox" in args:
                    return {items: [{"VolumeId": "vol-sandbox", "State": "available"}]}
                return {items: []}
        raise AssertionError((service, operation, args))

    post = {"lineage": "test-lineage", "serial": 21, "resources": []}
    with patch.object(commands, "current_backend", return_value=commands.backend_config(deployment["state"])), \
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


def check_state_seed(deployment, files):
    manifest = files / "state-seed.json"
    manifest.write_text(json.dumps({"deployment": deployment}))

    def cli_return(code, message=""):
        return CompletedProcess([], code, "", message)

    def check_command(command, **kwargs):
        fields = deployment["state"]
        assert command[:6] == ["aws", "--no-cli-pager", "--region", fields["region"], "s3api", "put-object"]
        assert command[command.index("--bucket") + 1] == fields["bucket"]
        assert command[command.index("--key") + 1] == fields["key"]
        assert command[command.index("--if-none-match") + 1] == "*"
        assert command[command.index("--expected-bucket-owner") + 1] == deployment["account_id"]
        assert Path(command[command.index("--body") + 1]).read_bytes() == b""

    for responses, expected in (
        ([cli_return(0)], True),
        ([cli_return(254, "An error occurred (PreconditionFailed) when calling the PutObject operation: exists")], False),
        ([cli_return(254, "An error occurred (ConditionalRequestConflict) when calling the PutObject operation: conflict"),
          cli_return(0)], True),
        ([cli_return(254, "An error occurred (AccessDenied) when calling the PutObject operation: denied")], None),
    ):
        outcomes = iter(responses)

        def stub(command, **kwargs):
            check_command(command, **kwargs)
            return next(outcomes)

        with patch.object(commands.subprocess, "run", side_effect=stub) as call, \
             patch.object(commands.time, "sleep"), contextlib.redirect_stdout(io.StringIO()) as output:
            try:
                commands.seed_state(SimpleNamespace(manifest=manifest))
            except ValueError as error:
                assert expected is None and "AccessDenied" in str(error)
            else:
                assert expected is not None and json.loads(output.getvalue())["created"] is expected
            assert call.call_count == len(responses)


def check_private_zone():
    query = {"zone_id": "ZTEST01", "vpc_id": "vpc-1234", "region": "us-east-2"}
    response = {"HostedZone": {"Id": "/hostedzone/ZTEST01", "Name": "runtime.example.com.",
                              "Config": {"PrivateZone": True}},
                "VPCs": [{"VPCId": "vpc-1234", "VPCRegion": "us-east-2"}]}
    with patch("private_zone.subprocess.check_output", return_value=json.dumps(response)) as cli:
        assert lookup(query) == {"name": "runtime.example.com", "private": "true", "associated": "true"}
        assert cli.call_args.args[0][-4:] == ["route53", "get-hosted-zone", "--id", "ZTEST01"]
    response["VPCs"][0]["VPCRegion"] = "us-west-2"
    with patch("private_zone.subprocess.check_output", return_value=json.dumps(response)):
        assert lookup(query)["associated"] == "false"


def check_public_certificate():
    arn = "arn:aws:acm:us-east-2:123456789012:certificate/00000000-0000-0000-0000-000000000001"
    hostname = "runtime.example.com"
    query = {"certificate_arn": arn, "hostname": hostname, "region": "us-east-2"}
    certificate = {
        "CertificateArn": arn, "DomainName": hostname, "Type": "AMAZON_ISSUED",
        "Status": "PENDING_VALIDATION",
        "DomainValidationOptions": [{
            "DomainName": hostname, "ValidationMethod": "DNS",
            "ResourceRecord": {"Name": "_code.runtime.example.com.", "Type": "CNAME", "Value": "_code.acm-validations.aws."},
        }],
    }
    with patch("public_certificate.subprocess.check_output", return_value=json.dumps({"Certificate": certificate})) as cli:
        assert lookup_certificate(query) == {
            "name": "_code.runtime.example.com.", "type": "CNAME", "value": "_code.acm-validations.aws.",
        }
        assert cli.call_args.args[0][-4:] == ["acm", "describe-certificate", "--certificate-arn", arn]
        try:
            lookup_certificate({**query, "hostname": "unrelated.example.com"})
        except ValueError as error:
            assert "must match the deployment" in str(error)
        else:
            raise AssertionError("An unrelated certificate was accepted.")
    missing = "An error occurred (ResourceNotFoundException) when calling the DescribeCertificate operation: missing"
    with patch.object(commands.subprocess, "run", return_value=CompletedProcess([], 254, "", missing)):
        assert not commands.certificate_exists("us-east-2", arn)


def check_expiry(deployment, files):
    manifest = files / "expiry.tfvars.json"
    manifest.write_text(json.dumps({"deployment": deployment}))
    with patch.object(commands, "deployed_state", side_effect=AssertionError("read production state")), \
         contextlib.redirect_stdout(io.StringIO()) as output:
        commands.test_expiry(SimpleNamespace(manifest=manifest))
    assert not json.loads(output.getvalue())["expired"]
    expiry = "2020-01-01T00:00:00Z"
    deployment["test_expires_at"] = expiry
    manifest.write_text(json.dumps({"deployment": deployment}))
    test_state = {"resources": [{"type": "aws_nat_gateway", "mode": "managed", "instances": [
        {"attributes": {"tags": {commands.TAG: deployment["name"], commands.TEST_EXPIRY_TAG: expiry}}},
    ]}]}
    with patch.object(commands, "current_backend", return_value=commands.backend_config(deployment["state"])), \
         patch.object(commands, "deployed_state", return_value=test_state), \
         contextlib.redirect_stdout(io.StringIO()) as output:
        commands.test_expiry(SimpleNamespace(manifest=manifest))
    assert json.loads(output.getvalue())["expired"]


if __name__ == "__main__":
    case = json.loads((MODULE / "root/deployment.example.tfvars.json").read_text())["deployment"]
    check_policy(case)
    public = deepcopy(case)
    public["endpoint"] = {
        "mode": "public", "hostname": "runtime.example.com", "public_zone_id": "ZPUBLIC1",
        "public_certificate_arn": "arn:aws:acm:us-east-2:123456789012:certificate/00000000-0000-0000-0000-000000000001",
    }
    public["purchase"] = "spot"
    del public["existing_network"]
    public_policies = policies(public)
    assert len(json.dumps(public_policies["provisioner"], separators=(",", ":"))) <= 10240
    public_policy = public_policies["public_endpoint"]
    assert len(json.dumps(public_policy, separators=(",", ":"))) <= 6144
    for statement in public_policy["Statement"]:
        actions = statement["Action"]
        actions = [actions] if isinstance(actions, str) else actions
        for action in actions:
            if action.startswith("elasticloadbalancing:") and action != "elasticloadbalancing:Describe*":
                tags = statement["Condition"]["StringEquals"]
                if action.rsplit(":", 1)[1].startswith(("Create", "AddTags")):
                    assert tags["aws:RequestTag/PaperplanesDeployment"] == public["name"]
                if action not in ("elasticloadbalancing:CreateLoadBalancer", "elasticloadbalancing:CreateTargetGroup",
                                  "elasticloadbalancing:AddTags"):
                    assert tags["aws:ResourceTag/PaperplanesDeployment"] == public["name"]
    check_private_zone()
    check_public_certificate()
    with tempfile.TemporaryDirectory() as temp:
        check_receipt(case, Path(temp))
        check_contract(Path(temp))
        check_expiry(case, Path(temp))
        check_state_seed(case, Path(temp))
    print("Provisioning policy and teardown receipt fixtures passed.")
