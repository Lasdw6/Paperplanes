"""Render the deployment-scoped permissions for the customer-side Pilot runner."""
import re

TAG = "PaperplanesDeployment"
ZONE_ID = r"Z[A-Z0-9]+"
VPC_ID = r"vpc-[a-f0-9]+"
CERTIFICATE_ID = r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}"
SESSION_CHANNELS = ["ssmmessages:" + action for action in (
    "CreateControlChannel", "CreateDataChannel", "OpenControlChannel", "OpenDataChannel",
)]


def workspace_key_prefix(state_key):
    return f"{state_key}.workspaces"


def managed_ids(resources, resource_type, pattern, most):
    if resource_type not in resources:
        return []
    ids = resources[resource_type]
    if (not isinstance(ids, list) or not 1 <= len(ids) <= most or len(set(map(str, ids))) != len(ids)
            or not all(isinstance(value, str) and re.fullmatch(pattern, value) for value in ids)):
        raise ValueError(f"The teardown receipt must identify {'exactly one' if most == 1 else f'at most {most}'} "
                         f"owned {resource_type}.")
    return ids


def managed_id(resources, resource_type, pattern):
    return next(iter(managed_ids(resources, resource_type, pattern, 1)), None)


def policies(deployment, *, managed_resources=None, phase=None):
    phase = phase or ("teardown" if managed_resources is not None else "provision")
    if phase not in ("provision", "teardown"):
        raise ValueError("Select provision or teardown for the policy phase.")
    if phase == "teardown" and managed_resources is None:
        raise ValueError("Teardown policies require an approved ownership receipt.")
    name, account, region = (deployment[key] for key in ("name", "account_id", "region"))
    state, endpoint = (deployment[key] for key in ("state", "endpoint"))
    public = endpoint["mode"] == "public"
    spot = deployment.get("purchase") == "spot"
    guided = deployment.get("contract_version") == 1
    existing = deployment.get("existing_network")
    zone = endpoint.get("public_zone_id" if public else "private_zone_id")
    managed_zone = guided and not public and zone is None
    extra = bool(deployment.get("extra_server"))
    # An extra server has its own address in front of the main one.
    hostnames = [endpoint["hostname"], *(["extra." + endpoint["hostname"]] if extra else [])]
    if not managed_zone and not (isinstance(zone, str) and re.fullmatch(ZONE_ID, zone)):
        raise ValueError("Supply the approved hosted zone ID.")
    if not public and not managed_zone and not existing:
        raise ValueError("Use the VPC associated with the private zone as existing_network.")
    if managed_zone:
        zone = managed_id(managed_resources, "aws_route53_zone", ZONE_ID) if managed_resources is not None else None
        if not zone and phase == "provision":
            zone = "*"
    fields = (
        (name, r"[a-z][a-z0-9-]{1,21}[a-z0-9]"), (account, r"[0-9]{12}"),
        (region, r"[a-z0-9-]+"), (state["region"], r"[a-z0-9-]+"),
        (state["bucket"], r"[a-z0-9.-]+"), (state["key"], r"[A-Za-z0-9_./-]+"),
        (state.get("dynamodb_table", "unused"), r"[A-Za-z0-9_.-]+"),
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
    table_name = state.get("dynamodb_table")
    if not table_name and not state.get("use_lockfile"):
        raise ValueError("State locking is required.")
    zone_arn = f"arn:{partition}:route53:::hostedzone/{zone}" if zone else None
    new_tags = {"StringEquals": {f"aws:RequestTag/{TAG}": name}}
    existing_tags = {"StringEquals": {f"aws:ResourceTag/{TAG}": name}}
    runner, public_endpoint, runtime = [], [], []
    backend = [] if guided else runner

    def allow(policy, actions, resources, condition=None):
        statement = {"Effect": "Allow", "Action": actions, "Resource": resources}
        if condition:
            statement["Condition"] = condition
        policy.append(statement)

    allow(runtime, SESSION_CHANNELS, "*")
    allow(runtime, "ssm:UpdateInstanceInformation", f"{ec2}:instance/*",
          {"StringEquals": {f"ssm:resourceTag/{TAG}": name}})
    allow(backend, "s3:ListBucket", bucket, {
        "StringEquals": {"s3:prefix": [state["key"], workspace_key_prefix(state["key"]) + "/"]},
        "Null": {"s3:prefix": "false"},
    })
    allow(backend, "s3:GetBucketLocation", bucket)
    allow(backend, ["s3:GetObject", "s3:PutObject"], f"{bucket}/{state['key']}")
    if state.get("use_lockfile"):
        allow(backend, ["s3:GetObject", "s3:PutObject", "s3:DeleteObject"], f"{bucket}/{state['key']}.tflock")
    if state.get("kms_key_id"):
        key = state["kms_key_id"]
        prefix = f"arn:{partition}:kms:{state['region']}:{account}:key/"
        if not re.fullmatch(re.escape(prefix) + r"[0-9a-f-]+", key):
            raise ValueError("The state KMS key must be in the backend region and customer account.")
        objects = [f"{bucket}/{state['key']}"]
        if state.get("use_lockfile"):
            objects.append(f"{objects[0]}.tflock")
        dns_suffix = "amazonaws.com.cn" if partition == "aws-cn" else "amazonaws.com"
        allow(backend, ["kms:Encrypt", "kms:Decrypt", "kms:GenerateDataKey"], key, {
            "StringEquals": {"kms:ViaService": f"s3.{state['region']}.{dns_suffix}",
                             "kms:EncryptionContext:aws:s3:arn": objects},
        })
    if table_name:
        table = f"arn:{partition}:dynamodb:{state['region']}:{account}:table/{table_name}"
        allow(backend, "dynamodb:DescribeTable", table)
        allow(backend, ["dynamodb:GetItem", "dynamodb:PutItem", "dynamodb:DeleteItem"], table,
              {"ForAllValues:StringEquals": {"dynamodb:LeadingKeys": [lock, f"{lock}-md5"]},
               "Null": {"dynamodb:LeadingKeys": "false"}})
    allow(runner, ["route53:GetChange", "route53:ListHostedZones"], "*")
    if zone_arn:
        allow(runner, ["route53:GetHostedZone", "route53:ListResourceRecordSets", "route53:ListTagsForResource"], zone_arn)
        if managed_zone:
            if phase == "provision":
                vpc_id = existing["vpc_id"] if existing else "vpc-*"
                if not existing and managed_resources is not None:
                    vpc_id = managed_id(managed_resources, "aws_vpc", VPC_ID)
                    if vpc_id is None:
                        raise ValueError("The ownership receipt must identify the managed VPC before scoping provisioning.")
                # CreateHostedZone exposes the VPC, while the new zone ID is assigned by AWS.
                allow(runner, "route53:CreateHostedZone", "*", {
                    "StringLike": {"route53:VPCs": f"VPCId={vpc_id},VPCRegion={region}"},
                })
                # Hosted zones support no tag IAM condition for this separate API.
                allow(runner, "route53:ChangeTagsForResource", zone_arn)
            else:
                allow(runner, "route53:DeleteHostedZone", zone_arn)
        records = [("A", hostnames)]
        if public:
            records.append(("CNAME", [f"_*.{endpoint['hostname']}"]))
        for record_type, name_patterns in records:
            condition = {
                "ForAllValues:StringLike": {"route53:ChangeResourceRecordSetsNormalizedRecordNames": name_patterns},
                "ForAllValues:StringEquals": {"route53:ChangeResourceRecordSetsRecordTypes": [record_type]},
            }
            if managed_zone:
                record_action = "CREATE" if phase == "provision" else "DELETE"
                condition["ForAllValues:StringEquals"]["route53:ChangeResourceRecordSetsActions"] = [record_action]
                condition["Null"] = {key: "false" for operator in condition.values() for key in operator}
            allow(runner, "route53:ChangeResourceRecordSets", zone_arn, condition)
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
    if existing:
        subnet = existing["host_subnet_id"]
        if not re.fullmatch(r"subnet-[a-f0-9]+", subnet):
            raise ValueError("Use a literal existing host subnet ID.")
        allow(runner, "ec2:RunInstances", f"{ec2}:subnet/{subnet}")
        vpc = existing["vpc_id"]
        if not re.fullmatch(VPC_ID, vpc):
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
    if extra:
        interface = f"{ec2}:network-interface/*"
        allow(runner, "ec2:CreateNetworkInterface", interface, new_tags)
        allow(runner, "ec2:CreateNetworkInterface", f"{ec2}:security-group/*", existing_tags)
        allow(runner, "ec2:CreateNetworkInterface",
              f"{ec2}:subnet/{existing['host_subnet_id']}" if existing else f"{ec2}:subnet/*",
              None if existing else existing_tags)
        allow(runner, ["ec2:DeleteNetworkInterface", "ec2:ModifyNetworkInterfaceAttribute"], interface, existing_tags)
        allow(runner, "ec2:CreateTags", interface, {
            "StringEquals": {**new_tags["StringEquals"], "ec2:CreateAction": "CreateNetworkInterface"},
        })
    if spot or guided:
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
        acm_pattern = re.escape(acm_prefix) + CERTIFICATE_ID
        if guided and endpoint.get("certificate_mode") == "acm-dns":
            if acm is not None:
                raise ValueError("Managed ACM mode takes its certificate ARN from Terraform.")
            certificates = [] if managed_resources is None else managed_ids(
                managed_resources, "aws_acm_certificate", acm_pattern, len(hostnames))
            if phase == "provision" and len(certificates) < len(hostnames):
                owner = deployment.get("owner")
                if not isinstance(owner, str) or not re.fullmatch(r"[a-zA-Z0-9._-]{1,64}", owner):
                    raise ValueError("Supply the approved deployment owner for the managed certificate.")
                tags = {**new_tags["StringEquals"], "aws:RequestTag/Name": name, "aws:RequestTag/ppr.owner": owner}
                tag_keys = [TAG, "Name", "ppr.owner", "PaperplanesTestExpiresAt"]
                allow(public_endpoint, "acm:RequestCertificate", "*", {
                    "StringEquals": {**tags, "aws:RequestedRegion": region, "acm:ValidationMethod": "DNS"},
                    "StringEqualsIfExists": {"acm:Export": "DISABLED"},
                    "ForAllValues:StringEquals": {"acm:DomainNames": hostnames, "aws:TagKeys": tag_keys},
                    "Null": {"acm:DomainNames": "false", "acm:CertificateAuthority": "true"},
                })
                # ACM uses this dependent action to tag a certificate whose
                # ARN is assigned by AWS. A tag never grants delete authority.
                allow(public_endpoint, "acm:AddTagsToCertificate", acm_prefix + "*", {
                    "StringEquals": tags, "ForAllValues:StringEquals": {"aws:TagKeys": tag_keys},
                })
                allow(public_endpoint, ["acm:DescribeCertificate", "acm:ListTagsForCertificate"],
                      acm_prefix + "*", existing_tags)
            if certificates:
                owned = certificates if extra else certificates[0]
                allow(public_endpoint, ["acm:DescribeCertificate", "acm:ListTagsForCertificate"], owned)
                if phase == "teardown":
                    allow(public_endpoint, "acm:DeleteCertificate", owned, existing_tags)
        else:
            if not isinstance(acm, str) or not re.fullmatch(acm_pattern, acm):
                raise ValueError("Supply the approved ACM certificate ARN in this AWS account and region.")
            allow(public_endpoint, "acm:DescribeCertificate", acm)
        alb, group, listener, rule = [
            f"{elb}:{kind}/{name}-data/*"
            for kind in ("loadbalancer/app", "targetgroup", "listener/app", "listener-rule/app")
        ]
        groups = [group, *([f"{elb}:targetgroup/{name}-extra/*"] if extra else [])]
        child_tags = {"StringEquals": {**new_tags["StringEquals"], **existing_tags["StringEquals"]}}
        allow(public_endpoint, "elasticloadbalancing:Describe*", "*",
              {"StringEquals": {"aws:RequestedRegion": region}})
        allow(public_endpoint, "elasticloadbalancing:CreateLoadBalancer", alb, new_tags)
        allow(public_endpoint, "elasticloadbalancing:CreateTargetGroup", groups if extra else group, new_tags)
        allow(public_endpoint, "elasticloadbalancing:CreateListener", alb, child_tags)
        allow(public_endpoint, "elasticloadbalancing:CreateRule", listener, child_tags)
        allow(public_endpoint, "elasticloadbalancing:AddTags", [alb, *groups, listener, rule], {
            "StringEquals": {**new_tags["StringEquals"], "elasticloadbalancing:CreateAction": [
                "CreateLoadBalancer", "CreateTargetGroup", "CreateListener", "CreateRule",
            ]},
        })
        allow(public_endpoint, [f"elasticloadbalancing:{action}" for action in (
            "DeleteLoadBalancer", "ModifyLoadBalancerAttributes", "SetSecurityGroups", "SetSubnets",
            "DeleteTargetGroup", "ModifyTargetGroupAttributes", "ModifyTargetGroup", "RegisterTargets",
            "DeregisterTargets", "DeleteListener", "ModifyListener", "DeleteRule", "ModifyRule",
            *(("AddListenerCertificates", "RemoveListenerCertificates") if extra else ()),
        )], [alb, *groups, listener, rule], existing_tags)
    rendered = {
        "provisioner": {"Version": "2012-10-17", "Statement": runner},
        "public_endpoint": {"Version": "2012-10-17", "Statement": public_endpoint},
        "runtime_boundary": {"Version": "2012-10-17", "Statement": runtime},
    }
    if guided:
        rendered["backend"] = {"Version": "2012-10-17", "Statement": backend}
    return rendered
