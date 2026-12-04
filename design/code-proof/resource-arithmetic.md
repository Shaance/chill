# Second-grant resource arithmetic

[QueueReservationsProfile](../queue-proof/QueueReservationsProfile.tla)
models the decision after estimates and comparable observations are
available. Its small budgets exercise equality and an independent disk
shortfall, but its scalar paging value and CPU value stand for the
already-derived facts. It doesn't specify the Rust integer widths.

On the candidate, `Scheduler::grant_plan` asks `Overlap::combined_scratch`
first. Each estimate supplies positive u64 memory and scratch bytes.
Both memory estimates and the margin are added in u128 and compared
inclusively to the u64 memory budget. Both scratch estimates must add to
a representable u64. For every configured volume, `DiskAdmission::allows`
checks floor plus combined scratch and requires at least that many
available bytes. Overflow or an unknown filesystem reading blocks the
grant. A free-byte observation is itself checked when converting native
available blocks to u64 bytes.

`Overlap::check_host` returns a decision and the operands
`Overlap::compare_host` reached. The latter validates the comparable
paging interval and constructs a `PagingComparison` for `paging_fits`.
It then requires the CPU interval to start at the same capture and
constructs a `CpuComparison` before the CPU comparison.
The CPU comparison is
`idle_ticks × 10000 >= total_ticks × configured_idle_basis_points`.
Total is the sum of four checked u32 tick deltas and must be positive.
Policy loading caps basis points at 10000. Neither CPU product exceeds
the u64 range. `paging_fits(PagingComparison)` separately compares swap-in and swap-out:
`pages × page_bytes × 1000000 <= limit_bytes_per_second × elapsed_us`.
Pages and rate limits are u64, page size is u32 and the accepted interval
is 1 to 12 seconds, truncated to whole microseconds. Using the lower
integer elapsed value makes the cap comparison conservative at that
conversion. Both products fit u128. Equality passes each comparison.

The oracle checks the widened and checked sums against exact integers
and checks extrema for the product widths without symbolic nonlinear
multiplication. One negative control wraps the volume requirement to
one byte and can then admit even though the true requirement exceeds
u64. The other rounds a measured paging rate down before comparing, and
admits one 4096-byte page over 1.5 seconds at a cap of 2730 bytes/s. The
native Rust tests exercise the actual estimate and disk gates, both
paging channels independently, inclusive CPU and paging, and
counter values large enough to catch a narrowed product. The host tests
assert the decision returned through the production entry point. The
separate advice tests check which operands were recorded. An early
denial can leave a later comparison absent. The arithmetic proof does
not cover that projection, storage, or when the scheduler issues advice.

Run the complete labeled transcript from the checkout root with
Z3 4.13.4:

```sh
set -eu
proof=design/code-proof/resource-arithmetic.smt2
actual=$(z3 -T:5 -smt2 "$proof" 2>&1)
expected=$(sed -n 's/^;; EXPECT //p' "$proof")
test "$actual" = "$expected"
printf '%s\n' "$actual"
```

Run the production Rust tests with the registered native guard:

```sh
cargo test --locked pair_estimates_use_full_width_inclusive_memory_and_checked_scratch
cargo test --locked host_limits_use_both_paging_rates_and_inclusive_cpu_without_narrowing
cargo test --locked overlap_scratch_is_added_to_the_floor_without_delaying_serial_recovery
```

The math assumes the inputs accepted by the existing freshness, identity
and platform checks. It supplies no evidence about estimate accuracy,
instantaneous machine load, throughput, or transition coverage in TLC.
