//! OpenAPI operations and their wire types.
#![allow(dead_code)] // The operation functions carry documentation only.

use crate::*;
use utoipa::openapi::security::{HttpAuthScheme, HttpBuilder, SecurityScheme};
use utoipa::{Modify, OpenApi};

#[derive(OpenApi)]
#[openapi(
    info(title = "Paperplanes runtime API", version = API_VERSION, description = "Self-hosted sandbox lifecycle and inventory.", license(name = "Apache-2.0")),
    paths(
        health,
        acquire_teardown_fence, renew_teardown_fence, release_teardown_fence, begin_teardown_destroy,
        create_sandbox, create_and_exec, list_sandboxes, get_sandbox, delete_sandbox,
        pause_sandbox, resume_sandbox, exec, read_file, write_file,
        capture_state_snapshot, list_state_snapshots, get_state_snapshot, restore_state_snapshot,
        list_templates, get_template, list_profiles, get_profile, list_nodes, get_node,
    ),
    components(schemas(TeardownFenceAcquire, TeardownFenceToken, TeardownFenceView)),
    modifiers(&BearerAuth),
    security(("runtime_bearer" = []))
)]
struct RuntimeApi;

#[derive(ToSchema)]
#[schema(format = Binary)]
struct FileContent(String);

struct BearerAuth;

impl Modify for BearerAuth {
    fn modify(&self, api: &mut utoipa::openapi::OpenApi) {
        api.components
            .get_or_insert_with(Default::default)
            .add_security_scheme(
                "runtime_bearer",
                SecurityScheme::Http(HttpBuilder::new().scheme(HttpAuthScheme::Bearer).build()),
            );
    }
}

pub fn openapi() -> utoipa::openapi::OpenApi {
    RuntimeApi::openapi()
}

#[utoipa::path(
    get, path = "/v0/healthz", tag = "health",
    operation_id = "getHealth", security(()),
    description = "The HTTP status and status field report runtime availability. The optional recovery object reports the state of background recovery.",
    responses(
        (status = 200, description = "Runtime is available", body = Health),
        (status = 503, description = "Runtime state storage is unavailable or upgrade recovery is degraded", body = Health)
    )
)]
fn health() {}

#[utoipa::path(
    post, path = "/v0/admission/teardown-fence", tag = "admission",
    operation_id = "acquireTeardownFence",
    description = "Acquire a bounded teardown admission fence and return fenced inventory.",
    request_body = TeardownFenceAcquire,
    responses(
        (status = 200, description = "Fence acquired", body = TeardownFenceView),
        (status = 403, description = "Admin scope required", body = ErrorEnvelope),
        (status = 409, description = "Another fence is active or admission is fenced", body = ErrorEnvelope),
    )
)]
fn acquire_teardown_fence() {}

#[utoipa::path(
    put, path = "/v0/admission/teardown-fence", tag = "admission",
    operation_id = "renewTeardownFence",
    description = "Renew an active teardown admission fence lease.",
    request_body = TeardownFenceToken,
    responses(
        (status = 200, description = "Fence renewed", body = TeardownFenceView),
    )
)]
fn renew_teardown_fence() {}

#[utoipa::path(
    delete, path = "/v0/admission/teardown-fence", tag = "admission",
    operation_id = "releaseTeardownFence",
    description = "Release a teardown admission fence before destroy starts.",
    request_body = TeardownFenceToken,
    responses((status = 204, description = "Fence released"), (status = 409, description = "Destroy already started", body = ErrorEnvelope))
)]
fn release_teardown_fence() {}

#[utoipa::path(
    post, path = "/v0/admission/teardown-fence/destroy-started", tag = "admission",
    operation_id = "beginTeardownDestroy",
    description = "Mark Terraform destroy as started so the fence cannot be released.",
    request_body = TeardownFenceToken,
    responses((status = 200, description = "Destroy started under the fence", body = TeardownFenceView))
)]
fn begin_teardown_destroy() {}

