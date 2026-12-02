# Round 1 self-hosting

The customer host was an Ubuntu 24.04 x86-64 `c7i.metal-24xl` Spot instance in `us-east-2c`. The console ran on an Ubuntu 24.04 on-demand `t3.medium` in the same VPC and zone. It used console PR #3 at commit `413261a`, the documented embedded Postgres and live Pilot gateway, and an SSH-forwarded localhost browser origin. The customer host used runtime and Pilot `v0.1.0-alpha.1` release assets.

## Time to first sandbox

Wall-clock time from the first provisioning command to the first successful guest exec was **11m 55s**. This includes tester inspection pauses, the fail-closed attestation test, and the first exec probe retry. The runtime release published before provisioning and took **2m 12s** from workflow creation.

| Phase | Elapsed | Evidence |
| --- | ---: | --- |
| Provision network and hosts through first customer SSH | 3m 36s | First Spot zone had insufficient capacity. The second zone accepted the preferred instance type. |
| Start runtime setup through authenticated health and inventory | 26.6s | Both systemd services active and runtime health returned OK. |
| Prepare browser and tunnel after runtime health | 1m 21s | Readied the local Chromium session over SSH and confirmed the tunnel. |
| Sign in and enroll through the bundle download | 1m 30s | Entered the access key, retried Settings by direct navigation, and downloaded the enrollment ZIP in the browser. |
| Install and configure Pilot through the first authenticated gateway session | 1m 42s | Verified release, installed service, tested both attestation policies, and provisioned replay state. |
| Gateway session through first successful exec | 3m 19s | Included observing Connected, inspecting the initial dialogs, and retrying the exec probe. The first create approval took 7.059s to return verified. The first successful exec took 6.788ms at the runtime. |

SSH readiness preceded the runtime install script by about 2s. Phase durations are rounded.

## Setup effort

The following 12 steps count operator-level tasks. The test harness drove the browser and batched individual Linux commands over SSH.

1. Provision AWS networking, a supported KVM host and a dedicated data volume.
2. Prepare the ext4 mount and persist it in `/etc/fstab`.
3. Download and verify the runtime release artifacts.
4. Create three scoped tokens and install the runtime and verify authenticated health and inventory.
5. Obtain the test account access key and sign in to the console.
6. Open Settings, name the Pilot and download its enrollment bundle.
7. Transfer the bundle and download and verify the Pilot archive.
8. Install Pilot, edit its policy and create its scoped runtime-token environment file.
9. Issue a host challenge, register a passkey in the browser and transfer the response back to the host. This round ran the challenge and registration twice to test both policies.
10. Import the valid passkey, check the configuration and initialize the replay journal.
11. Start the service and refresh Pilot status in Settings.
12. Create an `agent` sandbox in Fleet, approve with the passkey and verify it with the runtime API.

- **Shell invocations.** Eight substantive setup command batches on the customer host through the first successful exec. They covered runtime setup, Pilot setup, two challenges, the hardware-policy import and policy switch, the any-policy import and service start, and two exec probes. The batch count excludes SSH readiness polling, automation setup, and lifecycle tests after first exec. Shell commands ran from scripts rather than being typed individually.
- **Console-to-host transfers.** Five values or files crossed the console/browser and host boundary. These were one enrollment ZIP, two single-use challenges and two registration JSON files. The console access key went to the browser. The CLI signer's public key was separately installed in the console and on the Pilot host.
- **Operator-managed host configuration.** Three files were edited or populated during onboarding. They were `/etc/fstab`, `/etc/pilot/pilot.toml`, and `/etc/pilot/runtime.env`. The runtime and Pilot install commands also generated service files and private runtime state.
- **Prerequisites.** An AWS account with permissions for the test VPC, EC2, security groups, EBS, key pairs and tagging, plus a 96-vCPU Standard Spot quota. The customer host needed KVM, systemd, outbound HTTPS and a separate 64 GiB ext4 volume. The test console needed Node 22.19+, source access, network reachability from Pilot, and an SSH tunnel from a Chromium browser on Windows. Release verification used an authenticated GitHub CLI on the workstation. Hardware-policy enrollment requires a trusted authenticator with user verification. This test used a UV-enabled virtual authenticator and `any` for the successful enrollment.

## Friction and retries

| Observation | Outcome |
| --- | --- |
| Fresh console sign-in displayed a GitHub onboarding gate in the documented dev configuration. **Continue with GitHub** returned **GitHub App installation is unavailable**. | Opened the authenticated Settings URL directly. Pilot enrollment and subsequent actions ran in the browser. |
| Runtime docs describe the release path after the source path. Pilot docs reference an earlier compatible runtime revision and include older passkey-copy wording before the file-based steps. | Pinned the published tags, checked provenance and applied the file-based flow. Verified the checksums and attestations on the workstation and downloaded the release assets independently on the host. |
| Early `pilot init-state` failed because delete was enabled before an approval key existed. | Imported the passkey first, then ran `check-config` and `init-state` successfully. The Pilot guide's detailed command order works. |
| `hardware` refused the virtual authenticator. | Expected refusal. Set `any`, issued a fresh challenge, transferred a second registration and observed the audited warning. Removed the rejected test credential from the virtual authenticator to prevent accidental selection. |
| First Spot placement returned `InsufficientInstanceCapacity`. | Retried in a second zone using the same instance type. |
| Two provisioning script errors occurred before launch. The first passed malformed tag arguments and the second used an unsupported dictionary operation. | Corrected the local harness and resumed with the already-created test VPC. |
| The first exec probe treated the documented inventory envelope as an array. | Corrected the harness to read `items`. The rerun and all five full probes passed. |
| The first capacity-dialog automation wait expired while profiles were loading. | Continued in the same dialog after the profile list loaded. The approved request reached the runtime limit and the UI surfaced it. |
| Checking the CLI signer policy while Pilot ran failed because Pilot held the approval-key state lock. | Stopped Pilot, checked the same config successfully, and restarted it. The separate console session authenticated again. |
| The first CLI test wrapper expected a nested payload. The signer emits a flat Ed25519 envelope. | Passed the CLI output directly as the approval object. No delete was sent on the first attempt. |

## Teardown

Teardown took **10m 40s**, including about 7m 30s for EC2 to report both hosts terminated. The tagged Spot request was closed, the key pair and VPC resources were deleted, and the three delete-on-termination volumes were gone. No snapshots were created. EC2 describe calls and the Resource Groups Tagging API returned zero resources tagged with project=paperplanes-test. The local browser, tunnel and temporary credentials were removed. The tagging index briefly retained records for already-deleted resources, so the final teardown time includes clearing and rechecking that metadata.
