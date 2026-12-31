//! Hides AMX from new guests. Firecracker 1.14.1 does not save the register that
//! tells the guest kernel when AMX is first used (IA32_XFD). A program that starts
//! using AMX in a restored guest then silently loses its data. Every prepared
//! start, snapshot and wake restores a guest. Fixed in Firecracker 1.19.0 (#6302).
use super::{CreateCheck, Machine};
use serde_json::{Value, json};
use std::{arch::x86_64::__cpuid_count, io};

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

impl Machine {
    /// Call before the first boot. Firecracker saves the choice with the guest, so
    /// it also holds after a restore. Without AMX in the processor nothing changes.
    pub(super) fn hide_amx(&self, check: CreateCheck<'_>) -> io::Result<()> {
        #[cfg(test)]
        if std::env::var_os("PP_TEST_SHOW_AMX").is_some() {
            return Ok(());
        }
        if !host_has_amx() {
            return Ok(());
        }
        self.api_checked("PUT", "/cpu-config", template(), check)
            .map(drop)
    }
}

pub(super) fn host_has_amx() -> bool {
    // Leaf 7 exists on every processor that Firecracker supports.
    __cpuid_count(0x7, 0).edx & (1 << 24) != 0
}

fn template() -> Value {
    let modifiers = OFFERS.map(|(leaf, subleaf, register, bits)| {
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
    });
    json!({"cpuid_modifiers": modifiers})
}

#[test]
fn the_template_clears_only_the_bits_that_offer_amx() {
    let template = template();
    let edx = &template["cpuid_modifiers"][0];
    assert_eq!(
        (&edx["leaf"], &edx["subleaf"]),
        (&json!("0x7"), &json!("0x0"))
    );
    assert_eq!(
        edx["modifiers"][0],
        json!({"register": "edx", "bitmap": "0bxxxxxx00x0xxxxxxxxxxxxxxxxxxxxxx"})
    );
    assert_eq!(
        template["cpuid_modifiers"][3]["modifiers"][0]["bitmap"],
        "0bxxxxxxxxxxxxx00xxxxxxxxxxxxxxxxx"
    );
}
