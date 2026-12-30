+++
title = "LLVM Backend and Targets"
paths = ["llvm/lib/CodeGen/", "llvm/lib/Target/", "llvm/include/llvm/CodeGen/", "llvm/include/llvm/Target/", "llvm/include/llvm/IR/RuntimeLibcalls.td"]
symbols = ["SelectionDAG", "MachineInstr", "TargetLowering"]
+++
# LLVM Backend: maintainer notes

Review guidance for patches touching instruction selection, machine passes,
and target backends.

- A calling-convention, register-class, or ABI decision is mirrored in the
  frontend, the target lowering, and the assembler/disassembler surfaces.
  When a patch changes one, check whether the counterparts need the same
  change; an ABI mismatch is user-visible and cannot be repaired by a later
  pass.
- `TargetLowering` and TableGen lowering code may only assume a type is
  legal, a value is in a register, or a node has the expected operand count
  when a target hook (`isTypeLegal`, `hasOperation`, `allowsMemoryAccess`,
  `shouldExpand*`) has established it for every subtarget the code can run
  under.
- When a patch changes a DAG legalization action, a TableGen selection
  pattern (`any_fpround`, `any_fpextend`, `Pseudo*`), or a lowering
  dispatch, check that the tests cover (a) a direct test of the node
  kind it newly legalizes or selects (e.g. a direct `STRICT_FP_ROUND`/
  `STRICT_FP_EXTEND`, not only one reached through an `int -> bf16`
  chain), and (b) every subtarget configuration the change applies to,
  e.g. RV32 and RV64 with and without D or Zfh/Zfhmin, every extension
  named in the predicate, and `-disable-strictnode-mutation` where
  strict nodes are asserted. Name the missing node kind or subtarget
  configuration.
- If a flag, target feature, or subtarget predicate gates an instruction
  variant, the same predicate must gate every place that selection, assembly
  printing, code emission, and optimization identity assume the variant.
- `MachineInstr` bundles, implicit operands, and physical-register liveness
  are invariants of the machine scheduler and register allocator; a patch
  that removes or rewrites an instruction must update `MachineRegisterInfo`
  uses and defs and the `LiveIntervals`/`LivePhysRegs` state consistently.
- Do not flag a target-specific change because it does not apply to other
  targets when the feature or instruction does not exist there; ask whether
  the same source-level semantic must be preserved on every target instead.
- Gate extension-dependent lowering and selection on the subtarget feature
  predicates that describe the extension (e.g. RISC-V's
  `Subtarget.hasStdExt*()`/`hasVendor*()`/`hasVInstructions*()`, or the
  equivalent feature query on other targets), not on an indirect proxy such
  as `isOperationCustom()`/`isOperationLegal()`: a `Custom`/`Legal` action
  can be set by another extension or only for the non-strict node, so a
  derived flag (e.g. `HasF64ToBF16 = isOperationCustom(ISD::FP_ROUND,
  MVT::bf16)`) can disagree with the real extension availability for some
  subtarget combination. Enumerate the extension combinations and check the
  lowering.
- A strict (`ISD::STRICT_*`) custom lowering must thread the chain through
  every chain-carrying operation (e.g. strict compares and arithmetic, or
  any load/store/call/atomic used for correction), not through value-only
  extracts, and propagate the source node's `SDNodeFlags` (`NoFPExcept`
  for `fpexcept.ignore`). A compare used for correction that lowers to a
  signaling FP comparison raises `FE_INVALID` for a quiet NaN (e.g. RISC-V's
  signaling `flt`/`fle`), while a constrained narrowing must be quiet for a
  qNaN; use a quiet compare: the `STRICT_FSETCC` opcode rather than the
  signaling `STRICT_FSETCCS` (the quiet/signaling choice is fixed by the
  opcode and target ISel, not by the condition code such as
  `SETOLT`/`SETOLE`), an integer-domain compare, or skip the correction for
  NaN. A strict path whose final step expands to a compiler-rt conversion
  builtin (`__truncdfbf2`, `__truncsfbf2`, `__extendbfsf2`, ...) must be
  checked against the builtin's implementation in
  `compiler-rt/lib/builtins/`, not against a fixed assumed contract: verify
  whether the conversion rounds and writes the target's FP exception flags
  (e.g. RISC-V's `fflags` CSR) — a truncating/narrowing conversion such as
  `__truncdfbf2` typically rounds to nearest and drops `FE_INEXACT`, while
  an exact widening such as `__extendbfsf2` typically does not — and do not
  assume this holds for every builtin.
- When a patch adds an `RTLIB` / `RuntimeLibcalls.td` mapping for a
  compiler-rt builtin, check that the symbol is implemented in
  `compiler-rt/lib/builtins/`; if it is not, report the missing builtin. Do
  not apply this check to mappings that name libc/libm or OS/ABI runtime
  calls, which legitimately live outside `compiler-rt/lib/builtins/`. A
  mapping in generic code (`RuntimeLibcalls.td`,
  `TargetLoweringBase.cpp`) is not target-specific: it changes the libcall
  declarations for every target.
