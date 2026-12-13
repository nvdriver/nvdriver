// SPDX-License-Identifier: MIT
//! PCI probe, before pci_enable_device_mem(). The GPU is locked by the PCI core.
//! A TU104 override can borrow one idle same-slot xHCI function, but never binds,
//! detaches or resets a device. Linux remains responsible for address assignment.

use core::ffi::{c_char, c_void, CStr};
use core::ptr::NonNull;
use nv_rs_core::gpu::mc_reset::PCI_COMMAND_BUS_MASTER;
use nv_rs_core::rmapi::system::ENOSPC;

const MEMORY: u16 = 2;
const MASTER: u16 = PCI_COMMAND_BUS_MASTER as u16;
const STOCK: usize = 0x1c0;
const WIDE: usize = 0x3fc0;
const SIZE_256M: i32 = 8;
const SIZE_8G: i32 = 13;
const FB_OVERRIDE: i32 = 0x610;
const BAR1_CTL: i32 = 0xbc0;
const USB_BARS: [(i32, u64); 2] = [(0, 256 << 10), (3, 64 << 10)];

// Scalar views of Linux fields. Keep in sync with pci_rebar.h.
#[repr(C)]
#[derive(Default)]
struct Identity {
    vendor: u16,
    device: u16,
    subvendor: u16,
    subdevice: u16,
    class_code: u32,
    function: u32,
    endpoint: bool,
    vf: bool,
    pcie: bool,
}

impl Identity {
    fn board(&self, device: u16) -> bool {
        self.vendor == 0x10de
            && self.device == device
            && self.subvendor == 0x1458
            && self.subdevice == 0x4001
            && !self.vf
    }
}

#[repr(C)]
#[derive(Default)]
struct Resource {
    start: u64,
    bytes: u64,
    flags: usize,
    parent: *const c_void,
    claimed: bool,
    busy: bool,
    unset: bool,
    prefetch: bool,
    mem64: bool,
}

type Raw = *mut c_void;

// SAFETY: These declarations mirror pci_rebar.h. Raw pointers refer to PCI
// functions, not to the nv_rs_pci lease created after this transaction.
unsafe extern "C" {
    safe fn nv_rs_rebar_native_x86() -> bool;
    safe fn nv_rs_rebar_needs_release() -> bool;
    unsafe fn nv_rs_pci_is_primary_display(p: Raw) -> bool;
    unsafe fn nv_rs_rebar_identity(p: Raw, id: *mut Identity);
    unsafe fn nv_rs_rebar_resource(p: Raw, bar: i32, r: *mut Resource);
    unsafe fn nv_rs_rebar_vsec(p: Raw, vendor: u16, id: u16) -> i32;
    unsafe fn nv_rs_rebar_cap(p: Raw) -> i32;
    unsafe fn nv_rs_rebar_read(p: Raw, offset: i32) -> u32;
    unsafe fn nv_rs_rebar_write(p: Raw, offset: i32, value: u32) -> bool;
    unsafe fn nv_rs_rebar_command(p: Raw) -> i32;
    unsafe fn nv_rs_rebar_set_command(p: Raw, cmd: u16) -> bool;
    unsafe fn nv_rs_rebar_sizes(p: Raw, bar: i32) -> usize;
    unsafe fn nv_rs_rebar_get_peer(p: Raw, function: u32) -> Raw;
    unsafe fn nv_rs_rebar_put_peer(p: Raw);
    unsafe fn nv_rs_rebar_trylock(p: Raw) -> bool;
    unsafe fn nv_rs_rebar_unlock(p: Raw);
    unsafe fn nv_rs_rebar_bound(p: Raw) -> bool;
    unsafe fn nv_rs_rebar_enabled(p: Raw) -> bool;
    unsafe fn nv_rs_rebar_disconnected(p: Raw) -> bool;
    unsafe fn nv_rs_rebar_d0(p: Raw) -> bool;
    unsafe fn nv_rs_rebar_release(p: Raw, bar: i32);
    unsafe fn nv_rs_rebar_assign(p: Raw, bar: i32) -> i32;
    unsafe fn nv_rs_rebar_assign_bus(p: Raw);
    unsafe fn nv_rs_rebar_restore(p: Raw, bar: i32, flags: usize, bytes: u64);
    unsafe fn nv_rs_rebar_resize(p: Raw, bar: i32, size: i32) -> i32;
    unsafe fn nv_rs_rebar_log(p: Raw, level: i32, msg: *const c_char);
}

