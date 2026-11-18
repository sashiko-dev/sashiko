+++
title = "RISC-V Machine Firmware Description (Device Tree and ACPI)"
paths = [
    "hw/riscv/",
]
+++

# Device Tree and ACPI Must Describe the Emulated Machine

RISC-V machines build their device tree at runtime (`qemu_fdt_*` calls,
`hw/riscv/fdt-common.c`), and `virt` also builds ACPI tables
(`hw/riscv/virt-acpi-build.c`). The guest trusts this description, not the
hardware, so a value that disagrees with what QEMU emulates is a
guest-visible bug even when the device model itself is correct. For every
node, property, or table field a patch adds or changes, find the code that
creates and configures the emulated device and compare the two.

File and function names below point to where a rule applies; confirm the
current names in the target tree with `git_grep` before applying a rule,
and follow the current equivalent of anything that has been renamed or
moved.

- Frequencies: `timebase-frequency` and the ACPI RHCT time base must equal
  the frequency the timer device is created with, and under KVM the host's
  frequency (`kvm_riscv_get_timebase_frequency()`).
- Register layout: register stride and access width in the description
  (`reg-shift`, `reg-io-width`, the ACPI SPCR or GAS access width) must
  match the device's MMIO implementation. Read the board's creation call
  for the device in the target tree to get them (for a UART, the
  `serial_mm_init()` call and the register shift it passes) rather than
  assuming them from another board or an earlier revision.
- Addresses: a node's unit address (`name@addr`) must equal the first address
  in its `reg`. `reg`, `ranges`, `iommu-map`, and `msi-map` entries must use
  the device's real base and size, with lengths given as counts (0x10000 IDs,
  not 0xffff) and no placeholder or zero-length entries.
- Interrupt topology: `interrupts-extended`, PLIC, APLIC, and IMSIC contexts,
  and ACPI MADT RINTC context IDs must match the contexts the interrupt
  controller is configured with. A hart without S-mode has no S context,
  under KVM there are no M-mode contexts, and the context numbering must
  follow the rule the controller itself uses. When a patch changes how the
  controller is configured (for example through
  `riscv_plic_hart_config_string()`), re-check every place that describes it.
- Accelerators: every value that differs under `kvm_enabled()` must be
  computed the same way in the device tree path and the ACPI path.
- Advertised counts: values the guest sizes itself by (guest interrupt
  files and `riscv,guest-index-bits`, harts, interrupt sources) must be what
  the machine actually provides, never a stand-in chosen to make other
  arithmetic work.
- Machine options: check the description under every option that changes the
  hardware (`aia=`, `aclint=`, an IOMMU, ACPI on and off), not only the
  default configuration.
