//! Which processors our own threads run on, where a processor has two kinds
//! of cores. `cpu_sets` and `keep_on_fast_cores` are fxceless/victory-fork's
//! (`framelog.rs`, commit 0b0074e0, GPL-3.0-or-later, as this).

/// The system's processor sets of group 0: each one's id, its efficiency
/// class (higher is faster), its core (the same for a core's logical
/// processors) and its logical processor.
fn cpu_sets() -> Vec<(u32, u8, u8, u8)> {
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
            sets.push((set.Id, set.EfficiencyClass, set.CoreIndex, set.LogicalProcessorIndex));
        }
        at += info.Size as usize;
    }
    sets
}

/// The sets of the fastest class, if there are slower ones too.
fn fast_of(sets: &[(u32, u8, u8, u8)]) -> Vec<u32> {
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
/// their work with, run at (`VICTORY_HELPER_PRIORITY=<n>`, a thread priority
/// from -2 to 2; not given: as made, normal, the submitting thread above
/// normal). A frame's timeline in the first gameplay area (run timeline,
/// 2026-11-26) had such threads woken and not running yet for 4-11 ms of its
/// chain: the listing threads up to 5.4 ms at a time, while the title's own
/// workers held every processor.
fn helper_priority() -> Option<i32> {
    static PRIORITY: std::sync::OnceLock<Option<i32>> = std::sync::OnceLock::new();
    *PRIORITY.get_or_init(|| {
        std::env::var("VICTORY_HELPER_PRIORITY").ok().and_then(|v| v.trim().parse::<i32>().ok()).map(|p| p.clamp(-2, 2))
    })
}

fn ask(what: &str, from: u32) {
    use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, SetThreadSelectedCpuSets};
    if let Some(priority) = helper_priority() {
        // SAFETY: this thread's own priority.
        let set = unsafe { SetThreadPriority(GetCurrentThread(), priority) } != 0;
        tracing::debug!(what, priority, set, "the thread's priority (VICTORY_HELPER_PRIORITY)");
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

/// Whether the threads the submitting thread waits for run at its priority
/// (`VICTORY_HELPER_PRIORITY`, on unless `0`; `VICTORY_AB` can flip it while
/// the title runs): above normal, ahead of the title's threads and of the
/// threads that translate lists. They are the threads that spread its work
/// (`shadow::wide`, the pools of `land`), the one that makes the heaps'
/// records and the one that passes over the heap's views beside the lists.
///
/// On a processor with six cores (i5-12400F, 12 threads) the title's threads
/// and eight translating lists kept every core busy, and the submitting
/// thread (above normal since `queue::behind`) stood waiting for helpers at
/// normal priority that were not running. Measured with `VICTORY_AB` in one
/// run (run10, Series S at 540p, medians of 5-second windows in the world,
/// off / on): 8.6 / 9.6 fps, refreshes 23.1 / 17.6 ms a frame, waiting for
/// the heaps' records 6.2 / 2.5 ms, the card idle behind the submitting
/// thread 24.7 / 13.2 ms. Lowering the translating threads below normal as
/// well made each list call about 5 % slower, with no clear gain of its own.
fn helpers_raised() -> bool {
    crate::toggled!("VICTORY_HELPER_PRIORITY")
}

/// A helper's priority ([`helpers_raised`]). [`Self::keep`] is called before
/// each piece of work; it asks the system only when the switch has changed.
pub(crate) struct Priority {
    applied: Option<bool>,
}

impl Priority {
    pub(crate) fn new() -> Self {
        let mut priority = Self { applied: None };
        priority.keep();
        priority
    }

    pub(crate) fn keep(&mut self) {
        use windows_sys::Win32::System::Threading::{
            GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL, THREAD_PRIORITY_NORMAL,
        };
        let on = helpers_raised();
        if self.applied == Some(on) {
            return;
        }
        let priority = if on { THREAD_PRIORITY_ABOVE_NORMAL } else { THREAD_PRIORITY_NORMAL };
        // SAFETY: our own thread.
        unsafe { SetThreadPriority(GetCurrentThread(), priority) };
        self.applied = Some(on);
    }
}

/// The sets of a core the title's threads stay off, and those of the rest:
/// the last core of the fastest class, if it is a whole core of two
/// logical processors or more and all of it lies above logical processor
/// 12. The title keeps its threads to 0-12 (of 49,526 events on its
/// threads 8 ran on 14-15, notes 2026-11-28-cpu); on a Ryzen 7 5800X that
/// leaves logical processors 14-15. With other than 16 logical processors
/// (the title was only seen on 16; on 24 or 32 the last core is on another
/// L3 than the title's), or one to a core, there is no such core: both
/// empty.
fn submit_core_of(sets: &[(u32, u8, u8, u8)]) -> (Vec<u32>, Vec<u32>) {
    if sets.len() != 16 {
        return (Vec::new(), Vec::new());
    }
    let best = sets.iter().map(|s| s.1).max().unwrap_or(0);
    let Some(last) = sets.iter().filter(|s| s.1 == best).map(|s| s.2).max() else {
        return (Vec::new(), Vec::new());
    };
    let (core, rest): (Vec<&(u32, u8, u8, u8)>, Vec<_>) = sets.iter().partition(|s| s.2 == last);
    if core.len() < 2 || core.iter().any(|s| s.3 <= 12) {
        return (Vec::new(), Vec::new());
    }
    (core.iter().map(|s| s.0).collect(), rest.iter().map(|s| s.0).collect())
}

/// Where the submitting thread and the process's other threads run
/// ([`submit_core_of`]; both change while the title runs with `VICTORY_AB`,
/// and switched off, each goes back to no selection):
/// - `VICTORY_SUBMIT_CORE=1`: the submitting thread selects only that
///   core's sets, a hard lock (CPU sets are hard on this Windows build,
///   tested 2026-11-29). The control arm.
/// - `VICTORY_SUBMIT_CORE_ALONE=1`: the process's default sets are the
///   rest, so every other thread of ours (and the driver's and
///   dstorage's) keeps off that core, and the submitting thread selects
///   every set: it can use the emptied core without being held there.
///   (With both, the first decides the submitting thread.)
///
/// [`Self::keep`] is called before each look at the line; it asks the
/// system only when a switch has changed. So both need the submitting
/// thread of ours (`VICTORY_ASYNC_SUBMIT=1`, or thin lists): without it
/// nothing changes, and with that switch flipped off by `VICTORY_AB`, a
/// flip of these waits until the line has work again.
///
/// Timeline2 (2026-11-28, 7 captures): victory-submit ran 63-99 % of its time
/// on logical processors 4-7, beside the title's thread 31708 (83 % there),
/// victory-relay and victory-heap-sync; the other half of its core was busy
/// with threads of ours at least 27 % of that time (the title's own code is
/// not seen there).
pub(crate) struct Placement {
    /// (`VICTORY_SUBMIT_CORE`, `VICTORY_SUBMIT_CORE_ALONE`) as last applied.
    applied: (bool, bool),
}

impl Placement {
    pub(crate) fn new() -> Self {
        Self { applied: (false, false) }
    }

    pub(crate) fn keep(&mut self) {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, GetCurrentThread, SetProcessDefaultCpuSets, SetThreadSelectedCpuSets,
        };
        let want = (crate::asked_for!("VICTORY_SUBMIT_CORE"), crate::asked_for!("VICTORY_SUBMIT_CORE_ALONE"));
        if self.applied == want {
            return;
        }
        let was = std::mem::replace(&mut self.applied, want);
        // (That core's sets, the rest, all of them.)
        static SETS: std::sync::OnceLock<Option<[Vec<u32>; 3]>> = std::sync::OnceLock::new();
        let Some([core, rest, all]) = SETS.get_or_init(|| {
            let (core, rest) = submit_core_of(&cpu_sets());
            if core.is_empty() {
                tracing::warn!(
                    "VICTORY_SUBMIT_CORE, VICTORY_SUBMIT_CORE_ALONE: no whole core above logical processor 12, which the \
                     title's threads stay off (16 logical processors, two to a core, needed): nothing changed"
                );
                return None;
            }
            let all = core.iter().chain(&rest).copied().collect();
            Some([core, rest, all])
        }) else {
            return;
        };
        let thread = |(own, alone): (bool, bool)| -> &[u32] {
            if own {
                core
            } else if alone {
                all
            } else {
                &[]
            }
        };
        let process = |(_, alone): (bool, bool)| -> &[u32] { if alone { rest } else { &[] } };
        // None: no selection.
        let ids = |ids: &[u32]| (if ids.is_empty() { std::ptr::null() } else { ids.as_ptr() }, ids.len() as u32);
        // The system's error of a call that failed, taken at once (None: it
        // worked, or was not needed).
        let error = |ok: i32| (ok == 0).then(std::io::Error::last_os_error);
        // The thread's own first: never held to the rest alone while it
        // switches on.
        let mut failed = (None, None);
        if thread(was) != thread(want) {
            let (at, n) = ids(thread(want));
            // SAFETY: our own thread; a list of the system's own set ids, or none.
            failed.0 = error(unsafe { SetThreadSelectedCpuSets(GetCurrentThread(), at, n) });
            if n == 0 {
                // As at its start, where there are two kinds of cores.
                keep_on_fast_cores("victory-submit");
            }
        }
        if process(was) != process(want) {
            let (at, n) = ids(process(want));
            // SAFETY: our own process; a list of the system's own set ids, or none.
            failed.1 = error(unsafe { SetProcessDefaultCpuSets(GetCurrentProcess(), at, n) });
        }
        tracing::info!(
            own = want.0,
            alone = want.1,
            thread_failed = ?failed.0,
            process_failed = ?failed.1,
            sets = ?core,
            "the submitting thread's core (VICTORY_SUBMIT_CORE, VICTORY_SUBMIT_CORE_ALONE)"
        );
    }
}

/// Whether the system's priority boosts are off for this process and for
/// the calling thread: the title imports SetProcessPriorityBoost, which goes
/// to Windows unseen (notes 2026-11-28-cpu, item 5). Logged once, by the
/// submitting thread at its start.
#[cfg(feature = "diagnostics")]
pub(crate) fn log_boosts() {
    use windows_sys::Win32::System::Threading::{
        GetCurrentProcess, GetCurrentThread, GetProcessPriorityBoost, GetThreadPriorityBoost,
    };
    let (mut process, mut thread) = (0, 0);
    // SAFETY: plain queries of our own process and thread.
    unsafe {
        GetProcessPriorityBoost(GetCurrentProcess(), &mut process);
        GetThreadPriorityBoost(GetCurrentThread(), &mut thread);
    }
    tracing::info!(process_off = process != 0, thread_off = thread != 0, "the system's priority boosts");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_fast_cores_are_those_of_the_best_class_if_there_is_a_worse_one() {
        assert_eq!(fast_of(&[(256, 1, 0, 0), (257, 1, 0, 1), (258, 0, 2, 2)]), [256, 257]);
        assert!(fast_of(&[(256, 0, 0, 0), (257, 0, 0, 1)]).is_empty());
        assert!(fast_of(&[]).is_empty());
        assert!(!cpu_sets().is_empty());
        std::thread::spawn(|| keep_on_fast_cores("test")).join().unwrap();
    }

    #[test]
    fn the_submitting_threads_core_is_the_last_one_if_the_title_stays_off_it() {
        // A Ryzen 7 5800X as Windows numbers it: a core's index is its first logical processor's.
        let sets: Vec<(u32, u8, u8, u8)> = (0..16u8).map(|lp| (256 + u32::from(lp), 0, lp & !1, lp)).collect();
        let (core, rest) = submit_core_of(&sets);
        assert_eq!(core, [270, 271]);
        assert_eq!(rest, (256..270).collect::<Vec<u32>>());
        // Twelve or fourteen logical processors: the last core reaches 12 or below.
        assert!(submit_core_of(&sets[..12]).0.is_empty());
        assert!(submit_core_of(&sets[..14]).0.is_empty());
        // Sixteen cores of one logical processor each: no whole core of two.
        let single: Vec<(u32, u8, u8, u8)> = (0..16u8).map(|lp| (256 + u32::from(lp), 0, lp, lp)).collect();
        assert!(submit_core_of(&single).0.is_empty());
        // Two kinds of cores (an i5-12600K: six fast ones of two, then four
        // slow ones): the last fast core is 10-11.
        let hybrid: Vec<(u32, u8, u8, u8)> =
            (0..16u8).map(|lp| (256 + u32::from(lp), u8::from(lp < 12), if lp < 12 { lp & !1 } else { lp }, lp)).collect();
        assert!(submit_core_of(&hybrid).0.is_empty());
        // A Ryzen 9 5900X: 24 logical processors, the last core on the other L3.
        let wide: Vec<(u32, u8, u8, u8)> = (0..24u8).map(|lp| (256 + u32::from(lp), 0, lp & !1, lp)).collect();
        assert!(submit_core_of(&wide).0.is_empty());
        assert!(submit_core_of(&[]).0.is_empty());
    }
}