#[utoipa::path(
    post, path = "/v0/sandboxes/{sandbox_id}/snapshots", tag = "snapshots",
    operation_id = "captureStateSnapshot",
    description = "Requires admin scope. Captures a crash-consistent disk, then uploads asynchronously. Poll the snapshot ID until complete.",
    params(("sandbox_id" = Uuid, Path)),
    responses(
        (status = 202, description = "Disk captured and export started", body = StateSnapshot),
        (status = 403, description = "Admin token scope required", body = ErrorEnvelope),
        (status = 404, description = "Standalone sandbox not found", body = ErrorEnvelope),
        (status = 410, description = "Sandbox VM exited", body = ErrorEnvelope),
        (status = 501, description = "State backup is disabled", body = ErrorEnvelope),
        (status = 503, description = "Backup is busy or unavailable", body = ErrorEnvelope)
    )
)]
fn capture_state_snapshot() {}

#[utoipa::path(
    get, path = "/v0/snapshots", tag = "snapshots",
    operation_id = "listStateSnapshots",
    description = "Requires admin scope. Lists committed IDs in the configured backup prefix, including snapshots from lost nodes.",
    params(("cursor" = Option<String>, Query, description = "Opaque cursor from the previous page")),
    responses(
        (status = 200, description = "Committed snapshot IDs", body = StateSnapshots),
        (status = 400, description = "Invalid cursor", body = ErrorEnvelope),
        (status = 403, description = "Admin token scope required", body = ErrorEnvelope),
        (status = 501, description = "State backup is disabled", body = ErrorEnvelope),
        (status = 503, description = "Backup is busy or unavailable", body = ErrorEnvelope)
    )
)]
fn list_state_snapshots() {}

#[utoipa::path(
    get, path = "/v0/snapshots/{snapshot_id}", tag = "snapshots",
    operation_id = "getStateSnapshot",
    description = "Requires admin scope. A complete snapshot is readable from any node using the same backup prefix. Pending and failed statuses are temporary and local to the exporting node.",
    params(("snapshot_id" = Uuid, Path)),
    responses(
        (status = 200, description = "Snapshot metadata and export status", body = StateSnapshot),
        (status = 403, description = "Admin token scope required", body = ErrorEnvelope),
        (status = 404, description = "Snapshot not found", body = ErrorEnvelope),
        (status = 501, description = "State backup is disabled", body = ErrorEnvelope),
        (status = 503, description = "Backup is busy or unavailable", body = ErrorEnvelope)
    )
)]
fn get_state_snapshot() {}

#[utoipa::path(
    post, path = "/v0/snapshots/{snapshot_id}/restore", tag = "snapshots",
    operation_id = "restoreStateSnapshot",
    description = "Requires admin scope. Verifies all disk bytes and starts a new sandbox under the installed source profile. The source labels are preserved and the new sandbox has its own ID. This operation does not accept Idempotency-Key.",
    params(("snapshot_id" = Uuid, Path)),
    responses(
        (status = 201, description = "Restored sandbox is ready", body = Sandbox),
        (status = 400, description = "Invalid snapshot ID or unsupported idempotency key", body = ErrorEnvelope),
        (status = 403, description = "Admin token scope required", body = ErrorEnvelope),
        (status = 404, description = "Snapshot or required profile not found", body = ErrorEnvelope),
        (status = 409, description = "Snapshot is incomplete, incompatible or corrupt, or capacity is exhausted", body = ErrorEnvelope),
        (status = 501, description = "State backup is disabled", body = ErrorEnvelope),
        (status = 503, description = "Backup is busy or unavailable", body = ErrorEnvelope)
    )
)]
fn restore_state_snapshot() {}

#[utoipa::path(
    post, path = "/v0/sandboxes", tag = "sandboxes",
    operation_id = "createSandbox",
    description = "Requires operate scope. Capacity conflicts use capacity_exceeded and include the scope, limit and current usage. A host rejection can also identify the binding resource.",
    request_body = CreateSandbox,
    params(("Idempotency-Key" = Option<String>, Header, min_length = 1, max_length = 128,
        description = "1–128 visible ASCII characters. For 24 hours, replay the original 201 for the same request, including after deletion.")),
    responses(
        (status = 201, description = "Sandbox created or original creation replayed", body = Sandbox),
        (status = 400, description = "Invalid request, idempotency key, or profile vCPU count", body = ErrorEnvelope),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 403, description = "Operate token scope required", body = ErrorEnvelope),
        (status = 404, description = "Profile not found", body = ErrorEnvelope),
        (status = 409, description = "Idempotency conflict or capacity exceeded", body = ErrorEnvelope),
        (status = 422, description = "The selected profile requires an image that is not installed on this server (image_not_installed)", body = ErrorEnvelope),
        (status = 429, description = "Sandbox create queue is full", body = ErrorEnvelope, headers(("Retry-After" = u32, description = "Retry delay in seconds"))),
        (status = 503, description = "Runtime state storage is unavailable, the create worker wait expired, the server is still checking its sandbox image or making room (lifecycle_busy), or that image is missing or damaged (image_unusable)", body = ErrorEnvelope, headers(("Retry-After" = Option<u32>, description = "Retry delay in seconds after an expired create wait or while the server is busy"))),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn create_sandbox() {}

