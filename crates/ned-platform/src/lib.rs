// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 Vostranox

//! A foundation crate and the only editor crate with `cfg(target_os)`.

#[cfg(feature = "test-hooks")]
pub mod audit;
#[cfg(feature = "sys")]
pub mod autostart;
#[cfg(feature = "sys")]
pub mod cli_link;
#[cfg(windows)]
mod desktop_windows;
#[cfg(feature = "sys")]
pub mod dirs;
#[cfg(feature = "sys")]
pub mod env;
pub mod file_uri;
#[cfg(feature = "gui")]
pub mod fonts;
#[cfg(feature = "sys")]
pub mod fs;
pub mod gpu;
#[cfg(feature = "gui")]
pub mod gui;
pub mod icon;
#[cfg(feature = "sys")]
pub mod ipc;
pub mod machine_load;
#[cfg(feature = "sys")]
pub mod mem;
#[cfg(feature = "sys")]
pub mod notify;
pub mod open_with;
pub mod path;
pub mod perf_counter;
#[cfg(feature = "sys")]
pub mod proc;
mod product;
#[cfg(feature = "sys")]
pub mod pty;
pub mod quick;
#[cfg(feature = "sys")]
pub mod register;
#[cfg(feature = "sys")]
pub mod remote;
#[doc(hidden)]
pub mod test_tools;
pub mod text;
#[cfg(feature = "sys")]
pub mod thread_prio;
#[cfg(feature = "sys")]
pub mod thread_signal;
pub mod time;
pub mod toolchain;
#[cfg(feature = "sys")]
pub mod trash;
#[cfg(feature = "sys")]
pub mod users;
#[cfg(feature = "sys")]
pub mod watch;

pub use product::PRODUCT_NAME;

use std::io;
use std::sync::OnceLock;
use std::time::Duration;

pub const VERSION_LINE: &str = concat!("ned ", env!("CARGO_PKG_VERSION"));

/// Claude in WSL uses the IDE lockfile's `runningInWindows` flag to connect via the gateway.
pub const RUNNING_ON_WINDOWS: bool = cfg!(windows);

pub const RUNNING_ON_MACOS: bool = cfg!(target_os = "macos");

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ImeCommitPolicy {
    /// Windows can finish a preedit while the editor disables the IME.
    #[cfg_attr(windows, default)]
    CheckDestination,
    /// Keep delivering commits, including Wayland's pending text for a focused surface.
    #[cfg_attr(not(windows), default)]
    Deliver,
}

/// Windows session 0 includes services and SSH commands and has no desktop for presentation.
#[cfg(windows)]
#[allow(unsafe_code, reason = "ProcessIdToSessionId")]
pub fn on_a_desktop() -> bool {
    use windows_sys::Win32::System::RemoteDesktop::ProcessIdToSessionId;

    let mut session = 0_u32;
    // SAFETY: `session` is valid for writes; the call takes a plain process id.
    let known = unsafe { ProcessIdToSessionId(std::process::id(), &raw mut session) } != 0;
    known && session != 0
}

#[cfg(not(windows))]
pub fn on_a_desktop() -> bool {
    true
}

/// An absolute `WAYLAND_DISPLAY` and `WAYLAND_SOCKET` work even with a private `XDG_RUNTIME_DIR`,
/// and an X11 fallback reaches the user's Xwayland.
/// Isolated runs also clear `INVOCATION_ID` to avoid starting the clipboard keeper through
/// `systemd-run --user`, which cannot reach the manager via the private runtime directory.
pub const DESKTOP_SESSION_VARS: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "WAYLAND_SOCKET",
    "SWAYSOCK",
    "I3SOCK",
    "HYPRLAND_INSTANCE_SIGNATURE",
    "AT_SPI_BUS_ADDRESS",
    "INVOCATION_ID",
];

