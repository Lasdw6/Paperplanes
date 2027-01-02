//! A sleeping sandbox goes to the backup storage and comes back, with the real program for
//! the server and the node, a real VM, and a local S3-compatible server. The test may kill
//! the program and the storage at any moment.
//!
//! Besides the warm pool fixture it needs `PP_TEST_RUNTIME`, the `paperplanes` program, and
//! `PP_TEST_MINIO`. A sandbox has to sleep for five minutes before it may leave, so one run
//! takes almost half an hour. Every sandbox starts from the warm template, as on a real
//! server, so its VM and its folder have another ID than the sandbox.
#![cfg(target_os = "linux")]

use base64::{Engine, engine::general_purpose::URL_SAFE_NO_PAD as B64};
use ring::{
    rand::SystemRandom,
    signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair},
};
use serde_json::{Value, json};
use std::{
    collections::BTreeMap,
    env, fs,
    io::{Read, Write},
    net::TcpStream,
    os::{fd::OwnedFd, unix::fs::MetadataExt, unix::net::UnixListener},
    path::{Path, PathBuf},
    process::{Child, Command, Stdio},
    time::{Duration, Instant},
};
use uuid::Uuid;

const STANDALONE: &str = "127.0.0.1:18080";
const MANAGEMENT: &str = "127.0.0.1:18081";
const DATA: &str = "127.0.0.1:18082";
const STORAGE: &str = "127.0.0.1:18083";
const ORIGIN: &str = "https://host.example.test";
const ACCOUNT: &str = "test-account";
const MIB: u64 = 1024 * 1024;
/// Five minutes of sleep, then one copy after the other, with pauses after a kill.
const LEAVES_WITHIN: Duration = Duration::from_secs(15 * 60);

fn required(name: &str) -> PathBuf {
    PathBuf::from(env::var_os(name).unwrap_or_else(|| panic!("{name} is not set")))
}

fn now() -> u64 {
    pp_vmm::unix_millis().unwrap()
}