#[utoipa::path(
    post, path = "/v0/sandboxes/create-and-exec", tag = "sandboxes",
    operation_id = "createAndExec",
    description = "Requires operate scope. Attempts the command after a new sandbox is ready. Idempotency covers the sandbox request. Replays return the original sandbox and an exec status of replay. The 201 includes the sandbox when exec returns an error. If the VM exit is confirmed during exec, the sandbox state is dead and the exec error code is sandbox_dead. An exec transport error can leave the command outcome unknown. A completed command can have a nonzero exit code.",
    request_body = CreateAndExecRequest,
    params(("Idempotency-Key" = Option<String>, Header, min_length = 1, max_length = 128,
        description = "1-128 visible ASCII characters. Replays the sandbox create for the same profile and labels for 24 hours, including after deletion.")),
    responses(
        (status = 201, description = "Sandbox created or original creation replayed", body = CreateAndExecResult),
        (status = 400, description = "Invalid request, idempotency key, or profile vCPU count", body = ErrorEnvelope),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 403, description = "Operate token scope required", body = ErrorEnvelope),
        (status = 404, description = "Profile not found", body = ErrorEnvelope),
        (status = 409, description = "Idempotency conflict or capacity exceeded", body = ErrorEnvelope),
        (status = 422, description = "The selected profile requires an image that is not installed on this server (image_not_installed)", body = ErrorEnvelope),
        (status = 429, description = "Sandbox create queue is full", body = ErrorEnvelope, headers(("Retry-After" = u32, description = "Retry delay in seconds"))),
        (status = 503, description = "Runtime state storage is unavailable, the create worker wait expired, the server is still checking its sandbox image or making room (lifecycle_busy), or that image is missing or damaged (image_unusable)", body = ErrorEnvelope, headers(("Retry-After" = Option<u32>, description = "Retry delay in seconds after an expired create wait or while the server is busy"))),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn create_and_exec() {}

#[utoipa::path(
    get, path = "/v0/sandboxes", tag = "sandboxes",
    operation_id = "listSandboxes",
    responses(
        (status = 200, description = "Active sandboxes", body = List<Sandbox>),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 503, description = "Runtime state storage is unavailable", body = ErrorEnvelope),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn list_sandboxes() {}

#[utoipa::path(
    get, path = "/v0/sandboxes/{sandbox_id}", tag = "sandboxes",
    operation_id = "getSandbox",
    params(("sandbox_id" = Uuid, Path)),
    responses(
        (status = 200, description = "Sandbox, including terminal state after VM loss", body = Sandbox),
        (status = 400, description = "Invalid sandbox ID", body = ErrorEnvelope),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 404, description = "Sandbox not found", body = ErrorEnvelope),
        (status = 503, description = "Runtime state storage is unavailable", body = ErrorEnvelope),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn get_sandbox() {}

#[utoipa::path(
    delete, path = "/v0/sandboxes/{sandbox_id}", tag = "sandboxes",
    operation_id = "deleteSandbox",
    description = "The local caller must use an admin token. Pilot verifies human approval before issuing this request.",
    params(("sandbox_id" = Uuid, Path)),
    responses(
        (status = 204, description = "Sandbox deleted or already deleted"),
        (status = 400, description = "Invalid sandbox ID", body = ErrorEnvelope),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 403, description = "Admin token scope required", body = ErrorEnvelope),
        (status = 404, description = "Sandbox not found", body = ErrorEnvelope),
        (status = 409, description = "Sandbox is protected, or it is falling asleep, waking up or being backed up", body = ErrorEnvelope, headers(("Retry-After" = Option<u32>, description = "Retry delay in seconds, only when a later try can work"))),
        (status = 503, description = "Runtime state storage is unavailable or delete workers are busy", body = ErrorEnvelope, headers(("Retry-After" = Option<u32>, description = "Retry delay in seconds when workers are busy"))),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn delete_sandbox() {}

