"""Validate the immutable inventory and recovery scope of a managed runtime fleet."""
import json
import re
from pathlib import Path
from uuid import NAMESPACE_URL, uuid5


CAPACITY_FIELDS = ("max_sandboxes", "sandbox_volume_gib", "sandbox_volume_iops", "sandbox_volume_throughput")
CAPACITIES = json.loads(Path(__file__).with_name("guided-capacity-v1.json").read_text(encoding="utf-8"))
INSTANCE = re.compile(r"i-[0-9a-f]{17}")
NAMESPACE = re.compile(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}")


def fleet_nodes(deployment):
    """Project the ordered, independently enrolled nodes of a v2 deployment."""
    endpoint = deployment["endpoint"]
    primary = {field: deployment.get(field) for field in ("instance_type", "virtualization", *CAPACITY_FIELDS)}
    namespace = deployment.get("fleet_identity")
    extras = deployment.get("additional_nodes")
    if (deployment.get("contract_version") != 2 or deployment["region"] != "us-east-2"
            or deployment["purchase"] != "on-demand" or deployment.get("existing_network") is not None
            or deployment.get("pin_agent_capacity") is not True
            or endpoint["mode"] != "public" or endpoint.get("managed_public_zone") is not True
            or endpoint.get("certificate_mode") != "acm-dns" or len(endpoint["hostname"]) > 60
            or not isinstance(namespace, str) or not NAMESPACE.fullmatch(namespace)
            or type(deployment["host_count"]) is not int or not isinstance(extras, dict)
            or deployment["host_count"] != 1 + len(extras)
            or not 1 <= deployment["host_count"] <= 99
            or sorted(extras) != [f"n{i:02}" for i in range(2, deployment["host_count"] + 1)]):
        raise ValueError("Invalid managed fleet deployment.")
    zones = deployment["availability_zones"]
    if not isinstance(zones, list) or not 2 <= len(zones) <= 3 or len(set(zones)) != len(zones):
        raise ValueError("A managed fleet requires two or three distinct availability zones.")
    active = deployment.get("fleet_active_nodes")
    if active is not None and (not isinstance(active, list) or not active
                               or active != sorted({"n01", *extras}.intersection(active))):
        raise ValueError("An active fleet must be an ordered subset of its original node set.")
    nodes = []
    for node_id, settings in (("n01", primary), *sorted(extras.items())):
        if not isinstance(settings, dict) or set(settings) != set(primary):
            raise ValueError(f"Invalid settings for fleet node {node_id}.")
        kind = settings["instance_type"]
        virtualization = "metal" if isinstance(kind, str) and ".metal" in kind else "nested"
        capacity = {field: settings[field] for field in CAPACITY_FIELDS}
        if (not isinstance(kind, str) or CAPACITIES.get(kind) != capacity or settings["virtualization"] != virtualization
                or any(type(value) is not int for value in capacity.values())):
            raise ValueError(f"Fleet node {node_id} does not match the reviewed capacity and storage catalog.")
        hostname = endpoint["hostname"] if node_id == "n01" else f"{node_id}.{endpoint['hostname']}"
        if active is None or node_id in active:
            nodes.append({"node_id": node_id, **settings, "ami_id": deployment["ami_id"], "zone": zones[0],
                          "hostname": hostname, "host_id": str(uuid5(NAMESPACE_URL, f"paperplanes:{namespace}:{node_id}")),
                          "address": f'module.host.aws_instance.node["{node_id}"]'})
    return nodes


def fleet_instances(deployment, hosts):
    """Bind state instances to their approved node, including partial applies."""
    approved = {node["node_id"]: node for node in fleet_nodes(deployment)}
    nodes = {}
    instance_ids = set()
    for host in hosts:
        tags = host.get("tags", {})
        key = tags.get("PaperplanesNode")
        node = approved.get(key)
        instance = host.get("id", "")
        if (not node or key in nodes or not INSTANCE.fullmatch(instance) or instance in instance_ids
                or tags.get("PaperplanesHost") != node["host_id"]
                or tags.get("PaperplanesDeployment") != deployment["name"]
                or tags.get("ppr.owner") != deployment["owner"]
                or host.get("ami") != node["ami_id"] or host.get("instance_type") != node["instance_type"]
                or host.get("availability_zone") != node["zone"]
                or host.get("arn") != f"arn:aws:ec2:{deployment['region']}:{deployment['account_id']}:instance/{instance}"):
            raise ValueError("Terraform state contains an instance outside the approved fleet.")
        nodes[key] = {"host_id": node["host_id"], "instance_id": instance, "hostname": node["hostname"]}
        instance_ids.add(instance)
    return nodes


