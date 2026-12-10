#!/usr/bin/env python3
"""Provision and audit the isolated, tagged node-loss fixture from the operator's machine."""

import argparse
import hashlib
import ipaddress
import json
from pathlib import Path
import secrets
import shutil
import subprocess
import time
from urllib.request import urlopen

import boto3
import botocore.session
from botocore.credentials import CredentialProvider, RefreshableCredentials
from botocore.exceptions import ClientError


PROFILE = "baselayer"
ACCOUNT = "848125593986"
REGION = "us-east-2"
INSTANCE_TYPE = "m5zn.metal"
AZ = "us-east-2b"
AMI_PARAMETER = "/aws/service/canonical/ubuntu/server/24.04/stable/current/amd64/hvm/ebs-gp3/ami-id"
TAG = "PaperplanesNodeLoss"
BOOTSTRAP = Path(__file__).with_name("bootstrap.sh")


def login_credentials():
    # Use AWS CLI's login provider. Credentials stay in memory on the operator's
    # machine. Hosts use their scoped instance role.
    result = subprocess.run(
        ["aws", "configure", "export-credentials", "--profile", PROFILE],
        capture_output=True, text=True,
    )
    if result.returncode:
        raise RuntimeError(result.stderr.strip() or "AWS CLI credential export failed")
    creds = json.loads(result.stdout)
    return {"access_key": creds["AccessKeyId"], "secret_key": creds["SecretAccessKey"],
            "token": creds["SessionToken"], "expiry_time": creds["Expiration"]}


class AwsCliLogin(CredentialProvider):
    METHOD = "benchmark-aws-cli-login"

    def load(self):
        return RefreshableCredentials.create_from_metadata(
            login_credentials(), refresh_using=login_credentials, method=self.METHOD,
            advisory_timeout=180, mandatory_timeout=30,
        )


def session():
    inner = botocore.session.get_session()
    inner.get_component("credential_provider").insert_before("env", AwsCliLogin())
    return boto3.Session(botocore_session=inner, region_name=REGION)


def dump(path, data):
    temp = path.with_suffix(".tmp")
    temp.write_text(json.dumps(data, indent=2, default=str) + "\n", encoding="utf-8")
    temp.replace(path)


