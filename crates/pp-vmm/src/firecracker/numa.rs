use super::{
    capacity::{Commitment, Memory, Oversubscription},
    host::memory_mib,
};
use crate::{MachineConfig, NumaNodeDiagnostics, VmmError};
use std::{
    collections::{BTreeSet, HashMap},
    fs, io,
    path::{Path, PathBuf},
};

#[derive(Default)]
pub(super) struct Topology {
    nodes: Vec<Node>,
}

struct Node {
    id: u32,
    cpus: BTreeSet<u32>,
    cpu_list: String,
    meminfo: PathBuf,
    memory_mib: u64,
    reserve_mib: u64,
}

#[derive(Default)]
pub(super) struct Usage {
    pub total: Commitment,
    pub profile: Commitment,
}

pub(super) struct Sample<'a> {
    node: &'a Node,
    memory: Memory,
}

impl Topology {
    pub fn open(cgroup: &Path, reserve_mib: u64) -> io::Result<Self> {
        Self::open_at(
            Path::new("/sys/devices/system"),
            Path::new("/proc/self/status"),
            cgroup,
            reserve_mib,
        )
    }

    fn open_at(system: &Path, status: &Path, cgroup: &Path, reserve_mib: u64) -> io::Result<Self> {
        let sysfs = system.join("node");
        let online = match fs::read_to_string(sysfs.join("online")) {
            Ok(list) => parse_list(&list)?,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(error) => return Err(error),
        };
        if online.len() < 2 {
            return Ok(Self::default());
        }

        let parent = cgroup
            .parent()
            .ok_or_else(|| io::Error::other("missing parent for NUMA cgroup"))?;
        for path in [parent, cgroup] {
            fs::write(path.join("cgroup.subtree_control"), "+cpuset").map_err(|error| {
                io::Error::other(format!(
                    "NUMA placement requires the cgroup v2 cpuset controller at {}: {error}",
                    path.display()
                ))
            })?;
        }
        let status = fs::read_to_string(status)?;
        let cpus = allowed(
            &status,
            "Cpus_allowed_list",
            cgroup,
            "cpuset.cpus.effective",
        )?;
        let mems = allowed(
            &status,
            "Mems_allowed_list",
            cgroup,
            "cpuset.mems.effective",
        )?;
        Self::discover(system, &online, &cpus, &mems, reserve_mib)
    }

    fn discover(
        system: &Path,
        online: &BTreeSet<u32>,
        cpus: &BTreeSet<u32>,
        mems: &BTreeSet<u32>,
        reserve_mib: u64,
    ) -> io::Result<Self> {
        let mut nodes = Vec::new();
        for &id in online.intersection(mems) {
            let path = system.join("node").join(format!("node{id}"));
            let node_cpus = parse_list(&fs::read_to_string(path.join("cpulist"))?)?;
            let mut online_cpus = BTreeSet::new();
            for &cpu in node_cpus.intersection(cpus) {
                let online = system.join("cpu").join(format!("cpu{cpu}/online"));
                match fs::read_to_string(online) {
                    Ok(value) if value.trim() == "0" => continue,
                    Ok(value) if value.trim() == "1" => {}
                    Err(error) if error.kind() == io::ErrorKind::NotFound => {}
                    Err(error) => return Err(error),
                    Ok(_) => {
                        return Err(io::Error::other(format!(
                            "invalid online state for CPU {cpu}"
                        )));
                    }
                }
                online_cpus.insert(cpu);
            }
            if online_cpus.is_empty() {
                continue;
            }
            let meminfo = path.join("meminfo");
            let memory_mib = memory_kib(&fs::read_to_string(&meminfo)?, "MemTotal")? / 1024;
            if memory_mib == 0 {
                continue;
            }
            let cpu_list = online_cpus
                .iter()
                .map(u32::to_string)
                .collect::<Vec<_>>()
                .join(",");
            nodes.push(Node {
                id,
                cpus: online_cpus,
                cpu_list,
                meminfo,
                memory_mib,
                reserve_mib: 0,
            });
        }
        let memory_mib: u64 = nodes.iter().map(|node| node.memory_mib).sum();
        if memory_mib == 0 {
            return Err(io::Error::other(
                "no usable NUMA node has both allowed CPUs and memory",
            ));
        }
        for node in &mut nodes {
            node.reserve_mib = reserve_mib
                .saturating_mul(node.memory_mib)
                .div_ceil(memory_mib);
        }
        Ok(Self { nodes })
    }