/// The stall oracle excludes time when other processes have the CPU.
#[cfg(unix)]
pub fn thread_cpu_time() -> Option<Duration> {
    clock_time(libc::CLOCK_THREAD_CPUTIME_ID)
}

/// Use the same clock as Wayland presentation timestamps for direct comparison.
#[cfg(unix)]
pub fn monotonic_time() -> Option<Duration> {
    clock_time(libc::CLOCK_MONOTONIC)
}

#[cfg(unix)]
#[allow(unsafe_code, reason = "clock_gettime of a system clock")]
fn clock_time(id: libc::clockid_t) -> Option<Duration> {
    let mut now = std::mem::MaybeUninit::<libc::timespec>::uninit();
    // SAFETY: `now` is valid for writes of a `timespec`; the call fills it whole when it returns 0, the
    // only case in which it is read.
    let now = unsafe {
        if libc::clock_gettime(id, now.as_mut_ptr()) != 0 {
            return None;
        }
        now.assume_init()
    };
    Some(Duration::new(
        u64::try_from(now.tv_sec).ok()?,
        u32::try_from(now.tv_nsec).ok()?,
    ))
}

/// `GetThreadTimes` advances in 15.6 ms ticks, too coarse for a 16 ms batch limit.
/// Use thread cycles only with an invariant TSC.
#[cfg(all(windows, target_arch = "x86_64"))]
#[allow(unsafe_code, reason = "QueryThreadCycleTime of the calling thread")]
pub fn thread_cpu_time() -> Option<Duration> {
    use windows_sys::Win32::System::Threading::GetCurrentThread;
    use windows_sys::Win32::System::WindowsProgramming::QueryThreadCycleTime;
    let hz = tsc_hz()?;
    let mut cycles = 0_u64;
    // SAFETY: the pseudo handle of the calling thread is always valid; `cycles` is a valid u64 the call
    // fills when it returns non-zero, the only case in which it is read.
    if unsafe { QueryThreadCycleTime(GetCurrentThread(), &raw mut cycles) } == 0 {
        return None;
    }
    let nanos = u128::from(cycles) * 1_000_000_000 / u128::from(hz);
    Some(Duration::from_nanos(u64::try_from(nanos).ok()?))
}

/// CPUID 8000_0007h, EDX bit 8 indicates an invariant TSC.
#[cfg(all(windows, target_arch = "x86_64"))]
#[allow(unsafe_code, reason = "RDTSC, which every x86-64 CPU has")]
fn tsc_hz() -> Option<u64> {
    use std::arch::x86_64::{__cpuid, _rdtsc};
    use std::time::Instant;
    static HZ: OnceLock<Option<u64>> = OnceLock::new();
    *HZ.get_or_init(|| {
        let invariant = __cpuid(0x8000_0000).eax >= 0x8000_0007 && __cpuid(0x8000_0007).edx & (1 << 8) != 0;
        if !invariant {
            return None;
        }
        // The pair read closest together of a few, so a switch between the two reads does not count.
        let pair = || {
            (0..3)
                .map(|_| {
                    // SAFETY: RDTSC exists on every x86-64 CPU and reads no memory.
                    let t0 = unsafe { _rdtsc() };
                    let at = Instant::now();
                    // SAFETY: as above.
                    let t1 = unsafe { _rdtsc() };
                    (t1.wrapping_sub(t0), t0 / 2 + t1 / 2, at)
                })
                .min_by_key(|&(spread, ..)| spread)
                .map(|(_, tsc, at)| (tsc, at))
        };
        let (tsc0, at0) = pair()?;
        while at0.elapsed() < Duration::from_millis(1) {
            std::hint::spin_loop();
        }
        let (tsc1, at1) = pair()?;
        let nanos = at1.duration_since(at0).as_nanos();
        let hz = u128::from(tsc1.checked_sub(tsc0)?) * 1_000_000_000 / nanos.max(1);
        // A rate no CPU has is a measurement gone wrong (a TSC not shared by the cores).
        u64::try_from(hz)
            .ok()
            .filter(|hz| (100_000_000..20_000_000_000).contains(hz))
    })
}

