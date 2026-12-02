# Round 3 self-hosting

The customer host was an Ubuntu 24.04 x86-64 `c5n.metal` Spot instance in `us-east-2a`, provisioned by a capacity-optimized EC2 Fleet. A separate Ubuntu 24.04 `t3.medium` in the same VPC ran the console in local mode with embedded Postgres. The runtime and Pilot were installed from the public alpha.2 releases. A workstation Chromium browser reached the console through an SSH tunnel.

## Time to first sandbox

The first successful guest exec was observed at **5m 36s** from the empty-inventory provisioning start, an improvement of **6m 19s** from round 1's 11m 55s. The measurement includes the browser automation retry and the first guest file round trip. Separate clocks for browser preparation and browser enrollment were unavailable. The release workflow ran before onboarding and completed in about 2m 7s.

| Phase | Round 1 | Round 3 | Evidence |
| --- | ---: | ---: | --- |
| Provision and reach customer SSH | 3m 36s | 52.1s | Capacity-optimized Fleet placed one instance on its first request at 9.9s, and EC2 reported both instances running at 17.4s. |
| Start runtime setup through authenticated health and inventory | 26.6s | 70.0s | This batch installs host tools, provisions reflink-enabled XFS, downloads the tagged release, and checks both services. |
| Prepare browser and tunnel, sign in and download enrollment | 1m 21s + 1m 30s | 1m 41.3s combined | Includes harness preparation. The self-hosted onboarding link took the signed-in user to Settings. |
| Bundle download through connected Pilot | 1m 42s | 11.7s | Setup started the service and provisioned the journal. Hardware rejection and successful `any` fallback occurred inside this phase. |
| First observed connection through first guest exec | 3m 19s | 1m 40.6s | Includes the Fleet test-locator retry and fresh passkey registration. From the second Connected observation to first verified guest exec and file round trip was 17.4s. |

The console SSH endpoint was ready at 52.0s and the console finished setup at 79.7s. Setup ran in parallel with the runtime install. The rounded phases sum to the first successful exec observation.

## Setup effort

The 12 operator-level tasks use the same grouping as round 1. Setup performed journal initialization and service startup automatically.

1. Provision the three-zone VPC, Spot metal host, separate console instance, and dedicated storage.
2. Prepare the reflink-enabled XFS mount and persist it in `/etc/fstab`.
3. Verify released runtime artifacts and choose the pinned version for the host installer.
4. Generate scoped runtime tokens, install the runtime and check health and inventory.
5. Start the local console, establish the tunnel and sign in with the generated access key.
6. Follow the self-hosted onboarding link and download a Pilot enrollment ZIP.
7. Transfer the enrollment ZIP and trusted console CA, and download and verify the Pilot archive.
8. Run `pilot setup` with local trust settings, lifecycle grants and the two runtime tokens on standard input.
9. Issue the host challenge, register a UV-enabled passkey in the browser and transfer the registration.
10. Import the registration. After hardware rejection, switch to `any`, restart Pilot and issue and register a fresh challenge.
11. Refresh Pilot status to observe the connected session.
12. Create and approve an `agent` sandbox in Fleet and verify it through the runtime API.

| Metric | Round 1 | Round 3 |
| --- | ---: | ---: |
| Operator-level setup tasks | 12 | 12 |
| Substantive customer shell batches through first exec | 8 | 10 including one registration retry |
| Values or files transferred between browser/console and customer host | 5 | 8 including two retry transfers |
| Host configuration files manually edited through first exec | 3 | 2 |

The ten batches covered runtime setup, Pilot setup, three challenge/import pairs, one policy change and restart, and the first guest probe. The eight cross-boundary transfers were one bundle, one console CA, three challenges and three registration JSONs. One challenge and one registration were repeated after the initial browser harness closed. The console access key stayed at the browser. CLI signer material and lifecycle benchmarking after first exec are outside the setup counts.