    pub fn charge(
        &self,
        usage: &mut HashMap<u32, Usage>,
        id: Option<u32>,
        config: &MachineConfig,
        swap_mib: u64,
        same_profile: bool,
    ) {
        // Legacy VMs can use any node. Until they leave, reserve the full
        // commitment on every eligible node without changing their affinity.
        let known = id.filter(|id| self.nodes.iter().any(|node| node.id == *id));
        for node in &self.nodes {
            if known.is_some_and(|id| id != node.id) {
                continue;
            }
            let used = usage.entry(node.id).or_default();
            used.total.add(config, swap_mib);
            if same_profile {
                used.profile.add(config, swap_mib);
            }
        }
    }

    pub fn sample(&self, host: &Memory) -> io::Result<Vec<Sample<'_>>> {
        self.nodes
            .iter()
            .map(|node| {
                let meminfo = fs::read_to_string(&node.meminfo)?;
                let free = memory_kib(&meminfo, "MemFree")?;
                let inactive_file = memory_kib(&meminfo, "Inactive(file)")?;
                let unavailable_file =
                    memory_kib(&meminfo, "Dirty")? + memory_kib(&meminfo, "Writeback")?;
                // Node meminfo has no MemAvailable. Count free pages and clean
                // inactive file cache, then apply the host's pressure gate as well.
                let available = (free + inactive_file.saturating_sub(unavailable_file)) / 1024;
                Ok(Sample {
                    node,
                    memory: Memory {
                        total: node.memory_mib,
                        available: available.min(node.memory_mib),
                        ..*host
                    },
                })
            })
            .collect()
    }

    pub fn jailer_limits(&self, id: u32) -> io::Result<[String; 2]> {
        let node = self.node(id)?;
        Ok([
            format!("cpuset.mems={id}"),
            format!("cpuset.cpus={}", node.cpu_list),
        ])
    }

    pub fn verify(&self, id: u32, group: &Path) -> io::Result<()> {
        let node = self.node(id)?;
        if parse_list(&fs::read_to_string(group.join("cpuset.cpus.effective"))?)? != node.cpus
            || parse_list(&fs::read_to_string(group.join("cpuset.mems.effective"))?)?
                != BTreeSet::from([id])
        {
            return Err(io::Error::other(format!(
                "VM cgroup did not retain NUMA node {id} placement"
            )));
        }
        Ok(())
    }

    fn node(&self, id: u32) -> io::Result<&Node> {
        self.nodes
            .iter()
            .find(|node| node.id == id)
            .ok_or_else(|| io::Error::other(format!("NUMA node {id} is unavailable")))
    }
}

