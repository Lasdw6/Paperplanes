# Paperplanes E2E round 3

On December 2, 2026, the customer installed Paperplanes and Pilot `v0.1.0-alpha.2` on a fresh Ubuntu 24.04 `c5n.metal` Spot instance. The Ubuntu 24.04 `t3.medium` console ran in local mode at `4bbdb7b` on a separate instance in the same VPC and Availability Zone. Playwright ran Chromium on the workstation through the SSH tunnel, with a CDP virtual authenticator and user verification enabled. The runtime API remained on customer-host loopback. EC2 Fleet requested one metal instance using capacity-optimized allocation across eligible x86 metal types and all three `us-east-2` zones. Both instances landed in `us-east-2a`.

[Self-hosting metrics](self-hosting.md) · [Sanitized samples](raw/) · [Round 1](../2026-12-02-e2e-r1/README.md)

## Release verification

The runtime tag points to `a0d70dce6b37721b3651fa7749dae3e12d45fcb0`. The workflow published four runtime artifacts and `SHA256SUMS`. The workstation matched all four hashes and verified GitHub attestations for all five files against the tagged release workflow. The runtime installer downloaded and verified the release on the customer host. Both runtime releases are marked prerelease. GitHub's latest-stable endpoint returned no release after relabeling. [Runtime alpha.2](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.2) · [Runtime alpha.1](https://github.com/Lasdw6/Paperplanes/releases/tag/v0.1.0-alpha.1) · [Release workflow](https://github.com/Lasdw6/Paperplanes/actions/runs/46905119039)

The workstation matched the Pilot archive checksum and verified its attestation against the tagged Pilot release workflow. The customer host independently downloaded the archive and matched both the published checksum and the attested archive's digest. Pilot's vendored HTTP contract differed only by the runtime's addition of `host` to the capacity-scope enum. The released Pilot reads the error code for capacity conflicts and ignores that enum. The private node protocol v1 did not change the HTTP endpoints Pilot uses. [Pilot alpha.2](https://github.com/Lasdw6/paperplanes-pilot/releases/tag/v0.1.0-alpha.2)

## Customer path

| Step | Result | Evidence |
| --- | --- | --- |
| 1. Provision and install the released runtime | Pass | Initial EC2 and Resource Groups Tagging API inventories returned zero tags. Both runtime services started. Health and authenticated inventory succeeded on the documented released install path. |
| 2. Sign in and download the enrollment bundle | Pass | The onboarding flow offered **Set up self-hosted fleet**. The browser downloaded the ZIP from Settings. |
| 3. Install Pilot and provision state | Pass with documented gap | Used the independently downloaded, verified release archive and `pilot setup` with explicit gateway URL, CA, RP ID and origin. Public HTTPS asset downloads kept workstation GitHub credentials off the metal host. |
| 4. Enroll a UV-enabled passkey | Pass on `any` | The hardware policy refused the virtual authenticator. Switched the installed policy to `any`, enrolled a fresh passkey, and observed the trust-on-first-use warning. |
| 5. Start and connect Pilot | Pass | Setup started the service. Settings showed Connected and version information. |
| 6. Create five sandboxes, pause and resume | Pass | Five verified creates, five Fleet rows with **Paperplanes self-hosted** in the Provider column, and verified `paused` then `running` state on one target. |
| 7. Exec and file round trip | Pass | Five `node -v` calls returned HTTP 200, exit zero and `v24.23.0`. All five files wrote with 204, read with 200, and matched exactly. |
| 8. Refusals | Pass | Unsigned console delete returned 400 and left all five sandboxes. The operate-token delete returned 403. A sixth direct create returned 409 `capacity_exceeded`. The sixth UI create failed with the runtime-capacity message. |
| 9. Approved deletes | Pass | The passkey delete was acknowledged, verified, returned 404 on direct read and disappeared from Fleet. A separate Ed25519 CLI-signed delete verified and returned 404. |
| 10. Force certificate renewal | Pass | `pilot renew --now` changed the serial. Pilot reported connected after renewal. Matched WebSocket upgrade probes with the correct subprotocol returned 101 for the new credential and no HTTP response for the superseded credential. |
| 11. Teardown | Pending AWS termination | The console host terminated. EC2 still reports the metal host as `shutting-down` after the accepted force-termination request. [Resource inventory](raw/inventory.json) |

`npm run check` passed on Windows and Ubuntu. `npm test` passed 209/209 on Ubuntu. Windows passed 208/209 with the known shell-command assertion in `aws.test.ts`.

## Control-path latency

Nearest-rank percentiles use five successful creates. Approve-to-verified uses browser Performance Timeline measures for the passkey and decision request. Delete adds the browser's acknowledgment-to-confirmation interval. Fleet create timing starts immediately before Playwright clicks **Create sandbox** and ends at the visible row. Round 1 used a different metal instance, release, filesystem and console revision. The comparisons describe the observed runs.

