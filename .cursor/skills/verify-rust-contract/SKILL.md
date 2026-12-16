---
name: verify-rust-contract
description: Verifies known Rust functionality contracts with Verus proofs and Loom concurrency models. Use for formal verification, pre/postconditions, invariants, atomic ordering, race or interleaving checks, and reviewing proof claims.
---

# Verify a contract, not a copy of the implementation

Start with a statement a counterexample could disprove:

> Given **inputs and initial state**, when **operation or concurrent history** occurs, **observable result and preserved invariant** must hold. Source: **spec, accepted ticket or regression test**. Exclusions: **explicit limits**.

Trace it to the production symbol and callers. Resolve conflicts before proving a stronger or weaker property. Deriving both the spec and implementation from the same expression can certify the same mistake twice. Keep ordinary Rust tests at the public boundary.

Inspect manifests, toolchain pins, existing proof targets and CI first. Reuse the repository's commands where present. Otherwise isolate verification from normal builds; don't assume `cargo test` runs Verus or that a Loom target exists. Record versions, flags and the checked revision. If a tool is unavailable, report **not run**, not verified.

## Verus: what must hold for every allowed input?

- Prefer verifying the executable Rust kernel used by production. Express the expected result independently with `spec fn` or `ensures`; justify each `requires` at the call site. Account for error returns, mutation (`old`), machine widths, casts, overflow, bounds and termination. Add loop invariants for initialization, preservation and exit, and `decreases` for progress where needed.
- Keep pure arithmetic separate from I/O, time, GPU calls and unsupported libraries. If only a model is verifiable, name the correspondence gap and compare it against production on boundary cases. List all trusted code. Don't introduce `assume`, `admit`, unchecked bodies or impossible preconditions to turn a failure green.
- For a standalone file with `use vstd::prelude::*;` and a `verus!` block, run `verus --crate-type=lib <file.rs>`. Inspect the verified count, errors, warnings and any filters. A skipped function, timeout or successful Rust compilation is not a proof.

Example: `elysian-protocol/src/mqtt.rs` (under `crates/`) documents the sequence ID range. This **model** proves only the mapping, not the clock, atomic allocation or uniqueness:

```rust
use vstd::prelude::*;
verus! {
    pub fn project_id(n: u64) -> (id: u64)
        ensures 20_000 <= id < 30_000,
    {
        20_000 + n % 10_000
    }
}
```

Check zero, 9,999, 10,000 and `u64::MAX` against the executable mapping. Changing the modulus to 10,001 should invalidate the bound. Restore the original and rerun. Don't claim global uniqueness: the range repeats.

## Loom: what can happen when operations overlap?

- Identify the participants, shared state, allowed outcomes and linearization points. Reuse the production transition code via a small synchronization adapter. Select `loom::sync` (including atomics and `Arc`) and `loom::thread` for the model, standard primitives otherwise. Preserve memory orderings and lock boundaries. An uninstrumented `std` atomic inside a Loom thread is invisible to the scheduler.
- Keep Loom test-only. For a standalone model use a dev-dependency and a named integration test. For shared code follow the repo's feature or `cfg(loom)` wiring, including a dependency visible to the library under that configuration. Don't set global flags for normal builds.
- Create fresh state **inside** `loom::model` on every execution. Start competing operations before joining, assert observable invariants at the relevant operation and after joins, and replace time/network inputs with explicit cases. Avoid sleeps, unbounded retries and extra synchronization that hides the race.
- For `next_sequence_id`, model two callers starting at zero with a fixed seed; preserve the separate fetch, seed store and second fetch. Also start near wraparound. Assert the documented range for both returns. If the only claim is arithmetic, the Verus proof suffices; a concurrency model needs a reason to explore histories.

For example, given a **separate** contract “observing ready implies the payload is published”, check the reader *before* joining the writer:

```rust
#[test]
fn publication() {
    use loom::{sync::{Arc, atomic::{AtomicUsize, Ordering::*}}, thread};
    loom::model(|| {
        let pair = Arc::new((AtomicUsize::new(0), AtomicUsize::new(0)));
        let tx = pair.clone();
        let writer = thread::spawn(move || {
            tx.0.store(42, Relaxed);
            tx.1.store(1, Release);
        });
        if pair.1.load(Acquire) == 1 {
            assert_eq!(pair.0.load(Relaxed), 42);
        }
        writer.join().unwrap();
    });
}
```

With this test in `tests/publication.rs` and Loom available, run `cargo test -p <crate> --test publication -- --nocapture`. Confirm a nonzero test count. As a negative control, temporarily weaken the release store to relaxed and look for stale payload; restore and rerun. Keep counterexamples as minimal regression cases, not failing tests on the main path.

## State exactly what passed

Report **contract and source → production code vs model → command and result → assumptions and gaps**. Separate Verus obligations proved, Loom schedules explored (threads, inputs, preemption/branch/permutation limits and early stops), and ordinary tests. A limit hit is incomplete exploration. A passing bounded model is not a proof of arbitrary schedules, weak-memory behaviors outside Loom's model, fairness or liveness.
