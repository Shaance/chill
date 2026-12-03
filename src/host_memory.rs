use serde::{Deserialize, Serialize};
use std::time::Duration;

use crate::execution::now_ms;

// Stateless Darwin reads lifted from the M6 admission preview. Callers own
// separate baselines according to when their observations are accepted.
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

impl Timebase {
    fn nanos(self, ticks: u64) -> u128 {
        u128::from(ticks) * u128::from(self.numer) / u128::from(self.denom)
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct ClockStamp {
    awake_ticks: u64,
    continuous_ticks: u64,
    timebase: Timebase,
}

impl ClockStamp {
    #[cfg(test)]
    pub fn from_micros(awake_us: u64, continuous_us: u64) -> Self {
        Self {
            awake_ticks: awake_us * 1_000,
            continuous_ticks: continuous_us * 1_000,
            timebase: Timebase { numer: 1, denom: 1 },
        }
    }

    pub fn mono_us(self) -> Option<u64> {
        u64::try_from(self.timebase.nanos(self.continuous_ticks) / 1_000).ok()
    }

    pub fn elapsed_ns_since(self, earlier: Self) -> Result<u128, CaptureError> {
        if self.timebase != earlier.timebase {
            return Err(CaptureError::MissingClock);
        }
        let awake = self
            .awake_ticks
            .checked_sub(earlier.awake_ticks)
            .ok_or(CaptureError::ClockRollback)?;
        let continuous = self
            .continuous_ticks
            .checked_sub(earlier.continuous_ticks)
            .ok_or(CaptureError::ClockRollback)?;
        // Both clocks use the same timebase. Subtract raw durations before
        // conversion, then allow at most one millisecond of clock-read skew.
        if self.timebase.nanos(continuous.saturating_sub(awake)) > 1_000_000 {
            return Err(CaptureError::Suspended);
        }
        Ok(self.timebase.nanos(continuous))
    }
}

pub fn validate_capture(
    start: Result<ClockStamp, CaptureError>,
    end: Result<ClockStamp, CaptureError>,
    limit: Duration,
) -> Result<ClockStamp, CaptureError> {
    let end = end?;
    let elapsed_ns = end.elapsed_ns_since(start?)?;
    if elapsed_ns >= limit.as_nanos() {
        return Err(CaptureError::TooLong);
    }
    Ok(end)
}

#[cfg(target_os = "macos")]
#[allow(deprecated)] // The locked libc binds the Mach tick SDK APIs.
pub fn read(limit: Duration) -> Sample {
    let timebase = mach_timebase();
    // SAFETY: These clock functions take no arguments and return raw Mach ticks.
    let (awake_start, start) = unsafe { (libc::mach_absolute_time(), mach_continuous_time()) };
    let (level, swap) = read_host();
    let sampled_unix_ms = now_ms();
    // SAFETY: As above. Read the continuous clock first to keep its bracket inside the awake one.
    let (end, awake_end) = unsafe { (mach_continuous_time(), libc::mach_absolute_time()) };
    Sample {
        level,
        clock: validate_capture(
            timebase.map(|timebase| ClockStamp {
                awake_ticks: awake_start,
                continuous_ticks: start,
                timebase,
            }),
            timebase.map(|timebase| ClockStamp {
                awake_ticks: awake_end,
                continuous_ticks: end,
                timebase,
            }),
            limit,
        ),
        sampled_unix_ms,
        swap,
    }
}

#[cfg(not(target_os = "macos"))]
pub fn read(limit: Duration) -> Sample {
    Sample {
        level: None,
        clock: validate_capture(
            Err(CaptureError::MissingClock),
            Err(CaptureError::MissingClock),
            limit,
        ),
        sampled_unix_ms: now_ms(),
        swap: None,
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
fn read_host() -> (Option<Level>, Option<SwapCounters>) {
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
    let pressure = if status == 0 && size == std::mem::size_of_val(&value) {
        match value {
            1 => Some(Level::Normal),
            2 => Some(Level::Warning),
            4 => Some(Level::Critical),
            _ => None,
        }
    } else {
        None
    };
    (pressure, read_swap())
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

#[cfg(test)]
mod tests {
    use super::*;

    fn stamp(awake_ticks: u64, continuous_ticks: u64) -> ClockStamp {
        ClockStamp {
            awake_ticks,
            continuous_ticks,
            timebase: Timebase {
                numer: 125,
                denom: 3,
            },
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