| Measurement | Round 1 | Round 3 |
| --- | ---: | ---: |
| Create approval to verified, p50 / p95 | 14.0 / 25.4 s | 4.50 / 4.93 s |
| Create click to Fleet row, p50 / p95 | 30.4 / 56.1 s | 15.92 / 19.00 s |
| Pause approval to verified | 26.30 s | 4.90 s |
| Resume approval to verified | 30.49 s | 5.25 s |
| Passkey delete approval to runtime 404 | 22.20 s | At most 11.37 s, checked after verification |
| Passkey delete approval to verified | 24.69 s | 8.39 s |
| Passkey delete approval to Fleet refresh | 50.48 s | 13.19 s in the browser Performance Timeline |
| CLI-signed delete start to verified | 26.43 s | 5.80 s |

The workstation also timed from immediately before Playwright's approval call through visible feedback, including locator overhead. It observed 5.58 / 6.88 s for create, 8.31 s for pause, 8.62 s for resume and 10.20 s for delete.

The console emitted `Server-Timing` and gateway request timing. Pilot emitted dispatch and completion durations under the same request IDs. All values below are milliseconds. Create cells show p50 / p95. Other cells are single observations.

| Segment | Create | Pause | Resume | Delete |
| --- | ---: | ---: | ---: | ---: |
| Gateway dispatch preparation, including queue, registry and ingress | 60.8 / 62.9 | 69.0 | 69.4 | 169.1 |
| Gateway send and reply overhead after subtracting Pilot processing | 265.1 / 1,703.9 | 238.6 | 1,021.1 | 145.3 |
| Pilot receive to runtime dispatch | 5 / 5 | 5 | 5 | 4 |
| Pilot dispatch to completion following runtime response | 1,080 / 1,204 | 13 | 14 | 114 |
| Gateway proposal read before approval | 0 / 0 | 454.1 | 1,298.1 | 331.2 |
| Gateway preflight read during approval | 0 / 0 | 324.0 | 1,520.3 | 347.4 |
| Console verification read via gateway | State in create response | 198.5 | 858.3 | 341.3 |
| Remaining approval response time outside measured gateway hops | 2,954.5 / 3,377.9 | 3,770.7 | 1,337.4 | 3,739.3 |
| Fleet observation | 15,916.9 / 18,997.0 from create click | 9,726.7 to row after returning | 21,496.3 to row after returning | 13,193.6 to instrumented refresh |

The runtime interval includes Pilot's local HTTP exchange. The console residual includes approval processing, non-gateway verification and persistence. Existing timings do not isolate those three contributors. Delete confirmation follows acknowledgment. Its verification GET is outside the approval response's server timing, and the browser measured 3,442 ms from acknowledgment to confirmation. The pause and resume harness measured return-to-row and independently checked runtime state. It did not time the first rendering of the updated Fleet state. [Per-request timing samples](raw/hops.jsonl)

## Direct runtime create to first `node -v`

The client ran on customer-host loopback, using the public runtime HTTP contract, the operate token and the shipped cold `agent` profile. Each sample starts immediately before POST create and ends after reading the successful exec body. The server limit was raised from five to 24 after refusal testing. The shipped profile has a separate per-node limit of 16. The first burst started with 13 active sandboxes. A second burst started with six after verified, independently signed cleanup released ten slots. The server limit for the second burst was 28 and the restored profile limit was 16.

| Run | Success | p50 | p95 | p99 |
| --- | ---: | ---: | ---: | ---: |
| Sequential, ten attempts | 10/10 | 1.477 s | 1.551 s | 1.551 s |
| First concurrent burst, ten attempts | 3/10 | 1.578 s | 1.596 s | 1.596 s |
| Concurrent burst after freeing capacity, ten attempts | 10/10 | 2.065 s | 2.181 s | 2.181 s |

Percentiles include successful samples. The seven first-burst failures were 409s. A full-node follow-up confirmed `capacity_exceeded` with scope `profile` and limit 16. Round 1 measured two direct creates without a first-command interval, at 909 / 962 ms p50 / p95. Round 3 sequential create alone measured 1,059 / 1,100 ms.

## Ranked findings

1. **Fleet remains the longest visible wait.** Create state verified within 4.93 s of browser approval, while the slowest row took 19.0 s from the create click. In the console, update the affected Fleet row from the verified action and measure decision-to-render across lifecycle operations.
2. **The profile cap is independent of the server cap.** The first ten-way burst filled the three slots remaining in the default profile. An attempted in-place change stopped the runtime API with `ProfileChanged("agent")` until the definition was restored. Document profile versioning and show remaining profile capacity before a burst. [Runtime profile guide PR](https://github.com/Lasdw6/Paperplanes/pull/15)
3. **An alpha tag briefly entered the stable release channel.** The workflow created an ordinary release before its flags were corrected. Set prerelease metadata in the publishing step. [Runtime release PR](https://github.com/Lasdw6/Paperplanes/pull/14)
4. **The install path still requires two guides and an attestation-policy restart.** Publish the exact local console setup flags, support workstation-side provenance verification in the Pilot guide, and document the policy switch for an existing installation. [Console setup PR](https://github.com/Lasdw6/pprplanes/pull/4) · [Pilot install PR](https://github.com/Lasdw6/paperplanes-pilot/pull/4)
