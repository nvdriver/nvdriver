//! Stock-parity parser for `NVreg_RegistryDwords` and `NVreg_RegistryDwordsPerDevice`.
//!
//! Matches 580 `os-registry.c` (`pci_str_to_bdf`, `nv_parse_per_device_option_string`)
//! and `rm_parse_option_string` / `RmWriteRegistryDword` (ASCII whitespace removal,
//! `;`-separated `key=value` tokens, `simple_strtoul(..., 0)` wrapping to `u32`,
//! and `pci=DDDD:BB:DD.F` / `DDDD:BB:DD` / `BB:DD` per-device selectors).

use crate::gpu::gv100::load::access::PciAddress;

/// Iterates bytes of `input` with ASCII whitespace (`isspace`: space and `\t`..=`\r`)
/// removed, matching stock `rm_remove_spaces`.
pub fn strip_spaces(input: &[u8]) -> impl Iterator<Item = u8> + Clone + '_ {
    input
        .iter()
        .copied()
        .filter(|byte| !matches!(byte, b' ' | b'\t'..=b'\r'))
}

/// Splits a semicolon-separated option string into valid `(name, value)` slices.
///
/// Rejects tokens with no `=`, multiple `=`, or an empty name/value after whitespace removal,
/// matching stock `rm_parse_option_string` and `nv_parse_per_device_option_string`.
pub fn assignments(input: &[u8]) -> impl Iterator<Item = (&[u8], &[u8])> {
    input.split(|&byte| byte == b';').filter_map(|token| {
        let mut parts = token.split(|&byte| byte == b'=');
        let name = parts.next()?;
        let value = parts.next()?;
        if strip_spaces(name).next().is_none()
            || strip_spaces(value).next().is_none()
            || parts.next().is_some()
        {
            return None;
        }
        Some((name, value))
    })
}

fn digit(byte: u8) -> Option<u32> {
    match byte.to_ascii_lowercase() {
        b'0'..=b'9' => Some(u32::from(byte - b'0')),
        b'a'..=b'f' => Some(u32::from(byte - b'a') + 10),
        _ => None,
    }
}

/// Parses an unsigned integer prefix with Linux `simple_strtoul(..., base)` semantics
/// truncated to `u32`. Returns `(value, consumed_any_digit)`.
pub fn parse_number<I: Iterator<Item = u8> + Clone>(
    input: &mut core::iter::Peekable<I>,
    mut base: u32,
) -> (u32, bool) {
    let mut consumed = false;
    if input.peek() == Some(&b'0') {
        let mut prefix = input.clone();
        prefix.next();
        if matches!(base, 0 | 16)
            && matches!(prefix.next(), Some(b'x' | b'X'))
            && (base == 16 || prefix.peek().is_some_and(u8::is_ascii_hexdigit))
        {
            *input = prefix;
            base = 16;
            consumed = true;
        } else if base == 0 {
            base = 8;
        }
    }
    if base == 0 {
        base = 10;
    }
    let mut value = 0u32;
    while let Some(next) = input.peek().copied().and_then(digit).filter(|&d| d < base) {
        input.next();
        value = value.wrapping_mul(base).wrapping_add(next);
        consumed = true;
    }
    (value, consumed)
}