fn until<T>(what: &str, time: Duration, mut look: impl FnMut() -> Option<T>) -> T {
    let deadline = Instant::now() + time;
    loop {
        if let Some(found) = look() {
            return found;
        }
        assert!(Instant::now() < deadline, "waited too long: {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

struct Key(EcdsaKeyPair, Vec<u8>);

impl Key {
    fn new() -> Self {
        let (random, kind) = (SystemRandom::new(), &ECDSA_P256_SHA256_FIXED_SIGNING);
        let pkcs8 = EcdsaKeyPair::generate_pkcs8(kind, &random).unwrap();
        let key = EcdsaKeyPair::from_pkcs8(kind, pkcs8.as_ref(), &random).unwrap();
        Self(key, pkcs8.as_ref().to_vec())
    }

    fn jwk(&self) -> Value {
        let point = self.0.public_key().as_ref();
        json!({"kty": "EC", "crv": "P-256",
            "x": B64.encode(&point[1..33]), "y": B64.encode(&point[33..])})
    }

    fn thumbprint(&self) -> String {
        let jwk = self.jwk();
        digest(&format!(
            r#"{{"crv":"P-256","kty":"EC","x":{},"y":{}}}"#,
            jwk["x"], jwk["y"]
        ))
    }

    fn sign(&self, head: &Value, claims: &Value) -> String {
        let (head, claims) = (head.to_string(), claims.to_string());
        let input = format!("{}.{}", B64.encode(head), B64.encode(claims));
        let signature = self.0.sign(&SystemRandom::new(), input.as_bytes()).unwrap();
        format!("{input}.{}", B64.encode(signature.as_ref()))
    }
}

fn digest(text: &str) -> String {
    B64.encode(ring::digest::digest(&ring::digest::SHA256, text.as_bytes()))
}

fn call(
    address: &str,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
    body: &Value,
) -> (u16, Value) {
    let mut stream = TcpStream::connect(address).unwrap();
    stream
        .set_read_timeout(Some(Duration::from_secs(180)))
        .unwrap();
    let body = body.to_string();
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nhost: localhost\r\nconnection: close\r\n\
         content-type: application/json\r\ncontent-length: {}\r\n",
        body.len()
    );
    for (name, value) in headers {
        head += &format!("{name}: {value}\r\n");
    }
    let _ = stream.write_all(format!("{head}\r\n{body}").as_bytes());
    let mut answer = Vec::new();
    // A killed server ends the connection in the middle.
    let _ = stream.read_to_end(&mut answer);
    let answer = String::from_utf8_lossy(&answer);
    let Some((head, body)) = answer.split_once("\r\n\r\n") else {
        return (0, Value::Null);
    };
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, serde_json::from_str(body).unwrap_or(Value::Null))
}

fn kill(child: &mut Child) {
    child.kill().unwrap();
    child.wait().unwrap();
}

struct Sandbox {
    target: Value,
    id: String,
    /// What the guest answers to `PRINT`.
    contents: String,
}

/// A hash of a file that is only in memory, one of a file on the disk, and the boot.
const PRINT: &str = "sha256sum /dev/shm/only-memory /root/on-disk | cut -c1-64; \
                     cat /proc/sys/kernel/random/boot_id";
const FILL: &str = "dd if=/dev/urandom of=/dev/shm/only-memory bs=1M count=64 2>&1 && \
                    dd if=/dev/urandom of=/root/on-disk bs=1M count=64 2>&1 && sync";

struct Host {
    name: &'static str,
    node: Child,
    server: Child,
    storage: Child,
    session: Key,
    client: Key,
    signer: Key,
    root: Key,
    /// The key that new sandboxes belong to.
    customer: &'static str,
    directory: PathBuf,
    work: tempfile::TempDir,
    /// The files of servers that are off. The storage has its files in the first one.
    off: Vec<tempfile::TempDir>,
}

impl Drop for Host {
    fn drop(&mut self) {
        for child in [&mut self.server, &mut self.node, &mut self.storage] {
            let _ = child.kill();
            let _ = child.wait();
        }
        // A failed test leaves its VMs to the outer process namespace.
    }
}

/// The files that an install makes.
fn prepare(path: &Path, name: &str, root: &Key, session: &Key) {
    for folder in ["db", "state", "profiles"] {
        fs::create_dir_all(path.join(folder)).unwrap();
    }
    let write = |file: &str, bytes: &[u8]| fs::write(path.join(file), bytes).unwrap();
    for token in ["standalone", "lifecycle", "delete", "signers", "operator"] {
        let hash = ring::digest::digest(&ring::digest::SHA256, token.as_bytes());
        let hash: String = hash.as_ref().iter().map(|b| format!("{b:02x}")).collect();
        let scope = json!([{"sha256": hash, "scope": "admin"}]).to_string();
        write(token, scope.as_bytes());
    }
    write("node", b"kvm-sleep-storage-node");
    write("session", &session.1);
    let mut agent = pp_profile::built_in_profiles()
        .unwrap()
        .into_iter()
        .find(|profile| profile.id == "agent")
        .unwrap();
    agent.resources.memory_mb = 256_u32.try_into().unwrap();
    agent.admission.max_per_node = 10_u32.try_into().unwrap();
    agent.start = pp_profile::StartMode::Warm {
        pool_size: Some(1),
        warmup: Vec::new(),
    };
    write("profiles/agent.json", &serde_json::to_vec(&agent).unwrap());
    let config = json!({
        "management_bind": MANAGEMENT, "data_bind": DATA,
        "enrollment": {
            "account_id": ACCOUNT, "host_id": name, "data_origin": ORIGIN,
            "trust_root_id": "root",
            "profiles": {"agent": {"revision": "rev-1",
                "lease": {"default_seconds": 7200, "maximum_seconds": 86400}}}
        },
        "bootstrap_issuer": "https://paperplanes.sh", "root_public_jwk": root.jwk(),
        "session_issuer": ORIGIN, "session_kid": "local-session",
        "session_key_file": "session", "lifecycle_token_file": "lifecycle",
        "customer_delete_token_file": "delete", "trust_admin_token_file": "signers",
        "local_operator_token_file": "operator"
    });
    write("hosted.json", config.to_string().as_bytes());
}

impl Host {
    fn start() -> Self {
        let directory = required("PP_WARM_POOL_TEST_DIR");
        let work = tempfile::Builder::new()
            .prefix("ss-")
            .tempdir_in(&directory)
            .unwrap();
        let path = work.path();
        let (root, session) = (Key::new(), Key::new());
        fs::create_dir_all(path.join("storage/test-bucket")).unwrap();
        let key = B64.encode([7; 32]).replace('-', "+").replace('_', "/") + "=";
        fs::write(
            path.join("storage-key"),
            format!("paperplanes-test:{key}").as_bytes(),
        )
        .unwrap();
        prepare(path, "host", &root, &session);
        let storage = start_storage(path);
        let node = start_node(&directory, path, "host");
        let host = Self {
            name: "host",
            server: start_server(path),
            node,
            storage,
            session,
            client: Key::new(),
            signer: Key::new(),
            root,
            customer: "customer",
            directory,
            work,
            off: Vec::new(),
        };
        host.enroll();
        host
    }

    fn enroll(&self) {
        let set = signer_set(&self.root, &self.signer);
        self.ok("PUT", "signer-set", json!({"signed_set": set}));
        let policy = json!({"enabled": true, "idle_seconds": 3600, "allow_background": true,
            "allow_connections": false, "max_sleep_seconds": 86400});
        let policy = json!({"profile_id": "agent", "policy": policy});
        self.ok("PUT", "sleep-policy", policy);
    }

    /// Goes on as another server with an empty disk, which only shares the storage. Two
    /// nodes can't run on one machine, so the first server is off from now on.
    fn becomes(&mut self, name: &'static str) {
        self.power_off();
        let first = self.directory.clone();
        // Its sandbox disks need another file system than its database, as in an install.
        self.directory = first.join("s/2");
        let (assets, images) = (
            self.directory.join("assets"),
            self.directory.join("s/base-images"),
        );
        fs::create_dir_all(&assets).unwrap();
        fs::create_dir_all(&images).unwrap();
        let image = fs::canonicalize(first.join("assets/agent-rootfs.ext4")).unwrap();
        let copy = images.join(image.file_name().unwrap());
        fs::copy(&image, &copy).unwrap();
        std::os::unix::fs::symlink(&copy, assets.join("agent-rootfs.ext4")).unwrap();
        for file in ["agent-rootfs.pp-guest", "linux-x86_64.vmlinux"] {
            fs::copy(first.join("assets").join(file), assets.join(file)).unwrap();
        }
        let work = tempfile::Builder::new()
            .prefix("ss-")
            .tempdir_in(&first)
            .unwrap();
        prepare(work.path(), name, &self.root, &self.session);
        self.name = name;
        self.off.push(std::mem::replace(&mut self.work, work));
        self.restart();
        self.enroll();
    }

    /// No process, network or lock of the program outlives this, and the next start sees
    /// another boot.
    fn power_off(&mut self) {
        kill(&mut self.server);
        kill(&mut self.node);
        let vms = Path::new("/sys/fs/cgroup/paperplanes-vms");
        for vm in fs::read_dir(vms).into_iter().flatten().flatten() {
            if vm.path().is_dir() {
                fs::write(vm.path().join("cgroup.kill"), "1").unwrap();
                until("the end of a VM", Duration::from_secs(30), || {
                    fs::remove_dir(vm.path()).ok()
                });
            }
        }
        let run = |command: &str| {
            let done = Command::new("sh").args(["-c", command]).status().unwrap();
            assert!(done.success(), "{command}");
        };
        run("nft flush ruleset");
        run("for n in $(ip netns list | cut -d' ' -f1 | grep -v ^peer); do ip netns del $n; done");
        run("rm -rf /run/paperplanes*");
        // Only the program in this mount namespace sees it.
        let boot = self.work.path().join("boot-id");
        fs::write(&boot, format!("{}\n", Uuid::new_v4())).unwrap();
        run(&format!(
            "mount --bind {} /proc/sys/kernel/random/boot_id",
            boot.display()
        ));
    }

    /// As after a crash of the whole program. No VM runs at that time.
    fn kill(&mut self) {
        kill(&mut self.node);
        kill(&mut self.server);
    }

    fn restart(&mut self) {
        self.node = start_node(&self.directory, self.work.path(), self.name);
        self.server = start_server(self.work.path());
    }

    fn manage(&self, method: &str, path: &str, mut body: Value) -> (u16, Value) {
        let bearer = match path {
            "sandboxes/delete" => "Bearer delete",
            "signer-set" => "Bearer signers",
            _ => "Bearer lifecycle",
        };
        if ["target", "attempt", "create", "signed_order"]
            .iter()
            .all(|name| body[name].is_null())
            && method != "GET"
        {
            body["account_id"] = json!(ACCOUNT);
            body["host_id"] = json!(self.name);
        }
        let path = format!("/hosted/v1/{path}");
        call(
            MANAGEMENT,
            method,
            &path,
            &[("authorization", bearer)],
            &body,
        )
    }

    fn ok(&self, method: &str, path: &str, body: Value) -> Value {
        let (status, answer) = self.manage(method, path, body);
        assert_eq!(status, 200, "{path}: {answer}");
        answer
    }

    fn run(&self, sandbox: &Value, command: &str) -> String {
        let (status, answer) = self.exec(sandbox, command);
        assert_eq!(status, 200, "{answer}");
        assert_eq!(answer["exit_code"], 0, "{answer}");
        answer["stdout"].as_str().unwrap().to_owned()
    }

    fn exec(&self, sandbox: &Value, command: &str) -> (u16, Value) {
        let id = sandbox["sandbox_id"].as_str().unwrap();
        let seconds = now() / 1000;
        let token = self.session.sign(
            &json!({"alg": "ES256", "typ": "pp-session+jwt", "kid": "local-session"}),
            &json!({"iss": ORIGIN, "aud": "paperplanes.runtime.data.v1", "account_id": ACCOUNT,
                "host_id": self.name, "sub": id, "generation": sandbox["generation"],
                "operations": ["exec"], "cnf": {"jkt": self.client.thumbprint()},
                "grant_id": fs::read_to_string(self.grant(id)).unwrap(), "jti": Uuid::new_v4(), "iat": seconds,
                "nbf": seconds, "exp": seconds + 60}),
        );
        let path = format!("/data/v1/sandboxes/{id}/exec");
        let proof = self.client.sign(
            &json!({"typ": "dpop+jwt", "alg": "ES256", "jwk": self.client.jwk()}),
            &json!({"jti": Uuid::new_v4(), "htm": "POST", "htu": format!("{ORIGIN}{path}"),
                "iat": seconds, "ath": digest(&token)}),
        );
        call(
            DATA,
            "POST",
            &path,
            &[
                ("authorization", &format!("DPoP {token}")),
                ("dpop", &proof),
            ],
            &json!({"argv": ["bash", "-c", command], "timeout_ms": 60_000}),
        )
    }

    /// A new sandbox, or one with the disk of a backup.
    fn create(&self, backup: Option<Value>) -> Value {
        // The image is still being checked right after a start.
        until("a new sandbox", Duration::from_secs(90), || {
            let (id, grant) = (Uuid::new_v4(), Uuid::new_v4());
            let binding = json!({"grant_id": grant, "originating_key_id": self.customer,
                "client_key_thumbprint": self.client.thumbprint(), "operations": ["exec"]});
            let create = json!({
                "attempt": {"account_id": ACCOUNT, "host_id": self.name, "attempt_key": id,
                    "operation_id": id}, "budget": budget(), "profile_id": "agent",
                "profile_revision": "rev-1", "metadata": {}, "binding": binding});
            let (_, answer) = match &backup {
                None => self.manage("POST", "sandboxes", create),
                Some(source) => {
                    let restore = json!({"create": create, "source": source});
                    self.manage("POST", "snapshots/restore", restore)
                }
            };
            if answer["state"] != "ready" {
                eprintln!("not created yet: {answer}");
                std::thread::sleep(Duration::from_secs(1));
                return None;
            }
            let target = answer["sandbox"]["target"].clone();
            let id = target["sandbox_id"].as_str().unwrap();
            fs::write(self.grant(id), grant.to_string()).unwrap();
            Some(target)
        })
    }

    /// Writes to its memory and its disk, and sleeps.
    fn sleeper(&self) -> Sandbox {
        until("a warm VM", Duration::from_secs(120), || {
            // The VM that makes the template has no such file.
            let warm = |(folder, owner): (PathBuf, Value)| {
                owner == "internal" && folder.join("warm-clone.json").exists()
            };
            self.vms().into_iter().any(warm).then_some(())
        });
        let target = self.create(None);
        let id = target["sandbox_id"].as_str().unwrap().to_owned();
        self.run(&target, FILL);
        let contents = self.run(&target, PRINT);
        assert_eq!(contents.lines().count(), 3, "{contents}");
        let sandbox = Sandbox {
            target,
            id,
            contents,
        };
        let folder = self.folder(&sandbox).unwrap();
        assert!(!folder.ends_with(&sandbox.id), "it did not start warm");
        self.sleep(&sandbox);
        sandbox
    }

    fn sleep(&self, sandbox: &Sandbox) {
        until("its sleep", Duration::from_secs(60), || {
            let target = json!({"target": sandbox.target});
            let asked = self.manage("POST", "sandboxes/sleep", target);
            (asked.0 == 200).then_some(())
        });
        assert!(!self.large_files(sandbox).is_empty());
    }

    fn grant(&self, id: &str) -> PathBuf {
        self.work.path().join(format!("grant-{id}"))
    }

    fn wake(&self, sandbox: &Sandbox) -> (u16, Value) {
        let target = json!({"target": sandbox.target});
        self.manage("POST", "sandboxes/wake", target)
    }

    /// Nothing of its memory or its disk was lost, and it did not start again.
    fn comes_back(&self, sandbox: &Sandbox) {
        self.wakes(sandbox);
        self.delete(sandbox);
    }

    fn wakes(&self, sandbox: &Sandbox) {
        let answer = until("its wake", Duration::from_secs(120), || {
            let (status, answer) = self.wake(sandbox);
            if status != 200 {
                eprintln!("wake of {}: {status} {answer}", sandbox.id);
                std::thread::sleep(Duration::from_millis(500));
            }
            (status == 200).then_some(answer)
        });
        eprintln!("{} woke: {answer}", sandbox.id);
        assert_eq!(self.run(&sandbox.target, PRINT), sandbox.contents);
        assert_eq!(self.stage(sandbox), None);
    }

    fn delete(&self, sandbox: &Sandbox) {
        until("its deletion", Duration::from_secs(120), || {
            let (status, answer) = self.manage(
                "POST",
                "sandboxes/delete",
                json!({"target": sandbox.target, "operation_id": format!("delete-{}", sandbox.id),
                    "originating_key_id": self.customer, "budget": budget()}),
            );
            (status == 200 && answer["state"] == "absent").then_some(())
        });
    }

    /// Signs an order for this boot and sends it.
    fn order(&self, kind: &str, target: &Value, order: &Value) -> (u16, Value) {
        let features = self.ok("GET", "features", Value::Null);
        let seconds = now() / 1000;
        let order = self.signer.sign(
            &json!({"alg": "ES256", "typ": format!("pp-placement-{kind}+jwt"), "kid": "signer"}),
            &json!({"iss": "https://paperplanes.sh", "aud": "paperplanes-runtime-placement",
                "iat": seconds, "exp": seconds + 120, "target": target,
                "boot_id": features["boot_id"], "order": order}),
        );
        let path = match kind {
            "place" => "placements",
            "confirm" => "placements/confirm",
            "supersede" => "placements/supersede",
            _ => panic!("{kind}"),
        };
        let body = json!({"signed_order": order, "budget": budget()});
        let (status, answer) = self.manage("POST", path, body);
        eprintln!("{kind}: {status} {answer}");
        (status, answer)
    }

    /// Gives it up to another server.
    fn release(&self, target: &Value, accept_disk_gap: Option<&Value>) -> (u16, Value) {
        let mut successor = target.clone();
        successor["host_id"] = json!("elsewhere");
        successor["generation"] = json!(target["generation"].as_u64().unwrap() + 1);
        let mut order = json!({"successor": successor});
        if let Some(state) = accept_disk_gap {
            order["accept_disk_gap"] = state.clone();
        }
        let (status, answer) = self.order("supersede", target, &order);
        (status, answer)
    }

    /// Its last backup has everything that was on the disk.
    fn goes_with_its_disk(&self, target: &Value, on_disk: &str) {
        let released = until("its release", Duration::from_secs(180), || {
            let (status, answer) = self.release(target, None);
            if status != 200 {
                // After a failed backup, that stays the answer while a new one is being made.
                let reason = answer["reason"].as_str();
                assert!(
                    status == 503 || matches!(reason, Some("in_progress" | "backup_failed")),
                    "{answer}"
                );
                std::thread::sleep(Duration::from_secs(1));
            }
            (status == 200).then_some(answer)
        });
        let last = &released["final_snapshot"];
        assert_eq!(last["disk"], json!({"covered": true}), "{released}");
        assert_eq!(self.release(target, None), (200, released.clone()));
        let source =
            json!({"sandbox_id": target["sandbox_id"], "snapshot_id": last["snapshot_id"]});
        let restored = self.create(Some(source));
        let found = self.run(&restored, "sha256sum /root/on-disk | cut -c1-64");
        assert_eq!(found.trim(), on_disk);
    }

    fn in_storage(&self) -> Value {
        let answer = self.ok("GET", "capacity?power=1", Value::Null);
        answer["power"]["in_storage"].clone()
    }

    /// The folders of all VMs and whose they are, found without the code under test.
    fn vms(&self) -> BTreeMap<PathBuf, Value> {
        let jails = fs::read_dir(self.directory.join("s/jails"));
        let builds = jails.into_iter().flatten().flatten();
        let folders = builds.flat_map(|build| fs::read_dir(build.path()).into_iter().flatten());
        folders
            .filter_map(|folder| {
                let folder = folder.ok()?.path();
                let record = fs::read(folder.join("vm.json")).ok()?;
                let record: Value = serde_json::from_slice(&record).ok()?;
                Some((folder, record["owner"].clone()))
            })
            .collect()
    }

    fn folder(&self, sandbox: &Sandbox) -> Option<PathBuf> {
        let mut vms = self.vms().into_iter();
        vms.find(|(_, owner)| owner["sandbox"] == sandbox.id)
            .map(|(folder, _)| folder)
    }

    fn stage(&self, sandbox: &Sandbox) -> Option<String> {
        let journal = fs::read(self.folder(sandbox)?.join("sleep.json")).ok()?;
        let journal: Value = serde_json::from_slice(&journal).unwrap();
        journal["away"]["stage"].as_str().map(str::to_owned)
    }

    /// Its disk and its memory.
    fn large_files(&self, sandbox: &Sandbox) -> Vec<PathBuf> {
        let mut found = Vec::new();
        let mut folders: Vec<_> = self.folder(sandbox).into_iter().collect();
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(folder).into_iter().flatten().flatten() {
                match entry.metadata() {
                    Ok(file) if file.is_dir() => folders.push(entry.path()),
                    // The program of its VM stays.
                    Ok(_) if entry.file_name() == "firecracker" => {}
                    // The other links are the image, which stays, and the template's memory.
                    Ok(file)
                        if file.blocks() * 512 >= MIB
                            && (file.nlink() == 1 || entry.file_name() == "memory") =>
                    {
                        found.push(entry.path());
                    }
                    _ => {}
                }
            }
        }
        found
    }

    fn storage_folder(&self, sandbox: &Sandbox) -> PathBuf {
        let base = format!(
            "storage/test-bucket/paperplanes/hosted/{ACCOUNT}/v1/sleep/{}",
            sandbox.id
        );
        self.work.path().join(base)
    }

    /// The folders of its copies in the storage.
    fn copies(&self, sandbox: &Sandbox) -> Vec<PathBuf> {
        let generations = fs::read_dir(self.storage_folder(sandbox));
        let generations = generations.into_iter().flatten().flatten();
        generations
            .flat_map(|generation| fs::read_dir(generation.path()).into_iter().flatten())
            .map(|copy| copy.unwrap().path())
            .collect()
    }

    /// The names of its files in the storage.
    fn stored(&self, sandbox: &Sandbox) -> Vec<String> {
        let mut found = Vec::new();
        let mut folders = vec![self.storage_folder(sandbox)];
        while let Some(folder) = folders.pop() {
            for entry in fs::read_dir(&folder).into_iter().flatten().flatten() {
                if entry.file_name() == "xl.meta" {
                    let name = folder.file_name().unwrap();
                    found.push(name.to_str().unwrap().to_owned());
                } else if entry.path().is_dir() {
                    folders.push(entry.path());
                }
            }
        }
        found
    }

    /// The cleanup as the manager runs it, with its preview first.
    fn clean(&self) {
        let preview = self.work.path().join("preview.json");
        for apply in [false, true] {
            let mut command = Command::new(required("PP_TEST_RUNTIME"));
            command.args(["backup-gc", "--retain-days", "7"]);
            if apply {
                command.args(["--apply", "--preview"]).arg(&preview);
            }
            let result = with_storage(&mut command, self.name).output().unwrap();
            let answer = String::from_utf8_lossy(&result.stdout);
            if apply {
                eprintln!("cleanup: {answer}");
                // A backup that is running now goes first.
                assert!(matches!(result.status.code(), Some(0 | 4)), "{answer}");
            } else {
                assert!(result.status.success(), "{answer}");
                fs::write(&preview, &result.stdout).unwrap();
            }
        }
    }

    fn has_left(&self, sandbox: &Sandbox) {
        until("it is only in the storage", LEAVES_WITHIN, || {
            (self.stage(sandbox)? == "removed").then_some(())
        });
        let left = self.large_files(sandbox);
        assert!(left.is_empty(), "{left:?}");
        let stored = self.stored(sandbox);
        for name in ["record.json", "released.json", "state"] {
            assert!(stored.iter().any(|found| found == name), "{stored:?}");
        }
    }
}

