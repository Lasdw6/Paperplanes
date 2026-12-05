"""Read DNS validation for an ACM certificate issued by the customer operator."""
import json
import subprocess
import sys


def lookup(query):
    arn, hostname = query["certificate_arn"], query["hostname"]
    result = subprocess.check_output([
        "aws", "--no-cli-pager", "--output", "json", "--region", query["region"],
        *(("--profile", query["profile"]) if query.get("profile") else ()),
        "acm", "describe-certificate", "--certificate-arn", arn,
    ], encoding="utf-8")
    cert = json.loads(result)["Certificate"]
    if cert["CertificateArn"] != arn or cert["DomainName"] != hostname:
        raise ValueError("The certificate ARN and primary hostname must match the deployment.")
    if set(cert.get("SubjectAlternativeNames", [])) - {hostname}:
        raise ValueError("Supply an ACM certificate dedicated to the deployment hostname.")
    if cert["Type"] != "AMAZON_ISSUED" or cert["Status"] not in {"PENDING_VALIDATION", "ISSUED"}:
        raise ValueError("Supply an ACM public certificate that is pending validation or issued.")
    records = [
        option["ResourceRecord"] for option in cert["DomainValidationOptions"]
        if option["DomainName"] == hostname and option["ValidationMethod"] == "DNS" and option.get("ResourceRecord")
    ]
    if len(records) != 1 or records[0]["Type"] != "CNAME":
        raise ValueError("Wait for ACM to report the DNS validation CNAME for the supplied hostname.")
    record = records[0]
    return {"name": record["Name"], "type": record["Type"], "value": record["Value"]}


if __name__ == "__main__":
    try:
        print(json.dumps(lookup(json.load(sys.stdin))))
    except (KeyError, OSError, ValueError, subprocess.CalledProcessError) as exc:
        sys.exit(f"Could not read the supplied ACM certificate: {exc}")