/// Parses a `pci=` selector string matching stock `os-registry.c:pci_str_to_bdf`.
///
/// Supports `BB:DD`, `DDDD:BB:DD`, `BB:DD.F`, and `DDDD:BB:DD.F` (hex domain/bus/slot,
/// single octal function digit `0`..=`7`).
pub fn parse_pci_address(input: &[u8]) -> Option<PciAddress> {
    let mut parts = input.splitn(2, |&byte| byte == b'.');
    let mut bdf = strip_spaces(parts.next()?).peekable();
    let function = match parts.next().map(strip_spaces) {
        None => 0,
        Some(mut index) => match (index.next(), index.next()) {
            (Some(value @ b'0'..=b'7'), None) => value - b'0',
            _ => return None,
        },
    };
    let (first, _) = parse_number(&mut bdf, 16);
    if bdf.next() != Some(b':') || bdf.peek().is_none() {
        return None;
    }
    let (second, _) = parse_number(&mut bdf, 16);
    let (domain, bus, slot) = match bdf.next() {
        None => (0, first, second),
        Some(b':') => {
            // The packaged parser accepts a numerical slot prefix.
            let (third, consumed) = parse_number(&mut bdf, 16);
            if !consumed {
                return None;
            }
            (first, second, third)
        }
        _ => return None,
    };
    // The original narrows bus and slot at the find_pci call.
    Some(PciAddress {
        domain,
        bus: bus as u8,
        slot: slot as u8,
        function,
    })
}

/// Iterates every user-supplied `(raw_name, dword_value)` applying to `device`:
/// first all valid global `NVreg_RegistryDwords`, then BDF-matched entries from
/// `NVreg_RegistryDwordsPerDevice` (skipping `pci=...` selectors and resetting the
/// active target on any invalid or non-matching `pci=...` selector).
pub fn for_each_device_dword<F: FnMut(&[u8], u32)>(
    global: &[u8],
    per_device: &[u8],
    device: PciAddress,
    mut visit: F,
) {
    for (name, option) in assignments(global) {
        let value = parse_number(&mut strip_spaces(option).peekable(), 0).0;
        visit(name, value);
    }
    let mut matches_device = false;
    for (name, option) in assignments(per_device) {
        if strip_spaces(name).eq(b"pci".iter().copied()) {
            matches_device = parse_pci_address(option) == Some(device);
        } else if matches_device {
            let value = parse_number(&mut strip_spaces(option).peekable(), 0).0;
            visit(name, value);
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;
    use super::*;
    use std::vec::Vec;

    const DEV: PciAddress = PciAddress {
        domain: 0,
        bus: 0x1a,
        slot: 0,
        function: 0,
    };

    #[test]
    fn parse_pci_address_accepts_all_stock_formats_and_rejects_invalid() {
        assert_eq!(parse_pci_address(b"1a:0"), Some(DEV));
        assert_eq!(parse_pci_address(b"0000:1a:00"), Some(DEV));
        assert_eq!(parse_pci_address(b"0000:1a:00.0"), Some(DEV));
        assert_eq!(parse_pci_address(b" 1a : 00 . 0 "), Some(DEV));
        assert_eq!(
            parse_pci_address(b"0002:b3:05.7"),
            Some(PciAddress {
                domain: 2,
                bus: 0xb3,
                slot: 5,
                function: 7,
            })
        );
        assert_eq!(parse_pci_address(b"bad"), None);
        assert_eq!(parse_pci_address(b"1a:00.8"), None);
        assert_eq!(parse_pci_address(b"1a:00.00"), None);
        assert_eq!(parse_pci_address(b"0000:1a:"), None);
    }

    #[test]
    fn for_each_device_dword_preserves_global_then_per_device_order() {
        let mut seen: Vec<(Vec<u8>, u32)> = Vec::new();
        for_each_device_dword(
            b"RMBlcg=0x2; RMElcg = 010; malformed; a=1=2; =3",
            b"BeforePci=9; pci=1a:0; RMBlcg=0; pci=1a:00.1; RMBlcg=7; pci=bad; RMSlcg=5; pci=0000:1a:00.0; RMSlcg=0x100000003",
            DEV,
            |name, value| {
                seen.push((strip_spaces(name).collect(), value));
            },
        );
        assert_eq!(
            seen,
            std::vec![
                (b"RMBlcg".to_vec(), 2),
                (b"RMElcg".to_vec(), 8),
                (b"RMBlcg".to_vec(), 0),
                (b"RMSlcg".to_vec(), 3),
            ]
        );
    }
}