// Only constructed for the GPU borrowed for probe or a locked, referenced peer.
// Neither handle escapes the probe. Keep the separate Linux pin and lock paired.
struct Device(NonNull<c_void>);

impl Device {
    fn raw(&self) -> Raw {
        self.0.as_ptr()
    }

    fn log(&self, level: i32, msg: &'static CStr) {
        // SAFETY: live device and static, NUL-terminated text.
        unsafe { nv_rs_rebar_log(self.raw(), level, msg.as_ptr()) }
    }

    fn identity(&self) -> Identity {
        let mut id = Identity::default();
        // SAFETY: the output is exclusively borrowed until the adapter returns.
        unsafe { nv_rs_rebar_identity(self.raw(), &mut id) };
        id
    }

    fn resource(&self, bar: i32) -> Resource {
        let mut r = Resource::default();
        // SAFETY: only validated GPU indices or USB_BARS are used in this module.
        unsafe { nv_rs_rebar_resource(self.raw(), bar, &mut r) };
        r
    }

    fn read(&self, offset: i32) -> Option<u32> {
        // SAFETY: aligned PCI config offsets on a live function.
        let value = unsafe { nv_rs_rebar_read(self.raw(), offset) };
        (value != u32::MAX).then_some(value)
    }

    fn command(&self) -> Option<u16> {
        // SAFETY: the PCI function is held throughout the read.
        u16::try_from(unsafe { nv_rs_rebar_command(self.raw()) }).ok()
    }

    fn set_command(&self, cmd: u16) -> bool {
        // SAFETY: the device lock serializes updates during probe.
        unsafe { nv_rs_rebar_set_command(self.raw(), cmd) }
    }

    fn release(&self, bar: i32) {
        // SAFETY: the caller disabled decode and checked child claims.
        unsafe { nv_rs_rebar_release(self.raw(), bar) }
    }

    fn restore(&self, bar: i32, flags: usize, bytes: u64) {
        if bytes != 0 {
            // SAFETY: flags come from this BAR, with the currently decoded size.
            unsafe { nv_rs_rebar_restore(self.raw(), bar, flags, bytes) }
        }
    }

    fn matches(&self, bar: i32, r: &Resource, bytes: u64) -> bool {
        if !r.mem64 || r.unset || r.start == 0 || r.bytes != bytes || r.start & (bytes - 1) != 0 {
            return false;
        }
        let offset = 0x10 + bar * 4;
        self.read(offset) == Some(r.start as u32 | 0xc)
            && self.read(offset + 4) == Some((r.start >> 32) as u32)
    }
}

struct LockedPeer(Device);

impl LockedPeer {
    fn acquire(gpu: &Device) -> Option<Self> {
        // SAFETY: the GPU is pinned. pci_get_slot returns a new reference.
        let peer = NonNull::new(unsafe { nv_rs_rebar_get_peer(gpu.raw(), 2) })?;
        // Never wait for a second device mutex while holding the GPU lock.
        // SAFETY: the new reference keeps the sibling alive during trylock.
        if !unsafe { nv_rs_rebar_trylock(peer.as_ptr()) } {
            // SAFETY: transfer failed, so this is still our sole acquired reference.
            unsafe { nv_rs_rebar_put_peer(peer.as_ptr()) };
            return None;
        }
        Some(Self(Device(peer)))
    }
}

impl Drop for LockedPeer {
    fn drop(&mut self) {
        // SAFETY: acquire transferred exactly one lock and one PCI reference.
        unsafe {
            nv_rs_rebar_unlock(self.0.raw());
            nv_rs_rebar_put_peer(self.0.raw());
        }
    }
}

/// Created only after both assignments and the original command are known.
/// There is one restoration path, including after a partial release.
struct UsbWindow {
    peer: LockedPeer,
    command: u16,
    flags: [usize; 2],
}

