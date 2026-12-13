#!/usr/bin/env python3
"""Run one Spot c5.metal fixture through SSM and retire it on exit."""
import argparse
import base64
import concurrent.futures
import datetime
import gzip
import hashlib
import io
import json
import os
from pathlib import Path
import signal
import subprocess
import tarfile
import time
import uuid

HERE = Path(__file__).resolve().parent
RAW = HERE.parent / "raw"
HOST = "/srv/upgrade-167-r3"
RUN = "upgrade-167-r3"
ROLE = f"pp-test-{RUN}-ssm"
PROFILE = "pprplanes"
REGION = "us-east-2"
AMI = "ami-064e9f551eeaee19a"
TAG = f"Name=tag:Run,Values={RUN}"
TAGS = [{"Key": key, "Value": value} for key, value in
        (("Run", RUN), ("Purpose", "pp-test"), ("Owner", "claude"))]
POLICY = "arn:aws:iam::aws:policy/AmazonSSMManagedInstanceCore"
ACTIVE = "Name=instance-state-name,Values=pending,running,stopping,stopped,shutting-down"
ENV = {key: value for key, value in os.environ.items() if key not in
       {"AWS_ACCESS_KEY_ID", "AWS_SECRET_ACCESS_KEY", "AWS_SESSION_TOKEN", "AWS_SECURITY_TOKEN"}}


def timestamp():
    return datetime.datetime.now(datetime.timezone.utc).isoformat(timespec="seconds")


def aws(*args):
    command = ["aws", *args, "--profile", PROFILE, "--region", REGION, "--output", "json",
               "--no-cli-pager", "--cli-connect-timeout", "8", "--cli-read-timeout", "15"]
    result = subprocess.run(command, env=ENV, capture_output=True, encoding="utf-8", timeout=38)
    if result.returncode:
        raise RuntimeError(f"{' '.join(args[:2])}: {result.stderr.strip()}")
    return json.loads(result.stdout) if result.stdout.strip() else None


def dump(name, value):
    (RAW / name).write_text(json.dumps(value, indent=2) + "\n", encoding="utf-8")


def resources(parallel=True):
    queries = {
        "instances": ("describe-instances", "Reservations[].Instances[].{id:InstanceId,state:State.Name}", [ACTIVE]),
        "volumes": ("describe-volumes", "Volumes[].VolumeId", []),
        "security_groups": ("describe-security-groups", "SecurityGroups[].GroupId", []),
        "keypairs": ("describe-key-pairs", "KeyPairs[].KeyPairId", []),
        "enis": ("describe-network-interfaces", "NetworkInterfaces[].NetworkInterfaceId", []),
        "spot_requests": ("describe-spot-instance-requests", "SpotInstanceRequests[].SpotInstanceRequestId",
                          ["Name=state,Values=open,active"]),
    }
    if not parallel:
        return {name: aws("ec2", action, "--filters", TAG, *filters, "--query", query)
                for name, (action, query, filters) in queries.items()}
    with concurrent.futures.ThreadPoolExecutor(max_workers=len(queries)) as pool:
        remaining = {name: pool.submit(aws, "ec2", action, "--filters", TAG, *filters, "--query", query)
                     for name, (action, query, filters) in queries.items()}
        return {name: future.result() for name, future in remaining.items()}


def send(instance, command, seconds=60):
    params = json.dumps({"commands": [command], "executionTimeout": [str(seconds)]})
    return aws("ssm", "send-command", "--document-name", "AWS-RunShellScript",
               "--instance-ids", instance, "--timeout-seconds", "90", "--parameters", params,
               "--query", "Command.CommandId")


def pending(instance, command_id):
    try:
        return aws("ssm", "get-command-invocation", "--instance-id", instance, "--command-id", command_id)
    except RuntimeError as error:
        if "InvocationDoesNotExist" not in str(error):
            raise
        return {"Status": "Pending"}


