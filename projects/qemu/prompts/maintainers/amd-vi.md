+++
title = "AMD-Vi Emulation (amd-iommu)"
paths = [
    "hw/i386/amd_iommu*",
    "tests/qtest/amd-iommu-test.c",
]
symbols = [
    "amdvi_*",
    "AMDVIState",
    "AMDVIAddressSpace",
    "AMDVIIOTLBKey",
]
+++

# AMD-Vi Emulation

The `amd-iommu` device emulates the AMD I/O Virtualization Technology
IOMMU in software: MMIO registers, device-table and I/O page-table walks,
the command buffer, the event log, IOTLB invalidation, and interrupt
remapping. The MAINTAINERS section is "AMD-Vi Emulation". The rules below
state how the hardware behaves; a patch that departs from them changes
what the guest driver sees. This is not Intel VT-d; `intel_iommu.c`
register layouts and `DMAR_*` offsets do not apply.

## MMIO registers

- Guest writes go through `amdvi_writew`, `amdvi_writel`, and
  `amdvi_writeq`. The old value carries forward both the read-only bits
  and the write-1-to-clear bits. Carrying forward only the read-only
  bits clears every other write-1-to-clear bit when the guest clears
  one of them.
- In `AMDVI_MMIO_STATUS`, EventLogRun (bit 3), CmdBufRun (4), and
  PprLogRun (7) are read-only (romask `0x98`); EventOverflow (0),
  EventLogInt (1), ComWaitInt (2), PprOverflow (5), and PprInt (6) are
  write-1-to-clear (w1cmask `0x67`). If GA logging is added, GALogRun
  (8) is read-only and GALOverflow (9) and GAInt (10) are
  write-1-to-clear.
- A base-register write that takes effect reloads the ring and clears
  both the head and tail registers: `AMDVI_MMIO_EVENT_HEAD` and
  `AMDVI_MMIO_EVENT_TAIL` for the event log, `AMDVI_MMIO_COMMAND_HEAD`
  and `AMDVI_MMIO_COMMAND_TAIL` for the command buffer. A base update
  that takes effect and keeps the old offsets is a finding.
- `AMDVI_MMIO_STATUS_CMDBUF_RUN` and `AMDVI_MMIO_STATUS_EVT_RUN` in
  `AMDVI_MMIO_STATUS` are set only while `AMDVI_MMIO_CONTROL_AMDVIEN`
  and the buffer's own enable bit are both set.
- A control register write honours XTEn only when XTSup and GAEn are
  both set, and IntCapXTEn whenever XTSup is set, independent of XTEn.
  Without XTSup both control bits are reserved. Dropping either
  condition is a finding.

## Command buffer

- `amdvi_cmdbuf_exec` converts both quadwords with `le64_to_cpu()` and
  takes the opcode from `cmd[0]` bits 63:60. An unknown opcode logs
  ILLEGAL_COMMAND_ERROR with the command's address.
- Every reserved field of a command must be zero; a non-zero reserved
  field makes the command illegal. Check the reserved fields and return
  before any side effect, as `amdvi_inval_devtab_entry`,
  `amdvi_inval_inttable`, and `iommu_inval_iotlb` do. A new or changed
  handler that logs the error and then still invalidates, writes guest
  memory, or raises an interrupt is a finding.

## Event log

- `amdvi_log_event`, including its overflow path, may call
  `amdvi_generate_msi_interrupt` only when the control register's
  EventIntEn bit (`AMDVI_MMIO_CONTROL_EVENTINTEN`) is set.
- `amdvi_log_event` writes nothing unless event logging is enabled
  (`AMDVI_MMIO_CONTROL_AMDVIEN` and `AMDVI_MMIO_CONTROL_EVENTLOGEN` both
  set), and nothing while EventOverflow is set: the hardware stops
  logging on overflow until software restarts the log. Keep both checks
  ahead of the tail computation.
