//! One finished copy, as the files in S3. The tests of every step that reads or writes
//! this format use these files, so the steps cannot drift apart.

use super::{CopyFolder, SleepRecord};
use uuid::{Uuid, uuid};

pub(in crate::backup) const ACCOUNT: &str = "123456789012";
pub(in crate::backup) const SANDBOX: Uuid = uuid!("5d3c8f0a-1111-4222-8333-444455556666");
pub(in crate::backup) const COPY: Uuid = uuid!("0b9f7f6e-aaaa-4bbb-8ccc-ddddeeeeffff");
pub(in crate::backup) const CLAIM: Uuid = uuid!("7c6b5a49-3828-4716-8a5b-4c3d2e1f0a9b");
pub(in crate::backup) const GENERATION: u64 = 3;

pub(in crate::backup) const RECORD: &[u8] = include_bytes!("fixtures/record.json");
pub(in crate::backup) const RECORD_WITHOUT_MEMORY: &[u8] =
    include_bytes!("fixtures/record-without-memory.json");
pub(in crate::backup) const RELEASED: &[u8] = include_bytes!("fixtures/released.json");
pub(in crate::backup) const CLAIMED: &[u8] = include_bytes!("fixtures/claim.json");
pub(in crate::backup) const USED: &[u8] = include_bytes!("fixtures/used.json");
pub(in crate::backup) const USED_ON_THE_SERVER: &[u8] =
    include_bytes!("fixtures/used-on-the-server.json");
/// Two pieces of memory, compressed with zstd one after the other.
pub(in crate::backup) const PACK: &[u8] = include_bytes!("fixtures/pack-00000");
pub(in crate::backup) const STATE: &[u8] = include_bytes!("fixtures/state");

pub(in crate::backup) fn folder() -> CopyFolder {
    CopyFolder {
        sandbox: SANDBOX,
        generation: GENERATION.try_into().unwrap(),
        copy: COPY,
    }
}

pub(in crate::backup) fn record() -> SleepRecord {
    SleepRecord::decode(&folder(), ACCOUNT, RECORD).unwrap()
}