pub(super) fn check_wake_node(
    samples: &[Sample<'_>],
    usage: &HashMap<u32, Usage>,
    policy: Oversubscription,
    config: &MachineConfig,
    original: Option<u32>,
    swap_mib: u64,
) -> Result<(), VmmError> {
    if original.is_none() && samples.is_empty() {
        return Ok(());
    }
    let sample = samples
        .iter()
        .find(|sample| Some(sample.node.id) == original)
        .ok_or(VmmError::HostCapacity {
            resource: "original NUMA node",
            limit: 0,
            current: 0,
        })?;
    let idle = Usage::default();
    let used = usage.get(&sample.node.id).unwrap_or(&idle);
    sample.memory.check_with_swap(
        sample.node.cpus.len() as u64,
        sample.node.reserve_mib,
        policy,
        (&used.total, &used.profile),
        config,
        swap_mib,
    )
}

pub(super) fn choose(
    samples: &[Sample<'_>],
    usage: &HashMap<u32, Usage>,
    policy: Oversubscription,
    config: &MachineConfig,
) -> Result<Option<u32>, VmmError> {
    if samples.is_empty() {
        return Ok(None);
    }
    let idle = Usage::default();
    let requested_vcpus = u64::from(config.resources.vcpu.get());
    let requested_memory = memory_mib(&config.resources);
    let mut best = None;
    let mut rejected = None;
    for sample in samples {
        let node = sample.node;
        let used = usage.get(&node.id).unwrap_or(&idle);
        let cpu_count = node.cpus.len() as u64;
        let cpu_limit = cpu_count * u64::from(policy.cpu);
        let memory_limit = sample.memory.memory_limit(node.reserve_mib, policy.memory);
        if cpu_limit == 0 || memory_limit == 0 {
            let (resource, current) = if cpu_limit == 0 {
                ("vCPU", used.total.vcpus)
            } else {
                ("memory", used.total.memory)
            };
            rejected = Some(VmmError::HostCapacity {
                resource,
                limit: 0,
                current: current.try_into().unwrap_or(u32::MAX),
            });
            continue;
        }
        if let Err(error) = sample.memory.check(
            cpu_count,
            node.reserve_mib,
            policy,
            &used.total,
            &used.profile,
            config,
        ) {
            rejected = Some(error);
            continue;
        }
        let cpu_left = cpu_limit - used.total.vcpus - requested_vcpus;
        let memory_left = memory_limit - used.total.memory - requested_memory;
        let live_memory = sample
            .memory
            .available
            .saturating_sub(node.reserve_mib)
            .saturating_sub(requested_memory);
        // Favor the node with more proportional headroom in its tighter resource.
        let score = (cpu_left * 1000 / cpu_limit)
            .min(memory_left.min(live_memory).saturating_mul(1000) / memory_limit);
        if best.is_none_or(|(current, _)| score > current) {
            best = Some((score, node.id));
        }
    }
    match (best, rejected) {
        (Some((_, id)), _) => Ok(Some(id)),
        (
            _,
            Some(VmmError::HostCapacity {
                resource,
                limit,
                current,
            }),
        ) => Err(VmmError::HostCapacity {
            resource: match resource {
                "vCPU" => "NUMA node vCPU",
                "profile vCPU" => "NUMA node profile vCPU",
                "profile memory" => "NUMA node profile memory",
                "non-swappable memory" => "NUMA node non-swappable memory",
                "available memory" => "NUMA node available memory",
                "memory pressure" => "memory pressure",
                _ => "NUMA node memory",
            },
            limit,
            current,
        }),
        (_, Some(error)) => Err(error),
        _ => unreachable!("at least one NUMA node was checked"),
    }
}

impl Sample<'_> {
    pub(super) fn uncommitted(&self, policy: Oversubscription) -> Self {
        Self {
            node: self.node,
            memory: self.memory.uncommitted(self.node.reserve_mib, policy),
        }
    }

    pub(super) fn reclaim(&mut self, bytes: &HashMap<u32, u64>) {
        self.memory
            .reclaim(bytes.get(&self.node.id).copied().unwrap_or_default() / super::host::MIB);
    }

    pub(super) fn charge(&mut self, selected: Option<u32>, memory: u64, swap: u64) {
        if selected == Some(self.node.id) {
            self.memory.project(memory, 0);
        }
        // Swap is shared by the host and every NUMA node.
        self.memory.project(0, swap);
    }

    pub fn diagnostics(
        &self,
        policy: Oversubscription,
        usage: &HashMap<u32, Usage>,
    ) -> NumaNodeDiagnostics {
        let node = self.node;
        let idle = Usage::default();
        let used = &usage.get(&node.id).unwrap_or(&idle).total;
        let logical_cpus = node.cpus.len() as u64;
        NumaNodeDiagnostics {
            node: node.id,
            logical_cpus,
            committed_vcpus: used.vcpus,
            vcpu_limit: logical_cpus * u64::from(policy.cpu),
            memory_mib: node.memory_mib,
            available_memory_mib: self.memory.available,
            memory_reserve_mib: node.reserve_mib,
            committed_memory_mib: used.memory,
            memory_limit_mib: self.memory.memory_limit(node.reserve_mib, policy.memory),
        }
    }
}

fn allowed(status: &str, field: &str, cgroup: &Path, file: &str) -> io::Result<BTreeSet<u32>> {
    let service = status
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key == field).then_some(value)
        })
        .ok_or_else(|| io::Error::other(format!("missing {field} in node process status")))?;
    let effective = fs::read_to_string(cgroup.join(file))?;
    Ok(parse_list(service)?
        .intersection(&parse_list(&effective)?)
        .copied()
        .collect())
}