- Event entries written to guest memory are little-endian. Command
  entries read from guest memory are converted with `le64_to_cpu()`
  once, after `dma_memory_read()`; handlers then decode host-order
  values. A `cpu_to_le*()` on an already decoded field is the wrong
  idiom.

## Device table

- Non-zero bits under `AMDVI_DTE_QUAD0_RESERVED` through
  `AMDVI_DTE_QUAD3_RESERVED` log ILLEGAL_DEV_TABLE_ENTRY and fail the
  lookup. A mask change must keep every DTE field the device model does
  not implement inside the mask. Bits 6:4 (CXLMemAttr) stay masked:
  without CXLMemAttrSup they must be zero.
- V=0 forwards the access untranslated with read and write permission
  (`amdvi_do_translate`). V=1 with TV=0 terminates the walk and must not
  fall back to that passthrough (`amdvi_page_walk`).
- Mode=0 returns SPA equal to GPA with the DTE IR and IW permissions.
  With `dma-translation=off` (IVHD HATDis), a non-zero host page table
  root pointer is an ILLEGAL_DEV_TABLE_ENTRY (`amdvi_validate_dte`).

## Page walks

- A page-walk helper that can fail does not return its error inside a
  `uint64_t` PTE: `pte < 0` on an unsigned value is not an error check,
  and an in-band sentinel such as `(uint64_t)-1` is also a legal PTE.
  The helper reports failure through a separate status value.
- `PTE_NEXT_LEVEL` must be strictly lower than the current level;
  otherwise the walk returns `-AMDVI_FR_PT_ENTRY_INV`. A range check
  such as `level > 0 && level < 7` does not stop a walk from revisiting
  a level, so the strict comparison is required.
- Permissions are ANDed at every level, including the DTE. A walk that
  enforces only the leaf permissions grants access an upper level
  denied.
- Only a guest DMA translation logs `IO_PAGE_FAULT` through
  `amdvi_page_fault`. Replay, shadow page table sync, and notifier setup
  reuse the walk and must not log it for an absent mapping.

## Invalidation and notifiers

- `amdvi_decode_invalidation_size`: with S=0 the command invalidates one
  4K page. With S=1 the size is set by the first zero bit at or above
  bit 12, and invalidate-all is a first zero bit at position 51 or
  above. An S=1 command whose address field is 0 is an 8K range at
  IOVA 0, not invalidate-all.
- INVALIDATE_IOMMU_PAGES names a DomainID, not a device.
  `amdvi_sync_domain` must visit every address space on
  `amdvi_as_with_notifiers` whose DTE DomainID matches, without stopping
  at the first match, because each address space has its own notifiers.
- When translation is turned off, `enable_nodma_mode` must unmap every
  notifier's mappings before it switches the address space. A patch
  that switches first is a finding.
- An invalidation command must drop the matching IOTLB entries and
  notify registered IOMMU notifiers. A page-table or DTE change without
  that is a finding.
- `AMDVIIOTLBKey` mixes a 64-bit `gfn` with a 16-bit `devid`. Initialize
  it by name (`.gfn = ...`, `.devid = ...`), so a field added or
  reordered later cannot silently change what a positional initializer
  stores.
- IOTLB entries are looked up and removed through `AMDVIIOTLBKey`, which
  compares `gfn` and `devid` separately. Do not fold the two into one
  integer key: a guest page number at or above bit 36 then overlaps the
  device ID.
- `AMDVI_CMD_INVAL_IOTLB_PAGES` takes the device ID from bits [15:0] of
  `cmd[0]`. `iommu_inval_iotlb` must pass that decoded `devid` to
  `amdvi_iotlb_remove_page()`, not a value extracted from another offset.

## Interrupt remapping and x2APIC

- With KVM, an APIC ID above 255 requires `xtsup=on`, and `xtsup=on`
  with a split irqchip requires `kvm_enable_x2apic()`. Call it only as
  `kvm_irqchip_is_split() && !kvm_enable_x2apic()` in an `if` of its own,
  as `intel_iommu.c` does. A condition that mixes other variables into
  that test is a finding.
