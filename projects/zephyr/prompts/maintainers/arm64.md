+++
title = "ARM64 Architecture Backend and GICv3"
paths = [
    "arch/arm64/",
    "include/zephyr/arch/arm64/",
    "drivers/interrupt_controller/intc_gicv3*",
    "include/zephyr/drivers/interrupt_controller/gicv3*",
]
symbols = [
    "BASE_XLAT_LEVEL",
    "PTE_BLOCK_DESC_*",
    "PTE_SW_WRITABLE",
    "SCTLR_EL*",
    "z_arm64_*",
]
+++

# ARM64 Architecture Backend and GICv3

Applies to the AArch64 architecture backend (`arch/arm64/`), ARM64 headers, and
GICv3/ITS interrupt controller code. Verify register bit definitions, macros,
and configuration guards in the target tree before reporting a defect; do not
rely on unverified architecture manual bit layouts from memory.

## Exception vectors, assembly ABI, and unwinding

Source: doc/hardware/arch/arm64.rst; doc/services/debugging/coredump.rst;
arch/arm64/core/vector_table.S; scripts/coredump/gdbstubs/arch/arm64.py.

- Each AArch64 exception vector slot in `arch/arm64/core/vector_table.S` is
  limited to 128 bytes (`0x80`). Check worst-case `#ifdef` combinations (such
  as `CONFIG_EXTRA_EXCEPTION_INFO`, `CONFIG_ARM64_SAFE_EXCEPTION_STACK`,
  `CONFIG_FRAME_POINTER`, and `CONFIG_FPU_SHARING`) to ensure no vector entry
  overflows into the adjacent slot (`High` severity).
- Across `.S` exception and context-switch paths, verify 16-byte stack pointer
  alignment, callee-saved register preservation, and `SPSR_ELx` / `ELR_ELx`
  restoration before `eret`.
- When exception frame layouts or saved register blocks change, check whether
  coredump and GDB stub decoders (such as
  `scripts/coredump/gdbstubs/arch/arm64.py`) need matching updates.
- Stack unwinding on ARM64 must validate frame pointers against the target
  thread's own stack bounds rather than accepting any mapped address.

## MMU, XLAT tables, caches, and barriers

Source: doc/kernel/memory_management/virtual_memory.rst;
doc/kernel/memory_management/demand_paging.rst; arch/arm64/core/mmu.c.

- Distinguish structural page-table bits from access-permission bits (such as
  `PTE_BLOCK_DESC_AP_RO`, `PTE_SW_WRITABLE`, `MT_RO`, and `MT_RW_AP_ELx`) on
  fault and demand-paging paths so read-only user pages cannot be dirtied or
  written (`High` severity).
- Check `SCTLR_ELx` (`M`, `C`, `I`) ordering and cacheability: enabling the MMU
  without `SCTLR.C` makes translation table walks non-cacheable, and toggling
  cache bits before `SCTLR.M` takes effect does not control MMU-enabled
  behavior. Verify the target tree's reset and MMU-enable sequence.
- Check XLAT level bounds (including `BASE_XLAT_LEVEL == 0` loop termination),
  TLB maintenance ordering (`tlbi` followed by `dsb` and `isb`), and empty
  Devicetree `zephyr,memory-region` arrays that can collapse to zero-length
  initializers.

## SMP secondary CPUs, IPIs, and GICv3

Source: doc/kernel/services/smp/smp.rst; arch/arm64/core/smp.c;
drivers/interrupt_controller/intc_gicv3.c.

- Per-CPU hardware setup (debug, PMU, GICR, or system registers) performed only
  on the boot CPU or gated by a single global `initialized` flag leaves
  secondary CPUs unconfigured under `CONFIG_SMP`; check secondary-CPU bringup
  paths.
- Verify SGI/IPI dispatch under `CONFIG_ASSERT=n`: never rely on `__ASSERT()`
  alone to prevent fallthrough into the wrong IPI handler (for example,
  dropping memory-domain synchronization IPIs).
- On SMP fatal and coredump paths, verify how threads actively executing on
  other CPUs are handled rather than guarding only the faulting CPU's thread.

## Relocations, headers, and shared ARM Kconfig

Source: arch/arm64/core/elf.c; arch/common/Kconfig.

- In ELF/llext relocation code (`arch/arm64/core/elf.c`), bounds checks must
  cover the full access width (for example, 8 bytes for 64-bit relocations),
  not only the starting offset (`High` severity).
- Public headers under `include/zephyr/arch/arm64/` should wrap declarations in
  `extern "C"` guards for C++ callers (`Low` severity).
- Reuse shared ARM options in `arch/common/Kconfig` rather than defining
  duplicate ARM64-only Kconfig symbols, and prefer `sys_csrand_get()` over
  `sys_rand_get()` for security-sensitive keys such as PAC.
