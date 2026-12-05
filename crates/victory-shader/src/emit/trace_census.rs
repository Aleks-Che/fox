//! Step P0 of hardware ray tracing: a census of the programs that trace rays
//! (`VICTORY_HW_RT_CENSUS=1`, off by default; logging only, the translation is unchanged).
//! For each program with the GPU's node-test instructions (`image_bvh64_intersect_ray`,
//! `image_bvh_intersect_ray`) it says how many there are, the loops they sit in, whether such a
//! loop keeps a stack in shared memory, whether it samples a texture inside (a sign of
//! candidate processing, an alpha test, which a first stage of lifting leaves out), and how many
//! memory loads follow the loop, all and those reading what the loop wrote (the reads a lifted
//! query must account for). Shared-memory ops hint at a stack (both templates use shared memory:
//! B keeps its wave-shared top level there). The line comes only for programs translated in the
//! run: a census starts from an empty shader cache, or uses `victory replay --retranslate`. Programs are found
//! by the instruction alone.

use crate::ir::{Exit, Program};

/// Whether the census is asked for.
pub(super) fn on() -> bool {
    static ON: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *ON.get_or_init(|| std::env::var_os("VICTORY_HW_RT_CENSUS").is_some_and(|v| v == "1"))
}

/// One loop holding node tests: its header, its blocks and what they hold.
#[derive(Debug, PartialEq, Eq)]
pub(super) struct TraceLoop {
    pub header: usize,
    pub blocks: usize,
    pub tests64: usize,
    pub tests32: usize,
    pub shared_ops: usize,
    pub samples: usize,
    /// Every memory load after the loop's last block.
    pub loads_after: usize,
    /// Of those, the ones whose address reads a value the loop wrote: what a lifted query must
    /// account for (the node, hit or stack records the walk leaves).
    pub loads_from_loop: usize,
}

fn successors(exit: &Exit) -> Vec<usize> {
    match *exit {
        Exit::Jump(b) => vec![b],
        Exit::Branch { taken, not_taken } => vec![taken, not_taken],
        _ => Vec::new(),
    }
}

/// The natural loops of `p` (blocks in program order; a back edge goes to a lower index): each
/// header with the set of its blocks, every block that reaches one of the header's latches
/// without passing the header (all its back edges together, a `continue` included).
fn natural_loops(p: &Program) -> Vec<(usize, Vec<usize>)> {
    let mut latches: std::collections::BTreeMap<usize, Vec<usize>> = std::collections::BTreeMap::new();
    for latch in 0..p.blocks.len() {
        for h in successors(&p.blocks[latch].exit) {
            if h <= latch {
                latches.entry(h).or_default().push(latch);
            }
        }
    }
    latches
        .into_iter()
        .map(|(header, latches)| {
            let mut inside = std::collections::BTreeSet::from([header]);
            let mut stack: Vec<usize> = latches.clone();
            while let Some(b) = stack.pop() {
                if inside.insert(b) {
                    stack.extend(p.blocks[b].preds.iter().copied());
                }
            }
            (header, inside.into_iter().collect())
        })
        .collect()
}

fn is_load(name: &str) -> bool {
    name.starts_with("global_load") || name.starts_with("buffer_load") || name.starts_with("s_load") || name.starts_with("s_buffer_load")
}

/// The loops of `p` that hold node tests (the innermost natural loop around each test).
pub(super) fn trace_loops(p: &Program) -> Vec<TraceLoop> {
    let is_test = |n: &str| n == "image_bvh64_intersect_ray" || n == "image_bvh_intersect_ray";
    let loops = natural_loops(p);
    let mut chosen: Vec<usize> = Vec::new();
    for b in 0..p.blocks.len() {
        if !p.blocks[b].insts.iter().any(|i| is_test(i.name())) {
            continue;
        }
        if let Some(k) = (0..loops.len()).filter(|&k| loops[k].1.binary_search(&b).is_ok()).min_by_key(|&k| loops[k].1.len())
            && !chosen.contains(&k)
        {
            chosen.push(k);
        }
    }
    chosen
        .into_iter()
        .map(|k| {
            let (header, body) = &loops[k];
            let insts = || body.iter().flat_map(|&b| p.blocks[b].insts.iter());
            let count = |f: &dyn Fn(&str) -> bool| insts().filter(|i| f(i.name())).count();
            // Values the loop defines: its instructions' writes and its blocks' phis.
            let mut written: std::collections::HashSet<_> = insts()
                .flat_map(|i| i.writes.iter().map(|w| w.1))
                .chain(body.iter().flat_map(|&b| p.blocks[b].phis.iter().map(|ph| ph.value)))
                .collect();
            let last = *body.last().expect("a loop has its header");
            // And what leaves it through phis after it (exits that join), followed until nothing
            // more joins.
            loop {
                let grown: Vec<_> = p.blocks[last + 1..]
                    .iter()
                    .flat_map(|b| b.phis.iter())
                    .filter(|ph| !written.contains(&ph.value) && ph.args.iter().any(|a| written.contains(a)))
                    .map(|ph| ph.value)
                    .collect();
                if grown.is_empty() {
                    break;
                }
                written.extend(grown);
            }
            let after: Vec<_> = p.blocks[last + 1..].iter().flat_map(|b| b.insts.iter()).filter(|i| is_load(i.name())).collect();
            TraceLoop {
                header: *header,
                blocks: body.len(),
                tests64: count(&|n| n == "image_bvh64_intersect_ray"),
                tests32: count(&|n| n == "image_bvh_intersect_ray"),
                shared_ops: count(&|n| n.starts_with("ds_")),
                samples: count(&|n| n.starts_with("image_sample") || n.starts_with("image_gather") || n.starts_with("image_load")),
                loads_after: after.len(),
                loads_from_loop: after.iter().filter(|i| i.reads.iter().any(|r| written.contains(&r.1))).count(),
            }
        })
        .collect()
}

/// The census line of a program with node tests, if the census is on and it has any.
pub(super) fn note(p: &Program, digest: &[u8; 16]) {
    if !on() {
        return;
    }
    let loops = trace_loops(p);
    let outside = p
        .blocks
        .iter()
        .flat_map(|b| b.insts.iter())
        .filter(|i| i.name().starts_with("image_bvh"))
        .count()
        .saturating_sub(loops.iter().map(|l| l.tests64 + l.tests32).sum());
    if loops.is_empty() && outside == 0 {
        return;
    }
    let id: String = digest.iter().map(|b| format!("{b:02x}")).collect();
    let described: Vec<String> = loops
        .iter()
        .map(|l| {
            let template = if l.tests64 > 0 && l.tests32 == 0 { "A?" } else if l.tests32 > 0 && l.tests64 == 0 { "B?" } else { "mixed" };
            let opaque = if l.samples == 0 { "opaque-only" } else { "samples inside (candidates?)" };
            format!(
                "loop at {} ({} blocks): tests {}x64 {}x32, shared ops {}, {opaque}, loads after {} ({} from the loop), template {template}",
                l.header, l.blocks, l.tests64, l.tests32, l.shared_ops, l.loads_after, l.loads_from_loop
            )
        })
        .collect();
    // (The translator has no logger of its own: stderr, as its other diagnostics; the run's log
    // takes it.)
    eprintln!("ray-tracing census: program {id}, outside loops {outside}: {}", described.join("; "));
}
