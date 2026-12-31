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
import time
from types import SimpleNamespace
from unittest.mock import patch

MODULE = Path(__file__).resolve().parents[1]
sys.path.insert(0, str(MODULE))
import deployment as commands
from fleet_contract import CAPACITIES, describe_drift, fleet_instances, fleet_nodes, fleet_reduction, fleet_retry
from route53_zone import lookup
from public_certificate import lookup as lookup_certificate
from provisioning_policy import policies
from required_actions import local_decision


def check_fleet_contract(files):
    on_demand = commands.PRICES["regions"]["us-east-2"]["instances"]
    assert all(on_demand.get(kind, {}).get("on_demand", 0) > 0 for kind in CAPACITIES)
    document = json.loads((MODULE / "deployment-v1.example.json").read_text())
    deployment = document["deployment"]
    deployment.update(contract_version=2, host_count=2, fleet_identity="dd7670e4-beb1-4d82-bd3f-00336a151111",
                      availability_zones=["us-east-2a", "us-east-2b"], additional_nodes={
                          "n02": {"instance_type": "c7i.metal-24xl", "virtualization": "metal", **CAPACITIES["c7i.metal-24xl"]}},
                      endpoint={"mode": "public", "hostname": "runtime.example.com", "certificate_mode": "acm-dns",
                                "public_zone_id": "ZPUBLIC1", "managed_public_zone": True})
    manifest = files / "fleet.json"
    manifest.write_text(json.dumps(document), encoding="utf-8")
    with contextlib.redirect_stdout(io.StringIO()) as output:
        commands.compile_manifest(SimpleNamespace(manifest=manifest))
    assert json.loads(output.getvalue()) == document
    check_state_seed(deployment, files)

    def denied(callback):
        try:
            callback()
        except ValueError:
            return
        raise AssertionError("An out-of-scope fleet operation was accepted.")

    primary, metal = fleet_nodes(deployment)
    assert primary["node_id"] == "n01" and metal["hostname"] == "n02.runtime.example.com"
    rendered = policies(deployment)
    endpoint_policy = rendered["public_endpoint"]["Statement"]
    certificate, = (row for row in endpoint_policy if row["Action"] == "acm:RequestCertificate")
    assert certificate["Condition"]["ForAllValues:StringEquals"]["acm:DomainNames"] == [
        primary["hostname"], metal["hostname"]]
    target_groups, = (row for row in endpoint_policy if row["Action"] == "elasticloadbalancing:CreateTargetGroup")
    assert {arn.split("/")[-2] for arn in target_groups["Resource"]} == {"paperplanes-host-n01", "paperplanes-host-n02"}
    runner_policy = rendered["provisioner"]["Statement"]
    launch, = (row for row in runner_policy if row["Action"] == "ec2:RunInstances"
               and isinstance(row["Resource"], str) and row["Resource"].endswith(":instance/*"))
    assert launch["Condition"]["StringEquals"]["ec2:InstanceType"] == ["c7i.metal-24xl", "c8i.8xlarge"]
    invalid = deepcopy(deployment)
    invalid["additional_nodes"]["n02"]["sandbox_volume_iops"] += 100
    denied(lambda: fleet_nodes(invalid))
    instance = "i-00000000000000001"
    previous = {"id": instance, "ami": metal["ami_id"], "instance_type": metal["instance_type"],
                "availability_zone": metal["zone"], "tags": {
                    "PaperplanesNode": metal["node_id"], "PaperplanesHost": metal["host_id"],
                    "PaperplanesDeployment": deployment["name"], "ppr.owner": deployment["owner"]},
                "arn": f"arn:aws:ec2:us-east-2:123456789012:instance/{instance}"}
    denied(lambda: fleet_instances(deployment, [previous, previous]))
    denied(lambda: fleet_instances(deployment, [{**previous, "availability_zone": "us-east-2b"}]))
    assert fleet_instances(deployment, [previous]) == {"n02": {
        "host_id": metal["host_id"], "instance_id": instance, "hostname": metal["hostname"]}}

    def launch(node):
        return {"address": node["address"], "mode": "managed", "type": "aws_instance", "change": {
            "actions": ["create"], "before": None,
            "after": {"instance_type": node["instance_type"], "launch_template": [{}]},
            "after_unknown": {"id": True, "subnet_id": True, "launch_template": [{"id": True, "version": True}]}}}

    approved = {"complete": True, "configuration": {"root_module": {}},
                "variables": {"deployment": {"value": deployment}}, "resource_changes": [launch(primary), launch(metal)]}
    plan_bytes = files / "approved-fleet.tfplan"
    plan_bytes.write_bytes(b"saved mixed plan")
    plan_hash = hashlib.sha256(plan_bytes.read_bytes()).hexdigest()
    approval_path = files / "approved-fleet.json"
    approval = {"format": "paperplanes.fleet.execution.v2", "action": "apply", "plan_sha256": plan_hash,
                "deployment_sha256": commands.deployment_digest(deployment), "nodes": [primary, metal],
                "delete_targets": [], "receipt_sha256": None, "aws_account_id": deployment["account_id"],
                "region": deployment["region"], "installation": deployment["name"],
                "state_lineage": deployment["fleet_identity"], "state_serial": 0,
                "expires_at_ms": int(time.time() * 1000) + 60_000,
                "changes": [{"address": node["address"], "action": "create"} for node in (primary, metal)]}

    def apply_args(value):
        raw = json.dumps(value).encode()
        approval_path.write_bytes(raw)
        return SimpleNamespace(plan=plan_bytes, sha256=plan_hash, receipt=None, receipt_sha256=value.get("receipt_sha256"), approval_manifest=approval_path,
                               approval_sha256=hashlib.sha256(raw).hexdigest())

    with patch.object(commands, "terraform", return_value=json.dumps(approved)), \
         patch.object(commands, "current_backend", return_value=commands.backend_config(deployment["state"])), \
         patch.object(commands, "aws", return_value={"Account": deployment["account_id"]}), \
         patch.object(commands, "deployed_state", return_value={"lineage": deployment["fleet_identity"], "serial": 0}) as state, \
         patch.object(commands.subprocess, "run") as apply_call, contextlib.redirect_stdout(io.StringIO()) as output:
        args = apply_args(approval)
        denied(lambda: commands.apply_approved(SimpleNamespace(**{**vars(args), "approval_sha256": "0" * 64})))
        denied(lambda: commands.apply_approved(apply_args({**approval, "nodes": [metal, primary]})))
        denied(lambda: commands.apply_approved(apply_args({**approval, "state_serial": 1})))
        apply_call.assert_not_called()
        state.assert_not_called()
        state.return_value["serial"] = 1
        denied(lambda: commands.apply_approved(apply_args(approval)))
        state.assert_called_once()
        state.return_value["serial"] = 0
        commands.apply_approved(apply_args(approval))
        apply_call.assert_called_once()
        assert json.loads(output.getvalue())["applied"] is True

    receipt_path = files / "fleet-removal-receipt.json"
    before = {"schema_version": 3, "name": deployment["name"], "account_id": deployment["account_id"],
              "region": deployment["region"], "backend": commands.backend_config(deployment["state"]),
              "lineage": "fixture-state", "serial": 3, "nodes": fleet_instances(deployment, [previous])}
    receipt_path.write_bytes(json.dumps(before).encode())
    receipt_hash = hashlib.sha256(receipt_path.read_bytes()).hexdigest()
    remaining = {"address": metal["address"], "id": instance}
    removed = {"address": "module.host.aws_lb.this", "id": "original-shared-balancer"}
    removal = {**approval, "action": "teardown", "receipt_sha256": receipt_hash, "state_lineage": before["lineage"],
               "state_serial": 3, "plan_sha256": "a" * 64, "delete_targets": [remaining, removed]}
    residual = deepcopy(approved)
    residual["resource_changes"] = [{"address": metal["address"], "type": "aws_instance", "mode": "managed",
                                     "change": {"actions": ["delete"], "before": previous, "after": None}}]
    args = apply_args(removal)
    args.receipt, args.receipt_sha256 = receipt_path, receipt_hash
    with patch.object(commands, "terraform", return_value=json.dumps(residual)), \
         patch.object(commands, "current_backend", return_value=before["backend"]), \
         patch.object(commands, "aws", return_value={"Account": deployment["account_id"]}), \
         patch.object(commands, "deployed_state", return_value={"lineage": before["lineage"], "serial": 4, "resources": [
             {"mode": "managed", "type": "aws_instance", "instances": [{"attributes": previous}]},
         ]}), patch.object(commands, "verify_empty") as verified, patch.object(commands.subprocess, "run") as destroy_call:
        commands.apply_approved(args)
        destroy_call.assert_called_once()
        verified.assert_called_once_with(args, before)
    edited = deepcopy(residual)
    edited["resource_changes"][0]["change"]["before"]["id"] = "i-11111111111111111"
    denied(lambda: commands.check_fleet_destroy(args, edited, deployment, before))
    for retained in (primary, metal):
        instance_row = {**previous, "instance_type": retained["instance_type"],
                        "tags": {**previous["tags"], "PaperplanesNode": retained["node_id"],
                                 "PaperplanesHost": retained["host_id"]}}
        for egress in ("runtime-profile", "internet"):
            active = {**deployment, "fleet_active_nodes": [retained["node_id"]], "guest_egress": egress}
            active_receipt = {**before, "nodes": fleet_instances(active, [instance_row])}
            assert list(active_receipt["nodes"]) == [retained["node_id"]]
            bound = {**removal, "deployment_sha256": commands.deployment_digest(active),
                     "delete_targets": [{"address": retained["address"], "id": instance}, removed]}
            destroy = {"resource_changes": [{**residual["resource_changes"][0], "address": retained["address"],
                        "change": {"actions": ["delete"], "before": instance_row, "after": None}}]}
            commands.check_fleet_destroy(apply_args(bound), destroy, active, active_receipt)
            denied(lambda: commands.check_fleet_destroy(
                apply_args({**bound, "nodes": [retained]}), destroy, active, active_receipt))

    retry = deepcopy(approved)
    retry["resource_changes"][0]["change"]["actions"] = ["no-op"]
    retry["resource_changes"][1]["change"]["after"]["subnet_id"] = "subnet-00000000000000001"
    retry["resource_changes"][1]["change"]["after"]["launch_template"] = [{"id": "lt-00000000000000001", "version": "1"}]
    retry["resource_changes"][1]["change"]["after_unknown"]["launch_template"] = [{}]
    del retry["resource_changes"][1]["change"]["after_unknown"]["subnet_id"]
    prior_resources = [
        {"address": "module.host.aws_subnet.host[0]", "mode": "managed", "values": {"id": "subnet-00000000000000001"}},
        {"address": "module.host.aws_launch_template.spot_request[0]", "mode": "managed",
         "values": {"id": "lt-00000000000000001", "latest_version": 1}},
    ]
    retry["prior_state"] = {"values": {"root_module": {"resources": prior_resources}}}
    assert fleet_retry(approved, retry) == [{"node_id": "n02", "replaces": None}]
    computed = deepcopy(retry)
    group = "module.host.aws_security_group.host"
    public_group = "module.host.aws_security_group.public[0]"
    balancer = "module.host.aws_lb.public[0]"
    target_group = 'module.host.aws_lb_target_group.node["n02"]'
    public_arn = "arn:aws:elasticloadbalancing:us-east-2:123456789012:loadbalancer/app/example/1234567890123456"
    public_id = "sg-00000000000000001"
    before_ingress = {"id": "sg-00000000000000002", "ingress": [], "egress": []}
    after_ingress = {**before_ingress, "ingress": [{"protocol": "tcp", "from_port": 8083,
                      "to_port": 8083, "security_groups": [public_id]}], "egress": [
                          {"protocol": "tcp", "from_port": 443, "to_port": 443, "cidr_blocks": ["0.0.0.0/0"]},
                          {"protocol": "tcp", "from_port": 1024, "to_port": 65535, "security_groups": [public_id]},
                      ]}
    before_target = {"id": "fixture-target", "load_balancer_arns": []}
    after_target = {**before_target, "load_balancer_arns": [public_arn]}
    computed["prior_state"]["values"]["root_module"]["resources"].extend(
        {"address": address, "mode": "managed", "values": data} for address, data in (
            (group, after_ingress), (public_group, {"id": public_id}), (balancer, {"arn": public_arn}), (target_group, after_target)))
    computed["resource_drift"] = [
        {"address": address, "mode": "managed", "type": kind, "change": {
            "actions": ["update"], "before": before, "after": after}}
        for address, kind, before, after in ((group, "aws_security_group", before_ingress, after_ingress),
                                            (target_group, "aws_lb_target_group", before_target, after_target))
    ]
    assert fleet_retry(approved, computed) == [{"node_id": "n02", "replaces": None}]
    role = "module.host.aws_iam_role.host"
    policy = "module.host.aws_iam_role_policy.session"
    certificate = "module.host.aws_acm_certificate.public[0]"
    validation = "module.host.aws_acm_certificate_validation.public[0]"
    elastic_ip = "module.host.aws_eip.nat[0]"
    gateway = "module.host.aws_nat_gateway.host[0]"
    policy_text = '{"Version":"2012-10-17","Statement":[{"Effect":"Allow","Action":"ssm:UpdateInstanceInformation"}]}'
    resources = computed["prior_state"]["values"]["root_module"]["resources"]
    resources.extend({"address": address, "mode": "managed", "values": values} for address, values in (
        (policy, {"name": "session-manager-agent", "role": "fixture-runtime", "policy": policy_text}),
        (validation, {"certificate_arn": "fixture-acm"}),
        (gateway, {"allocation_id": "eipalloc-fixture", "association_id": "eipassoc-fixture",
                   "public_ip": "192.0.2.10", "network_interface_id": "eni-fixture", "private_ip": "10.0.0.10"}),
    ))
    for address, kind, before, after in (
        (role, "aws_iam_role", {"name": "fixture-runtime", "inline_policy": []},
         {"name": "fixture-runtime", "inline_policy": [{"name": "session-manager-agent", "policy": policy_text}]}),
        (certificate, "aws_acm_certificate", {"arn": "fixture-acm", "status": "PENDING_VALIDATION"},
         {"arn": "fixture-acm", "status": "ISSUED"}),
        (elastic_ip, "aws_eip", {"id": "eipalloc-fixture", "public_ip": "192.0.2.10"},
         {"id": "eipalloc-fixture", "public_ip": "192.0.2.10", "association_id": "eipassoc-fixture",
          "network_interface": "eni-fixture", "private_ip": "10.0.0.10"}),
    ):
        resources.append({"address": address, "mode": "managed", "values": after})
        computed["resource_drift"].append({"address": address, "mode": "managed", "type": kind,
                                           "change": {"actions": ["update"], "before": before, "after": after}})
    assert fleet_retry(approved, computed) == [{"node_id": "n02", "replaces": None}]
    assert {"address": role, "attributes": ["inline_policy"]} in describe_drift(computed)
    assert policy_text not in json.dumps(describe_drift(computed))
    for address, field, value in (
        (role, "inline_policy", [{"name": "session-manager-agent", "policy": '{"Statement":[{"Action":"*"}]}'}]),
        (elastic_ip, "network_interface", "eni-unapproved"),
        (certificate, "status", "EXPIRED"),
    ):
        tampered = deepcopy(computed)
        row = next(row for row in tampered["resource_drift"] if row["address"] == address)
        row["change"]["after"][field] = value
        denied(lambda: fleet_retry(approved, tampered))
    after_ingress["ingress"][0]["from_port"] = 22
    denied(lambda: fleet_retry(approved, computed))
    surviving_retry = deepcopy(retry)
    surviving_retry["variables"]["deployment"]["value"]["fleet_active_nodes"] = ["n02"]
    surviving_retry["resource_changes"].pop(0)
    denied(lambda: fleet_retry(approved, surviving_retry))
    assert fleet_retry(approved, surviving_retry, active_nodes=["n02"]) == [{"node_id": "n02", "replaces": None}]
    surviving_retry["resource_changes"].append(launch(primary))
    denied(lambda: fleet_retry(approved, surviving_retry, active_nodes=["n02"]))
    larger = deepcopy(approved)
    larger_deployment = larger["variables"]["deployment"]["value"]
    larger_deployment["host_count"] = 3
    larger_deployment["additional_nodes"]["n03"] = deepcopy(larger_deployment["additional_nodes"]["n02"])
    third = fleet_nodes(larger_deployment)[2]
    larger["resource_changes"].append(launch(third))
    keep_primary_and_third = deepcopy(retry)
    keep_primary_and_third["variables"]["deployment"]["value"] = {**larger_deployment, "fleet_active_nodes": ["n01", "n03"]}
    keep_primary_and_third["resource_changes"][1]["address"] = third["address"]
    assert fleet_retry(larger, keep_primary_and_third, active_nodes=["n01", "n03"]) == [
        {"node_id": "n03", "replaces": None}]
    with_attachments, residual_attachment = deepcopy(approved), deepcopy(retry)
    for node in (primary, metal):
        type_name = "aws_lb_target_group_attachment"
        registration = f'module.host.{type_name}.node["{node["node_id"]}"]'
        with_attachments["resource_changes"].append({"address": registration, "mode": "managed", "type": type_name, "change": {
            "actions": ["create"], "before": None, "after": {"port": None},
            "after_unknown": {"id": True, "target_id": True, "target_group_arn": True},
        }})
    group = 'module.host.aws_lb_target_group.node["n02"]'
    registration = deepcopy(with_attachments["resource_changes"][-1])
    registration["change"]["after"]["target_group_arn"] = "fixture-group-n02"
    del registration["change"]["after_unknown"]["target_group_arn"]
    residual_attachment["resource_changes"].append(registration)
    residual_attachment["prior_state"]["values"]["root_module"]["resources"].append(
        {"address": group, "mode": "managed", "values": {"arn": "fixture-group-n02"}})
    assert fleet_retry(with_attachments, residual_attachment) == [{"node_id": "n02", "replaces": None}]
    registration["change"]["after"]["target_group_arn"] = "another-group"
    denied(lambda: fleet_retry(with_attachments, residual_attachment))
    registration["address"] = with_attachments["resource_changes"][-2]["address"]
    denied(lambda: fleet_retry(with_attachments, residual_attachment))
    residual_path = files / "residual-fleet.tfplan"
    residual_path.write_bytes(b"saved missing node plan")
    dispatch = files / "fleet-dispatch.json"
    args = apply_args({**approval, "expires_at_ms": 0})
    dispatch.write_text(json.dumps(args.approval_sha256), encoding="utf-8")
    args.original, args.original_sha256, args.dispatch = args.plan, args.sha256, dispatch
    args.plan, args.sha256 = residual_path, hashlib.sha256(residual_path.read_bytes()).hexdigest()
    with patch.object(commands, "terraform", side_effect=lambda *_args: json.dumps(
             retry if Path(_args[-1]).name == "retry.tfplan" else approved)), \
         patch.object(commands, "current_backend", return_value=commands.backend_config(deployment["state"])), \
         patch.object(commands, "aws", return_value={"Account": deployment["account_id"]}), \
         patch.object(commands, "deployed_state", return_value={"lineage": "different-state", "serial": 2}) as state, \
         patch.object(commands.subprocess, "run") as retry_call, contextlib.redirect_stdout(io.StringIO()) as output:
        denied(lambda: commands.apply_fleet_retry(args))
        retry_call.assert_not_called()
        state.return_value["lineage"] = deployment["fleet_identity"]
        commands.apply_fleet_retry(args)
        retry_call.assert_called_once()
        assert json.loads(output.getvalue())["nodes"] == [{"node_id": "n02", "replaces": None}]
    for change in (
        lambda doc: doc["resource_changes"][1]["change"]["after"].update(subnet_id="subnet-00000000000000002"),
        lambda doc: doc["resource_changes"][1]["change"]["after"].update(instance_type="c8i.4xlarge"),
        lambda doc: doc["resource_changes"][1]["change"]["after"]["launch_template"][0].update(version="2"),
        lambda doc: doc["resource_changes"][0]["change"].update(actions=["update"]),
        lambda doc: doc["resource_changes"].append({"address": "aws_vpc.other", "mode": "managed",
                                                   "type": "aws_vpc", "change": {"actions": ["create"]}}),
        lambda doc: doc.update(configuration={"root_module": {"different": True}}),
        lambda doc: doc.update(complete=False),
    ):
        unsafe = deepcopy(retry)
        change(unsafe)
        denied(lambda: fleet_retry(approved, unsafe))

    retry["resource_changes"][1]["action_reason"] = "replace_because_tainted"
    retry["resource_changes"][1]["change"].update(actions=["delete", "create"], before=previous)
    prior_resources.append({"address": metal["address"], "mode": "managed", "values": previous})
    assert fleet_retry(approved, retry) == [{"node_id": "n02", "replaces": instance}]
    retry["resource_changes"][1]["action_reason"] = "replace_by_request"
    denied(lambda: fleet_retry(approved, retry))

    keep_metal = {**deployment, "fleet_active_nodes": ["n02"]}
    initial = {**previous, "ami": primary["ami_id"], "instance_type": primary["instance_type"],
               "tags": {**previous["tags"], "PaperplanesNode": "n01", "PaperplanesHost": primary["host_id"]}}
    reduced = {
        "complete": True, "variables": {"deployment": {"value": keep_metal}},
        "prior_state": {"values": {"root_module": {"resources": [
            {"mode": "managed", "address": primary["address"], "values": initial},
        ]}}},
        "resource_changes": [{"address": primary["address"], "mode": "managed", "type": "aws_instance",
                              "change": {"actions": ["delete"], "before": initial, "after": None}}],
    }
    assert fleet_nodes(keep_metal) == [metal]
    assert fleet_reduction(deployment, reduced) == {
        "removed_nodes": [primary], "delete_targets": [{"address": primary["address"], "id": instance}]}
    drift = deepcopy(reduced)
    drift["resource_drift"] = [launch(primary)]
    denied(lambda: fleet_reduction(deployment, drift))
    stopped = deepcopy(reduced)
    refreshed = {**initial, "instance_state": "stopped"}
    stopped["resource_drift"] = [stopped["resource_changes"][0] | {"change": {
        "actions": ["update"], "before": {**initial, "instance_state": "running"}, "after": refreshed,
    }}]
    stopped["resource_changes"][0]["change"]["before"] = refreshed
    stopped["prior_state"]["values"]["root_module"]["resources"][0]["values"] = refreshed
    assert fleet_reduction(deployment, stopped) == fleet_reduction(deployment, reduced)
    stopped["resource_drift"][0]["change"]["before"]["ami"] = "ami-00000000000000000"
    denied(lambda: fleet_reduction(deployment, stopped))
    missing = deepcopy(reduced)
    missing["resource_drift"] = missing["resource_changes"]
    missing["resource_changes"] = []
    missing["prior_state"]["values"]["root_module"]["resources"] = []
    assert fleet_reduction(deployment, missing) == {"removed_nodes": [primary], "delete_targets": []}
    edited = deepcopy(reduced)
    edited["variables"]["deployment"]["value"]["vpc_cidr"] = "10.90.0.0/16"
    denied(lambda: fleet_reduction(deployment, edited))
    edited = deepcopy(reduced)
    edited["resource_changes"].append(launch(metal))
    denied(lambda: fleet_reduction(deployment, edited))

    before = files / "reduction-before.json"
    before.write_text(json.dumps({"deployment": deployment}), encoding="utf-8")
    plan_path = files / "reduction.tfplan"
    plan_path.write_bytes(b"reviewed reduction")
    plan_hash = hashlib.sha256(plan_path.read_bytes()).hexdigest()
    exact = {**approval, "format": "paperplanes.fleet.node-removal.v1", "action": "reduce",
             "plan_sha256": plan_hash, "node": primary, "state_serial": 3,
             "delete_targets": [{"address": primary["address"], "id": instance}]}
    exact_path = files / "node-removal.json"
    approval_bytes = json.dumps(exact).encode()
    exact_path.write_bytes(approval_bytes)
    approval_hash = hashlib.sha256(approval_bytes).hexdigest()
    args = SimpleNamespace(before=before, plan=plan_path, sha256=plan_hash, approval_manifest=exact_path,
                           approval_sha256=approval_hash, dispatch=None)
    post = {"lineage": deployment["fleet_identity"], "serial": 4, "resources": []}
    initial = {**post, "serial": 3}
    receipts = files / "removal-dispatch.json"
    receipts.write_text(json.dumps(approval_hash), encoding="utf-8")
    with patch.object(commands, "terraform", return_value=json.dumps(reduced)) as terraform_call, \
         patch.object(commands, "current_backend", return_value=commands.backend_config(deployment["state"])), \
         patch.object(commands, "deployed_state", side_effect=[initial, post, post, post, post]), \
         patch.object(commands, "aws", side_effect=lambda _region, _service, action, *_args: {
             "get-caller-identity": {"Account": deployment["account_id"]},
             "describe-instances": {"Reservations": []}, "describe-volumes": {"Volumes": []},
         }[action]), \
         patch.object(commands.subprocess, "run") as apply_call, contextlib.redirect_stdout(io.StringIO()):
        args.sha256 = "0" * 64
        denied(lambda: commands.apply_fleet_reduction(args))
        args.sha256 = plan_hash
        commands.apply_fleet_reduction(args)
        apply_call.assert_called_once()
        denied(lambda: commands.apply_fleet_reduction(args))
        args.dispatch = receipts
        residual = {**reduced, "resource_changes": [], "prior_state": {}}
        terraform_call.return_value = json.dumps(residual)
        commands.apply_fleet_reduction(args)
        apply_call.assert_called_once()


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
        payload = Path(command[command.index("--body") + 1]).read_bytes()
        if deployment.get("contract_version") == 2:
            seed = json.loads(payload)
            assert seed["version"] == 4 and seed["serial"] == 0
            assert seed["lineage"] == deployment["fleet_identity"] and not seed["resources"] and not seed["outputs"]
        else:
            assert payload == b""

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
    check_public_certificate()
    with tempfile.TemporaryDirectory() as temp:
        check_receipt(case, Path(temp))
        check_contract(Path(temp))
        check_fleet_contract(Path(temp))
        check_guided_policies(Path(temp))
        check_expiry(case, Path(temp))
        check_state_seed(case, Path(temp))
    print("Provisioning policy and teardown receipt fixtures passed.")