#[utoipa::path(
    post, path = "/v0/sandboxes/{sandbox_id}/pause", tag = "sandboxes",
    operation_id = "pauseSandbox",
    params(("sandbox_id" = Uuid, Path)),
    responses(
        (status = 200, description = "Paused sandbox", body = Sandbox),
        (status = 400, description = "Invalid sandbox ID", body = ErrorEnvelope),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 403, description = "Operate token scope required", body = ErrorEnvelope),
        (status = 404, description = "Sandbox not found", body = ErrorEnvelope),
        (status = 409, description = "Sandbox is protected", body = ErrorEnvelope),
        (status = 410, description = "Sandbox VM exited", body = ErrorEnvelope),
        (status = 503, description = "Runtime state storage is unavailable or lifecycle workers are busy", body = ErrorEnvelope, headers(("Retry-After" = Option<u32>, description = "Retry delay in seconds when workers are busy"))),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn pause_sandbox() {}

#[utoipa::path(
    post, path = "/v0/sandboxes/{sandbox_id}/resume", tag = "sandboxes",
    operation_id = "resumeSandbox",
    params(("sandbox_id" = Uuid, Path)),
    responses(
        (status = 200, description = "Running sandbox", body = Sandbox),
        (status = 400, description = "Invalid sandbox ID", body = ErrorEnvelope),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 403, description = "Operate token scope required", body = ErrorEnvelope),
        (status = 404, description = "Sandbox not found", body = ErrorEnvelope),
        (status = 409, description = "Sandbox is protected", body = ErrorEnvelope),
        (status = 410, description = "Sandbox VM exited", body = ErrorEnvelope),
        (status = 503, description = "Runtime state storage is unavailable or lifecycle workers are busy", body = ErrorEnvelope, headers(("Retry-After" = Option<u32>, description = "Retry delay in seconds when workers are busy"))),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn resume_sandbox() {}

#[utoipa::path(
    post, path = "/v0/sandboxes/{sandbox_id}/exec", tag = "sandboxes",
    operation_id = "execSandbox",
    description = "Runs a command inside the guest. Defaults to 30 seconds, up to 300 seconds. Each output stream is retained up to 128 KiB. A timed-out command returns exit code 124. A lost reply can leave the command outcome unknown.",
    params(("sandbox_id" = Uuid, Path)),
    request_body = ExecRequest,
    responses(
        (status = 200, description = "Completed guest command", body = ExecResult),
        (status = 400, description = "Invalid sandbox ID or request", body = ErrorEnvelope),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 403, description = "Operate token scope required", body = ErrorEnvelope),
        (status = 404, description = "Sandbox not found", body = ErrorEnvelope),
        (status = 409, description = "Sandbox is protected, paused, or has reached its guest operation limit", body = ErrorEnvelope),
        (status = 501, description = "Guest commands unavailable on this driver", body = ErrorEnvelope),
        (status = 410, description = "Sandbox VM exit confirmed before or during exec (sandbox_dead)", body = ErrorEnvelope),
        (status = 429, description = "Guest operation queue is full", body = ErrorEnvelope, headers(("Retry-After" = u32, description = "Retry delay in seconds"))),
        (status = 503, description = "Runtime state storage is unavailable or the guest worker wait expired", body = ErrorEnvelope, headers(("Retry-After" = Option<u32>, description = "Retry delay in seconds after an expired guest wait"))),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn exec() {}

#[utoipa::path(
    get, path = "/v0/sandboxes/{sandbox_id}/files", tag = "sandboxes",
    operation_id = "readSandboxFile",
    description = "Reads up to 1 MiB from a regular guest file.",
    params(
        ("sandbox_id" = Uuid, Path),
        ("path" = String, Query, description = "Absolute guest filesystem path")
    ),
    responses(
        (status = 200, description = "File bytes", content_type = "application/octet-stream", body = inline(FileContent)),
        (status = 400, description = "Invalid sandbox ID or path", body = ErrorEnvelope),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 403, description = "Operate token scope required", body = ErrorEnvelope),
        (status = 404, description = "Sandbox or guest file not found", body = ErrorEnvelope),
        (status = 409, description = "Sandbox is protected, paused, or has reached its guest operation limit", body = ErrorEnvelope),
        (status = 501, description = "Guest files unavailable on this driver", body = ErrorEnvelope),
        (status = 410, description = "Sandbox VM exit confirmed before or during the file read (sandbox_dead)", body = ErrorEnvelope),
        (status = 429, description = "Guest operation queue is full", body = ErrorEnvelope, headers(("Retry-After" = u32, description = "Retry delay in seconds"))),
        (status = 503, description = "Runtime state storage is unavailable or the guest worker wait expired", body = ErrorEnvelope, headers(("Retry-After" = Option<u32>, description = "Retry delay in seconds after an expired guest wait"))),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn read_file() {}

