+++
title = "Core Kernel Internals and Scheduler"
paths = [
    "kernel/",
    "include/zephyr/kernel.h",
    "include/zephyr/kernel_structs.h",
    "include/zephyr/kernel/",
    "include/zephyr/spinlock.h",
    "include/zephyr/init.h",
    "include/zephyr/syscall*.h",
]
symbols = [
    "arch_switch",
    "z_pend_curr",
    "z_sched_*",
    "z_swap",
    "z_try_abort_timeout",
]
+++

# Core Kernel Internals and Scheduler

Applies to Zephyr core kernel code, scheduler primitives, kernel headers, and
internal synchronization or IPC helpers. Verify every claim against the target
tree and apply only where the patch reaches the rule.

## SMP invariants and internal helper contracts

Source: doc/kernel/services/smp/smp.rst;
doc/kernel/services/synchronization/mutexes.rst; include/zephyr/kernel.h.

- Every internal list or thread-state field mutated on a lock path (such as
  `held_mutexes`, wait queues, or scheduler thread state) must hold the same
  lock on every unlock, abort, and traversal path. Under `CONFIG_SMP`, another
  CPU can mutate or walk the same state concurrently.
- In priority-inheritance updates, verify that boost priority is recomputed per
  link along the chain so boosting a waiter cannot lower a deeper owner's
  priority.
- Verify the exact return-value contract of internal kernel primitives (such as
  `z_try_abort_timeout()`, `z_pend_curr()`, and `z_swap()`) in the target tree
  before gating on or inverting their return value; an inverted guard under
  `CONFIG_SMP` can strand a waiter.
- Do not spin-wait inside an ISR or cross-CPU IPI path where two CPUs can wait
  on each other and deadlock.
- Do not flag intentional lockless reads or scheduler fast-path idioms without
  showing a concrete broken interleaving under the target configuration.

## Header layering, tracing, and object tracking

Source: doc/services/tracing/index.rst; include/zephyr/tracing/tracing.h;
include/zephyr/kernel/obj_core.h.

- Watch for circular `#include` dependencies between `kernel.h`,
  `kernel_structs.h`, `spinlock.h`, `system_timer.h`, and `arch/*/arch.h`.
  Trace the include chain when adding a header include to a core kernel header.
- Changes to core synchronization primitives or kernel objects must preserve
  `SYS_PORT_TRACING_*` hooks and `CONFIG_OBJ_CORE` tracking; flag changes that
  silently drop tracing or object-tracking instrumentation.

## Core kernel API, Kconfig, and portability conventions

Source: doc/contribute/guidelines.rst;
doc/kernel/services/other/assert.rst; include/zephyr/kernel.h.

- Blocking kernel IPC APIs should accept a `k_timeout_t` parameter rather than
  blocking unconditionally, matching Zephyr's IPC conventions (`Low` severity
  unless callers cannot recover from unbounded waits).
- Check Kconfig gating semantics: `CONFIG_DEBUG` controls compiler optimization
  levels rather than runtime assertions; runtime self-checks belong under
  `CONFIG_ASSERT` or a dedicated option (`Low` severity).
- Keep internal helpers out of public `include/zephyr/kernel.h`, use existing
  struct accessors instead of reaching into private fields directly, and avoid
  duplicating core IPC paths when shared helpers apply (`Low` severity).
- For changes affecting scheduler hot paths, initialization contracts, or
  `arch_switch` boundaries, check cross-architecture portability across `arch/`
  and flag unnecessary hot-path overhead or arch-specific assumptions.