def managed_changes(plan):
    changes = {}
    for row in plan.get("resource_changes", []):
        if row["mode"] != "managed":
            continue
        address = row["address"]
        if address in changes or "previous_address" in row or "deposed" in row or "importing" in row["change"]:
            raise ValueError("A retry cannot move, import or manage multiple objects at an address.")
        changes[address] = row
    return changes


def prior_values(module):
    for resource in module.get("resources", []):
        if resource["mode"] == "managed":
            yield resource["address"], resource["values"]
    for child in module.get("child_modules", []):
        yield from prior_values(child)


def same_create(original, candidate, prior, references):
    before, after = (dict(change["after"]) for change in (original, candidate))
    unknown_before, unknown_after = (dict(change["after_unknown"]) for change in (original, candidate))
    for attribute, (address, field, plural) in references.items():
        # A previously unknown reference may resolve only to the corresponding
        # resource in this state. Configuration equality binds the reference itself.
        value = prior.get(address, {}).get(field)
        if value and unknown_before.get(attribute) is True and not unknown_after.get(attribute):
            resolved = [value] if plural else value
            if after.get(attribute) != resolved:
                return False
            after.pop(attribute)
            before.pop(attribute, None)
            unknown_before.pop(attribute)
            unknown_after.pop(attribute, None)
    template = prior.get("module.host.aws_launch_template.spot_request[0]", {})
    if template and before.get("launch_template") != after.get("launch_template"):
        old_unknown = unknown_before.get("launch_template")
        new_unknown = unknown_after.get("launch_template")
        old_blocks = before.get("launch_template")
        new_blocks = after.get("launch_template")
        if not all(isinstance(blocks, list) and len(blocks) == 1 for blocks in (old_unknown, new_unknown, old_blocks, new_blocks)):
            return False
        old_block, new_block = dict(old_blocks[0]), dict(new_blocks[0])
        old_fields, new_fields = dict(old_unknown[0]), dict(new_unknown[0])
        version = template.get("latest_version")
        resolved = {"id": template.get("id"), "name": template.get("name"),
                    "version": str(version) if type(version) is int and version > 0 else None}
        for key, value in resolved.items():
            if old_fields.get(key) is True and not new_fields.get(key):
                if not value or new_block.pop(key, None) != value:
                    return False
                old_block.pop(key, None)
                old_fields.pop(key)
                new_fields.pop(key, None)
        if old_block != new_block or old_fields != new_fields:
            return False
        before.pop("launch_template")
        after.pop("launch_template")
        unknown_before.pop("launch_template")
        unknown_after.pop("launch_template")
    return (before == after and unknown_before == unknown_after
            and original.get("after_sensitive", {}) == candidate.get("after_sensitive", {}))