fn budget() -> Value {
    json!({"deadline_ms": now() + 60_000, "remaining_ms": 60_000})
}

fn signer_set(root: &Key, signer: &Key) -> String {
    root.sign(
        &json!({"alg": "ES256", "typ": "pp-signers+jwt", "kid": "root"}),
        &json!({"account_id": ACCOUNT, "root_id": "root", "version": 1,
            "signers": [{"kid": "signer", "public_jwk": signer.jwk()}]}),
    )
}

fn start_storage(work: &Path) -> Child {
    let mut child = Command::new(required("PP_TEST_MINIO"))
        .args(["server", "--address", STORAGE, "--console-address"])
        .arg("127.0.0.1:18084")
        .arg(work.join("storage"))
        .env("MINIO_ROOT_USER", "minioadmin")
        .env("MINIO_ROOT_PASSWORD", "minioadmin")
        .env(
            "MINIO_KMS_SECRET_KEY",
            fs::read_to_string(work.join("storage-key")).unwrap(),
        )
        .stdout(Stdio::null())
        .spawn()
        .unwrap();
    until("the storage", Duration::from_secs(30), || {
        assert!(child.try_wait().unwrap().is_none(), "the storage stopped");
        TcpStream::connect(STORAGE).ok()
    });
    child
}

fn with_storage<'a>(command: &'a mut Command, host: &str) -> &'a mut Command {
    command
        .env("PP_BACKUP_BUCKET", "test-bucket")
        .env("PP_BACKUP_ENDPOINT", format!("http://{STORAGE}"))
        .env("PP_BACKUP_HOSTED_ACCOUNT", ACCOUNT)
        .env("PP_BACKUP_HOST_ID", host)
        .env("PP_BACKUP_PREFIX", "paperplanes")
        .env("PP_BACKUP_SLEEP_COPIES", "true")
        .env("PP_BACKUP_SLEEP_RELEASE", "true")
        .env("AWS_ACCESS_KEY_ID", "minioadmin")
        .env("AWS_SECRET_ACCESS_KEY", "minioadmin")
        .env("AWS_EC2_METADATA_DISABLED", "true")
}

