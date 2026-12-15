+++
title = "AMD-Vi IVRS ACPI table"
paths = [
    "tests/data/acpi/x86/q35/*.ivrs",
]
symbols = [
    "build_amd_*",
    "insert_ivhd*",
    "add_ivhd_*",
    "get_amd_ivhd_*",
    "AMDVI_IVHD_*",
    "IOAPIC_SB_DEVID",
    "AMDVI_IOAPIC_SB_DEVID",
    "amdvi_extended_feature_register",
    "AMDVI_DEFAULT_EXT_FEATURES",
    "AMDVI_FEATURE_*",
    "AMDVI_CAPAB_*",
    "AMDVI_HATS_MODE*",
    "AMDVI_GATS_MODE*",
    "AMDVI_PA_SIZE_*",
    "AMDVI_VA_SIZE_*",
    "AMDVI_GVA_SIZE_*",
    "test_acpi_q35_tcg_ivrs",
]
+++

# AMD-Vi IVRS Table

`build_amd_iommu` in `hw/i386/acpi-build.c` builds the IVRS table that
describes the `amd-iommu` device to the guest: an IVRS revision 1
header followed by an IVHD type 10h block and an IVHD type 11h block
that list the same device entries. Guest firmware assigns bus numbers
and the table is rebuilt afterwards. Many fields mirror what
`amd_iommu.c` and `amd_iommu.h` present to the guest; a patch that
changes one side without the other is Medium.

The rules come from the IVRS chapter of the AMD IOMMU specification
(48882 rev 3.11). Function, macro, and field names below point to where
a rule applies; confirm the current names and layouts in the target tree
before applying a rule.

## Header and IVinfo

- IVRS revision 01h permits only IVHD types 10h and 11h. Adding a type
  40h block or an F0h ACPI HID entry needs IVRS revision 02h. Length
  and checksum must be correct, and the 8 reserved bytes at offset 40
  are zero.
- IVinfo mirrors the IOMMU capability: EFRSup matches
  `AMDVI_CAPAB_EFR_SUP`, and VAsize, PAsize, and GVAsize use the same
  `AMDVI_VA_SIZE_*`, `AMDVI_PA_SIZE_*`, and `AMDVI_GVA_SIZE_*` macros
  as the capability register at offset 10h. VAsize must
  not be 0: Linux reads it to size the guest IOVA space and treats 0 as
  64 bits, so it must be the widest IOVA the device model translates. A
  hard-coded IVinfo that leaves a size field 0 is Medium. With
  EFRSup=0 an IVHD 11h block must not be emitted. Bits 31:23 and 4:2 are
  reserved and zero, and DMA remap (bit 1) may be set only if every ACPI
  device is declared with an F0h entry and a string UID.

## IVHD 10h and 11h

- Both blocks describe the same IOMMU: DeviceID, Capability offset,
  IOMMU base address, PCI Segment Group, IOMMU info, and the device
  entries must be identical.
- IVHD Length counts from the Type byte through the last device entry:
  a 24-byte header for 10h or 40 bytes for 11h, plus the device entries.
- DeviceID is `pci_get_bdf()` of the IOMMU function at build time; a
  value from the `addr` property or one cached at realize loses the bus
  number. The bus number is not always 0: with `pci-id` the AMDVI-PCI
  device can be created on any bus. Capability offset is the offset of
  the IOMMU capability block in the AMDVI-PCI configuration space. The
  IOMMU base address must equal the capability BAR (`AMDVI_BASE_ADDR`).
  PCI Segment Group is 0. IOMMU info MSInum (bits 4:0) and UnitID (bits
  12:8) must equal capability offset 10h MsiNum and 0Ch UnitID.
