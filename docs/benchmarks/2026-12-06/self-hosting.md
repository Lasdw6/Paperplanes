# Self-hosting time on AWS m5n.metal

See the [December 7 ComputeSDK comparison](../2026-12-07/comparison.md) for the alpha.12 Burst, DAX, and density results.

The successful installation used Ubuntu 24.04 and Paperplanes `v0.1.0-alpha.11` from the public release. An on-demand `m5n.metal` hosted the runtime and a separate Spot `c7i.large` ran the benchmarks in `us-east-2a`. The installer verified the release asset checksums. The installed runtime executable matched the digest in the attested release manifest. [Public installation instructions](../../install.md) · [Public release](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.11)

| Recorded milestone | UTC on December 6 | Elapsed since metal launch |
| --- | --- | ---: |
| EC2 metal launch | 00:26:38 | 0 s |
| EC2 runner launch | 00:26:47 | 9 s |
| Runtime node process start | 00:28:11 | 93 s |
| Runtime API process start | 00:28:52 | 134 s |
| First successful sandbox smoke check | 00:29:29 | 171 s |

The launch-to-smoke interval includes SSH and cloud-init readiness, parallel setup, and private TLS verification. One initial SSH connection to the metal host timed out and the retry connected. The smoke check took 3.109 s from the runner to create an `agent` sandbox via the documented API, verify guest command output, and delete the sandbox with the admin token. [EC2 launch times](raw/estimated-spend.json) · [Service start times](raw/environment.json) · [Smoke timestamp and duration](raw/first-sandbox.json)

The operator needed an authenticated AWS benchmark profile and a dedicated host with KVM. The staged scripts provisioned the instances, created the XFS mount and token hashes, installed the release, and configured the private TLS proxy. The runner received the private CA and the two scoped credentials needed to run and clean up its own sandboxes. No console steps or interactive SSH commands were needed during the successful allocation.

## Setup friction

- The first allocation hit both the Spot and on-demand vCPU quotas. Other workloads were using Spot capacity, so a 96-vCPU Spot metal host could not start. An on-demand metal host consumed the full 96-vCPU on-demand limit, which left no room for the runner. Using on-demand metal with a Spot runner fit both buckets.
- The second allocation verified the private CA from the runner, then the separate `curl` smoke command failed because it did not load that CA. The final setup passed the same CA to `curl` and Node. The self-hosted benchmark instructions specify `NODE_EXTRA_CA_CERTS` for Node. A shell smoke check through the private proxy also needs equivalent trust configuration such as `CURL_CA_BUNDLE`.

## Teardown and estimated spend

The benchmark instances had four-hour automatic termination configured. Scoped EC2 describe calls found zero active instances, EBS volumes, ENIs, key pairs, launch templates, live Spot requests, and benchmark network resources for each allocation after teardown. The bare-metal instances remained in the shutting-down state before EC2 released their volumes and networking. [Verified run-owned inventory](raw/aws-teardown.json)

| Allocation | Verified empty (UTC) | Estimated spend |
| --- | --- | ---: |
| Initial quota failure | 2026-12-06T00:01:55Z | $0.13 |
| Private CA smoke failure | 2026-12-06T00:25:47Z | $0.34 |
| Stock results plus counter control | 2026-12-06T00:54:28Z | $0.92 |
| Single-socket controls | 2026-12-06T01:27:01Z | $1.42 |
| **Total** | | **$2.81** |

The estimate uses shared-tenancy Linux on-demand pricing for the metal and actual-zone Spot price history for the runner. It meters compute through the termination request and estimates gp3 and public IPv4 through the empty-inventory check. The values include the two failed allocations and the placement controls. [Spend inputs](raw/estimated-spend.json)

## Alpha.12 draft rerun

Each fresh host used the documented draft release installer, a separate same-zone c7i.large runner, and a private TLS proxy. The operator verified the six attested release files, used a dedicated encrypted gp3 sandbox volume, and passed the manifest digest to the installer.

| Host | Installer wall time | First sandbox smoke check | Metal launch to first successful guest exec |
| --- | ---: | ---: | ---: |
| m5n.metal | 45 s | 0.216 s | 357 s |
| r7iz.metal-16xl | 16 s | 0.161 s | 121 s |

The m5n launch request initially omitted the sandbox disk. The operator attached the specified 640 GiB volume to the same tagged host and enlarged its root volume before running the installer. That recovery is included in launch-to-exec, and all measured DAX and Burst attempts used the intended XFS sandbox volume. On r7iz, the SSH wrapper initially interpreted `--check-log` as a client option. The operator corrected the argument handling and verified the live logging check before any timed attempt. Both allocations verified their EC2 shutdown timers and were torn down after the benchmark. [m5n timestamps](raw/alpha12-numa/m5n-self-hosting-timings.json) · [r7iz timestamps](raw/alpha12-numa/r7iz-self-hosting-timings.json) · [r7iz preflight record](raw/alpha12-numa/r7iz-dax-preflight-abort.json) · [Alpha.12 DAX and Burst](computesdk-numa-alpha12.md)

## m5n memory evidence rerun

The December 6–7 UTC follow-up reused the attested alpha.12 draft with the current evidence harness. It used one m5n metal host and one Spot c7i.large runner. The operator authenticated AWS and GitHub and verified the staged assets. Provisioning, installation, XFS setup, private TLS, and evidence collection then ran through scripts. The candidate runtime and HTTP client came from the release checkout. The participant and collector came from the separately pinned harness checkout. [Harness and installer pins](computesdk-m5n-memory-evidence.md#method)

| Recorded milestone | UTC on December 6 | Elapsed since metal launch |
| --- | ---: | ---: |
| EC2 metal launch | 22:24:57 | 0 s |
| Host SSH ready | 22:26:51 | 114 s |
| XFS sandbox volume mounted | 22:27:58 | 181 s |
| Draft installer started | 22:27:59 | 182 s |
| Draft installer finished | 22:28:44 | 227 s |
| DAX profile ready | 22:29:13 | 256 s |
| Private HTTP/2 and logging/sampler preflight verified | 22:29:33 | 276 s |
| First DAX sandbox create returned | 22:29:50.660 | 293.660 s |
| First DAX guest build returned | 22:31:09.493 | 372.493 s |

The first measured DAX build served as the guest verification. The setup harness used a runner SSH credential restricted to the root collector through the private link. EC2 describe calls verified the instance, storage, and tagged network teardown. [Setup timing evidence](raw/m5n-memory-evidence/bootstrap.json) · [Teardown inventory](raw/m5n-memory-evidence/teardown.json)
