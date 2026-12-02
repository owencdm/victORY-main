//! Hand-back of the process's untouched memory to Windows (`VICTORY_TRIM=1`;
//! off unless asked for, like [`crate::residency`]).
//!
//! Ported from VIctory-Neo (`crates/victory-gpu/src/residency.rs`, its `trim`
//! module and `quiet`). Not measured on this fork or on an AMD card yet: the
//! numbers in VIctory-Neo's notes (a working set of 40 GB brought to 6 to
//! 16 GB, the frames as without) are an RTX 3090 Ti's with NVIDIA's driver.
//!
//! Most of what the process holds in memory it does not touch: the title's
//! heaps and pages as it left them, our own heaps, copies of windows of title
//! memory nothing reads again, files the display driver mapped and has read.
//! Windows takes such pages out of a working set itself when memory runs out,
//! but late, and from every program at once. So the layer does it for its own
//! process first: `EmptyWorkingSet` on a thread of its own. What is taken stays
//! valid (a page touched again comes back, without the disk while it is still
//! in memory), pages locked for the card are not taken, and nothing the title
//! or the layer reads changes. It frees RAM, not commit: a PC short of commit
//! still needs a larger page file.
//!
//! When, by the switches (all read once):
//! - `VICTORY_TRIM=1` turns it on; nothing is done without it.
//! - **The PC runs short**: free memory under `VICTORY_TRIM_MB` MB, or unless
//!   that is given under a tenth of the PC's memory, 3 GiB at least and 8 GiB
//!   at most (3.2 GiB on 32 GB).
//! - **For its size**: the process holds more than `VICTORY_TRIM_SET_MB` MB
//!   (a number, `auto` or, unset, `auto`: two fifths of the PC's memory, 6 GiB
//!   at least and 20 at most; 12.8 GiB on 32 GB), whatever the PC has free.
//!   `0` turns this part off.
//! - Not sooner than half a minute after the last one, two minutes when the
//!   last gave back less than 512 MB (the memory is held by others, or in
//!   use); for its size alone never sooner than two minutes.
//! - **Not while the display driver makes pipelines.** With NVIDIA's driver
//!   an emptied working set was followed by a stall of the driver's own lock
//!   while it read its mapped shader cache back in (VIctory-Neo, three runs of
//!   thirty). Whether an AMD driver does the like is not known, so the same
//!   rule stands: for its size only when no host pipeline has been made or
//!   loaded for a minute and none waits; when the PC is short, after ten
//!   seconds of that, or at once below a third of the line.
//!
//! The look is made by the submissions' once-a-second sweep ([`tick`]) and,
//! where the title goes a long while without a submission (a world loading),
//! by a thread of its own once a second whenever the sweep has not for two.
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

const MIB: u64 = 1 << 20;
const GIB: u64 = 1 << 30;

/// A hand-back is running on its thread.
static BUSY: AtomicBool = AtomicBool::new(false);
/// When the last one ended (`crate::host::coarse_ms`; 0: none yet), and what
/// it gave back, bytes.
static LAST: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
/// When [`tick`] last looked (`crate::host::coarse_ms`; 0: not yet).
static LOOKED: AtomicU64 = AtomicU64::new(0);

/// The line in bytes under which memory is short on a PC of `total` bytes:
/// `mb` MB if given, else a tenth of the PC's memory within 3 and 8 GiB.
pub(crate) fn short_line(total: u64, mb: Option<u64>) -> u64 {
    mb.map_or((total / 10).clamp(3 * GIB, 8 * GIB), |mb| mb * MIB)
}

/// The size in bytes over which the process's memory is handed back whatever
/// the PC has free: a number of MB, or `auto` (two fifths of the PC's memory,
/// 6 GiB at least and 20 at most). `None`: not for its size (unset, empty, `0`
/// or not a number).
pub(crate) fn size_line(total: u64, spec: Option<&str>) -> Option<u64> {
    match spec.map(str::trim) {
        None | Some("") | Some("0") => None,
        Some("auto") => Some((total / 5 * 2).clamp(6 * GIB, 20 * GIB)),
        Some(v) => v.parse::<u64>().ok().filter(|mb| *mb > 0).map(|mb| mb * MIB),
    }
}

/// The two lines of a PC of `total` bytes: free memory under which, and the
/// process's size over which. `(None, None)` unless `on`. A size not given is
/// `auto`.
pub(crate) fn lines(total: u64, on: bool, mb: Option<u64>, set: Option<&str>) -> (Option<u64>, Option<u64>) {
    if !on {
        return (None, None);
    }
    let size = match set {
        Some(spec) => size_line(total, Some(spec)),
        None => size_line(total, Some("auto")),
    };
    (Some(short_line(total, mb)), size)
}

