# Agent Guidelines

Always work directly on `master` in this repository. Do not create side branches or pull requests.

## Guardrails

### 1. External Resource Lifetimes
- Own every external or OS-managed resource via RAII with deterministic teardown on all error paths and drop, encoding cross-subsystem lifetime dependencies in types rather than convention.
- Never assume an external API reclaims resources cleanly from a single run—verify steady-state resource usage across repeated create, use, and teardown cycles.

### 2. Cross-Feature State & Time
- Model cross-cutting stateful behavior as pure, clock-injected state machines with unified predicates rather than ad-hoc mutable locals scattered across I/O loops.
- Ensure cross-thread handoffs consume rather than re-read stale state and advance time/epochs monotonically so pre-transition events cannot overwrite newer transitions.
- Test stateful features under combined mode interactions, long simulated durations, and out-of-order or randomized event sequences—not only isolated happy paths.

### 3. Real-Environment Verification & Lazy Integration
- Treat mocks and isolated unit tests as insufficient across external boundaries; verify behavior end-to-end against real isolated runtimes whenever feasible.
- Allocate external resources and watchers lazily on demand rather than eagerly at startup, and handle asynchronous external readiness explicitly instead of assuming immediate availability.
- Make runtime behavior directly observable in logs and metrics so failures can be diagnosed from real runs without guessing, and prefer portable APIs over cutting-edge toolchain features.
- Keep `Cargo.toml` MSRV (`rust-version = "1.91"`) green: `[lints.clippy] incompatible_msrv = "deny"` is enforced by `.git/hooks/pre-commit`. Do not follow newer `rustc` deprecation hints into post-MSRV std APIs (e.g. use `compare_exchange_weak` loops instead of `Atomic::try_update`); verify with `/usr/bin/cargo-clippy clippy --all-targets -- -A warnings -D clippy::incompatible_msrv`.
