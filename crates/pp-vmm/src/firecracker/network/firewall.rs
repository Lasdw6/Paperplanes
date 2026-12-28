//! Compare live rules with the same nft executable's rendering of the intended
//! rules. A disposable network namespace keeps reference rules off the host.
use super::{command_failure, output, retry_startup_check, startup_command};
use serde::Deserialize;
use serde_json::{Map, Value};
use std::{
    collections::BTreeMap,
    io::{self, Write},
    process::{Command, Stdio},
    thread,
};

#[derive(Default)]
pub(super) struct Ruleset(BTreeMap<(String, String), Vec<Object>>);

#[derive(PartialEq, Eq)]
pub(super) struct Object {
    pub(super) kind: String,
    pub(super) fields: Map<String, Value>,
}

#[derive(Deserialize)]
struct Dump {
    nftables: Vec<BTreeMap<String, Value>>,
}

impl Ruleset {
    pub(super) fn parse(bytes: &[u8]) -> io::Result<Self> {
        let dump: Dump = serde_json::from_slice(bytes).map_err(io::Error::other)?;
        let mut tables = BTreeMap::<_, Vec<_>>::new();
        for entry in dump.nftables {
            if entry.len() != 1 {
                return Err(io::Error::other("invalid nft inventory entry"));
            }
            let (kind, value) = entry.into_iter().next().expect("one nft inventory entry");
            if kind == "metainfo" {
                continue;
            }
            let Value::Object(mut fields) = value else {
                return Err(io::Error::other("invalid nft inventory object"));
            };
            let table_field = if kind == "table" { "name" } else { "table" };
            let Some(family) = fields.get("family").and_then(Value::as_str) else {
                return Err(io::Error::other("nft inventory object has no family"));
            };
            let Some(table) = fields.get(table_field).and_then(Value::as_str) else {
                return Err(io::Error::other("nft inventory object has no table"));
            };
            let key = (family.to_owned(), table.to_owned());
            // Handles identify kernel objects, and differ in the reference namespace.
            fields.remove("handle");
            tables.entry(key).or_default().push(Object { kind, fields });
        }
        Ok(Self(tables))
    }

    pub(super) fn read(command: &mut Command, args: &[&str]) -> io::Result<Self> {
        Self::parse(&output(
            command
                .args(["--json", "--stateless", "--numeric-priority"])
                .args(args),
        )?)
    }

    pub(super) fn render(rules: &str) -> io::Result<Self> {
        Self::render_list(rules, &["list", "ruleset"])
    }

    pub(super) fn render_list(rules: &str, args: &[&str]) -> io::Result<Self> {
        // Each attempt creates a disposable network namespace. Only the
        // reference rules are loaded there.
        retry_startup_check(|| Self::render_once(rules, args))
    }

    fn render_once(rules: &str, args: &[&str]) -> io::Result<Self> {
        let mut command = startup_command("unshare");
        command
            .args([
                "--net",
                "--",
                "sh",
                "-ec",
                // nft's "-f -" opens /dev/stdin, which a minimal /dev may lack.
                "nft -f /proc/self/fd/0; exec nft --json --stateless --numeric-priority \"$@\"",
                "sh",
            ])
            .args(args);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?;
        let mut stdin = child.stdin.take().expect("reference nft stdin is piped");
        let output = thread::scope(|scope| {
            let writer = thread::Builder::new()
                .spawn_scoped(scope, move || stdin.write_all(rules.as_bytes()));
            let output = child.wait_with_output()?;
            if !output.status.success() {
                let error = command_failure(&command, &output);
                return Err(io::Error::new(
                    error.kind(),
                    format!("could not render reference nft rules: {error}"),
                ));
            }
            writer?
                .join()
                .map_err(|_| io::Error::other("reference nft writer panicked"))??;
            Ok::<_, io::Error>(output)
        })?;
        Self::parse(&output.stdout)
    }

    pub(super) fn extend(&mut self, other: Self) {
        self.0.extend(other.0);
    }

    pub(super) fn has_table(&self, family: &str, name: &str) -> bool {
        self.0.contains_key(&(family.to_owned(), name.to_owned()))
    }

    pub(super) fn table_names(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0
            .keys()
            .map(|(family, name)| (family.as_str(), name.as_str()))
    }

    pub(super) fn remove_table(&mut self, family: &str, name: &str) -> Option<Vec<Object>> {
        self.0.remove(&(family.to_owned(), name.to_owned()))
    }

    pub(super) fn table_matches(&self, expected: &Self, family: &str, name: &str) -> bool {
        let key = (family.to_owned(), name.to_owned());
        self.0
            .get(&key)
            .zip(expected.0.get(&key))
            .is_some_and(|(actual, expected)| actual == expected)
    }

    pub(super) fn matches(&self, expected: &Self) -> bool {
        !expected.0.is_empty() && self.0 == expected.0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_ignores_handles_but_preserves_rule_order() {
        let input = br#"{"nftables":[{"metainfo":{}},
            {"rule":{"family":"inet","table":"t","handle":3,"expr":[{"drop":null}]}},
            {"rule":{"family":"inet","table":"t","handle":4,"expr":[{"accept":null}]}}]}"#;
        let actual = Ruleset::parse(input).unwrap();
        let equivalent = Ruleset::parse(
            String::from_utf8_lossy(input)
                .replace("\"handle\":3", "\"handle\":22")
                .as_bytes(),
        )
        .unwrap();
        assert!(actual.matches(&equivalent));
        let mut reversed = equivalent;
        reversed.0.values_mut().next().unwrap().reverse();
        assert!(!actual.matches(&reversed));
    }

    #[test]
    fn parse_rejects_malformed_inventory_entries() {
        for input in [
            r#"{"nftables":[{}]}"#,
            r#"{"nftables":[{"table":{},"rule":{}}]}"#,
            r#"{"nftables":[{"table":null}]}"#,
            r#"{"nftables":[{"rule":{"family":"inet"}}]}"#,
            r#"{"nftables":[{"table":{"name":"t"}}]}"#,
        ] {
            assert!(Ruleset::parse(input.as_bytes()).is_err(), "{input}");
        }
    }
}