- An MSI from the I/O APIC may not equal `APIC_DEFAULT_ADDRESS`
  exactly; interrupt-remap address checks cover the APIC range.
- DTE IV=0 forwards the MSI unchanged. With IV=1, IntCtl 00b
  target-aborts, 01b forwards unmapped, and 10b remaps.
- The IRTE index is MSI data bits 10:0, with a 4-byte stride for the
  legacy IRTE (`amdvi_get_irte`) and 16 bytes when GAEn is set
  (`amdvi_get_irte_ga`). The destination is 8 bits in the legacy IRTE;
  Destination[31:24] of the 128-bit IRTE is used only when XTEn
  (`AMDVI_MMIO_CONTROL_XTEN`) is set.
- NMI, INIT, and ExtInt from the I/O APIC pass only when the DTE
  NMIPass, INITPass, or EIntPass bit is set, and logical destination
  mode is rejected on that path.
- Remapping I/O APIC interrupts (requester ID `AMDVI_IOAPIC_SB_DEVID`)
  also needs the IVRS special device entry (48h) for the I/O APIC in
  `build_amd_iommu`; without it Linux disables interrupt remapping. A
  patch that enables or extends I/O APIC remapping must check
  `hw/i386/acpi-build.c` in the same tree for that entry.
  This includes a patch that first implements or completes a remapping
  path (`amdvi_int_remap_msi`, `amdvi_int_remap_legacy`,
  `amdvi_int_remap_ga`) or lets a guest turn remapping on: it makes the
  I/O APIC's interrupts go through the IOMMU even if no line in
  `acpi-build.c` changes.

## IVRS and guest discovery

The guest finds the IOMMU and the devices it translates only from the
IVRS table built in `hw/i386/acpi-build.c`, so a change to the device
model that the diff does not mirror in `build_amd_iommu` can leave the
guest unable to use it. `hw/i386/amd_iommu.c` and `acpi-build.c` are
reviewed together.

The IVRS table layout rules (IVHD blocks, device entries, IVinfo and EFR
fields) are in the separate AMD-Vi IVRS note. It loads only when the
diff touches the IVRS builder or the IVHD and feature macros, which a
patch confined to `amd_iommu.c` often does not, so the cross-checks a
device-model patch needs stay here.

- A patch that enables, advertises, or completes a guest-visible feature
  or an interrupt/DMA source in the device model must be checked against
  the IVRS. Read `build_amd_iommu` and confirm that the matching IVHD
  field, EFR-derived field, or special device entry (48h) is present.
  A missing table entry is Medium even when the patch does not touch
  `acpi-build.c`; an unchanged table is the case to check, not a reason
  to skip it.
- A patch that makes the location of the IOMMU's PCI function
  configurable (a `pci-id` link, a pre-created `AMDVI-PCI` device, or
  an explicit bus or `addr`) invalidates every place that derives a
  BDF, DeviceID, or requester ID from that function without its bus
  number: the `addr` property and the device's devfn carry only the
  device and function, and a hard-coded bus 0 is wrong. Look for them in
  `build_amd_iommu` (both IVHD blocks), event log and MSI requester IDs,
  and any DeviceID comparison, and require `pci_get_bdf()` or
  `pci_requester_id()` on the actual device. When a patch edits only
  how the device is reached on such a line, review the whole expression.

## PCI capability

- The capability BAR low register holds bits [31:14] of `AMDVI_BASE_ADDR`
  and the high register holds bits [63:32]. Splitting at bit 16 gives the
  guest the wrong control-register base.

## Migration and qtest

- A vmstate slot retired with `VMSTATE_UNUSED()` is never reused; new
  guest-visible device state needs a version bump or a subsection.
- A change to register reset or readback behavior updates
  `tests/qtest/amd-iommu-test.c`.
