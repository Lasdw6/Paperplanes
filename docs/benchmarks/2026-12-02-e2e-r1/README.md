# Paperplanes E2E round 1

Run on 2026-12-02 using the published runtime and Pilot `v0.1.0-alpha.1` assets, a fresh Ubuntu 24.04 `c7i.metal-24xl` Spot host, and the local-mode console from PR #3 on a separate Ubuntu `t3.medium`. Playwright used Chromium on Windows through an SSH tunnel and a CDP WebAuthn authenticator with user verification enabled. The runtime stayed on customer-host loopback. Its fleet limit was five and the Pilot policy limit was eight so the sixth create reached runtime admission. The two direct create samples used slots freed by the approved deletes.

See [self-hosting.md](self-hosting.md) for setup effort and time to first sandbox, and [raw/](raw/) for sanitized logs and individual samples.

| Step | Result | Evidence |
| --- | --- | --- |
| 1. Provision and install the release runtime | Pass | Both runtime services active. Health and token-authenticated inventory succeeded. The workstation verified all four runtime artifacts and the checksum file with GitHub attestations. The host independently downloaded and verified the release. |
| 2. Sign in and download enrollment bundle | Pass with workaround | Sign-in succeeded. GitHub onboarding blocked the documented route. Opening the authenticated Settings URL directly enabled the browser enrollment and ZIP download. |
| 3. Install Pilot and provision state | Pass with revised order | Pilot archive passed checksum and attestation verification. Early `init-state` refused to initialize with delete enabled and no key. Checked config and initialized state after passkey import. |
| 4. Enroll a UV-enabled passkey and verify policies | Pass | `hardware` rejected the attestation chain. A fresh registration under `any` succeeded and printed and audited one trust-on-first-use warning. |
| 5. Start and connect Pilot | Pass | Pilot logged an authenticated session 0.33s after the service start request. Settings displayed Connected, version 0.1.0 and a recent heartbeat. |
| 6. Create five `agent` sandboxes, pause and resume | Pass | Five verified create approvals and five rows in account Fleet under **Paperplanes self-hosted** in its Provider column. Pause and resume confirmed the states `paused` and `running` for the same sandbox. |
| 7. Exec and file round trip | Pass | Five HTTP 200 exec responses with exit code zero and Linux 6.1.155. Five file writes returned 204 and reads returned 200 with exact byte matches. |
| 8. Refusals | Pass | Unsigned console delete returned HTTP 400 and all five runtime IDs remained. Direct operate-token delete returned HTTP 403. Direct over-capacity create returned HTTP 409 `capacity_exceeded`. The sixth UI create was marked failed and said **The runtime has reached its sandbox capacity.** |
| 9. Approved deletes | Pass | UI passkey delete made the runtime return HTTP 404 and Fleet fell from five rows to four. The independently signed `pilot:approve` delete returned verified and the runtime returned 404. |
| 10. Force automatic certificate renewal | Skipped | The docs describe automatic renewal and manual rotation. They provide no procedure to trigger automatic renewal early. |
| 11. Teardown | Pass | Both instances terminated and AWS returned zero tagged resources after 10m 40s. |

## Timings

The UI create clock starts at the **Approve with passkey** click and ends when the browser receives and parses the verified action response. The visible Fleet timing starts at **Create sandbox** and ends when the new provider row is observable. That sample excludes the first manually paced action and the fourth action with a timed-out visibility wait. Runtime timings start at the loopback request and end when the body is read. Percentiles use nearest rank, so p95 equals the slowest result in these small samples.

| Measurement | Samples | p50 | p95 |
| --- | ---: | ---: | ---: |
| UI create approval to verified response | 5 | 13.986s | 25.396s |
| UI Create sandbox click to Fleet row | 3 | 30.408s | 56.068s |
| Direct runtime create | 2 | 908.88ms | 961.73ms |
| Runtime `uname -a` after pause/resume exercise | 5 | 5.88ms | 6.11ms |

- **UI pause and resume approval to verified response.** 26.298s and 30.485s, respectively.
- **Passkey delete.** 22.203s from approval click to the first observed runtime 404, 24.691s to the verified response, and 50.477s to four visible Fleet rows. Runtime observation polled every 250ms over a single SSH connection.
- **CLI signer delete.** 26.433s from invoking the local signer to the verified console response. The subsequent runtime read returned 404 and inventory contained three sandboxes.
- **First successful guest exec.** 11m 55s from provisioning start.
- **Console branch validation.** `npm run check` and `npm test` passed in WSL Debian. Vitest passed 207 tests across 30 files.

## Ranked findings and simplifications

1. **A new self-hosted account gets stuck in GitHub onboarding.** The documented local console mode displays an onboarding action that requires a GitHub App it has not provisioned. Let a Pilot-only account proceed to Settings or include a direct Settings link in the guide.
2. **Fleet visibility can lag a verified operation by tens of seconds.** The fifth create verified 25.4s after approval and appeared in Fleet 47.2s after approval. The passkey delete verified at 24.7s but the row count took 50.5s. Measure gateway dispatch, runtime completion, console verification and the next inventory refresh independently. Refresh Fleet for the affected sandbox when the verified decision arrives.
3. **The live release path is spread across three guides.** The runtime guide leads with source build steps, the Pilot guide references an earlier runtime revision, and the Pilot guide still mentions copying an approval-key block before describing file-based enrollment. Put one versioned checklist first, with artifact names, verification commands and the matching console workflow.
4. **Pilot setup order is easy to get wrong.** Initialization refuses a delete-enabled configuration before passkey import. List import, check, initialize and start in one ordered sequence, and document that config checking can also need the running Pilot to release its approval-state lock.
5. **The create dialog offers profiles outside the configured allowlist.** It listed four installed profiles while the Pilot policy allowed only `agent`. Show permitted choices or mark the other profiles unavailable before review.
