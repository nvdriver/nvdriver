# Experimental TU116 PCIe peer access

The native CUDA path is opt-in and specific to the tested GTX 1660 SUPER
topology. It supports five bidirectional pairs. Applications that transfer
between two outer cards must still route through the common GPU or fall
back to host memory. This driver does not route those copies automatically.

## Upgrading from the raw PCIe policy

This patch changes the default for **every distinct GPU pair involving a
GTX 1660 SUPER** (`10de:21c4`). Earlier builds could advertise raw PCIe
access if the force and IOMMU checks passed. With the default mask of
zero, RM no longer advertises that access and UVM rejects the peer video
mapping. Increasing the mask enables only the selected routes below.
It cannot restore raw PCIe access to mixed-model pairs, outer-to-outer
pairs or cards at other PCI addresses. Check each direction again after
upgrading. Use host staging for excluded pairs, or an application-managed
relay if both legs are supported.

## Hardware and configuration

Both endpoints must be NVIDIA device `10de:21c4` at slot 00, function 0,
in PCI domain 0000. The common GPU is `0000:29:00.0`. The read-only
module parameter `tu116_native_mask` selects its peers by PCI bus number
(hexadecimal), independently of CUDA device numbering.

| Bit | Peer | Decimal mask value |
| --- | --- | ---: |
| 0 | `0000:21:00.0` | 1 |
| 1 | `0000:25:00.0` | 2 |
| 2 | `0000:26:00.0` | 4 |
| 3 | `0000:27:00.0` | 8 |
| 4 | `0000:28:00.0` | 16 |

The default is zero. A value of 31 selects all five pairs. Values above
31 disable the native path. It requires the default `force_p2p` policy
(`0x11`) and is mutually exclusive with `peer_route_probe`,
`peer_vmm_read` and `peer_vmm_relay`. Native mode suppresses manual PCI
bind and unbind attributes. Plan for a reboot to replace a driver that
holds PCI ownership references.

Install `nvidia_rs_dma_retention.ko` and `nvidia_rs.ko` from the same
build. The PCI retention module owns GSP DMA claims that may outlive
the driver. With a manual `insmod` sequence, load it before
`nvidia_rs.ko`. For `modprobe`, install both modules in the kernel's
module tree, run `depmod` for that kernel and check
`modprobe --show-depends nvidia_rs` before restarting the rig.

The process that queries capabilities, enables access and maps memory
must have `CAP_SYS_ADMIN`. Each operation checks the current caller.
A GPU omitted from the mask does not participate in the native provider,
suspend gate or PCI error handling for peer leases.

The tested kernel was 7.0.14-14-pve with the PCI P2PDMA provider and
DMA-BUF mapping APIs. Each mapped extent must fit within the owner's
identity-mapped BAR1 region, excluding the mailbox reservation. The
six-card test used 8 GiB BAR1 windows on buses 27, 28 and 29. PCI resource
sizing is external to this driver. The driver neither resizes BARs nor
changes firmware settings.

## Mapping and teardown

**Long-lived CUDA contexts can exhaust owner VRAM or the requester's
1,024 lease slots per page tree.** Even after a full unmap and allocation
free, retired leases keep the owner's backing pinned while any channel
uses the requester's address space. Repeated map and free cycles can
therefore cause later allocations or peer mappings to fail. Synchronizing
work alone leaves the channels open. Reclamation requires channel
retirement and the completion checks below.

RM and UVM consult the pair policy. The driver pins each backing extent,
prepares DMA mappings for the requesting GPU and uses the returned DMA
addresses in uncached, non-atomic PCIe mappings. A successful capability
query alone cannot guarantee that a given range fits or that its DMA
mapping will succeed. Each native requester needs a DMA IOMMU domain.
A missing or identity domain fails mapping with `-ERANGE` and logs
`reason=domain`. Bidirectional access requires a DMA domain on both GPUs.

Native TU116 mappings accept the existing memory kinds 0 and 6.
Both 4 KiB and 2 MiB page-table entries preserve the mapping GPU's
kind. A request involving native DMA validates every target and
prepares its leases before installing any entries. If preparation
fails, UVM releases the unpublished leases and keeps any old mapping.

The built-in UVM path creates and retires a separate DMA mapping for
each requester. The external UVM bridge cannot represent those mappings
with a peer aperture ID. Its `GetP2PCaps` query therefore reports no raw
PCIe link for TU116, even when RM advertises a native CUDA route. The
bridge cannot create a raw peer object or return peer aperture PTEs for
that pair.

