use super::host::{check_capacity, memory_mib};
use crate::{CapacityDiagnostics, MachineConfig, VmmError};
use std::{fs, io};

#[derive(Clone, Copy, Debug)]
pub struct Oversubscription {
    pub cpu: u8,
    pub memory: u8,
}

impl Default for Oversubscription {
    fn default() -> Self {
        Self { cpu: 1, memory: 1 }
    }
}

impl Oversubscription {
    pub(super) fn effective(self, config: &MachineConfig) -> Self {
        let Some(profile) = &config.placement else {
            return self;
        };
        self.with_ceilings(
            profile.cpu_oversubscription,
            profile.memory_oversubscription,
        )
    }

    pub fn with_ceilings(self, cpu: Option<u8>, memory: Option<u8>) -> Self {
        Self {
            cpu: self.cpu.min(cpu.unwrap_or(self.cpu)),
            memory: self.memory.min(memory.unwrap_or(self.memory)),
        }
    }

    pub(super) fn check_cpu(
        self,
        cpus: u64,
        config: &MachineConfig,
        host_committed: u64,
        profile_committed: u64,
    ) -> Result<(), VmmError> {
        let requested = u64::from(config.resources.vcpu.get());
        check_commitment(
            "vCPU",
            cpus * u64::from(self.cpu),
            host_committed,
            requested,
        )?;
        check_commitment(
            "profile vCPU",
            cpus * u64::from(self.effective(config).cpu),
            profile_committed,
            requested,
        )
    }
}

fn check_commitment(
    resource: &'static str,
    limit: u64,
    committed: u64,
    needed: u64,
) -> Result<(), VmmError> {
    if committed.saturating_add(needed) > limit {
        return Err(VmmError::HostCapacity {
            resource,
            limit: limit.try_into().unwrap_or(u32::MAX),
            current: committed.try_into().unwrap_or(u32::MAX),
        });
    }
    Ok(())
}

#[derive(Clone, Copy, Default)]
pub(super) struct Commitment {
    pub vcpus: u64,
    pub memory: u64,
    pub swappable: u64,
}

impl Commitment {
    pub fn add(&mut self, config: &MachineConfig, swap_mib: u64) {
        self.vcpus += u64::from(config.resources.vcpu.get());
        self.memory += memory_mib(&config.resources);
        self.swappable += swap_mib;
    }
}

#[derive(Clone, Copy)]
pub(super) struct Memory {
    pub total: u64,
    pub available: u64,
    pub swap: u64,
    pub swap_free: u64,
    pub pressure: bool,
}

impl Memory {
    pub fn read(policy: Oversubscription) -> io::Result<Self> {
        let meminfo = fs::read_to_string("/proc/meminfo")?;
        let (swap, swap_free, pressure) = if policy.memory > 1 {
            let (swap, swap_free) = disk_swap(&fs::read_to_string("/proc/swaps")?)?;
            (swap, swap_free, swap > 0 && full_memory_pressure()?)
        } else {
            (0, 0, false)
        };
        Ok(Self {
            total: meminfo_mib(&meminfo, "MemTotal")?,
            available: meminfo_mib(&meminfo, "MemAvailable")?,
            swap,
            swap_free,
            pressure,
        })
    }

    pub fn require_swap(&self) -> io::Result<()> {
        if self.swap == 0 || self.swap_free < self.swap_reserve() {
            return Err(io::Error::other(
                "memory oversubscription above 1 requires enabled disk swap with at least 256 MiB and 10% free",
            ));
        }
        Ok(())
    }

    pub fn refresh_swap(&mut self) -> io::Result<()> {
        (self.swap, self.swap_free) = disk_swap(&fs::read_to_string("/proc/swaps")?)?;
        Ok(())
    }

    fn swap_reserve(&self) -> u64 {
        self.swap.div_ceil(10).max(256)
    }

    pub fn swap_mib(&self, policy: Oversubscription, config: &MachineConfig) -> u64 {
        self.backed_guest_mib(
            policy.effective(config).memory,
            u64::from(config.resources.memory_mb.get()),
        )
    }

    pub fn backed_guest_mib(&self, ratio: u8, guest: u64) -> u64 {
        if ratio > 1 && self.swap_free.saturating_sub(self.swap_reserve()) >= guest {
            guest
        } else {
            0
        }
    }