fn start_node(directory: &Path, work: &Path, host: &str) -> Child {
    // A network command of a killed node can hold this lock for a moment.
    until("the host lock", Duration::from_secs(30), || {
        let Ok(lock) = fs::File::open("/run/paperplanes-host") else {
            return Some(());
        };
        lock.try_lock().ok()
    });
    let socket = work.join("n.sock");
    let _ = fs::remove_file(&socket);
    // Like systemd, which hands over the socket as file 3.
    let listener = UnixListener::bind(&socket).unwrap();
    let start = "exec 3<&0 </dev/null; LISTEN_PID=$$ exec \"$0\" \"$@\"";
    let ready = work.join("ready.sock");
    let _ = fs::remove_file(&ready);
    let notified = std::os::unix::net::UnixDatagram::bind(&ready).unwrap();
    let mut command = Command::new("sh");
    command
        .args(["-c", start])
        .arg(required("PP_TEST_RUNTIME"))
        .args(["node", "--sleep-enabled", "--max-sandboxes", "10"])
        .args(["--memory-reserve-mib", "0", "--disk-reserve-mib", "0"])
        .args(["--network-pool-size", "0", "--token-file"])
        .arg(work.join("node"))
        .arg("--assets")
        .arg(directory.join("assets"))
        .arg("--state")
        .arg(work.join("state"))
        .arg("--sandbox-dir")
        .arg(directory.join("s"))
        .arg("--database-dir")
        .arg(work.join("db"))
        .arg("--profiles-dir")
        .arg(work.join("profiles"))
        .arg("--jailer")
        .arg(required("PP_WARM_POOL_TEST_JAILER"))
        .arg("--firecracker")
        .arg(required("PP_WARM_POOL_TEST_FIRECRACKER"))
        .env("LISTEN_FDS", "1")
        .env("LISTEN_FDNAMES", "node")
        .env("NOTIFY_SOCKET", &ready)
        .stdin(Stdio::from(OwnedFd::from(listener)));
    let mut child = with_storage(&mut command, host).spawn().unwrap();
    notified.set_nonblocking(true).unwrap();
    until("the node", Duration::from_secs(120), || {
        assert!(child.try_wait().unwrap().is_none(), "the node stopped");
        notified.recv(&mut [0; 16]).ok()
    });
    child
}

