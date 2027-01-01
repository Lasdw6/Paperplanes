#!/usr/bin/env python3
"""Exercise scoped policy rendering and teardown guards without AWS."""
import contextlib
from copy import deepcopy
import hashlib
import io
import json
from pathlib import Path
import re
from subprocess import CalledProcessError, CompletedProcess
import sys
import tempfile
from types import SimpleNamespace
from unittest.mock import patch

MODULE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(MODULE))
import deployment as commands
from route53_zone import lookup
from public_certificate import lookup as lookup_certificate
from provisioning_policy import policies
from required_actions import local_decision


def check_contract(files):
    example = json.loads((MODULE / "deployment-v1.example.json").read_text())
    manifest = files / "guided.json"
    manifest.write_text(json.dumps(example), encoding="utf-8")
    with contextlib.redirect_stdout(io.StringIO()) as output:
        commands.compile_manifest(SimpleNamespace(manifest=manifest))
    assert json.loads(output.getvalue()) == example

    internet = deepcopy(example)
    internet["deployment"]["guest_egress"] = "internet"
    manifest.write_text(json.dumps(internet), encoding="utf-8")
    with contextlib.redirect_stdout(io.StringIO()) as output:
        commands.compile_manifest(SimpleNamespace(manifest=manifest))
    assert json.loads(output.getvalue()) == internet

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


