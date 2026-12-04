#!/usr/bin/env python3
"""Check the pinned Terraform provider's required AWS permissions without applying."""
import argparse
from concurrent.futures import ThreadPoolExecutor
from fnmatch import fnmatchcase
import json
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
    boundary = f"{iam}:policy/{name}-runtime-boundary"
    deployment.update(state=state, runtime_permissions_boundary_arn=boundary)
    dns = deployment["endpoint"]
    log_group = f"arn:aws:logs:{region}:{account}:log-group:/paperplanes/{name}/spot"
    existing = deployment.get("existing_network", {})
    return {
        "name": name, "region": region, "ec2": ec2, "iam": iam, "boundary": boundary,
        "role": f"{iam}:role/{name}-runtime", "profile": f"{iam}:instance-profile/{name}-runtime",
        "bucket": f"arn:aws:s3:::{state['bucket']}", "key": state["key"],
        "workspace": workspace_key_prefix(state["key"]),
        "lock": f"{state['bucket']}/{state['key']}",
        "table": f"arn:aws:dynamodb:{region}:{account}:table/{state['dynamodb_table']}",
        "hostname": dns["hostname"],
        "zone": f"arn:aws:route53:::hostedzone/{dns.get('public_zone_id') or dns['private_zone_id']}",
        "image": f"arn:aws:ec2:{region}::image/{deployment['ami_id']}",
        "vpc": f"{ec2}:vpc/{existing.get('vpc_id', 'vpc-0123456789abcdef0')}",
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
        "cert": f"arn:aws:acm:{region}:{account}:certificate/00000000-0000-0000-0000-000000000001",
        "alb": f"{elb}:loadbalancer/app/{name}-data/0123456789abcdef",
        "target_group": f"{elb}:targetgroup/{name}-data/0123456789abcdef",
        "listener": f"{elb}:listener/app/{name}-data/0123456789abcdef/0123456789abcdef",
        "listener_rule": f"{elb}:listener-rule/app/{name}-data/0123456789abcdef/0123456789abcdef/0123456789abcdef",
    }


def array(value):
    return value if isinstance(value, list) else [value]


def cases():
    fixture = json.loads((HERE / "required-actions.json").read_text())
    for scenario, deployment in fixture["scenarios"].items():
        values = scenario_values(deployment)
        mode = deployment["endpoint"]["mode"]
        network = "existing" if deployment.get("existing_network") else "new"
        rendered = policies(deployment)
        for case in fixture["cases"]:
            if "modes" in case and mode not in case["modes"]:
                continue
            if case.get("network", network) != network or case.get("purchase", deployment["purchase"]) != deployment["purchase"]:
                continue
            documents = [rendered["runtime_boundary"]] if case.get("role") == "runtime" else [
                policy for kind, policy in rendered.items()
                if kind != "runtime_boundary" and policy["Statement"]
            ]
            context = {"aws:RequestedRegion": [values["region"]]}
            for kind in ("request", "resource"):
                if case.get("tags") in (kind, "both"):
                    context[f"aws:{kind.title()}Tag/{TAG}"] = [values["name"]]
            context.update({key: [part.format_map(values) for part in array(value)]
                            for key, value in case.get("context", {}).items()})
            yield scenario, documents, case["actions"], case["resource"].format_map(values), context, case.get("allowed", True)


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


def simulate(case, profile, directory, index):
    mode, documents, actions, resource, context, expected = case
    request = {
        "PolicyInputList": [json.dumps(document, separators=(",", ":")) for document in documents],
        "ActionNames": actions,
        "ResourceArns": [resource],
        "ContextEntries": [
            {"ContextKeyName": key, "ContextKeyValues": values,
             "ContextKeyType": "stringList" if key == "dynamodb:LeadingKeys" or key.startswith("route53:") else "string"}
            for key, values in context.items()
        ],
    }
    path = directory / f"{index}.json"
    path.write_text(json.dumps(request), encoding="utf-8")
    output = subprocess.check_output([
        "aws", "--profile", profile, "--no-cli-pager", "--output", "json",
        "iam", "simulate-custom-policy", "--cli-input-json", f"file://{path}",
    ], encoding="utf-8")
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
        with TemporaryDirectory(prefix="paperplanes-policy-simulation-") as stage, ThreadPoolExecutor(5) as pool:
            jobs = [pool.submit(simulate, case, args.profile, Path(stage), index)
                    for index, case in enumerate(matrix)]
            for job in jobs:
                job.result()
        print(f"AWS IAM simulation passed for {total} action/resource/context combinations.")


if __name__ == "__main__":
    main()