fn parse_list(list: &str) -> io::Result<BTreeSet<u32>> {
    let mut ids = BTreeSet::new();
    let list = list.trim();
    if list.is_empty() {
        return Ok(ids);
    }
    for entry in list.split(',') {
        let (first, last) = entry.split_once('-').unwrap_or((entry, entry));
        let first: u32 = first.parse().map_err(io::Error::other)?;
        let last: u32 = last.parse().map_err(io::Error::other)?;
        if first > last {
            return Err(io::Error::other(
                "reversed range in kernel CPU or NUMA list",
            ));
        }
        ids.extend(first..=last);
    }
    Ok(ids)
}

fn memory_kib(meminfo: &str, name: &str) -> io::Result<u64> {
    meminfo
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            if key.split_ascii_whitespace().last() != Some(name) {
                return None;
            }
            value.split_ascii_whitespace().next()?.parse().ok()
        })
        .ok_or_else(|| io::Error::other(format!("missing {name} in NUMA node meminfo")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FakeVmm, Vmm};

    fn config(vcpus: u16) -> MachineConfig {
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        profile.resources.vcpu = std::num::NonZeroU16::new(vcpus).unwrap();
        MachineConfig {
            placement: Some((&profile).into()),
            image: FakeVmm::default().prepare_image(&profile.guest).unwrap(),
            resources: profile.resources,
            max_per_node: None,
            egress: profile.egress,
            readiness: profile.readiness,
        }
    }

    fn mem(total: u64, available: u64) -> Memory {
        Memory {
            total,
            available,
            swap: 0,
            swap_free: 0,
            pressure: false,
        }
    }

    fn topology(directory: &Path, memory_kib: u64, reserve: u64) -> Topology {
        let sysfs = directory.join("node");
        fs::create_dir(&sysfs).unwrap();
        for (id, cpus) in [(0, "0-1,4"), (3, "2-3,5")] {
            let node = sysfs.join(format!("node{id}"));
            fs::create_dir(&node).unwrap();
            fs::write(node.join("cpulist"), cpus).unwrap();
            fs::write(
                node.join("meminfo"),
                format!(
                    "Node {id} MemTotal: {memory_kib} kB\nNode {id} MemFree: 2048000 kB\n\
                 Node {id} Inactive(file): 2048000 kB\nNode {id} Dirty: 0 kB\n\
                 Node {id} Writeback: 0 kB\n",
                ),
            )
            .unwrap();
        }
        Topology::discover(
            directory,
            &BTreeSet::from([0, 3]),
            &BTreeSet::from([0, 1, 2, 3]),
            &BTreeSet::from([0, 3]),
            reserve,
        )
        .unwrap()
    }

    #[test]
    fn detects_noncontiguous_nodes_and_verifies_effective_jailer_placement() {
        let fixtures = tempfile::tempdir().unwrap();
        let topology = topology(fixtures.path(), 8388608, 1024);
        assert_eq!(topology.nodes[0].reserve_mib, 512);
        assert_eq!(
            topology.jailer_limits(3).unwrap(),
            ["cpuset.mems=3", "cpuset.cpus=2,3"]
        );
        assert_eq!(
            allowed(
                "Cpus_allowed_list:\t0-2,5\n",
                "Cpus_allowed_list",
                fixtures.path().join("node/node3").as_path(),
                "cpulist"
            )
            .unwrap(),
            BTreeSet::from([2, 5]),
        );
        fs::write(fixtures.path().join("cpuset.cpus.effective"), "2-3\n").unwrap();
        fs::write(fixtures.path().join("cpuset.mems.effective"), "3\n").unwrap();
        topology.verify(3, fixtures.path()).unwrap();
        fs::write(fixtures.path().join("cpuset.mems.effective"), "0,3\n").unwrap();
        assert!(topology.verify(3, fixtures.path()).is_err());
    }

    #[test]
    fn wake_uses_the_original_numa_node_even_if_another_node_scores_higher() {
        let fixtures = tempfile::tempdir().unwrap();
        let topology = topology(fixtures.path(), 8388608, 0);
        let samples = topology.sample(&mem(16384, 8192)).unwrap();
        let config = config(1);
        let usage = HashMap::new();
        assert_eq!(
            choose(&samples, &usage, Oversubscription::default(), &config).unwrap(),
            Some(0)
        );
        assert!(
            check_wake_node(
                &samples,
                &usage,
                Oversubscription::default(),
                &config,
                Some(3),
                0
            )
            .is_ok()
        );
        assert!(
            check_wake_node(
                &samples,
                &usage,
                Oversubscription::default(),
                &config,
                Some(4),
                0
            )
            .is_err()
        );
    }

    #[test]
    fn excludes_offline_cpus_and_accepts_missing_online_file() {
        let fixtures = tempfile::tempdir().unwrap();
        let system = fixtures.path();
        fs::create_dir_all(system.join("cpu/cpu2")).unwrap();
        fs::create_dir_all(system.join("cpu/cpu3")).unwrap();
        fs::write(system.join("cpu/cpu2/online"), "0\n").unwrap();
        fs::write(system.join("cpu/cpu3/online"), "1\n").unwrap();

        let topology = topology(system, 8388608, 0);
        assert_eq!(
            topology.jailer_limits(0).unwrap(),
            ["cpuset.mems=0", "cpuset.cpus=0,1"]
        );
        assert_eq!(
            topology.jailer_limits(3).unwrap(),
            ["cpuset.mems=3", "cpuset.cpus=3"]
        );
    }

    #[test]
    fn open_skips_cpuset_when_numa_sysfs_is_missing() {
        let fixtures = tempfile::tempdir().unwrap();
        let directory = fixtures.path();
        let topology = Topology::open_at(
            &directory.join("sysfs"),
            &directory.join("status"),
            &directory.join("cgroup"),
            0,
        )
        .unwrap();
        assert!(topology.nodes.is_empty());
        assert!(!directory.join("cgroup.subtree_control").exists());
    }

    #[test]
    fn open_skips_cpuset_when_fewer_than_two_nodes_are_online() {
        let fixtures = tempfile::tempdir().unwrap();
        let directory = fixtures.path();
        fs::create_dir(directory.join("node")).unwrap();
        for online in ["\n", "3\n"] {
            fs::write(directory.join("node/online"), online).unwrap();
            let topology = Topology::open_at(
                directory,
                &directory.join("status"),
                &directory.join("cgroup"),
                0,
            )
            .unwrap();
            assert!(topology.nodes.is_empty());
            assert!(!directory.join("cgroup.subtree_control").exists());
        }
    }

    #[test]
    fn open_reports_cpuset_enablement_failure() {
        let fixtures = tempfile::tempdir().unwrap();
        let directory = fixtures.path();
        let cgroup = directory.join("cgroup");
        fs::create_dir(directory.join("node")).unwrap();
        fs::write(directory.join("node/online"), "0,3\n").unwrap();
        fs::create_dir_all(cgroup.join("cgroup.subtree_control")).unwrap();

        let error = Topology::open_at(directory, &directory.join("status"), &cgroup, 0)
            .err()
            .unwrap();
        assert!(
            error
                .to_string()
                .contains("requires the cgroup v2 cpuset controller")
        );
        assert!(error.to_string().contains(&cgroup.display().to_string()));
    }

    #[test]
    fn prefers_free_capacity_and_keeps_single_node_admission_unchanged() {
        let fixtures = tempfile::tempdir().unwrap();
        let topology = topology(fixtures.path(), 8388608, 1024);
        let host = mem(16384, 14000);
        let config = config(1);
        let samples = topology.sample(&host).unwrap();
        let mut usage = HashMap::new();
        assert_eq!(
            choose(&[], &usage, Oversubscription::default(), &config).unwrap(),
            None
        );
        assert_eq!(
            choose(&samples, &usage, Oversubscription::default(), &config).unwrap(),
            Some(0)
        );
        let mut used = Usage::default();
        used.total.add(&config, 0);
        used.profile.add(&config, 0);
        usage.insert(0, used);
        assert_eq!(
            choose(&samples, &usage, Oversubscription::default(), &config).unwrap(),
            Some(3)
        );
        let diagnostic = samples[0].diagnostics(Oversubscription::default(), &usage);
        assert_eq!(diagnostic.node, 0);
        assert_eq!(diagnostic.committed_vcpus, 1);
        assert_eq!(diagnostic.memory_limit_mib, 7680);
    }

    #[test]
    fn legacy_commitment_counts_on_every_eligible_node() {
        let fixtures = tempfile::tempdir().unwrap();
        let topology = topology(fixtures.path(), 8388608, 0);
        let host = mem(16384, 14000);
        let samples = topology.sample(&host).unwrap();
        let existing = config(1);
        let mut request = config(2);
        let mut usage = HashMap::new();
        let policy = Oversubscription { cpu: 2, memory: 1 };
        request.placement.as_mut().unwrap().cpu_oversubscription = Some(1);

        topology.charge(&mut usage, None, &existing, 0, true);
        for id in [0, 3] {
            assert_eq!(usage[&id].total.vcpus, 1);
            assert_eq!(usage[&id].total.memory, memory_mib(&existing.resources));
            assert_eq!(usage[&id].profile.vcpus, 1);
        }
        assert!(matches!(
            choose(&samples, &usage, policy, &request),
            Err(VmmError::HostCapacity {
                resource: "NUMA node profile vCPU",
                limit: 2,
                current: 1,
            })
        ));

        usage.clear();
        topology.charge(&mut usage, Some(0), &existing, 0, true);
        assert_eq!(choose(&samples, &usage, policy, &request).unwrap(), Some(3));
    }

    #[test]
    fn skips_zero_limit_nodes_and_reports_capacity_when_none_fit() {
        let fixtures = tempfile::tempdir().unwrap();
        let mut topology = topology(fixtures.path(), 8388608, 0);
        topology.nodes[0].reserve_mib = topology.nodes[0].memory_mib;
        let host = mem(16384, 14000);
        let samples = topology.sample(&host).unwrap();
        let request = config(1);
        let usage = HashMap::new();
        assert_eq!(
            choose(&samples, &usage, Oversubscription::default(), &request).unwrap(),
            Some(3)
        );
        assert!(matches!(
            choose(&samples[..1], &usage, Oversubscription::default(), &request),
            Err(VmmError::HostCapacity {
                resource: "NUMA node memory",
                limit: 0,
                current: 0,
            })
        ));
        assert!(matches!(
            choose(
                &samples,
                &usage,
                Oversubscription { cpu: 0, memory: 1 },
                &request
            ),
            Err(VmmError::HostCapacity {
                resource: "NUMA node vCPU",
                limit: 0,
                current: 0,
            })
        ));
    }

    #[test]
    fn enforces_per_node_and_workload_ceilings_even_with_host_headroom() {
        let fixtures = tempfile::tempdir().unwrap();
        let topology = topology(fixtures.path(), 8388608, 1024);
        let mut oversized = config(3);
        let host = mem(16384, 14000);
        let samples = topology.sample(&host).unwrap();
        let usage = HashMap::new();
        assert!(matches!(
            choose(&samples, &usage, Oversubscription::default(), &oversized),
            Err(VmmError::HostCapacity {
                resource: "NUMA node vCPU",
                limit: 2,
                ..
            })
        ));
        let oversubscribed = Oversubscription { cpu: 2, memory: 1 };
        assert_eq!(
            choose(&samples, &usage, oversubscribed, &oversized).unwrap(),
            Some(0)
        );
        oversized.placement.as_mut().unwrap().cpu_oversubscription = Some(1);
        assert!(matches!(
            choose(&samples, &usage, oversubscribed, &oversized),
            Err(VmmError::HostCapacity {
                resource: "NUMA node profile vCPU",
                limit: 2,
                ..
            })
        ));
    }

    #[test]
    fn charges_non_swappable_memory_and_local_pressure_on_each_node() {
        let fixtures = tempfile::tempdir().unwrap();
        let topology = topology(fixtures.path(), 8388608, 1024);
        let host = Memory {
            swap: 8192,
            swap_free: 8192,
            ..mem(16384, 10000)
        };
        let mut samples = topology.sample(&host).unwrap();
        samples[0].memory.available = 1024;
        let mut config = config(1);
        let oversubscribed = Oversubscription { cpu: 8, memory: 2 };
        let mut usage = HashMap::new();
        let mut used = Usage::default();
        // Commit almost all node 3 physical RAM to non-swappable workloads.
        for _ in 0..4 {
            used.total.add(&config, 0);
        }
        usage.insert(3, used);
        assert_eq!(
            choose(&samples, &usage, oversubscribed, &config).unwrap(),
            Some(3)
        );
        config.placement.as_mut().unwrap().memory_oversubscription = Some(1);
        assert!(matches!(
            choose(&samples, &usage, oversubscribed, &config),
            Err(VmmError::HostCapacity {
                resource: "NUMA node non-swappable memory",
                ..
            })
        ));
    }
}