fn start_server(work: &Path) -> Child {
    let mut child = Command::new(required("PP_TEST_RUNTIME"))
        .args(["server", "--bind", STANDALONE, "--node-uid", "0"])
        .args(["--max-sandboxes", "10", "--database"])
        .arg(work.join("db/runtime.sqlite"))
        .arg("--token-file")
        .arg(work.join("standalone"))
        .arg("--hosted-config")
        .arg(work.join("hosted.json"))
        .arg("--profiles-dir")
        .arg(work.join("profiles"))
        .arg("--node-socket")
        .arg(work.join("n.sock"))
        .arg("--node-token-file")
        .arg(work.join("node"))
        .spawn()
        .unwrap();
    until("the server", Duration::from_secs(60), || {
        assert!(child.try_wait().unwrap().is_none(), "the server stopped");
        TcpStream::connect(MANAGEMENT).ok()
    });
    child
}

#[test]
#[ignore = "requires KVM, the warm pool fixture, the paperplanes program and MinIO"]
fn a_sleeping_sandbox_survives_the_way_to_the_storage_and_back() {
    let mut host = Host::start();
    let sleepers: Vec<_> = (0..4).map(|_| host.sleeper()).collect();
    let [plain, uploading, removing, deleted] = &sleepers[..] else {
        unreachable!();
    };
    assert_eq!(host.in_storage(), 0);

    // The program dies in the middle of an upload.
    let deadline = Instant::now() + LEAVES_WITHIN;
    while host.stored(uploading).is_empty() {
        assert!(Instant::now() < deadline);
        std::thread::sleep(Duration::from_millis(2));
    }
    host.kill();
    let stored = host.stored(uploading);
    eprintln!("killed during an upload, with {stored:?} in the storage");
    assert!(!stored.iter().any(|name| name == "record.json"));
    host.restart();

    // The program dies while it removes the files on the server.
    let files = host.large_files(removing);
    assert!(files.len() > 1, "{files:?}");
    let deadline = Instant::now() + LEAVES_WITHIN;
    while files.iter().all(|file| file.exists()) {
        assert!(Instant::now() < deadline);
        std::hint::spin_loop();
    }
    host.kill();
    let left: Vec<_> = files.iter().filter(|file| file.exists()).collect();
    let stage = host.stage(removing);
    eprintln!("killed during a removal: {stage:?}, with {left:?} on the server");
    // Its room still counts.
    assert_eq!(stage.as_deref(), Some("away"), "it had ended already");
    host.restart();

    for sleeper in &sleepers {
        host.has_left(sleeper);
    }
    assert_eq!(host.in_storage(), 4);

    // The program dies during the download. A last backup that runs then stays registered and
    // keeps cleanups out for 15 minutes.
    std::thread::scope(|scope| {
        let asked = scope.spawn(|| host.wake(removing));
        let deadline = Instant::now() + Duration::from_secs(60);
        while host.large_files(removing).is_empty() {
            assert!(Instant::now() < deadline);
        }
        let pid = host.node.id().to_string();
        assert!(
            Command::new("kill")
                .args(["-9", &pid])
                .status()
                .unwrap()
                .success()
        );
        let (status, answer) = asked.join().unwrap();
        eprintln!("killed during a download: {status} {answer}");
        assert_ne!(status, 200);
    });
    assert_eq!(host.stage(removing).as_deref(), Some("removed"));
    host.kill();
    host.restart();
    host.comes_back(removing);

    // It sleeps again and leaves again. Its first copy is then only in the way.
    let first = host.copies(plain);
    assert_eq!(first.len(), 1, "{first:?}");
    host.wakes(plain);
    host.sleep(plain);
    until("the mark on the first copy", LEAVES_WITHIN, || {
        first[0].join("used.json/xl.meta").exists().then_some(())
    });
    until("its second copy", LEAVES_WITHIN, || {
        (host.copies(plain).len() == 2).then_some(())
    });
    host.has_left(plain);
    until(
        "the cleanup of the first copy",
        Duration::from_secs(1_200),
        || {
            host.clean();
            std::thread::sleep(Duration::from_secs(5));
            (!first[0].join("record.json/xl.meta").exists()).then_some(())
        },
    );
    assert!(host.stored(plain).iter().any(|name| name == "record.json"));
    host.comes_back(plain);

    // The storage is gone for a while.
    kill(&mut host.storage);
    // The first answers can say that it is still trying.
    let refused = until("the answer", Duration::from_secs(180), || {
        let (status, answer) = host.wake(uploading);
        eprintln!("without the storage: {status} {answer}");
        assert_ne!(status, 200);
        std::thread::sleep(Duration::from_millis(500));
        (answer["code"] == "backup_unavailable").then_some(status)
    });
    assert_eq!(refused, 503);
    assert_eq!(host.stage(uploading).as_deref(), Some("removed"));
    assert_eq!(host.in_storage(), 2);
    host.storage = start_storage(host.work.path());
    host.comes_back(uploading);

    // Deleted while only the storage has it. Its last backup is made from there.
    let backups = || {
        let list = json!({"sandbox_id": deleted.id});
        let (status, answer) = host.manage("POST", "snapshots/list", list);
        assert_eq!(status, 200, "{answer}");
        answer["items"].as_array().unwrap().clone()
    };
    let before = backups();
    host.delete(deleted);
    assert_eq!(host.in_storage(), 0);
    let last = until("its last backup", Duration::from_secs(120), || {
        backups().into_iter().find(|id| !before.contains(id))
    });
    let source = json!({"sandbox_id": deleted.id, "snapshot_id": last});
    let restored = host.create(Some(source));
    let on_disk = host.run(&restored, "sha256sum /root/on-disk | cut -c1-64");
    assert_eq!(on_disk.lines().next(), deleted.contents.lines().nth(1));

    // The woken and the deleted ones leave nothing behind.
    assert!(!host.stored(deleted).is_empty());
    until("the cleanup", Duration::from_secs(300), || {
        host.clean();
        let left: Vec<_> = sleepers.iter().flat_map(|old| host.stored(old)).collect();
        eprintln!("left after a cleanup: {left:?}");
        std::thread::sleep(Duration::from_secs(5));
        left.is_empty().then_some(())
    });
}