#[utoipa::path(
    put, path = "/v0/sandboxes/{sandbox_id}/files", tag = "sandboxes",
    operation_id = "writeSandboxFile",
    description = "Writes up to 1 MiB to a regular guest file.",
    params(
        ("sandbox_id" = Uuid, Path),
        ("path" = String, Query, description = "Absolute guest filesystem path")
    ),
    request_body(content = inline(FileContent), content_type = "application/octet-stream"),
    responses(
        (status = 204, description = "File written"),
        (status = 400, description = "Invalid sandbox ID or path", body = ErrorEnvelope),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 403, description = "Operate token scope required", body = ErrorEnvelope),
        (status = 404, description = "Sandbox not found", body = ErrorEnvelope),
        (status = 409, description = "Sandbox is protected, paused, or has reached its guest operation limit", body = ErrorEnvelope),
        (status = 501, description = "Guest files unavailable on this driver", body = ErrorEnvelope),
        (status = 410, description = "Sandbox VM exit confirmed before or during the file write (sandbox_dead)", body = ErrorEnvelope),
        (status = 429, description = "Guest operation queue is full", body = ErrorEnvelope, headers(("Retry-After" = u32, description = "Retry delay in seconds"))),
        (status = 503, description = "Runtime state storage is unavailable or the guest worker wait expired", body = ErrorEnvelope, headers(("Retry-After" = Option<u32>, description = "Retry delay in seconds after an expired guest wait"))),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn write_file() {}

#[utoipa::path(
    get, path = "/v0/templates", tag = "templates",
    operation_id = "listTemplates",
    responses(
        (status = 200, description = "Available templates", body = List<Template>),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn list_templates() {}

#[utoipa::path(
    get, path = "/v0/templates/{template_id}", tag = "templates",
    operation_id = "getTemplate",
    params(("template_id" = String, Path)),
    responses(
        (status = 200, description = "Template", body = Template),
        (status = 400, description = "Invalid template ID", body = ErrorEnvelope),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 404, description = "Template not found", body = ErrorEnvelope),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn get_template() {}

#[utoipa::path(
    get, path = "/v0/profiles", tag = "profiles",
    operation_id = "listProfiles",
    responses(
        (status = 200, description = "Available profiles", body = List<ProfileInfo>),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn list_profiles() {}

#[utoipa::path(
    get, path = "/v0/profiles/{profile_id}", tag = "profiles",
    operation_id = "getProfile",
    params(("profile_id" = String, Path)),
    responses(
        (status = 200, description = "Profile metadata", body = ProfileInfo),
        (status = 400, description = "Invalid profile ID", body = ErrorEnvelope),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 404, description = "Profile not found", body = ErrorEnvelope),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn get_profile() {}

#[utoipa::path(
    get, path = "/v0/nodes", tag = "nodes",
    operation_id = "listNodes",
    responses(
        (status = 200, description = "Known nodes", body = List<Node>),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn list_nodes() {}

#[utoipa::path(
    get, path = "/v0/nodes/{node_id}", tag = "nodes",
    operation_id = "getNode",
    params(("node_id" = String, Path)),
    responses(
        (status = 200, description = "Node", body = Node),
        (status = 400, description = "Invalid node ID", body = ErrorEnvelope),
        (status = 401, description = "Bearer token required", body = ErrorEnvelope),
        (status = 404, description = "Node not found", body = ErrorEnvelope),
        (status = 500, description = "Internal error", body = ErrorEnvelope)
    )
)]
fn get_node() {}

#[cfg(test)]
mod tests {
    #[test]
    fn checked_in_openapi_matches_wire_types_and_operations() {
        let checked_in = include_str!("../../../contracts/runtime-api/v0/openapi.yaml");
        let generated = super::openapi().to_yaml().unwrap();
        assert_eq!(
            checked_in, generated,
            "regenerate with cargo run --quiet -p pp-api --example export_openapi"
        );
    }
}