def fleet_retry(approved, candidate):
    """Return the exact EC2 work a residual plan would need, or deny it."""
    for plan in (approved, candidate):
        if (plan.get("errored") or plan.get("complete") is not True or plan.get("deferred_changes")
                or plan.get("action_invocations") or not isinstance(plan.get("configuration"), dict)):
            raise ValueError("A fleet retry requires complete saved Terraform plans.")
    if approved["configuration"] != candidate["configuration"] or approved["variables"] != candidate["variables"]:
        raise ValueError("A fleet retry cannot change Terraform configuration or pinned values.")
    deployment = approved["variables"]["deployment"]["value"]
    nodes = {node["address"]: node for node in fleet_nodes(deployment)}
    approved_changes, candidate_changes = map(managed_changes, (approved, candidate))
    prior = dict(prior_values(candidate.get("prior_state", {}).get("values", {}).get("root_module", {})))
    instance_references = {
        "subnet_id": ("module.host.aws_subnet.host[0]", "id", False),
        "vpc_security_group_ids": ("module.host.aws_security_group.host", "id", True),
        "iam_instance_profile": ("module.host.aws_iam_instance_profile.host", "name", False),
    }
    attachments = {}
    pending = {}
    for address, row in candidate_changes.items():
        change = row["change"]
        actions = change["actions"]
        if actions == ["no-op"]:
            continue
        original = approved_changes.get(address)
        if row.get("type") == "aws_lb_target_group_attachment":
            attachments[address] = (row, original)
            continue
        if (address not in nodes or row.get("type") != "aws_instance" or not original
                or original["type"] != "aws_instance" or original["change"]["actions"] != ["create"]
                or not same_create(original["change"], change, prior, instance_references)):
            raise ValueError("The residual plan exceeds the approved fleet changes.")
        node = nodes[address]
        instance = None
        if actions == ["create"]:
            if change.get("before") is not None or address in prior or change.get("replace_paths"):
                raise ValueError("A missing fleet node already has an object in Terraform state.")
        elif actions == ["delete", "create"] and row.get("action_reason") == "replace_because_tainted":
            before = change.get("before")
            if not before or before != prior.get(address) or change.get("replace_paths"):
                raise ValueError("A tainted replacement must bind its exact prior instance.")
            instance = fleet_instances(deployment, [before]).get(node["node_id"], {}).get("instance_id")
            if not instance:
                raise ValueError("The tainted instance is outside the approved node.")
        else:
            raise ValueError("A retry may only create a missing node or replace its tainted instance.")
        pending[address] = {"node_id": node["node_id"], "replaces": instance}
    # An absent instance's original target registration can be absent too.
    # The group must already exist and the registration can only be for that node.
    registration_targets = {
        f'module.host.aws_lb_target_group_attachment.node["{item["node_id"]}"]': item["node_id"]
        for item in pending.values() if item["replaces"] is None
    }
    for address, (row, original) in attachments.items():
        key = registration_targets.get(address)
        group = f'module.host.aws_lb_target_group.node["{key}"]'
        change = row["change"]
        if (not key or not original or original["type"] != row["type"] or original["change"]["actions"] != ["create"]
                or change["actions"] != ["create"] or change.get("before") is not None or address in prior
                or change.get("replace_paths") or change["after_unknown"].get("target_id") is not True
                or change["after_unknown"].get("target_group_arn") or not prior.get(group, {}).get("arn")
                or not same_create(original["change"], change, prior, {"target_group_arn": (group, "arn", False)})):
            raise ValueError("The residual target registration differs from the approved missing node.")
    for address in nodes:
        if address not in candidate_changes and address not in prior:
            raise ValueError("The residual plan omitted an approved node.")
    for row in candidate.get("resource_drift", []):
        address = row["address"]
        if (address not in pending or pending[address]["replaces"] is not None
                or row["change"]["actions"] != ["delete"]):
            raise ValueError("Concurrent drift requires a new fleet approval.")
        before = fleet_instances(deployment, [row["change"]["before"]])
        if pending[address]["node_id"] not in before:
            raise ValueError("The missing instance does not match its approved node.")
    return [pending[address] for address in nodes if address in pending]


def fleet_reduction(deployment, candidate):
    """Describe the exact node removals in a reduced fleet plan."""
    if (candidate.get("errored") or candidate.get("complete") is not True or candidate.get("deferred_changes")
            or candidate.get("action_invocations")):
        raise ValueError("A fleet reduction requires a complete Terraform plan.")
    reduced = candidate["variables"]["deployment"]["value"]
    pinned = {key: value for key, value in deployment.items() if key != "fleet_active_nodes"}
    if pinned != {key: value for key, value in reduced.items() if key != "fleet_active_nodes"}:
        raise ValueError("Reducing a fleet may only change its active node set.")
    previous = {node["node_id"]: node for node in fleet_nodes(deployment)}
    remaining = {node["node_id"] for node in fleet_nodes(reduced)}
    if not remaining or not remaining < previous.keys():
        raise ValueError("A reduction must keep at least one node and remove previously active nodes.")
    removed = previous.keys() - remaining
    resources = ("aws_instance", "aws_lb_target_group", "aws_lb_target_group_attachment", "aws_lb_listener_rule", "aws_route53_record")
    targets = {
        f'module.host.{kind}.node["{key}"]': key
        for key in removed for kind in resources
    }
    prior = dict(prior_values(candidate.get("prior_state", {}).get("values", {}).get("root_module", {})))
    expected = set(targets) & prior.keys()
    deleted = {}
    for address, row in managed_changes(candidate).items():
        change = row["change"]
        if change["actions"] == ["no-op"]:
            continue
        if (address not in expected or change["actions"] != ["delete"] or change.get("before") != prior[address]
                or change.get("after") is not None or not isinstance(change["before"].get("id"), str)):
            raise ValueError("The reduction changes a resource outside the deleted node set.")
        if row["type"] == "aws_instance" and targets[address] not in fleet_instances(deployment, [change["before"]]):
            raise ValueError("The deleted instance does not match its reviewed node identity.")
        deleted[address] = change["before"]["id"]
    if expected != deleted.keys() or candidate.get("resource_drift"):
        raise ValueError("The reduction omitted node resources or detected drift. Reconcile before approval.")
    return {"removed_nodes": [previous[key] for key in sorted(removed)],
            "delete_targets": [{"address": address, "id": deleted[address]} for address in sorted(deleted)]}
