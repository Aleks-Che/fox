//! Scheduler-replay benchmark of [`Lanes::submit`] with real [`Command`]
//! values and the real scheduler mutex; see docs/dstorage-submit-benchmark.md
//! for what it measures and what it does not. Run alone, in release mode:
//! `cargo test --release -p victory-hle --lib benchmark_submit_capacity_with_real_commands -- --ignored --nocapture --test-threads=1`
// Adapted from larp-main crates/larp-hle/src/modules/dstorage/submit_bench.rs.
// Our `submit` takes an extra `early`; it is fixed to the same value in
// every round and must stay the same in any control tree compared against.
use super::*;
use std::hint::black_box;
use std::time::Instant;

/// The title asked for the submit (not our half-full auto-submit): fixed
/// for both variants of any comparison, or the numbers are not comparable.
const EARLY: bool = false;

/// Lanes without workers, as the tests' `lanes` helper builds them.
fn test_lanes(staging: u64) -> Lanes {
    Lanes {
        lanes: HashMap::new(),
        next_id: 0,
        next_seq: 0,
        staged: 0,
        staging,
        starved: false,
        next: false,
        blocked: None,
        clock: [0; 4],
        now: 0,
        lane_now: [0; 4],
        done: Default::default(),
        refused: 0,
        bcpack: Default::default(),
        since: None,
        running_since: HashMap::new(),
    }
}

/// A raw read of `source_size` bytes: no source pointer, so `Read::new`
/// holds no file reference and nothing here touches a file.
fn test_req(source_size: u32, options: u64) -> Request {
    Request {
        options,
        destination: std::ptr::null_mut(),
        page_offset: 0,
        destination_size: source_size,
        source: std::ptr::null(),
        offset: 0,
        source_size,
        intermediate_size: 0,
        tag: 0,
        name: std::ptr::null(),
    }
}

#[test]
#[ignore = "scheduler benchmark; run alone in release mode with --nocapture"]
fn benchmark_submit_capacity_with_real_commands() {
    for (batch, rounds) in [(1usize, 2000usize), (64, 2000), (4095, 300)] {
        let scheduler = Scheduler {
            lanes: Mutex::new(test_lanes(32 << 20)),
            work: Condvar::new(),
            finished: Condvar::new(),
        };
        scheduler.lock().lanes.insert(1, Lane::new(0, 4160));
        let mut growth = 0usize;
        let mut submit_ns = Vec::with_capacity(rounds);
        let mut held_ns = Vec::with_capacity(rounds);
        let mut retained = 0;
        for round in 0..rounds + 10 {
            // Each enqueue takes its own lock, as the API's enqueue does.
            for n in 0..batch {
                let mut lanes = scheduler.lock();
                let lane = lanes.lanes.get_mut(&1).unwrap();
                let capacity = lane.unsubmitted.capacity();
                let mut request = test_req(64 << 10, 0);
                request.tag = black_box((round * batch + n) as u64);
                lane.unsubmitted
                    .push(Command::Read(Read::new(request, Note::default())));
                if round >= 10 && lane.unsubmitted.capacity() != capacity {
                    growth += 1;
                }
            }
            // Submit takes a separate lock; the hold sample covers the
            // critical-section body, not acquisition or unlock.
            let mut lanes = scheduler.lock();
            let held = Instant::now();
            let begin = Instant::now();
            lanes.submit(1, EARLY);
            let submit = begin.elapsed().as_nanos();
            let lane = &lanes.lanes[&1];
            retained = lane.unsubmitted.capacity();
            assert_eq!(lane.reads.len(), batch);
            let duration = held.elapsed().as_nanos();
            drop(lanes);
            // Completion, modelled without file I/O or worker scheduling.
            scheduler.lock().lanes.get_mut(&1).unwrap().reads.clear();
            if round >= 10 {
                submit_ns.push(submit);
                held_ns.push(duration);
            }
        }
        submit_ns.sort_unstable();
        held_ns.sort_unstable();
        println!(
            "submit_capacity batch={batch} rounds={rounds} command_bytes={} retained_commands={retained} retained_bytes={} vector_growth_events={growth} submit_p50_ns={} submit_p99_ns={} mutex_hold_p50_ns={} mutex_hold_p99_ns={}",
            size_of::<Command>(),
            retained * size_of::<Command>(),
            submit_ns[rounds / 2],
            submit_ns[rounds * 99 / 100],
            held_ns[rounds / 2],
            held_ns[rounds * 99 / 100]
        );
    }
}