/// How long after a hand-back that gave back `gave` bytes the next may come, ms.
pub(crate) fn rest(gave: u64) -> u64 {
    if gave < 512 * MIB { 120_000 } else { 30_000 }
}

/// The switches, read once: on, `VICTORY_TRIM_MB`, `VICTORY_TRIM_SET_MB`.
fn switches() -> &'static (bool, Option<u64>, Option<String>) {
    static SWITCHES: OnceLock<(bool, Option<u64>, Option<String>)> = OnceLock::new();
    SWITCHES.get_or_init(|| {
        (
            std::env::var_os("VICTORY_TRIM").is_some_and(|v| v == "1"),
            std::env::var("VICTORY_TRIM_MB").ok().and_then(|v| v.trim().parse::<u64>().ok()),
            std::env::var("VICTORY_TRIM_SET_MB").ok(),
        )
    })
}

/// The two lines here, as the switches give them (said once in the log).
fn asked(total: u64) -> (Option<u64>, Option<u64>) {
    static SAID: AtomicBool = AtomicBool::new(false);
    let (on, mb, set) = switches();
    let lines = lines(total, *on, *mb, set.as_deref());
    if *on && total != 0 && !SAID.swap(true, Ordering::Relaxed) {
        tracing::info!(
            target: "victory_gpu::memory",
            "handing the process's untouched memory back to Windows is on (VICTORY_TRIM=1; the PC has {} MB installed): below {} MB free{}",
            total / MIB,
            lines.0.map_or(0, |l| l / MIB),
            lines.1.map_or(String::new(), |l| format!(", and above {} MB held", l / MIB)),
        );
    }
    lines
}

/// Free and installed physical memory of the PC, bytes. `None` if the query fails.
fn memory() -> Option<(u64, u64)> {
    use windows_sys::Win32::System::SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX};
    // SAFETY: plain data the call fills in.
    let mut m: MEMORYSTATUSEX = unsafe { std::mem::zeroed() };
    m.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
    // SAFETY: a sized structure.
    (unsafe { GlobalMemoryStatusEx(&mut m) } != 0).then_some((m.ullAvailPhys, m.ullTotalPhys))
}

/// What this process holds in the PC's memory, bytes.
fn working_set() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS};
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32,
        ..Default::default()
    };
    // SAFETY: our own process and a sized structure.
    unsafe { K32GetProcessMemoryInfo(GetCurrentProcess(), &mut c, c.cb) };
    c.WorkingSetSize as u64
}

/// How long the display driver has been left alone, ms: since a host pipeline
/// was last made or loaded, 0 while one waits to be made. Asked once a second
/// (by [`look`]), which is how fine it is.
fn quiet() -> u64 {
    static SEEN: [AtomicU64; 2] = [const { AtomicU64::new(0) }; 2];
    let now = crate::host::coarse_ms().max(1);
    let made = crate::pipeline::made_so_far();
    if crate::pipeline::making() > 0 || SEEN[0].swap(made, Ordering::Relaxed) != made || SEEN[1].load(Ordering::Relaxed) == 0 {
        SEEN[1].store(now, Ordering::Relaxed);
        return 0;
    }
    now.saturating_sub(SEEN[1].load(Ordering::Relaxed))
}

/// One look at the PC's memory, with its free and whole size: decides whether
/// to hand back, and does it on a thread of its own.
fn look(physical: u64, total: u64) {
    let (line, set) = asked(total);
    if line.is_none() && set.is_none() {
        return;
    }
    let quiet = quiet();
    let short = line.filter(|line| physical < *line && (quiet >= 10_000 || physical < *line / 3));
    // (The process's size is asked for only where the PC is not short already.)
    let large = if short.is_none() && quiet >= 60_000 { set.filter(|set| working_set() >= *set) } else { None };
    if short.is_none() && large.is_none() {
        return;
    }
    let now = crate::host::coarse_ms();
    let last = LAST[0].load(Ordering::Relaxed);
    let wait = rest(LAST[1].load(Ordering::Relaxed)).max(if short.is_some() { 0 } else { 120_000 });
    if last != 0 && now.saturating_sub(last) < wait {
        return;
    }
    if BUSY.swap(true, Ordering::Relaxed) {
        return;
    }
    let spawned = std::thread::Builder::new().name("victory-trim".into()).spawn(move || {
        use windows_sys::Win32::System::ProcessStatus::K32EmptyWorkingSet;
        use windows_sys::Win32::System::Threading::GetCurrentProcess;
        let (before, began) = (working_set(), std::time::Instant::now());
        // SAFETY: our own process; the call takes pages out of its working set
        // and changes nothing they hold.
        let ok = unsafe { K32EmptyWorkingSet(GetCurrentProcess()) } != 0;
        let took = began.elapsed().as_millis();
        let free = crate::host::available_physical_ram().unwrap_or(physical);
        let gave = free.saturating_sub(physical);
        let why = match (short, large) {
            (Some(line), _) => format!("the PC ran short of memory ({} MB free, under the line of {} MB)", physical / MIB, line / MIB),
            (None, Some(line)) => format!("the process held {} MB, over the line of {} MB", before / MIB, line / MIB),
            (None, None) => String::new(),
        };
        tracing::warn!(
            target: "victory_gpu::memory",
            "{why}: the process's memory it does not touch was handed back in {took} ms (VICTORY_TRIM unset: not done): {} -> {} MB in the working set, {} MB free now{}",
            before / MIB,
            working_set() / MIB,
            free / MIB,
            if ok { "" } else { "; Windows refused" },
        );
        LAST[1].store(gave, Ordering::Relaxed);
        LAST[0].store(crate::host::coarse_ms().max(1), Ordering::Relaxed);
        BUSY.store(false, Ordering::Relaxed);
    });
    if spawned.is_err() {
        BUSY.store(false, Ordering::Relaxed);
    }
}