def check_guided_policies(files):
    example = json.loads((MODULE / "deployment-v1.example.json").read_text(encoding="utf-8"))
    base = example["deployment"]
    manifest = files / "guided-policy.json"
    receipt = files / "guided-receipt.json"
    hostname, region, account = base["endpoint"]["hostname"], base["region"], base["account_id"]
    cert = f"arn:aws:acm:{region}:{account}:certificate/00000000-0000-0000-0000-000000000001"
    owned_zone = "arn:aws:route53:::hostedzone/ZOWNED"
    other_zone = "arn:aws:route53:::hostedzone/ZOTHER"
    kms = f"arn:aws:kms:{region}:{account}:key/00000000-0000-0000-0000-000000000001"
    vpc, subnet = "vpc-01234", "subnet-01234"
    private = base["endpoint"]
    public = {"mode": "public", "hostname": hostname, "public_zone_id": "ZPUBLIC"}
    managed_acm = {**public, "certificate_mode": "acm-dns"}
    supplied_acm = {**public, "certificate_mode": "acm-customer", "public_certificate_arn": cert}

    def render(kind, ownership=None, phase=None):
        with contextlib.redirect_stdout(io.StringIO()) as output:
            commands.provisioning_policy(SimpleNamespace(manifest=manifest, kind=kind, receipt=ownership, phase=phase))
        return json.loads(output.getvalue())

    configurations = [(private, False), (private, True), ({**private, "private_zone_id": "ZSHARED"}, True)]
    configurations.extend((endpoint, existing) for endpoint in (managed_acm, supplied_acm) for existing in (False, True))
    for endpoint, existing in configurations:
        for purchase in ("on-demand", "spot"):
            document = deepcopy(example)
            deployment = document["deployment"]
            deployment.update(endpoint=endpoint, purchase=purchase)
            if purchase == "spot":
                deployment["state"]["kms_key_id"] = kms
            if endpoint["mode"] == "public":
                deployment["availability_zones"].append(f"{region}b")
            if existing:
                del deployment["availability_zones"], deployment["vpc_cidr"]
                deployment["existing_network"] = {"vpc_id": vpc, "host_subnet_id": subnet}
                if endpoint["mode"] == "public":
                    deployment["existing_network"]["public_subnet_ids"] = ["subnet-01235", "subnet-01236"]
            manifest.write_text(json.dumps(document), encoding="utf-8")
            with contextlib.redirect_stdout(io.StringIO()):
                commands.compile_manifest(SimpleNamespace(manifest=manifest))
            for kind in ("provisioner", "backend", "runtime_boundary"):
                assert render(kind)["Statement"]
            if endpoint["mode"] == "public":
                assert render("public_endpoint")["Statement"]

    def write_receipt(deployment, ids):
        receipt.write_text(json.dumps({
            "schema_version": 2, "name": deployment["name"], "region": region, "account_id": account,
            "backend": commands.backend_config(deployment["state"]), "ids": ids,
        }), encoding="utf-8")

    manifest.write_text(json.dumps(example), encoding="utf-8")
    initial = [render("provisioner")]
    assert local_decision(initial, "route53:CreateHostedZone", "*", {"route53:VPCs": [f"VPCId={vpc},VPCRegion={region}"]})
    assert not local_decision(initial, "route53:CreateHostedZone", "*", {})
    assert not local_decision(initial, "route53:CreateHostedZone", "*", {"route53:VPCs": [f"VPCId={vpc},VPCRegion=us-west-1"]})
    assert local_decision(initial, "ec2:CreateVpc", f"arn:aws:ec2:{region}:{account}:vpc/{vpc}",
                          {f"aws:RequestTag/{commands.TAG}": [base["name"]]})
    dns_context = {
        "route53:ChangeResourceRecordSetsNormalizedRecordNames": [hostname],
        "route53:ChangeResourceRecordSetsRecordTypes": ["A"],
        "route53:ChangeResourceRecordSetsActions": ["CREATE"],
    }
    assert local_decision(initial, "route53:ChangeResourceRecordSets", owned_zone, dns_context)
    dns_context["route53:ChangeResourceRecordSetsActions"] = ["DELETE"]
    assert not local_decision(initial, "route53:ChangeResourceRecordSets", owned_zone, dns_context)
    assert not local_decision(initial, "route53:DeleteHostedZone", owned_zone, {})
    write_receipt(base, {"aws_route53_zone": ["ZOWNED"], "aws_vpc": [vpc]})
    provision = [render("provisioner", receipt, phase="provision")]
    vpc_context = {"route53:VPCs": [f"VPCId={vpc},VPCRegion={region}"]}
    assert local_decision(provision, "route53:CreateHostedZone", "*", vpc_context)
    assert not local_decision(provision, "route53:CreateHostedZone", "*",
                              {"route53:VPCs": [f"VPCId=vpc-98765,VPCRegion={region}"]})
    assert not local_decision(provision, "route53:DeleteHostedZone", owned_zone, {})
    teardown = [render("provisioner", receipt)]
    assert local_decision(teardown, "route53:DeleteHostedZone", owned_zone, {})
    assert not local_decision(teardown, "route53:DeleteHostedZone", other_zone, {})
    assert local_decision(teardown, "route53:ChangeResourceRecordSets", owned_zone, dns_context)
    assert not local_decision(teardown, "route53:ChangeResourceRecordSets", other_zone, dns_context)
    write_receipt(base, {"aws_route53_zone": ["ZOWNED"]})
    try:
        render("provisioner", receipt, phase="provision")
    except ValueError as error:
        assert "must identify the managed VPC" in str(error)
    else:
        raise AssertionError("A provisioner refresh accepted a receipt with no managed VPC ID.")
    dns_context["route53:ChangeResourceRecordSetsActions"] = ["UPSERT"]
    assert not local_decision(teardown, "route53:ChangeResourceRecordSets", owned_zone, dns_context)
    write_receipt(base, {})
    assert not local_decision([render("provisioner", receipt)], "route53:DeleteHostedZone", owned_zone, {})

    deployment = {**base, "endpoint": managed_acm, "availability_zones": [f"{region}a", f"{region}b"]}
    manifest.write_text(json.dumps({"deployment": deployment}), encoding="utf-8")
    initial = [render("public_endpoint")]
    cert_tags = {
        f"aws:RequestTag/{commands.TAG}": [base["name"]], "aws:RequestTag/Name": [base["name"]],
        "aws:RequestTag/ppr.owner": [base["owner"]], "aws:TagKeys": [commands.TAG, "Name", "ppr.owner"],
    }
    request = {**cert_tags, "aws:RequestedRegion": [region], "acm:DomainNames": [hostname], "acm:ValidationMethod": ["DNS"]}
    ownership = {f"aws:ResourceTag/{commands.TAG}": [base["name"]]}
    assert local_decision(initial, "acm:RequestCertificate", "*", request)
    assert not local_decision(initial, "acm:RequestCertificate", "*", {**request, "acm:DomainNames": [hostname, "unrelated.example.net"]})
    assert not local_decision(initial, "acm:RequestCertificate", "*", {**request, "acm:CertificateAuthority": ["arn:example"]})
    assert not local_decision(initial, "acm:RequestCertificate", "*", {**request, "acm:Export": ["ENABLED"]})
    assert local_decision(initial, "acm:AddTagsToCertificate", cert, cert_tags)
    assert not local_decision(initial, "acm:AddTagsToCertificate", cert, {**cert_tags, "aws:RequestTag/ppr.owner": ["somebody"]})
    assert local_decision(initial, "acm:DescribeCertificate", cert, ownership)
    assert not local_decision(initial, "acm:DeleteCertificate", cert, ownership)
    write_receipt(deployment, {"aws_acm_certificate": [cert]})
    teardown = [render("public_endpoint", receipt)]
    assert local_decision(teardown, "acm:DeleteCertificate", cert, ownership)
    assert not local_decision(teardown, "acm:DeleteCertificate", cert[:-1] + "2", ownership)
    assert not local_decision(teardown, "acm:DeleteCertificate", cert, {})
    assert local_decision(teardown, "acm:DescribeCertificate", cert, {})

    bad_receipt = json.loads(receipt.read_text(encoding="utf-8"))
    bad_receipt["account_id"] = "999999999999"
    receipt.write_text(json.dumps(bad_receipt), encoding="utf-8")
    try:
        render("public_endpoint", receipt)
    except ValueError as error:
        assert "must match" in str(error)
    else:
        raise AssertionError("The renderer accepted a receipt from another AWS account.")

    deployment["endpoint"] = supplied_acm
    manifest.write_text(json.dumps({"deployment": deployment}), encoding="utf-8")
    supplied = [render("public_endpoint")]
    assert local_decision(supplied, "acm:DescribeCertificate", cert, {})
    assert not local_decision(supplied, "acm:RequestCertificate", "*", request)
    assert not local_decision(supplied, "acm:DeleteCertificate", cert, ownership)

    write_receipt({**deployment, "state": {**deployment["state"], "kms_key_id": kms}}, {})
    with patch.object(commands, "aws", return_value={"Account": account}), \
         patch.object(commands, "aws_exists", return_value=False) as exists, \
         contextlib.redirect_stdout(io.StringIO()) as output:
        commands.verify_backend_removed(SimpleNamespace(receipt=receipt))
        assert json.loads(output.getvalue()) == {
            "deployment": base["name"], "empty": True, "remaining": [],
            "customer_managed_kms_key_arn": kms,
        }
        assert [call.args[1] for call in exists.call_args_list] == ["s3api", "dynamodb"]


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

    # The extra server is not in Terraform's state. It holds the interface while it exists.
    slot = {"mode": "managed", "type": "aws_network_interface", "instances": [{"attributes": {
        "arn": f"arn:aws:ec2:{region}:{account}:network-interface/eni-extra", "id": "eni-extra",
        "tags": {commands.TAG: name}}}]}
    for attachment in ({"Status": "attached"}, None):
        described = {"NetworkInterfaces": [{"NetworkInterfaceId": "eni-extra", "Attachment": attachment}]}
        with patch.object(commands, "current_backend", return_value=commands.backend_config(deployment["state"])), \
             patch.object(commands, "deployed_state",
                          return_value={**deployed, "resources": [*deployed["resources"], slot]}), \
             patch.object(commands, "aws", return_value=described), \
             contextlib.redirect_stdout(io.StringIO()) as output:
            try:
                commands.receipt(SimpleNamespace(manifest=manifest))
            except ValueError as error:
                assert attachment and "extra server is still running" in str(error)
            else:
                assert attachment is None
                assert json.loads(output.getvalue())["ids"]["aws_network_interface"] == ["eni-extra", "eni-fixture"]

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


