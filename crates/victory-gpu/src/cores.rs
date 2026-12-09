//! Which processors our own threads run on, where a processor has two kinds
//! of cores. `cpu_sets` and `keep_on_fast_cores` are fxceless/victory-fork's
//! (`framelog.rs`, commit 0b0074e0, GPL-3.0-or-later, as this).

/// Installed physical RAM in GiB (rounded down), or `None` if unavailable.
/// Used to cap the pipeline compiler worker count so concurrent driver
/// compiles (~0.5 GB working set each) do not exhaust memory on 16-32 GiB PCs.
pub(crate) fn total_ram_gib() -> Option<u64> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: `dwLength` is initialized to the struct's exact size.
    let mut mem: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    mem.dwLength = size_of::<MEMORYSTATUSEX>() as u32;
    if unsafe { GlobalMemoryStatusEx(&mut mem) } != 0 && mem.ullTotalPhys > 0 {
        Some(mem.ullTotalPhys >> 30)
    } else {
        None
    }
}

/// The system's processor sets of group 0: each one's id and its efficiency
/// class (higher is faster).
fn cpu_sets() -> Vec<(u32, u8)> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    let ok = unsafe { GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, GetCurrentProcess(), 0) };
    let mut sets = Vec::new();
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_CPU_SET_INFORMATION>()) };
        if info.Size == 0 {
            break;
        }
        // SAFETY: the record's type is CpuSet (the only one there is).
        let set = unsafe { &info.Anonymous.CpuSet };
        if set.Group == 0 {
            sets.push((set.Id, set.EfficiencyClass));
        }
        at += info.Size as usize;
    }
    sets
}

/// The sets of the fastest class, if there are slower ones too.
fn fast_of(sets: &[(u32, u8)]) -> Vec<u32> {
    let best = sets.iter().map(|c| c.1).max().unwrap_or(0);
    let fast: Vec<u32> = sets.iter().filter(|c| c.1 == best).map(|c| c.0).collect();
    if fast.len() == sets.len() { Vec::new() } else { fast }
}

/// `VICTORY_FAST_CORES`: 0: no thread asks; 1: the threads a frame waits for
/// one by one; 2 (the default): the threads they share their work with too;
/// 3: those that work beside the rest as well (lists translated, descriptors
/// made): more threads by then than the fast cores run at a time, while the
/// slow ones stood idle.
fn stage() -> u32 {
    static STAGE: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    *STAGE.get_or_init(|| std::env::var("VICTORY_FAST_CORES").ok().and_then(|v| v.trim().parse().ok()).unwrap_or(2))
}

/// Asks the system to run the calling thread, which a frame waits for, on
/// the fast cores only, where the processor has two kinds. That fork's submit
/// thread was found on a slow one in 1,529 looks of 24,021. (A selection of
/// processors is a preference the scheduler keeps unless nothing of it is
/// free.) The title's threads are not asked for.
pub(crate) fn keep_on_fast_cores(what: &str) {
    ask(what, 1);
}

/// [`keep_on_fast_cores`] for one of the threads a submission's preparing or
/// a landing shares its work with.
pub(crate) fn keep_helper_on_fast_cores(what: &str) {
    ask(what, 2);
}

/// [`keep_on_fast_cores`] for one of many threads whose work is ahead of what
/// a frame waits for.
pub(crate) fn keep_many_on_fast_cores(what: &str) {
    ask(what, 3);
}

/// The priority our own threads that a frame waits for, and those they share
/// their work with, run at (`VICTORY_HELPER_PRIORITY=<n>`, from -2 to 2;
/// unset: normal). Prevents title streaming workers from starving frame-critical
/// helper threads.
fn helper_priority() -> Option<i32> {
    static PRIORITY: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();
    *PRIORITY.get_or_init(|| {
        std::env::var("VICTORY_HELPER_PRIORITY")
            .ok()
            .and_then(|v| v.trim().parse::<i32>().ok())
            .map(|p| p.clamp(-2, 2))
    })
}

