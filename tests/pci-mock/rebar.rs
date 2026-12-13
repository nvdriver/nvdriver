// SPDX-License-Identifier: MIT
//! Link the actual no_std probe into the C fixtures. No emulated Rust policy.
#![no_std]
#[path = "../../src/nvidia/kernel/pci_rebar.rs"]
mod pci_rebar;
