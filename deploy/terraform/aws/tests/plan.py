#!/usr/bin/env python3
"""Validate real, offline Terraform plans with synthetic credentials."""
import base64
import gzip
import json
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile

MODULE = Path(__file__).resolve().parents[1]
CLI = MODULE / "deployment.py"


def run(cwd, *args):
    return subprocess.check_output(args, cwd=cwd, encoding="utf-8", env={**os.environ, "PYTHONDONTWRITEBYTECODE": "1"})


def check_plan(root, deployment, case):
    manifest = root / "deployment.tfvars.json"
    manifest.write_text(json.dumps({"deployment": deployment}), encoding="utf-8")
    plan = root / f"{case}.tfplan"
    run(root, "terraform", "plan", "-input=false", "-refresh=false", "-no-color",
        f"-var-file={manifest}", f"-out={plan}")
    report = json.loads(run(root, sys.executable, str(CLI), "summary", str(plan)))
    changes = json.loads(run(root, "terraform", "show", "-json", str(plan)))["resource_changes"]
    types = {r["type"] for r in changes}
    host = next(r["change"]["after"] for r in changes if r["type"] == "aws_instance")
    assert host["associate_public_ip_address"] is False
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
    assert "aws_route53_zone" in types if case == "private" else "aws_acm_certificate" in types
    assert ("aws_lb" in types) == (case == "public")
    ingress = [r["change"]["after"] for r in changes if r["type"] == "aws_vpc_security_group_ingress_rule"]
    assert {rule["from_port"] for rule in ingress} == ({443, 8083} if case == "public" else {443})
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
        deployment["availability_zones"].append("us-east-2b")
        deployment["purchase"] = "spot"
        deployment["endpoint"] = {
            "mode": "public", "hostname": "sandboxes.example.org", "public_zone_id": "Z0123456789",
        }
        deployment["test_expires_at"] = "2026-12-05T01:00:00Z"
        check_plan(root, deployment, "public")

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