impl UsbWindow {
    fn valid(dev: &Device, bar: i32, bytes: u64, r: &Resource) -> bool {
        !r.parent.is_null() && !r.claimed && !r.busy && r.prefetch && dev.matches(bar, r, bytes)
    }

    fn capture(gpu: &Device, parent: *const c_void) -> Option<Self> {
        let peer = LockedPeer::acquire(gpu)?;
        let dev = &peer.0;
        let id = dev.identity();
        // SAFETY: the sibling cannot be reprobed while peer holds the lock.
        let idle = unsafe {
            !nv_rs_rebar_bound(dev.raw())
                && !nv_rs_rebar_enabled(dev.raw())
                && !nv_rs_rebar_disconnected(dev.raw())
                && nv_rs_rebar_d0(dev.raw())
        };
        if !id.board(0x1ad8) || id.class_code != 0x0c0330 || !idle {
            return None;
        }
        let command = dev.command()?;
        if command & MASTER != 0 {
            return None;
        }
        let mut flags = [0; 2];
        for (slot, (bar, bytes)) in flags.iter_mut().zip(USB_BARS) {
            let r = dev.resource(bar);
            if !Self::valid(dev, bar, bytes, &r) || r.parent != parent {
                return None;
            }
            *slot = r.flags;
        }
        Some(Self {
            peer,
            command,
            flags,
        })
    }

    fn release(&self) -> bool {
        let dev = &self.peer.0;
        let disabled = self.command & !MEMORY;
        if (self.command != disabled && !dev.set_command(disabled))
            || dev.command() != Some(disabled)
        {
            return false;
        }
        for (bar, _) in USB_BARS {
            dev.release(bar);
            if !dev.resource(bar).parent.is_null() {
                return false;
            }
        }
        dev.log(
            0,
            c"TU104 idle USB-C resources released for PCI reassignment",
        );
        true
    }

    fn restore(self) -> bool {
        let dev = &self.peer.0;
        let mut ok = true;
        for ((bar, bytes), flags) in USB_BARS.into_iter().zip(self.flags) {
            if dev.resource(bar).parent.is_null() {
                dev.restore(bar, flags, bytes);
                // SAFETY: the function is still locked, with decode off. Only
                // assign the original extent. Always attempt the other BAR too.
                if dev.resource(bar).bytes != bytes
                    || unsafe { nv_rs_rebar_assign(dev.raw(), bar) } != 0
                {
                    ok = false;
                }
            }
            ok &= Self::valid(dev, bar, bytes, &dev.resource(bar));
        }
        // SAFETY: self retains the sibling reference until this method returns.
        ok = ok
            && !unsafe { nv_rs_rebar_disconnected(dev.raw()) }
            && (self.command & MEMORY == 0 || dev.set_command(self.command))
            && dev.command() == Some(self.command);
        if ok {
            dev.log(0, c"TU104 USB-C resources verified");
        } else {
            dev.log(-1, c"USB-C BAR restoration failed, keep xHCI unbound");
        }
        ok
    }
}

struct Gpu {
    dev: Device,
    bar1: i32,
    bar3: i32,
    old_size: i32,
}

impl Gpu {
    fn layout(&self, size: i32) -> bool {
        self.dev
            .read(BAR1_CTL)
            .is_some_and(|ctl| ctl & 0x3f07 == ((size as u32) << 8 | 1))
            && self.dev.matches(
                self.bar1,
                &self.dev.resource(self.bar1),
                1u64 << (20 + size),
            )
            && self
                .dev
                .matches(self.bar3, &self.dev.resource(self.bar3), 32 << 20)
    }

    // XVE VSEC v1 fields and FB size encoding from geforce-bar1-resize 0.2 (MIT).
    fn original_override(&self, sizes: usize) -> Option<u32> {
        if self.old_size != SIZE_256M
            || sizes != STOCK
            || self.bar1 != 1
            || self.bar3 != 3
            || !nv_rs_rebar_native_x86()
        {
            return None;
        }
        let id = self.dev.identity();
        if !id.board(0x1e84) || !id.endpoint || !id.pcie || id.function != 0 {
            return None;
        }
        let p = self.dev.raw();
        // SAFETY: query PCIe capability offsets only on the held PCIe endpoint.
        let known =
            unsafe { nv_rs_rebar_vsec(p, id.vendor, 1) == 0x600 && nv_rs_rebar_cap(p) == 0xbb0 };
        if !known
            || self.dev.read(0x600)? & 0xfffff != 0x1000b
            || self.dev.read(0x604)? != 0x02410001
            || self.dev.read(0x60c)? & 0xffffeff8 != 0x800
            || (self.dev.read(0xbb8)? >> 5) & 7 < 2
            || self.dev.read(0xbbc)? >> 4 != STOCK as u32
        {
            return None;
        }
        let saved = self.dev.read(FB_OVERRIDE)?;
        (saved & !0x1003 == 0 && self.layout(self.old_size)).then_some(saved)
    }