def receive(instance, command_id, seconds, progress_file=None):
    blocked = time.monotonic() + 13 * 60
    deadline = time.monotonic() + seconds
    previous = ""
    while time.monotonic() < min(deadline, blocked):
        result = pending(instance, command_id)
        if result["Status"] not in {"Pending", "InProgress", "Delayed", "Cancelling"}:
            return result
        if progress_file:
            check = send(instance, f"tail -n 1 {HOST}/raw/{progress_file} 2>/dev/null || true")
            tail = receive(instance, check, 55).get("StandardOutputContent", "").strip()
            if tail and tail != previous:
                print(f"{timestamp()} {tail}", flush=True)
                previous = tail
                blocked = time.monotonic() + 13 * 60
        time.sleep(13 if progress_file else 2)
    raise TimeoutError(f"SSM command {command_id} timed out or stopped making progress")


def execute(instance, command, seconds=60):
    result = receive(instance, send(instance, command, seconds), seconds + 30)
    if result["Status"] != "Success":
        raise RuntimeError(f"SSM {result['CommandId']} {result['Status']}: {result['StandardErrorContent']}")
    return result["StandardOutputContent"]


def upload(name):
    content = (HERE / name).read_bytes().replace(b"\r\n", b"\n")
    archive = base64.b64encode(gzip.compress(content)).decode()
    return f"mkdir -p -m 0700 {HOST} && printf '%s' '{archive}' | base64 -d | gzip -dc >{HOST}/{name}"