#[cfg(not(any(unix, all(windows, target_arch = "x86_64"))))]
pub fn thread_cpu_time() -> Option<Duration> {
    None
}

#[cfg(not(unix))]
pub fn monotonic_time() -> Option<Duration> {
    None
}

static HOST_NAME: OnceLock<String> = OnceLock::new();

/// An empty name means the system could not supply a host name.
/// The first lookup belongs off the core and the UI thread.
pub fn host_name() -> &'static str {
    HOST_NAME.get_or_init(read_host_name)
}

/// The core may read the cached name without triggering the first lookup.
pub fn host_name_read() -> Option<&'static str> {
    HOST_NAME.get().map(String::as_str)
}

#[cfg(unix)]
#[allow(unsafe_code, reason = "gethostname(3) into a buffer this function owns")]
fn read_host_name() -> String {
    // POSIX names are at most 255 bytes (`HOST_NAME_MAX`); one more keeps a terminating NUL.
    let mut name = [0_u8; 256];
    // SAFETY: `name` is valid for writes of its length, which the call is told and never exceeds.
    if unsafe { libc::gethostname(name.as_mut_ptr().cast(), name.len() - 1) } != 0 {
        return String::new();
    }
    let len = name.iter().position(|&b| b == 0).unwrap_or(name.len());
    String::from_utf8_lossy(&name[..len]).into_owned()
}

#[cfg(not(unix))]
fn read_host_name() -> String {
    std::env::var("COMPUTERNAME").unwrap_or_default()
}

const DEFAULT_UMASK: u32 = 0o022;

/// A symbolic mode without a class (`+w`) leaves the masked permission bits alone.
/// Read once before starting threads. On macOS, reading the umask temporarily changes it
/// and can race file creation. Linux reports it directly in `/proc/self/status`.
pub fn umask() -> u32 {
    static UMASK: OnceLock<u32> = OnceLock::new();
    *UMASK.get_or_init(|| read_umask().unwrap_or(DEFAULT_UMASK))
}

#[cfg(target_os = "linux")]
fn read_umask() -> Option<u32> {
    parse_umask(&std::fs::read_to_string("/proc/self/status").ok()?)
}

#[cfg(target_os = "macos")]
#[allow(unsafe_code, reason = "umask(2) has no safe wrapper in std")]
fn read_umask() -> Option<u32> {
    // SAFETY: umask(2) cannot fail; the second call restores what the first one returned.
    let mask = unsafe {
        let mask = libc::umask(0o022);
        libc::umask(mask);
        mask
    };
    Some(u32::from(mask) & 0o777)
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn read_umask() -> Option<u32> {
    None
}

#[cfg(target_os = "linux")]
fn parse_umask(status: &str) -> Option<u32> {
    let value = status.lines().find_map(|line| line.strip_prefix("Umask:"))?;
    u32::from_str_radix(value.trim(), 8)
        .ok()
        .filter(|mask| *mask <= 0o777)
}

/// On Windows the bare `explorer` setting selects the system association.
pub const fn url_opener() -> &'static str {
    if cfg!(target_os = "macos") {
        "open"
    } else if cfg!(windows) {
        "explorer"
    } else {
        "xdg-open"
    }
}

/// File index programs in preference order.
pub const fn file_index_programs() -> &'static [&'static str] {
    if cfg!(target_os = "macos") {
        &["mdfind"]
    } else if cfg!(windows) {
        &["es"]
    } else {
        &["plocate", "locate"]
    }
}

