use serde_json::{Value, json};
use std::{
    fs::{self, File},
    io,
    path::Path,
    process::Command,
};

const SCRIPT: &str = "/usr/local/sbin/paperplanes-sandbox-internet";
const DROPIN: &str = "/etc/systemd/system/paperplanes-node.service.d/30-managed-guest-access.conf";
const MODE: &str = "/var/lib/paperplanes-bootstrap/sandbox-internet";
const LOCK: &str = "/run/paperplanes-guest-access.lock";
const TABLE: &str = "paperplanes_guest_access";

// Mirrors the private-network rule in deploy/terraform/aws/host/sandbox-internet.sh.
const BLOCKED_IPV4: &[&str] = &[
    "0.0.0.0/8",
    "10.0.0.0/8",
    "100.64.0.0/10",
    "127.0.0.0/8",
    "169.254.0.0/16",
    "172.16.0.0/12",
    "192.0.0.0/24",
    "192.0.2.0/24",
    "192.88.99.0/24",
    "192.168.0.0/16",
    "198.18.0.0/15",
    "198.51.100.0/24",
    "203.0.113.0/24",
    "224.0.0.0/3",
];

pub(super) fn enabled() -> io::Result<bool> {
    for path in [SCRIPT, DROPIN, MODE] {
        if Path::new(path).try_exists()? {
            return managed_enabled(Path::new(MODE), Path::new(LOCK));
        }
    }
    // Unmanaged nodes still enforce the sandbox's egress policy.
    Ok(true)
}

fn managed_enabled(mode_path: &Path, lock_path: &Path) -> io::Result<bool> {
    // The host helper holds the exclusive lock through both the nft update and
    // the durable mode write. A shared lock works with ProtectSystem=strict.
    let _lock = File::open(lock_path)?;
    _lock.try_lock_shared()?;
    let committed_on = match fs::read_to_string(mode_path).as_deref() {
        Ok(mode) if mode.trim_end() == "on" => true,
        Ok(mode) if mode.trim_end() == "off" => false,
        Err(error) if error.kind() == io::ErrorKind::NotFound => false,
        _ => {
            return Err(io::Error::other(
                "could not read the committed guest access mode",
            ));
        }
    };
    // Read all chains, rules and sets in one kernel dump. In particular, do
    // not mistake a temporary trial or a partially installed table for On.
    let output = Command::new("/usr/bin/timeout")
        .args([
            "--kill-after=1s",
            "3s",
            "/usr/sbin/nft",
            "-j",
            "list",
            "table",
            "inet",
            TABLE,
        ])
        .output()?;
    if !output.status.success() {
        return Err(io::Error::other(format!(
            "could not read the guest access firewall ({})",
            output.status
        )));
    }
    let ruleset = serde_json::from_slice(&output.stdout)?;
    match policy(&ruleset)? {
        Policy::Open if committed_on => Ok(true),
        Policy::Closed => Ok(false),
        Policy::Trial => Err(io::Error::other("guest access trial has not committed")),
        Policy::Open => Err(io::Error::other(
            "guest access firewall is open without a committed mode",
        )),
    }
}

#[derive(Debug, PartialEq, Eq)]
enum Policy {
    Open,
    Closed,
    Trial,
}