/// Dedicated physical core selection for `victory-submit` (`VICTORY_SUBMIT_CORE=1`).
/// Avoids cross-CCD L3 cache thrashing on dual-CCD Ryzen CPUs (such as Ryzen 9 9950X/9950X3D)
/// and avoids core 0 interrupts by picking the last physical core of the first cache group.
fn submit_core_id() -> Option<u32> {
    static ID: std::sync::OnceLock<Option<u32>> = std::sync::OnceLock::new();
    *ID.get_or_init(|| {
        if !crate::switch::on("VICTORY_SUBMIT_CORE") {
            return None;
        }
        use windows_sys::Win32::System::SystemInformation::{
            GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION,
        };
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let mut bytes = 0u32;
        // SAFETY: size query followed by fill into aligned buffer.
        unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0) };
        let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
        let ok = unsafe {
            GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, GetCurrentProcess(), 0)
        };
        if ok == 0 {
            return None;
        }
        // Collect (id, efficiency_class, core_index, llc_index).
        let mut entries: Vec<(u32, u8, u8, u8)> = Vec::new();
        let mut at = 0usize;
        while at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
            // SAFETY: record within buffer bounds.
            let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_CPU_SET_INFORMATION>()) };
            if info.Size == 0 {
                break;
            }
            // SAFETY: CpuSet union member.
            let set = unsafe { &info.Anonymous.CpuSet };
            if set.Group == 0 {
                entries.push((set.Id, set.EfficiencyClass, set.CoreIndex, set.LastLevelCacheIndex));
            }
            at += info.Size as usize;
        }
        let best_eff = entries.iter().map(|e| e.1).max()?;
        let fast: Vec<(u32, u8, u8)> = entries
            .into_iter()
            .filter(|e| e.1 == best_eff)
            .map(|e| (e.0, e.2, e.3))
            .collect();
        // Keep only the first LLC / CCD (e.g. CCD0 on Ryzen 9950X) and pick its
        // last distinct physical core (its primary SMT thread), skipping core 0.
        let first_llc = fast.first()?.2;
        let mut primary_cores: Vec<u32> = Vec::new();
        let mut seen_core: Vec<u8> = Vec::new();
        for (id, core, llc) in fast {
            if llc == first_llc && !seen_core.contains(&core) {
                seen_core.push(core);
                primary_cores.push(id);
            }
        }
        primary_cores.last().copied()
    })
}

/// Optional explicit priority for `victory-submit` (`VICTORY_SUBMIT_PRIORITY`, -2..=2).
fn submit_priority() -> Option<i32> {
    static PRIORITY: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();
    *PRIORITY.get_or_init(|| {
        std::env::var("VICTORY_SUBMIT_PRIORITY")
            .ok()
            .and_then(|v| v.trim().parse::<i32>().ok())
            .map(|p| p.clamp(-2, 2))
    })
}

fn ask(what: &str, from: u32) {
    use windows_sys::Win32::System::Threading::{
        GetCurrentThread, SetThreadPriority, SetThreadSelectedCpuSets,
    };
    let prio = if what == "victory-submit" {
        submit_priority().or_else(helper_priority)
    } else {
        helper_priority()
    };
    if let Some(priority) = prio {
        // SAFETY: this thread's own priority.
        let set = unsafe { SetThreadPriority(GetCurrentThread(), priority) } != 0;
        tracing::info!(what, priority, set, "thread priority configured");
    }
    if what == "victory-submit"
        && let Some(core_id) = submit_core_id()
    {
        // SAFETY: our own thread and a valid system CPU set id from GetSystemCpuSetInformation.
        let ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), &core_id, 1) };
        if ok != 0 {
            tracing::info!(what, cpu_set = core_id, "submitting thread pinned to dedicated CCD0 physical core (VICTORY_SUBMIT_CORE=1)");
            return;
        }
    }
    if let Some(own) = own_cpus() {
        // SAFETY: our own thread and a list of the system's own set ids.
        let ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), own.as_ptr(), own.len() as u32) };
        if ok == 0 {
            tracing::warn!(what, error = %std::io::Error::last_os_error(), "the thread could not be kept on VICTORY_OWN_CPUS");
        }
        return;
    }
    if stage() < from {
        return;
    }
    static FAST: std::sync::OnceLock<(Vec<u32>, usize)> = std::sync::OnceLock::new();
    let (fast, of) = FAST.get_or_init(|| {
        let sets = cpu_sets();
        (fast_of(&sets), sets.len())
    });
    // All alike (or nothing known): nothing to ask for.
    if fast.is_empty() {
        return;
    }
    // SAFETY: our own thread and a list of the system's own set ids.
    let ok = unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), fast.as_ptr(), fast.len() as u32) };
    if ok == 0 {
        tracing::warn!(what, error = %std::io::Error::last_os_error(), "the thread could not be kept on the fast cores");
    } else {
        tracing::info!(what, fast = fast.len(), of, "the thread is kept on the fast cores (VICTORY_FAST_CORES=0: not)");
    }
}

