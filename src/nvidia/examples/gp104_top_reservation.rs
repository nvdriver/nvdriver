use nv_rs_core::gpu::gp104_top_reservation::{AllocationBounds, Plan, TARGET_BDF};

const USAGE: &str = "Usage: cargo run --offline -p nv-rs-core --example gp104_top_reservation -- --reserve BDF PCI_ID BOOT0 CSTATUS CURRENT_LIMIT_MIB SCRATCH_MIB WPR1_LO WPR1_HI WPR2_LO WPR2_HI [--check-bounds ENGINE_CURSOR RM_VIDEO_LAST UVM_MAX_ADDRESS]\nPCI_ID is device:vendor packed as u32 (0x1b8710de). Register words and addresses accept 0x-prefixed hex. Supply confirmed inputs from one quiescent GPU. This command performs no hardware I/O and emits a proposed vram_limit_mb_map entry; keep all other entries.";

fn number(text: &str) -> Result<u64, String> {
    if let Some(hex) = text.strip_prefix("0x") {
        u64::from_str_radix(hex, 16)
    } else {
        text.parse()
    }
    .map_err(|_| format!("Invalid number: {text}"))
}

fn word(text: &str) -> Result<u32, String> {
    u32::try_from(number(text)?).map_err(|_| format!("Not a u32: {text}"))
}

fn run(args: &[String]) -> Result<(), String> {
    if !matches!(args.len(), 11 | 15) || args[0] != "--reserve" {
        return Err(USAGE.to_owned());
    }
    if args[1] != TARGET_BDF {
        return Err(format!("Expected diagnostic PCI function {TARGET_BDF}"));
    }
    let plan = Plan::from_snapshot(
        word(&args[2])?,
        word(&args[3])?,
        word(&args[4])?,
        word(&args[5])?,
        word(&args[6])?,
        [
            word(&args[7])?,
            word(&args[8])?,
            word(&args[9])?,
            word(&args[10])?,
        ],
    )
    .map_err(|error| format!("Reservation rejected: {error:?}"))?;
    if args.len() == 15 {
        if args[11] != "--check-bounds" {
            return Err(USAGE.to_owned());
        }
        let bounds = AllocationBounds {
            engine_cursor: number(&args[12])?,
            rm_video_last: number(&args[13])?,
            uvm_max_address: number(&args[14])?,
        };
        if !plan.excludes(bounds) {
            return Err(format!(
                "Supplied allocator bounds reach scratch: {bounds:x?}"
            ));
        }
        println!("All three supplied issuance bounds exclude scratch.");
    } else {
        println!("Planned bounds only; no runtime reservation or detach verified.");
    }
    let bounds = plan.expected_bounds();
    println!("vram_limit_mb_map entry {}={}", TARGET_BDF, plan.limit_mb());
    println!(
        "Scratch [0x{:x}, 0x{:x})",
        plan.scratch().start,
        plan.scratch().end
    );
    println!("Expected bounds {bounds:x?}");
    Ok(())
}

fn main() -> std::process::ExitCode {
    if let Err(error) = run(&std::env::args().skip(1).collect::<Vec<_>>()) {
        eprintln!("{error}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
