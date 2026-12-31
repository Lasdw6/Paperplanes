# Hosted sandbox types

The lifecycle administrator can use GET and PUT at /hosted/v1/types. Discover
support through the sandbox_types feature and its restore_source_revision
marker. Pilot negotiates both hosted.types.v1 and the existing hosted.backup.v1
capability to relay requests with a saved source revision. The schema and fixtures in this
directory describe both the runtime endpoint and the Pilot operation.

V1 canonical specs use UTF-8 JSON with sorted keys, no insignificant whitespace
and integer numbers. The revision is the SHA-256 digest in lowercase hexadecimal
with the sha256- prefix. All v1 keys are required. Sandboxes of a
v1 type never sleep. [The second spec](../v2/README.md) has sleep settings.
Enrollment continues to supply the original Agent profile and revision.
Its stop and offer requests use baseline: true and omit the spec.

The runtime checks type, version, image and node limits. Managed installations
also check the host's configured and effective internet switch. For widening
internet access, the runtime verifies the original signed manifest against the
current owner passkeys in the root-managed host operations file. The runtime
node reads those pins for each required approval, including on installs that
upgrade only the binaries. The runtime stores the last accepted Blocked version
and compares it with future approvals. Missing or invalid owner pins leave
approval unavailable. A server that has not received a close can still accept
an older valid approval. To block access on that server immediately, turn off
its server internet switch. To stop a passkey from authorizing future type
changes on that server, remove it from the server's passkey pins.

Managed nodes read the committed switch and the nftables table under a shared
read-only lock. An unreadable or contended check returns the retryable
type_internet_check_failed, as does a temporary opening trial. A confirmed Off
switch returns type_internet_disabled.

The local catalog keeps historical versions for restore. New creates check the
offered version, while a restore can request the saved revision. If that revision
is absent, install it with retain_only before restoring. A prior Open approval
predating the last close cannot authorize a restore. Backup manifests bind
versioned snapshots to the public type and revision alongside image and disk
compatibility. An owner can explicitly choose the current revision of the same
type by passing the backup's source.profile_revision and the desired current
create.profile_revision. This also works when the type is stopped. The runtime
records both revisions and the snapshot ID. The restore is a disk boot using the
current type's settings. V1 requires a matching disk size. The standalone catalog and manager canary use installed profiles.

Migration 0014 adds the type catalog without creating types or editing sandbox
records. Upgrade a hosted server using the supported rolling or drained path for
schema changes. An older runtime binary rejects a database migrated to 0014.
Recovery to an older release requires its compatible database backup.

The ignored Firecracker tests use the existing isolated warm-pool fixture
variables PP_WARM_POOL_TEST_DIR, PP_WARM_POOL_TEST_JAILER and
PP_WARM_POOL_TEST_FIRECRACKER. The fixture must use the standard guest image,
2 or more logical CPUs and enough memory and storage for the Browser preset.
The egress tests need a working IPv4 route from the open control sandbox to
1.1.1.1:443. Run the tests serially on the KVM host.

    cargo test -p pp-server --test hosted_types_kvm -- --ignored --test-threads=1 --skip approved_open_type_obeys_the_real_server_switch

Run approved_open_type_obeys_the_real_server_switch only in an isolated mount
and network fixture with the real guest-access helper, a locally built Pilot
binary, and the owner pins from hosted-types.fixtures.json installed. Set
PP_TEST_ISOLATED_TYPE_SWITCH=1 in that fixture.

The two ignored pinned-approval tests require PP_TEST_PILOT_BIN to point to a
locally built Pilot binary. They invoke the same verifier used by the node.

    PP_TEST_PILOT_BIN=/absolute/path/to/paperplanes-pilot cargo test -p pp-server --lib hosted::types:: -- --ignored

To exercise the shipped systemd node restrictions and the real switch on an
isolated Linux host, build the library test with cargo test -p pp-server --lib
--no-run and pass the reported test executable to install/test-sandbox-type-internet.sh
as root. The test uses a separate network namespace and fixture-mounted paths.

Pilot exposes runtime.hosted.type_list under hosted.types.v1. This operation
reads the current catalog and returns at most 201 active and stopped records
sorted by type_id. Each record includes type_id, version, revision and active,
plus baseline for an explicit enrolled Agent baseline.

If all saved revisions are protected, stopping an existing type still records
the new stop version and makes that type inactive. The put acknowledges the
requested revision for compatibility. Type list reports the revision actually
stored on the server. A retry of that stop version is safe. The unsaved revision
is unavailable for create and restore until it is installed by a later request.