    fn set_override(&self, saved: u32, enable: bool) -> bool {
        // Bits 11:7 are enable and log2(VRAM / 64 MiB). Preserve link settings.
        let (value, sizes) = if enable {
            (saved | 0x800 | (7 << 7), WIDE)
        } else {
            (saved, STOCK)
        };
        // SAFETY: only called on the verified board with decode disabled.
        let written = unsafe { nv_rs_rebar_write(self.dev.raw(), FB_OVERRIDE, value) };
        written && self.dev.read(FB_OVERRIDE) == Some(value)
            // SAFETY: BAR1 belongs to the pinned GPU.
            && unsafe { nv_rs_rebar_sizes(self.dev.raw(), self.bar1) } == sizes
    }

    fn resize(&self, size: i32) -> i32 {
        // SAFETY: decode is off and the GPU is held for this probe.
        unsafe { nv_rs_rebar_resize(self.dev.raw(), self.bar1, size) }
    }

    fn assign(&self, first: &Resource, third: &Resource) {
        // SAFETY: the Linux PCI core owns placement. Reconstitute any metadata
        // it cleared on failure using the size currently programmed in BAR1.
        unsafe { nv_rs_rebar_assign_bus(self.dev.raw()) };
        self.dev.restore(self.bar1, first.flags, first.bytes);
        self.dev.restore(self.bar3, third.flags, third.bytes);
    }

    // Shared ordinary ReBAR path. For TU104 the caller supplies a single bit,
    // so an exhausted bridge cannot leave a partial expansion.
    fn place(&self, mut sizes: u32) {
        let mut first = self.dev.resource(self.bar1);
        let third = self.dev.resource(self.bar3);
        let release_third = third.bytes != 0 && !third.unset;
        self.dev.release(self.bar1);
        if release_third {
            self.dev.release(self.bar3);
        }
        let old_bytes = first.bytes;
        let mut resized = false;
        while let Some(size) = sizes.checked_ilog2() {
            if size as i32 <= self.old_size {
                break;
            }
            match self.resize(size as i32) {
                0 => {
                    first.bytes = 1u64 << (size + 20);
                    resized = true;
                    break;
                }
                ENOSPC => sizes &= !(1u32 << size),
                _ => break,
            }
        }
        self.assign(&first, &third);
        let first_unset = self.dev.resource(self.bar1).unset;
        let third_unset = self.dev.resource(self.bar3).unset;
        if resized && (first_unset || (release_third && third_unset)) {
            // Three-argument pci_resize_resource refuses a still-assigned BAR.
            if nv_rs_rebar_needs_release() {
                if !first_unset {
                    self.dev.release(self.bar1);
                }
                if release_third && !third_unset {
                    self.dev.release(self.bar3);
                }
            }
            if self.resize(self.old_size) == 0 {
                first.bytes = old_bytes;
            } else {
                self.dev.log(1, c"failed to restore original BAR1 size");
            }
            self.assign(&first, &third);
        }
        if self.dev.resource(self.bar1).unset {
            self.dev
                .log(1, c"BAR1 remained unassigned after ReBAR resize attempt");
        }
    }

    fn rollback(&self, saved: u32) -> bool {
        self.set_override(saved, false) && self.layout(self.old_size)
    }