    pub fn memory_limit(&self, reserve: u64, ratio: u8) -> u64 {
        let usable = self.total.saturating_sub(reserve);
        usable
            .saturating_mul(u64::from(ratio))
            .min(usable.saturating_add(self.swap.saturating_sub(self.swap_reserve())))
    }

    pub fn check_pressure(
        &self,
        reserve: u64,
        requested: u64,
        using_swap: bool,
    ) -> Result<(), VmmError> {
        if self.pressure || using_swap && self.require_swap().is_err() {
            return check_capacity("memory pressure", 0, 0, 1);
        }
        check_capacity(
            "available memory",
            self.available.saturating_sub(reserve),
            0,
            requested,
        )
    }

    pub fn check(
        &self,
        cpus: u64,
        reserve: u64,
        policy: Oversubscription,
        current: &Commitment,
        profile: &Commitment,
        config: &MachineConfig,
    ) -> Result<(), VmmError> {
        self.check_with_swap(
            cpus,
            reserve,
            policy,
            (current, profile),
            config,
            self.swap_mib(policy, config),
        )
    }

    pub(super) fn check_with_swap(
        &self,
        cpus: u64,
        reserve: u64,
        policy: Oversubscription,
        (current, profile): (&Commitment, &Commitment),
        config: &MachineConfig,
        swap_mib: u64,
    ) -> Result<(), VmmError> {
        let mut requested = Commitment::default();
        requested.add(config, swap_mib);
        let effective = policy.effective(config);
        policy.check_cpu(cpus, config, current.vcpus, profile.vcpus)?;
        check_commitment(
            "memory",
            self.memory_limit(reserve, policy.memory),
            current.memory,
            requested.memory,
        )?;
        check_commitment(
            "profile memory",
            self.memory_limit(reserve, effective.memory),
            profile.memory,
            requested.memory,
        )?;
        let usable = self.total.saturating_sub(reserve);
        check_commitment(
            "non-swappable memory",
            usable,
            current.memory - current.swappable,
            requested.memory - requested.swappable,
        )?;
        self.check_pressure(
            reserve,
            requested.memory,
            current.memory + requested.memory > usable,
        )
    }

    pub fn uncommitted(self, reserve: u64, policy: Oversubscription) -> Self {
        // Project an empty host against the configured commitment budget.
        // Live availability and swap pressure are sampled only for headroom.
        Self {
            available: self
                .memory_limit(reserve, policy.memory)
                .saturating_add(reserve),
            swap_free: self.swap,
            pressure: false,
            ..self
        }
    }

    pub fn reclaim(&mut self, mib: u64) {
        self.available = self.available.saturating_add(mib).min(self.total);
    }

    pub fn project(&mut self, memory: u64, swap: u64) {
        self.available = self.available.saturating_sub(memory);
        self.swap_free = self.swap_free.saturating_sub(swap);
    }

    pub fn diagnostics(
        &self,
        cpus: u64,
        reserve: u64,
        policy: Oversubscription,
        usage: Commitment,
    ) -> CapacityDiagnostics {
        CapacityDiagnostics {
            host_logical_cpus: cpus,
            cpu_oversubscription: policy.cpu,
            committed_vcpus: usage.vcpus,
            vcpu_limit: cpus * u64::from(policy.cpu),
            host_memory_mib: self.total,
            available_memory_mib: self.available,
            memory_reserve_mib: reserve,
            memory_oversubscription: policy.memory,
            committed_memory_mib: usage.memory,
            memory_limit_mib: self.memory_limit(reserve, policy.memory),
            disk_swap_mib: self.swap,
            free_disk_swap_mib: self.swap_free,
            memory_full_pressure: self.pressure,
        }
    }
}

fn full_memory_pressure() -> io::Result<bool> {
    let psi = fs::read_to_string("/proc/pressure/memory").map_err(|error| {
        io::Error::other(format!(
            "disk-backed memory oversubscription requires Linux memory PSI: {error}"
        ))
    })?;
    psi.lines()
        .find_map(|line| line.strip_prefix("full avg10="))
        .and_then(|value| value.split_ascii_whitespace().next())
        .and_then(|value| value.parse::<f64>().ok())
        .map(|full| full >= 1.0)
        .ok_or_else(|| io::Error::other("missing memory full PSI avg10"))
}

