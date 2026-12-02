# Self-hosting metrics

## A. Prepare the warm template at startup

The session started from zero tagged resources in `us-east-2`.
One x86 metal Spot Fleet and one on-demand client were provisioned
in 24.5 seconds. The first SSH attempt to the metal host timed out
while it was coming up, and the next attempt succeeded. The temporary
VPC used workstation-only SSH, security-group-scoped HTTPS and automatic
instance termination after four hours.

| Milestone | Elapsed |
| --- | ---: |
| Host preparation, including XFS and token setup | 24 s |
| Released runtime install | 19 s |
| TLS proxy setup | <1 s |
| Metal launch to first successful cold request | about 160 s |
| Source runtime reinstall | 141 s |
| Warm node startup, included in source reinstall | 34.3 s |
| First successful request to the newly installed warm API, after the harness started | 0.21 s |

The two installs used the public setup path and the same profile sizing.
The launch-to-first-exec time includes the runner bootstrap, local SSH
retry and harness setup. The source installer rebuilt the runtime from
the branch and the guest from its pinned image inputs. Its 141 seconds
include dependency setup, source compilation, image creation and warm
snapshot preparation. The installed API started after the node reported
readiness. The baseline and candidate used separate runtime inventories
and profile directories on the same hardware.

The workstation ran one provisioning command, one bootstrap command
with an SSH retry for the metal host, one paired benchmark command and
one teardown command. There were no interactive shell or console steps.
The scripts created an XFS mount entry, a hashed token file, a profile
file and a private TLS proxy configuration. The runner received three
files over SSH, the TLS certificate and the two scoped bearer files.
The private host alias was installed on the runner. Pilot and its
enrollment were outside the direct ComputeSDK measurement.

The prerequisites were KVM, a separate XFS volume, the AWS permissions
and quotas for one metal Spot instance and a small on-demand runner,
outbound internet and a workstation IP for SSH. The warm template
adds startup time. The bundled warmup and service ordering require no
extra setup for a fresh install.
