+++
title = "RISC-V Target Correctness Checks"
paths = [
    "target/riscv/",
]
+++

# RISC-V Target: Defect Classes to Check

The RISC-V upstreaming policy lives in its own note. This note lists the
defect classes RISC-V target patches most often introduce. For every
modified CSR, instruction, helper, or CPU property, walk this list and
either rule each item out with the code that proves it or raise a concern.

Function, macro, and field names below point to where a rule applies;
confirm the current names and layouts in the target tree with `git_grep`
before applying a rule, and follow the current equivalent of anything that
has been renamed or moved.

## RV32, RV64 and endianness

- Check every changed path for RV32 as well as RV64. A writable-bit mask
  extended only inside a `riscv_cpu_mxl(env) == MXL_RV64` block drops bits
  the specification also defines for RV32 (most envcfg, status and counter
  control bits sit in the low 32 bits). On RV32 the high half of a 64-bit
  CSR is a separate `*h` CSR that needs its own handling.
- `target_ulong` is 32 bits in riscv32 builds. Passing a `uint64_t` through
  a `target_ulong *` leaves its upper half uninitialized; storing a 64-bit
  value in a `target_ulong` truncates it; when a function changes from
  returning one half to returning the whole 64-bit value, every RV32 caller
  must change with it.
- A constant shifted into bit 31 (`2 << 30`) is a negative `int` and
  sign-extends when combined with a 64-bit value; such masks need an
  unsigned type (`BIT_ULL`, `MAKE_64BIT_MASK`, a `U`/`ULL` suffix).
- Guest data accesses carry the guest's data endianness. A new load or
  store must apply it the way its siblings in the same translation file do
  (today the `gen_load`/`gen_store` wrappers add `ctx->mo_endianness` and
  helpers use `mo_endian_env()`); a direct `tcg_gen_qemu_ld`/`st` that
  bypasses the wrapper must add it itself.

## CSRs

- CSRs are WARL. A write must be legalized, not stored verbatim: reserved
  encodings (XLEN fields such as UXL and SXL, reserved trigger types,
  address bits below IALIGN as `get_xepc_mask()` enforces for xepc) are
  rewritten to a legal value. A `vs*` CSR needs the same legalization as its
  supervisor counterpart, for every XLEN including RV128.
- No value the guest can write may reach `g_assert_not_reached()` or
  `abort()`; that is a guest-triggerable host crash.
- Check that the `predicate` in `riscv_csr_operations` covers every
  privilege mode (M-mode included), virtualization mode, and every enable
  bit the extension defines (`menvcfg`, `henvcfg`, `mstateen`). Take the
  expected checks from the tree: the extension's enable bits in
  `target/riscv/cpu_bits.h`, the predicates of the extension's sibling CSRs
  in `target/riscv/csr.c`, and the access rule the commit message states. A
  missing check exposes the CSR where it must trap; an extra one traps where
  access is granted.
- `rmw` handlers receive `ret_value == NULL` when the old value is discarded
  (a CSR write with rd = x0); writing through it unconditionally is a NULL
  dereference.
- A change to the CSR access contract must reach every CSR access entry
  point, not only the instruction path. Find them with `git_grep` (today
  `riscv_csrrw()` and `riscv_csrrw_check()` for instructions,
  `riscv_csr_read()` in `cpu.h`, and `riscv_csrrw_debug()` for gdbstub).

## CPU state and properties

- Reset clears only part of `CPURISCVState`. Read the struct in
  `target/riscv/cpu.h` at the target commit to find the boundary (today the
  `Fields from here on are preserved across CPU reset.` comment): a new field
  goes before it unless it must survive reset, and a field placed after it
  is not cleared by reset.
- File-scope `static` state written from per-CPU init, realize, or validation
  code is shared by every hart: the second hart overwrites (and leaks) the
  first hart's allocation, or one hart's result leaks into the next. Per-hart
  state belongs in the CPU object.
- When a property changes unit (bits versus bytes, as `vlen` and `vlenb`),
  every comparison and setter must change with it.
- A new extension needs every registration point: its ISA string entry
  (today an `ISA_EXT_DATA_ENTRY` in `isa_edata_arr`), its property table
  entry, and the implied and required extension checks. Find them by
  searching for how an existing extension of the same kind is registered.
- A profile, CPU model, or user-option setter that also forces other
  properties must apply them only in the direction being set: disabling must
  not run the enabling side effects.

## TCG helpers and translation

- `GETPC()` returns its own caller's return address, so it is valid only in
  the top-level `HELPER()` called from the translation block; a nested
  function must take the return address as a parameter
  (`docs/devel/loads-stores.rst`).
- `translator_ld*` may be called only during translation, never from helpers
  or other code that runs outside the translation loop
  (`include/exec/translator.h`).
- Vector instructions with `vstart >= vl`, including `vl == 0`, must not
  execute their body and must leave the destination unchanged, including
  element 0 of a reduction. `VSTART_CHECK_EARLY_EXIT` belongs in the function
  that performs the work, not only in an inner callee.
- Exception cause codes are the `RISCV_EXCP_*` values in
  `target/riscv/cpu_bits.h`. A changed instruction or helper must raise the
  same causes as the existing instructions of its class (find them with
  `git_grep`), and an AMO or other read-modify-write access raises the
  store/AMO causes, never the load causes.
- A page-table walk that restarts after a failed atomic A/D update must
  reinitialize every walk variable it advanced.
