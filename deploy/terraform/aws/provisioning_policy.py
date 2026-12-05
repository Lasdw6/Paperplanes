"""Render the deployment-scoped permissions for the customer-side Pilot runner."""
import re

TAG = "PaperplanesDeployment"
SESSION_CHANNELS = ["ssmmessages:" + action for action in (
    "CreateControlChannel", "CreateDataChannel", "OpenControlChannel", "OpenDataChannel",
)]


def workspace_key_prefix(state_key):
    return f"{state_key}.workspaces"


def policies(deployment):
    name, account, region = (deployment[key] for key in ("name", "account_id", "region"))
    state, endpoint = (deployment[key] for key in ("state", "endpoint"))
    public = endpoint["mode"] == "public"
    spot = deployment.get("purchase") == "spot"
    zone = endpoint.get("public_zone_id" if public else "private_zone_id")
    if not (isinstance(zone, str) and re.fullmatch(r"Z[A-Z0-9]+", zone)):
        raise ValueError("The scoped runner requires the DNS zone ID. Pre-create and associate the zone for private mode.")
    if not public and not deployment.get("existing_network"):
        raise ValueError("Use the VPC associated with the private zone as existing_network.")
    fields = (
        (name, r"[a-z][a-z0-9-]{1,21}[a-z0-9]"), (account, r"[0-9]{12}"),
        (region, r"[a-z0-9-]+"), (state["region"], r"[a-z0-9-]+"),
        (state["bucket"], r"[a-z0-9.-]+"), (state["key"], r"[A-Za-z0-9_./-]+"),
        (state["dynamodb_table"], r"[A-Za-z0-9_.-]+"),
        (endpoint["hostname"], r"[a-z0-9.-]+"), (deployment["ami_id"], r"ami-[a-f0-9]+"),
    )
    if not all(isinstance(value, str) and re.fullmatch(pattern, value) for value, pattern in fields):
        raise ValueError("The policy inputs must be literal AWS identifiers and a lowercase hostname.")
    partition = "aws-cn" if region.startswith("cn-") else "aws-us-gov" if region.startswith("us-gov-") else "aws"
    role = f"arn:{partition}:iam::{account}:role/{name}-runtime"
    boundary = f"arn:{partition}:iam::{account}:policy/{name}-runtime-boundary"
    if deployment.get("runtime_permissions_boundary_arn") != boundary:
        raise ValueError(f"Set runtime_permissions_boundary_arn to {boundary} before rendering.")
    profile = f"arn:{partition}:iam::{account}:instance-profile/{name}-runtime"
    ec2 = f"arn:{partition}:ec2:{region}:{account}"
    log_group = f"arn:{partition}:logs:{region}:{account}:log-group:/paperplanes/{name}/spot"
    ssm = f"arn:{partition}:ssm:{region}"
    bucket = f"arn:{partition}:s3:::{state['bucket']}"
    lock = f"{state['bucket']}/{state['key']}"
    table = f"arn:{partition}:dynamodb:{state['region']}:{account}:table/{state['dynamodb_table']}"
    zone_arn = f"arn:{partition}:route53:::hostedzone/{zone}"
    new_tags = {"StringEquals": {f"aws:RequestTag/{TAG}": name}}
    existing_tags = {"StringEquals": {f"aws:ResourceTag/{TAG}": name}}
    runner, public_endpoint, runtime = [], [], []

    def allow(policy, actions, resources, condition=None):
        statement = {"Effect": "Allow", "Action": actions, "Resource": resources}
        if condition:
            statement["Condition"] = condition
        policy.append(statement)

    allow(runtime, SESSION_CHANNELS, "*")
    allow(runtime, "ssm:UpdateInstanceInformation", f"{ec2}:instance/*",
          {"StringEquals": {f"ssm:resourceTag/{TAG}": name}})
    allow(runner, "s3:ListBucket", bucket, {
        "StringEquals": {"s3:prefix": [state["key"], workspace_key_prefix(state["key"]) + "/"]},
        "Null": {"s3:prefix": "false"},
    })
    allow(runner, "s3:GetBucketLocation", bucket)
    allow(runner, ["s3:GetObject", "s3:PutObject"], f"{bucket}/{state['key']}")
    if state.get("use_lockfile"):
        allow(runner, ["s3:GetObject", "s3:PutObject", "s3:DeleteObject"], f"{bucket}/{state['key']}.tflock")
    if state.get("kms_key_id"):
        key = state["kms_key_id"]
        prefix = f"arn:{partition}:kms:{state['region']}:{account}:key/"
        if not re.fullmatch(re.escape(prefix) + r"[0-9a-f-]+", key):
            raise ValueError("The state KMS key must be in the backend region and customer account.")
        objects = [f"{bucket}/{state['key']}"]
        if state.get("use_lockfile"):
            objects.append(f"{objects[0]}.tflock")
        dns_suffix = "amazonaws.com.cn" if partition == "aws-cn" else "amazonaws.com"
        allow(runner, ["kms:Encrypt", "kms:Decrypt", "kms:GenerateDataKey"], key, {
            "StringEquals": {"kms:ViaService": f"s3.{state['region']}.{dns_suffix}",
                             "kms:EncryptionContext:aws:s3:arn": objects},
        })
    allow(runner, "dynamodb:DescribeTable", table)
    allow(runner, ["dynamodb:GetItem", "dynamodb:PutItem", "dynamodb:DeleteItem"], table,
          {"ForAllValues:StringEquals": {"dynamodb:LeadingKeys": [lock, f"{lock}-md5"]},
           "Null": {"dynamodb:LeadingKeys": "false"}})
    allow(runner, ["route53:GetHostedZone", "route53:ListResourceRecordSets", "route53:ListTagsForResource"], zone_arn)
    allow(runner, ["route53:GetChange", "route53:ListHostedZones"], "*")
    for record_type, name_pattern in (("A", endpoint["hostname"]), ("CNAME", f"_*.{endpoint['hostname']}")):
        if record_type == "CNAME" and not public:
            continue
        allow(runner, "route53:ChangeResourceRecordSets", zone_arn, {
            "ForAllValues:StringLike": {"route53:ChangeResourceRecordSetsNormalizedRecordNames": [name_pattern]},
            "ForAllValues:StringEquals": {"route53:ChangeResourceRecordSetsRecordTypes": [record_type]},
        })
    allow(runner, "ssm:StartSession", f"{ec2}:instance/*",
          {"StringEquals": {f"ssm:resourceTag/{TAG}": name}})
    allow(runner, "ssm:StartSession", f"{ssm}::document/AWS-StartSSHSession")
    allow(runner, ["ssm:TerminateSession", "ssmmessages:OpenDataChannel"],
          f"{ssm}:{account}:session/${{aws:userid}}-*")
    allow(runner, "iam:PassRole", role, {"StringEquals": {"iam:PassedToService": "ec2.amazonaws.com"}})
    allow(runner, ["iam:CreateRole"], role, {"StringEquals": {**new_tags["StringEquals"], "iam:PermissionsBoundary": boundary}})
    allow(runner, ["iam:GetRole", "iam:DeleteRole", "iam:GetRolePolicy", "iam:ListRolePolicies",
                   "iam:ListAttachedRolePolicies", "iam:ListInstanceProfilesForRole",
                   "iam:PutRolePolicy", "iam:DeleteRolePolicy", "iam:TagRole"], role)
    allow(runner, ["iam:CreateInstanceProfile", "iam:GetInstanceProfile", "iam:DeleteInstanceProfile",
                   "iam:AddRoleToInstanceProfile", "iam:RemoveRoleFromInstanceProfile",
                   "iam:TagInstanceProfile"], profile)
    allow(runner, ["iam:ListRoles", "iam:ListInstanceProfiles", "tag:GetResources"], "*")
    allow(runner, ["ec2:Describe*"], "*", {"StringEquals": {"aws:RequestedRegion": region}})
    allow(runner, "ec2:RunInstances", [f"{ec2}:instance/*", f"{ec2}:volume/*"], new_tags)
    allow(runner, "ec2:RunInstances", [
        f"arn:{partition}:ec2:{region}::image/{deployment['ami_id']}", f"{ec2}:network-interface/*",
    ])
    allow(runner, "ec2:RunInstances", [f"{ec2}:security-group/*", f"{ec2}:key-pair/{name}-operator"], existing_tags)
    existing = deployment.get("existing_network")
    if existing:
        subnet = existing["host_subnet_id"]
        if not re.fullmatch(r"subnet-[a-f0-9]+", subnet):
            raise ValueError("Use a literal existing host subnet ID.")
        allow(runner, "ec2:RunInstances", f"{ec2}:subnet/{subnet}")
        vpc = existing["vpc_id"]
        if not re.fullmatch(r"vpc-[a-f0-9]+", vpc):
            raise ValueError("Use a literal existing VPC ID.")
        allow(runner, "ec2:CreateSecurityGroup", f"{ec2}:vpc/{vpc}")
    else:
        allow(runner, "ec2:RunInstances", f"{ec2}:subnet/*", existing_tags)
        allow(runner, ["ec2:CreateSubnet", "ec2:CreateSecurityGroup", "ec2:CreateRouteTable"],
              f"{ec2}:vpc/*", existing_tags)
        allow(runner, ["ec2:CreateVpc", "ec2:CreateSubnet", "ec2:CreateRouteTable",
                       "ec2:CreateInternetGateway", "ec2:CreateNatGateway", "ec2:AllocateAddress"],
              [f"{ec2}:{kind}/*" for kind in ("vpc", "subnet", "route-table", "internet-gateway", "natgateway", "elastic-ip")],
              new_tags)
        allow(runner, ["ec2:AttachInternetGateway", "ec2:DetachInternetGateway", "ec2:CreateNatGateway",
                       "ec2:AssociateRouteTable", "ec2:DisassociateRouteTable", "ec2:CreateRoute",
                       "ec2:DeleteRoute", "ec2:ReplaceRoute", "ec2:ModifyVpcAttribute",
                       "ec2:ModifySubnetAttribute", "ec2:DeleteSubnet", "ec2:DeleteVpc", "ec2:DeleteRouteTable",
                       "ec2:DeleteInternetGateway", "ec2:DeleteNatGateway", "ec2:ReleaseAddress"],
              [f"{ec2}:{kind}/*" for kind in ("vpc", "subnet", "route-table", "internet-gateway", "natgateway", "elastic-ip")],
              existing_tags)
    allow(runner, ["ec2:CreateSecurityGroup", "ec2:ImportKeyPair"],
          [f"{ec2}:security-group/*", f"{ec2}:key-pair/*"], new_tags)
    allow(runner, ["ec2:AuthorizeSecurityGroupIngress", "ec2:AuthorizeSecurityGroupEgress",
                   "ec2:RevokeSecurityGroupIngress", "ec2:RevokeSecurityGroupEgress",
                   "ec2:DeleteSecurityGroup", "ec2:DeleteKeyPair", "ec2:TerminateInstances",
                   "ec2:ModifyInstanceAttribute", "ec2:CancelSpotInstanceRequests"],
          [f"{ec2}:{kind}/*" for kind in ("security-group", "key-pair", "instance", "spot-instances-request")], existing_tags)
    # EC2 authorizes tagged rule creation against both the parent and the new rule.
    allow(runner, ["ec2:AuthorizeSecurityGroupIngress", "ec2:AuthorizeSecurityGroupEgress"],
          f"{ec2}:security-group-rule/*", new_tags)
    # Only add the deployment tag as part of creation. It cannot adopt existing resources.
    allow(runner, "ec2:CreateTags", f"{ec2}:*", {
        "StringEquals": {**new_tags["StringEquals"], "ec2:CreateAction": [
            "RunInstances", "CreateVpc", "CreateSubnet", "CreateRouteTable", "CreateInternetGateway",
            "CreateNatGateway", "AllocateAddress", "CreateSecurityGroup", "ImportKeyPair",
            "AuthorizeSecurityGroupIngress", "AuthorizeSecurityGroupEgress",
        ]},
    })
    if spot or deployment.get("contract_version") == 1:
        template = f"{ec2}:launch-template/*"
        allow(runner, "ec2:CreateLaunchTemplate", template, new_tags)
        allow(runner, ["ec2:RunInstances", "ec2:CreateLaunchTemplateVersion", "ec2:DeleteLaunchTemplate"],
              template, existing_tags)
        allow(runner, "ec2:CreateTags", template, {
            "StringEquals": {**new_tags["StringEquals"], "ec2:CreateAction": "CreateLaunchTemplate"},
        })
    if spot:
        allow(runner, "ec2:RunInstances", f"{ec2}:spot-instances-request/*", new_tags)
        allow(runtime, "logs:PutLogEvents", f"{log_group}:log-stream:interruptions")
        allow(runner, "logs:DescribeLogGroups", "*", {"StringEquals": {"aws:RequestedRegion": region}})
        allow(runner, ["logs:CreateLogGroup", "logs:TagResource", "logs:ListTagsForResource", "logs:PutRetentionPolicy",
                       "logs:DeleteRetentionPolicy", "logs:DeleteLogGroup", "logs:DescribeLogStreams"],
              [log_group, f"{log_group}:*"])
        allow(runner, ["logs:CreateLogStream", "logs:DeleteLogStream"], f"{log_group}:log-stream:interruptions")
    if public:
        elb = f"arn:{partition}:elasticloadbalancing:{region}:{account}"
        acm = endpoint.get("public_certificate_arn")
        acm_prefix = f"arn:{partition}:acm:{region}:{account}:certificate/"
        uuid = r"[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}"
        if not isinstance(acm, str) or not re.fullmatch(re.escape(acm_prefix) + uuid, acm):
            raise ValueError("The scoped public policy requires a pre-provisioned ACM certificate ARN in this AWS account and region.")
        alb, group, listener, rule = [
            f"{elb}:{kind}/{name}-data/*"
            for kind in ("loadbalancer/app", "targetgroup", "listener/app", "listener-rule/app")
        ]
        child_tags = {"StringEquals": {**new_tags["StringEquals"], **existing_tags["StringEquals"]}}
        allow(public_endpoint, "elasticloadbalancing:Describe*", "*",
              {"StringEquals": {"aws:RequestedRegion": region}})
        allow(public_endpoint, "acm:DescribeCertificate", acm)
        allow(public_endpoint, "elasticloadbalancing:CreateLoadBalancer", alb, new_tags)
        allow(public_endpoint, "elasticloadbalancing:CreateTargetGroup", group, new_tags)
        allow(public_endpoint, "elasticloadbalancing:CreateListener", alb, child_tags)
        allow(public_endpoint, "elasticloadbalancing:CreateRule", listener, child_tags)
        allow(public_endpoint, "elasticloadbalancing:AddTags", [alb, group, listener, rule], {
            "StringEquals": {**new_tags["StringEquals"], "elasticloadbalancing:CreateAction": [
                "CreateLoadBalancer", "CreateTargetGroup", "CreateListener", "CreateRule",
            ]},
        })
        allow(public_endpoint, [f"elasticloadbalancing:{action}" for action in (
            "DeleteLoadBalancer", "ModifyLoadBalancerAttributes", "SetSecurityGroups", "SetSubnets",
            "DeleteTargetGroup", "ModifyTargetGroupAttributes", "ModifyTargetGroup", "RegisterTargets",
            "DeregisterTargets", "DeleteListener", "ModifyListener", "DeleteRule", "ModifyRule",
        )], [alb, group, listener, rule], existing_tags)
    return {
        "provisioner": {"Version": "2012-10-17", "Statement": runner},
        "public_endpoint": {"Version": "2012-10-17", "Statement": public_endpoint},
        "runtime_boundary": {"Version": "2012-10-17", "Statement": runtime},
    }
