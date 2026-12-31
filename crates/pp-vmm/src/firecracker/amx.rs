//! Hides AMX from new guests. Firecracker 1.14.1 does not save the register that
//! tells the guest kernel when AMX is first used (IA32_XFD). A program that starts
//! using AMX in a restored guest then silently loses its data. Every prepared
//! start, snapshot and wake restores a guest. Fixed in Firecracker 1.19.0 (#6302).
use super::{CreateCheck, Machine};
use serde_json::{Value, json};
use std::{fs::File, io, os::fd::AsRawFd, sync::OnceLock};

/// CPUID bits that offer AMX: leaf, subleaf, register, bits.
const OFFERS: [(u32, u32, &str, &[u32]); 4] = [
    // AMX-BF16, AMX-TILE and AMX-INT8.
    (0x7, 0, "edx", &[22, 24, 25]),
    // AMX-FP16.
    (0x7, 1, "eax", &[21]),
    // AMX-COMPLEX.
    (0x7, 1, "edx", &[8]),
    // The two register states. The guest cannot enable what is not listed.
    (0xd, 0, "eax", &[17, 18]),
];

/// One CPUID entry as KVM lists it.
#[repr(C)]
#[derive(Clone, Copy, Default)]
struct Entry {
    leaf: u32,
    subleaf: u32,
    flags: u32,
    eax: u32,
    ebx: u32,
    ecx: u32,
    edx: u32,
    padding: [u32; 3],
}

impl Machine {
    /// Call before the first boot. Firecracker saves the choice with the guest, so
    /// it also holds after a restore. Where KVM offers no AMX, nothing changes.
    pub(super) fn hide_amx(&self, check: CreateCheck<'_>) -> io::Result<()> {
        #[cfg(test)]
        if std::env::var_os("PP_TEST_SHOW_AMX").is_some() {
            return Ok(());
        }
        let Some(template) = host_template()? else {
            return Ok(());
        };
        self.api_checked("PUT", "/cpu-config", template.clone(), check)
            .map(drop)
    }
}

/// None if KVM offers no AMX. The answer stays the same while the host runs.
pub(super) fn host_template() -> io::Result<Option<&'static Value>> {
    static TEMPLATE: OnceLock<Option<Value>> = OnceLock::new();
    if TEMPLATE.get().is_none() {
        let _ = TEMPLATE.set(template(&kvm_entries()?));
    }
    Ok(TEMPLATE.get().and_then(Option::as_ref))
}

/// What KVM can offer a guest on this host.
fn kvm_entries() -> io::Result<Vec<Entry>> {
    const GET_SUPPORTED_CPUID: libc::Ioctl = libc::_IOWR::<[u32; 2]>(0xae, 0x05);
    const MAX: usize = 256;
    #[repr(C)]
    struct List {
        count: u32,
        padding: u32,
        entries: [Entry; MAX],
    }
    let mut list = List {
        count: MAX as u32,
        padding: 0,
        entries: [Entry::default(); MAX],
    };
    let kvm = File::open("/dev/kvm")?;
    // SAFETY: KVM writes at most `count` entries behind the 8-byte header.
    if unsafe { libc::ioctl(kvm.as_raw_fd(), GET_SUPPORTED_CPUID, &mut list) } == -1 {
        return Err(io::Error::last_os_error());
    }
    let listed = list.entries.get(..list.count as usize);
    Ok(listed.ok_or(io::ErrorKind::InvalidData)?.to_vec())
}

/// Firecracker refuses to boot if a template names an entry that KVM does not list,
/// so those are left out. The bits in 0xd are no guide: KVM lists them only to a
/// process that asked for AMX, as Firecracker does.
fn template(listed: &[Entry]) -> Option<Value> {
    let find = |leaf, subleaf| {
        listed
            .iter()
            .find(|entry| (entry.leaf, entry.subleaf) == (leaf, subleaf))
    };
    if find(0x7, 0)?.edx & (1 << 24) == 0 {
        return None;
    }
    let modifiers: Vec<_> = OFFERS
        .iter()
        .filter(|(leaf, subleaf, ..)| find(*leaf, *subleaf).is_some())
        .map(|(leaf, subleaf, register, bits)| {
            let bitmap: String = (0..32)
                .rev()
                .map(|bit| if bits.contains(&bit) { '0' } else { 'x' })
                .collect();
            json!({
                "leaf": format!("{leaf:#x}"), "subleaf": format!("{subleaf:#x}"),
                // The subleaf is part of the key.
                "flags": 1,
                "modifiers": [{"register": register, "bitmap": format!("0b{bitmap}")}],
            })
        })
        .collect();
    Some(json!({"cpuid_modifiers": modifiers}))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(leaf: u32, subleaf: u32, edx: u32) -> Entry {
        Entry {
            leaf,
            subleaf,
            edx,
            ..Entry::default()
        }
    }

    #[test]
    fn the_template_clears_only_the_bits_that_offer_amx() {
        let listed = [entry(7, 0, 1 << 24), entry(7, 1, 0), entry(0xd, 0, 0)];
        let template = template(&listed).unwrap();
        let modifiers = template["cpuid_modifiers"].as_array().unwrap();
        assert_eq!(modifiers.len(), OFFERS.len());
        assert_eq!(
            modifiers[0],
            json!({
                "leaf": "0x7", "subleaf": "0x0", "flags": 1,
                "modifiers": [{"register": "edx", "bitmap": "0bxxxxxx00x0xxxxxxxxxxxxxxxxxxxxxx"}],
            })
        );
        assert_eq!(
            modifiers[3]["modifiers"][0]["bitmap"],
            "0bxxxxxxxxxxxxx00xxxxxxxxxxxxxxxxx"
        );
    }

    #[test]
    fn the_template_names_only_what_kvm_lists() {
        let listed = [entry(7, 0, 1 << 24), entry(0xd, 0, 0), entry(0xd, 1, 0)];
        let template = template(&listed).unwrap();
        let names: Vec<_> = template["cpuid_modifiers"]
            .as_array()
            .unwrap()
            .iter()
            .map(|entry| (entry["leaf"].as_str(), entry["subleaf"].as_str()))
            .collect();
        assert_eq!(
            names,
            [(Some("0x7"), Some("0x0")), (Some("0xd"), Some("0x0"))]
        );
    }

    #[test]
    fn a_host_without_amx_gets_no_template() {
        assert!(template(&[entry(7, 0, 0), entry(7, 1, 0), entry(0xd, 0, 0)]).is_none());
        assert!(template(&[]).is_none());
    }
}
