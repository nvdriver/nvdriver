# Experimental TU116 PCIe peer access

The native CUDA path is opt-in and specific to the tested GTX 1660 SUPER
topology. It supports five bidirectional pairs. Applications that transfer
between two outer cards must still route through the common GPU or fall
back to host memory. This driver does not route those copies automatically.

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

The tested kernel was 7.0.14-14-pve with the PCI P2PDMA provider and
DMA-BUF mapping APIs. Each mapped extent must fit within the owner's
identity-mapped BAR1 region, excluding the mailbox reservation. The
six-card test used 8 GiB BAR1 windows on buses 27, 28 and 29. PCI resource
sizing is external to this driver. The driver neither resizes BARs nor
changes firmware settings.

## Mapping and teardown

RM and UVM consult the pair policy. The driver pins each backing extent,
prepares DMA mappings for the requesting GPU and uses the returned DMA
addresses in uncached, non-atomic PCIe mappings. A successful capability
query alone cannot guarantee that a given range fits or that its DMA
mapping will succeed.

Channel retirement precedes group release. The driver retains resources
when it cannot confirm that a GPU has stopped using them. Suspend gates
new peer work on the affected endpoints until resume. Device removal
permanently invalidates the route for the current module instance.

In native mode the TU116 R580 path can clear eligible client allocations
of at least 64 KiB with a synchronous copy engine. The first clear checks
both ends of the allocation. An unconfirmed submission cannot safely
fall back to a CPU clear, so further grants on that GPU are blocked.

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