/// The look while nothing is submitted: where the world loads the title can
/// go a long while without a submission, and the PC's free memory can fall by
/// gigabytes meanwhile with nothing handed back, because nothing looked. A
/// thread of its own looks once a second whenever [`tick`] has not for two.
fn watch_while_idle() {
    static STARTED: std::sync::Once = std::sync::Once::new();
    STARTED.call_once(|| {
        let spawned = std::thread::Builder::new().name("victory-memory-watch".into()).spawn(|| {
            loop {
                std::thread::sleep(std::time::Duration::from_secs(1));
                if crate::host::coarse_ms().saturating_sub(LOOKED.load(Ordering::Relaxed)) < 2_000 {
                    continue;
                }
                if let Some((physical, total)) = memory() {
                    look(physical, total);
                }
            }
        });
        if let Err(error) = spawned {
            tracing::warn!(target: "victory_gpu::memory", %error, "no thread to look at the PC's memory while nothing is submitted");
        }
    });
}

/// Called by the once-per-second submission sweep (`host::sweep`). Nothing
/// without `VICTORY_TRIM=1`.
pub(crate) fn tick() {
    if !switches().0 {
        return;
    }
    LOOKED.store(crate::host::coarse_ms().max(1), Ordering::Relaxed);
    watch_while_idle();
    if let Some((physical, total)) = memory() {
        look(physical, total);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_is_short_below_a_tenth_of_the_pc_within_three_and_eight_gib() {
        assert_eq!(short_line(64 * GIB, None), 64 * GIB / 10);
        assert_eq!(short_line(32 * GIB, None), 32 * GIB / 10);
        assert_eq!(short_line(16 * GIB, None), 3 * GIB);
        assert_eq!(short_line(128 * GIB, None), 8 * GIB);
        assert_eq!(short_line(64 * GIB, Some(12_000)), 12_000 * MIB);
    }

    #[test]
    fn the_size_line_is_a_number_of_mb_or_auto() {
        assert_eq!(size_line(64 * GIB, None), None);
        assert_eq!(size_line(64 * GIB, Some("")), None);
        assert_eq!(size_line(64 * GIB, Some("0")), None);
        assert_eq!(size_line(64 * GIB, Some("nonsense")), None);
        assert_eq!(size_line(64 * GIB, Some("auto")), Some(20 * GIB));
        assert_eq!(size_line(32 * GIB, Some("auto")), Some(32 * GIB / 5 * 2));
        assert_eq!(size_line(8 * GIB, Some("auto")), Some(6 * GIB));
        assert_eq!(size_line(64 * GIB, Some(" 24000 ")), Some(24_000 * MIB));
    }

    #[test]
    fn nothing_is_handed_back_unless_asked_for() {
        assert_eq!(lines(32 * GIB, false, None, None), (None, None));
        assert_eq!(lines(32 * GIB, false, Some(20_000), Some("auto")), (None, None));
        assert_eq!(lines(32 * GIB, true, None, None), (Some(32 * GIB / 10), Some(32 * GIB / 5 * 2)));
        // `0` turns the size part off and leaves the short-of-memory part.
        assert_eq!(lines(32 * GIB, true, None, Some("0")), (Some(32 * GIB / 10), None));
        assert_eq!(lines(32 * GIB, true, Some(6_000), Some("10000")), (Some(6_000 * MIB), Some(10_000 * MIB)));
    }

    #[test]
    fn a_hand_back_that_gave_little_is_not_repeated_for_two_minutes() {
        assert_eq!(rest(100 * MIB), 120_000);
        assert_eq!(rest(4 * GIB), 30_000);
    }
}
