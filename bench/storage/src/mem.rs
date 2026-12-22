//! Peak resident memory of this process.

/// Peak working set (Windows) or peak RSS (`VmHWM`, Linux) in bytes; 0 when unknown.
#[cfg(windows)]
#[allow(
    unsafe_code,
    reason = "one Win32 call with a stack struct, no other way to read the peak"
)]
pub fn peak_rss() -> u64 {
    use windows_sys::Win32::System::ProcessStatus::{
        GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS,
    };
    use windows_sys::Win32::System::Threading::GetCurrentProcess;
    let mut c = PROCESS_MEMORY_COUNTERS {
        cb: 0,
        PageFaultCount: 0,
        PeakWorkingSetSize: 0,
        WorkingSetSize: 0,
        QuotaPeakPagedPoolUsage: 0,
        QuotaPagedPoolUsage: 0,
        QuotaPeakNonPagedPoolUsage: 0,
        QuotaNonPagedPoolUsage: 0,
        PagefileUsage: 0,
        PeakPagefileUsage: 0,
    };
    let size = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
    c.cb = size;
    // SAFETY: `c` is a valid, writable PROCESS_MEMORY_COUNTERS of `size` bytes, and the
    // pseudo handle from GetCurrentProcess needs no closing.
    let ok = unsafe { GetProcessMemoryInfo(GetCurrentProcess(), &raw mut c, size) };
    if ok == 0 {
        0
    } else {
        c.PeakWorkingSetSize as u64
    }
}

/// Peak working set (Windows) or peak RSS (`VmHWM`, Linux) in bytes; 0 when unknown.
#[cfg(not(windows))]
pub fn peak_rss() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|s| {
            s.lines()
                .find(|l| l.starts_with("VmHWM:"))
                .and_then(|l| l.split_whitespace().nth(1)?.parse::<u64>().ok())
        })
        .map_or(0, |kb| kb * 1024)
}
