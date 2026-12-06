# SDK migration fixtures v1

[compatibility.json](compatibility.json) is the runtime-owned input for a
deterministic migration generator. Pin it to a reviewed runtime revision.

- Select a row by `provider`, `language`, imported `package` and, for Daytona,
  `api`. `source_sdk_version` pins the reference SDK release. Symbols describe
  resolved APIs, so an import alias is eligible only when its binding is known.
  Unrecognized calls and options use `default_status`.
- Each row lists `operations` by stable operation ID. `report-only` entries
  identify gaps with a stable `reason`. `conditional` entries require the
  guards named in the matching top-level operation. The generator also needs
  evidence for argument types, units, return-value usage and the approved
  profile mapping. If evidence is missing, report the call for review.
- `selector`, argument order, timeout units and rejected options describe the
  supported shapes. Use a lossless integer unit conversion within destination
  limits. Keep command execution and lease clocks separate. The E2B lease setter
  is duration-from-now. Translate to an absolute UTC expiry with a fresh ETag
  only when the target profile allows it. Daytona's idle timers and port URLs
  are report-only. Daytona's SDK create wait timeout is a request deadline.
- `smoke` defines the shared executable destination scenario for the four rows.
  Tests exercise the translated lifecycle and data behavior in both SDKs and
  assert report-only handling. They use synthetic source shapes and local
  credentials and require no incumbent provider account.

See the public references for the source signatures and behavior.

- [E2B TypeScript SDK](https://e2b.dev/docs/sdk-reference/js-sdk/v2.0.0/sandbox) and [E2B Python SDK](https://e2b.dev/docs/sdk-reference/python-sdk/v2.0.0/sandbox_sync)
- [Daytona TypeScript v0 SDK](https://www.daytona.io/docs/en/typescript-sdk/) and [Daytona Python v0 SDK](https://www.daytona.io/docs/en/python-sdk/sync/daytona/)

Run `npm test` in `packages/sdk` after installing the Python SDK. To use an
installed runtime and its Firecracker node on a disposable Linux host, install
the release and then run the same fixture with `PP_SDK_LIVE=1` and
`PP_SDK_RUNTIME` set to the installed `paperplanes` binary. The fixture uses
loopback TLS, an isolated runtime database and independently generated test
credentials. It creates and explicitly deletes its own test sandboxes.
