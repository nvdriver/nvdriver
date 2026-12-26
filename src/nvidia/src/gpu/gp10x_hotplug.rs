//! The plug events that a Pascal card records for its display connectors.
//!
//! `[T]` 580.178.04 on a GTX 1070 (mmiotrace), with every pad powered down except the one in use: it clears the AUX
//! events (`0xdc60 = 0xffff_ffff`) and enables three of the four kinds on all seven channels
//! (`0xdc68 = 0x0777_7777`). Then it enables both edges (`0xdc08`, `0xdc88`) of the GPIO lines that the DCB lists as
//! HOTPLUG_A..G, which are lines 14, 17, 18, 24 and 27 on that board. Its interrupt service writes to `0xdc00` and
//! `0xdc80` to clear what they recorded. The bits have the meaning that nouveau gives them (`gk104_gpio_intr_stat`,
//! `gk104_aux_stat`).
//!
//! `[O]` The same card under this driver records the events although none is enabled. Writing a 1 clears a bit, and
//! this driver's own probes (AUX, and DDC on a hybrid pad) record none.

use crate::gpu::bar0_poll::is_pri_fault_word;
use crate::gpu::display_outputs::BoardDisplayInfo;
use crate::gpu::gp100_voltage::GPIO_LINE_BASE;
use crate::gpu::gp10x_aux::{sink_present, AUX_PORTS};
use crate::gpu::registers::RegisterIo;

/// What recorded events: the edges of GPIO lines 0 to 15, those of lines 16 to 31, and the AUX channels.
const RECORDS: [u32; 3] = [0xdc00, 0xdc80, 0xdc60];
const LINES_PER_RECORD: u32 = 16;
const AUX_RECORD: usize = 2;
/// Both edges of the first line in its record. The bits of line `n` are `n` higher.
const BOTH_EDGES: u32 = 0x0001_0001;
/// AUX channel 0 plugged, unplugged, or interrupted by its sink. The fourth kind is the end of a transaction, which
/// tells nothing here. The bits of channel `n` are `4 * n` higher.
const AUX_KINDS: u32 = 0x7;
/// The level of a GPIO line, in the register of the line.
const LINE_LEVEL: u32 = 1 << 14;

/// The bits of each of [`RECORDS`] that are about the connector of output `idx`.
fn events_of(board: &BoardDisplayInfo, idx: usize) -> [u32; RECORDS.len()] {
    let mut bits = [0; RECORDS.len()];
    if let Some(pin) = board.hpd_gpio_for_output(idx) {
        let line = u32::from(pin.pin);
        if line < 2 * LINES_PER_RECORD {
            bits[(line / LINES_PER_RECORD) as usize] = BOTH_EDGES << (line % LINES_PER_RECORD);
        }
    }
    if let Some(port) = board.aux_port_for_output(idx).map(u32::from) {
        if port < AUX_PORTS {
            bits[AUX_RECORD] = AUX_KINDS << (4 * port);
        }
    }
    bits
}

/// The outputs (bit per output) that need a new look: their connector recorded an event since the last call, or it has
/// neither a hot-plug line nor an AUX channel that could. The events are cleared here, so the next call finds one that
/// comes during the look. All outputs when a register does not answer.
pub fn take_changed<R: RegisterIo>(regs: &mut R, board: &BoardDisplayInfo) -> u32 {
    let mut recorded = [0; RECORDS.len()];
    for (value, reg) in recorded.iter_mut().zip(RECORDS) {
        *value = match regs.read32(reg) {
            Ok(v) if !is_pri_fault_word(v) => v,
            _ => return u32::MAX,
        };
    }
    let mut changed = 0u32;
    let mut taken = [0u32; RECORDS.len()];
    let mut idx = 0usize;
    while idx < board.outputs.output_count() && idx < 32 {
        let (mut known, mut found) = (0, 0);
        for ((own, value), taken) in events_of(board, idx).iter().zip(recorded).zip(&mut taken) {
            known |= own;
            found |= own & value;
            *taken |= own & value;
        }
        if known == 0 || found != 0 {
            changed |= 1 << idx;
        }
        idx += 1;
    }
    for (bits, reg) in taken.iter().zip(RECORDS) {
        if *bits != 0 && regs.write32(reg, *bits).is_err() {
            return u32::MAX;
        }
    }
    changed
}

/// `true` when something is plugged into the connector of output `idx`, whether it answers or not.
pub fn plugged<R: RegisterIo>(regs: &mut R, board: &BoardDisplayInfo, idx: usize) -> bool {
    match board.hpd_gpio_for_output(idx) {
        Some(pin) => matches!(
            regs.read32(GPIO_LINE_BASE + 4 * u32::from(pin.pin)),
            Ok(v) if !is_pri_fault_word(v) && (v & LINE_LEVEL != 0) != pin.active_low
        ),
        None => board
            .aux_port_for_output(idx)
            .is_some_and(|port| sink_present(regs, u32::from(port))),
    }
}

#[cfg(test)]
#[path = "gp10x_hotplug_tests.rs"]
pub(crate) mod tests;