class Fixture:
    def __init__(self, work):
        self.work = work
        self.state_path = work / "fixture.json"
        self.state = json.loads(self.state_path.read_text(encoding="utf-8"))
        self.name = self.state["name"]
        self.bucket = self.state["bucket"]
        clients = session()
        if clients.client("sts").get_caller_identity()["Account"] != ACCOUNT:
            raise RuntimeError("AWS account does not match the benchmark fixture")
        self.ec2 = clients.client("ec2")
        self.s3 = clients.client("s3")
        self.iam = clients.client("iam")
        self.ssm = clients.client("ssm")
        self.tags = [{"Key": TAG, "Value": self.name}, {"Key": "Name", "Value": self.name}]

    def remember(self, key, value):
        self.state[key] = value
        dump(self.state_path, self.state)
        if key != "tokens":
            print(f"{key} {value}", flush=True)
        return value

    def specs(self, *types):
        return [{"ResourceType": kind, "Tags": self.tags} for kind in types]

    def provision(self):
        self.s3.create_bucket(Bucket=self.bucket, CreateBucketConfiguration={"LocationConstraint": REGION})
        self.s3.put_bucket_tagging(Bucket=self.bucket, Tagging={"TagSet": self.tags})
        self.s3.put_public_access_block(Bucket=self.bucket, PublicAccessBlockConfiguration={
            "BlockPublicAcls": True, "IgnorePublicAcls": True,
            "BlockPublicPolicy": True, "RestrictPublicBuckets": True,
        })
        self.s3.put_bucket_encryption(Bucket=self.bucket, ServerSideEncryptionConfiguration={
            "Rules": [{"ApplyServerSideEncryptionByDefault": {"SSEAlgorithm": "AES256"}}],
        })
        self.iam.create_role(RoleName=self.name, Tags=self.tags, AssumeRolePolicyDocument=json.dumps({
            "Version": "2012-10-17", "Statement": [
                {"Effect": "Allow", "Principal": {"Service": "ec2.amazonaws.com"}, "Action": "sts:AssumeRole"},
            ],
        }))
        self.iam.put_role_policy(RoleName=self.name, PolicyName="fixture-bucket", PolicyDocument=json.dumps({
            "Version": "2012-10-17", "Statement": [
                {"Effect": "Allow", "Action": "s3:ListBucket", "Resource": f"arn:aws:s3:::{self.bucket}"},
                {"Effect": "Allow", "Action": ["s3:GetObject", "s3:PutObject"],
                 "Resource": f"arn:aws:s3:::{self.bucket}/*"},
            ],
        }))
        self.iam.create_instance_profile(InstanceProfileName=self.name, Tags=self.tags)
        self.iam.add_role_to_instance_profile(InstanceProfileName=self.name, RoleName=self.name)
        subprocess.run(["ssh-keygen", "-q", "-t", "ed25519", "-N", "", "-f", str(self.work / "ssh")], check=True)
        self.ec2.import_key_pair(KeyName=self.name, PublicKeyMaterial=(self.work / "ssh.pub").read_bytes(),
                                 TagSpecifications=self.specs("key-pair"))

        vpc = self.remember("vpc", self.ec2.create_vpc(
            CidrBlock="10.203.17.0/24", TagSpecifications=self.specs("vpc"),
        )["Vpc"]["VpcId"])
        # EC2 creates a main route table, default SG and default network ACL with the VPC.
        for operation, collection, identifier in (
            (self.ec2.describe_route_tables, "RouteTables", "RouteTableId"),
            (self.ec2.describe_security_groups, "SecurityGroups", "GroupId"),
            (self.ec2.describe_network_acls, "NetworkAcls", "NetworkAclId"),
        ):
            items = operation(Filters=[{"Name": "vpc-id", "Values": [vpc]}])[collection]
            self.ec2.create_tags(Resources=[item[identifier] for item in items], Tags=self.tags)
            if collection == "SecurityGroups":
                for group in items:
                    self.tag_group_rules(group["GroupId"])
        subnet = self.remember("subnet", self.ec2.create_subnet(
            VpcId=vpc, CidrBlock="10.203.17.0/26", AvailabilityZone=AZ,
            TagSpecifications=self.specs("subnet"),
        )["Subnet"]["SubnetId"])
        gateway = self.remember("gateway", self.ec2.create_internet_gateway(
            TagSpecifications=self.specs("internet-gateway"),
        )["InternetGateway"]["InternetGatewayId"])
        self.ec2.attach_internet_gateway(InternetGatewayId=gateway, VpcId=vpc)
        table = self.ec2.describe_route_tables(Filters=[{"Name": "vpc-id", "Values": [vpc]}])["RouteTables"][0]
        self.ec2.create_route(RouteTableId=table["RouteTableId"], DestinationCidrBlock="0.0.0.0/0", GatewayId=gateway)
        group = self.remember("group", self.ec2.create_security_group(
            GroupName=self.name, Description="SSH from the node-loss benchmark operator", VpcId=vpc,
            TagSpecifications=self.specs("security-group"),
        )["GroupId"])
        with urlopen("https://checkip.amazonaws.com/", timeout=10) as response:
            ip = ipaddress.IPv4Address(response.read().decode().strip())
        ingress = self.ec2.authorize_security_group_ingress(GroupId=group, IpPermissions=[{
            "IpProtocol": "tcp", "FromPort": 22, "ToPort": 22, "IpRanges": [{"CidrIp": f"{ip}/32"}],
        }], TagSpecifications=self.specs("security-group-rule"))
        self.tag_group_rules(group)
        assert ingress["Return"]
        self.remember("ami", self.ssm.get_parameter(Name=AMI_PARAMETER)["Parameter"]["Value"])
        self.remember("tokens", [secrets.token_urlsafe(48) for _ in range(2)])
        self.launch()

    def tag_group_rules(self, group):
        rules = self.ec2.describe_security_group_rules(Filters=[{"Name": "group-id", "Values": [group]}])
        self.ec2.create_tags(Resources=[rule["SecurityGroupRuleId"] for rule in rules["SecurityGroupRules"]],
                             Tags=self.tags)

    def launch(self, spot_fallback=False):
        ami, subnet, group = (self.state[key] for key in ("ami", "subnet", "group"))
        root = self.ec2.describe_images(ImageIds=[ami])["Images"][0]["RootDeviceName"]
        profile = self.iam.get_instance_profile(InstanceProfileName=self.name)["InstanceProfile"]
        prior_sources = len(self.state.get("retired_sources", []))
        lane = self.state.get("lane")
        hosts = list(zip(("source", "replacement"), self.state["tokens"]))
        if lane:
            hosts.reverse()
        for role, token in hosts:
            if role in self.state:
                continue
            mode = "yes" if role == "source" and prior_sources == 0 and not lane else "no"
            token_hash = hashlib.sha256(token.encode()).hexdigest()
            body = BOOTSTRAP.read_text(encoding="utf-8").replace(
                "bucket=$1\nproducer=$2\ntoken_hash=$3",
                f"bucket={self.bucket}\nproducer={mode}\ntoken_hash={token_hash}",
            )
            sent = time.time()
            tags = self.specs("instance", "volume", "network-interface")
            for spec in tags:
                spec["Tags"] = [*self.tags, {"Key": "BenchmarkHost", "Value": role},
                                {"Key": "BenchmarkGeneration", "Value": str(prior_sources + 1)}]
                if lane:
                    spec["Tags"].append({"Key": "BenchmarkLane", "Value": lane})
            client_token = f"{self.name}-{role}"
            if lane:
                client_token += f"-{lane}"
            if prior_sources:
                client_token += f"-{prior_sources + 1}"
            parameters = dict(
                ImageId=ami, InstanceType=INSTANCE_TYPE, KeyName=self.name,
                MinCount=1, MaxCount=1, ClientToken=client_token,
                IamInstanceProfile={"Arn": profile["Arn"]}, MetadataOptions={"HttpTokens": "required"},
                NetworkInterfaces=[{"DeviceIndex": 0, "SubnetId": subnet, "Groups": [group],
                                    "AssociatePublicIpAddress": True, "DeleteOnTermination": True}],
                BlockDeviceMappings=[
                    {"DeviceName": root, "Ebs": {"VolumeType": "gp3", "VolumeSize": 80,
                                                 "Encrypted": True, "DeleteOnTermination": True}},
                    {"DeviceName": "/dev/sdf", "Ebs": {"VolumeType": "gp3", "VolumeSize": 200,
                                                       "Iops": 6000, "Throughput": 500,
                                                       "Encrypted": True, "DeleteOnTermination": True}},
                ],
                TagSpecifications=tags, UserData=body,
            )
            for attempt in range(72):
                try:
                    instance = self.ec2.run_instances(**parameters)["Instances"][0]
                    break
                except ClientError as error:
                    detail = error.response["Error"]
                    if (role == "source" and spot_fallback and "InstanceMarketOptions" not in parameters
                            and detail["Code"] in ("VcpuLimitExceeded", "InsufficientInstanceCapacity")):
                        parameters["ClientToken"] += "-spot"
                        parameters["InstanceMarketOptions"] = {
                            "MarketType": "spot", "SpotOptions": {
                                "SpotInstanceType": "one-time", "InstanceInterruptionBehavior": "terminate",
                            },
                        }
                        parameters["TagSpecifications"] = [
                            *tags, {"ResourceType": "spot-instances-request", "Tags": self.tags},
                        ]
                        print("On-Demand capacity unavailable; trying a one-time Spot source", flush=True)
                        continue
                    retryable = detail["Code"] in ("VcpuLimitExceeded", "InsufficientInstanceCapacity",
                                                    "MaxSpotInstanceCountExceeded", "SpotMaxPriceTooLow") or (
                        detail["Code"] == "InvalidParameterValue" and "Instance Profile" in detail["Message"]
                    )
                    if attempt == 71 or not retryable:
                        raise
                    time.sleep(10)
            self.remember(role, {"id": instance["InstanceId"], "requested_unix": sent,
                                 "purchase_option": instance.get("InstanceLifecycle", "on-demand"),
                                 "spot_request": instance.get("SpotInstanceRequestId")})

    def rotate_source(self, spot_fallback=False):
        previous = None
        if "source" in self.state:
            source = self.state["source"]
            result = self.ec2.describe_instances(InstanceIds=[source["id"]])
            instance = result["Reservations"][0]["Instances"][0]
            if instance["State"]["Name"] not in ("stopping", "stopped", "shutting-down", "terminated"):
                raise RuntimeError("the previous source must be offline before allocating its successor")
            previous = {**self.state, "retired_sources": list(self.state.get("retired_sources", []))}
            self.state.setdefault("retired_sources", []).append(self.state.pop("source"))
            dump(self.state_path, self.state)
        try:
            self.launch(spot_fallback)
        except Exception:
            if previous is not None and "source" not in self.state:
                self.state = previous
                dump(self.state_path, self.state)
            raise

    def launch_parallel_lane(self):
        work = self.work / "rep3"
        work.mkdir(mode=0o700, exist_ok=True)
        state_path = work / "fixture.json"
        if not state_path.exists():
            state = {key: self.state[key] for key in ("name", "bucket", "ami", "subnet", "group", "vpc")}
            state.update(lane="rep3", tokens=[secrets.token_urlsafe(48) for _ in range(2)])
            for name in ("ssh", "ssh.pub"):
                shutil.copy2(self.work / name, work / name)
            dump(state_path, state)
        Fixture(work).launch(spot_fallback=True)

    def ec2_resources(self, method, key, *extra):
        filters = [{"Name": f"tag:{TAG}", "Values": [self.name]}, *extra]
        paginator = self.ec2.get_paginator(method) if self.ec2.can_paginate(method) else None
        pages = paginator.paginate(Filters=filters) if paginator else [getattr(self.ec2, method)(Filters=filters)]
        return [item for page in pages for item in page[key]]

    def instances(self):
        return [
            instance for reservation in self.ec2_resources(
                "describe_instances", "Reservations",
                {"Name": "instance-state-name", "Values": ["pending", "running", "stopping", "stopped", "shutting-down"]},
            ) for instance in reservation["Instances"]
        ]

    def spot_requests(self):
        return self.ec2_resources("describe_spot_instance_requests", "SpotInstanceRequests",
                                  {"Name": "state", "Values": ["open", "active", "disabled"]})

    def delete(self):
        def remove_ec2(operation, **kwargs):
            for attempt in range(30):
                try:
                    operation(**kwargs)
                    return
                except ClientError as error:
                    code = error.response["Error"]["Code"]
                    if code.endswith(".NotFound"):
                        return
                    if attempt == 29 or code not in ("DependencyViolation", "VolumeInUse"):
                        raise
                    time.sleep(3)

        requests = [request["SpotInstanceRequestId"] for request in self.spot_requests()]
        if requests:
            self.ec2.cancel_spot_instance_requests(SpotInstanceRequestIds=requests)
        ids = [instance["InstanceId"] for instance in self.instances()]
        if ids:
            self.ec2.terminate_instances(InstanceIds=ids, SkipOsShutdown=True)
            self.ec2.get_waiter("instance_terminated").wait(InstanceIds=ids, WaiterConfig={"Delay": 5, "MaxAttempts": 180})
        for volume in self.ec2_resources("describe_volumes", "Volumes"):
            remove_ec2(self.ec2.delete_volume, VolumeId=volume["VolumeId"])
        for key in self.ec2_resources("describe_key_pairs", "KeyPairs"):
            self.ec2.delete_key_pair(KeyPairId=key["KeyPairId"])
        for group in self.ec2_resources("describe_security_groups", "SecurityGroups"):
            if group["GroupName"] != "default":
                remove_ec2(self.ec2.delete_security_group, GroupId=group["GroupId"])
        for subnet in self.ec2_resources("describe_subnets", "Subnets"):
            remove_ec2(self.ec2.delete_subnet, SubnetId=subnet["SubnetId"])
        for gateway in self.ec2_resources("describe_internet_gateways", "InternetGateways"):
            for attachment in gateway["Attachments"]:
                self.ec2.detach_internet_gateway(InternetGatewayId=gateway["InternetGatewayId"], VpcId=attachment["VpcId"])
            self.ec2.delete_internet_gateway(InternetGatewayId=gateway["InternetGatewayId"])
        for vpc in self.ec2_resources("describe_vpcs", "Vpcs"):
            remove_ec2(self.ec2.delete_vpc, VpcId=vpc["VpcId"])

        def remove_if_exists(action, **kwargs):
            try:
                action(**kwargs)
            except ClientError as error:
                if error.response["Error"]["Code"] != "NoSuchEntity":
                    raise

        remove_if_exists(self.iam.remove_role_from_instance_profile, InstanceProfileName=self.name, RoleName=self.name)
        remove_if_exists(self.iam.delete_instance_profile, InstanceProfileName=self.name)
        remove_if_exists(self.iam.delete_role_policy, RoleName=self.name, PolicyName="fixture-bucket")
        remove_if_exists(self.iam.delete_role, RoleName=self.name)
        if self.bucket in self.bucket_names():
            for page in self.s3.get_paginator("list_multipart_uploads").paginate(Bucket=self.bucket):
                for upload in page.get("Uploads", []):
                    self.s3.abort_multipart_upload(Bucket=self.bucket, Key=upload["Key"], UploadId=upload["UploadId"])
            while True:
                page = self.s3.list_objects_v2(Bucket=self.bucket)
                keys = [{"Key": item["Key"]} for item in page.get("Contents", [])]
                if not keys:
                    break
                result = self.s3.delete_objects(Bucket=self.bucket, Delete={"Objects": keys, "Quiet": True})
                if result.get("Errors"):
                    raise RuntimeError(f"S3 object deletion failed: {result['Errors']}")
            self.s3.delete_bucket(Bucket=self.bucket)

    def bucket_names(self):
        return {bucket["Name"] for page in self.s3.get_paginator("list_buckets").paginate()
                for bucket in page["Buckets"]}

    def audit(self):
        checks = {}
        checks["ec2:DescribeInstances excluding terminated"] = [item["InstanceId"] for item in self.instances()]
        checks["ec2:DescribeSpotInstanceRequests open, active or disabled"] = [
            item["SpotInstanceRequestId"] for item in self.spot_requests()
        ]
        for method, api, collection, identifier in (
            ("describe_volumes", "DescribeVolumes", "Volumes", "VolumeId"),
            ("describe_security_groups", "DescribeSecurityGroups", "SecurityGroups", "GroupId"),
            ("describe_security_group_rules", "DescribeSecurityGroupRules", "SecurityGroupRules", "SecurityGroupRuleId"),
            ("describe_key_pairs", "DescribeKeyPairs", "KeyPairs", "KeyPairId"),
            ("describe_network_interfaces", "DescribeNetworkInterfaces", "NetworkInterfaces", "NetworkInterfaceId"),
            ("describe_subnets", "DescribeSubnets", "Subnets", "SubnetId"),
            ("describe_route_tables", "DescribeRouteTables", "RouteTables", "RouteTableId"),
            ("describe_network_acls", "DescribeNetworkAcls", "NetworkAcls", "NetworkAclId"),
            ("describe_internet_gateways", "DescribeInternetGateways", "InternetGateways", "InternetGatewayId"),
            ("describe_vpcs", "DescribeVpcs", "Vpcs", "VpcId"),
        ):
            checks[f"ec2:{api}"] = [item[identifier] for item in self.ec2_resources(method, collection)]
        checks["s3:ListBuckets"] = [self.bucket] if self.bucket in self.bucket_names() else []
        for api, method, key in (
            ("GetRole", self.iam.get_role, "RoleName"),
            ("GetInstanceProfile", self.iam.get_instance_profile, "InstanceProfileName"),
        ):
            try:
                method(**{key: self.name})
            except ClientError as error:
                if error.response["Error"]["Code"] != "NoSuchEntity":
                    raise
                checks[f"iam:{api}"] = []
            else:
                checks[f"iam:{api}"] = [self.name]
        report = {"region": REGION, "account": ACCOUNT, "tag": {TAG: self.name},
                  "bucket_name_queried": self.bucket, "queried_at_unix": time.time(),
                  "remaining": checks, "all_zero": not any(checks.values())}
        dump(self.work / "aws-cleanup-audit.json", report)
        if not report["all_zero"]:
            raise RuntimeError("benchmark resources remain")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("action", choices=("provision", "launch", "rotate-source", "launch-parallel", "delete", "audit"))
    parser.add_argument("work", type=Path, help="Private operator work directory outside the repository")
    args = parser.parse_args()
    if args.action == "provision":
        args.work.mkdir(mode=0o700)
        name = f"pp-node-loss-{secrets.token_hex(5)}"
        dump(args.work / "fixture.json", {"name": name, "bucket": f"{name}-{REGION}"})
        print(f"fixture {name}", flush=True)
    fixture = Fixture(args.work)
    if args.action == "provision":
        fixture.provision()
    elif args.action == "launch":
        fixture.launch()
    elif args.action == "rotate-source":
        fixture.rotate_source()
    elif args.action == "launch-parallel":
        fixture.launch_parallel_lane()
    elif args.action == "delete":
        fixture.delete()
        fixture.audit()
    else:
        fixture.audit()


if __name__ == "__main__":
    main()
