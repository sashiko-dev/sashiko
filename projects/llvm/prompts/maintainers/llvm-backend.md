+++
title = "LLVM Backend and Targets"
paths = ["llvm/lib/CodeGen/", "llvm/lib/Target/", "llvm/include/llvm/CodeGen/", "llvm/include/llvm/Target/"]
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