The UVM bridge can query a duplicated video allocation's physical
segments even when peer mapping is disabled. Those addresses describe
the owner's backing. The query grants no peer access and supplies no
requester DMA address. Creating peer page-table entries still requires
an allowed route.

The module allows up to 2,048 simultaneous native DMA attachments. It
reserves 16 for each enabled direction. With all five pairs enabled,
1,888 more are shared, so one direction can use at most 1,904 across
clients and page trees. Disabled pairs consume no reserve. Each requester
page tree still has a separate limit of 1,024 leases.

For example, the six-GPU Strata configuration uses seven directions.
When each has at least 16 attachments, the three idle directions keep
48 slots in reserve, leaving 2,000 for the active directions. A single
CUDA allocation can require several attachments. If the shared limit
blocks a mapping, the kernel logs a rate-limited
`TU116 peer DMA capacity exhausted` message.

A quarantined attachment counts against its direction until DMA detach.
Confirmed withdrawal returns its DMA capacity immediately. The cookie
remains registered in that direction and the backing stays pinned until
safe retirement. Retained leases still count toward the page tree limit.

In the separate read-only lab mode, a replacement from the same owner
can stage one new mapping at the exact address and size of the live
window. Failed preparation leaves the original intact. Allocation failure
returns `NO_MEMORY`. A temporary power-management hold returns
`BUSY_RETRY`. Unsupported routes return `NOT_SUPPORTED`.

Channel retirement precedes group release. A failed operation that never
reached firmware can be retried. A missing reply after submission keeps
the affected resources pinned until the driver can confirm retirement.
For shared USERD or error notification buffers, the driver checks every
GPU owned by the client before freeing a live channel. A pending channel
allocation can be reconciled by a confirmed firmware FREE or a reply
that the object is absent. Removing a pending channel wakes the peer
cleanup worker, even when firmware confirmed removal of the parent.
If firmware refuses a live channel FREE or the driver fails to submit it,
the channel and buffer stay live for retry. A timeout reported by firmware
or a lost reply after submission also blocks new peer work on that GPU.
A timeout on an individual channel FREE also blocks shared-buffer
preflight on the other GPUs until the affected channel is reconciled.
Retrying the buffer release cannot clear that uncertainty.

When the driver has a local channel record, an unsent or refused STOP
or EVICT blocks peer cleanup until a successful retry or confirmed
channel removal. The scope of the block on new native mappings depends
on what the driver knows about the channel.

- **Known address space.** The requester can still create mappings in
  other address spaces.
- **Known channel, unknown address space.** The driver blocks new
  mappings in every address space on that requester. In both cases,
  the GPU can still supply pinned memory as an owner.
- **Missing local channel record.** If STOP finds only a firmware mirror,
  the driver marks the entire GPU uncertain. This blocks new mappings
  for all clients involving that GPU, whether it requests access or owns
  the memory. A lost outcome after submission also blocks both roles.
  A channel retry cannot clear GPU-wide uncertainty.

An unsent STOP returns `Unconfirmed` to UVM even if EVICT answered.
UVM then holds the affected address space. A successful retry clears
the channel blocker but leaves that hold in place. At teardown UVM
retains the page tree and its mappings.

After a full unmap the driver can reuse a lease slot once the requester
has no channels using that address space, the GPU flush and global
memory barrier complete, and PCI reports no pending transactions.
Unknown channel identities and unconfirmed invalidations delay reuse.
An unrelated channel with a known, distinct address space can stay open.
The worker retries blocked peer cleanup when channel records change,
a retained firmware client is released or the requester recovers from
a failed TLB invalidate. When PCI reports a pending requester transaction,
the worker retries on a timer because completion need not trigger an RM
event. A failed PCI read on a live requester allows up to three more
timed polls. Every attempt rechecks the drain prerequisites. A successful
read resets this budget. If the requester fence fails before writing the
trigger, the worker allows up to three timed retries per tree. A completed
fence resets this separate budget. A lost acknowledgement after submission
blocks further peer invalidates until firmware replacement. A new mapping
also attempts reclamation.
A stale owner does not prevent another owner's retired leases from
draining on the same requester. After the page directory is detached
and no RM users remain, a stale owner can still keep the tree pinned.
The driver clears the remaining peer entries for current owners and
checks each lease before releasing its backing. A failed page-table
clear keeps that lease pinned. The stale owner's backing stays pinned
with the tree.

A client FREE that never reached firmware or received a definite refusal
leaves the root and channel records available for retry. A lost reply or
firmware timeout with residual channels still blocks the endpoint.
If firmware confirms the client FREE while individual channels remain,
the driver holds existing requester mappings in those channels' RM
address spaces. Unknown channel identities require holding all existing
outbound mappings on that GPU. Other requester spaces with known
independent identities and mappings where the GPU only supplies backing
can still drain. A later mapping does not inherit these holds.

