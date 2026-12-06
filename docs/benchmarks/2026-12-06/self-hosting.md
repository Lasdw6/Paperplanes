# Self-hosting time on AWS m5n.metal

The successful installation used Ubuntu 24.04 and Paperplanes `v0.1.0-alpha.11` from the public release. An on-demand `m5n.metal` hosted the runtime and a separate Spot `c7i.large` ran the benchmarks in `us-east-2a`. The installer verified the release asset checksums. The installed runtime executable matched the digest in the attested release manifest. [Public installation instructions](../../install.md) · [Public release](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.11)

| Phase | Elapsed |
| --- | ---: |
| Provision benchmark network, metal host and runner | 160.6 s |
| Metal host setup, including dependencies, XFS and scoped token hashes | 22 s |
| Public release installation and service startup | 65 s |
| TLS proxy setup and health check | 8 s |
| Runner setup, in parallel with host setup | 34 s |
| First-sandbox create, exec and cleanup check from the runner | 3.1 s |
| Metal launch to first successful guest exec | 171 s |

The provisioning timer includes the second account-wide metal check and ends when AWS accepts the runner launch. The launch-to-exec timer starts at the EC2 metal launch timestamp and includes SSH and cloud-init readiness, parallel setup, private TLS verification and the smoke request. One initial SSH connection to the metal host timed out and the retry connected. The smoke check created an `agent` sandbox via the documented API, verified guest command output, and deleted the sandbox with the admin token.

The operator needed an authenticated AWS benchmark profile and a dedicated host with KVM. The staged scripts provisioned the instances, created the XFS mount and token hashes, installed the release, and configured the private TLS proxy. The runner received the private CA and the two scoped credentials needed to run and clean up its own sandboxes. No console steps or interactive SSH commands were needed during the successful allocation.

## Setup friction

- The first allocation hit both the Spot and on-demand vCPU quotas. Other workloads were using Spot capacity, so a 96-vCPU Spot metal host could not start. An on-demand metal host consumed the full 96-vCPU on-demand limit, which left no room for the runner. Using on-demand metal with a Spot runner fit both buckets.
- The second allocation verified the private CA from the runner, then the separate `curl` smoke command failed because it did not load that CA. The final setup passed the same CA to `curl` and Node. The self-hosted benchmark instructions specify `NODE_EXTRA_CA_CERTS` for Node. A shell smoke check through the private proxy also needs equivalent trust configuration such as `CURL_CA_BUNDLE`.
