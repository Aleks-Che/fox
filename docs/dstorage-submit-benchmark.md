# Pending-command capacity benchmark

Run alone, in an optimized build:

```text
cargo test --release -p victory-hle --lib benchmark_submit_capacity_with_real_commands -- --ignored --nocapture --test-threads=1
```

The ignored test (`crates/victory-hle/src/modules/dstorage/submit_bench.rs`)
exercises the actual `Lanes::submit` implementation using actual `Command`
values, the real scheduler mutex, and batches of 1, 64 and 4,095 reads.
Ten warmup batches are excluded. It reports actual element size, retained capacity
and bytes, vector capacity-growth events, submit p50/p99 and mutex-body hold
p50/p99. Each enqueue takes its own scheduler lock; Submit takes a separate lock,
matching the API's locking boundaries. Capacity growth is the vector-allocation/
reallocation proxy; it is not a process-wide allocator trace. The hold sample
covers the Submit critical-section body, including timing/capacity checks. It
excludes lock acquisition/unlock and has no contending worker threads.
Clearing the read queue in a separate critical section between batches models
completion without performing file I/O, decompression, resource operations or
worker scheduling. Fairness, cancellation and status ordering have separate tests.

Our `Lanes::submit(id, early)` takes an extra `early` argument (whether the
start came before the title's own submit). The benchmark fixes it to `false`
(the title asked for the submit) in every round; any control variant must use
the same value, or the comparison is not valid.

For a control, copy this test code onto the pinned parent tree and revert only
the `Lanes::submit` change being evaluated (the current baseline moves the batch
with `std::mem::take(&mut lane.unsubmitted)`). Keep the same toolchain, release
settings, CPU load, batch counts and `early` value. Repeat after all
builds/compilers have stopped. Report retained memory as well as allocator churn;
an optimization that keeps a live lane's high-water allocation trades churn for
retained bytes, and both numbers belong in the report.

These are scheduler-replay measurements, not game FPS, storage throughput, mutex
contention under multiple producers, or an end-to-end streaming benchmark.