/// The VM of a sandbox, found without the code under test. A sandbox from the warm pool
/// runs in a VM that was started under another ID, and its record names the sandbox.
fn crash(host: &Host, id: &str) {
    let jails = fs::read_dir(host.directory.join("s/jails/firecracker")).unwrap();
    let jail = jails.flatten().find(|jail| {
        fs::read_to_string(jail.path().join("vm.json")).is_ok_and(|record| record.contains(id))
    });
    let name = jail.expect("its record").file_name();
    let id = name.to_str().unwrap();
    let found = fs::read_dir("/proc").unwrap().flatten().find(|process| {
        let line = fs::read(process.path().join("cmdline")).unwrap_or_default();
        let line = String::from_utf8_lossy(&line);
        line.contains("firecracker") && line.contains(id)
    });
    let pid = found.expect("its VM").file_name();
    let killed = Command::new("kill").arg("-9").arg(pid).status().unwrap();
    assert!(killed.success());
}

#[test]
#[ignore = "requires KVM, the warm pool fixture, the paperplanes program and MinIO"]
fn a_release_takes_the_last_disk_along() {
    let mut host = Host::start();
    let asleep = host.sleeper();

    // It crashed after its last backup.
    let crashed = host.create(None);
    let id = crashed["sandbox_id"].as_str().unwrap();
    host.run(&crashed, FILL);
    // The sleeper's own backup can hold the only upload slot for a moment.
    let back_up = |id: &str| {
        until("a backup", Duration::from_secs(60), || {
            let capture = json!({"sandbox_id": id});
            let (status, answer) = host.manage("POST", "snapshots/capture", capture);
            (status == 200).then_some(answer)
        })
    };
    let saved = back_up(id);
    eprintln!("backup before the crash: {saved}");
    host.run(&crashed, FILL);
    let contents = host.run(&crashed, PRINT);
    let on_disk = contents.lines().nth(1).unwrap();
    let (status, answer) = host.release(&crashed, None);
    assert_eq!((status, &answer["code"]), (409, &json!("sandbox_awake")));
    assert_eq!(host.run(&crashed, PRINT), contents);
    crash(&host, id);

    // This one sleeps with changes that are in no backup.
    let changed = host.create(None);
    let id = changed["sandbox_id"].as_str().unwrap();
    back_up(id);
    until("its backup", Duration::from_secs(120), || {
        let (_, answer) = host.manage("POST", "snapshots/list", json!({"sandbox_id": id}));
        (!answer["items"].as_array()?.is_empty()).then_some(())
    });
    // Without the storage nothing can be saved, so both stay here.
    kill(&mut host.storage);
    let writes_and_sleeps = || {
        host.run(&changed, "date +%N >> /root/last-change");
        until("its sleep", Duration::from_secs(60), || {
            let asked = host.manage("POST", "sandboxes/sleep", json!({"target": changed}));
            (asked.0 == 200).then_some(())
        });
    };

    writes_and_sleeps();
    let refused = |target: &Value, accept: Option<&Value>| {
        let refused = until("the refusal", Duration::from_secs(120), || {
            let (status, answer) = host.release(target, accept);
            std::thread::sleep(Duration::from_secs(1));
            assert_ne!(status, 200, "{answer}");
            (status == 409 && answer["reason"] != "in_progress").then_some(answer)
        });
        assert_eq!(refused["code"], "sandbox_not_backed_up", "{refused}");
        assert_eq!(refused["reason"], "backup_failed", "{refused}");
        assert!(refused["disk_state"].is_string(), "{refused}");
        refused["disk_state"].clone()
    };
    let stopped = refused(&crashed, None);
    assert_ne!(stopped, refused(&changed, None));
    let seen = refused(&changed, None);
    // The owner gives up what was written until then, and the sandbox goes on.
    writes_and_sleeps();
    let last = refused(&changed, Some(&seen));
    assert_ne!(last, seen);
    assert_eq!(refused(&changed, Some(&seen)), last);
    let (status, answer) = host.release(&changed, Some(&last));
    assert_eq!(status, 200, "{answer}");
    host.storage = start_storage(host.work.path());
    until("what is missing", Duration::from_secs(120), || {
        let (status, answer) = host.release(&changed, None);
        assert_eq!(status, 200, "{answer}");
        std::thread::sleep(Duration::from_secs(1));
        let last = &answer["final_snapshot"];
        (last["state"] == "known").then(|| {
            assert_eq!(last["disk"]["covered"], false, "{answer}");
            assert!(last["disk"]["captured_at"].is_string(), "{answer}");
        })
    });
    host.goes_with_its_disk(&crashed, on_disk);

    // Only the storage has this one.
    host.has_left(&asleep);
    let on_disk = asleep.contents.lines().nth(1).unwrap();
    host.goes_with_its_disk(&asleep.target, on_disk);
    assert_eq!(host.in_storage(), 0);
    assert_ne!(host.wake(&asleep).0, 200);
}