    /// An error leaves GPU memory decode off. A verified rollback may proceed
    /// with the original aperture. Never restore decode over an unknown layout.
    fn expand(&self, saved: u32, usb: bool) -> Result<bool, ()> {
        if self
            .dev
            .command()
            .is_none_or(|cmd| cmd & (MEMORY | MASTER) != 0)
        {
            return Ok(false);
        }
        if !self.set_override(saved, true) || !self.layout(self.old_size) {
            self.dev.log(1, c"TU104 override readback failed");
            return self.rollback(saved).then_some(false).ok_or(());
        }
        let window = if usb {
            UsbWindow::capture(&self.dev, self.dev.resource(self.bar1).parent)
        } else {
            None
        };
        // Once decode may have changed, even a partial release goes through
        // restore before we evaluate the GPU layout or restore its command.
        let ready = match &window {
            Some(controller) => controller.release(),
            None => !usb,
        };
        if ready {
            self.place(1 << SIZE_8G);
        } else {
            self.dev.log(1, c"TU104 USB-C unavailable for reassignment");
        }
        let usb_ok = window.is_none_or(UsbWindow::restore);
        if self.layout(self.old_size) {
            if !self.rollback(saved) {
                return Err(());
            }
            self.dev.log(1, c"TU104 BAR1 expansion rolled back");
            usb_ok.then_some(false).ok_or(())
        } else if usb_ok && self.layout(SIZE_8G) {
            self.dev.log(0, c"TU104 BAR1 expanded to 8 GiB");
            Ok(true)
        } else {
            Err(())
        }
    }

    fn probe(&self, sizes: usize, allow_override: bool, usb: bool) -> Result<bool, ()> {
        let saved = if allow_override {
            self.original_override(sizes)
        } else {
            None
        };
        // Preserve the original fls() width for the ordinary PCI path. Compare
        // the full advertised mask above before permitting the vendor override.
        let sizes = sizes as u32;
        if saved.is_none()
            && sizes
                .checked_ilog2()
                .is_none_or(|size| size as i32 <= self.old_size)
        {
            return Ok(false);
        }
        // SAFETY: pdev is held for probe while Linux checks display ownership.
        if unsafe { nv_rs_pci_is_primary_display(self.dev.raw()) }
            || self.dev.resource(self.bar1).claimed
            || self.dev.resource(self.bar3).claimed
        {
            self.dev.log(
                0,
                c"skipping BAR1 ReBAR resize on active primary/framebuffer GPU",
            );
            return Ok(false);
        }
        let Some(cmd) = self.dev.command() else {
            self.dev
                .log(1, c"failed to read PCI_COMMAND, skipping BAR1 ReBAR resize");
            return Ok(false);
        };
        if saved.is_some() && cmd & MASTER != 0 {
            self.dev
                .log(1, c"skipping TU104 override with bus mastering active");
            return Ok(false);
        }
        if !self.dev.set_command(cmd & !MEMORY) {
            self.dev.log(
                1,
                c"failed to disable PCI_COMMAND_MEMORY, skipping BAR1 ReBAR resize",
            );
            return Ok(false);
        }
        let expanded = if let Some(original) = saved {
            self.expand(original, usb).inspect_err(|_| {
                self.dev
                    .log(-1, c"TU104 BAR layout uncertain, leaving memory decode off");
            })?
        } else {
            self.place(sizes);
            false
        };
        if !self.dev.set_command(cmd) {
            self.dev
                .log(-1, c"failed to restore PCI_COMMAND after BAR1 ReBAR resize");
            return Err(());
        }
        Ok(expanded)
    }
}

/// Returns 1 for a verified override, 0 for an ordinary probe or -1 on unsafe recovery.
///
/// # Safety
/// The PCI core must hold the live GPU and its device lock for the entire call.
/// The indices must come from nv_rs_pci_bar_index before any BAR is released.
#[unsafe(no_mangle)]
pub unsafe extern "C" fn nv_rs_rebar_probe(
    p: Raw,
    bar1: i32,
    bar3: i32,
    old_size: i32,
    sizes: usize,
    allow_override: bool,
    usb: bool,
) -> i32 {
    let Some(raw) = NonNull::new(p) else {
        return -1;
    };
    if sizes == 0 || old_size < 0 {
        return 0;
    }
    let gpu = Gpu {
        dev: Device(raw),
        bar1,
        bar3,
        old_size,
    };
    gpu.probe(sizes, allow_override, usb).map_or(-1, i32::from)
}
