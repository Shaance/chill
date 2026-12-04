use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::execution::now_ms;

pub mod paging;

pub const CAPTURE_LIMIT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    Normal,
    Warning,
    Critical,
}

#[derive(Clone, Copy)]
pub struct SwapCounters {
    pub page_bytes: u32,
    pub in_pages: u64,
    pub out_pages: u64,
}

#[derive(Clone, Copy)]
pub struct Sample {
    pub level: Option<Level>,
    pub clock: Result<ClockStamp, CaptureError>,
    pub sampled_unix_ms: u64,
    pub swap: Option<SwapCounters>,
}

#[derive(Clone, Copy)]
pub struct CpuTicks(pub [u32; 4]); // idle, user, system, nice

#[derive(Clone, Copy)]
pub struct Resources {
    pub memory: Sample,
    pub cpu: Option<CpuTicks>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum CaptureError {
    MissingClock,
    ClockRollback,
    Suspended,
    TooLong,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct Timebase {
    numer: u32,
    denom: u32,
}

const MAX_ENDPOINT_NS: u128 = 250_000;
const MAX_SUSPEND_NS: u128 = 1_000_000;

impl Timebase {
    fn exceeds_ns(self, ticks: u128, limit_ns: u128) -> bool {
        ticks * u128::from(self.numer) > limit_ns * u128::from(self.denom)
    }

    fn nanos(self, ticks: u64) -> u128 {
        u128::from(ticks) * u128::from(self.numer) / u128::from(self.denom)
    }

    fn micros(self, ticks: u64) -> Option<u64> {
        u64::try_from(self.nanos(ticks) / 1_000).ok()
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockStamp {
    awake_ticks: u64,
    continuous_before: u64,
    continuous_after: u64,
    timebase: Timebase,
}

impl ClockStamp {
    #[cfg(test)]
    pub fn from_micros(awake_us: u64, continuous_us: u64) -> Self {
        Self {
            awake_ticks: awake_us * 1_000,
            continuous_before: continuous_us * 1_000,
            continuous_after: continuous_us * 1_000,
            timebase: Timebase { numer: 1, denom: 1 },
        }
    }

    pub fn mono_us(self) -> Option<u64> {
        self.timebase.micros(self.continuous_after)
    }

    pub fn elapsed_ns_since(self, earlier: Self) -> Result<u128, CaptureError> {
        self.check_window(earlier)?;
        let elapsed = self.continuous_after - earlier.continuous_after;
        if elapsed == 0 {
            return Err(CaptureError::ClockRollback);
        }
        Ok(self
            .timebase
            .nanos(self.continuous_after - earlier.continuous_before))
    }

    pub fn require_newer_than(self, earlier: Self) -> Result<(), CaptureError> {
        self.check_order(earlier)?;
        if self.awake_ticks == earlier.awake_ticks
            || self
                .timebase
                .nanos(self.continuous_after - earlier.continuous_after)
                < 1_000
        {
            return Err(CaptureError::ClockRollback);
        }
        Ok(())
    }

    fn check_window(self, earlier: Self) -> Result<(), CaptureError> {
        self.check_order(earlier)?;
        let timebase = self.timebase;
        for stamp in [earlier, self] {
            let width = stamp.continuous_after - stamp.continuous_before;
            if timebase.exceeds_ns(u128::from(width), MAX_ENDPOINT_NS) {
                return Err(CaptureError::MissingClock);
            }
        }

        // Continuous time includes suspend. Its readings on either side of
        // the awake reading bound the clocks' offset at that instant.
        let (earlier_low, earlier_high) = earlier.offset_bounds();
        let (later_low, later_high) = self.offset_bounds();
        let least_suspend = (later_low - earlier_high).max(0) as u128;
        let most_suspend = (later_high - earlier_low).max(0) as u128;
        if timebase.exceeds_ns(least_suspend, MAX_SUSPEND_NS) {
            return Err(CaptureError::Suspended);
        }
        if timebase.exceeds_ns(most_suspend, MAX_SUSPEND_NS) {
            return Err(CaptureError::MissingClock);
        }
        Ok(())
    }

    fn check_order(self, earlier: Self) -> Result<(), CaptureError> {
        let timebase = self.timebase;
        if timebase != earlier.timebase || timebase.numer == 0 || timebase.denom == 0 {
            return Err(CaptureError::MissingClock);
        }
        if earlier.continuous_before > earlier.continuous_after
            || earlier.continuous_after > self.continuous_before
            || self.continuous_before > self.continuous_after
            || earlier.awake_ticks > self.awake_ticks
        {
            return Err(CaptureError::ClockRollback);
        }
        Ok(())
    }

    fn offset_bounds(self) -> (i128, i128) {
        let awake = i128::from(self.awake_ticks);
        (
            i128::from(self.continuous_before) - awake,
            i128::from(self.continuous_after) - awake,
        )
    }
}

pub fn validate_capture(
    start: Result<ClockStamp, CaptureError>,
    end: Result<ClockStamp, CaptureError>,
    limit: Duration,
) -> Result<ClockStamp, CaptureError> {
    let start = start?;
    let end = end?;
    end.check_window(start)?;
    let elapsed_ns = end
        .timebase
        .nanos(end.continuous_after - start.continuous_before);
    if elapsed_ns >= limit.as_nanos() {
        return Err(CaptureError::TooLong);
    }
    Ok(end)
}

#[cfg(any(target_os = "macos", test))]
fn clock_stamp(
    timebase: Timebase,
    mut continuous: impl FnMut() -> u64,
    awake: impl FnOnce() -> u64,
) -> ClockStamp {
    let continuous_before = continuous();
    let awake_ticks = awake();
    let continuous_after = continuous();
    ClockStamp {
        awake_ticks,
        continuous_before,
        continuous_after,
        timebase,
    }
}

#[cfg(target_os = "macos")]
#[allow(deprecated)] // The locked libc binds the Mach tick SDK APIs.
pub fn continuous_mono_us() -> Option<u64> {
    // SAFETY: mach_continuous_time takes no arguments.
    let ticks = unsafe { mach_continuous_time() };
    mach_timebase().ok()?.micros(ticks)
}

#[cfg(not(target_os = "macos"))]
pub fn continuous_mono_us() -> Option<u64> {
    None
}

pub fn read(limit: Duration) -> Sample {
    capture(limit, false).memory
}

pub fn read_resources() -> Resources {
    capture(Duration::from_millis(100), true)
}

#[cfg(target_os = "macos")]
#[allow(deprecated)] // The locked libc binds the Mach tick SDK APIs.
fn capture(limit: Duration, with_cpu: bool) -> Resources {
    let timebase = mach_timebase();
    // SAFETY: These clock functions take no arguments and return raw Mach ticks.
    let stamp = |timebase| {
        clock_stamp(
            timebase,
            || unsafe { mach_continuous_time() },
            || unsafe { libc::mach_absolute_time() },
        )
    };
    let start = timebase.map(stamp);
    let level = read_pressure();
    let swap = read_swap();
    let cpu = if with_cpu { read_cpu() } else { None };
    let sampled_unix_ms = now_ms();
    let end = timebase.map(stamp);
    Resources {
        memory: Sample {
            level,
            clock: validate_capture(start, end, limit),
            sampled_unix_ms,
            swap,
        },
        cpu,
    }
}

#[cfg(not(target_os = "macos"))]
fn capture(limit: Duration, _: bool) -> Resources {
    Resources {
        memory: Sample {
            level: None,
            clock: validate_capture(
                Err(CaptureError::MissingClock),
                Err(CaptureError::MissingClock),
                limit,
            ),
            sampled_unix_ms: now_ms(),
            swap: None,
        },
        cpu: None,
    }
}

#[cfg(target_os = "macos")]
#[allow(deprecated)] // The locked libc binds this Darwin timebase query.
fn mach_timebase() -> Result<Timebase, CaptureError> {
    let mut base = libc::mach_timebase_info { numer: 0, denom: 0 };
    // SAFETY: mach_timebase_info writes to the passed initialized output structure.
    if unsafe { libc::mach_timebase_info(&mut base) } != libc::KERN_SUCCESS
        || base.numer == 0
        || base.denom == 0
    {
        return Err(CaptureError::MissingClock);
    }
    Ok(Timebase {
        numer: base.numer,
        denom: base.denom,
    })
}

#[cfg(target_os = "macos")]
pub fn read_pressure() -> Option<Level> {
    let mut value: libc::c_int = 0;
    let mut size = std::mem::size_of_val(&value);
    // SAFETY: The kernel receives only the initialized output buffer and its size.
    let status = unsafe {
        libc::sysctlbyname(
            c"kern.memorystatus_vm_pressure_level".as_ptr(),
            (&mut value as *mut libc::c_int).cast(),
            &mut size,
            std::ptr::null_mut(),
            0,
        )
    };
    if status == 0 && size == std::mem::size_of_val(&value) {
        match value {
            1 => Some(Level::Normal),
            2 => Some(Level::Warning),
            4 => Some(Level::Critical),
            _ => None,
        }
    } else {
        None
    }
}

#[cfg(not(target_os = "macos"))]
pub fn read_pressure() -> Option<Level> {
    None
}

#[cfg(target_os = "macos")]
unsafe extern "C" {
    // Darwin exposes the raw clock used by CLOCK_MONOTONIC_RAW through libSystem.
    fn mach_continuous_time() -> u64;
    // Darwin's mach_port.h exports this through libSystem. libc does not declare it.
    fn mach_port_deallocate(
        task: libc::mach_port_t,
        name: libc::mach_port_t,
    ) -> libc::kern_return_t;
}

#[cfg(target_os = "macos")]
#[allow(deprecated)] // The locked libc's mach_host_self and mach_task_self still bind the SDK.
fn read_swap() -> Option<SwapCounters> {
    // SAFETY: the statistics structure consists of integer counters; zero is valid.
    let mut stats: libc::vm_statistics64_data_t = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_VM_INFO64_COUNT;
    // SAFETY: Pass the output buffer with its actual integer count, then release
    // only the send right returned by mach_host_self.
    let (read_status, release_status) = unsafe {
        let host = libc::mach_host_self();
        if host == 0 {
            return None;
        }
        let status = libc::host_statistics64(
            host,
            libc::HOST_VM_INFO64,
            (&mut stats as *mut libc::vm_statistics64_data_t).cast(),
            &mut count,
        );
        let released = mach_port_deallocate(libc::mach_task_self(), host);
        (status, released)
    };
    let swap_fields_end =
        std::mem::offset_of!(libc::vm_statistics64_data_t, swapouts) + std::mem::size_of::<u64>();
    if read_status != libc::KERN_SUCCESS
        || release_status != libc::KERN_SUCCESS
        || (count as usize) * std::mem::size_of::<libc::integer_t>() < swap_fields_end
    {
        return None;
    }
    // SAFETY: sysconf only reads the process page-size setting.
    let page_bytes = u32::try_from(unsafe { libc::sysconf(libc::_SC_PAGESIZE) })
        .ok()
        .filter(|size| *size != 0)?;
    Some(SwapCounters {
        page_bytes,
        in_pages: stats.swapins,
        out_pages: stats.swapouts,
    })
}

#[cfg(target_os = "macos")]
#[allow(deprecated)] // The locked libc binds the host statistics and port APIs.
fn read_cpu() -> Option<CpuTicks> {
    // SAFETY: the Mach output structure consists of integer counters.
    let mut stats: libc::host_cpu_load_info_data_t = unsafe { std::mem::zeroed() };
    let mut count = libc::HOST_CPU_LOAD_INFO_COUNT;
    // SAFETY: pass a writable integer-count buffer and release only our host right.
    let (read, released) = unsafe {
        let host = libc::mach_host_self();
        if host == 0 {
            return None;
        }
        let status = libc::host_statistics(
            host,
            libc::HOST_CPU_LOAD_INFO,
            (&mut stats as *mut libc::host_cpu_load_info_data_t).cast(),
            &mut count,
        );
        (status, mach_port_deallocate(libc::mach_task_self(), host))
    };
    if read != libc::KERN_SUCCESS
        || released != libc::KERN_SUCCESS
        || count != libc::HOST_CPU_LOAD_INFO_COUNT
    {
        return None;
    }
    Some(CpuTicks([
        stats.cpu_ticks[libc::CPU_STATE_IDLE as usize],
        stats.cpu_ticks[libc::CPU_STATE_USER as usize],
        stats.cpu_ticks[libc::CPU_STATE_SYSTEM as usize],
        stats.cpu_ticks[libc::CPU_STATE_NICE as usize],
    ]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(awake_ticks: u64, continuous_ticks: u64) -> ClockStamp {
        ClockStamp {
            awake_ticks,
            continuous_before: continuous_ticks,
            continuous_after: continuous_ticks,
            timebase: Timebase {
                numer: 125,
                denom: 3,
            },
        }
    }

    fn window(awake_us: u64, before_us: u64, after_us: u64) -> ClockStamp {
        ClockStamp {
            continuous_after: after_us * 1_000,
            ..ClockStamp::from_micros(awake_us, before_us)
        }
    }

    fn scripted_endpoint(ticks: [(u64, u64); 3]) -> ClockStamp {
        use std::cell::Cell;

        let index = Cell::new(0);
        let next = || {
            let i = index.get();
            index.set(i + 1);
            ticks[i]
        };
        clock_stamp(
            Timebase { numer: 1, denom: 1 },
            || next().1 * 1_000,
            || next().0 * 1_000,
        )
    }

    #[test]
    fn pressure_clock_read_order_cannot_mask_sleep() {
        let limit = Duration::from_secs(4);
        let awake_stall = scripted_endpoint([(0, 0), (0, 0), (2_000, 2_000)]);
        let after_sleep = scripted_endpoint([(2_100, 4_100); 3]);
        assert_eq!(
            validate_capture(Ok(awake_stall), Ok(after_sleep), limit),
            Err(CaptureError::MissingClock),
            "late continuous reading hid a sleep-spanning capture"
        );
        assert_eq!(
            after_sleep.elapsed_ns_since(awake_stall),
            Err(CaptureError::MissingClock),
            "late continuous reading hid sleep between captures"
        );
        let before_sleep = window(2_000, 2_000, 2_000);
        assert_eq!(
            validate_capture(Ok(before_sleep), Ok(after_sleep), limit),
            Err(CaptureError::Suspended)
        );
        assert_eq!(
            after_sleep.elapsed_ns_since(before_sleep),
            Err(CaptureError::Suspended)
        );
    }

    #[test]
    fn pressure_ambiguous_sleep_and_outer_capture_limit_are_rejected() {
        let start = window(10_000, 9_900, 10_100);
        let ambiguous = window(20_000, 20_800, 21_000);
        assert_eq!(
            ambiguous.elapsed_ns_since(start),
            Err(CaptureError::MissingClock),
            "ambiguous suspension was treated as comparable"
        );
        assert_eq!(
            validate_capture(Ok(start), Ok(ambiguous), Duration::from_secs(4)),
            Err(CaptureError::MissingClock)
        );
        let just_within = window(20_000, 20_700, 20_900);
        assert!(just_within.elapsed_ns_since(start).is_ok());
        assert!(
            window(10_000, 9_875, 10_125)
                .elapsed_ns_since(window(0, 0, 0))
                .is_ok()
        );
        assert_eq!(
            window(10_000, 9_875, 10_126).elapsed_ns_since(window(0, 0, 0)),
            Err(CaptureError::MissingClock)
        );
        assert_eq!(
            validate_capture(
                Ok(window(100, 0, 200)),
                Ok(window(4_000_100, 4_000_000, 4_000_000)),
                Duration::from_secs(4),
            ),
            Err(CaptureError::TooLong)
        );
    }

    #[test]
    fn pressure_rejects_invalid_clock_order_and_timebase() {
        let before = window(1_000, 900, 1_000);
        for invalid in [
            window(2_000, 2_000, 1_999),
            window(2_000, 999, 1_000),
            window(999, 1_100, 1_100),
            window(1_000, 1_000, 1_000),
        ] {
            assert_eq!(
                invalid.elapsed_ns_since(before),
                Err(CaptureError::ClockRollback)
            );
        }
        for timebase in [
            Timebase { numer: 0, denom: 1 },
            Timebase { numer: 1, denom: 0 },
            Timebase { numer: 2, denom: 1 },
        ] {
            let invalid = ClockStamp {
                timebase,
                ..window(2_000, 2_000, 2_000)
            };
            assert_eq!(
                invalid.elapsed_ns_since(before),
                Err(CaptureError::MissingClock)
            );
        }
    }

    #[test]
    fn pressure_awake_rounding_does_not_invalidate_capture() {
        let result = validate_capture(
            Ok(stamp(300, 301)),
            Ok(stamp(601, 602)),
            Duration::from_secs(4),
        );
        assert!(
            result.is_ok(),
            "rounding alone invalidated an awake capture"
        );
    }

    #[test]
    fn pressure_detects_sleep_and_bounds_clock_skew() {
        let limit = Duration::from_secs(4);
        let start = stamp(300, 301);
        let awake_end = 601;
        let end = 602;
        assert_eq!(
            validate_capture(Ok(start), Ok(stamp(awake_end, end + 24_000_000)), limit),
            Err(CaptureError::Suspended),
            "one second of sleep was accepted"
        );
        for offset in [23_999, 24_000] {
            assert!(validate_capture(Ok(start), Ok(stamp(awake_end, end + offset)), limit).is_ok());
        }
        assert_eq!(
            validate_capture(Ok(start), Ok(stamp(awake_end, end + 24_001)), limit),
            Err(CaptureError::Suspended)
        );
    }

    #[test]
    fn pressure_clock_rejects_fractional_excess_suspend() {
        // A fractional tick above the limit must not round down to it.
        let fractional = |awake_ticks, continuous| ClockStamp {
            awake_ticks,
            continuous_before: continuous,
            continuous_after: continuous,
            timebase: Timebase { numer: 2, denom: 3 },
        };
        assert_eq!(
            fractional(3, 1_500_004).elapsed_ns_since(fractional(0, 0)),
            Err(CaptureError::Suspended),
            "fractional duration beyond the limit was accepted"
        );
    }
}
