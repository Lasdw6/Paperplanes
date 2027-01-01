#!/usr/bin/env python3
"""Validate real, offline Terraform plans with synthetic credentials."""
import base64
import gzip
import hashlib
import json
import os
import re
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
from required_actions import check_plan_actions

MODULE = Path(__file__).resolve().parents[1]
CLI = MODULE / "deployment.py"


def run(cwd, *args):
    return subprocess.check_output(args, cwd=cwd, encoding="utf-8", env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"})


def configured_reads(module):
    for resource in module.get("resources", []):
        if resource["mode"] == "data":
            yield f"data.{resource['type']}.{resource['name']}"
    for call in module.get("module_calls", {}).values():
        yield from configured_reads(call["module"])


def check_disk_limits(cloud_config, deployment):
    # Existing deployments set none of them and must keep their user data.
    limits, copy, sleep = (deployment.get(key, False) for key in ("sandbox_disk_limits", "sleep_copy_memory", "sleep_enabled"))
    assert ("30-disk-limits.conf" in cloud_config) is (limits or copy or sleep)
    throughput, iops = deployment.get("sandbox_volume_throughput", 125), deployment.get("sandbox_volume_iops", 3000)
    expected = {
        "PP_NODE_DISK_READ_MIB_PER_SEC": throughput if limits else None,
        "PP_NODE_DISK_WRITE_MIB_PER_SEC": throughput * 4 // 5 if limits else None,
        "PP_NODE_DISK_WRITE_IOPS": iops * 4 // 5 if limits else None,
        "PP_NODE_SLEEP_COPY_MEMORY": "true" if copy else None,
        "PP_NODE_SLEEP_ENABLED": "true" if sleep else None,
    }
    for name, value in expected.items():
        assert (name in cloud_config) is (value is not None), name
        assert value is None or re.search(rf"Environment={name}={value}\b", cloud_config), name


def check_plan(root, deployment, case):
    manifest = root / "deployment.tfvars.json"
    manifest.write_text(json.dumps({"deployment": deployment}), encoding="utf-8")
    plan = root / f"{case}.tfplan"
    run(root, "terraform", "plan", "-input=false", "-refresh=false", "-no-color",
        f"-var-file={manifest}", f"-out={plan}")
    report = json.loads(run(root, sys.executable, str(CLI), "summary", str(plan)))
    shown = json.loads(run(root, "terraform", "show", "-json", str(plan)))
    changes = [resource for resource in shown["resource_changes"] if resource["mode"] == "managed"]
    types = {r["type"] for r in changes}
    reads = set(configured_reads(shown["configuration"]["root_module"]))
    check_plan_actions(types, reads, deployment)
    host = next(r["change"]["after"] for r in changes if r["type"] == "aws_instance")
    module = shown["configuration"]["root_module"]["module_calls"]["host"]["module"]
    host_config = next(r for r in module["resources"] if r["type"] == "aws_instance")
    assert set(host_config["depends_on"]) == {
        "aws_iam_role_policy.session", "aws_vpc_security_group_egress_rule.host_https",
    }
    assert host["associate_public_ip_address"] is False
    assert (host.get("timeouts") or {}).get("create") == ("30m" if deployment.get("virtualization", "metal") == "metal" else None)
    expiry = deployment.get("test_expires_at")
    for item in (host["tags"], host["volume_tags"]):
        assert item.get("PaperplanesTestExpiresAt") == expiry
    if expiry:
        for resource in changes:
            after = resource["change"]["after"]
            if "tags" in after:
                assert after["tags"]["PaperplanesTestExpiresAt"] == expiry
    metadata = host["metadata_options"][0]
    assert metadata["http_tokens"] == "required" and metadata["http_put_response_hop_limit"] == 1
    assert metadata["http_protocol_ipv6"] == "disabled"
    for key in ("root_block_device", "ebs_block_device"):
        assert host[key][0]["encrypted"] and host[key][0]["delete_on_termination"]
    cloud_config = gzip.decompress(base64.b64decode(host["user_data_base64"])).decode()
    assert report["data_origin"] in cloud_config
    check_disk_limits(cloud_config, deployment)
    assert all(r["actions"] == ["create"] for r in report["resources"])
    assert len(report["resources"]) == len(changes) + 2
    disks = [row for row in report["resources"] if row["type"] == "ebs_gp3"]
    assert sorted(row["monthly_usd"]["on_demand"] for row in disks) == [1.92, 10.24]
    for purchase in ("on_demand", "spot"):
        assert round(sum(row["monthly_usd"][purchase] for row in report["resources"]), 2) == (
            report["monthly_base_estimate_usd"][purchase])
    agent_policy = next(r["change"]["after"]["policy"] for r in changes if r["type"] == "aws_iam_role_policy")
    heartbeat = next(s for s in json.loads(agent_policy)["Statement"] if s["Action"] == "ssm:UpdateInstanceInformation")
    assert heartbeat["Resource"] == f"arn:aws:ec2:{deployment['region']}:{deployment['account_id']}:instance/*"
    assert heartbeat["Condition"]["StringEquals"]["ssm:resourceTag/PaperplanesDeployment"] == deployment["name"]
    assert ("aws_cloudwatch_log_stream" in types) == (case == "public")
    assert len(report["plan_sha256"]) == 64
    costs = report["monthly_base_estimate_usd"]
    assert costs["on_demand"] > costs["spot"] > 0
    assert "aws_nat_gateway" in types
    assert "aws_acm_certificate" not in types
    if case == "private":
        assert "aws_route53_zone" in types
    else:
        listener = next(r["change"]["after"] for r in changes if r["type"] == "aws_lb_listener")
        assert listener["certificate_arn"] == deployment["endpoint"]["public_certificate_arn"]
        validation = next(r["change"]["after"] for r in changes if r["address"].endswith("aws_route53_record.validation[0]"))
        assert validation["records"] == ["_fixture.acm-validations.aws."]
    assert ("aws_lb" in types) == (case == "public")
    ingress = [r["change"]["after"] for r in changes if r["type"] == "aws_vpc_security_group_ingress_rule"]
    assert {rule["from_port"] for rule in ingress} == ({443, 8083} if case == "public" else {443})
    egress = [r["change"]["after"] for r in changes if r["type"] == "aws_vpc_security_group_egress_rule"]
    assert sorted((rule["from_port"], rule["to_port"], rule["cidr_ipv4"]) for rule in egress) == (
        [(443, 443, "0.0.0.0/0"), (1024, 65535, None), (8083, 8083, None)] if case == "public"
        else [(443, 443, "0.0.0.0/0")])
    if case == "public":
        assert host["instance_market_options"][0]["market_type"] == "spot"
        template = next(r["change"]["after"] for r in changes if r["type"] == "aws_launch_template")
        assert template["tag_specifications"] == [{
            "resource_type": "spot-instances-request",
            "tags": {"PaperplanesDeployment": deployment["name"], "PaperplanesTestExpiresAt": expiry},
        }]
        assert host["launch_template"]
    else:
        assert not host.get("instance_market_options")
        assert ingress[0]["cidr_ipv4"] == "10.74.0.0/16"
    backend = run(root, sys.executable, str(CLI), "backend", str(manifest))
    assert "dynamodb_table" in backend and deployment["account_id"] in backend
    print(f"{case}: {len(changes)} Terraform create actions, cost {costs}")


def check_pilot_plan(root, manifest, case):
    manifest_path = root / "pilot-input.json"
    manifest_path.write_text(json.dumps(manifest), encoding="utf-8")
    tfvars = root / "pilot.tfvars.json"
    tfvars.write_text(run(root, sys.executable, str(CLI), "compile-manifest", str(manifest_path)),
                     encoding="utf-8")
    plan_path = root / f"pilot-{case}.tfplan"
    run(root, "terraform", "plan", "-input=false", "-refresh=false", "-no-color",
        f"-var-file={tfvars}", f"-out={plan_path}")
    plan = json.loads(run(root, "terraform", "show", "-json", str(plan_path)))
    resources = {row["type"]: row["change"]["after"] for row in plan["resource_changes"]
                 if row["mode"] == "managed"}
    deployment = manifest["deployment"]
    check_plan_actions(set(resources), set(configured_reads(plan["configuration"]["root_module"])), deployment)
    for resource in resources.values():
        if "tags" in resource:
            for key, value in (("Name", deployment["name"]), ("ppr.owner", deployment["owner"])):
                assert resource["tags"][key] == value
    host = resources["aws_instance"]
    assert host["volume_tags"]["ppr.owner"] == deployment["owner"]
    if deployment.get("pin_agent_capacity"):
        disk = host["ebs_block_device"][0]
        for attribute, field in (("volume_size", "sandbox_volume_gib"), ("iops", "sandbox_volume_iops"),
                                 ("throughput", "sandbox_volume_throughput")):
            assert disk[attribute] == deployment[field]
        cloud_config = gzip.decompress(base64.b64decode(host["user_data_base64"])).decode()
        # yamlencode quotes the compact JSON written by cloud-init.
        cloud_config = cloud_config.replace(r'\"', '"')
        assert f'"max_sandboxes":{deployment["max_sandboxes"]}' in cloud_config
        assert '"pin_agent_capacity":true' in cloud_config
        report = json.loads(run(root, sys.executable, str(CLI), "summary", str(plan_path)))
        sandbox = next(row for row in report["resources"] if row["address"].endswith("ebs_block_device"))
        expected = (.08 * disk["volume_size"] + .005 * (disk["iops"] - 3000) + .04 * (disk["throughput"] - 125))
        assert sandbox["monthly_usd"]["on_demand"] == round(expected, 2)
    template = resources["aws_launch_template"]
    spot = deployment["purchase"] == "spot"
    expected_tags = ["spot-instances-request", "network-interface"] if spot else ["network-interface"]
    assert [tags["resource_type"] for tags in template["tag_specifications"]] == expected_tags
    assert all(tags["tags"]["ppr.owner"] == deployment["owner"] for tags in template["tag_specifications"])
    if case == "private":
        assert host["cpu_options"][0]["nested_virtualization"] == "enabled"
        assert "aws_route53_zone" in resources and "aws_lb" not in resources
    else:
        assert not host.get("cpu_options")
        assert resources["aws_acm_certificate"]["domain_name"] == deployment["endpoint"]["hostname"]
        assert "aws_acm_certificate_validation" in resources and "aws_lb_listener" in resources
    handoff = plan["output_changes"]["handoff"]["after"]
    assert "runtime" not in handoff["host"] and "pilot" not in handoff["host"]
    for release in ("runtime", "pilot"):
        for key, value in deployment[release].items():
            assert handoff["requested_releases"][release][key] == value
    assert handoff["schema_version"] == 1
    assert handoff["endpoint"]["mode"] == case
    assert handoff["enrollment"]["profile_revision"] == deployment["profile_revision"]
    assert handoff["network"]["guest_egress"] == deployment["guest_egress"]
    internet_rules = [row["change"]["after"] for row in plan["resource_changes"]
                      if ".sandbox_internet[" in row["address"]]
    endpoint_rules = [row["change"]["after"] for row in plan["resource_changes"]
                      if ".block_sandbox_egress[" in row["address"]]
    managed = deployment.get("managed_guest_egress", False)
    assert handoff["network"]["managed_guest_egress"] is managed
    user_data = base64.b64decode(host["user_data_base64"])
    cloud_config = gzip.decompress(user_data).decode()
    assert ("/usr/local/sbin/paperplanes-sandbox-internet" in cloud_config) is managed
    assert ("30-managed-guest-access.conf" in cloud_config) is managed
    # Both ways to open sandbox internet need the internet profile from the first start.
    assert ('"guest_egress":"internet"' in cloud_config.replace(r'\"', '"')) is (
        managed or deployment["guest_egress"] == "internet")
    assert ("/etc/systemd/system/paperplanes-spot.timer" in cloud_config) is spot
    check_disk_limits(cloud_config, deployment)
    if managed:
        size = len(host["user_data_base64"])
        assert size <= 20800, f"managed {deployment['purchase']} user data has only {21844 - size} characters of headroom"
        print(f"Managed {deployment['purchase']} ({deployment['guest_egress']}) user data: "
              f"{size} characters ({len(user_data)} compressed bytes)")
    if deployment["guest_egress"] == "internet" or managed:
        assert {(r["ip_protocol"], r["from_port"], r["to_port"], r["cidr_ipv4"]) for r in internet_rules} == {
            (proto, first, last, "0.0.0.0/0") for proto in ("tcp", "udp") for first, last in [(1, 24), (26, 65535)]
        }
        if case == "public":
            rule, = endpoint_rules
            assert rule["priority"] == 5
            assert rule["action"][0]["fixed_response"][0]["status_code"] == "403"
    else:
        assert not internet_rules and not endpoint_rules
    print(f"Pilot {case}: {len(resources)} Terraform resource types, tagged host and v1 handoff")


def check_extra_plan(root, manifest, case):
    """Terraform prepares the extra server and never starts it."""
    path, tfvars, plan_path = (root / f"extra-{case}.{end}" for end in ("json", "tfvars.json", "tfplan"))
    path.write_text(json.dumps(manifest), encoding="utf-8")
    tfvars.write_text(run(root, sys.executable, str(CLI), "compile-manifest", str(path)), encoding="utf-8")
    run(root, "terraform", "plan", "-input=false", "-refresh=false", "-no-color", f"-var-file={tfvars}", f"-out={plan_path}")
    plan = json.loads(run(root, "terraform", "show", "-json", str(plan_path)))
    deployment = manifest["deployment"]
    name, types = deployment["name"], deployment["extra_server"]["types"]
    rows = [row for row in plan["resource_changes"] if row["mode"] == "managed"]
    check_plan_actions({row["type"] for row in rows}, set(configured_reads(plan["configuration"]["root_module"])), deployment)
    planned = {row["address"].removeprefix("module.host."): row["change"]["after"] for row in rows}
    main, = (value for key, value in planned.items() if key.startswith("aws_instance."))
    assert main["instance_type"] == deployment["instance_type"]
    interface = planned["aws_network_interface.extra[0]"]
    assert interface["tags"]["PaperplanesElasticSlot"] == name and interface["tags"]["PaperplanesDeployment"] == name
    templates = {key: value for key, value in planned.items() if key.startswith("aws_launch_template.extra[")}
    assert {template["instance_type"] for template in templates.values()} == set(types)
    for template in templates.values():
        size = types[template["instance_type"]]
        assert template["instance_initiated_shutdown_behavior"] == "terminate"
        assert not template.get("instance_market_options")
        assert template["cpu_options"][0]["nested_virtualization"] == "enabled"
        assert template["metadata_options"][0]["http_tokens"] == "required"
        assert template["metadata_options"][0]["instance_metadata_tags"] == "enabled"
        network, = template["network_interfaces"]
        assert (network["device_index"], network["delete_on_termination"]) == (0, "false")
        disks = [row["ebs"][0] for row in template["block_device_mappings"]]
        assert [disk["volume_size"] for disk in disks] == [24, size["sandbox_volume_gib"]]
        assert all(disk["encrypted"] == disk["delete_on_termination"] == "true" for disk in disks)
        assert [tags["resource_type"] for tags in template["tag_specifications"]] == ["instance", "volume"]
        assert all(tags["tags"]["PaperplanesElasticSlot"] == name for tags in template["tag_specifications"])
        cloud_config = gzip.decompress(base64.b64decode(template["user_data"])).decode()
        commands = cloud_config[cloud_config.index('"runcmd"'):cloud_config.index('"write_files"')]
        assert commands.index("paperplanes-extra") < commands.index("prepare") < commands.index("paperplanes-bootstrap")
        settings = cloud_config.replace(r'\"', '"')
        assert f'"max_sandboxes":{size["max_sandboxes"]}' in settings
        assert f'"sandbox_gib":{size["sandbox_volume_gib"]}' in settings
        assert f'"hostname":"extra.{deployment["endpoint"]["hostname"]}"' in settings
        assert "/usr/local/sbin/paperplanes-spot" not in cloud_config
        # The volume speed belongs to the type, not to the main server.
        shared = {key: value for key, value in deployment.items() if not key.startswith("sandbox_volume_")}
        check_disk_limits(cloud_config, {**shared, **size})
        assert len(template["user_data"]) <= 21844
    main_data = gzip.decompress(base64.b64decode(main["user_data_base64"])).decode()
    assert "paperplanes-extra" not in main_data and "extra." + deployment["endpoint"]["hostname"] not in main_data
    if case == "public":
        assert planned["aws_lb_target_group.extra[0]"]["target_type"] == "ip"
        assert planned["aws_acm_certificate.extra[0]"]["domain_name"] == "extra." + deployment["endpoint"]["hostname"]
        assert planned["aws_route53_record.extra_public[0]"]["name"] == "extra." + deployment["endpoint"]["hostname"]
        assert planned["aws_lb_listener_rule.extra[0]"]["priority"] == 11
        assert "aws_lb_listener_certificate.extra[0]" in planned
    else:
        assert "aws_route53_record.extra_private[0]" in planned and "aws_lb" not in {row["type"] for row in rows}
    assert set(plan["output_changes"]["handoff"]["after"]["extra_server"]["types"]) == set(types)
    report = json.loads(run(root, sys.executable, str(CLI), "summary", str(plan_path)))
    extra = [row for row in report["resources"] if ".extra" in row["address"]]
    assert extra and all(row["monthly_usd"] == {"on_demand": 0.0, "spot": 0.0} for row in extra), extra
    for kind in ("provisioner", "public_endpoint", "runtime_boundary"):
        if kind == "public_endpoint" and case == "private":
            continue
        run(root, sys.executable, str(CLI), "provisioning-policy", str(tfvars), "--kind", kind)
    sizes = sorted(len(template["user_data"]) for template in templates.values())
    print(f"Extra server, {case}: {len(templates)} types, {len(extra)} resources without a base charge, "
          f"up to {sizes[-1]} characters of user data")


def check_running_server_is_kept(root, deployment):
    """Terraform must not replace a running server, and delete its sandboxes, because of other user data."""
    work = root / "kept"
    shutil.copytree(root, work, ignore=shutil.ignore_patterns("*.tfplan", "*.tfvars.json", "kept"), symlinks=True)
    entry = work / "main.tf"
    entry.write_text(entry.read_text(encoding="utf-8").replace('"./.."', f'"{root.parent.as_posix()}"'), encoding="utf-8")
    state = work / "terraform.tfstate"

    def plan(wanted, *options, refusal=None):
        (work / "kept.tfvars.json").write_text(json.dumps({"deployment": wanted}), encoding="utf-8")
        args = ("terraform", "plan", "-input=false", "-refresh=false", "-no-color", "-var-file=kept.tfvars.json", "-out=kept.tfplan", *options)
        if refusal:
            failed = subprocess.run(args, cwd=work, capture_output=True, text=True)
            assert failed.returncode == 1 and refusal in " ".join(failed.stderr.split()), failed.stderr
            return
        run(work, *args)
        return json.loads(run(work, "terraform", "show", "-json", "kept.tfplan"))

    def host(shown):
        return next(row["change"] for row in shown["resource_changes"] if row["address"] == "module.host.aws_instance.host")

    def save_state(shown, serial):
        rows = [row for row in shown["resource_changes"] if row["mode"] == "managed" and row["change"]["after"] is not None]
        versions = {row["address"]: row["schema_version"] for row in shown["planned_values"]["root_module"]["child_modules"][0]["resources"]}
        resources = {}
        for row in rows:
            name = ("lt-" if row["type"] == "aws_launch_template" else "") + hashlib.sha256(row["address"].encode()).hexdigest()[:17]
            values = {**row["change"]["after"], "id": (row["change"]["before"] or {}).get("id") or row["change"]["after"].get("id") or name}
            known = {"arn": f"arn:aws:iam::{deployment['account_id']}:role/{name}", "zone_id": name,
                     "security_groups": [], "ipv6_addresses": [], "secondary_private_ips": [],
                     "private_ip": "10.0.0.10"}
            for key, value in known.items():
                if row["change"]["after_unknown"].get(key):
                    values[key] = value
            resource = resources.setdefault((row["type"], row["name"]), {
                "module": row["module_address"], "mode": "managed", "type": row["type"], "name": row["name"],
                "provider": f'provider["{row["provider_name"]}"]', "instances": []})
            if row["type"] == "terraform_data":
                mode = {"value": values["input"], "type": "string"}
                values.update(input=mode, output=mode)
            instance = {"schema_version": versions[row["address"]], "attributes": values}
            resource["instances"].append(instance if "index" not in row else {"index_key": row["index"], **instance})
            if "index" in row:
                resource["each"] = "list" if isinstance(row["index"], int) else "map"
        state.write_text(json.dumps({"version": 4, "terraform_version": "1.0.0", "serial": serial, "lineage": "fixture",
                                     "outputs": {}, "resources": list(resources.values())}), encoding="utf-8")

    run(work, "terraform", "init", "-input=false", "-no-color")
    # Write what an apply would leave behind. An ID can show up in other resources, so go on until the server misses nothing.
    for serial in range(1, 9):
        shown = plan(deployment)
        if host(shown)["actions"] == ["no-op"]:
            break
        save_state(shown, serial)
    assert host(shown)["actions"] == ["no-op"], (host(shown)["actions"], host(shown).get("replace_paths"))
    old = host(shown)["before"]["user_data_base64"]
    other = {**deployment, "sleep_enabled": True, "pilot": {**deployment["pilot"], "tag": "v9.9.9"}}
    change = host(plan(other))
    assert change["actions"] == ["no-op"], f"Other user data would {' and '.join(change['actions'])} a running server."
    change = host(plan(other, "-replace=module.host.aws_instance.host"))
    assert "create" in change["actions"] and "delete" in change["actions"] and change["after"]["user_data_base64"] != old
    print("Other user data keeps a running server. A replacement on request gets the new user data.")

    def assert_replacement(shown):
        assert host(shown)["actions"] == ["delete", "create"], host(shown)["actions"]

    internet = {**deployment, "guest_egress": "internet"}
    managed = {**deployment, "managed_guest_egress": True}
    replacement = plan(internet)
    assert_replacement(replacement)
    assert_replacement(plan(managed))

    def aws_changes(shown):
        return {r["address"]: r["change"]["actions"] for r in shown["resource_changes"] if r["type"].startswith("aws_")}

    # Exercise upgrade from state created before the trigger existed.
    before_upgrade = plan(deployment)
    legacy = json.loads(state.read_text(encoding="utf-8"))
    legacy["resources"] = [r for r in legacy["resources"] if r["type"] != "terraform_data"]
    state.write_text(json.dumps(legacy), encoding="utf-8")
    upgrade = plan(deployment)
    assert host(upgrade)["actions"] == ["no-op"]
    assert aws_changes(upgrade) == aws_changes(before_upgrade), aws_changes(upgrade)
    trigger, = (r for r in upgrade["resource_changes"] if r["type"] == "terraform_data")
    assert trigger["change"]["actions"] == ["create"]
    refusal = "running server was set up with different sandbox internet settings"
    plan(internet, refusal=refusal)
    plan({**internet, "test_expires_at": "2027-01-02T00:00:00Z"}, refusal=refusal)
    assert_replacement(plan(internet, "-replace=module.host.aws_instance.host"))

    save_state(replacement, serial + 1)
    assert_replacement(plan(deployment))
    to_managed = plan(managed)
    assert_replacement(to_managed)
    save_state(to_managed, serial + 2)
    assert_replacement(plan(internet))
    assert_replacement(plan(deployment))
    managed_same = plan({**managed, "guest_egress": "internet"})
    assert host(managed_same)["actions"] == ["no-op"]
    assert aws_changes(managed_same) == aws_changes(plan(managed))
    assert host(plan(managed, "-destroy"))["actions"] == ["delete"]
    print("Boot-time egress changes replace the server. A legacy upgrade and equivalent managed settings keep it.")


def main():
    # Deliberately isolate this process from any AWS account or configured endpoint.
    for name in list(os.environ):
        if name.startswith(("AWS_", "TF_CLI_ARGS")):
            del os.environ[name]
    os.environ["AWS_EC2_METADATA_DISABLED"] = "true"
    for service in ("EC2", "STS", "IAM", "ROUTE_53", "ACM", "ELASTIC_LOAD_BALANCING_V2"):
        os.environ[f"AWS_ENDPOINT_URL_{service}"] = "http://127.0.0.1:1"
    with tempfile.TemporaryDirectory(prefix="paperplanes-plan-") as work:
        module = Path(work) / "module"
        shutil.copytree(MODULE, module, ignore=shutil.ignore_patterns(
            ".terraform", "*.tfplan", "*.tfstate*", "__pycache__", "*auto.tfvars*",
        ))
        root = module / "root"
        entry = root / "main.tf"
        source = entry.read_text(encoding="utf-8")
        source = source.replace('  backend "s3" {\n    encrypt = true\n  }\n', "")
        source = source.replace("  allowed_account_ids = [var.deployment.account_id]", """
  access_key                  = "fixture-access"
  secret_key                  = "fixture-secret"
  skip_credentials_validation = true
  skip_requesting_account_id  = true
  skip_metadata_api_check     = true
  skip_region_validation      = true
""")
        entry.write_text(source, encoding="utf-8")
        # Override only the lookup executable. The test still plans a real
        # external data source and the managed Route 53/ALB resources.
        lookup = root / "acm_fixture.py"
        lookup.write_text(
            'import json, sys\n'
            'query = json.load(sys.stdin)\n'
            'assert query["certificate_arn"].endswith("000000000001")\n'
            'print(json.dumps({"name": "_fixture." + query["hostname"], '
            '"type": "CNAME", "value": "_fixture.acm-validations.aws."}))\n',
            encoding="utf-8",
        )
        program = json.dumps([Path(sys.executable).as_posix(), lookup.as_posix()])
        (module / "certificate_override.tf").write_text(
            f'data "external" "public_certificate" {{\n  program = {program}\n}}\n', encoding="utf-8",
        )
        zone_lookup = root / "zone_fixture.py"
        zone_lookup.write_text(
            'import json, sys\n'
            'query = json.load(sys.stdin)\n'
            'assert query["zone_id"] == "ZPUBLIC1"\n'
            'print(json.dumps({"name": "sandbox.example.org", "private": "false"}))\n',
            encoding="utf-8",
        )
        program = json.dumps([Path(sys.executable).as_posix(), zone_lookup.as_posix()])
        (module / "zone_override.tf").write_text(
            f'data "external" "managed_public_zone" {{\n  program = {program}\n}}\n', encoding="utf-8",
        )
        run(root, "terraform", "init", "-input=false", "-lockfile=readonly", "-no-color")
        run(root, "terraform", "validate", "-no-color")
        shutil.copyfile(root / ".terraform.lock.hcl", module / ".terraform.lock.hcl")
        run(module, "terraform", "init", "-input=false", "-lockfile=readonly", "-no-color")
        existing = run(module, "terraform", "test", "-no-color").strip()
        assert "1 passed, 0 failed" in existing, existing
        print(existing)
        deployment = json.loads((root / "deployment.example.tfvars.json").read_text())["deployment"]
        deployment["ami_id"] = "ami-0123456789abcdef0"
        deployment["ssh_public_key"] = "ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIGbNm9sYk6spqwGe5/J0KLGK1QmRSOKJ7TEBC6P6SfoC"
        deployment["runtime"] = {"tag": "v1.0.0", "commit": "a" * 40, "checksums_sha256": "a" * 64}
        deployment["pilot"] = {"tag": "v1.0.0", "archive_sha256": "b" * 64}
        check_plan(root, deployment, "private")
        check_running_server_is_kept(root, deployment)
        deployment["availability_zones"].append("us-east-2b")
        deployment["purchase"] = "spot"
        deployment["endpoint"] = {
            "mode": "public", "hostname": "sandboxes.example.org", "public_zone_id": "Z0123456789",
            "public_certificate_arn": "arn:aws:acm:us-east-2:123456789012:certificate/00000000-0000-0000-0000-000000000001",
        }
        deployment["test_expires_at"] = "2026-12-05T01:00:00Z"
        check_plan(root, deployment, "public")

        pilot = json.loads((module / "deployment-v1.example.json").read_text())
        check_pilot_plan(root, pilot, "private")
        pilot["deployment"]["sleep_enabled"] = True
        check_pilot_plan(root, pilot, "private")
        pilot["deployment"]["sleep_copy_memory"] = True
        check_pilot_plan(root, pilot, "private")
        pilot["deployment"].update(
            sandbox_disk_limits=True,
            instance_type="c5n.metal",
            virtualization="metal",
            availability_zones=["us-east-2a", "us-east-2b"],
            endpoint={"mode": "public", "hostname": "sandbox.example.org",
                      "certificate_mode": "acm-dns", "public_zone_id": "ZPUBLIC1", "managed_public_zone": True},
        )
        check_pilot_plan(root, pilot, "public")
        pilot["deployment"]["guest_egress"] = "internet"
        check_pilot_plan(root, pilot, "public")
        pilot["deployment"]["managed_guest_egress"] = True
        check_pilot_plan(root, pilot, "public")
        pilot["deployment"]["guest_egress"] = "runtime-profile"
        check_pilot_plan(root, pilot, "public")
        pilot["deployment"]["purchase"] = "spot"
        check_pilot_plan(root, pilot, "public")
        pilot["deployment"]["guest_egress"] = "internet"
        check_pilot_plan(root, pilot, "public")
        pilot["deployment"]["extra_server"] = {"types": {
            "c8i.2xlarge": {"max_sandboxes": 7, "sandbox_volume_gib": 89},
            "m8i.4xlarge": {"max_sandboxes": 16, "sandbox_volume_gib": 161, "sandbox_volume_iops": 3200,
                            "sandbox_volume_throughput": 267},
        }}
        check_extra_plan(root, pilot, "public")
        private = json.loads((module / "deployment-v1.example.json").read_text())
        private["deployment"]["extra_server"] = pilot["deployment"].pop("extra_server")
        check_extra_plan(root, private, "private")
        pilot["deployment"]["endpoint"]["hostname"] = "another.example.org"
        tfvars = root / "mismatched-zone.tfvars.json"
        tfvars.write_text(json.dumps(pilot), encoding="utf-8")
        rejected = subprocess.run(
            ["terraform", "plan", "-input=false", "-refresh=false", "-no-color", f"-var-file={tfvars}"],
            cwd=root, capture_output=True, text=True,
        )
        assert rejected.returncode == 1 and "its apex must match the runtime hostname" in " ".join(rejected.stderr.split()), rejected.stderr

        deployment["endpoint"]["hostname"] = "a" * 53 + ".example.org"
        assert len(deployment["endpoint"]["hostname"]) == 65
        manifest = root / "deployment.tfvars.json"
        manifest.write_text(json.dumps({"deployment": deployment}), encoding="utf-8")
        rejected = subprocess.run(
            ["terraform", "plan", "-input=false", "-refresh=false", "-no-color", f"-var-file={manifest}"],
            cwd=root, capture_output=True, text=True,
        )
        assert rejected.returncode == 1 and "at most 64 octets for ACM" in rejected.stderr, rejected.stderr
        print("Rejected a 65-octet public certificate hostname.")


if __name__ == "__main__":
    main()
