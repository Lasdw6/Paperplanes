#!/usr/bin/env python3
"""Check the pinned Terraform provider's required AWS permissions without applying."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from fnmatch import fnmatchcase
import json
import os
from pathlib import Path
import re
import subprocess
import sys
from tempfile import TemporaryDirectory

HERE = Path(__file__).resolve().parent
sys.path.insert(0, str(HERE.parent))
from provisioning_policy import TAG, policies, workspace_key_prefix


def scenario_values(deployment):
    name, region, account = (deployment[field] for field in ("name", "region", "account_id"))
    ec2 = f"arn:aws:ec2:{region}:{account}"
    iam = f"arn:aws:iam::{account}"
    elb = f"arn:aws:elasticloadbalancing:{region}:{account}"
    state = {"bucket": "fixture-customer-state", "key": f"paperplanes/{name}.tfstate",
             "region": region, "dynamodb_table": "fixture-lock-table"}
    if deployment.get("contract_version") == 1:
        state.update(key=f"installations/{name}/terraform.tfstate", use_lockfile=True)
    boundary = f"{iam}:policy/{name}-runtime-boundary"
    deployment.update(state=state, runtime_permissions_boundary_arn=boundary)
    dns = deployment["endpoint"]
    log_group = f"arn:aws:logs:{region}:{account}:log-group:/paperplanes/{name}/spot"
    existing = deployment.get("existing_network", {})
    vpc_id = existing.get("vpc_id", "vpc-0123456789abcdef0")
    zone_id = dns.get("public_zone_id") or dns.get("private_zone_id", "ZPRIVATE1")
    certificate_arn = dns.get(
        "public_certificate_arn",
        f"arn:aws:acm:{region}:{account}:certificate/00000000-0000-0000-0000-000000000001",
    )
    return {
        "name": name, "region": region, "ec2": ec2, "iam": iam, "boundary": boundary,
        "owner": deployment.get("owner", ""),
        "role": f"{iam}:role/{name}-runtime", "profile": f"{iam}:instance-profile/{name}-runtime",
        "bucket": f"arn:aws:s3:::{state['bucket']}", "key": state["key"],
        "workspace": workspace_key_prefix(state["key"]),
        "lock": f"{state['bucket']}/{state['key']}",
        "table": f"arn:aws:dynamodb:{region}:{account}:table/{state['dynamodb_table']}",
        "hostname": dns["hostname"],
        "zone": f"arn:aws:route53:::hostedzone/{zone_id}", "zone_id": zone_id,
        "vpc_id": vpc_id, "extra_hostname": "extra." + dns["hostname"],
        "extra_group": f"{elb}:targetgroup/{name}-extra/0123456789abcdef",
        "image": f"arn:aws:ec2:{region}::image/{deployment['ami_id']}",
        "vpc": f"{ec2}:vpc/{vpc_id}",
        "subnet": f"{ec2}:subnet/{existing.get('host_subnet_id', 'subnet-0123456789abcdef0')}",
        "route_table": f"{ec2}:route-table/rtb-0123456789abcdef0",
        "igw": f"{ec2}:internet-gateway/igw-0123456789abcdef0",
        "eip": f"{ec2}:elastic-ip/eipalloc-0123456789abcdef0",
        "nat": f"{ec2}:natgateway/nat-0123456789abcdef0",
        "sg": f"{ec2}:security-group/sg-0123456789abcdef0",
        "sg_rule": f"{ec2}:security-group-rule/sgr-0123456789abcdef0",
        "key_pair": f"{ec2}:key-pair/{name}-operator",
        "instance": f"{ec2}:instance/i-0123456789abcdef0",
        "eni": f"{ec2}:network-interface/eni-0123456789abcdef0",
        "volume": f"{ec2}:volume/vol-0123456789abcdef0",
        "spot": f"{ec2}:spot-instances-request/sir-01234567",
        "template": f"{ec2}:launch-template/lt-0123456789abcdef0",
        "ssm_document": f"arn:aws:ssm:{region}::document/AWS-StartSSHSession",
        "session": f"arn:aws:ssm:{region}:{account}:session/fixture-user-operation",
        "log_group": log_group, "stream": f"{log_group}:log-stream:interruptions",
        "cert": certificate_arn,
        "acm_scope": f"arn:aws:acm:{region}:{account}:certificate/*",
        "unrelated_cert": f"arn:aws:acm:{region}:{account}:certificate/00000000-0000-0000-0000-000000000002",
        "alb": f"{elb}:loadbalancer/app/{name}-data/0123456789abcdef",
        "target_group": f"{elb}:targetgroup/{name}-data/0123456789abcdef",
        "listener": f"{elb}:listener/app/{name}-data/0123456789abcdef/0123456789abcdef",
        "listener_rule": f"{elb}:listener-rule/app/{name}-data/0123456789abcdef/0123456789abcdef/0123456789abcdef",
    }


def array(value):
    return value if isinstance(value, list) else [value]


def load_fixture():
    fixture = json.loads((HERE / "required-actions.json").read_text())
    lock = (HERE.parent / "root/.terraform.lock.hcl").read_text()
    locked = re.search(r'provider "registry.terraform.io/hashicorp/aws" \{\s*version\s*= "([^"]+)"', lock)
    if not locked or locked[1] != fixture["aws_provider_version"]:
        raise ValueError("Review required-actions.json when updating the pinned Terraform AWS provider.")
    return fixture


def managed_endpoint(deployment):
    if deployment.get("contract_version") == 1:
        endpoint = deployment["endpoint"]
        if endpoint["mode"] == "private" and not endpoint.get("private_zone_id"):
            return "zone"
        if endpoint.get("certificate_mode") == "acm-dns":
            return "certificate"
    return None


def applies(case, deployment):
    mode = deployment["endpoint"]["mode"]
    network = "existing" if deployment.get("existing_network") else "new"
    purchase = deployment.get("purchase", "on-demand")
    managed = managed_endpoint(deployment)
    version = deployment.get("contract_version")
    extra = "extra_server" in deployment
    return (
        mode in case.get("modes", [mode])
        and case.get("network", network) == network
        and case.get("purchase", purchase) == purchase
        and case.get("managed_endpoint", managed) == managed
        and case.get("contract_version", version) == version
        and case.get("extra", extra) == extra
    )


def check_plan_actions(resource_types, data_sources, deployment):
    fixture = load_fixture()
    available = {"pilot": set(), "operator": set(), "runtime": set()}
    for case in fixture["cases"]:
        if case.get("allowed", True) and applies(case, deployment):
            available[case.get("role", "pilot")].update(case["actions"])
    for kind in sorted(resource_types - {"terraform_data"}):
        required = fixture["resource_actions"].get(kind)
        assert required, f"Review the pinned provider calls and add a permission entry for {kind}."
        if kind == "aws_instance" and deployment.get("purchase") == "spot":
            required = [*required, "ec2:CancelSpotInstanceRequests"]
        role = "operator" if kind == "aws_route53_zone" and managed_endpoint(deployment) != "zone" else "pilot"
        missing = set(required) - available[role]
        assert not missing, f"Missing {role} permission cases for {kind}: {missing}"
    # Terraform omits successful data source reads from resource_changes.
    # Audit declarations, including reads on the existing-network paths.
    pilot_reads = {action for case in fixture["cases"]
                   if case.get("allowed", True) and case.get("role", "pilot") == "pilot"
                   for action in case["actions"]}
    for source in sorted(data_sources - {"data.external.host_boot_egress"}):
        required = fixture["resource_actions"].get(source)
        assert required, f"Review the AWS calls and add a permission entry for {source}."
        assert set(required) <= pilot_reads, f"Missing Pilot permission cases for {source}: {set(required) - pilot_reads}"


def render_operator_policy(fixture, mode, values):
    def expand(node):
        if isinstance(node, str):
            return node.format_map(values)
        if isinstance(node, list):
            return [expand(item) for item in node]
        if isinstance(node, dict):
            return {key: expand(item) for key, item in node.items()}
        return node

    return {"Version": "2012-10-17", "Statement": [
        {"Effect": "Allow", **expand({key: value for key, value in entry.items() if key != "modes"})}
        for entry in fixture["operator_policy"] if mode in entry.get("modes", [mode])
    ]}


def cases():
    fixture = load_fixture()
    for scenario, deployment in fixture["scenarios"].items():
        values = scenario_values(deployment)
        mode = deployment["endpoint"]["mode"]
        rendered = {"bootstrap": policies(deployment)}
        managed = managed_endpoint(deployment)
        if managed:
            ids = {"aws_vpc": [values["vpc_id"]]}
            if managed == "zone":
                ids["aws_route53_zone"] = [values["zone_id"]]
            else:
                ids["aws_acm_certificate"] = [values["cert"]]
            for phase in ("provision", "teardown"):
                rendered[phase] = policies(deployment, managed_resources=ids, phase=phase)
        operator_policy = render_operator_policy(fixture, mode, values)
        for case in fixture["cases"]:
            if not applies(case, deployment):
                continue
            phase = case.get("phase", "bootstrap")
            policies_for_phase = rendered[phase]
            identities = {
                "operator": [operator_policy],
                "pilot": [policy for kind, policy in policies_for_phase.items()
                          if kind != "runtime_boundary" and policy["Statement"]],
                "runtime": [policies_for_phase["runtime_boundary"]],
            }
            identity = case.get("role", "pilot")
            documents = identities[identity]
            context = {"aws:RequestedRegion": [values["region"]]}
            for kind in ("request", "resource"):
                if case.get("tags") in (kind, "both"):
                    context[f"aws:{kind.title()}Tag/{TAG}"] = [values["name"]]
            context.update({key: [part.format_map(values) for part in array(value)]
                            for key, value in case.get("context", {}).items()})
            yield f"{scenario}/{phase}/{identity}", documents, case["actions"], case["resource"].format_map(values), context, case.get("allowed", True)


def local_decision(documents, action, resource, context):
    def allowed_condition(operator, key, values):
        actual = context.get(key, [])
        expected = array(values)
        if operator == "Null":
            return str(not actual).lower() == expected[0]
        if operator == "StringEqualsIfExists" and not actual:
            return True
        if operator in ("StringEquals", "StringEqualsIfExists"):
            return bool(set(actual).intersection(expected))
        if operator == "StringLike":
            return any(fnmatchcase(item, pattern) for item in actual for pattern in expected)
        if operator == "ForAllValues:StringEquals":
            return all(item in expected for item in actual)
        if operator == "ForAllValues:StringLike":
            return all(any(fnmatchcase(item, pattern) for pattern in expected) for item in actual)
        raise ValueError(f"Unsupported fixture condition: {operator}")

    def matches(statement):
        assert statement["Effect"] == "Allow", "Extend the offline fixture evaluator to cover deny policies."
        patterns = (
            re.sub(r"\$\{([^}]+)\}", lambda m: context.get(m[1], ["~missing~"])[0], arn)
            for arn in array(statement["Resource"])
        )
        return (
            any(fnmatchcase(action.lower(), pattern.lower()) for pattern in array(statement["Action"]))
            and any(fnmatchcase(resource, pattern) for pattern in patterns)
            and all(allowed_condition(operator, key, values)
                    for operator, conditions in statement.get("Condition", {}).items()
                    for key, values in conditions.items())
        )

    return any(matches(statement) for document in documents for statement in document["Statement"])


def simulation_env(profile):
    # Reuse one session so parallel invocations do not refresh the profile
    # over and over. Exported credentials stay in subprocess memory.
    output = subprocess.check_output([
        "aws", "--profile", profile, "--no-cli-pager", "configure", "export-credentials", "--format", "process",
    ], encoding="utf-8")
    credentials = json.loads(output)
    env = {
        **os.environ,
        "AWS_ACCESS_KEY_ID": credentials["AccessKeyId"],
        "AWS_SECRET_ACCESS_KEY": credentials["SecretAccessKey"],
        "AWS_MAX_ATTEMPTS": "8",
        "AWS_RETRY_MODE": "adaptive",
    }
    env.pop("AWS_SECURITY_TOKEN", None)
    env.pop("AWS_SESSION_TOKEN", None)
    if credentials.get("SessionToken"):
        env["AWS_SESSION_TOKEN"] = credentials["SessionToken"]
    return env


def simulate(case, env, directory, index):
    mode, documents, actions, resource, context, expected = case
    request = {
        "PolicyInputList": [json.dumps(document, separators=(",", ":")) for document in documents],
        "ActionNames": actions,
        "ResourceArns": [resource],
        "ContextEntries": [
            {"ContextKeyName": key, "ContextKeyValues": values,
             "ContextKeyType": "stringList" if key in ("dynamodb:LeadingKeys", "aws:TagKeys", "acm:DomainNames")
             or key.startswith("route53:ChangeResourceRecordSets") else "string"}
            for key, values in context.items()
        ],
    }
    path = directory / f"{index}.json"
    path.write_text(json.dumps(request), encoding="utf-8")
    output = subprocess.check_output([
        "aws", "--region", context["aws:RequestedRegion"][0], "--no-cli-pager", "--output", "json",
        "iam", "simulate-custom-policy", "--cli-input-json", f"file://{path}",
    ], encoding="utf-8", env=env)
    results = json.loads(output)["EvaluationResults"]
    decisions = {result["EvalActionName"]: result["EvalDecision"] for result in results}
    if decisions.keys() != set(actions) or any((value == "allowed") != expected for value in decisions.values()):
        raise AssertionError(f"{mode} {resource}, expected allowed={expected}, IAM returned {decisions}")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--profile", help="Also run AWS IAM SimulateCustomPolicy with this AWS profile.")
    args = parser.parse_args()
    matrix = list(cases())
    for mode, documents, actions, resource, context, expected in matrix:
        for action in actions:
            actual = local_decision(documents, action, resource, context)
            assert actual == expected, f"{mode} {action} on {resource}, expected allowed={expected}, got {actual}"
    total = sum(len(case[2]) for case in matrix)
    print(f"Offline AWS policy checks passed for {total} action/resource/context combinations.")
    if args.profile:
        env = simulation_env(args.profile)
        with TemporaryDirectory(prefix="paperplanes-policy-simulation-") as stage, ThreadPoolExecutor(5) as pool:
            jobs = [pool.submit(simulate, case, env, Path(stage), index)
                    for index, case in enumerate(matrix)]
            for job in jobs:
                job.result()
        print(f"AWS IAM simulation passed for {total} action/resource/context combinations.")


if __name__ == "__main__":
    main()
