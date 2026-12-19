# Agent Guidelines

Always work directly on `master` in this repository. Do not create side branches or pull requests.

## Guardrails

### 1. Native / GPU / OS Resource Lifetimes & Leaks
- Wrap every native resource (FDs, pixmaps, DMA-BUFs, GEM/DRM handles, GL/CUDA/VAAPI objects) in RAII owners with explicit teardown on every error path and `Drop`.
- Enforce cross-subsystem drop ordering in types (e.g., keep-alive tokens ensuring imported/derived handles are destroyed and synced before their backing allocations).
- Never trust that OS/driver APIs reclaim memory on handle close after a single run—verify steady-state memory/VRAM/FD counts across repeated create/connect/disconnect cycles.

### 2. Cross-Feature State & Time Interactions
- Do not manage cross-cutting state (timers, watchdogs, pause/resume, idle-skip, rate control, privacy gates) via ad-hoc mutable locals and wall-clock `Instant::now()` inside I/O loops. Extract a pure, clock-injected state machine with one shared predicate for every mode that interacts.
- Consume cross-thread mailbox state (`.take()`) and advance timestamps monotonically so stale pre-transition events can never overwrite a reset.
- Pair every stateful feature with multi-feature interaction tests (long simulated durations, stale/out-of-order events, and randomized state-machine invariant tests against a simple oracle)—not just isolated happy-path unit tests.