def collect(instance, record):
    metadata = execute(instance, f"tar -C {HOST}/raw -czf {HOST}/evidence.tar.gz . && "
                       f"stat -c %s {HOST}/evidence.tar.gz && sha256sum {HOST}/evidence.tar.gz")
    size, digest, _ = metadata.split()
    chunk_size = 12000

    def chunk(index):
        data = execute(instance, f"dd if={HOST}/evidence.tar.gz bs={chunk_size} skip={index} "
                       "count=1 status=none | base64 -w0")
        return base64.b64decode(data, validate=True)

    with concurrent.futures.ThreadPoolExecutor(max_workers=6) as pool:
        archive = b"".join(pool.map(chunk, range((int(size) + chunk_size - 1) // chunk_size)))
    if len(archive) != int(size) or hashlib.sha256(archive).hexdigest() != digest:
        raise ValueError("SSM evidence archive failed size or digest verification")
    with tarfile.open(fileobj=io.BytesIO(archive)) as tar:
        tar.extractall(RAW, filter="data")
    record["ssm_evidence_archive_sha256"] = digest


def repair(instance, record, stage, control):
    """Give the operator a bounded window to repair a driver failure in place."""
    if control is None:
        return
    print(f"{timestamp()} Review the {stage} evidence before teardown", flush=True)
    deadline = time.monotonic() + 5 * 60
    repair_file = control / f"{stage}.sh"
    while time.monotonic() < deadline and not (control / f"finish-{stage}").exists():
        if repair_file.is_file():
            content = repair_file.read_bytes().replace(b"\r\n", b"\n")
            archive = base64.b64encode(gzip.compress(content)).decode()
            remote = f"{HOST}/repair-{stage}.sh"
            command = send(instance, f"printf '%s' '{archive}' | base64 -d | gzip -dc >{remote} && bash {remote}", 600)
            result = receive(instance, command, 630)
            record.setdefault("repair_commands", {})[stage] = {key: result[key] for key in
                                                                  ("CommandId", "Status", "ResponseCode")}
            collect(instance, record)
            return
        time.sleep(3)


def launch(record):
    assume = {"Version": "2012-10-17", "Statement": [
        {"Effect": "Allow", "Principal": {"Service": "ec2.amazonaws.com"}, "Action": "sts:AssumeRole"}]}
    aws("iam", "create-role", "--role-name", ROLE, "--assume-role-policy-document", json.dumps(assume),
        "--tags", *(f"Key={tag['Key']},Value={tag['Value']}" for tag in TAGS))
    record["created_role"] = True
    aws("iam", "attach-role-policy", "--role-name", ROLE, "--policy-arn", POLICY)
    aws("iam", "create-instance-profile", "--instance-profile-name", ROLE,
        "--tags", *(f"Key={tag['Key']},Value={tag['Value']}" for tag in TAGS))
    record["created_profile"] = True
    aws("iam", "add-role-to-instance-profile", "--instance-profile-name", ROLE, "--role-name", ROLE)
    subnets = aws("ec2", "describe-subnets", "--filters", "Name=default-for-az,Values=true",
                  "--query", "Subnets[].{id:SubnetId,az:AvailabilityZone,vpc:VpcId}")
    subnets.sort(key=lambda subnet: (subnet["az"] != "us-east-2c", subnet["az"]))
    group = aws("ec2", "create-security-group", "--group-name", f"pp-test-{RUN}",
                "--description", "Disposable outbound-only SSM fixture", "--vpc-id", subnets[0]["vpc"],
                "--tag-specifications", json.dumps([{"ResourceType": "security-group", "Tags": TAGS}]),
                "--query", "GroupId")
    record["security_group"] = group
    dump("aws-cleanup.json", record)
    blocks = [{"DeviceName": dev, "Ebs": {"VolumeSize": size, "VolumeType": "gp3",
                                        "DeleteOnTermination": True, "Encrypted": True}}
              for dev, size in (("/dev/sda1", 48), ("/dev/sdf", 96))]
    tags = [{"ResourceType": resource, "Tags": TAGS} for resource in
            ("instance", "volume", "network-interface", "spot-instances-request")]
    for subnet in subnets:
        client_token = str(uuid.uuid4())
        record.setdefault("launch_attempts", []).append({"at": timestamp(), "az": subnet["az"]})
        for retry in range(5):
            try:
                result = aws("ec2", "run-instances", "--count", "1", "--image-id", AMI,
                             "--instance-type", "c5.metal", "--client-token", client_token,
                             "--iam-instance-profile", f"Name={ROLE}",
                             "--instance-market-options", "MarketType=spot,SpotOptions={SpotInstanceType=one-time}",
                             "--block-device-mappings", json.dumps(blocks), "--tag-specifications", json.dumps(tags),
                             "--metadata-options", "HttpTokens=required,HttpPutResponseHopLimit=1",
                             "--network-interfaces", json.dumps([{
                                 "DeviceIndex": 0, "SubnetId": subnet["id"], "Groups": [group],
                                 "AssociatePublicIpAddress": True, "DeleteOnTermination": True}]),
                             "--query", "Instances[0].{id:InstanceId,spot:SpotInstanceRequestId}")
            except RuntimeError as error:
                message = str(error)
                if "Invalid IAM Instance Profile" in message and retry < 4:
                    time.sleep(8)
                    continue
                record["launch_attempts"][-1]["error"] = message
                if any(reason in message for reason in ("InsufficientInstanceCapacity", "UnfulfillableCapacity")):
                    break
                raise
            record["instance"] = result
            dump("aws-cleanup.json", record)
            print(f"{timestamp()} Launched {result['id']} in {subnet['az']}", flush=True)
            return result["id"]
    raise RuntimeError("No Spot c5.metal capacity in the default us-east-2 subnets")


def cleanup(record, resume=False):
    def save(key, *args, allow=()):
        try:
            value = aws(*args)
            record[key] = value
            return value
        except (RuntimeError, subprocess.SubprocessError) as error:
            if not any(code in str(error) for code in allow):
                record.setdefault("cleanup_action_errors", {})[key] = str(error)
            return None

    record["cleanup_resumed_at" if resume else "cleanup_started"] = timestamp()
    original = record.get("instance", {})
    spot = original.get("spot")
    if spot and not (resume and "cancel_spot" in record):
        save("cancel_spot", "ec2", "cancel-spot-instance-requests", "--spot-instance-request-ids", spot,
             allow=("InvalidSpotInstanceRequestID.NotFound", "IncorrectSpotRequestState"))
    instance = original.get("id")
    if instance and not (resume and "termination" in record):
        save("termination", "ec2", "terminate-instances", "--instance-ids", instance, "--skip-os-shutdown")
    if "launch_attempts" in record and not instance:
        discovered = save("discovered_instances", "ec2", "describe-instances", "--filters", TAG, ACTIVE,
                          "--query", "Reservations[].Instances[].InstanceId") or []
        for found in discovered:
            save("terminate_" + found, "ec2", "terminate-instances", "--instance-ids", found, "--skip-os-shutdown")
    if record.get("created_profile") and not (resume and "delete_profile" in record):
        save("remove_role_from_profile", "iam", "remove-role-from-instance-profile", "--instance-profile-name",
             ROLE, "--role-name", ROLE, allow=("NoSuchEntity",))
        save("delete_profile", "iam", "delete-instance-profile", "--instance-profile-name", ROLE, allow=("NoSuchEntity",))
    if record.get("created_role") and not (resume and "delete_role" in record):
        save("detach_role_policy", "iam", "detach-role-policy", "--role-name", ROLE, "--policy-arn", POLICY,
             allow=("NoSuchEntity",))
        save("delete_role", "iam", "delete-role", "--role-name", ROLE, allow=("NoSuchEntity",))
    dump("aws-cleanup.json", record)
    group = record.get("security_group")
    deadline = time.monotonic() + (24 if resume else 11) * 60
    forced = resume and bool(record.get("force_termination"))
    while True:
        if instance:
            record["instance_final"] = save("describe_instance", "ec2", "describe-instances",
                                            "--instance-ids", instance, "--query",
                                            "Reservations[].Instances[].{id:InstanceId,state:State.Name}",
                                            allow=("InvalidInstanceID.NotFound",))
        if instance and not forced and time.monotonic() > deadline - (22 if resume else 9) * 60:
            if any(i["state"] == "shutting-down" for i in record.get("instance_final") or []):
                save("force_termination", "ec2", "terminate-instances", "--instance-ids", instance,
                     "--force", "--skip-os-shutdown")
                forced = True
                dump("aws-cleanup.json", record)
                print(f"{timestamp()} Requested forced termination of {instance}", flush=True)
        still_stopping = any(i["state"] != "terminated" for i in record.get("instance_final") or [])
        if still_stopping and time.monotonic() < deadline:
            time.sleep(40)
            continue
        if group:
            save("delete_security_group", "ec2", "delete-security-group", "--group-id", group,
                 allow=("DependencyViolation", "InvalidGroup.NotFound"))
        record["final_describe_at"] = timestamp()
        try:
            record["final_describe"] = resources(parallel=False)
            record.pop("final_describe_error", None)
        except (RuntimeError, subprocess.SubprocessError) as error:
            record["final_describe_error"] = str(error)
            if "ExpiredToken" in str(error) or time.monotonic() >= deadline:
                break
            time.sleep(55)
            continue
        if not any(record["final_describe"].values()) or time.monotonic() >= deadline:
            break
        time.sleep(35)
    dump("aws-cleanup.json", record)
    print(f"{timestamp()} Cleanup: {record.get('final_describe', record.get('final_describe_error'))}", flush=True)


def main():
    global RAW
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--audit", action="store_true")
    parser.add_argument("--replace-instance", help="require this previous instance to be terminated before launch")
    parser.add_argument("--resume-cleanup", action="store_true", help="continue cleanup from the saved run record")
    parser.add_argument("--repair-dir", type=Path, help="optional bounded review and recovery of failed fixture steps")
    parser.add_argument("--restart-only", action="store_true",
                        help="keep evidence under raw/restart-retry and rerun the main test and restart probe")
    args = parser.parse_args()
    if args.restart_only:
        RAW /= "restart-retry"
        if not (args.replace_instance or args.audit or args.resume_cleanup):
            parser.error("--restart-only requires --replace-instance for launch")
    if args.audit:
        print(json.dumps(resources(), indent=2))
        return
    if args.resume_cleanup:
        saved = json.loads((RAW / "aws-cleanup.json").read_text(encoding="utf-8"))
        attempts = saved.setdefault("previous_cleanup_checks", [])
        attempts.append({key: saved[key] for key in
                         ("cleanup_started", "termination", "force_termination", "final_describe_at",
                          "final_describe", "instance_final", "final_describe_error") if key in saved})
        cleanup(saved, resume=True)
        return
    RAW.mkdir(parents=True, exist_ok=True)
    record = {"profile": PROFILE, "region": REGION, "ami": AMI, "tags": TAGS}
    for signum in (signal.SIGINT, signal.SIGTERM):
        signal.signal(signum, lambda sig, _frame: exit(128 + sig))
    try:
        if args.replace_instance:
            previous = aws("ec2", "describe-instances", "--instance-ids", args.replace_instance,
                           "--query", "Reservations[].Instances[].{id:InstanceId,state:State.Name}")
            if previous != [{"id": args.replace_instance, "state": "terminated"}]:
                raise RuntimeError(f"Previous fixture is not confirmed terminated: {previous}")
            record["previous_instance_before_replacement"] = previous
            record["previous_instance_checked_at"] = timestamp()
        record["preflight_describe"] = resources(parallel=False)
        if any(record["preflight_describe"].values()):
            raise RuntimeError("Prior resources with this run's tag exist")
        instance = launch(record)
        online_until = time.monotonic() + 13 * 60
        while time.monotonic() < online_until:
            online = aws("ssm", "describe-instance-information", "--filters", f"Key=InstanceIds,Values={instance}",
                         "--query", "InstanceInformationList[].PingStatus")
            if online == ["Online"]:
                break
            time.sleep(6)
        else:
            raise TimeoutError(f"{instance} did not register with SSM")
        record["host_inventory"] = aws("ec2", "describe-instances", "--instance-ids", instance,
                                       "--query", "Reservations[].Instances[].{id:InstanceId,type:InstanceType,"
                                       "az:Placement.AvailabilityZone,ami:ImageId,life:InstanceLifecycle,"
                                       "volumes:BlockDeviceMappings[].Ebs,enis:NetworkInterfaces[].NetworkInterfaceId}")
        command_id = send(instance, f"{upload('build-and-run.sh')} && bash {HOST}/build-and-run.sh", 1800)
        record["main_command_id"] = command_id
        dump("aws-cleanup.json", record)
        result = receive(instance, command_id, 1850, progress_file="host-run.log")
        record["main_command"] = {key: result[key] for key in ("Status", "ResponseCode", "ExecutionElapsedTime")}
        print(f"{timestamp()} Main command finished: {record['main_command']}", flush=True)
        runner_status = execute(instance, f"test ! -f {HOST}/raw/upgrade-runner-exit.txt || cat {HOST}/raw/upgrade-runner-exit.txt").strip()
        if not runner_status:
            collect(instance, record)
            repair(instance, record, "setup", args.repair_dir)
            runner_status = execute(instance, f"test ! -f {HOST}/raw/upgrade-runner-exit.txt || cat {HOST}/raw/upgrade-runner-exit.txt").strip()
        if runner_status:
            probe_args = " --restart-only" if args.restart_only else ""
            command_id = send(instance, f"{upload('probe-scenarios.py')} && "
                              f"bash -c '. {HOST}/tokens.env && python3 -B {HOST}/probe-scenarios.py{probe_args}' "
                              f">{HOST}/raw/probe-driver.log 2>&1", 840)
            record["probes_command_id"] = command_id
            result = receive(instance, command_id, 870, progress_file="probe-driver.log")
            record["probes_command"] = {key: result[key] for key in ("Status", "ResponseCode", "ExecutionElapsedTime")}
            collect(instance, record)
            if result["Status"] != "Success":
                repair(instance, record, "probes", args.repair_dir)
    except Exception as error:
        record["driver_error"] = str(error)
        print(f"{timestamp()} {error}", flush=True)
        if record.get("instance") and "ExpiredToken" not in str(error):
            try:
                collect(record["instance"]["id"], record)
            except Exception as collection_error:
                record["collection_error"] = str(collection_error)
        raise
    finally:
        for signum in (signal.SIGINT, signal.SIGTERM):
            signal.signal(signum, signal.SIG_IGN)
        cleanup(record)


if __name__ == "__main__":
    main()