fn policy(ruleset: &Value) -> io::Result<Policy> {
    let invalid = || io::Error::other("guest access firewall is missing or unexpected");
    let entries = ruleset["nftables"].as_array().ok_or_else(invalid)?;
    let table_present = entries
        .iter()
        .any(|entry| entry["table"]["name"] == TABLE && entry["table"]["family"] == "inet");
    let mut chains: Vec<_> = entries
        .iter()
        .filter_map(|entry| entry.get("chain"))
        .collect();
    chains.sort_unstable_by_key(|chain| chain["name"].as_str().unwrap_or_default());
    if !table_present
        || chains.len() != 3
        || chains
            .iter()
            .zip([
                ("forwarding", "forward", -40),
                ("host_input", "input", -35),
                ("private_networks", "forward", -35),
            ])
            .any(|(chain, (name, hook, priority))| {
                chain["family"] != "inet"
                    || chain["table"] != TABLE
                    || chain["name"] != name
                    || chain["hook"] != hook
                    || chain["prio"] != priority
                    || chain["type"] != "filter"
                    || chain["policy"] != "accept"
            })
    {
        return Err(invalid());
    }

    let interface = |key| json!({"match":{"left":{"meta":{"key":key}},"op":"==","right":"ppv*"}});
    let guest = interface("iifname");
    let drop = json!({"drop":null});
    let private_ranges: Vec<_> = BLOCKED_IPV4
        .iter()
        .map(|cidr| {
            let (address, bits) = cidr.split_once('/').expect("IPv4 prefix");
            json!({"prefix":{"addr":address,"len":bits.parse::<u32>().expect("prefix length")}})
        })
        .collect();
    let rules = |chain| {
        entries
            .iter()
            .filter_map(|entry| entry.get("rule"))
            .filter(move |rule| rule["chain"] == chain)
            .map(|rule| rule["expr"].clone())
            .collect::<Vec<_>>()
    };
    let private = rules("private_networks");
    let private_valid = [json!(["tcp","udp"]), json!([6,17])].iter().any(|protocols| {
        private == [
            json!([guest,{"match":{"left":{"meta":{"key":"nfproto"}},"op":"!=","right":"ipv4"}},drop]),
            json!([guest,{"match":{"left":{"payload":{"protocol":"ip","field":"daddr"}},"op":"==","right":{"set":private_ranges}}},drop]),
            json!([guest,{"match":{"left":{"meta":{"key":"l4proto"}},"op":"==","right":{"set":protocols}}},
                {"match":{"left":{"payload":{"protocol":"th","field":"dport"}},"op":"==","right":25}},drop]),
        ]
    });
    if !private_valid || rules("host_input") != [json!([guest, drop])] {
        return Err(invalid());
    }
    let forwarding = rules("forwarding")
        .into_iter()
        .map(|rule| {
            rule.as_array()
                .map(|expressions| {
                    expressions
                        .iter()
                        .filter(|expression| expression.get("counter").is_none())
                        .cloned()
                        .collect::<Vec<_>>()
                })
                .ok_or_else(invalid)
        })
        .collect::<io::Result<Vec<_>>>()?;
    let peer = interface("oifname");
    let closed = [vec![guest.clone(), drop.clone()], vec![peer.clone(), drop]];
    let trial = |interface: Value| {
        vec![
            interface,
            json!({"match":{"left":{"meta":{"key":"nfproto"}},"op":"==","right":"@open_trial"}}),
            json!({"return":null}),
        ]
    };
    if forwarding.is_empty() {
        Ok(Policy::Open)
    } else if forwarding == closed {
        Ok(Policy::Closed)
    } else if forwarding
        == [
            trial(guest),
            trial(peer),
            closed[0].clone(),
            closed[1].clone(),
        ]
    {
        Ok(Policy::Trial)
    } else {
        Err(invalid())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "run install/test-sandbox-type-internet.sh with the pp-server lib test binary as root"]
    fn managed_type_switch_under_the_shipped_node_sandbox() {
        use crate::runtime::{Runtime, RuntimeError, sandbox_types::TypeError};
        use std::num::NonZeroU32;

        let expected =
            std::env::var("PP_TEST_MANAGED_TYPE_SWITCH").expect("isolated switch fixture");
        assert!(
            fs::OpenOptions::new().write(true).open(LOCK).is_err(),
            "the test must leave the guest access lock read-only"
        );
        let evidence = enabled();
        match expected.as_str() {
            "on" => assert!(matches!(evidence, Ok(true)), "{evidence:?}"),
            "off" => assert!(matches!(evidence, Ok(false)), "{evidence:?}"),
            "busy" => assert_eq!(evidence.unwrap_err().kind(), io::ErrorKind::WouldBlock),
            "trial" | "missing" => assert!(evidence.is_err()),
            _ => panic!("invalid test scenario {expected}"),
        }

        let fixture: Value = serde_json::from_str(include_str!(
            "../../../../contracts/runtime-api/sandbox-types/v1/hosted-types.fixtures.json"
        ))
        .unwrap();
        let enrollment = serde_json::from_value(json!({
            "account_id":"test-account","host_id":"test-host",
            "data_origin":"https://test-host.example.test","trust_root_id":"test-root",
            "profiles":{"agent":{"revision":"enrolled-agent-r1",
                "lease":{"default_seconds":1800,"maximum_seconds":86400}}}
        }))
        .unwrap();
        let runtime = Runtime::new(
            pp_store::Store::in_memory("hosted-type-check").unwrap(),
            &pp_profile::built_in_profiles().unwrap(),
            None,
            NonZeroU32::new(8).unwrap(),
        )
        .unwrap();
        runtime.pin_hosted(&enrollment).unwrap();
        let result = runtime.put_hosted_type(
            &enrollment,
            serde_json::from_value(fixture["runtime_put_open"].clone()).unwrap(),
            |_, _| Err(TypeError::ApprovalRequired),
        );
        assert!(
            matches!(
                (expected.as_str(), result.as_ref().err()),
                (
                    "on",
                    Some(RuntimeError::SandboxType(TypeError::ApprovalRequired))
                ) | (
                    "off",
                    Some(RuntimeError::SandboxType(TypeError::InternetDisabled))
                ) | (
                    "trial" | "busy" | "missing",
                    Some(RuntimeError::SandboxType(TypeError::InternetCheckFailed))
                )
            ),
            "switch state {expected}, runtime returned {:?}",
            result.err()
        );
    }
}