def check_every_kind(deployment, files):
    """verify-empty must know every kind of resource that an installation can have. An unknown kind never counts as empty."""
    region, account, name = (deployment[key] for key in ("region", "account_id", "name"))
    created = {kind for source in MODULE.rglob("*.tf")
               for kind in re.findall(r'^resource\s+"(\w+)"', source.read_text(encoding="utf-8"), re.M)}
    assert {"aws_instance", "aws_nat_gateway", "aws_lb", "aws_acm_certificate", "aws_cloudwatch_log_group"} <= created
    # The receipt adds the host's volumes. Pilot adds the S3 endpoint when sandbox backups are on.
    kinds = created - commands.NON_OBJECT_RESOURCES | {"aws_ebs_volume", "aws_vpc_endpoint"}
    endpoint_tag = {"ResourceARN": f"arn:aws:ec2:{region}:{account}:vpc-endpoint/vpce-fixture"}

    def verify(ids, answers=None, tagged=()):
        asked, answers = [], answers or {}

        def fake_aws(_, service, operation, *args):
            asked.append((operation, args))
            if service == "sts":
                return {"Account": account}
            if isinstance(answers.get(operation), Exception):
                raise answers[operation]
            fields = {"get-resources": "ResourceTagMappingList", "describe-instances": "Reservations",
                      "describe-security-group-rules": "SecurityGroupRules", "describe-launch-templates": "LaunchTemplates",
                      "describe-spot-instance-requests": "SpotInstanceRequests", "list-roles": "Roles",
                      "list-instance-profiles": "InstanceProfiles", "describe-load-balancers": "LoadBalancers",
                      "describe-target-groups": "TargetGroups", "describe-log-groups": "logGroups",
                      "list-hosted-zones": "HostedZones"}
            fields |= {row[0]: row[1] for row in commands.EC2_INVENTORY.values() if row[0] not in fields}
            return {fields[operation]: list(tagged) if operation == "get-resources" else answers.get(operation, [])}

        receipt = files / "kinds.json"
        receipt.write_text(json.dumps({
            "schema_version": 2, "backend": "fixture", "lineage": "fixture", "serial": 1, "name": name, "region": region,
            "account_id": account, "instance_id": None, "records": [], "ids": ids}))
        post = {"lineage": "fixture", "serial": 2, "resources": []}
        with patch.object(commands, "current_backend", return_value="fixture"), \
             patch.object(commands, "deployed_state", return_value=post), \
             patch.object(commands, "certificate_exists", return_value=False), \
             patch.object(commands, "aws", side_effect=fake_aws), \
             contextlib.redirect_stdout(io.StringIO()) as output:
            try:
                commands.verify_empty(SimpleNamespace(receipt=receipt))
            except SystemExit as error:
                assert error.code == 1
        report = json.loads(output.getvalue())
        assert report["empty"] is (not report["remaining"])
        return report["remaining"], [args for operation, args in asked if operation == "describe-vpc-endpoints"]

    for kind in sorted(kinds):
        assert verify({kind: ["fixture"]})[0] == [], kind
    assert verify({kind: ["fixture"] for kind in kinds})[0] == []
    try:
        verify({"aws_vpc": ["vpc-fixture"], "aws_unknown_thing": ["fixture"]})
    except ValueError as error:
        assert "aws_unknown_thing" in str(error) and "aws_vpc" not in str(error)
    else:
        raise AssertionError("A resource kind without a check counted as empty.")

    def endpoint(state):
        return {"describe-vpc-endpoints": [{"VpcEndpointId": "vpce-fixture", "State": state}]}

    ids = {"aws_vpc_endpoint": ["vpce-fixture"]}
    for state in ("available", "deleting", "Deleting", "pending", "failed"):
        assert verify(ids, endpoint(state))[0] == ["vpce-fixture"], state
    for state in ("deleted", "Deleted"):
        assert verify(ids, endpoint(state))[0] == [], state
    # AWS keeps the tags of a deleted endpoint for a while. The direct lookup decides.
    remaining, lookups = verify(ids, tagged=[endpoint_tag])
    assert remaining == [] and [args[-1] for args in lookups] == [
        f"Name=tag:{commands.TAG},Values={name}", "Name=vpc-endpoint-id,Values=vpce-fixture"]
    # Without an endpoint in the receipt the lookup may not be allowed. It is not made, and a tagged one still counts.
    remaining, lookups = verify({"aws_vpc": ["vpc-fixture"]}, tagged=[endpoint_tag])
    assert remaining == [endpoint_tag["ResourceARN"]] and not lookups
    try:
        verify(ids, {"describe-vpc-endpoints": CalledProcessError(254, "aws")})
    except CalledProcessError:
        pass
    else:
        raise AssertionError("A failed endpoint lookup counted as empty.")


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
    with patch("route53_zone.subprocess.check_output", return_value=json.dumps(response)) as cli:
        assert lookup(query) == {"name": "runtime.example.com", "private": "true", "associated": "true"}
        assert cli.call_args.args[0][-4:] == ["route53", "get-hosted-zone", "--id", "ZTEST01"]
    response["VPCs"][0]["VPCRegion"] = "us-west-2"
    with patch("route53_zone.subprocess.check_output", return_value=json.dumps(response)):
        assert lookup(query)["associated"] == "false"
    response["HostedZone"]["Config"]["PrivateZone"] = False
    del response["VPCs"], query["vpc_id"]
    with patch("route53_zone.subprocess.check_output", return_value=json.dumps(response)):
        assert lookup(query) == {"name": "runtime.example.com", "private": "false", "associated": "false"}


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


