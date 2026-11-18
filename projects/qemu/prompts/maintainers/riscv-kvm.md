+++
title = "RISC-V KVM Register Synchronization"
paths = [
    "target/riscv/kvm/",
    "target/riscv/kvm.c",
]
+++

# RISC-V KVM: Defect Classes to Check

`target/riscv/kvm/kvm-cpu.c` (`target/riscv/kvm.c` in older trees) moves
vCPU state between KVM and `CPURISCVState`. KVM's copy is what the guest
runs on; QEMU's copy is what migration, reset, gdbstub, and the monitor see.
A register missing from one direction is guest state silently lost or
silently stale.

Function names below point to where a rule applies; confirm the current
names in the target tree with `git_grep` before applying a rule, and
follow the current equivalent of anything that has been renamed or moved.

- Symmetry: every register a `kvm_riscv_get_regs_*()` function reads must
  be written back by the matching `kvm_riscv_put_regs_*()` function, and
  the reverse. Compare each pair register by register.
- Whole register classes: syncing a class means all of its architectural
  state, including its control and status register. FP is `f0`-`f31` plus
  `fcsr` (frm and fflags); vector is the registers plus `vstart`, `vl`,
  `vtype`, and `vcsr` (vxrm and vxsat). State that is synced but not
  migrated, or migrated but not synced, does not survive migration.
- Optional registers: a CSR or register an older host kernel may not
  implement must be probed and skipped when absent, through the same
  probing mechanism the file's existing optional CSRs use. An unconditional
  `kvm_get_one_reg()`/`kvm_set_one_reg()` makes vCPU sync fail on those
  hosts.
- Reset: newly synced state must also be reset by the file's vCPU reset
  path.
- Migration checks: a compatibility check that protects the destination
  must run on the destination, so it cannot be gated on state that is only
  set on the source, and every source value it compares against must be in
  the migration stream. Find the vmstate field for each compared value.
- SBI exit handlers that forward to a QEMU backend: `serial_hd(0)` is NULL
  when the machine has no serial backend (`-serial none`), and a backend I/O
  error must be reported to the guest as an SBI error, not end QEMU with
  `exit()`. Both are guest-triggerable host failures.
- Accelerator topology: under KVM the machine has no M-mode interrupt
  contexts and its timer frequency comes from the host. When a patch
  changes what KVM reports, check that the device tree and ACPI tables the
  machine builds under `kvm_enabled()` still match it: read the device tree
  code in `hw/riscv/virt.c` and `hw/riscv/fdt-common.c`, and the ACPI code
  in `hw/riscv/virt-acpi-build.c`.