fn signal(child: &Child, name: &str) {
    let pid = child.id().to_string();
    let sent = Command::new("kill").args([name, &pid]).status().unwrap();
    assert!(sent.success());
}

/// A server loses its power while the order of a moved sandbox is open. After that it starts,
/// but nobody gets the answer, and the order does not come again. It takes ten minutes
/// until the server settles that by itself.
#[test]
#[ignore = "requires KVM, the warm pool fixture, the paperplanes program and MinIO"]
fn a_moved_sandbox_outlives_two_reboots_and_a_lost_answer() {
    const ALIVE: &str = "cat /proc/sys/kernel/random/boot_id /dev/shm/here";
    let mut host = Host::start();
    let old = host.create(None);
    host.run(&old, FILL);
    let on_disk = host.run(&old, "sha256sum /root/on-disk | cut -c1-64");
    until("its sleep", Duration::from_secs(60), || {
        let asked = host.manage("POST", "sandboxes/sleep", json!({"target": old}));
        (asked.0 == 200).then_some(())
    });
    let released = until("its release", Duration::from_secs(180), || {
        let (status, answer) = host.release(&old, None);
        std::thread::sleep(Duration::from_secs(1));
        (status == 200).then_some(answer)
    });
    let last = &released["final_snapshot"];
    assert_eq!(last["disk"], json!({"covered": true}), "{released}");

    host.becomes("elsewhere");
    let id = old["sandbox_id"].as_str().unwrap();
    let mut moved = old.clone();
    moved["host_id"] = json!("elsewhere");
    moved["generation"] = json!(old["generation"].as_u64().unwrap() + 1);
    let grant = Uuid::new_v4().to_string();
    fs::write(host.grant(id), &grant).unwrap();
    let date = |seconds: u64| {
        let at = format!("@{}", now() / 1000 + seconds);
        let date = Command::new("date")
            .args(["-u", "-d", &at, "+%Y-%m-%dT%H:%M:%SZ"])
            .output()
            .unwrap();
        String::from_utf8(date.stdout).unwrap().trim().to_owned()
    };
    let order = json!({
        "operation_id": "the-move", "profile_id": "agent", "profile_revision": "rev-1",
        "predecessor": old, "revision_floor": 100, "metadata": {},
        "source": {"kind": "snapshot", "snapshot_id": last["snapshot_id"],
            "generation": last["generation"]},
        "fence": {"kind": "runtime_released", "evidence_id": "the-release"},
        "lease_expires_at": date(7200), "lease_maximum_at": date(86400),
        "binding": {"grant_id": grant, "originating_key_id": "customer",
            "client_key_thumbprint": host.client.thumbprint(), "operations": ["exec"]}});
    let saved = |host: &Host| {
        let file = host.work.path().join(format!("state/placement-{id}.json"));
        serde_json::from_slice::<Value>(&fs::read(file).ok()?).ok()
    };
    let status = |host: &Host| {
        let attempt = json!({"account_id": ACCOUNT, "host_id": "elsewhere",
            "operation_id": "the-move", "attempt_key": "the-move"});
        let (status, answer) = host.manage("POST", "create-status", json!({"attempt": attempt}));
        assert_eq!(status, 200, "{answer}");
        answer
    };

    // The image is still being checked right after the start, and the order is refused.
    until("an image", Duration::from_secs(120), || {
        let features = host.ok("GET", "capacity", Value::Null);
        let copy = host.create(Some(
            json!({"sandbox_id": id, "snapshot_id": last["snapshot_id"]}),
        ));
        eprintln!("ready for the move: {features}");
        let copy = Sandbox {
            id: copy["sandbox_id"].as_str().unwrap().to_owned(),
            target: copy,
            contents: String::new(),
        };
        host.delete(&copy);
        Some(())
    });

    // The storage is down, so the order stays open. Then the power goes.
    kill(&mut host.storage);
    let (sent, answer) = host.order("place", &moved, &order);
    assert!(
        sent == 503 || (sent, &answer["state"]) == (200, &json!("pending")),
        "{sent} {answer}"
    );
    assert_eq!(status(&host)["state"], "pending");
    host.power_off();
    host.storage = start_storage(host.off[0].path());
    host.restart();
    assert_eq!(status(&host)["state"], "pending");

    // The same order starts it in this boot. The server is gone before it can answer.
    let sent = Instant::now();
    std::thread::scope(|scope| {
        // It stays open until the image is checked, and comes again until then.
        let second = scope.spawn(|| {
            loop {
                let (sent, answer) = host.order("place", &moved, &order);
                if answer["state"] != "pending" {
                    return sent;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        until("the start", Duration::from_secs(60), || {
            assert!(!second.is_finished(), "the order was refused");
            let mut owners = host.vms().into_values();
            owners.any(|owner| owner["sandbox"] == id).then_some(())
        });
        // The node goes on without it.
        signal(&host.server, "-STOP");
        until("a running guest", Duration::from_secs(60), || {
            saved(&host)?["ready_at_ms"].as_u64()
        });
        signal(&host.server, "-KILL");
        assert_eq!(second.join().unwrap(), 0);
    });
    host.server.wait().unwrap();
    host.server = start_server(host.work.path());
    assert_eq!(status(&host)["state"], "pending");
    let settled = until("an answer", Duration::from_secs(15 * 60), || {
        std::thread::sleep(Duration::from_secs(2));
        let answer = status(&host);
        (answer["state"] != "pending").then_some(answer)
    });
    eprintln!("settled after {:?}: {settled}", sent.elapsed());
    assert_eq!(settled["state"], "ready", "{settled}");
    assert_eq!(settled["sandbox"]["target"], moved);

    // The confirmation leaves the sandbox alone, which runs since this boot.
    host.run(
        &moved,
        "echo here > /dev/shm/here; echo second > /root/boot; sync",
    );
    let alive = host.run(&moved, ALIVE);
    let (confirmed, answer) = host.order("confirm", &moved, &json!({}));
    assert_eq!(confirmed, 200, "{answer}");
    assert_eq!(host.run(&moved, ALIVE), alive);

    // Another reboot. It waits for the next confirmation, and then starts from its disk.
    host.power_off();
    host.restart();
    let waits = host.ok("GET", "features?placement=1", Value::Null);
    assert_eq!(
        waits["placement"]["waits_for_confirmation"], true,
        "{waits}"
    );
    let (refused, answer) = host.exec(&moved, "true");
    assert_eq!(refused, 503, "{answer}");
    assert_eq!(status(&host)["state"], "ready");
    let (repeated, answer) = host.order("place", &moved, &order);
    assert_eq!(
        (repeated, &answer["state"]),
        (200, &json!("ready")),
        "{answer}"
    );
    assert_eq!(host.exec(&moved, "true").0, 503, "an old order started it");
    until("the confirmation", Duration::from_secs(60), || {
        let (confirmed, answer) = host.order("confirm", &moved, &json!({}));
        assert!(matches!(confirmed, 200 | 503), "{answer}");
        (confirmed == 200).then_some(())
    });
    let found = "sha256sum /root/on-disk | cut -c1-64; cat /root/boot; ls /dev/shm";
    assert_eq!(host.run(&moved, found), format!("{on_disk}second\n"));
}

/// The sandbox still goes, because the owner of the servers ordered that. The customer has
/// no access any more from the moment of the revocation.
#[test]
#[ignore = "requires KVM, the warm pool fixture, the paperplanes program and MinIO"]
fn a_customer_key_revoked_during_a_slow_release_does_not_stop_it() {
    let mut host = Host::start();
    let target = host.create(None);
    host.run(&target, FILL);
    let on_disk = host.run(&target, "sha256sum /root/on-disk | cut -c1-64");
    // The release has to make the last backup, and the storage takes its time for it.
    signal(&host.storage, "-STOP");
    until("its sleep", Duration::from_secs(60), || {
        let asked = host.manage("POST", "sandboxes/sleep", json!({"target": target}));
        (asked.0 == 200).then_some(())
    });
    std::thread::scope(|scope| {
        let release = scope.spawn(|| host.release(&target, None));
        std::thread::sleep(Duration::from_secs(1));
        let asked = Instant::now();
        let revoked = host.ok(
            "POST",
            "revocations",
            json!({"sequence": 1, "kind": "account_key", "subject_id": "customer"}),
        );
        assert!(asked.elapsed() < Duration::from_secs(2), "{revoked}");
        assert!(!release.is_finished(), "{:?}", release.join());
        let (refused, answer) = host.exec(&target, "true");
        assert!(matches!(refused, 401 | 403 | 404), "{refused} {answer}");
        signal(&host.storage, "-CONT");
        let (status, answer) = release.join().unwrap();
        assert!(
            status == 200 || answer["reason"] == "in_progress",
            "{status} {answer}"
        );
    });
    host.customer = "another-customer";
    host.goes_with_its_disk(&target, on_disk.trim());
    assert_ne!(host.exec(&target, "true").0, 200);
}
