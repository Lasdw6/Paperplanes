//! Contract for the Linux Firecracker driver and installer.

use serde::{Deserialize, Serialize};

/// A pinned upstream artifact for the target host architecture.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct FirecrackerRelease {
    pub version: String,
    pub url: String,
    /// Hex-encoded SHA-256 digest of the downloaded artifact.
    pub sha256: String,
}