The two manually managed files were `/etc/fstab` and `/etc/pilot/pilot.toml`. On a first install with the chosen attestation policy known up front, the Pilot setting can be supplied through the setup flag. The runtime and Pilot installed their service, credential, token and state files.

Prerequisites were EC2 VPC, subnet, route, ACL, security-group, EBS, key-pair, tagging, Spot Fleet and launch-template permissions, plus a 96-vCPU Standard Spot quota. The customer host needed KVM, systemd, outbound HTTPS, XFS tooling and a dedicated 128 GiB EBS volume sized to retain benchmark sandboxes. The test console needed Node 22.19+, source access, network reachability from Pilot, and a Chromium browser with an SSH tunnel from the workstation. The workstation needed authenticated GitHub CLI for provenance. Hardware mode requires a trusted UV-capable authenticator. The virtual authenticator used in this run provided UV and required the `any` policy.

## Friction and retries

| Observation | Outcome |
| --- | --- |
| The released runtime workflow published alpha tags without prerelease metadata. | Marked both tags prerelease and confirmed there was no latest stable release. The workflow fix is in runtime PR #14. |
| Pilot's public guide assumes authenticated GitHub CLI on the host. | The workstation verified provenance. The host downloaded the public archive and checked the verified digest before installation. Pilot PR #4 documents this path. |
| The local console guide still describes manual Pilot installation. | Used the released Pilot setup flags and normal onboarding. Console PR #4 documents the observed path. |
| Hardware policy refused the virtual authenticator. | Changed the installed policy to `any`, restarted Pilot, cleared the rejected virtual credential and registered a fresh one. The import emitted a trust-on-first-use warning. |
| A Playwright locator expected the Fleet link to have a constant accessible name. | The harness retried with the data attribute on the same navigation link. The restarted browser registered a fresh test credential. |
| The documented npm signer wrapper dropped options under the workstation's PowerShell invocation. | Used the same TypeScript signer via Node. The Windows key ownership and access checks passed. |
| The first burst was limited by the shipped per-profile cap, and editing the registered profile caused API startup failure. | Restored the registered definition. Ten signed deletes freed slots, and the burst retry passed 10/10. Runtime PR #15 documents the immutable profile rule. |
| Concurrent Linux validation displaced the local console process on the small test host during post-E2E cleanup. | All 209 tests passed. Restarted the local console and resumed signed benchmark cleanup. |
| The first deletion call left the instant Fleet active after instance termination was requested. | Reissued Fleet deletion with `--terminate-instances`, which AWS requires for instant Fleets. [AWS Fleet deletion](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/delete-fleet.html) |

## Ranked simplifications

1. **Consolidate the tested install sequence.** The console and Pilot guides should lead with the released setup commands and explicitly show where to obtain the CA and attest the public archive. The two docs PRs cover those steps.
2. **Expose capacity at both levels.** Add the profile maximum and used slots to the runtime's admission information so clients can size a burst without inferring its limits from a rejection.
3. **Reduce cross-boundary setup transfers.** Reuse the trusted gateway CA supplied with a verified bundle where its provenance meets local requirements. Enable the setup command to guide the operator through the challenge and registration with the selected policy.
4. **Automate prerelease metadata.** Apply the prerelease flag when the runtime workflow publishes the tag. The release workflow PR implements it.

## Teardown

Teardown took **26m 39s**, compared with **10m 40s** in round 1. AWS accepted force termination after the metal host remained in `shutting-down` for over ten minutes. EC2 subsequently showed both instances terminated. The Spot request was cancelled and the instant Fleet was deleted. After confirming the volumes and network resources were gone, the cleanup removed stale tags on the deleted and terminated resource records. Both EC2 describe calls and the Resource Groups Tagging API returned zero tagged resources. The browser, tunnel and temporary credentials were also removed. [AWS forced termination](https://docs.aws.amazon.com/AWSEC2/latest/UserGuide/instance-terminate-methods.html)

The initial, pre-teardown and final inventories are in [raw/inventory.json](raw/inventory.json).
