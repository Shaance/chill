//! An optional reserve for one additional grant on observed macOS resources.

use std::{
    ffi::OsStr,
    fs, io,
    num::{NonZeroU16, NonZeroU32, NonZeroU64},
    os::unix::{ffi::OsStrExt, fs::MetadataExt},
    path::{Path, PathBuf},
    sync::Mutex,
    time::{Duration, Instant},
};

use serde::Deserialize;

use crate::{
    host_memory::{ClockStamp, CpuTicks, Level, Resources, paging::PagingTracker},
    protocol::{CpuComparison, Invocation, OverlapWaitReason, PagingComparison, SecondSlotInputs},
};

const MAX_SEARCH_ENTRIES: usize = 64;
const MAX_BIN_NAME_BYTES: usize = 255;
const BASIS_POINTS: u64 = 10_000;
const PROBE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum Profile {
    Interactive(Reserve),
    Server(Reserve),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reserve {
    memory_budget_bytes: NonZeroU64,
    margin_bytes: NonZeroU64,
    min_cpu_idle_basis_points: NonZeroU16,
    max_swap_in_bytes_per_sec: u64,
    max_swap_out_bytes_per_sec: u64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Policy {
    profile: Profile,
    cargo: PathBuf,
    max_jobs: NonZeroU32,
    build: Estimate,
    check: Estimate,
    #[serde(default)]
    mode: Mode,
}

#[derive(Clone, Copy, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Mode {
    #[default]
    Grant,
    Observe,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Estimate {
    memory_bytes: NonZeroU64,
    scratch_bytes: NonZeroU64,
}

#[derive(Clone)]
pub struct Classified {
    pub executable: PathBuf,
    pub estimate: Estimate,
}

pub struct Classifier {
    cargo: PathBuf,
    driver: PathBuf,
    max_jobs: NonZeroU32,
    build: Estimate,
    check: Estimate,
    lookup: [Mutex<()>; 2],
}

pub struct Overlap {
    policy: Policy,
    paging: PagingTracker,
    cpu: CpuTracker,
    next_probe: Option<Instant>,
    was_normal: bool,
}

impl Policy {
    pub fn validate(&self) -> std::io::Result<()> {
        if !self.cargo.is_absolute()
            || self.cargo.as_os_str().as_bytes().contains(&0)
            || self.cargo.as_os_str().len() >= libc::PATH_MAX as usize
        {
            return Err(crate::invalid(
                "overlap cargo must be an absolute executable path",
            ));
        }
        if u64::from(self.reserve().min_cpu_idle_basis_points.get()) > BASIS_POINTS {
            return Err(crate::invalid(
                "CPU idle reserve must be between 1 and 10000 basis points",
            ));
        }
        Ok(())
    }

    fn reserve(&self) -> &Reserve {
        match &self.profile {
            Profile::Interactive(reserve) | Profile::Server(reserve) => reserve,
        }
    }
}

impl Overlap {
    pub fn new(policy: Policy) -> Self {
        Self {
            policy,
            paging: PagingTracker::default(),
            cpu: CpuTracker::default(),
            next_probe: None,
            was_normal: false,
        }
    }

    pub fn mode(&self) -> Mode {
        self.policy.mode
    }

    pub fn classifier(&self) -> Option<Classifier> {
        let policy = &self.policy;
        let driver = policy.cargo.canonicalize().ok()?;
        if !driver
            .to_str()
            .is_some_and(|path| path.len() < libc::PATH_MAX as usize)
            || !trusted_executable(&driver)
        {
            return None;
        }
        Some(Classifier {
            cargo: policy.cargo.clone(),
            driver,
            max_jobs: policy.max_jobs,
            build: policy.build,
            check: policy.check,
            lookup: Default::default(),
        })
    }

    pub fn begin_probe(&mut self, now: Instant) -> bool {
        if self.next_probe.is_some_and(|next| now < next) {
            return false;
        }
        self.next_probe = Some(now + PROBE_INTERVAL);
        true
    }

    pub fn combined_scratch(&self, held: Estimate, candidate: Estimate) -> Option<u64> {
        let reserve = self.policy.reserve();
        let memory = u128::from(held.memory_bytes.get())
            + u128::from(candidate.memory_bytes.get())
            + u128::from(reserve.margin_bytes.get());
        if memory > u128::from(reserve.memory_budget_bytes.get()) {
            return None;
        }
        held.scratch_bytes
            .get()
            .checked_add(candidate.scratch_bytes.get())
    }

    pub fn check_host(
        &mut self,
        resources: Resources,
    ) -> (Result<(), OverlapWaitReason>, SecondSlotInputs) {
        let mut inputs = SecondSlotInputs::default();
        let decision = self.compare_host(resources, &mut inputs);
        (decision, inputs)
    }

    fn compare_host(
        &mut self,
        resources: Resources,
        inputs: &mut SecondSlotInputs,
    ) -> Result<(), OverlapWaitReason> {
        use OverlapWaitReason::*;
        let sample = resources.memory;
        let level = sample.clock.ok().and(sample.level);
        let preceding_normal =
            std::mem::replace(&mut self.was_normal, level == Some(Level::Normal));
        let window = self.paging.observe(sample);
        let cpu = self.cpu.observe(sample.clock.ok().zip(resources.cpu));
        match level {
            Some(Level::Warning | Level::Critical) => return Err(Pressure),
            Some(Level::Normal) if preceding_normal => {}
            _ => return Err(HostEvidenceUnavailable),
        }
        let window = window.map_err(|_| HostEvidenceUnavailable)?;
        if u128::from(window.interval_us) < PROBE_INTERVAL.as_micros() {
            return Err(HostEvidenceUnavailable);
        }
        let reserve = self.policy.reserve();
        let paging = PagingComparison {
            interval_us: window.interval_us,
            page_bytes: window.page_bytes,
            swap_in_pages: window.swap_in_pages,
            swap_out_pages: window.swap_out_pages,
            max_swap_in_bytes_per_sec: reserve.max_swap_in_bytes_per_sec,
            max_swap_out_bytes_per_sec: reserve.max_swap_out_bytes_per_sec,
        };
        inputs.paging = Some(paging);
        if !paging_fits(paging) {
            return Err(Paging);
        }
        let cpu = cpu
            .filter(|cpu| cpu.start == window.start)
            .ok_or(CpuEvidenceUnavailable)?;
        let cpu = CpuComparison {
            idle_ticks: cpu.idle,
            total_ticks: cpu.total,
            min_idle_basis_points: reserve.min_cpu_idle_basis_points.get(),
        };
        inputs.cpu = Some(cpu);
        if cpu.idle_ticks * BASIS_POINTS < cpu.total_ticks * u64::from(cpu.min_idle_basis_points) {
            return Err(CpuHeadroom);
        }
        Ok(())
    }
}

fn paging_fits(paging: PagingComparison) -> bool {
    let fits = |pages, limit| {
        u128::from(pages) * u128::from(paging.page_bytes) * 1_000_000
            <= u128::from(limit) * u128::from(paging.interval_us)
    };
    fits(paging.swap_in_pages, paging.max_swap_in_bytes_per_sec)
        && fits(paging.swap_out_pages, paging.max_swap_out_bytes_per_sec)
}

impl Classifier {
    pub fn classify(&self, invocation: &Invocation) -> Option<Classified> {
        let estimate = match cargo_action(invocation, self.max_jobs.get())? {
            b"build" => self.build,
            b"check" => self.check,
            _ => return None,
        };
        // At most two ingress workers can be doing path I/O. No request or
        // actor sleeps waiting for a lookup slot.
        let _lookup = self.lookup.iter().find_map(|slot| slot.try_lock().ok())?;
        let selected = invoked_cargo(invocation, &self.cargo, &self.driver)?;
        let executable = selected.canonicalize().ok()?;
        (executable == self.driver && trusted_executable(&executable)).then_some(Classified {
            executable,
            estimate,
        })
    }
}

#[derive(Default)]
struct CpuTracker {
    floor: Option<(ClockStamp, CpuTicks)>,
    ready: bool,
}

struct CpuWindow {
    start: ClockStamp,
    idle: u64,
    total: u64,
}

impl CpuTracker {
    fn observe(&mut self, current: Option<(ClockStamp, CpuTicks)>) -> Option<CpuWindow> {
        let was_ready = std::mem::take(&mut self.ready);
        let (stamp, ticks) = current?;
        let Some((start, previous)) = self.floor else {
            self.floor = current;
            self.ready = true;
            return None;
        };
        stamp.require_newer_than(start).ok()?;
        // A newer reading after a counter wrap/reset can seed a new range,
        // but the crossing and the first subsequent interval cannot grant.
        self.floor = current;
        let [idle, user, system, nice] = ticks.0;
        let [old_idle, old_user, old_system, old_nice] = previous.0;
        let idle = u64::from(idle.checked_sub(old_idle)?);
        let total = idle
            + u64::from(user.checked_sub(old_user)?)
            + u64::from(system.checked_sub(old_system)?)
            + u64::from(nice.checked_sub(old_nice)?);
        self.ready = true;
        (was_ready && total > 0).then_some(CpuWindow { start, idle, total })
    }
}

fn cargo_action(invocation: &Invocation, max_jobs: u32) -> Option<&[u8]> {
    let argv = &invocation.argv;
    let action = argv.get(1)?.as_slice();
    if !matches!(action, b"build" | b"check")
        || invocation.env.iter().any(|(name, _)| {
            matches!(
                name.as_slice(),
                b"RUSTUP_TOOLCHAIN"
                    | b"RUSTUP_HOME"
                    | b"RUSTC"
                    | b"RUSTC_WRAPPER"
                    | b"RUSTC_WORKSPACE_WRAPPER"
                    | b"CARGO_BUILD_RUSTC"
                    | b"CARGO_BUILD_RUSTC_WRAPPER"
                    | b"CARGO_BUILD_RUSTC_WORKSPACE_WRAPPER"
            ) || name.starts_with(b"DYLD_")
                || name.starts_with(b"LD_")
        })
    {
        return None;
    }
    let mut jobs = None;
    let (mut bin, mut target_dir) = (false, false);
    let mut args = argv.iter().skip(2).map(Vec::as_slice);
    while let Some(arg) = args.next() {
        match arg {
            b"-j" | b"--jobs" if jobs.is_none() => {
                let value = args.next()?;
                if !value.iter().all(u8::is_ascii_digit) {
                    return None;
                }
                jobs = Some(
                    std::str::from_utf8(value)
                        .ok()?
                        .parse::<NonZeroU32>()
                        .ok()?,
                );
            }
            b"--bin" if !bin => {
                if !literal_bin_name(args.next()?) {
                    return None;
                }
                bin = true;
            }
            b"--target-dir" if !target_dir => {
                if !literal_absolute_target(args.next()?) {
                    return None;
                }
                target_dir = true;
            }
            b"--locked" | b"--offline" | b"--release" => {}
            _ => return None,
        }
    }
    (jobs?.get() <= max_jobs).then_some(action)
}

fn literal_bin_name(name: &[u8]) -> bool {
    let Some((first, rest)) = name.split_first() else {
        return false;
    };
    name.len() <= MAX_BIN_NAME_BYTES
        && (first.is_ascii_alphanumeric() || *first == b'_')
        && rest
            .iter()
            .all(|&byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
}

fn literal_absolute_target(path: &[u8]) -> bool {
    // Recognize a literal argument without probing or interpreting the path.
    path.len() < libc::PATH_MAX as usize
        && Path::new(OsStr::from_bytes(path)).is_absolute()
        && !path
            .iter()
            .any(|&byte| matches!(byte, 0 | b'*' | b'?' | b'[' | b']'))
}

fn invoked_cargo(invocation: &Invocation, configured: &Path, driver: &Path) -> Option<PathBuf> {
    let raw = invocation.argv.first()?;
    let program = Path::new(OsStr::from_bytes(raw));
    if program.file_name()? != "cargo" {
        return None;
    }
    if raw.contains(&b'/') {
        return (program == configured || program == driver).then(|| program.to_owned());
    }
    let (_, search) = invocation.env.iter().find(|(key, _)| key == b"PATH")?;
    for directory in std::env::split_paths(OsStr::from_bytes(search)).take(MAX_SEARCH_ENTRIES) {
        if !directory.is_absolute() {
            return None;
        }
        let path = directory.join(program);
        match inspect_search_path(&path) {
            Ok(_) => return Some(path),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(_) => return None,
        }
    }
    None
}

fn inspect_search_path(path: &Path) -> io::Result<fs::Metadata> {
    fs::symlink_metadata(path)
}

fn trusted_executable(executable: &Path) -> bool {
    // SAFETY: geteuid takes no arguments.
    let owner = unsafe { libc::geteuid() };
    executable.ancestors().enumerate().all(|(index, path)| {
        fs::symlink_metadata(path).is_ok_and(|metadata| {
            (metadata.uid() == 0 || metadata.uid() == owner)
                && metadata.mode() & 0o022 == 0
                && if index == 0 {
                    metadata.is_file() && metadata.mode() & 0o111 != 0
                } else {
                    metadata.is_dir()
                }
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cargo_invocation(cwd: &[u8], argv: &[&[u8]]) -> Invocation {
        Invocation {
            cwd: cwd.to_vec(),
            argv: argv.iter().map(|arg| arg.to_vec()).collect(),
            env: vec![(b"PATH".to_vec(), b"/opt/cargo/bin:/usr/bin".to_vec())],
        }
    }

    #[test]
    fn retained_cargo_recipes_match_the_build_estimate_without_rewriting_invocations() {
        let projects: [(&[u8], &[u8], &[u8]); 2] = [
            (b"/work/log-reader", b"log-reader", b"/build/log-reader"),
            (b"/work/feed-cli", b"feed-cli", b"/build/feed cli"),
        ];
        for (cwd, bin, target) in projects {
            let argv: &[&[u8]] = &[
                b"cargo",
                b"build",
                b"--offline",
                b"--locked",
                b"--jobs",
                b"2",
                b"--bin",
                bin,
                b"--target-dir",
                target,
            ];
            let invocation = cargo_invocation(cwd, argv);
            assert_eq!(cargo_action(&invocation, 2), Some(b"build".as_slice()));
            assert!(cargo_action(&invocation, 1).is_none());
            assert_eq!(
                invocation
                    .argv
                    .iter()
                    .map(Vec::as_slice)
                    .collect::<Vec<_>>(),
                argv
            );
            assert_eq!(invocation.cwd.as_slice(), cwd);
            assert_eq!(invocation.env[0].1, b"/opt/cargo/bin:/usr/bin");
        }
        let check = cargo_invocation(
            b"/work",
            &[
                b"cargo",
                b"check",
                b"--target-dir",
                b"/build/\xff",
                b"--bin",
                b"_reader-2",
                b"-j",
                b"1",
            ],
        );
        assert_eq!(cargo_action(&check, 2), Some(b"check".as_slice()));
        let existing = cargo_invocation(
            b"/work",
            &[b"cargo", b"build", b"-j", b"2", b"--offline", b"--offline"],
        );
        assert_eq!(cargo_action(&existing, 2), Some(b"build".as_slice()));
    }

    #[test]
    fn invalid_or_repeated_cargo_options_do_not_inherit_an_estimate() {
        let long_name = vec![b'a'; MAX_BIN_NAME_BYTES + 1];
        let mut long_path = vec![b'a'; libc::PATH_MAX as usize];
        long_path[0] = b'/';
        let cases: &[&[&[u8]]] = &[
            &[b"--bin"],
            &[b"--bin", b""],
            &[b"--bin", b"--release"],
            &[b"--bin", b"feed*"],
            &[b"--bin", b"a/b"],
            &[b"--bin", &long_name],
            &[b"--bin", b"feed", b"--bin", b"reader"],
            &[b"--bin=feed"],
            &[b"--target-dir"],
            &[b"--target-dir", b""],
            &[b"--target-dir", b"relative"],
            &[b"--target-dir", b"--offline"],
            &[b"--target-dir", b"/build/*"],
            &[b"--target-dir", b"/build/a\0b"],
            &[b"--target-dir", &long_path],
            &[b"--target-dir", b"/a", b"--target-dir", b"/b"],
            &[b"--target-dir=/a"],
            &[b"-j", b"2"],
            &[b"--features", b"debug"],
        ];
        for extra in cases {
            let mut argv: Vec<&[u8]> = vec![b"cargo", b"build", b"--jobs", b"2"];
            argv.extend_from_slice(extra);
            let invocation = cargo_invocation(b"/work", &argv);
            assert!(cargo_action(&invocation, 2).is_none(), "{extra:?}");
        }
        for argv in [
            &[b"cargo".as_slice(), b"build"][..],
            &[b"cargo".as_slice(), b"+stable", b"build", b"-j", b"2"][..],
        ] {
            assert!(cargo_action(&cargo_invocation(b"/work", argv), 2).is_none());
        }
        let mut invocation = cargo_invocation(b"/work", &[b"cargo", b"build", b"-j", b"2"]);
        invocation
            .env
            .push((b"RUSTUP_TOOLCHAIN".to_vec(), b"stable".to_vec()));
        assert!(cargo_action(&invocation, 2).is_none());
    }

    fn arithmetic_policy(memory_budget: u64, swap_in_limit: u64) -> Policy {
        serde_json::from_value(serde_json::json!({
            "cargo": "/unused/cargo",
            "max_jobs": 1,
            "build": {"memory_bytes": 1, "scratch_bytes": 1},
            "check": {"memory_bytes": 1, "scratch_bytes": 1},
            "profile": {"server": {
                "memory_budget_bytes": memory_budget,
                "margin_bytes": 1,
                "min_cpu_idle_basis_points": 5000,
                "max_swap_in_bytes_per_sec": swap_in_limit,
                "max_swap_out_bytes_per_sec": 8192
            }}
        }))
        .unwrap()
    }

    #[test]
    fn pair_estimates_use_full_width_inclusive_memory_and_checked_scratch() {
        let overlap = Overlap::new(arithmetic_policy(u64::MAX, 4096));
        let estimate = |memory, scratch| Estimate {
            memory_bytes: NonZeroU64::new(memory).unwrap(),
            scratch_bytes: NonZeroU64::new(scratch).unwrap(),
        };
        let small = estimate(1, 1);
        assert_eq!(
            overlap.combined_scratch(small, estimate(u64::MAX - 2, u64::MAX - 1)),
            Some(u64::MAX),
        );
        // Each wrapping sum would look small enough to keep evaluating a grant.
        assert_eq!(overlap.combined_scratch(small, estimate(u64::MAX, 1)), None);
        assert_eq!(overlap.combined_scratch(small, estimate(1, u64::MAX)), None);
    }

    #[test]
    fn host_limits_use_both_paging_rates_and_inclusive_cpu_without_narrowing() {
        use crate::host_memory::{Sample, SwapCounters};
        use OverlapWaitReason::{CpuHeadroom, HostEvidenceUnavailable, Paging};

        let capture = |us, ticks, in_pages, out_pages| Resources {
            memory: Sample {
                level: Some(Level::Normal),
                clock: Ok(ClockStamp::from_micros(us, us)),
                sampled_unix_ms: 0,
                swap: Some(SwapCounters {
                    page_bytes: 4096,
                    in_pages,
                    out_pages,
                }),
            },
            cpu: Some(CpuTicks(ticks)),
        };
        let check = |elapsed: u64, input, output, idle, input_limit| {
            let mut overlap = Overlap::new(arithmetic_policy(u64::MAX, input_limit));
            assert_eq!(
                overlap.check_host(capture(1_000_000, [0; 4], 0, 0)).0,
                Err(HostEvidenceUnavailable)
            );
            overlap
                .check_host(capture(
                    1_000_000 + elapsed,
                    [idle, u32::MAX, 0, 0],
                    input,
                    output,
                ))
                .0
        };

        assert_eq!(check(1_000_000, 1, 2, u32::MAX, 4096), Ok(()));
        assert_eq!(check(1_000_000, 2, 2, u32::MAX, 4096), Err(Paging));
        assert_eq!(check(1_000_000, 1, 3, u32::MAX, 4096), Err(Paging));
        assert_eq!(check(1_000_000, 1, 2, u32::MAX - 1, 4096), Err(CpuHeadroom));
        // 4096 bytes in 1.5s is strictly above 2730 bytes/s.
        assert_eq!(check(1_500_000, 1, 0, u32::MAX, 2730), Err(Paging));
        assert_eq!(check(1_500_000, 1, 0, u32::MAX, 2731), Ok(()));
        // A narrowed u64 numerator wraps to zero before comparison.
        assert_eq!(check(1_000_000, 1 << 46, 0, u32::MAX, 4096), Err(Paging));
    }

    #[test]
    fn a_sleep_crossing_defers_but_a_fresh_cpu_and_paging_window_can_admit() {
        use crate::host_memory::{Sample, SwapCounters};

        let policy = serde_json::from_str(
            r#"{
            "cargo":"/unused/cargo","max_jobs":1,
            "build":{"memory_bytes":1,"scratch_bytes":1},
            "check":{"memory_bytes":1,"scratch_bytes":1},
            "profile":{"server":{
                "memory_budget_bytes":3,"margin_bytes":1,
                "min_cpu_idle_basis_points":9500,
                "max_swap_in_bytes_per_sec":0,"max_swap_out_bytes_per_sec":0
            }}
        }"#,
        )
        .unwrap();
        let mut overlap = Overlap::new(policy);
        let capture = |awake, continuous, idle, active, out_pages| Resources {
            memory: Sample {
                level: Some(Level::Normal),
                clock: Ok(ClockStamp::from_micros(awake, continuous)),
                sampled_unix_ms: 0,
                swap: Some(SwapCounters {
                    page_bytes: 4096,
                    in_pages: 7,
                    out_pages,
                }),
            },
            cpu: Some(CpuTicks([idle, active, 0, 0])),
        };
        use OverlapWaitReason::HostEvidenceUnavailable;
        assert_eq!(
            overlap.check_host(capture(1_000_000, 1_000_000, 100, 5, 7)),
            (Err(HostEvidenceUnavailable), SecondSlotInputs::default())
        );
        assert_eq!(
            overlap.check_host(capture(2_000_000, 2_000_000, 200, 10, 7)),
            (
                Ok(()),
                SecondSlotInputs {
                    paging: Some(PagingComparison {
                        interval_us: 1_000_000,
                        page_bytes: 4096,
                        swap_in_pages: 0,
                        swap_out_pages: 0,
                        max_swap_in_bytes_per_sec: 0,
                        max_swap_out_bytes_per_sec: 0,
                    }),
                    cpu: Some(CpuComparison {
                        idle_ticks: 100,
                        total_ticks: 105,
                        min_idle_basis_points: 9500,
                    }),
                },
            )
        );
        assert_eq!(
            overlap.check_host(capture(3_000_000, 8_000_000, 300, 15, 7)),
            (Err(HostEvidenceUnavailable), SecondSlotInputs::default())
        );
        assert_eq!(
            overlap
                .check_host(capture(4_000_000, 9_000_000, 400, 20, 7))
                .0,
            Ok(())
        );
        let (decision, inputs) = overlap.check_host(capture(5_000_000, 10_000_000, 500, 25, 8));
        assert_eq!(decision, Err(OverlapWaitReason::Paging));
        assert_eq!(inputs.paging.unwrap().swap_out_pages, 1);
        assert_eq!(inputs.cpu, None);
        let (decision, inputs) = overlap.check_host(capture(6_000_000, 11_000_000, 1_449, 76, 8));
        assert_eq!(decision, Err(OverlapWaitReason::CpuHeadroom));
        assert_eq!(
            inputs.cpu,
            Some(CpuComparison {
                idle_ticks: 949,
                total_ticks: 1_000,
                min_idle_basis_points: 9500
            })
        );
    }

    #[test]
    fn cpu_counter_wrap_discards_crossing_then_recovers_with_new_ticks() {
        let capture = |at, idle, active| {
            Some((
                ClockStamp::from_micros(at, at),
                CpuTicks([idle, active, 0, 0]),
            ))
        };
        let mut tracker = CpuTracker::default();
        assert!(tracker.observe(capture(1, u32::MAX - 20, 1)).is_none());
        let before = tracker.observe(capture(2, u32::MAX - 10, 2)).unwrap();
        assert_eq!((before.idle, before.total), (10, 11));
        assert!(tracker.observe(capture(3, 1, 3)).is_none());
        assert!(tracker.observe(capture(4, 11, 4)).is_none());
        let recovered = tracker.observe(capture(5, 21, 5)).unwrap();
        assert_eq!((recovered.idle, recovered.total), (10, 11));
        assert_eq!(recovered.start, ClockStamp::from_micros(4, 4));
    }
}
