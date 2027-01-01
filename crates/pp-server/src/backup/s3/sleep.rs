//! Copies of sleeping sandboxes in the backup bucket.

use super::*;

/// Set before the first copy, and never removed. A cleaner that does not see it has no
/// copies to look for and sends no request for them.
const FIELD: &str = "sleep_copies";
const LAYOUT: u64 = 1;

impl Coordination {
    /// Whether the bucket can hold copies. An unknown layout stops a cleanup, because
    /// it could hold disk blocks that only a newer version can protect.
    pub(super) fn has_sleep_copies(&self) -> Result<bool, BackupError> {
        match self.extra.get(FIELD) {
            None => Ok(false),
            Some(layout) if layout.as_u64() == Some(LAYOUT) => Ok(true),
            Some(_) => Err(BackupError::Corrupt),
        }
    }
}

impl S3 {
    /// Tells every cleaner to look for copies. Must succeed before anything is uploaded.
    #[allow(dead_code)]
    pub(in crate::backup) async fn announce_sleep_copies(&self) -> Result<(), BackupError> {
        let key = format!("{}{COORDINATION}", self.prefix);
        if self.read_coordination(&key).await?.0.has_sleep_copies()? {
            return Ok(());
        }
        self.update_coordination(|state| {
            if !state.has_sleep_copies()? {
                state
                    .extra
                    .insert(FIELD.to_owned(), serde_json::json!(LAYOUT));
                // A cleaner that already made its list has to look again.
                state.invalidate_inventory();
            }
            Ok(())
        })
        .await
    }
}
