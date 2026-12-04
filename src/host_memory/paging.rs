use serde::{Deserialize, Serialize};

use super::{CaptureError, ClockStamp, Sample, SwapCounters};

pub const MAX_WINDOW_US: u64 = 12_000_000;

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Gap {
    FirstSample,
    MissingClock,
    CaptureSuspended,
    CaptureTooLong,
    InterSampleSuspended,
    MissingCounters,
    ClockRollbackOrDuplicate,
    PageSizeChanged,
    CounterRollback,
    #[serde(rename = "gap")]
    StaleInterval,
}

impl From<CaptureError> for Gap {
    fn from(error: CaptureError) -> Self {
        match error {
            CaptureError::MissingClock => Self::MissingClock,
            CaptureError::ClockRollback => Self::ClockRollbackOrDuplicate,
            CaptureError::Suspended => Self::CaptureSuspended,
            CaptureError::TooLong => Self::CaptureTooLong,
        }
    }
}

// Only a ready sample can contribute to a rate. A quarantined sample is
// the last trusted floor, retained across missing and regressed observations.
#[derive(Clone, Copy)]
enum Baseline {
    Ready(Sample),
    Quarantined(Sample),
}

struct SamplePair {
    start: ClockStamp,
    end: ClockStamp,
    old: SwapCounters,
    new: SwapCounters,
}

impl SamplePair {
    fn checked(previous: Sample, current: Sample) -> Result<Self, Gap> {
        let start = previous.clock?;
        let end = current.clock?;
        end.require_newer_than(start)?;
        let (old, new) = previous
            .swap
            .zip(current.swap)
            .ok_or(Gap::MissingCounters)?;
        if old.page_bytes != new.page_bytes {
            return Err(Gap::PageSizeChanged);
        }
        if new.in_pages < old.in_pages || new.out_pages < old.out_pages {
            return Err(Gap::CounterRollback);
        }
        Ok(Self {
            start,
            end,
            old,
            new,
        })
    }
}

pub struct Window {
    pub start: ClockStamp,
    pub interval_us: u64,
    pub page_bytes: u32,
    pub swap_in_pages: u64,
    pub swap_out_pages: u64,
}

impl Window {
    fn between(
        SamplePair {
            start,
            end,
            old,
            new,
        }: SamplePair,
    ) -> Result<Self, Gap> {
        let interval_ns = end.elapsed_ns_since(start).map_err(|error| match error {
            CaptureError::Suspended => Gap::InterSampleSuspended,
            other => other.into(),
        })?;
        if interval_ns > u128::from(MAX_WINDOW_US) * 1_000 {
            return Err(Gap::StaleInterval);
        }
        Ok(Self {
            start,
            interval_us: (interval_ns / 1_000) as u64,
            page_bytes: new.page_bytes,
            swap_in_pages: new.in_pages - old.in_pages,
            swap_out_pages: new.out_pages - old.out_pages,
        })
    }
}

#[derive(Clone, Copy, Default)]
pub struct PagingTracker(Option<Baseline>);

impl PagingTracker {
    pub fn observe(&mut self, sample: Sample) -> Result<Window, Gap> {
        let Some(baseline) = self.0 else {
            sample.clock?;
            sample.swap.ok_or(Gap::MissingCounters)?;
            self.0 = Some(Baseline::Ready(sample));
            return Err(Gap::FirstSample);
        };
        let (floor, quarantined) = match baseline {
            Baseline::Ready(previous) => (previous, false),
            Baseline::Quarantined(previous) => (previous, true),
        };

        // Check raw order and counters before any duration or sleep decision.
        // A stale interval must not let a regressed reading become the new floor.
        let pair = match SamplePair::checked(floor, sample) {
            Ok(pair) => pair,
            Err(Gap::PageSizeChanged) if !quarantined => {
                self.0 = Some(Baseline::Ready(sample));
                return Err(Gap::PageSizeChanged);
            }
            Err(reason) => {
                self.0 = Some(Baseline::Quarantined(floor));
                return Err(reason);
            }
        };
        self.0 = Some(Baseline::Ready(sample));
        if quarantined {
            return Err(Gap::FirstSample);
        }
        Window::between(pair)
    }

    #[cfg(test)]
    pub fn has_ready_baseline(self) -> bool {
        matches!(self.0, Some(Baseline::Ready(_)))
    }
}