fn meminfo_mib(contents: &str, name: &str) -> io::Result<u64> {
    contents
        .lines()
        .find_map(|line| {
            let (key, value) = line.split_once(':')?;
            (key == name)
                .then(|| value.split_ascii_whitespace().next()?.parse::<u64>().ok())
                .flatten()
        })
        .map(|kib| kib / 1024)
        .ok_or_else(|| io::Error::other(format!("missing {name} in /proc/meminfo")))
}

fn disk_swap(contents: &str) -> io::Result<(u64, u64)> {
    let mut total = 0u64;
    let mut free = 0u64;
    for line in contents.lines().skip(1) {
        let mut fields = line.split_ascii_whitespace();
        let Some(path) = fields.next() else { continue };
        // zram is backed by the same physical memory counted in MemTotal.
        if path.starts_with("/dev/zram") {
            continue;
        }
        let mut size_and_used = fields.skip(1).take(2).map(str::parse::<u64>);
        let (Some(Ok(size)), Some(Ok(used))) = (size_and_used.next(), size_and_used.next()) else {
            return Err(io::Error::other("invalid /proc/swaps accounting"));
        };
        total += size;
        free += size.saturating_sub(used);
    }
    Ok((total / 1024, free / 1024))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FakeVmm, Vmm};

    #[test]
    fn cpu_profile_ceiling_and_host_swap_backing_each_gate_admission() {
        let mut profile = pp_profile::built_in_profiles().unwrap().remove(0);
        profile.admission.cpu_oversubscription = Some(1);
        let mut config = MachineConfig {
            placement: Some((&profile).into()),
            image: FakeVmm::default().prepare_image(&profile.guest).unwrap(),
            resources: profile.resources,
            max_per_node: None,
            egress: profile.egress,
            readiness: profile.readiness,
        };
        let policy = Oversubscription { cpu: 4, memory: 4 };
        config.resources.vcpu = 32.try_into().unwrap();
        assert!(matches!(
            policy.check_cpu(7, &config, 0, 0),
            Err(VmmError::HostCapacity {
                resource: "vCPU",
                limit: 28,
                current: 0
            })
        ));
        assert!(matches!(
            policy.check_cpu(8, &config, 0, 0),
            Err(VmmError::HostCapacity {
                resource: "profile vCPU",
                limit: 8,
                current: 0
            })
        ));
        policy.check_cpu(32, &config, 0, 0).unwrap();
        config.resources.vcpu = std::num::NonZeroU16::MIN;
        let mut memory = Memory {
            total: 8192,
            available: 4096,
            swap: 8192,
            swap_free: 8192,
            pressure: false,
        };
        let mut same_profile = Commitment::default();
        for _ in 0..5 {
            same_profile.add(&config, memory.swap_mib(policy, &config));
        }
        assert_eq!(memory_mib(&config.resources), 1728);
        assert!(matches!(
            memory.check(5, 1024, policy, &same_profile, &same_profile, &config),
            Err(VmmError::HostCapacity {
                resource: "profile vCPU",
                limit: 5,
                current: 5
            })
        ));
        config.placement.as_mut().unwrap().cpu_oversubscription = None;
        memory
            .check(5, 1024, policy, &same_profile, &same_profile, &config)
            .unwrap();
        memory.swap_free = 256;
        assert!(matches!(
            memory.check(5, 1024, policy, &same_profile, &same_profile, &config),
            Err(VmmError::HostCapacity {
                resource: "memory pressure",
                ..
            })
        ));
        memory.swap = 0;
        assert!(memory.require_swap().is_err());
        assert_eq!(memory.swap_mib(policy, &config), 0);
        assert!(matches!(
            memory.check(5, 1024, policy, &same_profile, &same_profile, &config),
            Err(VmmError::HostCapacity {
                resource: "memory",
                limit: 7168,
                ..
            })
        ));
    }

    #[test]
    fn disk_swap_excludes_zram() {
        let swaps = "Filename Type Size Used Priority\n/dev/zram0 partition 8192 0 100\n/swapfile file 4096 1024 -1\n";
        assert_eq!(disk_swap(swaps).unwrap(), (4, 3));
    }
}
