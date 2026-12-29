+++
title = "C API and Runtime Core"
paths = ["Objects/", "Python/", "Include/", "Parser/", "Modules/"]
symbols = ["Py_INCREF", "Py_DECREF", "PyErr_Occurred", "PyTypeObject", "Py_buffer", "PyObject"]
+++
# C API and Runtime Core: maintainer notes

Review guidance for patches touching the C runtime core, the object
implementation layer, the public C API, and C extension modules.

- Reference counting is the primary correctness contract. Every `PyObject*`
  must be classified as "new" or "borrowed": a new reference must be
  `Py_DECREF`-ed exactly once on every path (use a single `goto` cleanup
  label); a borrowed reference must be `Py_INCREF`-ed before it is stored,
  returned, or used across a call that can release its owner. `Py_XDECREF`
  accepts null; `Py_DECREF` does not.
- Error handling: a call that returns `NULL` (or `-1` for `Py_ssize_t`/`int`)
  has set an exception; the patch must check the return and propagate without
  overwriting the pending exception or returning a value with one set. A
  cleanup path that runs after `PyErr_Occurred()` must not call a function that
  can itself fail and clear it.
- Public API/ABI stability: do not change the layout of public structures
  (`PyObject`, `PyTypeObject`, `PyLongObject`, `Py_buffer`), remove or re-sign
  a public function, or alter a `PyTypeObject` slot's contract. New public API
  needs the matching `Include/` declaration; limited-API additions need the
  right `Py_LIMITED_API` version guard, and existing limited-API consumers
  must keep compiling.
- Type slots must agree: `nb_add`/`nb_inplace_add`, `tp_iter`/`tp_iternext`,
  `tp_getattro`/`tp_setattro`, `sq_item`/`mp_subscript`, and the
  `__len__`/`sq_length` pair are separate entry points that the interpreter
  invokes consistently; a patch that fixes one but not its sibling changes
  behaviour for exactly the cases the patch claims to fix.
- Buffer protocol and length arithmetic: `Py_buffer` `len`/`itemsize`/`ndim`
  and `Py_ssize_t`/`size_t` computations must be checked for overflow before
  allocation or indexing; untrusted `shape`/`strides` from a buffer are input,
  not trusted invariants.
- GIL and thread state: `Py_BEGIN_ALLOW_THREADS`/`Py_END_ALLOW_THREADS` must
  be balanced and must not wrap code that touches `PyObject*` without holding
  the GIL or a lock; a free-threaded build (`Py_GIL_DISABLED`) requires the
  patch to use the right locks, atomics, or per-object state for shared data.
- `assert()` in debug builds (`--with-pydebug`) is a real failure, not a
  diagnostic: report a reachable assertion and check what the release build
  does instead.
- C extension modules under `Modules/` must build and behave on every
  supported platform: check the `#ifdef`/`#if defined(...)` variants and the
  build configuration (`configure`, `Modules/Setup*`) that select them.
