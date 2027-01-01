use super::{fixtures::*, *};
use crate::backup::checksum;
use serde_json::{Value, json};

fn changed(path: &str, value: Value) -> Result<SleepRecord, BackupError> {
    let mut record: Value = serde_json::from_slice(RECORD).unwrap();
    *record.pointer_mut(path).unwrap() = value;
    SleepRecord::decode(&folder(), ACCOUNT, &serde_json::to_vec(&record).unwrap())
}

#[test]
fn the_fixture_is_one_finished_copy() {
    let record = record();
    let memory = record.memory.as_ref().unwrap();
    assert_eq!(memory.packs[0].bytes, PACK.len() as u64);
    assert_eq!(memory.packs[0].sha256, checksum(PACK));
    assert_eq!(memory.state.bytes, STATE.len() as u64);
    assert_eq!(memory.state.sha256, checksum(STATE));
    let data = record.encode(&folder(), ACCOUNT).unwrap();
    assert_eq!(
        serde_json::from_slice::<Value>(&data).unwrap(),
        serde_json::from_slice::<Value>(RECORD).unwrap()
    );

    let record = SleepRecord::decode(&folder(), ACCOUNT, RECORD_WITHOUT_MEMORY).unwrap();
    assert_eq!(record.memory, None);

    Released::decode(&folder(), RELEASED).unwrap();
    assert_eq!(Claim::decode(&folder(), CLAIMED).unwrap().claim, CLAIM);
    assert_eq!(Used::decode(&folder(), USED).unwrap().claim, Some(CLAIM));
    let used = Used::decode(&folder(), USED_ON_THE_SERVER).unwrap();
    assert_eq!(used.claim, None);
}

#[test]
fn keys_name_the_sandbox_the_generation_and_the_copy() {
    let base = "sleep/5d3c8f0a-1111-4222-8333-444455556666/3/0b9f7f6e-aaaa-4bbb-8ccc-ddddeeeeffff";
    for (file, name) in [
        (CopyFile::Record, "record.json"),
        (CopyFile::Released, "released.json"),
        (CopyFile::Claim, "claim.json"),
        (CopyFile::Used, "used.json"),
        (CopyFile::State, "state"),
        (CopyFile::Pack(0), "memory/00000"),
        (CopyFile::Pack(123_456), "memory/123456"),
    ] {
        let key = format!("{base}/{name}");
        assert_eq!(folder().key(file), key);
        assert_eq!(CopyFolder::parse(&key), Some((folder(), file)));
    }
    for name in [
        "",
        "record",
        "other.json",
        "memory/",
        "memory/0",
        "memory/-0001",
        "memory/00000/x",
        "record.json/x",
    ] {
        assert_eq!(CopyFolder::parse(&format!("{base}/{name}")), None, "{name}");
    }
    for key in [
        base.replace("/3/", "/0/"),
        base.replace("/3/", "/03/"),
        base.to_uppercase(),
        base.replacen("sleep/", "manifests/", 1),
    ] {
        assert_eq!(CopyFolder::parse(&format!("{key}/record.json")), None);
    }
}

#[test]
fn a_record_of_another_version_or_with_an_unknown_field_is_refused() {
    assert!(changed("/version", json!(1)).is_ok());
    assert_eq!(changed("/version", json!(2)), Err(BackupError::Corrupt));
    for parent in [
        "",
        "/disk",
        "/memory",
        "/memory/needs",
        "/memory/pieces/0",
        "/memory/packs/0",
    ] {
        let mut record: Value = serde_json::from_slice(RECORD).unwrap();
        record.pointer_mut(parent).unwrap()["encryption_key"] = json!("new");
        let data = serde_json::to_vec(&record).unwrap();
        assert_eq!(
            SleepRecord::decode(&folder(), ACCOUNT, &data),
            Err(BackupError::Corrupt),
            "{parent}"
        );
    }
    assert!(changed("/memory/encoding", json!("lz4")).is_err());
}

#[test]
fn a_record_only_counts_in_its_own_folder_and_account() {
    for (field, value) in [
        ("/copy", json!(Uuid::nil())),
        ("/generation", json!(4)),
        ("/disk/source/id", json!(Uuid::nil())),
        ("/disk/account_id", json!("210987654321")),
        ("/disk/account_id", json!(null)),
        ("/host_id", json!("host 1")),
        ("/parked_at_ms", json!(0)),
    ] {
        assert!(changed(field, value).is_err(), "{field}");
    }
}

#[test]
fn every_pack_consists_of_its_pieces_and_nothing_else() {
    let first = record().memory.unwrap().pieces[0].bytes;
    for (field, value) in [
        ("/memory/bytes", json!(0)),
        ("/memory/bytes", json!(8 * MIB)),
        ("/memory/packs/0/bytes", json!(PACK.len() + 1)),
        ("/memory/packs/0/bytes", json!(PACK.len() - 1)),
        ("/memory/packs/0/bytes", json!(PACK_LIMIT + 1)),
        ("/memory/packs/0/sha256", json!("F".repeat(64))),
        ("/memory/packs", json!([])),
        ("/memory/pieces", json!([])),
        ("/memory/pieces/0/offset", json!(1)),
        ("/memory/pieces/1/offset", json!(0)),
        ("/memory/pieces/1/offset", json!(first + 1)),
        ("/memory/pieces/1/bytes", json!(0)),
        ("/memory/pieces/1/index", json!(0)),
        ("/memory/pieces/1/index", json!(3)),
        ("/memory/pieces/1/pack", json!(1)),
        ("/memory/state/bytes", json!(0)),
    ] {
        assert!(changed(field, value).is_err(), "{field}");
    }

    let mut record = record();
    let memory = record.memory.as_mut().unwrap();
    // Memory can be all zero.
    memory.packs.clear();
    memory.pieces.clear();
    assert!(record.encode(&folder(), ACCOUNT).is_ok());
}

#[test]
fn pieces_go_on_in_the_next_pack() {
    let mut record = record();
    let memory = record.memory.as_mut().unwrap();
    let digest = "0".repeat(64);
    memory.packs = [30, 5]
        .map(|bytes| StoredObject {
            bytes,
            sha256: digest.clone(),
        })
        .into();
    memory.pieces = [(0, 0, 0, 10), (1, 0, 10, 20), (2, 1, 0, 5)]
        .map(|(index, pack, offset, bytes)| Piece {
            index,
            pack,
            offset,
            bytes,
            sha256: digest.clone(),
        })
        .into();
    assert!(record.encode(&folder(), ACCOUNT).is_ok());
    record.memory.as_mut().unwrap().pieces.pop();
    assert!(record.encode(&folder(), ACCOUNT).is_err());
}

#[test]
fn a_mark_of_another_copy_or_version_is_refused() {
    let change = |data: &[u8], field: &str, value: Value| {
        let mut mark: Value = serde_json::from_slice(data).unwrap();
        mark[field] = value;
        serde_json::to_vec(&mark).unwrap()
    };
    for (field, value) in [
        ("version", json!(2)),
        ("copy", json!(Uuid::nil())),
        ("host_id", json!("")),
        ("until_ms", json!(1)),
    ] {
        let corrupt = Err(BackupError::Corrupt);
        let data = change(RELEASED, field, value.clone());
        assert_eq!(Released::decode(&folder(), &data).map(drop), corrupt);
        let data = change(CLAIMED, field, value.clone());
        assert_eq!(Claim::decode(&folder(), &data).map(drop), corrupt);
        let data = change(USED, field, value);
        assert_eq!(Used::decode(&folder(), &data).map(drop), corrupt);
    }
}
