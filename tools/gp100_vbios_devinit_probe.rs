//! Offline-only GP100 PROM parser probe; prints offsets/sizes, never payload bytes.
#[path = "../src/nvidia/src/gpu/gp100_vbios_devinit.rs"]
mod parser;

fn app(name: &str, a: parser::PmuApplication<'_>) {
    println!("{name} type={} target={} desc={:#x}+{:#x} boot={:#x}+{:#x} code={:#x}+{:#x} data={:#x}+{:#x} entry={:#x} args={:#x}",
        a.app_type, a.target, a.descriptor.physical, a.descriptor.bytes.len(),
        a.boot.physical, a.boot.bytes.len(), a.code.physical, a.code.bytes.len(),
        a.data.physical, a.data.bytes.len(), a.entry, a.args);
}

fn main() {
    let path = std::env::args_os().nth(1).expect("ROM path");
    let bytes = std::fs::read(path).expect("read ROM");
    let p = parser::parse(&bytes).expect("parse GP100 ROM");
    println!(
        "map legacy={:#x} efi={:#x} declared_end={:#x} bit={:#x} pmu_table={:#x}+{:#x}",
        p.legacy_bytes,
        p.efi_bytes,
        p.declared_end,
        p.bit_offset,
        p.pmu_table.physical,
        p.pmu_table.bytes.len()
    );
    app("pre_os", p.pre_os);
    app("devinit", p.devinit);
    println!(
        "tables={:#x}+{:#x} scripts={:#x}+{:#x}",
        p.tables.physical,
        p.tables.bytes.len(),
        p.scripts.physical,
        p.scripts.bytes.len()
    );
}
