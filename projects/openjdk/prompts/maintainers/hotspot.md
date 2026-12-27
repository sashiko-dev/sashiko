+++
title = "HotSpot VM"
paths = ["src/hotspot/"]
symbols = ["ResourceMark", "Safepoint", "OrderAccess", "IdealGraph"]
+++
# HotSpot VM: maintainer notes

Review guidance for patches touching the HotSpot JVM (runtime, JIT compilers,
GC, interpreter, class-file parsing, JVMTI/JFR).

- A store to an `oop` field, an array element, or a global root must use the
  collector's write barrier and the object must be reachable from a GC root or
  a handle while a safepoint can happen. Check every path that can safepoint
  or allocate between the last use and the store.
- Raw `oop` values must not be held across a safepoint or a GC-allocation call
  without a `Handle` (or `Handle` scope); verify the lifetime of every raw
  oop and `Klass*` in the patch.
- Locking and ordering: `Mutex`/`Monitor` locks must be released on every exit
  path (use RAII lockers), and shared mutable state must use the required
  `OrderAccess`/atomic ordering rather than plain loads and stores. A check
  that is correct only under x86-TSO is not sufficient for weakly ordered
  targets.
- JIT: C1 and C2 must agree on type, range, nullness and intrinsic handling;
  a patch that changes one compiler's handling of a type, intrinsic or
  deoptimization state should be checked against the other and against the
  interpreter.
- Assertions (`assert`, `guarantee`, `fatal`) encode VM invariants: a
  reachable assertion is a finding even if release builds compile it out.
- Changes to `src/hotspot/share/oops/`, `gc/` or `runtime/` can affect every
  collector and platform; check the `#ifdef` variants and the GC-interface
  callers, not just the default configuration.
- Changes to the class-file parser or bytecode verifier process untrusted
  input: verify every length, offset and count read from the file before it
  is used to index or allocate.
- A `jtreg` test for a HotSpot fix should include the `@run main/othervm` (or
  compiler) flags that make the bug reproduce; a test that runs only in the
  default configuration may not exercise the fix.
