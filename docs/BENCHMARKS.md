# Minigraf Benchmarks

This document records reproducible local benchmark snapshots. Completed release-performance history belongs in the [CHANGELOG](../CHANGELOG.md); continuous CI history is available on [Bencher](https://bencher.dev/perf/minigraf/plots).

## Current point lookups after repeated updates (#1017, unreleased)

`cargo bench --bench minigraf_bench -- retired_value_lookup` compares two
keys in the same file. Each starts with one checkpointed integer. Each of
1,000 or 10,000 transactions retracts the hot key's previous value and
asserts a new one. The control key stays at the final value throughout.
Automatic checkpoints are disabled. One fixture leaves the updates pending,
and the other checkpoints them and warms the key with a complete lookup.
Each sample times individual queries inside a write transaction. Setup,
transaction boundaries and checking each returned value are outside the timer.

The first complete point lookup after open can still walk the key's full
checkpointed history. For a key with more than 1,024 live values and at least
8 dead versions examined, the first cold lookup walks the key twice if the
live records fit the [memory bound](CONFIGURATION.md#current-point-lookups).
The first walk returns results and counts dead versions. The second collects
the live records after earlier batches have been released. Checkpointed
entity and attribute scans, `:as-of` reads and `update` discovery over
checkpointed data can still cost more as history grows.

### Before and after

The original series compares `c4a46fd51` with #1017 using the
[batch-based scan rule](CONFIGURATION.md#pending-writes-over-checkpointed-values).
The original tables predate the extraction of shadow setup into a separate
function. The [read](#checkpointed-read-follow-up-ac17) and
[scan](#multi-row-scan-follow-up-ac17) follow-ups measure that change.
Both builds used the same lockfile, the `envelope` profile,
`SyncMode::Normal`, 256 cache pages and automatic checkpoints disabled.
Unless noted, the compiler was Rust 1.99.1 and each probe ran three
alternating base/branch pairs on fresh tmpfs files. Each run started
after an idle check and used the same fixed CPU affinity. No builds or
other probes ran concurrently. Timing cells show **median [min–max]**
of the run medians. Deltas use the underlying measurements. Lower times
on unchanged paths can reflect run-to-run variation.

At 10,000 updates the highest hot/control ratio was **1.015×**.
Pending heap bytes per fact fell by **5.85–22.21%**.

In the three-pair series, four AC17 medians exceeded the 5% limit.
The distinct checkpointed control rose **9.30%**, `many.insert` **6.33%**,
the distinct checkpointed `:as-of` query **5.38%** and
`single.checkpointed` **5.02%**. The control and historical ranges
overlap their respective base ranges. None of these three reads executes
the pending scan rule.

The three-pair `many.retract` median rose **4.64%**. Inserts and
retractions maintain a per-value map and live positions. The separate
compiler comparison below uses a different write fixture. Over 15
pairs, inserts and retractions rose **5.31%** and **5.15%**
on Rust 1.99.1 and **6.35%** and **5.06%** on Rust 1.100.1.

With three of 10,000 integers retracted on one key, the
point query took 1.736 ms against 1.801 ms on base. With three of five
tags retracted on each of 5,000 entities, the attribute scan took
20.320 ms against 20.455 ms. Among the five-tag cases the largest
increase was **4.52%**, for the scan with one tag retracted per entity.
After warming 4,000 other keys, repeated lookups of the churned key
took 3.9 µs against 585.7 µs on base.

#### Current point queries in µs (AC16)

The acceptance series used 65,536 facts per transaction chunk. Each read
timed one `execute` in an open write transaction and checked the answer
afterwards. The hot key went through 10,000 retraction/assertion pairs with
distinct values or alternating 0 and 1. Both sequences ended at 10,001,
the control key's fixed value in the same file. Each run alternated query
order over 51 calls per key. Staged changes shared a transaction. Pending
changes committed separately. Checkpointed reads followed a complete
lookup after reopen. `plus10` adds ten pending changes to that warm state.
The hot/control limit is 3×. The eight control deltas also count toward AC17.

| Values, state | Base hot | Base control | Branch hot | Branch control | Branch hot/control | Control Δ |
|---|---:|---:|---:|---:|---:|---:|
| distinct pending | 9343.18 [9296.47–9485.35] | 10.572 [10.530–10.850] | 3.536 [3.518–3.545] | 3.514 [3.507–3.527] | 1.006× | -66.76% |
| distinct staged | 10389.70 [10258.38–10701.59] | 11.827 [11.736–13.052] | 3.432 [3.379–3.448] | 3.387 [3.382–3.439] | 1.013× | -71.36% |
| distinct checkpointed | 1216.52 [1210.82–1218.19] | 13.736 [13.633–13.750] | 3.927 [3.637–4.005] | 15.013 [13.445–15.153] | 0.262× | +9.30% |
| distinct plus10 | 1234.84 [1229.36–1238.13] | 14.263 [14.252–14.459] | 3.923 [3.914–4.230] | 14.046 [14.014–15.378] | 0.279× | -1.52% |
| alternate pending | 7023.60 [6992.23–7293.19] | 8.990 [8.355–9.494] | 3.741 [3.727–3.765] | 3.703 [3.671–3.704] | 1.010× | -58.81% |
| alternate staged | 8106.14 [7966.06–8391.68] | 8.718 [7.952–9.178] | 3.789 [3.713–3.790] | 3.734 [3.684–3.748] | 1.015× | -57.17% |
| alternate checkpointed | 36.818 [36.095–36.950] | 14.486 [14.288–14.496] | 3.685 [3.662–3.800] | 15.096 [14.907–16.382] | 0.244× | +4.21% |
| alternate plus10 | 49.062 [48.767–49.404] | 14.892 [14.776–14.936] | 3.859 [3.841–3.884] | 15.094 [14.996–15.189] | 0.256× | +1.36% |

#### Other timings (AC17)

`single` has one value, `wide` has 10,000 entities with one value each and
`many` has 10,000 values on one key. A scan binds the attribute, an entity
scan binds the entity and a join matches values. Historical reads use
`:as-of` 1 for the updated key or 5,000 for `wide` and `many`, with all valid
times included.

`wal_open` includes replay. Each fresh copy was then checkpointed and
reopened for the first point read (`first`). Each `insert` or `retract` sample
covers one autocommit statement. `change` includes both statements and the
transaction boundaries. `small.stage` times only the two statements and
`small.first_read` includes deferred indexing of the staged facts.

| Workload | Unit | n/run | Base | Branch | Δ |
|---|---|---:|---:|---:|---:|
| single.pending | µs | 1001 | 2.554 [2.533–2.571] | 2.563 [2.531–2.633] | +0.35% |
| single.checkpointed | µs | 1001 | 2.826 [2.791–2.855] | 2.968 [2.925–3.011] | +5.02% |
| small.stage | µs | 1001 | 1.441 [1.440–1.456] | 1.487 [1.485–1.504] | +3.19% |
| small.first_read | µs | 1001 | 4.356 [4.339–4.389] | 3.697 [3.689–3.703] | -15.13% |
| distinct.change | µs | 10000 | 4.207 [4.120–15.776] | 4.070 [4.068–4.103] | -3.26% |
| distinct.pending.asof | ms | 31 | 1.197 [1.195–1.201] | 1.088 [1.081–1.092] | -9.10% |
| distinct.wal_open | ms | 11 | 55.894 [55.424–56.219] | 54.727 [54.613–55.184] | -2.09% |
| distinct.checkpoint | ms | 11 | 23.013 [21.932–23.203] | 21.447 [20.933–21.490] | -6.80% |
| distinct.first | ms | 11 | 1.332 [1.328–1.333] | 1.336 [1.328–1.369] | +0.31% |
| distinct.checkpointed.scan | ms | 31 | 1.217 [1.213–1.221] | 1.192 [1.188–1.197] | -2.03% |
| distinct.checkpointed.asof | ms | 31 | 1.087 [1.086–1.094] | 1.145 [1.085–1.149] | +5.38% |
| alternate.change | µs | 10000 | 4.196 [4.188–4.221] | 4.278 [4.266–4.287] | +1.95% |
| alternate.pending.asof | ms | 31 | 1.211 [1.202–1.215] | 1.132 [1.120–1.141] | -6.48% |
| alternate.wal_open | ms | 11 | 55.748 [55.527–56.249] | 54.016 [53.757–54.062] | -3.11% |
| alternate.checkpoint | ms | 11 | 24.258 [22.698–24.354] | 21.170 [21.039–21.558] | -12.73% |
| alternate.first | µs | 11 | 83.732 [82.837–84.145] | 84.913 [82.861–85.755] | +1.41% |
| alternate.checkpointed.scan | µs | 31 | 38.903 [38.320–39.141] | 39.497 [39.405–40.375] | +1.53% |
| alternate.checkpointed.asof | µs | 31 | 37.590 [37.373–37.713] | 37.783 [37.699–38.191] | +0.51% |
| wide.insert | µs | 10000 | 2.091 [2.064–2.134] | 2.158 [2.094–2.198] | +3.20% |
| wide.pending.point | µs | 501 | 3.067 [3.037–3.145] | 3.077 [3.056–3.111] | +0.33% |
| wide.pending.scan | ms | 31 | 2.324 [2.308–2.342] | 2.278 [2.251–2.323] | -1.96% |
| wide.pending.hist_scan | ms | 31 | 1.265 [1.257–1.287] | 1.265 [1.259–1.294] | +0.03% |
| wide.pending.hist_point | µs | 501 | 3.429 [3.365–3.537] | 3.501 [3.375–3.557] | +2.10% |
| wide.pending.join | ms | 51 | 3.108 [3.107–3.230] | 2.986 [2.972–3.018] | -3.94% |
| wide.wal_open | ms | 11 | 36.538 [36.492–36.777] | 35.634 [35.360–35.636] | -2.47% |
| wide.checkpoint | ms | 11 | 14.177 [13.928–14.210] | 13.817 [13.698–13.976] | -2.54% |
| wide.first | µs | 11 | 46.839 [44.418–49.163] | 46.022 [44.766–51.967] | -1.74% |
| wide.checkpointed.point | µs | 501 | 9.014 [8.987–9.055] | 9.232 [9.169–9.405] | +2.42% |
| wide.checkpointed.scan | ms | 31 | 3.674 [3.658–3.678] | 3.556 [3.551–3.566] | -3.21% |
| wide.checkpointed.hist_scan | ms | 31 | 2.134 [2.130–2.135] | 2.079 [2.072–2.080] | -2.55% |
| wide.checkpointed.hist_point | µs | 501 | 9.340 [9.280–9.360] | 9.503 [9.477–9.704] | +1.75% |
| wide.checkpointed.join | µs | 51 | 18.800 [18.599–19.133] | 19.255 [19.198–19.392] | +2.42% |
| wide.retract | µs | 10000 | 2.003 [1.986–2.034] | 2.074 [2.012–2.117] | +3.54% |
| many.insert | µs | 10000 | 2.181 [2.179–2.240] | 2.319 [2.244–2.364] | +6.33% |
| many.pending.point | ms | 31 | 2.155 [2.154–2.161] | 0.908 [0.904–0.948] | -57.88% |
| many.pending.scan | ms | 31 | 2.448 [2.422–2.450] | 1.181 [1.179–1.306] | -51.73% |
| many.pending.hist_scan | ms | 31 | 1.303 [1.292–1.318] | 0.760 [0.740–0.786] | -41.70% |
| many.pending.entity | ms | 31 | 2.794 [2.768–2.796] | 1.552 [1.535–1.554] | -44.44% |
| many.checkpointed.point | ms | 31 | 1.525 [1.478–1.527] | 1.432 [1.422–1.467] | -6.11% |
| many.checkpointed.scan | ms | 31 | 1.726 [1.711–1.737] | 1.643 [1.643–1.702] | -4.78% |
| many.checkpointed.hist_scan | ms | 31 | 1.142 [1.132–1.149] | 1.118 [1.109–1.123] | -2.13% |
| many.checkpointed.entity | ms | 31 | 1.968 [1.968–1.992] | 1.933 [1.919–1.980] | -1.78% |
| many.retract | µs | 10000 | 2.132 [2.126–2.139] | 2.231 [2.167–2.235] | +4.64% |

#### Checkpointed read follow-up (AC17)

The three-pair acceptance tables above retain the original results for
the batch-based scan rule. The follow-up repeats the three reads that
exceeded 5% in that series. Each comparison uses **15 new alternating
pairs** with its own runs of `c4a46fd51`. The same Rust 1.99.1 probe ran
the full workload in the original order. Only these three rows are
compared here. Values are **median [min–max] of run medians in ns**.

`81821f970` used the fixed allowance of two. “Before extraction” used
the batch-based allowance inside `Scan::next_batch`. “After extraction”
uses the same rule in a separate `Shadow::for_batch` function.

| Base | Comparison | Read | Calls/run | Base (ns) | Comparison (ns) | Δ |
|---|---|---|---:|---:|---:|---:|
| `c4a46fd51` | Before extraction | `distinct.checkpointed.control` | 51 | 13,782 [13,529–14,386] | 13,607 [13,363–15,195] | -1.27% |
| `c4a46fd51` | Before extraction | `distinct.checkpointed.asof` | 31 | 1,093,788 [1,067,905–1,137,174] | 1,088,579 [1,051,528–1,223,992] | -0.48% |
| `c4a46fd51` | Before extraction | `single.checkpointed` | 1001 | 2,815 [2,763–2,883] | 2,976 [2,927–3,075] | +5.72% |
| `c4a46fd51` | `81821f970` | `distinct.checkpointed.control` | 51 | 13,879 [13,681–14,165] | 13,530 [13,156–15,321] | -2.51% |
| `c4a46fd51` | `81821f970` | `distinct.checkpointed.asof` | 31 | 1,097,385 [1,092,454–1,114,556] | 1,083,343 [1,076,097–1,099,184] | -1.28% |
| `c4a46fd51` | `81821f970` | `single.checkpointed` | 1001 | 2,812 [2,756–2,906] | 2,866 [2,799–2,933] | +1.92% |
| `c4a46fd51` | After extraction | `distinct.checkpointed.control` | 51 | 13,963 [13,681–14,694] | 13,432 [13,086–13,635] | -3.80% |
| `c4a46fd51` | After extraction | `distinct.checkpointed.asof` | 31 | 1,109,296 [1,091,447–1,150,827] | 1,094,055 [1,082,049–1,115,446] | -1.37% |
| `c4a46fd51` | After extraction | `single.checkpointed` | 1001 | 2,808 [2,765–2,867] | 2,886 [2,834–2,952] | +2.78% |

Only the single lookup repeated a regression above 5% in the first
15-pair comparison. Its median rose from 2,866 ns at `81821f970` to
2,976 ns with the batch calculation inside `next_batch`. This one-row
query skips the calculation. Moving the multi-row setup to a non-inlined
helper reduced the compiled size of `next_batch` by 2,815 bytes in the
probe and brought the median back to 2,886 ns. The results suggest a
code generation effect. They do not identify a particular instruction
as the cause. The control and historical regressions from the original
three pairs did not repeat over 15 pairs.

#### Multi-row scan follow-up (AC17)

To check the extraction on larger batches, the retraction, replacement
and five-tag fixtures below ran again for three alternating pairs.
All 54 single-key cases stayed within 5%. One of the 25 five-tag cases
exceeded 5%, the scan with one tag retracted per entity. The five-tag
fixture also ran against `81821f970` for comparison.

| Tags retracted per entity | Build | Base (ms) | Build (ms) | Δ |
|---|---|---:|---:|---:|
| 1 | `81821f970` | 9.909 [9.864–9.933] | 10.331 [10.300–10.341] | +4.26% |
| 1 | After extraction | 9.824 [9.791–9.915] | 10.332 [10.305–10.351] | +5.17% |
| 3 | `81821f970` | 21.125 [21.110–21.174] | 24.911 [24.901–24.986] | +17.92% |
| 3 | After extraction | 21.006 [20.843–21.018] | 20.638 [20.615–20.732] | −1.75% |

For one retraction, the two branch medians differ by just 1 µs and the
ranges overlap. The shift across 5% reflects the lower base median in
the second comparison. With three retractions, the batch-based rule
avoids an exact pending probe for each checkpointed row.

#### Pending writes over checkpointed ranges (AC17)

The following probes time individual database `execute` calls. The scan
fixture has 10,000 checkpointed entities on one attribute and 10,000
checkpointed integer values on another entity's single key. `attr` returns
values across the first range and `both` returns entities and values.
On the second range, `entity` binds the entity alone and `point` binds both
the entity and attribute. Each run checks result counts on all 51 calls
and compares sorted values on the first and last calls outside the timer.

`clean` has no pending writes. `unrelated` adds a write elsewhere and
`added` then adds a new entity on the scanned attribute. After retracting
that value and checkpointing, the numbered states reassert that many
different triples in each range. After another checkpoint, `churn`
replaces one of the 10,000 values in 10,000 separate transactions,
ending at its original value. The Criterion group
`retired_value_lookup/attribute_scan` separately covers clean, unrelated,
new-entity and three-retraction cases.

| Workload | Unit | n/run | Base | Branch | Δ |
|---|---|---:|---:|---:|---:|
| clean.attr | ms | 51 | 1.431 [1.417–1.437] | 1.360 [1.355–1.361] | -4.97% |
| clean.both | ms | 51 | 3.577 [3.566–3.577] | 3.474 [3.473–3.494] | -2.86% |
| clean.entity | ms | 51 | 1.505 [1.502–1.508] | 1.435 [1.433–1.446] | -4.67% |
| clean.point | ms | 51 | 1.496 [1.490–1.503] | 1.424 [1.417–1.427] | -4.82% |
| unrelated.attr | ms | 51 | 1.502 [1.498–1.505] | 1.426 [1.424–1.435] | -5.04% |
| unrelated.both | ms | 51 | 3.649 [3.648–3.655] | 3.551 [3.548–3.552] | -2.67% |
| unrelated.entity | ms | 51 | 1.530 [1.521–1.540] | 1.450 [1.444–1.457] | -5.21% |
| unrelated.point | ms | 51 | 1.521 [1.507–1.522] | 1.430 [1.424–1.445] | -5.98% |
| added.attr | ms | 51 | 1.524 [1.521–1.529] | 1.441 [1.439–1.449] | -5.42% |
| added.both | ms | 51 | 3.656 [3.652–3.659] | 3.557 [3.551–3.568] | -2.71% |
| 3.attr | ms | 51 | 1.924 [1.905–1.925] | 1.857 [1.852–1.882] | -3.51% |
| 3.both | ms | 51 | 4.044 [4.034–4.045] | 3.963 [3.951–3.964] | -2.01% |
| 3.entity | ms | 51 | 1.888 [1.883–1.896] | 1.829 [1.824–1.835] | -3.13% |
| 3.point | ms | 51 | 1.859 [1.849–1.870] | 1.798 [1.792–1.806] | -3.29% |
| 17.attr | ms | 51 | 1.944 [1.937–1.947] | 1.884 [1.879–1.900] | -3.12% |
| 17.both | ms | 51 | 4.058 [4.057–4.070] | 3.979 [3.974–3.983] | -1.96% |
| 17.entity | ms | 51 | 1.922 [1.918–1.929] | 1.839 [1.838–1.850] | -4.33% |
| 17.point | ms | 51 | 1.885 [1.869–1.886] | 1.825 [1.821–1.831] | -3.16% |
| 2048.attr | ms | 51 | 4.709 [4.674–4.715] | 4.643 [4.556–4.810] | -1.39% |
| 2048.both | ms | 51 | 6.884 [6.883–6.909] | 6.808 [6.780–6.838] | -1.10% |
| 2048.entity | ms | 51 | 4.396 [4.340–4.438] | 4.090 [4.069–4.155] | -6.96% |
| 2048.point | ms | 51 | 4.349 [4.323–4.357] | 3.980 [3.975–4.002] | -8.47% |
| 10000.attr | ms | 51 | 16.391 [16.359–17.160] | 16.112 [15.730–16.584] | -1.70% |
| 10000.both | ms | 51 | 17.563 [17.239–17.934] | 16.623 [16.385–17.305] | -5.35% |
| 10000.entity | ms | 51 | 13.346 [13.186–13.501] | 11.859 [11.131–11.908] | -11.14% |
| 10000.point | ms | 51 | 12.167 [12.087–12.231] | 11.011 [10.712–11.165] | -9.50% |
| churn.entity | ms | 51 | 23.111 [22.821–23.803] | 3.951 [3.944–3.952] | -82.90% |
| churn.point | ms | 51 | 23.671 [23.292–23.720] | 1.835 [1.832–1.835] | -92.25% |

#### Additional scan and cache probes

`wide` here uses 20,000 checkpointed rows and selects a count, values or
both entities and values. Each `many` fixture has 5,000 checkpointed values
on one key, either integers or strings with a 300-byte common prefix. The
same-key write asserts integer 1 in both fixtures. The clean and unrelated
cases precede that write. These reads also count toward AC17.

The last three rows check admission at capacity (AC4–5). Each run warms
0, 2,000 or 4,000 other eligible keys once, then queries a key with 10,000
dead entries and one live value 51 times, including its first cold read
in the sample. The median reflects repeated reads.

| Workload | Unit | n/run | Base | Branch | Δ |
|---|---|---:|---:|---:|---:|
| wide count no-pending | ms | 15 | 2.783 [2.778–2.853] | 2.662 [2.645–2.670] | -4.35% |
| wide value no-pending | ms | 15 | 2.906 [2.898–2.927] | 2.772 [2.741–2.792] | -4.61% |
| wide both no-pending | ms | 15 | 7.696 [7.672–7.774] | 7.433 [7.371–7.470] | -3.41% |
| wide count unrelated-pending | ms | 15 | 2.917 [2.903–2.920] | 2.771 [2.760–2.775] | -4.99% |
| wide count 1-pending-on-attr | ms | 15 | 2.916 [2.912–2.924] | 2.781 [2.772–2.787] | -4.61% |
| wide value 1-pending-on-attr | ms | 15 | 2.995 [2.988–3.014] | 2.869 [2.849–2.889] | -4.22% |
| wide both 1-pending-on-attr | ms | 15 | 7.875 [7.859–7.900] | 7.582 [7.572–7.608] | -3.71% |
| many integer point count pending=none | µs | 31 | 782.70 [766.20–785.60] | 692.40 [690.40–692.40] | -11.54% |
| many integer point value pending=none | µs | 31 | 730.80 [730.50–731.60] | 703.20 [702.20–704.90] | -3.78% |
| many integer entity count pending=none | µs | 31 | 794.80 [789.90–796.10] | 694.90 [694.20–698.20] | -12.57% |
| many integer point count pending=unrelated | µs | 31 | 765.00 [714.70–784.20] | 692.70 [691.20–695.10] | -9.45% |
| many integer point value pending=unrelated | µs | 31 | 729.60 [729.40–731.20] | 703.60 [701.20–706.70] | -3.56% |
| many integer entity count pending=unrelated | µs | 31 | 792.30 [724.00–800.40] | 701.80 [699.30–727.50] | -11.42% |
| many integer point count pending=same key | µs | 31 | 926.80 [877.70–962.20] | 867.90 [858.70–870.40] | -6.36% |
| many integer point value pending=same key | µs | 31 | 901.40 [894.50–909.60] | 872.60 [867.70–878.50] | -3.20% |
| many integer entity count pending=same key | µs | 31 | 964.50 [891.40–977.30] | 872.40 [866.50–883.00] | -9.55% |
| many string point count pending=none | ms | 31 | 1.198 [1.196–1.202] | 1.149 [1.147–1.151] | -4.15% |
| many string point value pending=none | ms | 31 | 2.397 [2.388–2.416] | 2.340 [2.327–2.354] | -2.37% |
| many string entity count pending=none | ms | 31 | 1.227 [1.218–1.230] | 1.167 [1.165–1.173] | -4.87% |
| many string point count pending=unrelated | ms | 31 | 1.206 [1.205–1.211] | 1.160 [1.160–1.166] | -3.84% |
| many string point value pending=unrelated | ms | 31 | 2.395 [2.383–2.410] | 2.337 [2.330–2.339] | -2.45% |
| many string entity count pending=unrelated | ms | 31 | 1.227 [1.221–1.227] | 1.173 [1.165–1.173] | -4.41% |
| many string point count pending=same key | ms | 31 | 1.807 [1.806–1.821] | 1.774 [1.759–1.788] | -1.84% |
| many string point value pending=same key | ms | 31 | 3.017 [3.008–3.038] | 2.972 [2.965–2.978] | -1.50% |
| many string entity count pending=same key | ms | 31 | 1.809 [1.808–1.831] | 1.781 [1.776–1.787] | -1.56% |
| hot after 0 | µs | 51 | 579.60 [572.70–581.10] | 3.300 [3.200–3.300] | -99.43% |
| hot after 2000 | µs | 51 | 585.90 [577.20–587.50] | 3.900 [3.900–3.900] | -99.33% |
| hot after 4000 | µs | 51 | 585.70 [576.40–591.80] | 3.900 [3.800–4.100] | -99.33% |

#### Retractions and replacements on checkpointed keys (AC17)

One key holds 10,000 checkpointed values. The retraction cases use
integers or strings with a common 300-byte prefix. Each replacement
retracts one integer and adds a different integer. Point, entity and
attribute queries all return values. The last three rows repeat the
point query on smaller integer sets. Every call checks the row count
outside the timer.

| Workload | Unit | n/run | Base | Branch | Δ |
|---|---|---:|---:|---:|---:|
| integer retract 0 of 10000 tags point | ms | 21 | 1.350 [1.346–1.366] | 1.282 [1.278–1.291] | -5.04% |
| integer retract 0 of 10000 tags entity | ms | 21 | 1.417 [1.414–1.421] | 1.344 [1.342–1.353] | -5.15% |
| integer retract 0 of 10000 tags attr | ms | 21 | 1.421 [1.417–1.435] | 1.355 [1.354–1.355] | -4.64% |
| integer retract 1 of 10000 tags point | ms | 21 | 1.767 [1.753–1.790] | 1.688 [1.684–1.697] | -4.47% |
| integer retract 1 of 10000 tags entity | ms | 21 | 1.816 [1.804–1.829] | 1.737 [1.735–1.741] | -4.35% |
| integer retract 1 of 10000 tags attr | ms | 21 | 1.817 [1.798–1.819] | 1.741 [1.738–1.742] | -4.18% |
| integer retract 2 of 10000 tags point | ms | 21 | 1.801 [1.799–1.803] | 1.734 [1.732–1.738] | -3.72% |
| integer retract 2 of 10000 tags entity | ms | 21 | 1.828 [1.823–1.829] | 1.755 [1.754–1.756] | -3.99% |
| integer retract 2 of 10000 tags attr | ms | 21 | 1.825 [1.821–1.844] | 1.757 [1.756–1.760] | -3.73% |
| integer retract 3 of 10000 tags point | ms | 21 | 1.801 [1.800–1.807] | 1.736 [1.731–1.744] | -3.61% |
| integer retract 3 of 10000 tags entity | ms | 21 | 1.850 [1.842–1.850] | 1.777 [1.768–1.833] | -3.95% |
| integer retract 3 of 10000 tags attr | ms | 21 | 1.844 [1.835–1.849] | 1.778 [1.777–1.793] | -3.58% |
| integer retract 10 of 10000 tags point | ms | 21 | 1.827 [1.816–1.840] | 1.754 [1.742–1.768] | -4.00% |
| integer retract 10 of 10000 tags entity | ms | 21 | 1.864 [1.858–1.921] | 1.784 [1.781–1.808] | -4.29% |
| integer retract 10 of 10000 tags attr | ms | 21 | 1.873 [1.869–1.904] | 1.786 [1.785–1.805] | -4.64% |
| integer retract 100 of 10000 tags point | ms | 21 | 1.905 [1.865–1.942] | 1.812 [1.804–1.815] | -4.88% |
| integer retract 100 of 10000 tags entity | ms | 21 | 1.929 [1.910–1.939] | 1.843 [1.834–1.859] | -4.46% |
| integer retract 100 of 10000 tags attr | ms | 21 | 1.938 [1.932–1.941] | 1.829 [1.819–1.871] | -5.62% |
| string retract 0 of 10000 tags point | ms | 21 | 4.855 [4.816–4.887] | 4.676 [4.669–4.688] | -3.69% |
| string retract 0 of 10000 tags entity | ms | 21 | 4.854 [4.842–4.882] | 4.695 [4.685–4.706] | -3.28% |
| string retract 0 of 10000 tags attr | ms | 21 | 4.848 [4.839–4.888] | 4.686 [4.672–4.691] | -3.34% |
| string retract 1 of 10000 tags point | ms | 21 | 6.061 [6.038–6.064] | 5.988 [5.964–6.041] | -1.20% |
| string retract 1 of 10000 tags entity | ms | 21 | 6.081 [6.071–6.106] | 5.993 [5.990–6.023] | -1.45% |
| string retract 1 of 10000 tags attr | ms | 21 | 6.103 [6.096–6.103] | 5.996 [5.989–6.041] | -1.75% |
| string retract 2 of 10000 tags point | ms | 21 | 6.115 [6.079–6.129] | 5.993 [5.962–6.031] | -2.00% |
| string retract 2 of 10000 tags entity | ms | 21 | 6.127 [6.114–6.184] | 6.035 [5.986–6.056] | -1.50% |
| string retract 2 of 10000 tags attr | ms | 21 | 6.137 [6.130–6.162] | 6.001 [5.987–6.011] | -2.22% |
| string retract 3 of 10000 tags point | ms | 21 | 6.104 [6.097–6.169] | 6.004 [5.999–6.014] | -1.64% |
| string retract 3 of 10000 tags entity | ms | 21 | 6.160 [6.152–6.224] | 6.038 [6.030–6.049] | -1.98% |
| string retract 3 of 10000 tags attr | ms | 21 | 6.162 [6.119–6.169] | 6.046 [6.010–6.092] | -1.88% |
| string retract 10 of 10000 tags point | ms | 21 | 6.157 [6.131–6.180] | 6.052 [6.029–6.067] | -1.71% |
| string retract 10 of 10000 tags entity | ms | 21 | 6.186 [6.160–6.189] | 6.089 [6.066–6.098] | -1.57% |
| string retract 10 of 10000 tags attr | ms | 21 | 6.203 [6.191–6.250] | 6.075 [6.070–6.089] | -2.06% |
| string retract 100 of 10000 tags point | ms | 21 | 6.900 [6.895–6.929] | 6.798 [6.759–6.814] | -1.48% |
| string retract 100 of 10000 tags entity | ms | 21 | 6.959 [6.921–6.961] | 6.811 [6.802–6.854] | -2.13% |
| string retract 100 of 10000 tags attr | ms | 21 | 6.958 [6.952–6.976] | 6.852 [6.808–6.880] | -1.52% |
| integer replace 1 of 10000 tags point | ms | 21 | 1.807 [1.800–1.809] | 1.741 [1.732–1.743] | -3.65% |
| integer replace 1 of 10000 tags entity | ms | 21 | 1.854 [1.854–1.880] | 1.772 [1.762–1.793] | -4.42% |
| integer replace 1 of 10000 tags attr | ms | 21 | 1.864 [1.826–1.874] | 1.793 [1.790–1.796] | -3.81% |
| integer replace 2 of 10000 tags point | ms | 21 | 1.834 [1.820–1.843] | 1.749 [1.740–1.754] | -4.63% |
| integer replace 2 of 10000 tags entity | ms | 21 | 1.881 [1.859–1.897] | 1.812 [1.788–1.827] | -3.67% |
| integer replace 2 of 10000 tags attr | ms | 21 | 1.891 [1.875–1.902] | 1.795 [1.780–1.799] | -5.08% |
| integer replace 3 of 10000 tags point | ms | 21 | 1.842 [1.840–1.882] | 1.766 [1.761–1.771] | -4.13% |
| integer replace 3 of 10000 tags entity | ms | 21 | 1.888 [1.881–1.894] | 1.801 [1.790–1.812] | -4.61% |
| integer replace 3 of 10000 tags attr | ms | 21 | 1.873 [1.860–1.876] | 1.819 [1.780–1.826] | -2.88% |
| integer replace 10 of 10000 tags point | ms | 21 | 1.862 [1.853–1.867] | 1.794 [1.768–1.817] | -3.65% |
| integer replace 10 of 10000 tags entity | ms | 21 | 1.919 [1.919–1.952] | 1.817 [1.813–1.837] | -5.32% |
| integer replace 10 of 10000 tags attr | ms | 21 | 1.924 [1.896–1.967] | 1.811 [1.808–1.834] | -5.87% |
| integer replace 100 of 10000 tags point | ms | 21 | 1.974 [1.949–1.993] | 1.883 [1.877–1.890] | -4.61% |
| integer replace 100 of 10000 tags entity | ms | 21 | 2.013 [2.002–2.023] | 1.927 [1.902–1.931] | -4.27% |
| integer replace 100 of 10000 tags attr | ms | 21 | 2.010 [1.998–2.013] | 1.907 [1.895–1.933] | -5.12% |
| integer retract 3 of 20 tags point | µs | 501 | 8.500 [8.500–8.500] | 8.000 [7.900–8.000] | -5.88% |
| integer retract 3 of 100 tags point | µs | 501 | 22.500 [22.300–22.900] | 21.100 [21.100–21.300] | -6.22% |
| integer retract 3 of 1000 tags point | µs | 501 | 176.50 [176.00–176.80] | 170.20 [169.80–170.30] | -3.57% |

#### Five tags per entity (AC17)

Each of 5,000 entities has a type, a name and five integer tags. After
checkpointing, the probe adds an unrelated write, retracts one tag on
one entity, then retracts one and finally three tags per entity in total.
The joins match the type first and return all facts or just tags.
`scan-tags` returns tag values, `limit1` stops after the first and
`count-all` counts every fact, including the unrelated write.

| Workload | Unit | n/run | Base | Branch | Δ |
|---|---|---:|---:|---:|---:|
| clean join-entity | ms | 21 | 52.358 [50.594–52.896] | 51.780 [51.198–51.854] | -1.10% |
| clean join-tags | ms | 21 | 46.182 [45.073–46.391] | 45.883 [45.536–46.180] | -0.65% |
| clean scan-tags | ms | 21 | 3.812 [3.736–3.878] | 3.658 [3.638–3.659] | -4.04% |
| clean limit1 | µs | 201 | 137.60 [133.70–141.10] | 129.70 [127.90–130.10] | -5.74% |
| clean count-all | ms | 11 | 7.581 [7.320–7.594] | 7.339 [7.262–7.434] | -3.19% |
| unrelated join-entity | ms | 21 | 53.165 [52.427–53.384] | 52.778 [52.069–53.100] | -0.73% |
| unrelated join-tags | ms | 21 | 46.997 [45.981–47.009] | 46.769 [46.113–46.963] | -0.49% |
| unrelated scan-tags | ms | 21 | 3.826 [3.783–3.842] | 3.647 [3.626–3.655] | -4.68% |
| unrelated limit1 | µs | 201 | 138.90 [134.90–140.90] | 129.30 [128.80–130.40] | -6.91% |
| unrelated count-all | ms | 11 | 7.525 [7.414–7.613] | 7.346 [7.295–7.369] | -2.38% |
| one join-entity | ms | 21 | 53.876 [52.446–55.060] | 52.834 [52.448–53.061] | -1.93% |
| one join-tags | ms | 21 | 46.847 [46.007–47.281] | 46.640 [46.356–46.925] | -0.44% |
| one scan-tags | ms | 21 | 4.655 [4.603–4.712] | 4.505 [4.504–4.513] | -3.22% |
| one limit1 | µs | 201 | 171.90 [168.50–176.40] | 165.00 [164.40–166.10] | -4.01% |
| one count-all | ms | 11 | 8.790 [8.718–8.841] | 8.628 [8.571–8.629] | -1.84% |
| 1 of 5 join-entity | ms | 21 | 60.120 [59.182–60.239] | 61.663 [60.957–62.031] | +2.57% |
| 1 of 5 join-tags | ms | 21 | 52.824 [52.139–53.129] | 50.720 [50.417–51.137] | -3.98% |
| 1 of 5 scan-tags | ms | 21 | 9.638 [9.492–9.711] | 10.074 [10.031–10.211] | +4.52% |
| 1 of 5 limit1 | ms | 201 | 4.969 [4.897–4.975] | 4.947 [4.878–4.982] | -0.43% |
| 1 of 5 count-all | ms | 11 | 13.538 [13.400–13.686] | 13.484 [13.440–13.567] | -0.40% |
| 3 of 5 join-entity | ms | 21 | 65.816 [65.350–66.824] | 66.512 [65.263–66.709] | +1.06% |
| 3 of 5 join-tags | ms | 21 | 60.652 [59.895–60.902] | 56.208 [56.083–56.757] | -7.33% |
| 3 of 5 scan-tags | ms | 21 | 20.455 [20.316–20.707] | 20.320 [19.992–20.495] | -0.66% |
| 3 of 5 limit1 | ms | 201 | 15.088 [14.822–15.180] | 14.982 [14.845–14.983] | -0.71% |
| 3 of 5 count-all | ms | 11 | 24.081 [24.060–24.257] | 24.926 [24.478–25.083] | +3.51% |

#### Write costs by compiler (AC17)

This separate check used 15 alternating pairs per compiler, with 10,000
samples per operation in each run. The many-value case inserts distinct
integers on one key and then retracts them. The distinct case alternates
retracting the previous value and asserting its successor. The small
transaction stages two attributes on a fresh entity and times commit
separately. These fixtures use keyword entities and the default transaction
chunk size. Each compiler has its own base measurement.

| Workload | Unit | n/run | Base | Branch | Δ |
|---|---|---:|---:|---:|---:|
| 1.99.1 many.insert | µs | 10000 | 1.677 [1.656–1.739] | 1.766 [1.718–1.837] | +5.31% |
| 1.99.1 many.retract | µs | 10000 | 1.709 [1.683–1.746] | 1.797 [1.756–1.915] | +5.15% |
| 1.99.1 distinct.retract | µs | 10000 | 1.825 [1.792–1.905] | 1.871 [1.823–1.961] | +2.52% |
| 1.99.1 distinct.insert | µs | 10000 | 1.833 [1.812–1.906] | 1.858 [1.832–1.967] | +1.36% |
| 1.99.1 small.stage | µs | 10000 | 1.491 [1.448–1.548] | 1.540 [1.513–1.590] | +3.29% |
| 1.99.1 small.commit | µs | 10000 | 2.091 [2.051–2.153] | 2.028 [1.981–2.343] | -3.01% |
| 1.100.1 many.insert | µs | 10000 | 1.654 [1.636–1.721] | 1.759 [1.734–1.854] | +6.35% |
| 1.100.1 many.retract | µs | 10000 | 1.660 [1.651–1.686] | 1.744 [1.724–1.807] | +5.06% |
| 1.100.1 distinct.retract | µs | 10000 | 1.782 [1.752–1.842] | 1.839 [1.812–1.944] | +3.20% |
| 1.100.1 distinct.insert | µs | 10000 | 1.800 [1.770–1.853] | 1.852 [1.822–1.942] | +2.89% |
| 1.100.1 small.stage | µs | 10000 | 1.451 [1.411–1.481] | 1.504 [1.483–1.571] | +3.65% |
| 1.100.1 small.commit | µs | 10000 | 1.938 [1.909–1.981] | 1.895 [1.870–2.004] | -2.22% |

#### Live heap bytes per pending fact (AC18)

Each run measured the change in live bytes requested from the Rust allocator
across the writes, divided by the number of committed pending facts. This
excludes allocator rounding, process overhead and file sizes.

| Shape | Facts | Base | Branch | Δ |
|---|---:|---:|---:|---:|
| distinct | 20000 | 796.3824 [796.3824–796.3824] | 664.1375 [664.1375–664.1375] | -16.61% |
| alternate | 20000 | 796.3824 [796.3824–796.3824] | 619.5074 [619.5074–619.5074] | -22.21% |
| wide | 10000 | 796.5088 [796.5088–796.5088] | 722.0045 [722.0045–722.0045] | -9.35% |
| many | 10000 | 796.5088 [796.5088–796.5088] | 749.8929 [749.8929–749.8929] | -5.85% |

## Nightly JVM and WASI benchmarks (#858, unreleased)

The core workflow runs 14 JVM cases with Temurin 17.0.17+10 and three WASI
cases with Wasmtime 49.0.2 on Ubuntu 24.04. Each job checks exact results,
reports medians from its raw samples, and records which inputs and artifacts
it used. See [binding benchmarks](BINDING_BENCHMARKS.md) for what is timed and
how the Java adapter works. The adapter is merged in `minigraf-java`
(`0a2d4d657`). Both jobs reported results on their first scheduled 3.x run.
None of the iOS simulator or Android emulator cases met the qualification
criteria, so the workflow does not run mobile benchmarks
([report](benchmarks/858-mobile-qualification/REPORT.md)). Bencher holds the
nightly timings and a separate history for each runtime.

## Failure cases (#843, unreleased)

The [X08 map](benchmarks/843-failure-correctness/README.md) lists correctness
tests for invalid bounds, windows and bind values; callback errors; exhaustion;
corrupt pages; retries on a failed handle; refusal of v1–v6 files; and replay of
a large single WAL entry. These are not nightly benchmarks. C08 measures
successful index rebuilding for a fixture with a damaged AVET root, and C30 measures
successful rollback after one specified failure. Neither measures how long it
takes to return the error.

## Semantic permutations and control limits (#842, unreleased)

The [X07 map](benchmarks/842-semantic-permutations/README.md) assigns
numeric, bind, cross-kind join and forced-planner permutations to correctness
tests rather than nightly IDs. Hash-control ratios include a broader scan, and
literal/dynamic keyword ratios include binding and clone work: neither is an
isolated optimization measurement.

## Manual shape sweeps (#841, unreleased)

The [shape and retention report](benchmarks/841-shape-sweeps/README.md) records
native sort/window, wider-set, sparse/repeated-reference, recursive-control and
sustained-reader experiments. It separates query latency, process RSS,
query-meter observations and quarantine/reuse state, retaining rejected inputs
and capped attempts. Its finite selection and attribution limits do not expand
nightly coverage or establish universal memory bounds.

## Manual v7-to-v8 migration (#838, unreleased)

The [manual migration report](benchmarks/838-migration/README.md) retains frozen
v7 fixtures, native timings through 200k facts and Chromium/Firefox/WebKit timings
through 20k facts. Migration, nonmigrating read-only open, v8 reopen and bounded
post-migration cursor churn are separate operations. The report records the
larger browser exclusions; it adds no nightly coverage or sustained-reader bound.

## Nightly chunk-boundary transactions (#776 P09, unreleased)

Seven `insert_file/chunked/` cases cover G10 using the default 65,536-fact
transaction chunk size, with file-backed databases and automatic WAL checkpoints
disabled. The existing `insert_file` job's `^insert_file/` filter selects all
seven on v3; main's checkout has no new cases and keeps its existing selection.

| ID suffix under `insert_file/chunked/` | Measured operation |
|---|---|
| `execute/{65535,65537}` | Parse and execute one assertion statement, including WAL/fsync below the boundary or chunk writes and checkpoint commit above it |
| `retract/{65535,65537}` | Parse and execute one retraction statement against a fully checkpointed source with the same number of live facts |
| `write_tx/{65535,65537}` | Begin, execute two individually small statements and commit; their combined staged count crosses the boundary only at 65,537, and the second statement replaces one earlier triple's valid-time window |
| `statement_rollback/65537` | Stage a marker, reject a 65,537-fact statement with cross-chunk API-011, accept another marker and commit the surviving statements |

Each iteration starts from a fresh file handle. Commands, empty-file creation,
retraction template construction/copy/fsync/open, and handle/directory teardown
are outside timing (`iter_batched_ref`, one input per iteration). Retraction
templates and commands are initialized lazily on the first selected callback
and cached across warm-up/sample callbacks, never during ID enumeration.
Untimed preflights run once per case and check live results, transaction counts and
WAL presence to distinguish the small WAL path from the large checkpoint path;
they also check retraction history, window replacement and rollback survival.
The write-transaction sizes count submitted facts, including the replacement,
so they leave 65,534 / 65,536 live values. The rollback conflict is the last fact
of the second chunk; it measures undo after writes, rather than parse failure.

Reserve **5–20 additional job-minutes**, pending serial phase-B Actions timing.
Ten flat samples, one second of warm-up and a three-second measurement target
per case keep the selection small; file writes/fsync and untimed setup can
exceed those targets. No million-fact iteration or custom chunk-size/test-hooks
target is added. No timing evidence has been collected for these new cases.

Untimed local execution (private build directory):

```bash
CARGO_TARGET_DIR="$PWD/target/p09" cargo bench --bench minigraf_bench --no-run
CARGO_TARGET_DIR="$PWD/target/p09" cargo bench --bench minigraf_bench -- --test '^insert_file/chunked/'
```

## Certified ordered aggregates (#781, unreleased)

[Measurements and reproduction](benchmarks/781-ordered-aggregate.md) cover
sum/avg, scalar extrema, integer distinct sums and safe effective grouping
tuples after #789. Fixed-group Aggregate peaks remain 480–1,200 bytes from
100K to 10M facts, compared with 285–755 MB for forced full-input evaluation.
Separate growing distinct controls retain linear state. At 10M facts, the
bounded full drains improve by 17.4–31.2% and limit-10 queries take 0.60–0.81 ms.
Small grouped point queries instead pay about 176–188 µs of proof startup work.
The release binary remains below the unchanged 1,263,616-byte cap.

## Literal keyword/ref expression equality (#774, unreleased)

On 2026-10-29, caching expression literal resolutions reduced the measured
`=` / `!=` keyword/ref queries by **9.0–11.0%** at 100K and 1M facts, in both
operand orders. Four paired runs per shape swapped sockets between baseline
`5f8073250` and the change. The [report and raw results](benchmarks/774-expression-keywords.md)
include the initial measurements, UUID-keyword controls, point/scan/join guards,
a focused repeat of noisy point timings, and the scope of the improvement.

## Selective in-memory ancestors (#723, unreleased)

**Date**: 2026-10-29 · **Baseline**: `v3` at `756ffea20`. Both revisions
used the same dependency lockfile and the existing `bench` profile. Prebuilt
Criterion executables ran sequentially on the idle bench machine, pinned
to the same NUMA node, with 10 samples, 3 seconds of warm-up and 5 seconds
of requested measurement time. Builds and tests finished before timing.
The estimates below are Criterion's fitted per-query times, not individual
query percentiles.

| Workload | Baseline | Change |
|---|---:|---:|
| `recursion/ancestors/w10_d4` | 15.049 ms | 0.297 ms |
| same ancestors, second pair | 14.487 ms | 0.286 ms |
| `recursion/chain/depth_10` | 0.522 ms | 0.542 ms |
| `recursion/chain/depth_100` | 21.515 ms | 21.651 ms |
| `recursion/fanout/w10_d3` | 19.663 ms | 19.817 ms |

The ancestor query is about 50 times faster in both pairs. Criterion found
no significant change for the depth-100 chain or fanout. The depth-10 chain
regressed by about 4% (Criterion's mean-change estimate); the added planning
and selection work is visible on this small query. General value joins
retain their existing behavior. Populated committed generations continue
to use AVET probes; this optimization targets eligible positive
three-pattern recursive bodies with small derived demand and preserves the
original value-head binding.

The regression test returns three ancestors in a 1,999-edge tree with a
128 KiB query budget, including a staged edge replacement. The baseline
fails with `QRY-012` while building the pending value map. No persistent
value index or write-time cost is added.

Release size with the same toolchain and lockfile: baseline 1,258,712 bytes,
change 1,261,432 bytes (+2,720). The maintainer approved raising the v3 gate
from 1,230 to 1,234 KiB (1,263,616 bytes), leaving 2,184 bytes of headroom.
The budget and its rationale are recorded in PHILOSOPHY.md §4.

Reproduce with `cargo bench --bench minigraf_bench -- '^recursion/'` on each
revision. For an isolated timed phase, build with `--no-run` first and invoke
the resulting benchmark executable with `'^recursion/' --bench` under the
same CPU/memory affinity. The [raw Criterion output](benchmarks/723-recursive-joins.txt)
contains both ancestor pairs and the control shapes.

## Bounded recursive entity probes (#672, unreleased)

**Date**: 2026-10-28 · **Baseline**: `v3` at `d0ad89c1d` · **Machine**:
Intel Xeon E5-2696 v4, 88 logical CPUs, Rust 1.99.1. Baseline and change used
the same bench machine and fixture, with no other benchmark running. The
ignored 5M acceptance test ran once on the baseline and twice on the change
with `--profile bench`:

| Workload | Baseline | Change |
|---|---:|---:|
| `reach_5m`: 4,882,500 rows, 62 rounds | 302.66 s | 74.40 / 70.91 s (4.1–4.3× faster) |
| Added peak RSS per derived fact | 172 bytes | 172 / 165 bytes |

The 1M-fact [performance envelope](#performance-envelope-v300-394) used
`--profile envelope`. Four recursive pairs ran sequentially, alternating
baseline/change order. The table gives the mean of the four p50s; each
recursive process warmed three queries and timed five. The point shape has
three pairs. The [raw results](benchmarks/672-recursive-probes.jsonl) include
each process's peak RSS and row count.

| Shape | Baseline p50 | Change p50 | Difference |
|---|---:|---:|---:|
| `recursive`, 888,885 rows | 2,808.89 ms | 2,761.06 ms | -1.7% |
| `point_entity`, 1 row | 17.87 µs | 17.86 µs | within run-to-run noise |

The recursive shape's process peak RSS varied: the change was lower in the
first two pairs (360,080 → 358,948 KiB and 353,880 → 352,212 KiB) and higher
in the later two (338,916 → 351,808 KiB and 340,864 → 350,156 KiB). It does
not establish a memory improvement for this shape. The point query did not
use the new rule-query cache; its latency remains around 18 µs. The small
envelope latency delta is a direction check rather than a stable estimate of
speedup. The 5M test supplies the larger repeated-probe workload and its
query-specific added-RSS measurement.

To reproduce, build both revisions with `cargo build --profile envelope
--example perf_envelope`, build one 1M fixture with `perf_envelope __build`,
then run each executable with `__query fixture-1m.graph 11 8 60` for recursion
and `__query fixture-1m.graph 0 2 60` for the point lookup. The 5M command is
`cargo test --profile bench --test recursive_acceptance_test -- --ignored
--nocapture`. Builds and fixture creation are outside the timed phase.

## Partition-at-a-time windows (#641, slice 3, unreleased)

**Date**: 2026-10-28 · **Parent**: slice 2 at `e6670c82d` · **Change**: #641,
third slice. The [build manifest](benchmarks/641-partition-windows-build.json)
records the exact source fingerprint, matched parent/new library hashes,
compiler, lockfile, probe and fixture-builder hashes, and release size.

The snapshot resolver can prove adjacency for one nonconstant partition key
shared by all built-in windows of a plain query. It prefers an existing entity
prefix; otherwise a numeric/Boolean or uniform Ref/Keyword value prefix can
qualify. DICT order proves adjacency only, never semantic Sort or Aggregate
order. Pending/staged records in the captured source range, aggregate queries,
unpartitioned or incompatible windows, callbacks and `collect-set` keep the
full-input strategy. No public syntax or setting changes.

Each certified partition uses the existing evaluator for its own ordering,
peers, frames and neighbors. The operator retains one partition and a charged
lookahead batch, and coalesces completed partitions into bounded passing output
batches. It stops at an already-read child-batch boundary when output is ready,
so a small limit does not pull more input merely to complete an unneeded later
partition. A surrounding Sort/Distinct can still dominate memory. Row order
across physical plans requires final query `:order-by`.

### Protocol and fixed partitions

All builds, tests and measurements ran on the designated bench machine. The
immutable group fixtures from slice 2 contain exactly N committed facts: entity
UUID i+1 has integer `:group floor(i/16)` for fixed groups, or group zero for one
growing partition. Fixture construction runs separately from query timing/RSS.
The [window probe](../scripts/input_order_window_probe.rs) is linked unchanged
against both frozen libraries with the envelope opt-level-3/frame-pointer flags,
a 256 KiB worker stack, one warmup and at least three timed cursor drains per
process. Open/thread creation are outside query timing. Each drain checks every
entity, group value and partition row number, not just row count.

Six idle-machine A/B process rounds alternate execution order and CPU/memory
NUMA binding. Results below are medians of six process medians; all raw records
retain each process's minimum/median/maximum, repeat count and peak RSS.
`value` partitions by `?g` (16 rows), `entity` by `?e` (one row). Both use
`(row-number :over (... :order-by ?e))`, project `?e ?g` before the window
column, and read `[?e :group ?g]`. Limited shapes add `:limit 10` without a final
Sort; the full query strings are in the records.

| Shape | Facts | Parent ms | Partitioned ms | Time change | New peak RSS KiB |
|---|---:|---:|---:|---:|---:|
| `value` | 100k | 244.509 | 243.214 | -0.53% | 5,484 |
| `value` | 1m | 2989.030 | 2497.180 | -16.46% | 5,604 |
| `value` | 10m | 33536.737 | 25958.366 | -22.60% | 5,588 |
| `entity` | 100k | 247.649 | 255.748 | +3.27% | 5,408 |
| `entity` | 1m | 2971.102 | 2641.718 | -11.09% | 5,520 |
| `entity` | 10m | 33461.808 | 27378.896 | -18.18% | 5,680 |
| `value_limit` | 100k | 218.354 | 2.066 | -99.05% | 3,996 |
| `value_limit` | 1m | 2563.673 | 2.131 | -99.92% | 3,992 |
| `value_limit` | 10m | 28386.299 | 2.212 | -99.99% | 4,044 |
| `entity_limit` | 100k | 217.361 | 2.073 | -99.05% | 3,944 |
| `entity_limit` | 1m | 2559.089 | 2.146 | -99.92% | 3,900 |
| `entity_limit` | 10m | 28347.589 | 2.235 | -99.99% | 3,952 |

The bounded limit 10M/100K time ratios are **1.071** (value) and **1.078** (entity), both within the 2x gate. The largest new 10M RSS increase over 100K across all four shapes is **272 KiB**, within the 16 MiB allowance. All [252 window records](benchmarks/641-partition-windows.jsonl) are retained.

### Retained state and growing controls

| Shape | Window peak bytes (all scales) | IdSpace peak bytes (all scales) | Max partition rows | Limited input rows |
|---|---:|---:|---:|---:|
| `value` | 52,464 | 81,920 | 16 | full drain |
| `value_limit` | 52,464 | 1,280 | 16 | 1,024 |
| `entity` | 49,464 | 81,920 | 1 | full drain |
| `entity_limit` | 49,464 | 800 | 1 | 1,024 |

All [18 memory records](benchmarks/641-partition-windows-meter.jsonl) are retained. Both fixed-partition peaks are exactly flat from 100K to 10M, within the 100K peak plus two charged input batches (**98,464 bytes**, computed with the fixture’s cell/row helpers). A single growing partition instead reaches **200 × N + 32 Window bytes**, including with a limit, while IdSpace remains **81,920 bytes**. Finishing the first partition still requires all N rows; that is a linear control, not a bounded-limit claim.

Input lookahead, keys, kept-cell entries, named values and result columns are
charged while retained. Shared payload estimates follow the existing
conservative per-entry accounting when both lookahead and kept copies exist;
passing output batches follow existing uncharged accounting. DICT ids remain
valid under the pin while transient lookup maps are evicted at internal input
batch and result-conversion boundaries. Provisional ids survive eviction.
A separate reference-heavy `?e`/`lag ?e`/`lead ?e` regression bounds lookups by
three output reference columns per 1,024-row batch; disabling result-conversion
eviction makes that regression fail. Window and IdSpace peaks are traced
separately in test builds, with no production instrumentation.

| Shape | Facts | Parent ms | Partitioned ms | Time change | New peak RSS KiB |
|---|---:|---:|---:|---:|---:|
| `growing_value` | 100k | 247.919 | 266.611 | +7.54% | 34,896 |
| `growing_value` | 1m | 3006.784 | 2935.370 | -2.38% | 313,072 |
| `growing_value` | 10m | 33637.928 | 33139.746 | -1.48% | 2,897,984 |
| `growing_value_limit` | 100k | 216.650 | 203.653 | -6.00% | 35,064 |
| `growing_value_limit` | 1m | 2580.660 | 2190.145 | -15.13% | 319,284 |
| `growing_value_limit` | 10m | 28506.157 | 23415.299 | -17.86% | 2,897,296 |
| `unpartitioned_control` | 100k | 244.699 | 245.854 | +0.47% | 43,572 |
| `unpartitioned_control` | 1m | 2983.375 | 2976.743 | -0.22% | 444,780 |
| `unpartitioned_control` | 10m | 33287.533 | 33508.387 | +0.66% | 3,715,432 |

A limit can avoid unread later input and its I/O/allocation errors. Coalescing
can still encounter an error while gathering one output batch after completing
some partitions. Built-in window pipelines contain no user callbacks or
fallible aggregate validation whose later data error would be hidden.

### Existing guards and selective startup

All 12 exact #379 history guards pass: time deltas **-2.17% to +0.49%**, within the +5% gate. Ordinary envelope points range from **-2.31% to +0.61%**. Existing ordered limit/offset cases range from **-1.66% to +1.99%**, and other controls from **-1.49% to +3.37%**. All [360 envelope/control records](benchmarks/641-partition-windows-guards.jsonl) and [144 history records](benchmarks/641-partition-windows-history.jsonl) are retained.

| Startup workload | Facts | Parent µs | Partitioned µs | Added µs |
|---|---:|---:|---:|---:|
| `value_window_point` | 100k | 24.139 | 136.399 | +112.261 |
| `value_window_point` | 1m | 23.355 | 121.472 | +98.117 |
| `value_window_point` | 10m | 23.604 | 124.117 | +100.514 |
| `unpartitioned_window_point` | 100k | 23.471 | 23.123 | -0.347 |
| `unpartitioned_window_point` | 1m | 23.610 | 23.769 | +0.159 |
| `unpartitioned_window_point` | 10m | 23.683 | 23.733 | +0.050 |

The [72 startup records](benchmarks/641-partition-windows-startup.jsonl) use the unchanged guard probe (three warmups, at least five timed drains, six balanced process rounds). Both queries read `[:pM :age ?a]` and project `?a` plus row-number ordered by `?a`; only the value-partition case adds `:partition-by ?a`. M is the midpoint entity. The source remains selective EAVT.

No ordinary query without an applicable demand performs proof reads. Entity
partition certification needs no optional value-kind seeks. A newly eligible
selective value-partition window still pays eight whole-attribute proof seeks;
there is no cost-based strategy selection. The startup records report that
cost separately from existing point guards and unpartitioned-window controls.

### Validation and reproduction

The full default suite passes **1,972 tests** (17 ignored), test-hooks **2,005** (18 ignored), WASI **1,182** (seven ignored), and Firefox **61**. The committed-reader window fixture runs on both portable targets. Strict native/browser/WASI clippy, the WASI release build and unchanged branch-coverage floors pass (**95.44%** lines / **86.50%** branches). Golden-file/migration/fault-injection checks and frozen answer comparisons pass. The final focused window and doc-test reruns also pass.

The initial native release binary exceeded the unchanged 1,259,520-byte cap.
Sharing the identical stable transaction-order sort across legacy-open paths,
and stable clause-cost sorting across ascending/descending call sites, brings
the final binary to **1,258,040 bytes**. Equal-key order, flags, dependencies,
public API, file/WAL formats and frozen answers remain unchanged.

Build the [group fixture](../scripts/input_order_group_fixture.rs) with the
parent library, and link the same window probe against both matched libraries
using the slice-1 rustc/envelope recipe. For example:

```sh
group_fixture fixed.graph 100000 16
window_probe fixed.graph '(query [:find ?e ?g (row-number :over (:partition-by ?g :order-by ?e)) :where [?e :group ?g] :limit 10])' 10 16 16
```

Use `:partition-by ?e` and final probe argument 1 for one-row entity
partitions. Use fixture group size N and final probe argument N for the growing
partition, or omit `:partition-by` with final probe argument N for its
unpartitioned control. Alternate bindings/order over six rounds.

All sixteen Criterion IDs execute with
`cargo bench --bench minigraf_bench -- '^query/partition_windows/' --test`:
`query/partition_windows/{value,entity,value_limit,entity_limit}/{1k,10k,100k,1m}`.
They use committed one-row partitions, with value/entity certificates and
full/limited drains. The existing nightly `^query/` route selects every new ID
(#776). Scheduled Bencher history becomes available after merge; none is
claimed here.

## One-group count and distinct count (#641, slice 2, unreleased)

**Date**: 2026-10-28 · **Parent**: slice 1 at `366f662df` · **Change**: #641,
second slice. The [build manifest](benchmarks/641-ordered-groups-build.json)
records the matched library, source, dependency-lock and probe fingerprints.
Both libraries use opt-level 3 (`--profile envelope`), frame pointers and Rust
1.99.1. The final appended native cache regression leaves the production library
byte-identical to the measured build.

Six balanced rounds run on an idle bench, with CPU and memory bound together
and the nodes and execution order swapped each round. Each query has its own
process and a 256 KiB worker stack. One warmup precedes 3–20,000 timed drains
within a one-second budget (at least three for slow queries). Tables report the
median of six process medians and the maximum of six process RSS peaks. Open and
fixture construction are outside timing; fixtures are prebuilt and read-only.
The existing envelope/history guards use their unchanged probe (three warmups,
at least five timed drains per process). All six process samples per case are retained, including each median, range
and run count.

The group fixture has exactly N committed facts: one integer `:group` per UUID
entity, `floor(i / 16)` for fixed groups. There are 6,250 / 62,500 / 625,000 groups
at 100K / 1M / 10M rows, each of size 16. Counts read `?e`; distinct counts read
its distinct entity ids. Each group-fixture probe checks the ordered group key and aggregate
value, as well as row count. The materialized `sum-distinct` control binds the
constant 1 and sums its distinct value per group, checking a result of 1.

| Committed rows | Count full drain, ms (parent → change) | Distinct full drain, ms | Count limit 10, ms | Distinct limit 10, ms |
|---:|---:|---:|---:|---:|
| 100K | 50.395 → 48.880 | 63.671 → 60.007 | 48.157 → 0.652 | 60.922 → 0.762 |
| 1M | 555.213 → 484.644 | 753.668 → 597.925 | 520.168 → 0.645 | 713.856 → 0.755 |
| 10M | 7,397.820 → 4,925.882 | 10,111.836 → 6,042.124 | 6,951.004 → 0.644 | 9,522.604 → 0.758 |

| Committed rows | Count full RSS, KiB (parent → change) | Distinct full RSS, KiB | Count limit RSS, KiB | Distinct limit RSS, KiB |
|---:|---:|---:|---:|---:|
| 100K | 10,080 → 5,072 | 13,416 → 5,052 | 9,912 → 3,840 | 13,460 → 3,816 |
| 1M | 59,664 → 5,040 | 87,888 → 5,008 | 56,648 → 3,848 | 87,972 → 3,812 |
| 10M | 500,376 → 5,188 | 904,552 → 5,204 | 506,456 → 3,816 | 894,320 → 3,860 |

The bounded limit 10M/100K time ratios are **0.988** and **0.994**, below the 2x gate. Across the four fixed-group shapes, the largest 10M RSS increase over 100K is **152 KiB**, within the 16 MiB allowance. At 10M, full-drain count is **33.41%** faster and distinct count **40.25%** faster. All [252 grouped records](benchmarks/641-ordered-groups.jsonl) are retained.

### Holder and early-stop gates

| Committed rows | Count peak | Distinct-count peak | Active groups | Scan rows, limit 10 |
|---:|---:|---:|---:|---:|
| 100K | 480 B | 1,120 B | 1 | 1,024 |
| 1M | 480 B | 1,120 B | 1 | 1,024 |
| 10M | 480 B | 1,120 B | 1 | 1,024 |

These are query-meter peaks, including IdSpace, from the
[24 diagnostic records](benchmarks/641-ordered-groups-meter.jsonl). Both count
modes release every completed group and retain no finished-results list. Zero
peak growth fits the 100K baseline plus two charged batches; the test computes
that allowance from `Batch`, `Vec<Cell>` and `cell_bytes` for the fixture's two
columns, rather than a guessed byte count. The requested groups contain 160 rows;
1,024 reads fit 160 + `BATCH_ROWS`. A probe-join regression checks the same bound
at Aggregate's input (the join may also hold an outer batch).

Input and output batches that pass within one operator pull follow the engine's
existing uncharged-batch convention. No batch is retained between calls by the
ordered Aggregate. The active group, distinct members, finish scratch and a
result row until it moves into the passing output batch remain charged. Internal
child-batch boundaries evict DICT lookup caches even when one group spans many
pulls; a targeted regression fails when that eviction is disabled.

### A single growing group

| Committed rows | Count peak | Distinct-count peak |
|---:|---:|---:|
| 100K | 480 B | 4,000,480 B |
| 1M | 480 B | 40,000,480 B |
| 10M | 480 B | 400,000,480 B |

The linear distinct-member control is expected. A limit cannot finish this one
group before it has read every member. Other holders, provisional ids and final
sorting can still dominate query memory; mixed integer/float grouping keeps its
numeric Sort, and fallible aggregates retain full-input validation.

| Committed rows | One-group count, ms (parent → change) | One-group distinct count, ms | Materialized sum-distinct control, ms |
|---:|---:|---:|---:|
| 100K | 39.487 → 44.752 | 53.622 → 58.114 | 61.088 → 62.489 |
| 1M | 401.147 → 447.729 | 639.518 → 674.656 | 679.843 → 690.527 |
| 10M | 4,066.914 → 4,519.806 | 6,921.283 → 7,348.321 | 7,344.431 → 7,553.146 |

For one growing group, count is **11.14–13.33%** slower and distinct count **5.49–8.38%** slower. The ordered path checks its active key on every input row, and this control releases no completed groups until EOF. No cost-based strategy selection is added. The materialized sum-distinct control changes by **+1.57–2.84%**; its memory still grows with the number of groups. These costs are separate from the bounded-limit and ordinary-point gates.

### Existing query guards and verification

The ordinary envelope entity/exact-value/hot-point deltas are **−1.16% to +1.60%**. The exact #379 history guards have a worst delta of **+0.68%**, below 5%; all 12 workload/depth combinations pass. Full scan, plain limit, UUID-tie and descending top-k controls span **−2.40% to +2.41%**. The earlier ordered value limit/offset controls span **-3.24% to +0.32%**. The existing ordered selective-point startup cost remains visible separately:

| Nominal envelope facts | Ordered point parent | Change |
|---:|---:|---:|
| 100K | 130.22 µs | 130.22 µs |
| 1M | 112.67 µs | 112.57 µs |
| 10M | 117.34 µs | 119.28 µs |

The eight optional whole-attribute proof seeks are unchanged from slice 1. All [360 envelope/control records](benchmarks/641-ordered-groups-guards.jsonl) and [144 history records](benchmarks/641-ordered-groups-history.jsonl) are retained. No ordinary query without an applicable demand makes proof reads.

The newly eligible grouped queries also pay that proof cost when there was no previous `:order-by`. On a one-row entity range:

| Nominal envelope facts | Grouped count parent → change | Grouped distinct count parent → change |
|---:|---:|---:|
| 100K | 23.19 → 133.54 µs | 24.03 → 134.88 µs |
| 1M | 22.94 → 118.55 µs | 24.80 → 121.45 µs |
| 10M | 22.99 → 120.19 µs | 24.49 → 121.67 µs |

These use `[:find ?a (count ?a) :where [:pM :age ?a]]` and its `count-distinct` variant, where M is the midpoint entity. EAVT remains selective, but the eight whole-attribute seeks add roughly **96–111 µs**. The [72 startup records](benchmarks/641-ordered-groups-startup.jsonl) use the unchanged guard probe (three warmups, at least five timed drains per process, six balanced process samples). A tiny group gets little benefit from releasing completed groups; there is no cost-based selection. This is reported separately from ordinary points with no applicable consumer demand.

The final default test set is 1,947 passing / 16 ignored (the full instrumented
suite plus rustdoc and the appended filtered cache regression); with test-hooks,
1,980 pass / 17 are ignored. The full default and hooks runs preceded the final
native-only cache test, which passed separately in both configurations and was
added to the preserved coverage report. All unchanged floors pass: **95.40%**
lines / **86.38%** branches. Native, browser and WASI clippy pass; WASI has 1,179
passing / 7 ignored tests, Firefox has 60 passing tests, and the WASI REPL builds
in release mode. Frozen answers are unchanged. The updated ignored million-group
acceptance test passes: ordered count fits its 32 MiB budget, while grouped `sum`
remains a materialized `QRY-012` control.

The default release binary is **1,259,368 bytes**, below the unchanged
**1,259,520-byte** cap. This slice changes no storage/key encoding, dependency,
public API or file format. Window buffering is addressed by the third slice.

### Reproduction and nightly routing

Compile the [fixture builder](../scripts/input_order_group_fixture.rs) against
the parent library and the same [group probe](../scripts/input_order_group_probe.rs)
against both libraries, using the rustc/envelope flags in the slice-1 recipe.
Run `group_fixture <new.graph> N 16`, then, for example:

```sh
group_probe groups.graph '(query [:find ?g (count ?e) :where [?e :group ?g] :order-by [?g] :limit 10])' 10 16
```

Use group size N instead of 16 for the single-growing-group control. Build
fixtures in separate processes and alternate CPU/memory binding and library
execution order over six rounds. Raw records contain every complete query.

All sixteen Criterion cases execute with
`cargo bench --bench minigraf_bench -- '^query/ordered_groups/' --test`:
`query/ordered_groups/{count,distinct,count_limit,distinct_limit}/{1k,10k,100k,1m}`.
The existing nightly `query` matrix's `^query/` route selects every new ID (#776).
Scheduled Bencher history is available after merge; none is claimed here.


## Proven input order and Sort omission (#641, slice 1, unreleased)

**Date**: 2026-10-28 · **Base**: `v3` at `2abf53df` · **Change**: #641,
first slice. The [build manifest](benchmarks/641-input-order-build.json) records
source, dependency-lock, library and probe fingerprints. Both libraries used
`--profile envelope` (opt-level 3) and `-C force-frame-pointers=yes`, with Rust
1.99.1 and the same dependency lock.

Six rounds ran on an idle benchmark machine, binding CPU and memory to the same
NUMA node and swapping nodes and execution order between base and change each
round. Every query ran in a fresh process on a prebuilt, checkpointed file opened
read-only, on a 256 KiB worker stack. Three warmups preceded 5–20,000 measured
cursor drains within a one-second budget (at least five even for slower queries).
Open, fixture construction and profiling are outside timing. Tables give the
median of six process p50s; raw records retain each p50, its per-process range,
run count and query-only process peak RSS. No samples were discarded.

The common envelope fixtures use `floor(N / 6)` ordinary entities and
approximately `N` currently visible facts, plus expired valid-time records and
hot-entity history. The
scale labels are nominal current-fact counts. The age queries read 16,666,
166,666 and 1,666,666 rows respectively. Every measured result checks its row
count; the ordered limit/offset probes also check that all returned ages are zero.

| Nominal current facts | Ordered limit: base | Change | Ordered offset: base | Change | Change limit max peak RSS |
|---|---:|---:|---:|---:|---:|
| 100K | 5.996 ms | 0.458 ms | 6.022 ms | 0.457 ms | 3,784 KiB |
| 1M | 62.260 ms | 0.455 ms | 62.739 ms | 0.457 ms | 3,776 KiB |
| 10M | 643.947 ms | 0.463 ms | 644.929 ms | 0.452 ms | 3,796 KiB |

The RSS column is the maximum of the six process peaks.

The limit query is `[:find ?a :where [?e :age ?a] :order-by [?a] :limit 10]`;
the offset query adds `:offset 13`. At 10M, the changed p50 ranges were
0.459–0.476 ms and 0.448–0.459 ms. The 10M/100K ratios are **1.012** and **0.989**,
within the 2x gate. Peak RSS increases by **12 KiB** and **40 KiB**, within the
16 MiB allowance. Internal tests separately verify Sort omission, restored
projection slots, input read at most `offset + limit + 1,024` rows on the positive
fixture, at most eight raw kind-prefix seeks, and zero proof reads for zero limit
including a nonzero offset.

### Startup cost on a selective ordered entity range

The entity-and-attribute range remains EAVT. Its order proof still makes eight
whole-attribute kind-prefix seeks, whose startup cost dominates a one-row query:

| Nominal current facts | Base | Change |
|---|---:|---:|
| 100K | 21.13 µs | 129.89 µs |
| 1M | 20.72 µs | 112.29 µs |
| 10M | 20.99 µs | 117.39 µs |

Query: `[:find ?a :where [:pM :age ?a] :order-by [?a] :limit 1]`, where
`M = floor(entity_count / 2)`. This cost is reported separately from the ordinary
point-query guards. There is no cost-based selection or cross-query proof cache
in this slice.

### Existing point and buffering controls

The envelope's ordinary entity point, exact attribute/value point and current
hot-history point changed by **−0.65% to +1.03%** across the three scales. The
attribute scan, plain limit, ascending UUID-tie Sort and descending top-k control
changed by **−3.28% to +2.00%**. All measurements are in the
[360 envelope records](benchmarks/641-input-order.jsonl).

The exact #323/#379 history fixture and four query shapes were also measured
through the same cursor probe: 2,000 filler facts, a never-changed sibling
attribute, and one live string value after `depth - 1` retract/reassert pairs.
The `:as-of 2002` query selects the first assertion with `:any-valid-time`.

| Guard | Depth | Base p50 | Change p50 | Delta |
|---|---:|---:|---:|---:|
| Churned attribute | 1 | 16.83 µs | 16.70 µs | −0.80% |
| | 500 | 151.83 µs | 153.69 µs | +1.23% |
| | 2,000 | 602.70 µs | 599.46 µs | −0.54% |
| Sibling attribute | 1 | 17.12 µs | 17.10 µs | −0.15% |
| | 500 | 22.53 µs | 22.58 µs | +0.24% |
| | 2,000 | 22.85 µs | 22.81 µs | −0.17% |
| Attribute scan | 1 | 17.26 µs | 17.35 µs | +0.50% |
| | 500 | 152.62 µs | 152.65 µs | +0.02% |
| | 2,000 | 595.38 µs | 603.65 µs | +1.39% |
| Churned attribute, as-of | 1 | 17.85 µs | 17.76 µs | −0.48% |
| | 500 | 141.32 µs | 141.59 µs | +0.19% |
| | 2,000 | 554.11 µs | 560.41 µs | +1.14% |

The worst guard delta is **+1.39%**, within the 5% gate. All
[144 history records](benchmarks/641-input-order-history.jsonl) are retained.

### Reproduction and nightly routing

Build the immutable base and the change once, then compile the same
[query probe](../scripts/input_order_probe.rs) against each library:

```sh
RUSTFLAGS='-C force-frame-pointers=yes' cargo build --profile envelope --example perf_envelope
rustc --edition=2024 -C opt-level=3 -C panic=abort -C force-frame-pointers=yes \
  -L dependency="$target_dir/envelope/deps" \
  --extern minigraf="$target_dir/envelope/deps/libminigraf.rlib" \
  scripts/input_order_probe.rs -o "$probe_out"
```

Build envelope fixtures separately with `perf_envelope __build <new.graph> N`.
Run `probe <fixture.graph> '(query [...])' <expected_rows> [zeros]` with alternating
CPU/memory binding as described above. Build the
[history fixture helper](../scripts/input_order_history_fixture.rs) against the
base library with the same rustc command; run it with `<new.graph> <depth>`.
Raw records contain each complete query.

All eight Criterion cases were executed on the bench with
`cargo bench --bench minigraf_bench -- '^query/ordered_values/' --test`:
`query/ordered_values/{index,uuid_ties}/{1k,10k,100k,1m}`. The existing `query`
nightly matrix uses `^query/`, which selects every new ID (#776); no workflow
change is needed. Scheduled Bencher history becomes available after merge.
`perf_envelope` also includes `ordered_values` beside its existing `top_k` control.

The ordinary release binary is **1,254,928 bytes**, below the unchanged
**1,259,520-byte** cap (base: 1,258,784). Sharing the existing set/window sort
comparators removes duplicate generated code while preserving their order.
At this snapshot, only Sort selection changed; Aggregate and Window still
buffered their full input. The later #641 sections describe the other slices.

## Projected UUID lookup batching (#530, unreleased)

**Date**: 2026-10-27 · **Baseline**: `v3` at `80120758` · **Change**: #530.
Two rounds on an idle benchmark server, CPU and memory bound to the same NUMA
node, running baseline then change and reversing the order in round two. Builds
and tests finished before timing. Both libraries used `--profile envelope`
(opt-level 3) and `-C force-frame-pointers=yes`. Queries opened checkpointed files
read-only and warmed their caches. Profiling ran separately. The tables show the
mean of each broad round's p50; [raw results](benchmarks/530-uuid-projection.jsonl)
retain run counts, maxima and the envelope's process-wide peak RSS, plus the
repeated-ref follow-up described below.

| Workload | Baseline p50 | Change p50 | Latency delta |
|---|---:|---:|---:|
| Attribute scan, 1M facts / 166,666 rows | 261.81 ms | 135.55 ms | -48.2% |
| Point lookup, 1M facts / 1 row | 19.08 µs | 18.23 µs | -4.4% |
| Sparse entities, 1,000 rows | 3.09 ms | 2.91 ms | -5.8% |
| Descending refs, 100,000 rows | 163.51 ms | 89.16 ms | -45.5% |
| Random refs, 100,000 rows | 388.97 ms | 279.13 ms | -28.2% |
| Repeated refs, 100,000 rows | 46.37 ms | 50.17 ms | +8.2% |
| Two entity columns, 100,000 rows | 524.05 ms | 474.02 ms | -9.5% |
| Duplicate columns, 100,000 rows | 396.10 ms | 284.36 ms | -28.2% |

The original 1M-fact envelope scan has **48.2% lower p50 latency**. Its process
peak RSS remains about 7 MiB in both versions, about 0.2 MiB higher in the changed
runs. Point lookups remain around 18–19 µs.
The broad repeated-ref rounds varied, including one slower changed run. Four
additional interleaved pairs measured 45.55 → 45.78 ms (+0.5%); those records have
`phase: repeated_refs_recheck` and `trial` instead of `round` in the raw file.
The initial +8.2% result remains in the table and raw rounds.

The reference queries use a separate 400,000-fact fixture: 100,000 UUID entities
with `:friend` pointing to `(i * 7919 + 1) % 100000`, `:boss` to `i / 100`,
`:reverse` to `99999 - i`, and `:bucket` equal to `i % 100`. Subject ids are assigned
and checked in order before any ref facts are added, making `:reverse` strictly
descending in internal-id order. Expected row counts are checked on every run.
Query workers use a 256 KiB stack, including the two-column and duplicate cases.

| Probe | Query |
|---|---|
| Sparse entities | `[:find ?e :where [?e :bucket 7]]` |
| Descending refs | `[:find ?f :where [?e :reverse ?f]]` |
| Random refs | `[:find ?f :where [?e :friend ?f]]` |
| Repeated refs | `[:find ?f :where [?e :boss ?f]]` |
| Two entity columns | `[:find ?e ?f :where [?e :friend ?f]]` |
| Duplicate columns | `[:find ?f ?f :where [?e :friend ?f]]` |

A separate 8,895-fact fixture assigns 8,192 subject ids before adding Boolean
markers for the cutoff probes. A chunk is dense at 64 or more distinct ids with
numeric span at most twice its count. Small/sparse chunks use scalar exact reads;
dense chunks walk leaves. The 64-id dense cutoff adds about 7.6 µs here; the small
and sparse cases improve. This is a measured cost of the fixed cutoff.

| Cutoff probe | Baseline p50 | Change p50 | Latency delta |
|---|---:|---:|---:|
| 63 ids, span 62 | 104.69 µs | 101.05 µs | -3.5% |
| 64 ids, span 128 (dense) | 105.62 µs | 113.27 µs | +7.2% |
| 64 ids, span 129 (sparse) | 116.87 µs | 115.45 µs | -1.2% |
| 512 ids, stride 16 (sparse) | 0.73 ms | 0.71 ms | -2.1% |

Separate user-cycle profiles of the 1M scan put scalar `DictReader::uuid_of` at
58.5% before the change and batched `DictReader::uuids_of` at 20.9% afterward.
Profile reports are retained locally.
Dense batches reuse the existing leaf cursor; sparse/small batches retain scalar
restart-point searches without a temporary per-id memo map. Sorted hints are
bounded to 1,024 distinct committed ids and keep cache/meter changes in projection
order. Joins, collect-set and sort/aggregate conversions retain their scalar paths.

To reproduce, build both revisions once with the envelope profile and frame
pointers. Compile the **same** [probe source](../scripts/uuid_projection_probe.rs)
against each revision's library (set `target_dir`, `probe_src` and `probe_out`
for that revision):

```bash
rustc --edition=2024 -C opt-level=3 -C panic=abort -C force-frame-pointers=yes \
  -L dependency="$target_dir/envelope/deps" \
  --extern minigraf="$target_dir/envelope/deps/libminigraf.rlib" \
  "$probe_src" -o "$probe_out"
```

Use a fresh scratch directory, place the two envelope/probe executables there as
`baseline-envelope`, `changed-envelope`, `baseline-probe` and `changed-probe`, and
build the common fixtures outside the timed phase. For example, with `run_dir`
pointing to that directory and `bench_node` selecting one NUMA node:

```bash
"$run_dir/baseline-envelope" __build "$run_dir/fixture-1m.graph" 1000000 \
  > "$run_dir/fixture-1m.json"
"$run_dir/baseline-probe" build "$run_dir/refs.graph" 100000
"$run_dir/baseline-probe" build-boundaries "$run_dir/boundaries.graph" 8192
numactl --cpunodebind="$bench_node" --membind="$bench_node" \
  "$run_dir/changed-envelope" __query "$run_dir/fixture-1m.graph" 2 8 60
numactl --cpunodebind="$bench_node" --membind="$bench_node" \
  "$run_dir/changed-probe" query "$run_dir/refs.graph" \
  '(query [:find ?f :where [?e :friend ?f]])' 100000
numactl --cpunodebind="$bench_node" --membind="$bench_node" \
  "$run_dir/changed-probe" query "$run_dir/boundaries.graph" \
  '(query [:find ?e :where [?e :dense-threshold true]])' 64
```

Run every case with both pairs sequentially, reversing the order for round two.
The envelope's arguments `2 8 60` select attribute scan, an eight-second budget
and a 60-second cap check; use `0 2 60` for point lookup. It warms three runs and
measures up to 200 runs or its budget, at least five. The reference probe warms
three runs and measures up to 20,000 runs or five seconds, at least five. The
higher cap gives small cutoff queries seconds of samples. For the repeated-ref
follow-up, run that query four additional pairs with alternating order. Remove
fixtures, executables and build outputs after retaining reports and CI passing.

## Bounded row frames (#183, unreleased)

**Date**: 2026-10-27 · **Branch**: `feat/183-row-frames` on `v3` · **Machine**: Intel Xeon E5-2696 v4, Linux 6.8, Rust 1.99.1, idle during timing. **Reproduction command**: `numactl --cpunodebind=1 --membind=1 cargo bench --bench minigraf_bench -- window_rows --sample-size 10 --warm-up-time 0.1 --measurement-time 0.2 --nresamples 1000 --noplot`. The recorded run invoked the prebuilt Criterion binary directly with its `--bench` switch after checking the machine was idle. Criterion extended the measurement time for slow cases to obtain ten samples. The committed harness uses the same in-memory facts for a default-frame and each bounded-frame comparison. Each query scans and joins the facts, sorts window input, evaluates one aggregate, and materializes the result.

The [per-case CSV](benchmarks/183-row-frames.csv) contains the median and full range of the ten per-call samples, plus the peak bytes charged to the query engine's memory meter. The peak comes from the ignored `window_rows_benchmark_meter_peaks` diagnostic using identical fixtures and queries. It is a separate run from Criterion. The timed benchmark process's maximum RSS was 1,671,892 KiB across both fixture sizes; this is a process-wide high-water mark, not a per-query peak. The engine meter omits unrelated process and user-function allocations.

| Built-in gate | Worst observed | Limit |
|---|---:|---:|
| 100,000 rows: bounded/default median, same function and fixture (`min`, one partition, prefix) | 1.010× | 5× |
| 100,000/10,000 row median, same function, frame and partition shape (`sum`, 100 partitions, `2 preceding`) | 12.885× | 15× |

At 100,000 rows in one partition, a zero-width `min` frame peaked at 25,600,040 engine-meter bytes, only 8 bytes more than the default frame. Its prefix-covering frame peaked at 26,400,032 bytes, an 800,000-byte deque charge. The corresponding 100-partition deque charges were 8 and 8,000 bytes. This confirms deque memory follows the frame's maximum width rather than always reserving the whole partition.

The UDF benchmark registers an integer sum with a fresh accumulator per bounded frame. Its middle-sized frames deliberately use replay; a prefix-covering frame uses one running accumulator. Callback counts follow from the frame widths and partition sizes.

| Rows | Partitions | Frame | Callbacks | Median (ms) |
|---:|---:|---|---:|---:|
| 10,000 | 1 | `0 preceding` | 10,000 | 38.152 |
| 10,000 | 1 | `2 preceding` | 29,997 | 38.275 |
| 10,000 | 1 | `5,000 preceding` | 37,507,500 | 611.494 |
| 10,000 | 100 | `0 preceding` | 10,000 | 38.478 |
| 10,000 | 100 | `2 preceding` | 29,700 | 38.786 |
| 10,000 | 100 | `50 preceding` | 382,500 | 41.717 |
| 100,000 | 1 | prefix-covering | 100,000 | 459.714 |
| 100,000 | 100 | prefix-covering | 100,000 | 467.106 |

The harness omits the quadratic 100,000-row, half-partition UDF case. The large-case query scan and result materialization dominate the built-in timings; this snapshot checks relative growth of this complete query shape, not isolated deque or sum-step throughput.

### Nightly row-frame shortlist (#776 P01)

The `bench / window_rows` job selects 18 existing IDs with this exact filter:

```text
^window_rows/((10000|100000)/(one|hundred)/sum/(zero|two|prefix)|100000/hundred/(min|max)/(two|prefix)|10000/hundred/frame_bench_sum/two|100000/hundred/frame_bench_sum/prefix)$
```

This covers sum frames of zero, two and prefix width at 10k/100k rows with
one/100 partitions (12 cases), plus min/max two-versus-prefix deque controls
at 100k rows with 100 partitions (4 cases). The remaining two cases exercise
the bounded UDF replay at 10k rows and its full-prefix running-accumulator
control at 100k rows, both with 100 partitions. The UDF pair covers different
execution paths and scales; it is not a same-size latency comparison.
Fixtures and UDF registration remain outside the timed loop; IDs are unchanged.

The workflow checks the selected checkout for `bench_window_rows` and skips
this job's measurement and Bencher upload when it is absent, including main's
02:00 UTC run. The v3 run is at 14:00 UTC. Results use
`bench_window_rows.txt`, the existing latency reporting path and shared
0.999 threshold. Reserve **5–15 job-minutes**, an unverified planning allowance;
phase B must dispatch serially and verify executed IDs, uploads and runtime
before this route is treated as measured nightly coverage.

The other 110 registered cases remain a deliberate manual sweep: default,
sqrt and half widths, count/avg, the remaining min/max combinations and UDF
zero/half/one-partition variants. Run the full `^window_rows/` selection only
on idle hardware under the release performance review; expensive replay
cases do not belong in every nightly run. The unregistered 100k half-partition
UDF case remains excluded for quadratic callback cost. An untimed local check
of the shortlist uses `cargo bench --bench minigraf_bench -- --test '<filter>'`
with the exact filter above.

The [#836 disposition report](benchmarks/836-exclusions/README.md) retains the
110 manual cases and reconciles all 156 unselected registrations at a fresh pin.
It records per-shape costs, not new timings. In particular, full-prefix UDF
frames use a running accumulator; only bounded replay has the quadratic
half-frame cost. The one-partition prefix remains manual.

## Performance Envelope (v3.0.0, #394)

**Version**: `v3` branch (format v8), v3.0.0-alpha snapshot (#942) · **Commit**: `bcd74572b` · **Date**: 2026-11-30 · **Toolchain**: Rust 1.99.1 · **Command**: `cargo run --profile envelope --example perf_envelope -- --scales 100k,1m,10m`.

One run on an otherwise idle dedicated benchmark server, CPU and memory bound to the same NUMA node; load average 0.26 before the run. Only docs/CI changed between the measured commit and the alpha preparation head. This refresh replaces the current envelope figures; the historical A/B studies below retain their original measurements. Re-run the envelope for each minor or major release (CONTRIBUTING.md).

### What is supported

Every query runs on the streaming engine since #551. All figures in the following storage, latency and RSS tables are from this alpha run.

| Workload | Tested up to | p50 / p99 at 10M facts | Notes |
|---|---:|---:|---|
| Point lookup: bound entity and attribute, including `:as-of` a counter and `:valid-at` | 10M facts | 17–19 µs / 32–35 µs | Flat from 100K to 10M |
| Point lookup `:as-of` a time | 10M facts | 0.98 ms / 1.03 ms | Resolving the time reads the DICT's transactions: 0.71 ms at 100K |
| Entity with a long history (1,000 versions), current and `:as-of` | 10M facts | 0.22 ms / 0.25 ms | Grows with that entity's history, not the graph |
| Attribute + value, joins that probe by entity or value | 10M facts | 16–181 µs / 32–228 µs | `attribute_value`, `join_2`, `join_3_selective` |
| Open a checkpointed file | 10M facts | 0.41 ms, 3 MiB RSS | Indexes are paged in on demand |
| Checkpoint after 1 new fact | 10M facts | 1.09 ms / 3.30 ms | Copy-on-write: cost follows the change |
| Attribute scan, aggregates, `not`, `or`, joins that scan | 10M facts | see below | 0.26–0.73 s for `not`/`or`/`count_grouped`, 1.18 s for a 1.67M-row scan in 7 MiB, 11.74 s for `join_3_scan` in 56 MiB |
| Rule queries (recursion) | 10M facts | see below | A rule with a constant (magic sets) takes 1.81 ms; the whole transitive closure takes 44.76 s and 2,539 MiB for 10,555,551 rows |
| Window functions | 10M facts | 5.50 s / 6.10 s | This unpartitioned window holds its whole input: 876 MiB for 1.67M rows |

**Not supported yet:**

- Graphs over 10M facts are not tested.
- Interactive latency for queries that read a whole attribute at 10M facts: 0.26–11.74 s in these shapes. Windows and rule relations hold their rows; `OpenOptions::query_memory_limit` stops a query that passes it with `QRY-012` (#549).

### Storage

| Metric | 100K | 1M | 10M |
|---|---:|---:|---:|
| File size | 10 MiB | 120 MiB | 1,202 MiB |
| Build time (200-entity transactions, checkpoint every 200K facts) | 1.13 s | 10.70 s | 136.26 s |
| Build peak RSS | 185 MiB | 391 MiB | 417 MiB |
| Open | 144 µs | 255 µs | 409 µs |
| RSS after open | 3 MiB | 3 MiB | 3 MiB |
| Checkpoint, 1 new fact (p50 / p99) | 712 µs / 1.22 ms | 942 µs / 1.97 ms | 1.09 ms / 3.30 ms |
| Checkpoint, 10K new facts | 45.06 ms | 111.65 ms | 309.08 ms |
| Peak RSS (open + 21 checkpoints) | 20 MiB | 21 MiB | 20 MiB |

### Query latency (p50 / p99)

| Shape | Query | 100K | 1M | 10M |
|---|---|---:|---:|---:|
| `point_entity` | `[:p{m} :age ?a]` | 20 µs / 31 µs | 17 µs / 32 µs | 17 µs / 32 µs |
| `attribute_value` | `[?e :name "p{m}"]` (1 row) | 22 µs / 29 µs | 16 µs / 32 µs | 16 µs / 32 µs |
| `attribute_scan` | `[?e :age ?a]` (N/6 rows) | 10.79 ms / 11.38 ms | 116.93 ms / 120.56 ms | 1.18 s / 1.19 s |
| `join_2` | `[:p{m} :follows ?f] [?f :name ?n]` (1 row) | 43 µs / 54 µs | 34 µs / 51 µs | 35 µs / 52 µs |
| `join_3_selective` | `[:p{m} :manager ?b] [?s :manager ?b] [?s :name ?n]` (10 rows) | 207 µs / 238 µs | 190 µs / 230 µs | 181 µs / 228 µs |
| `join_3_scan` | `[?e :follows ?f] [?f :group 7] [?f :name ?n]` | 38.34 ms / 39.53 ms | 1.01 s / 1.02 s | 11.74 s / 11.80 s |
| `join_2_pseudo` | `join_2` with `?f :db/tx-count ?t`, any valid time | 54 µs / 66 µs | 43 µs / 59 µs | 42 µs / 60 µs |
| `not_probe` | `[?e :group 7] (not [?e :age 7])` | 2.68 ms / 3.36 ms | 24.90 ms / 25.49 ms | 260.85 ms / 273.83 ms |
| `not_join_hash` | `not-join [?a]` against group 17, age < 50 | 5.23 ms / 5.87 ms | 47.09 ms / 48.45 ms | 484.72 ms / 501.32 ms |
| `or_2` | `or-join [?a]`: group 17, age < 30; group 27, age > 60 | 7.85 ms / 8.33 ms | 70.18 ms / 71.99 ms | 734.90 ms / 751.49 ms |
| `recursive_ancestors` | `(boss :p{leaf} ?b)` over `:manager` (5–7 rows) | 1.07 ms / 1.37 ms | 1.35 ms / 1.42 ms | 1.81 ms / 1.90 ms |
| `recursive` | `(boss ?x ?b)`, whole transitive closure | 163.59 ms / 171.80 ms | 2.61 s / 2.62 s | 44.76 s / 44.92 s |
| `as_of` | `:as-of {tx}`, `[:p{m/4} :age ?a]` | 21 µs / 30 µs | 17 µs / 32 µs | 18 µs / 33 µs |
| `as_of_ts` | `as_of` with the time of transaction `tx_half` | 708 µs / 906 µs | 824 µs / 871 µs | 979 µs / 1.03 ms |
| `as_of_ts_scan` | `attribute_scan` with the time of transaction `tx_half` | 6.82 ms / 7.69 ms | 67.05 ms / 69.19 ms | 670.83 ms / 688.81 ms |
| `valid_at` | `:valid-at "2021-06-01…"`, `[:p{m} :status ?s]` | 23 µs / 34 µs | 19 µs / 34 µs | 19 µs / 35 µs |
| `limit` | `[:find ?e ?a :where [?e :age ?a] :limit 10]` (#306) | 253 µs / 311 µs | 244 µs / 275 µs | 240 µs / 270 µs |
| `top_k` | `attribute_scan` with `:order-by [?a :desc] :limit 10` | 19.07 ms / 19.89 ms | 207.75 ms / 220.99 ms | 2.14 s / 2.18 s |
| `ordered_values` | `[:find ?a :where [?e :age ?a] :order-by [?a] :limit 10]` | 326 µs / 418 µs | 321 µs / 361 µs | 324 µs / 398 µs |
| `count` | `[:find (count ?v) :where [?e ?a ?v]]` | 37.83 ms / 40.11 ms | 380.83 ms / 394.63 ms | 3.82 s / 3.84 s |
| `count_grouped` | `[:find ?g (count ?e) :where [?e :group ?g]]` | 5.38 ms / 6.12 ms | 53.76 ms / 57.93 ms | 549.54 ms / 572.18 ms |
| `window` | `[:find ?e (rank :over (:order-by ?a)) :where [?e :age ?a]]` | 32.71 ms / 33.86 ms | 424.93 ms / 435.01 ms | 5.50 s / 6.10 s |
| `hot_current` | `[:hot :counter ?v]`, 1,000 versions | 240 µs / 282 µs | 223 µs / 254 µs | 224 µs / 254 µs |
| `hot_as_of` | same, `:as-of` halfway | 239 µs / 288 µs | 218 µs / 242 µs | 217 µs / 246 µs |
| `expr_eq_keyword` | `[:find ?f :where [?f :name ?n] [(= ?f :p5)]]` | 24.09 ms / 27.55 ms | 261.10 ms / 270.60 ms | 2.91 s / 2.94 s |
| `expr_eq_uuid_keyword` | `[:find ?f :where [?f :name ?n] [(= ?f :{uuid-of-p5})]]` | 24.04 ms / 24.80 ms | 258.94 ms / 269.03 ms | 2.92 s / 2.92 s |
| `expr_eq_keyword_reverse` | `[:find ?f :where [?f :name ?n] [(= :p5 ?f)]]` | 24.11 ms / 24.64 ms | 260.77 ms / 274.40 ms | 2.93 s / 2.94 s |
| `expr_eq_uuid_keyword_reverse` | `[:find ?f :where [?f :name ?n] [(= :{uuid-of-p5} ?f)]]` | 24.10 ms / 27.09 ms | 261.33 ms / 270.75 ms | 2.93 s / 2.95 s |
| `expr_neq_keyword` | `[:find ?f :where [?f :name ?n] [(!= ?f :p5)]]` | 24.56 ms / 26.29 ms | 262.96 ms / 271.53 ms | 2.70 s / 2.71 s |
| `expr_neq_uuid_keyword` | `[:find ?f :where [?f :name ?n] [(!= ?f :{uuid-of-p5})]]` | 24.42 ms / 25.65 ms | 262.25 ms / 274.47 ms | 2.71 s / 2.72 s |
| `expr_neq_keyword_reverse` | `[:find ?f :where [?f :name ?n] [(!= :p5 ?f)]]` | 24.46 ms / 27.57 ms | 263.22 ms / 275.52 ms | 2.72 s / 2.73 s |
| `expr_neq_uuid_keyword_reverse` | `[:find ?f :where [?f :name ?n] [(!= :{uuid-of-p5} ?f)]]` | 24.60 ms / 25.51 ms | 262.64 ms / 329.43 ms | 2.71 s / 2.73 s |

Below 100 timed runs, p99 is the slowest run. Each shape runs in its own process, with up to 200 timed runs, a 15-second budget and a minimum of five runs; the initial run has a 60-second cap. All 96 shape/scale cases completed. At 10M, `recursive`, `window`, `count` and `join_3_scan` each have five timed runs. Peak RSS per shape, including process memory:

| Shape | 100K | 1M | 10M |
|---|---:|---:|---:|
| `point_entity` | 5 MiB | 5 MiB | 6 MiB |
| `attribute_value` | 5 MiB | 5 MiB | 6 MiB |
| `attribute_scan` | 6 MiB | 7 MiB | 7 MiB |
| `join_2` | 5 MiB | 6 MiB | 6 MiB |
| `join_3_selective` | 5 MiB | 5 MiB | 6 MiB |
| `join_3_scan` | 15 MiB | 43 MiB | 56 MiB |
| `join_2_pseudo` | 5 MiB | 6 MiB | 5 MiB |
| `not_probe` | 6 MiB | 7 MiB | 7 MiB |
| `not_join_hash` | 7 MiB | 8 MiB | 10 MiB |
| `or_2` | 7 MiB | 8 MiB | 14 MiB |
| `recursive_ancestors` | 5 MiB | 5 MiB | 5 MiB |
| `recursive` | 43 MiB | 356 MiB | 2539 MiB |
| `as_of` | 5 MiB | 5 MiB | 5 MiB |
| `as_of_ts` | 5 MiB | 5 MiB | 6 MiB |
| `as_of_ts_scan` | 6 MiB | 7 MiB | 7 MiB |
| `valid_at` | 5 MiB | 6 MiB | 5 MiB |
| `limit` | 5 MiB | 5 MiB | 6 MiB |
| `top_k` | 6 MiB | 6 MiB | 7 MiB |
| `ordered_values` | 5 MiB | 6 MiB | 6 MiB |
| `count` | 7 MiB | 7 MiB | 7 MiB |
| `count_grouped` | 6 MiB | 7 MiB | 7 MiB |
| `window` | 16 MiB | 102 MiB | 876 MiB |
| `hot_current` | 5 MiB | 5 MiB | 5 MiB |
| `hot_as_of` | 5 MiB | 6 MiB | 6 MiB |
| `expr_eq_keyword` | 8 MiB | 27 MiB | 173 MiB |
| `expr_eq_uuid_keyword` | 8 MiB | 27 MiB | 173 MiB |
| `expr_eq_keyword_reverse` | 7 MiB | 27 MiB | 172 MiB |
| `expr_eq_uuid_keyword_reverse` | 8 MiB | 27 MiB | 173 MiB |
| `expr_neq_keyword` | 7 MiB | 7 MiB | 7 MiB |
| `expr_neq_uuid_keyword` | 7 MiB | 7 MiB | 7 MiB |
| `expr_neq_keyword_reverse` | 7 MiB | 7 MiB | 7 MiB |
| `expr_neq_uuid_keyword_reverse` | 7 MiB | 7 MiB | 7 MiB |

### Changes since the previous snapshot

These are p50 latency changes against the published [#551 snapshot](#executor-removal-551), at the same fact counts; negative means faster. This is a comparison of snapshots, not a controlled A/B attribution. Rows below exceed or straddle 10% at one or more scales. Ranges preserve #551's grouped measurements rather than inventing per-shape baselines.

| Shape | 100K | 1M | 10M |
|---|---:|---:|---:|
| `point_entity` | -3.8% to +12.3% | -16.0% to -6.7% | -15.1% to -5.7% |
| `as_of` | +2.2% to +19.2% | -13.6% to -3.9% | -11.0% to -1.1% |
| `valid_at` | +7.2% to +25.1% | -7.0% to +3.4% | -7.1% to +3.2% |
| `attribute_value` | +21.1% | -6.3% | -8.4% |
| `join_2` | +11.4% | -7.7% | -7.1% |
| `join_2_pseudo` | +21.7% to +37.4% | +0.1% to +16.4% | -1.2% to +14.8% |
| `hot_current` | -19.9% to -17.1% | -25.7% to -23.2% | -25.3% to -22.7% |
| `hot_as_of` | -20.3% to -17.6% | -27.3% to -24.8% | -27.5% to -25.0% |
| `attribute_scan` | -53.3% | -52.9% | -53.9% |
| `as_of_ts_scan` | -49.1% | -50.7% | -52.1% |
| `not_probe` | -9.8% | -7.8% | -10.4% |
| `not_join_hash` | -11.1% | -11.0% | -14.8% |
| `or_2` | -8.9% | -12.6% | -14.9% |
| `count` | -15.2% | -13.8% | -15.5% |
| `count_grouped` | -9.2% | -11.6% | -9.9% |
| `join_3_scan` | -7.4% | -10.3% | -11.1% |
| `recursive` | -26.6% | -24.2% | -22.0% |

An interval crossing ±10% leaves that threshold unresolved. `join_3_selective`, `recursive_ancestors`, `as_of_ts` and `window` stay within 10% at every scale.

The later [#530 comparison](#projected-uuid-lookup-batching-530-unreleased) measured the 1M attribute scan at 135.55 ms after batched DICT reads; it is now 116.93 ms (-13.7%). Its point lookup was 18.23 µs, now 16.80 µs (-7.9%). Its separate sparse/ref/column probes were not rerun here. #530 records a plausible contributor to the scan improvements since #551: batching projected UUID lookups. This run does not isolate that contribution or establish causes for the other changes.

New to the #551 all-shapes table: `ordered_values`, all eight `expr_*` variants, `limit` and `top_k`. The last two have earlier [#306 measurements](#limit-306): `limit` is now 17.5% / 22.9% / 24.5% faster and `top_k` 14.9% / 13.8% / 15.9% faster at 100K / 1M / 10M. `hot_current` and `hot_as_of` were already measured by #551. The 1M irregular-timestamp fixture was not rerun.

**Regression review:** no query p50 is demonstrably more than 25% slower than the published #551 ranges; the grouped baselines leave that threshold unresolved for `join_2_pseudo` and `valid_at` at 100K. Against the previous README's #551 figures, opening at 10M rose from 0.13–0.23 ms to 0.409 ms (+78% to +215%). Tail latency also rose: `valid_at` at 10M is 34.66 µs p99 versus the grouped 22–27 µs (+28% to +58%); `point_entity` and `as_of` are 31.90 and 33.22 µs (at least +18% and +23%). Checkpoint p99 at 10M is 3.30 ms versus 2.2–2.9 ms (+14% to +50%). These snapshots do not establish the causes. The storage table also replaces the older 2026-10-11 laptop run; it is not a same-host regression baseline. A later [same-server A/B comparison](https://github.com/project-minigraf/minigraf/issues/963#issuecomment-7281196953) did not reproduce the reported 10M open-latency regression. It is a separate measurement, not a replacement for these snapshots.

### Fixture

`N` facts over `N/6` entities `:p{i}`, six facts each: `:name "p{i}"`, `:age i%90`, `:group i%100`, `:follows :p{(7919·i+1) mod E}`, `:manager :p{i/10}` (a tree with fan-out 10), and `:status` in two valid-time windows (`"a"` for 2020–2023, `"b"` from 2023). Plus `:hot :counter`, retracted and reasserted 1,000 times. `m = E/2`. Every query drains its cursor with `next_batch(1000)`. Shapes run in their own process on the fixture opened read-only. The storage rows use a copy.

The harness builds with `--profile envelope`: `release` at opt-level 3, which is how an application's release build compiles the library. `release` and `bench` (which inherits it) are opt-level "z" for the REPL binary's size, and ran the pre-engine 2026-10-11 `attribute_scan` at 1M facts about 1.5× slower (703 ms against 462 ms). The Criterion numbers elsewhere in this file are opt-level "z".

### Where the time goes (1M facts)

On the executor, before #544 (the executor's query path is gone since #551). `perf` with frame pointers on `attribute_scan` and `join_3_selective`:

- **Up-front materialization (50–60%).** Before matching, the executor turns every live fact of each pattern's attribute into a `Fact` (`selective_fact_fetch` → `live_scan`). A pattern without a bound entity is read in full, so a selective join costs as much as scanning its widest attribute. The streaming engine (#473: `Scan` and `IndexNestedLoopJoin` operators) replaces this.
- **DICT lookup per row (26–35%).** `uuid_of` does a B+tree `get` for every row's entity id (#530).
- **Bindings as `HashMap<String, Value>` (about 25%).** SipHash insert, lookup and drop per row; #473's columnar batches replace them.
- **`net_asserted_facts` over committed facts that `live_facts` already resolved (about 10%)** (#532). Superseded by #551's removal of the executor's query path; see the [source audit and fresh envelope/profiles](benchmarks/532-net-assert-audit.md). Pending records still need fact-level net-assert.
- **Keyword constants hashed to a UUID per fact (about 8% of the old join)** (#531). The streaming engine resolves pattern constants while planning; see the [post-#551 audit and profiles](benchmarks/531-keyword-constants.md). The separate expression-literal path is measured and optimized in [#774](benchmarks/774-expression-keywords.md); dynamic expression values can still require per-row conversion.
- `attribute_value` reads the whole attribute instead of seeking AVET (#518). Fixed by the streaming engine's `Scan` (#544): see below.

### Streaming engine (#544)

Single-pattern queries run on the streaming engine since #544 (with expressions and pseudo-attributes since its second PR); a cursor pulls one batch of up to 1,024 rows at a time. A/B on an otherwise idle two-socket server, each run pinned to its own NUMA node, base and change on different sockets and swapped between rounds; `v3` before #544 PR 3 (ce2e320) against #544 PR 3, two rounds each, p50 shown; these are historical measurements from before the alpha refresh above.

| Shape | 100K | 1M | 10M |
|---|---:|---:|---:|
| `attribute_value` p50 (both sides, since PR 1) | 24 µs | 22 µs | 22 µs |
| `attribute_scan` p50, `v3` → PR 3 | 24.0 → 23.2 ms | 268 → 248 ms | 3.12 → 2.59 s |
| `attribute_scan` peak RSS, `v3` → PR 3 | 11 → 6 MiB | 58 → 7 MiB | 458 → 7 MiB |
| point, `:as-of`, `:valid-at`, hot entity | unchanged (16–26 µs; hot 0.3 ms) | unchanged | unchanged |

`attribute_value` reads only the AVET range of its value since #544 PR 1 (#518): 22–24 µs at every scale here, against 24.5 ms, 288 ms and 3.16 s in the pre-#544 laptop run of 2026-10-11. An attribute scan drained with `next_batch(1000)` now holds one batch: peak RSS no longer grows with the number of rows (1.67M rows at 10M facts in 7 MiB, against a 4 MiB baseline). Before PR 3 the cursor held the whole answer, and in PR 3's first commit the query's id cache still held every entity it returned (189 MiB at 10M). Aggregates and rules still run on the executor and are unchanged (#546–#548). Joins: see below.

### Joins on the streaming engine (#545)

Queries of several patterns run on the engine since #545 PR 2: an `IndexNestedLoopJoin` when the next pattern's entity is bound, a `HashJoin` otherwise. A/B on the same idle server, unpinned, `v3` before PR 2 (eab15bb) and PR 2 run one after the other, two rounds each; p50 of the two rounds, peak RSS per shape.

| Shape | 100K | 1M |
|---|---:|---:|
| `join_2` p50, `v3` → PR 2 | 58.2 ms → 51 µs | 796 ms → 50 µs |
| `join_2` peak RSS | 38 → 4 MiB | 322 → 4 MiB |
| `join_3_selective` p50 | 125 ms → 10.6 ms | 1.67 s → 148 ms |
| `join_3_selective` peak RSS | 40–41 → 7 MiB | 392–462 → 14 MiB |
| `join_3_scan` p50 | 165 ms → 41.1 ms | 2.64 s → 1.12 s |
| `join_3_scan` peak RSS | 48–67 → 14 MiB | 468–480 → 42 MiB |
| point, `:as-of`, `:valid-at`, hot entity, attribute scan | unchanged | unchanged |

`join_2` probes one entity's range for its one outer row. `join_3_selective` joins on the value position, so it is a `HashJoin` that reads every `:manager` fact into its table: a value probe would need AVET over pending facts, which the pending store does not have (decision 3 of the #545 plan). `join_3_scan` scans the AVET range of `:group 7`, joins `:follows` on its value with a `HashJoin` built on those rows (it streams every `:follows` fact), then probes `:name` per row.

At 10M facts with PR 3 (same server, two rounds; the PR 2 code is unchanged for these shapes, and both builds agree within 2%): `join_2` 51 µs and 4 MiB; `join_3_selective` 2.48–2.52 s and 66 MiB, its `HashJoin` table holding the 10M-fact graph's 1.67M `:manager` facts; `join_3_scan` 13.6 s and 59–63 MiB. The pre-#545 laptop run of 2026-10-11 measured 6.50 s, 13.5 s and 20.9 s with 2.3–3.6 GiB of RSS.

#### Pseudo-attributes across joins (#545 PR 3)

`join_2_pseudo` is `[:p{m} :follows ?f] [?f :name ?n] [?f :db/tx-count ?t]` with `:valid-at :any-valid-time` (1 row). Before PR 3 a pseudo-attribute pattern in a query of several patterns sent the whole query to the executor, which materialises every fact. A/B on the same idle server, `v3` (86ad20b, with the envelope shape added) on one socket and PR 3 on the other, swapped for the second round; p50 of each round, peak RSS.

| `join_2_pseudo` | 100K | 1M | 10M |
|---|---:|---:|---:|
| p50, `v3` → PR 3 | 211 ms → 40–58 µs | 3.19 s → 55–56 µs | 33.8–34.1 s → 56 µs |
| peak RSS | 122 → 4 MiB | 857–858 → 4 MiB | 6.0–7.5 GiB → 4 MiB |
| every other shape | unchanged | unchanged | unchanged |

The pseudo-attribute pattern reads the `:db/tx-count` column that the `:name` probe fills for its one row.

### Aggregates on the streaming engine (#547 PR 2)

`count` is `[:find (count ?v) :where [?e ?a ?v]]` (every fact, 1 row); `count_grouped` is `[:find ?g (count ?e) :where [?e :group ?g]]` (100 rows). Before PR 2 every aggregate query ran on the executor, which holds every binding before grouping. A/B on the same idle server, `v3` (234cc3e, with the `count` shape added) then PR 2; p50 and peak RSS.

| Shape | 100K | 1M | 10M |
|---|---:|---:|---:|
| `count` p50, `v3` → PR 2 | 207 → 44 ms | 3.01 s → 457 ms | 29.6 s → 4.46 s |
| `count` peak RSS | 97 → 7 MiB | 728 → 7 MiB | 6,619 → 7 MiB |
| `count_grouped` p50 | 31.4 → 5.9 ms | 397 → 61 ms | 4.51 s → 614 ms |
| `count_grouped` peak RSS | 14 → 5 MiB | 97 → 7 MiB | 901 → 7 MiB |
| every other shape | unchanged | unchanged | unchanged |

An ungrouped aggregate holds one set of accumulators, and `count` reads no value, so memory is flat across scales; a grouped one holds one entry per group.

### Windows on the streaming engine (#547 PR 3)

`window` is `[:find ?e (rank :over (:order-by ?a)) :where [?e :age ?a]]` (every `:age` row: 16,666, 166,666 and 1,666,666 rows). Before PR 3 every window query ran on the executor. A/B on the same idle server, `v3` (58c19dd, with the `window` shape added) and PR 3 run in parallel on different sockets, swapping nodes between the two rounds; p50 and peak RSS, mean of the rounds.

| Shape | 100K | 1M | 10M |
|---|---:|---:|---:|
| `window` p50, `v3` → PR 3 | 41.5 → 32.8 ms | 601 → 434 ms | 7.89 → 5.65 s |
| `window` peak RSS | 19 → 16 MiB | 140 → 109 MiB | 1,257 → 1,030 MiB |
| every other shape | unchanged | unchanged | unchanged |

A window needs its whole partition, so `Window` holds every row and memory grows with the input. It turns each row's ids into values in its first pull, for the windows' sort; the stream keeps those DICT lookups until it ends, so returning the rows does not look them up again. Without that, the first measurement of PR 3 was 17% slower than the executor at 100K (48.2 ms).

### Rule queries on the streaming engine (#548)

`recursive_ancestors` is `(boss :p{leaf} ?b)` (5–7 rows, through the magic-set rewrite); `recursive` is `[:find ?x ?b :where (boss ?x ?b)]`, the whole transitive closure of `:manager` with no constant, so every entity's chain up to `:p0` is derived (72,219, 888,885 and 10,555,551 rows). `boss` is the two-rule closure over `:manager`; the envelope opens with `max_derived_facts` unlimited. A/B on the same idle server (2026-10-21), `v3` before PR 2 (84ac845, rule queries on the executor, with the `recursive` shape added) and PR 3 run in parallel on different sockets, swapped for the second round; p50 of either round (they agree within 2%) and peak RSS. The executor runs were stopped after 60 s at 10M.

| Shape | 100K | 1M | 10M |
|---|---:|---:|---:|
| `recursive_ancestors` p50, executor → engine | 2.71 s → 1.45 ms | 43.9 s → 2.14 ms | > 60 s → 3.04 ms |
| `recursive_ancestors` peak RSS | 253 → 4 MiB | 2,663 → 4 MiB | > 8.8 GiB → 4 MiB |
| `recursive` p50 | 3.04 s → 211 ms | 51.0 s → 3.21 s | > 60 s → 53.8 s |
| `recursive` peak RSS | 484 → 45 MiB | 4,786 → 318 MiB | > 8.8 GiB → 2,557 MiB |
| every other shape | unchanged | unchanged | unchanged |

The executor copied the database into a `FactStorage` for every rule query; the engine reads the stored facts where they are and holds only the derived relations (about 250 bytes per derived fact at 10M), so `recursive` memory follows its 10.6M derived facts and not the 10M stored ones. The point queries (#379) are bimodal per process on this server, about 20 µs or about 50 µs at 1M facts, in both builds: six fresh processes of each shape per build gave the same medians within 7 µs.

The acceptance test (`tests/recursive_acceptance_test.rs`, ignored; the nightly smoke workflow runs it) derives 4,882,500 `reach` facts over a layered graph of 155,000 edges (63 layers of 50 nodes, complete bipartite between neighbours) in 62 rounds: 226 s and 169 bytes of RSS per derived fact on a laptop. Each fact is derived through 50 middle nodes, so the rounds probe about 250M candidate rows; the time is in those entity probes and the identity set, not in memory.

### Query memory accounting (#549)

**Command**: `cargo test --profile bench --test memory_limit_acceptance_test -- --ignored --nocapture --test-threads=1` (the nightly smoke workflow runs it) and `cargo test --profile bench --lib meter_peak_against_rss -- --ignored --nocapture`, on a dedicated 88-vCPU Linux server, pinned to one NUMA node, three runs each.

| Shape | Rows | Time | Meter peak | Peak RSS added |
|---|---:|---:|---:|---:|
| 1M groups, `[:find ?g (count ?e) :where [?e :g ?g]]` | 1,000,000 | 3.5–3.6 s | 435 MiB | 542–549 MiB |
| #575 cartesian, 13 patterns sharing no variable over 3 facts | 1,594,323 | 2.6 s | 4 KiB | 9.6–9.7 MiB in a fresh process; under 50 KiB after another query |

The meter's estimate is within the spec's factor of two of the RSS a query adds (1.25× for the groups). The rest is allocator rounding, hash-table capacity beyond its entries, and the reader's pages, which no holder counts. The cartesian product held more than 5.7 GB on the executor (#575); on the engine every join builds on its 3-row inner pattern and the 1.6M rows stream through, so what a fresh process adds is the reader and the cursor, not the rows. With `query_memory_limit` at 32 MiB the groups query stops with `QRY-012` naming `Aggregate`, and at 64 bytes the product stops with `QRY-012` naming `HashJoin`.

Measuring this found that `Aggregate` built its sorted map of groups uncharged while its hash table was still alive: the meter read 282 MiB against 651 MiB of RSS. The map is now charged, and the table goes first, which also cut the real peak to the figure above.

### `:limit` (#306)

`limit` is `attribute_scan` with `:limit 10`: `Limit` closes the scan after its first internal batch, so the time does not grow with the facts (p50 307 µs, 317 µs and 318 µs at 100K, 1M and 10M, 5 MiB peak RSS each; `attribute_scan` reads the whole attribute in 43 ms, 462 ms and 4.83 s). Same idle server, one NUMA node, 2026-10-24. The acceptance test (`cargo test --profile bench --test limit_acceptance_test -- --ignored --nocapture`, nightly) runs `:limit 10` over 10M facts of one attribute in 0.8 ms under a 64 KiB `query_memory_limit`, adding 132 KiB of RSS.

`top_k` is `attribute_scan` with `:order-by [?a :desc] :limit 10`: `Sort` reads the whole attribute but holds ten rows, so its time follows the scan and its memory does not (p50 22.4 ms, 241 ms and 2.54 s at 100K, 1M and 10M against `attribute_scan`'s 23.1 ms, 250 ms and 2.63 s on the same run; 6–7 MiB peak RSS at every scale). Same server, one NUMA node, 2026-10-25. The acceptance test runs `:order-by [?v :desc] :limit 10` over the same 10M facts in 28.5 s (bench profile, opt-level `z`) under a 1 MiB `query_memory_limit`, adding no measurable RSS. Skipping the read when an index returns the rows in order is #641.

### Executor removal (#551)

Since #551 every query runs on the engine and the executor's query path is gone. Before it, the queries the engine could not plan ran on the executor, which reads every fact of the patterns' attributes into memory; the envelope's case is `:as-of` with a time. `as_of_ts` is the `as_of` point query with `:as-of "<time of transaction tx_half>"`; `as_of_ts_scan` is `[:find ?e ?a :as-of "<…>" :where [?e :age ?a]]` (8,400, 83,400 and 833,400 rows; 83,600 on the irregular copy). The fixture's `tx_id`s rise with `tx_count`, so the time becomes a counter bound. `1m-irregular` is a copy of the 1M fixture written with `LogWriter`, with each transaction's `tx_id` taken from a fixed permutation of the source's, so they fall and rise; there the engine filters on `tx_count` ranges instead.

A/B on the same idle server (2026-10-24), `v3` before #551 PR 1 (`1096e6a2`, with this PR's envelope shapes and fixture) and #551 PR 3, run in parallel on two sockets, swapped for the second round; `--scales 100k,1m,1m-irregular,10m`; p50, mean of the rounds (they agree within 9%, most within 2%), and peak RSS.

| Shape | 100K | 1M | 1M irregular | 10M |
|---|---:|---:|---:|---:|
| `as_of_ts` p50, `v3` → PR 3 | 111 ms → 693 µs | 1.65 s → 809 µs | 1.67 s → 656 µs | 17.2 s → 920 µs |
| `as_of_ts` peak RSS | 57 → 4 MiB | 435 → 4 MiB | 436 → 4 MiB | 3,623 → 5 MiB |
| `as_of_ts_scan` p50 | 110 → 13.4 ms | 1.72 s → 136 ms | 1.71 s → 136 ms | 17.8 → 1.40 s |
| `as_of_ts_scan` peak RSS | 57 → 5 MiB | 435 → 6 MiB | 435 → 6 MiB | 3,623 → 7 MiB |
| `recursive_ancestors` p50 (#721) | 100 ms → 1.14 ms | 1.81 s → 1.46 ms | 1.81 s → 1.39 ms | 35.7 s → 1.93 ms |
| `recursive_ancestors` peak RSS | 11 → 5 MiB | 69 → 5 MiB | 67 → 5 MiB | 628 → 5 MiB |
| `join_3_selective` p50 (#721) | 10.4 ms → 210 µs | 145 ms → 204 µs | 145 ms → 223 µs | 2.43 s → 195 µs |
| `join_3_selective` peak RSS | 7 → 5 MiB | 14 → 5 MiB | 14 → 4 MiB | 66 → 5 MiB |
| point lookups (`point_entity`, `attribute_value`, `as_of`, `valid_at`) | 17–19 → 18–21 µs | 16–19 → 17–20 µs | 17–19 → 18–20 µs | 16–19 → 17–20 µs |
| `join_2` | 37.5 → 38.6 µs | 35.7 → 37.3 µs | 36.0 → 36.9 µs | 35.7 → 37.2 µs |
| every other shape | within 2%, `not_probe` +4% | within 2% | within 3% | within 2% |

Historical #551 snapshot, retained for comparison with the [alpha refresh](#performance-envelope-v300-394). Every shape on PR 3, from the same run (before #726, see the notes; p50 of the two rounds, peak RSS):

| Shape | 100K | 1M | 10M | Peak RSS at 10M |
|---|---:|---:|---:|---:|
| `point_entity`, `as_of`, `valid_at` | 18–21 µs | 18–20 µs | 18–20 µs | 4–5 MiB |
| `attribute_value` | 18 µs | 17 µs | 17 µs | 5 MiB |
| `hot_current`, `hot_as_of` | 0.29–0.30 ms | 0.29–0.30 ms | 0.29–0.30 ms | 5 MiB |
| `join_2`, `join_2_pseudo` | 39–44 µs | 37–43 µs | 37–43 µs | 5 MiB |
| `join_3_selective` | 210 µs | 204 µs | 195 µs | 5 MiB |
| `recursive_ancestors` | 1.14 ms | 1.46 ms | 1.93 ms | 5 MiB |
| `as_of_ts` | 693 µs | 809 µs | 920 µs | 5 MiB |
| `not_probe` | 2.97 ms | 27.0 ms | 291 ms | 7 MiB |
| `count_grouped` | 5.92 ms | 60.8 ms | 610 ms | 7 MiB |
| `not_join_hash` | 5.88 ms | 52.9 ms | 569 ms | 9 MiB |
| `or_2` | 8.61 ms | 80.3 ms | 864 ms | 13 MiB |
| `as_of_ts_scan` | 13.4 ms | 136 ms | 1.40 s | 7 MiB |
| `attribute_scan` | 23.1 ms | 248 ms | 2.55 s | 7 MiB |
| `count` | 44.6 ms | 442 ms | 4.52 s | 7 MiB |
| `window` | 35.1 ms | 448 ms | 5.95 s | 893 MiB |
| `join_3_scan` | 41.4 ms | 1.13 s | 13.2 s | 61 MiB |
| `recursive` | 223 ms | 3.44 s | 57.4 s | 2,610 MiB |

Notes:

- **`:as-of` with a time** is the change #551 makes: the executor read every fact of the pattern's attribute, 3.6 GiB at 10M facts; the engine resolves the time once when the query opens and reads only what the pattern reads. Resolving it reads the DICT's transaction records, which is the 0.7–0.9 ms of `as_of_ts` against 18 µs for `as_of` with a counter. On the irregular copy, where the time selects `tx_count` ranges instead of a bound, both shapes take the same time as on the 1M fixture.
- **`recursive_ancestors` and `join_3_selective`** changed through #721, merged on `v3` after the baseline: a join on a value probes the AVET ranges of that value instead of hashing the whole attribute. `recursive_ancestors` had been 50–10,000× slower since #700 (#721); it is back to the #548 figures above.
- **Point lookups** and `join_2` are 2–7% slower than the baseline in this run (about 1 µs). The cause is #721 too: its per-query value-probe state made every query's `Stream` 1,056 bytes, past the 1,032 bytes glibc serves from its per-thread cache, so each query took the slower allocator path twice. #726 boxes that state and builds it only for queries that probe values (888 bytes); a loop of one point query per call at 100K takes 14.8–15.1 µs before #721, 15.7–16.6 µs after it and 15.3–15.8 µs after #726. The remaining 3% is #721's scan code; `stream_fits_the_allocator_thread_cache` keeps the size under the limit on 64-bit glibc.
- No other shape is more than 3% slower at any scale, except `not_probe` at 100K (2.84 → 2.97 ms, +4%; within 1% at 1M and 10M).

### Python FFI round trip

**Command**: `python bench/envelope.py <fixture> --report envelope.json --scale 1m` in [minigraf-python](https://github.com/project-minigraf/minigraf-python) (`v3`), on the 1M fixture and the PR 3 report of the #551 A/B, on the same server, pinned to one NUMA node, one process per shape. The binding is built with `maturin develop --release` against #551 PR 3. It runs the same queries through `db.query(...)`, drains them with `next_batch(1000)`, and decodes each JSON batch with `json.loads`. Python 3.12.3.

| Shape (1M facts) | Rows | Rust p50 | Python p50 / p99 | Rust peak RSS | Python peak RSS |
|---|---:|---:|---:|---:|---:|
| `point_entity` | 1 | 18 µs | 114 µs / 125 µs | 4 MiB | 17 MiB |
| `attribute_value` | 1 | 17 µs | 115 µs / 131 µs | 4 MiB | 17 MiB |
| `as_of` | 1 | 19 µs | 115 µs / 135 µs | 4 MiB | 17 MiB |
| `valid_at` | 1 | 20 µs | 129 µs / 157 µs | 4 MiB | 17 MiB |
| `join_2` | 1 | 38 µs | 145 µs / 157 µs | 4 MiB | 17 MiB |
| `join_2_pseudo` | 1 | 43 µs | 174 µs / 203 µs | 4 MiB | 17 MiB |
| `join_3_selective` | 10 | 203 µs | 327 µs / 348 µs | 5 MiB | 17 MiB |
| `hot_current` | 1 | 298 µs | 395 µs / 426 µs | 5 MiB | 17 MiB |
| `hot_as_of` | 1 | 289 µs | 399 µs / 432 µs | 5 MiB | 17 MiB |
| `as_of_ts` | 1 | 848 µs | 771 µs / 793 µs | 4 MiB | 17 MiB |
| `recursive_ancestors` | 6 | 1.43 ms | 1.54 ms / 1.96 ms | 5 MiB | 17 MiB |
| `not_probe` | 1,481 | 27.1 ms | 27.4 ms / 29.5 ms | 6 MiB | 19 MiB |
| `not_join_hash` | 740 | 53.1 ms | 54.7 ms / 61.7 ms | 7 MiB | 19 MiB |
| `count_grouped` | 100 | 61.0 ms | 65.4 ms / 73.1 ms | 6 MiB | 18 MiB |
| `or_2` | 1,112 | 81.5 ms | 84.0 ms / 94.7 ms | 7 MiB | 19 MiB |
| `as_of_ts_scan` | 83,400 | 136 ms | 192 ms / 205 ms | 6 MiB | 19 MiB |
| `attribute_scan` | 166,666 | 249 ms | 356 ms / 412 ms | 7 MiB | 19 MiB |
| `count` | 1 | 444 ms | 490 ms / 504 ms | 6 MiB | 18 MiB |
| `window` | 166,666 | 452 ms | 599 ms / 611 ms | 103 MiB | 81 MiB |
| `join_3_scan` | 1,667 | 1.13 s | 1.17 s / 1.18 s | 41 MiB | 49 MiB |
| `recursive` | 888,885 | 3.45 s | 4.29 s / 4.32 s | 345 MiB | 272 MiB |

The binding adds about 100 µs per query, plus about 0.6–1 µs per returned row for the JSON batches (0.1 s for `attribute_scan`'s 166,666 rows, 0.8 s for `recursive`'s 888,885). The interpreter adds about 13 MiB of RSS; past that, peak RSS is the query's own, and the cursor holds one batch: `attribute_scan` returns its 166,666 rows in 19 MiB, where the executor's cursor held the whole answer (169 MiB at 1M in the first tables). `window` and `recursive` hold their rows in both; the binding is its own build of the library (its release profile), which holds less for them here than the envelope's build. Built against `1096e6a2`, the same binding gave `attribute_scan` 355 ms / 19 MiB and `count_grouped` 64.9 ms / 18 MiB, against 358 ms / 19 MiB and 65.2 ms / 18 MiB on PR 3 (#473 acceptance: no change at the FFI).

## Current Local Snapshot

**Version**: v2.0.0

**Date**: 2026-08-26

**Command**: `cargo bench -- 'query/(point_entity|point_attribute|join_3pattern)'`

| Property | Value |
|---|---|
| CPU | Intel Core i7-1065G7 @ 1.30 GHz (4 cores / 8 threads) |
| OS | Manjaro Linux 6.12.101-1 |
| Rust | 1.94.0 |
| Benchmark framework | Criterion 0.8 |
| Profile | `bench` (optimized) |

### Query Latency

Each value is Criterion's estimated per-query latency; the range is its 95% confidence interval. The current query fixture covers 1K and 10K facts.

| Benchmark | 1K facts | 10K facts |
|---|---:|---:|
| `point_entity` (bound entity + attribute) | 6.05 µs (5.91–6.25) | 5.88 µs (5.86–5.89) |
| `point_attribute` (bound attribute) | 2.12 ms (2.11–2.14) | 26.09 ms (25.68–26.34) |
| `join_3pattern` (three-clause join) | 5.94 ms (5.90–6.00) | 75.88 ms (71.22–82.39) |

`point_entity` uses a selective index-backed lookup. `point_attribute` and `join_3pattern` return larger result sets and therefore scale with the number of matching facts. Do not compare these local measurements directly with CI runs or earlier releases: host load, CPU-frequency policy, toolchain, and implementation all affect the result.

### Point Query vs. Version-Chain Depth (#323)

**Date**: 2026-09-26 · **Command**: `cargo bench --bench minigraf_bench -- point_query_chain_depth` · same host as above, on AC power and otherwise idle.

One entity's `:hash` is retracted and reasserted `depth` times (exactly one live value), plus a never-changed `:other` on the same entity and 2,000 filler facts; checkpointed file database. "Before" is v2.0.1; "after" is the #323 change.

| Query | Depth | Before | After |
|---|---:|---:|---:|
| `[:e/hot :hash ?v]` (churned attribute) | 1 | 19.5 µs | 18.3 µs |
| | 500 | 1.18 ms | 855 µs |
| | 2000 | 4.64 ms | 3.36 ms |
| `[:e/hot :other ?v]` (sibling attribute) | 1 | 20.0 µs | 19.2 µs |
| | 500 | 1.17 ms | 20.6 µs |
| | 2000 | 4.58 ms | 19.0 µs |
| `[?e :hash ?v]` (attribute scan) | 1 | 17.5 µs | 17.8 µs |
| | 500 | 1.14 ms | 841 µs |
| | 2000 | 4.49 ms | 3.33 ms |

The churned attribute still scales with its own history on v2.x; see #379 for the v3.0.0 fix.

### Net-Assert on Index Keys (#379, v3.0.0)

**Date**: 2026-10-06 · **Command**: `cargo bench --bench minigraf_bench -- point_query_chain_depth --warm-up-time 1 --measurement-time 3` · same fixture as above, on format v8. "Before" is `v3` at `74310ee`; "after" decides net-assert on index keys and translates only surviving entries. The `:as-of` row is new: `[:find ?v :as-of 2002 :valid-at :any-valid-time :where [:e/hot :hash ?v]]`, which used to scan every fact in the file.

| Query | Depth | Before | After |
|---|---:|---:|---:|
| `[:e/hot :hash ?v]` (churned attribute) | 1 | 19.9 µs | 21.1 µs |
| | 500 | 1.10 ms | 262 µs |
| | 2000 | 4.61 ms | 1.03 ms |
| `[:e/hot :other ?v]` (sibling attribute) | 1 | 21.6 µs | 22.6 µs |
| | 2000 | 28.8 µs | 30.1 µs |
| `[?e :hash ?v]` (attribute scan) | 1 | 22.7 µs | 23.5 µs |
| | 500 | 1.20 ms | 294 µs |
| | 2000 | 5.87 ms | 1.24 ms |
| `:as-of 2002` on the churned attribute | 1 | 5.59 ms | 23.4 µs |
| | 500 | 6.30 ms | 216 µs |
| | 2000 | 8.55 ms | 845 µs |

Depth-1 differences are within run-to-run noise: two back-to-back A/B runs measured 19.0–19.3 µs before and 19.8–19.9 µs after for the churned attribute, and 22.6 µs before and 21.2–21.5 µs after for the sibling attribute. In this fixture every retraction and re-assertion uses a new value, so each history entry is its own two-entry triple. The remaining cost is the walk over those keys. A triple with a long history of its own is skipped with one seek.

### Checkpoint After One Dirty Fact (#315)

**Date**: 2026-09-26 · **Command**: `cargo bench --bench minigraf_bench -- checkpoint/after_1_fact` · same host as above; file on tmpfs, so fsync cost is excluded.

An already-checkpointed file database of `n` facts receives one new fact, then `checkpoint()` runs; every iteration has exactly one dirty fact. "Before" is v2.0.1, which decoded and re-encoded every index entry. "After" copies index leaves that receive no new entries.

| Facts | Before | After |
|---:|---:|---:|
| 10k | 23.9 ms | 4.01 ms |
| 100k | 246 ms | 26.3 ms |

Cost still grows with graph size, because index pages are copied on every checkpoint. Checkpoints proportional to the change alone need copy-on-write pages, tracked with #374 for v3.0.0.

## Measurement Method

Criterion warms up each benchmark, collects ten samples for this query group, and estimates per-call latency from repeated iterations. The reported confidence intervals describe measurement uncertainty on this host; they are not cross-machine performance guarantees.

For changes that may affect performance, record the exact command, version, toolchain, host characteristics, and fixture size alongside the result. Use the Bencher history for trend and regression analysis across CI runs.

## Reproducing

```bash
# The performance envelope (#394): builds and caches fixtures in target/perf-envelope
# (10M facts: about 1.2 GiB on disk, 3 minutes to build, up to 5 GiB RSS while measuring).
cargo run --profile envelope --example perf_envelope -- --scales 100k,1m,10m --json envelope.json

# Run the current documented query snapshot.
cargo bench -- 'query/(point_entity|point_attribute|join_3pattern)'

# Run every Criterion benchmark (the full suite includes slow large-fixture cases).
cargo bench

# Run an individual group.
cargo bench -- 'insert'
cargo bench -- 'concurrent_btree_scan'
```

Criterion writes HTML reports to `target/criterion/`. A benchmark result should be refreshed after changes to the query, storage, synchronization, or compiler/toolchain paths it exercises.

## Scope and Caveats

- Results are measurements, not service-level guarantees.
- The full suite intentionally includes expensive large-fixture and quadratic workloads; run focused groups during development and the complete suite for a release-level performance review.
- Criterion does not collect heap or RSS itself. The #183 snapshot adds a process-wide RSS high-water mark from `/usr/bin/time` and separate engine-meter peaks; the performance envelope reports RSS from `/proc` (Linux only). The weekly soak test (#392) also records RSS, file size, and open and checkpoint time at 10M facts.