def check_s3_gateway_price():
    def price(*endpoints):
        return commands.costs({"variables": {"deployment": {"value": {
            "name": "fixture", "account_id": "123456789012", "region": "us-east-2",
            "endpoint": {"mode": "private", "hostname": "runtime.example.test"}}}},
            "resource_changes": [{"mode": "managed", "type": kind, "address": f"module.host.{kind}.fixture[{index}]",
                                  "change": {"actions": ["create"], "after": after}}
                                 for index, (kind, after) in enumerate(
                                     [("aws_nat_gateway", {}), *(("aws_vpc_endpoint", endpoint) for endpoint in endpoints)])]},
        )["monthly_base_estimate_usd"]["on_demand"]

    s3 = {"vpc_endpoint_type": "Gateway", "service_name": "com.amazonaws.us-east-2.s3"}
    assert price() > 0 and price(s3) == price()
    for other in ({**s3, "vpc_endpoint_type": "Interface"}, {**s3, "service_name": "com.amazonaws.us-east-2.dynamodb"},
                  {**s3, "service_name": "com.amazonaws.us-west-2.s3"}, {"vpc_endpoint_type": "Gateway"}, {}):
        assert price(other) is None, other
        assert price(s3, other) is None, other


def check_native_locking(case):
    deployment = deepcopy(case)
    deployment["state"].pop("dynamodb_table")
    deployment["state"]["use_lockfile"] = True
    assert commands.backend_config(deployment["state"])["use_lockfile"]
    statements = policies(deployment)["provisioner"]["Statement"]
    assert not any("dynamodb:" in str(row["Action"]) for row in statements)
    lock, = [row for row in statements if "s3:DeleteObject" in row["Action"]]
    assert lock["Resource"].endswith(deployment["state"]["key"] + ".tflock")
    deployment["state"].pop("use_lockfile")
    try:
        commands.backend_config(deployment["state"])
    except ValueError:
        pass
    else:
        raise AssertionError("An unlocked backend must fail closed.")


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
    check_native_locking(case)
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
    check_s3_gateway_price()
    check_public_certificate()
    with tempfile.TemporaryDirectory() as temp:
        check_receipt(case, Path(temp))
        check_every_kind(case, Path(temp))
        check_contract(Path(temp))
        check_guided_policies(Path(temp))
        check_expiry(case, Path(temp))
        check_state_seed(case, Path(temp))
    print("Provisioning policy and teardown receipt fixtures passed.")