When the control file closes, the driver tries to free each client up to
three times. Before discarding the last channel record, it preserves any
lost reply or missing local channel identity as an endpoint-wide block.
A tracked channel whose frees were all refused or never submitted still
prevents its own address space from draining. If every attempt to disable
a device's CUDA limit was refused or never submitted, final close saves
one pending decrement on that GPU. A confirmed disable or a lost reply
consumes the obligation and is never replayed.

On the last GPU device-file close, a definite failure to free a channel
leaves its parent intact. A definite failure to free the device keeps
its firmware records for cleanup. When the host device detaches, it
releases its memory mappers and their operation queues, even if firmware
cleanup needs a retry. The detached device and its descendants no longer
participate in live handle lookups. The client can reuse the same handles
on another GPU without exposing that GPU to the old cleanup.
Removing the last peer does not release the local firmware objects.
The surviving GPU keeps its native cleanup rules even if the peer leaves
before the first file closes. This applies to channel groups, device
reopen and final client close. It grants no new mappings and ends when
the surviving GPU itself is removed.

A channel that still references USERD or error-notifier memory can keep
the host device alive at last close. When that client next allocates or
duplicates a device on the same GPU, the driver retries the pending
channel and group cleanup before checking the destination handle. A
persistent pin returns `BUSY_RETRY` and keeps the host device intact.
Only after the pin clears can the host release the old device and pass
its firmware records to the detached-device retry path.

Repeated close and reopen skip a channel, group or device whose FREE
reply was lost. A missing channel stays pinned until its parent FREE
succeeds. The parent is the group or, for standalone channels, the device.
A lost or missing channel still blocks peer work on the GPU, but does
not prevent other clients from completing their own local cleanup.

Before allocating or duplicating a device for that client on the same
GPU, the driver retries each detached device at most once. A repeated
refusal rolls back the provisional host allocation with `BUSY_RETRY`.
The next allocation or client close can try again. A lost FREE reply
still blocks the endpoint.

A bulk acknowledgement cannot clear earlier uncertainty. Only a new
firmware session starts a new generation. It cannot authorize release of
older backing. A reboot may be needed to recover retained memory.

Suspend gates new peer work on the affected endpoints until resume.
If a BAR1 drain refuses suspend on a healthy device, rollback restores
peer access once both system and runtime suspend have cleared.
A PCI error or removal closes admission on that endpoint for the rest
of the module lifetime. PCI error recovery blocks bus-master enables
before waiting for peer admission. A running GSP can still use its
original DMA generation to finish teardown. A concurrent diagnostic
open, permanent PCI failure or active inbound or outbound peer DMA
requires full revocation. Active peer DMA prevents slot reset. A retained backing pin
alone still prevents suspend but allows ordinary PCI recovery.
Before provider teardown, removal clears the
remaining peer PTEs on each requester, flushes BAR1 writes, requests a
global system barrier and checks PCI transaction status. Only a confirmed
drain permits DMA detach. A failed rollback store leaves its page
directory quarantined until destruction. Provider removal can withdraw
that attachment after confirmed root detachment, a check for remaining
RM root users and a fresh requester fence and PCI drain. Backing pins
still require normal retirement. The same requester can withdraw
DMA from a mapping held after bulk cleanup. A replacement firmware instance
cannot fence attachments from its predecessor.
Orderly removal closes admission first and drains both inbound and
outbound attachments while the requester can still fence. The driver
drops its locks between attempts. PCI error handling permanently
disables requester fencing, even during orderly removal. If a failed requester cannot confirm the fence, provider
removal can remain blocked and require a power cycle.

Removal stops the runtime before attempting requester retirement. PCI transaction status alone cannot confirm
completion of posted writes. If the requester disappears with native
leases still attached, the driver retains the page trees and backing
pins. Plan to reboot to recover those resources. Hot unplug remains
unsupported.

VRAM clearing uses the upstream copy engine and its fallback path.
Allocation remains blocked while the GPU is quarantined or a failed
scrubber still has a live firmware client.

## Offline checks

Run `cargo test --workspace` and `sh tools/test_kernel_unit.sh`. The
following host fixtures exercise address limits, partial failures, DMA
lifetimes, suspend and channel cleanup without opening a GPU.

```sh
for check in native_ranges peer_channel peer_drain peer_membar peer_pin peer_pm \
             route_probe route_selector sg tu116_revoke vmm_read
do
    python3 "tools/test_${check}.py" || exit 1
done
```