/// The processors our own threads keep to (`VICTORY_OWN_CPUS=<first>-<last>`
/// by logical processor number, or `auto`: every processor whose last-level
/// cache is not processor 0's, the other die of a two-die Ryzen); `None`: not
/// asked (the default), or not understood. From KyleS98/VIctory-Neo
/// (`cores.rs`): the title keeps its own threads on the first die of a
/// Ryzen 9 9950X3D (the one with the stacked cache), and ours ran on both
/// dies, beside the title's busiest threads; kept on the other die, they
/// leave the title's die to it. Both dies are of one efficiency class, so
/// `VICTORY_FAST_CORES` asks nothing there. Once chosen, the set is also the
/// process's default, for our threads that never ask; the title's threads
/// have affinities of their own, which a process default does not change.
fn own_cpus() -> Option<&'static Vec<u32>> {
    static OWN: std::sync::OnceLock<Option<Vec<u32>>> = std::sync::OnceLock::new();
    OWN.get_or_init(|| {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, SetProcessDefaultCpuSets};
        let asked = std::env::var("VICTORY_OWN_CPUS").ok()?;
        let asked = asked.trim();
        let all = cpu_logical();
        let chosen = chosen_of(asked, &all)?;
        if chosen.is_empty() || chosen.len() >= all.len() {
            tracing::warn!(asked, of = all.len(), "VICTORY_OWN_CPUS: no processors of that name, or all of them: left as it is");
            return None;
        }
        // SAFETY: our own process and a list of the system's own set ids.
        let ok = unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), chosen.as_ptr(), chosen.len() as u32) };
        tracing::info!(asked, processors = chosen.len(), of = all.len(), default = ok != 0, "our own threads are kept on these processors (VICTORY_OWN_CPUS)");
        Some(chosen)
    })
    .as_ref()
}

/// The set ids `VICTORY_OWN_CPUS` names among `all` (id, logical processor,
/// last-level cache).
fn chosen_of(asked: &str, all: &[(u32, u8, u8)]) -> Option<Vec<u32>> {
    if asked.eq_ignore_ascii_case("auto") {
        let first = all.iter().find(|c| c.1 == 0)?.2;
        return Some(all.iter().filter(|c| c.2 != first).map(|c| c.0).collect());
    }
    let (from, to) = asked.split_once('-')?;
    let (from, to) = (from.trim().parse::<u8>().ok()?, to.trim().parse::<u8>().ok()?);
    Some(all.iter().filter(|c| (from..=to).contains(&c.1)).map(|c| c.0).collect())
}

/// The system's processor sets of group 0: (id, logical processor, last-level cache).
fn cpu_logical() -> Vec<(u32, u8, u8)> {
    use windows_sys::Win32::System::SystemInformation::{GetSystemCpuSetInformation, SYSTEM_CPU_SET_INFORMATION};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut bytes = 0u32;
    // SAFETY: a size query, then the call into a buffer of that size.
    unsafe { GetSystemCpuSetInformation(std::ptr::null_mut(), 0, &mut bytes, GetCurrentProcess(), 0) };
    let mut buffer = vec![0u64; (bytes as usize).div_ceil(8).max(1)];
    // SAFETY: as above; the buffer holds `bytes` bytes, aligned for the records.
    let ok = unsafe { GetSystemCpuSetInformation(buffer.as_mut_ptr().cast(), bytes, &mut bytes, GetCurrentProcess(), 0) };
    let mut sets = Vec::new();
    let mut at = 0usize;
    while ok != 0 && at + size_of::<SYSTEM_CPU_SET_INFORMATION>() <= bytes as usize {
        // SAFETY: a record inside the buffer; each says its own size.
        let info = unsafe { &*(buffer.as_ptr().cast::<u8>().add(at).cast::<SYSTEM_CPU_SET_INFORMATION>()) };
        if info.Size == 0 {
            break;
        }
        // SAFETY: the record's type is CpuSet (the only one there is).
        let set = unsafe { &info.Anonymous.CpuSet };
        if set.Group == 0 {
            sets.push((set.Id, set.LogicalProcessorIndex, set.LastLevelCacheIndex));
        }
        at += info.Size as usize;
    }
    sets
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn own_cpus_auto_is_the_other_cache_and_a_range_is_by_number() {
        let all = [(256, 0, 0), (257, 1, 0), (258, 2, 2), (259, 3, 2)];
        assert_eq!(chosen_of("auto", &all).unwrap(), [258, 259]);
        assert_eq!(chosen_of("1-2", &all).unwrap(), [257, 258]);
        assert!(chosen_of("x", &all).is_none());
    }

    #[test]
    fn the_fast_cores_are_those_of_the_best_class_if_there_is_a_worse_one() {
        assert_eq!(fast_of(&[(256, 1), (257, 1), (258, 0)]), [256, 257]);
        assert!(fast_of(&[(256, 0), (257, 0)]).is_empty());
        assert!(fast_of(&[]).is_empty());
        assert!(!cpu_sets().is_empty());
        std::thread::spawn(|| keep_on_fast_cores("test")).join().unwrap();
    }
}