- IotlbSup (bit 4) of the Flags byte follows
  `AMDVI_CAPAB_FLAG_IOTLBSUP`, HtTunEn (bit 0) follows
  `AMDVI_CAPAB_FLAG_HTTUNNEL`, and PreFSup (bit 6) in the 10h block
  follows the EFR. PPRSup (bit 7) must match what the device model
  implements. Without a PPR log it stays 0 in the IVHD and in the EFR,
  because a guest that sees it enables peripheral page requests the
  IOMMU never services; check the target tree for PPR logging before
  applying this. A patch that implements PPR logging sets PPRSup and
  MsiNumPPR together (see the next bullet). Matching the EFR does not
  make an unimplemented feature correct; advertising one is Medium.
  Bits 7:6 are reserved in 11h, so PreFSup or PPRSup there is a
  finding.
- The 10h IOMMU Feature Reporting field is derived from the EFR in
  `get_amd_ivhd_feature_report`. When the EFR starts reporting a bit
  that has a Feature Reporting field (NXSup, GLXSup, PASmax, HESup,
  PNBanks and PNCounters for PCSup, MsiNumPPR for PPRSup), the
  conversion must carry it. GATS is 0 when GTSup is 0, and MsiNumPPR is
  0 when PPRSup is 0. Advertising a feature the device model does not
  implement is Medium.
- The 11h EFR Register Image is an exact copy of MMIO 0x30 and comes
  from `amdvi_extended_feature_register()`, the same value the device
  model reports in the register. EFR Register Image 2 mirrors MMIO
  0x1A0, so it stays 0 until the device model implements that register.
  IOMMU Attributes set HATDis (bit 0) exactly when DMA translation is
  off (`dma-translation=off`), matching HATS=11b in the EFR; the other
  attribute bits are 0.

## Device entries

- Encoding: a 4-byte entry is `devid << 8 | type` with the DTE setting
  in byte 3, and an 8-byte alias entry carries DevIDb in bytes 5-6. A
  type 3 (start of range) entry is immediately followed by its type 4
  (end of range); the range is inclusive and does not end below its
  start.
- Every DeviceID that can issue DMA or interrupts through the IOMMU must
  be covered, including empty hot-plug slots and virtual functions.
  Each leaf PCIe bus gets a start/end range for that reason; listing
  only the devices present loses hot-plugged ones.
- Devices behind a conventional bus get one alias start of range (43h)
  and an end of range (4h). DevIDb must be the requester ID
  `pci_device_iommu_address_space()` uses for them: the secondary bus
  with devfn 0 behind a PCIe-to-PCI bridge, otherwise the bridge's BDF.
  An alias range must not overlap a type 1, 2, or 3 entry for the same
  devices.
- BDFs come from `pci_bus_num()` and `PCI_SUBORDINATE_BUS` read when the
  table is built. Values cached at realize predate the firmware's bus
  numbering.
- The walk starts at the bus `amdvi_sysbus_realize` passes to
  `pci_setup_iommu()`; change both together. On a pxb-pcie root bus, the
  bus's parent device is the type-0 pxb device, not a bridge, so reading
  bridge registers from it needs a `pci_bus_is_root()` check first.

## I/O APIC entry and tests

- With interrupt remapping, the IVHD carries a special device entry
  (48h) for the I/O APIC: variety 01h, Handle equal to the MADT I/O APIC
  ID (`ACPI_BUILD_IOAPIC_ID`), and DevIDb `IOAPIC_SB_DEVID`. That
  constant duplicates `AMDVI_IOAPIC_SB_DEVID`, which the device model
  uses as the I/O APIC requester ID; the two must stay equal. Linux
  disables interrupt remapping without the entry. A
  patch that enables or extends remapping of I/O APIC interrupts must
  check that `build_amd_iommu` in the same tree emits this entry; a
  missing entry is Medium.
- There is no HPET entry (variety 02h). An HPET entry belongs in the
  table only once HPET interrupts go through interrupt remapping.
- An IVRS change follows the procedure at the top of
  `tests/qtest/bios-tables-test.c`: list `tests/data/acpi/x86/q35/IVRS.ivrs`
  in `bios-tables-test-allowed-diff.h` in an earlier patch, change the
  code, update the expected table in a final patch, and leave the
  allowed-diff list empty. `test_acpi_q35_tcg_ivrs` covers the table.
