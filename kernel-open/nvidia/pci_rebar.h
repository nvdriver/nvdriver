/* SPDX-License-Identifier: MIT */
#ifndef NV_RS_PCI_REBAR_H
#define NV_RS_PCI_REBAR_H
#include "pci_adapter.h"

/* These scalar views match the repr(C) types in kernel/pci_rebar.rs.
 * The parent resource is an opaque identity token, never dereferenced by Rust. */
struct nv_rs_rebar_id {
    u16 vendor, device, subvendor, subdevice;
    u32 class_code, function;
    bool endpoint, vf, pcie;
};

struct nv_rs_rebar_resource {
    u64 start, bytes;
    unsigned long flags;
    const struct resource *parent;
    bool claimed, busy, unset, prefetch, mem64;
};

/* Rust returns 1 for a verified TU104 expansion, 0 for normal probe,
 * or a negative value if the PCI layout cannot safely be used. */
int nv_rs_rebar_probe(struct pci_dev *p, int bar1, int bar3, int old_size,
                      unsigned long sizes, bool allow_override, bool quiesced_usb);
bool nv_rs_pci_is_primary_display(struct pci_dev *pdev);
bool nv_rs_rebar_native_x86(void);
void nv_rs_rebar_identity(struct pci_dev *p, struct nv_rs_rebar_id *id);
void nv_rs_rebar_resource(struct pci_dev *p, int bar, struct nv_rs_rebar_resource *r);
int nv_rs_rebar_vsec(struct pci_dev *p, u16 vendor, u16 id);
int nv_rs_rebar_cap(struct pci_dev *p);
u32 nv_rs_rebar_read(struct pci_dev *p, int offset);
bool nv_rs_rebar_write(struct pci_dev *p, int offset, u32 value);
int nv_rs_rebar_command(struct pci_dev *p);
bool nv_rs_rebar_set_command(struct pci_dev *p, u16 cmd);
unsigned long nv_rs_rebar_sizes(struct pci_dev *p, int bar);
struct pci_dev *nv_rs_rebar_get_peer(struct pci_dev *p, unsigned int function);
void nv_rs_rebar_put_peer(struct pci_dev *p);
bool nv_rs_rebar_trylock(struct pci_dev *p);
void nv_rs_rebar_unlock(struct pci_dev *p);
bool nv_rs_rebar_bound(struct pci_dev *p);
bool nv_rs_rebar_enabled(struct pci_dev *p);
bool nv_rs_rebar_disconnected(struct pci_dev *p);
bool nv_rs_rebar_d0(struct pci_dev *p);
void nv_rs_rebar_release(struct pci_dev *p, int bar);
int nv_rs_rebar_assign(struct pci_dev *p, int bar);
void nv_rs_rebar_assign_bus(struct pci_dev *p);
void nv_rs_rebar_restore(struct pci_dev *p, int bar, unsigned long flags, u64 bytes);
int nv_rs_rebar_resize(struct pci_dev *p, int bar, int size);
bool nv_rs_rebar_needs_release(void);
void nv_rs_rebar_log(struct pci_dev *p, int level, const char *msg);
#endif