/// Grow the table while single-threaded. Otherwise Linux can block descriptor opens for
/// tens of milliseconds during an RCU grace period. A fork copies only the slots in use.
/// The table keeps its size after the temporary descriptor closes.
#[cfg(target_os = "linux")]
#[allow(
    unsafe_code,
    reason = "getrlimit(2) and fcntl(2) F_DUPFD_CLOEXEC have no safe wrapper in std"
)]
pub fn reserve_descriptors(count: usize) -> io::Result<()> {
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};

    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is valid for writes of an `rlimit`, which the call fills when it returns 0.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let slots = u64::try_from(count).unwrap_or(u64::MAX).min(limit.rlim_cur);
    let Some(top) = slots
        .checked_sub(1)
        .and_then(|top| libc::c_int::try_from(top).ok())
    else {
        return Ok(());
    };
    let null = std::fs::File::open("/dev/null")?;
    // SAFETY: `null` stays open during the call; F_DUPFD_CLOEXEC returns a new descriptor or -1.
    let high = unsafe { libc::fcntl(null.as_raw_fd(), libc::F_DUPFD_CLOEXEC, top) };
    if high < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: `high` is the new descriptor the call returned, owned by nothing else; dropping it closes it.
    drop(unsafe { OwnedFd::from_raw_fd(high) });
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn reserve_descriptors(count: usize) -> io::Result<()> {
    let _ = count;
    Ok(())
}

pub const FD_LIMIT: u64 = 8192;

/// Call before threads open descriptors. macOS apps launched by Finder or the Dock inherit
/// a limit of 256, easily exhausted by terminals, language servers and watchers.
#[cfg(target_os = "macos")]
#[allow(
    unsafe_code,
    reason = "getrlimit(2) and setrlimit(2) have no safe wrapper in std"
)]
pub fn raise_fd_limit(target: u64) -> io::Result<()> {
    /// `OPEN_MAX` of `<sys/syslimits.h>`: macOS refuses a soft descriptor limit above it.
    const OPEN_MAX: u64 = 10_240;
    let mut limit = libc::rlimit {
        rlim_cur: 0,
        rlim_max: 0,
    };
    // SAFETY: `limit` is valid for writes of an `rlimit`, which the call fills when it returns 0.
    if unsafe { libc::getrlimit(libc::RLIMIT_NOFILE, &raw mut limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    let Some(soft) = raised_soft_limit(limit.rlim_cur, limit.rlim_max, target, OPEN_MAX) else {
        return Ok(());
    };
    limit.rlim_cur = soft;
    // SAFETY: `limit` is a valid `rlimit` whose soft limit stays within the hard one.
    if unsafe { libc::setrlimit(libc::RLIMIT_NOFILE, &raw const limit) } != 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

/// Keep the Linux session limit for child programs using `select(2)`, which breaks above fd 1023.
#[cfg(not(target_os = "macos"))]
pub fn raise_fd_limit(target: u64) -> io::Result<()> {
    let _ = target;
    Ok(())
}

#[cfg(any(target_os = "macos", all(test, unix)))]
fn raised_soft_limit(soft: u64, hard: u64, target: u64, open_max: u64) -> Option<u64> {
    let raised = target.min(hard).min(open_max);
    (raised > soft).then_some(raised)
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;

    #[test]
    fn the_descriptor_limit_rises_within_the_hard_limit_and_open_max() {
        let infinity = u64::MAX;
        assert_eq!(
            raised_soft_limit(256, infinity, FD_LIMIT, 10_240),
            Some(8192),
            "the Dock's start"
        );
        assert_eq!(
            raised_soft_limit(256, 4096, FD_LIMIT, 10_240),
            Some(4096),
            "the hard limit"
        );
        assert_eq!(
            raised_soft_limit(256, infinity, 20_000, 10_240),
            Some(10_240),
            "OPEN_MAX"
        );
        assert_eq!(
            raised_soft_limit(10_240, infinity, FD_LIMIT, 10_240),
            None,
            "already more"
        );
        assert_eq!(
            raised_soft_limit(8192, 8192, FD_LIMIT, 10_240),
            None,
            "already there"
        );
    }
}
