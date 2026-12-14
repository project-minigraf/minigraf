# Configuration

`Minigraf::open("app.graph")` opens a database with the default settings.
Use `OpenOptions` to change settings for the handle you open. Minigraf does
not save these settings in the `.graph` file.

The table lists each `OpenOptions` setting, its default, and where you can
change it.

## Settings and where they can be changed

"Query text" means keywords in the query vector, such as
`:max-derived-facts 1000`. Use [`allow_overrides`](#allow_overrides) to choose which settings queries
can change with keywords (#862). It does not restrict changes made in
application code.

| `OpenOptions` field | Default | Also changed by | Semantics of an override |
|---|---|---|---|
| `max_derived_facts` | 1,000,000 | query text: `:max-derived-facts N` or `$slot`; code: `PreparedQuery::with_max_derived_facts` | Replaces the database value for that query, up or down; a keyword overrides the setter |
| `max_results` (deprecated) | no limit of its own | query text: `:max-results N` or `$slot` | Alone, replaces the database value; with `:max-derived-facts`, the lower applies |
| `query_memory_limit` | no limit | query text: `:query-memory-limit N` or `$slot` (not in `DEFAULTS`); code: `PreparedQuery::with_query_memory_limit` | Replaces the database value for that query, up or down; a keyword overrides the setter |
| `max_iterations` | 1,000,000 rounds per stratum | query text: `:max-iterations N` or `$slot`; code: `PreparedQuery::with_max_iterations` | Replaces the database value for that query, up or down; a keyword overrides the setter |
| `transaction_chunk_facts` | 65,536 | code: `TxOptions::chunk_facts` with `Minigraf::begin_write_with` | Replaces the database value for that `WriteTransaction` only, up or down, with the same clamp (1..=1,000,000); later transactions and `execute` use the database value |
| `synchronous` | `SyncMode::Full` | code: `TxOptions::synchronous` with `Minigraf::begin_write_with` | Decides whether that `WriteTransaction`'s WAL entry is synced, either way; later transactions and `execute` use the database value. A `Full` commit also makes earlier `Normal` ones durable. No effect on a large transaction (always durable) or an in-memory database. See [DURABILITY.md](DURABILITY.md) |
| `wal_checkpoint_threshold` | 1000 | open only | Database-wide checkpoint policy |
| `page_cache_size` | 256 pages | open only | Shared cache |
| `allow_unlocked` | `false` | open only | Decided when the file is opened |
| `read_only` | `false` | open only | Decided when the file is opened |
| `allow_overrides` | `Overridable::DEFAULTS` | open only | Policy for query text |

`BrowserDb` takes no options: it always runs with the defaults, including
`Overridable::DEFAULTS`.

## `allow_overrides`

`OpenOptions::allow_overrides` lists the query keywords that may override the
database's settings, as `Overridable` variants:

| Variant | Keyword | In `DEFAULTS` |
|---|---|---|
| `Overridable::MaxDerivedFacts` | `:max-derived-facts` | yes |
| `Overridable::MaxResults` | `:max-results` | yes |
| `Overridable::QueryMemoryLimit` | `:query-memory-limit` | no |
| `Overridable::MaxIterations` | `:max-iterations` | yes |

The default, `Overridable::DEFAULTS`, allows every keyword that could
override a setting before the list existed, so existing queries keep
working.

A query that uses a keyword the list leaves out is refused with
[`API-025`](ERROR_REFERENCE.md#api-025-query-option-override-not-allowed)
before it runs. The check depends only on whether the keyword is present,
never on its value, and the override is never ignored or clamped. It applies
to `Minigraf::execute`, `Minigraf::query`, `Minigraf::prepare` (a refused
query yields no `PreparedQuery`) and `WriteTransaction::execute` (a refused
query leaves the transaction usable).

The list **replaces** the defaults; it is not merged with them. Duplicates
have no effect.

```rust
use minigraf::{OpenOptions, Overridable};

// Query text may not override any limit, e.g. when it comes from users or an LLM.
let db = OpenOptions::new()
    .allow_overrides([])
    .path("app.graph")
    .open()?;

// Only :max-results; :max-derived-facts is refused with API-025.
let db = OpenOptions::new()
    .allow_overrides([Overridable::MaxResults])
    .open_memory()?;

// The defaults plus another variant (for keywords added later).
let opts = OpenOptions::new().allow_overrides(
    Overridable::DEFAULTS.iter().copied().chain([/* Overridable::… */]),
);
```

`Overridable` is `#[non_exhaustive]`: later releases add variants for new
keywords. `MaxIterations` (#861) joined `DEFAULTS` in v3.0.0, so its keyword
works without configuration.

`QueryMemoryLimit` is left out of `DEFAULTS` because the keyword can raise the
limit that keeps a query from exhausting memory. List it to let query text
change the limit:

```rust
use minigraf::{OpenOptions, Overridable};

let db = OpenOptions::new()
    .query_memory_limit(64 << 20)
    .allow_overrides(Overridable::DEFAULTS.iter().copied().chain([Overridable::QueryMemoryLimit]))
    .open_memory()?;
db.execute("(query [:find ?x :where [?e :v ?x] :query-memory-limit 1048576])")?;
```

## Limit keywords

`:max-derived-facts N`, `:max-results N`, `:max-iterations N` and
`:query-memory-limit N` take an integer or a `$slot` that a prepared query fills with
`BindValue::Val(Value::Integer(n))`:

| Keyword | Range | Out of range | Other value |
|---|---|---|---|
| `:max-derived-facts`, `:max-results`, `:max-iterations` | `n >= 1` | `INT-014` | `INT-015` (literal), `API-024` (bind value) |
| `:query-memory-limit` | `n >= 0` (bytes) | `INT-015` | `INT-015` (literal), `API-024` (bind value) |

A missing bind value is `API-022`. `Minigraf::execute` and `Minigraf::query`
refuse a query with an unbound slot (`API-010`).

`:query-memory-limit 0` lets a query run only if it holds no state: no hash
join, aggregate, sort, distinct set or rule relation, and no entity ids to
resolve. Uncheckpointed facts and returned entities need ids, so in practice
only a query over checkpointed facts that returns values runs under 0; any
other query fails at once with `QRY-012`.

`max_iterations` counts the rounds of each stratum of a rule query
separately, not their total. A stratum starts another round only after
deriving a new fact, so its rounds never exceed the facts it derives plus one:
at the defaults (both 1,000,000) `max_derived_facts` is reached first, and
`max_iterations` matters only when lowered. `0` fails every rule query with
`INT-020`.

## Current point lookups

From the next 3.0.0-line release (#1017), a complete current lookup such as
`[:account :balance ?v]` can remember a key's live checkpointed values if
the walk passes at least eight dead entries. A key is one entity and attribute.
Later lookups, including constant values and joins that probe one entity,
can reuse that set.
Each read still applies its own valid time and any pending or staged changes.
Historical `:as-of` reads bypass the set.

The first lookup streams results and counts dead entries and live record
bytes. It builds a cache entry only after the entire key has been read.
For an eligible key that fits in one batch (normally up to 1,024 live
values), it uses the results already in memory. For a larger eligible key,
it walks the key again because earlier batches have been released. A key
whose live records exceed the fill budget keeps streaming without a second
walk.

The active generation holds up to **1 MiB** across all remembered keys.
This database memory is outside `:query-memory-limit`. The estimate reserves
512 bytes for shared state and counts each encoded key prefix plus 256 bytes
and each encoded live record plus 80 bytes for containers and allocations.
Encoded records include inline strings and sets, or references to longer
values on disk. A lookup can use up to another 1 MiB while collecting a
complete set. If a newly warmed key fits the bound on its own, the database
evicts whole entries from the end of the sorted key list until it fits.
Neither recent nor frequent use protects a key from eviction. A later
lookup can warm an evicted key again. A key that exceeds the bound on its
own stays uncached and displaces nothing.

Ordinary checkpoints carry remembered keys forward within the same bound.
An open snapshot retains its generation until released. Reopening the file,
rebuilding indexes, committing a large transaction or dropping a key for
space can require another complete lookup.

### Pending writes over checkpointed values

Pending and staged writes can hide checkpointed triples. An unbudgeted
current point, entity or attribute scan can check a single row directly.
For a multi-row batch the scan resolves the written keys in range once.
A singleton run can be translated immediately. For other keys the scan
counts checkpointed rows **separately for each key**, including rows in
earlier batches. A page of single-valued entities cannot set the allowance
for a different key later in the scan.

An exact check looks up the attribute, entity and value in a pending
store. For a key with `R` checkpointed rows read so far, the scan can
instead translate one write per distinct value when each store has at
most `3R` distinct values beyond its live windows. Until then it checks
individual rows using the resolved entity and attribute. A key can switch
to translated triples partway through the scan. The scan reuses them
through the last batch. Ambiguous pending encodings require exact checks.

A large set of retired pending values can therefore add work in proportion
to checkpointed rows read for that key. A short scan never needs to walk
the entire set just because some other key has many rows. Historical
reads and reads with a work budget retain their existing record walk.

## Derived-write budgets

Bounded `update` statements and transaction `execute_with` are public Rust APIs
from the next 3.0.0-line release (#944, #1014), with binding parity in #1015.
Use an explicit `WriteTransaction`, `OwnedWriteTransaction` or binding transaction:
`execute` accepts unslotted updates; `execute_with` (browser `executeWith`)
accepts queries and updates with typed bindings, parsing each call. Browser
transactions use the prepared-query bind forms and `Overridable::DEFAULTS`;
execution is synchronous and staging performs no IndexedDB flush or OPFS write.
Only commit persists the writes. After an IndexedDB flush fails, staging remains
allowed but commit refuses with `STG-046`.
Updates are unavailable through database/autocommit, `prepare` and the REPL
(`API-028`); database `query` returns `API-012`, and read-only autocommit returns
`API-014`. See the
[`execute_with` contract and executable example](https://docs.rs/minigraf/^3.0.0-alpha/minigraf/db/struct.WriteTransaction.html#method.execute_with)
and [Update reference](https://project-minigraf.github.io/minigraf-docs/v3.0.0/datalog-reference/#update).

Both `:max-work` and `:max-writes` are required non-negative integers. They are
statement budgets, not `OpenOptions` overrides. Zero is a real limit, not
unlimited: zero work can succeed if discovery inspects nothing, while an empty
match can still exhaust work; zero writes permits only an empty delta.

`:max-work` charges discovery only:

- Every inspected stored version, including dead versions, lookahead, setup
  and cost probes.
- Every examined intermediate candidate, including rejected candidates and
  repeated probes; dictionary enumeration entries; template attempts before
  deduplication.
- One counter shared across operators, rewound subplans and recursive rounds.

Index routing, exact dictionary lookups and fixed prefix-end probes are excluded,
as are applying the accepted delta, promotion and commit. Lazy staged-read
catch-up is also excluded from work and the byte meter: the first read may make
one unbudgeted pass over facts staged since the last read. Repeated reads reuse
the cache; discovery scans are still charged. Counts can differ by plan,
representation and release. This is not a time, CPU or I/O limit.

For checkpointed history, `update` discovery walks and charges the same
versions whether a previous query warmed the key or not. The shortcuts for
ordinary current reads also leave pending and staged discovery charges unchanged.

`:max-writes` counts distinct assertions plus retractions after exact-triple
deduplication, including retractions of absent triples. It is checked after
discovery, not as an early-stop or memory bound. An assert/retract conflict
(`QRY-018`) takes precedence over write exhaustion (`QRY-017`); work, memory or
other discovery errors may stop discovery first.

`:query-memory-limit` uses the database limit if omitted, unlimited by default.
It estimates retained operator state, bindings, the delta and deduplication state;
it is not a total memory ceiling. Discovery temporaries are bounded in entries
by charged work, not bytes. Payload sizes, simultaneous representations, container
overhead and fixed-batch exclusions also matter. Already-resident staging indexes
and working trees are not query memory. Pending/staged value probes can inspect
all pending/staged facts of the selected attribute
([#762](https://github.com/project-minigraf/minigraf/issues/762)); durable and
large working-tree value probes remain target-local.

The optional `:query-memory-limit`, `:max-derived-facts` and `:max-iterations`
sections obey [`allow_overrides`](#allow_overrides); a disallowed override returns
`API-025`. In particular, `:query-memory-limit` is not allowed by default.

| Update slot position | `BindValue` |
|---|---|
| `:max-work`, `:max-writes` | `Val(Value::Integer(n))`, `n >= 0` |
| Template attribute | `Val(Value::Keyword(...))`, a real attribute |
| `:valid-from`, `:valid-to` | `Timestamp`, Unix milliseconds |

Names omit `$`; unused bindings are ignored and duplicate names use the last
binding. Missing bindings are `API-022`; wrong types, including non-integer
work/write cap bindings, are `API-024`. A negative or non-integer cap literal,
or a negative integer cap binding, is `PRS-115`. A `:where` attribute slot
remains `API-023`.
`execute_with` accepts only queries and updates (`API-029` for other commands,
even with empty bindings); plain `execute` does not fill slots (`API-010`).

Discovery reads one pre-statement view including earlier statements, never its
own delta. Templates preserve stored types and must be exactly `[E A V]`.
Attribute variables may be bound to Keywords in value positions; pseudo-attributes
are invalid (`QRY-020`). There is no implicit replacement: use explicit retract
and assert templates. Retractions withdraw whole triples; assertions use
`:valid-from` / `:valid-to`, defaulting to transaction time / forever.
`:valid-at` / `:any-valid-time` select matched data only. An empty match stages
nothing, and an otherwise empty transaction takes no transaction count. Asserting
an existing triple creates history as `transact` does.

Binding, parse, validation and discovery failures stage no fact effects; lazy
cache catch-up may still have occurred. These include `PRS-126`–`PRS-129`,
`QRY-012` (memory), `QRY-016` (work), `QRY-017` (writes), `QRY-018` (conflict),
`QRY-019` (registered callbacks, also through rules), `QRY-020` (invalid template)
and `API-019` (invalid window). Queries through `execute_with` may use callbacks.
Storage failures during application, promotion or finalization retain the
failed-handle rules: a failed handle refuses commit, rollback remains available,
and no partial statement is committed. Successful statements remain staged until
`commit()`. See the [error reference](ERROR_REFERENCE.md).

## `PreparedQuery` setters

`PreparedQuery::with_max_derived_facts(n)`,
`PreparedQuery::with_max_iterations(n)` and
`PreparedQuery::with_query_memory_limit(bytes)` replace the database values
that were copied when the query was prepared, for that statement. They are
application code, so `allow_overrides` does not gate them. An allowed
keyword in the prepared text, literal or slot, still overrides the setter.
`usize::MAX` means no limit.

```rust
let pq = db
    .prepare("(query [:find ?x ?y :where (reach ?x ?y)])")?
    .with_max_derived_facts(10_000)
    .with_query_memory_limit(16 << 20);
let rows = pq.execute(&[])?;
```

`PreparedQuery` is `Clone` (#872): `pq.clone().with_max_iterations(10)` gives
a second statement with its own limits and leaves `pq` unchanged.

## Language bindings

From v3.0.0 every binding exposes the override list, its default, the
`transaction_chunk_facts` and `max_iterations` open options and the three
setters (#872). Each setter returns a new prepared query and leaves the one
it was called on unchanged. The default list is read from
`Overridable::DEFAULTS`, never written out again in a binding. `TxOptions`
reaches the bindings with binding write transactions (#824).

| Binding | Override list | Default list | Open options | Setters |
|---|---|---|---|---|
| Python | `minigraf.open(..., allow_overrides=[Overridable.MAX_DERIVED_FACTS, ...])` | `minigraf.OVERRIDABLE_DEFAULTS` | `transaction_chunk_facts=`, `max_iterations=` | `with_max_derived_facts`, `with_query_memory_limit`, `with_max_iterations` |
| Java | builder `Minigraf.options().allowOverrides(...)` | `Minigraf.OVERRIDABLE_DEFAULTS` | `transactionChunkFacts`, `maxIterations` | `withMaxDerivedFacts`, `withQueryMemoryLimit`, `withMaxIterations` |
| Android | `OpenOptions(allowOverrides = ...)` | top-level `OVERRIDABLE_DEFAULTS` | `transactionChunkFacts`, `maxIterations` | `withMaxDerivedFacts`, `withQueryMemoryLimit`, `withMaxIterations` |
| Swift | `OpenOptions(allowOverrides: ...)` | `Overridable.defaults` | `transactionChunkFacts`, `maxIterations` | `withMaxDerivedFacts(n:)`, `withQueryMemoryLimit(bytes:)`, `withMaxIterations(n:)` |
| Node | `allowOverrides: ['maxDerivedFacts', 'maxResults', 'queryMemoryLimit', 'maxIterations']` | `OVERRIDABLE_DEFAULTS` | `transactionChunkFacts`, `maxIterations` | `withMaxDerivedFacts`, `withQueryMemoryLimit`, `withMaxIterations` |
| C | `"allow_overrides": ["max_derived_facts", "max_results", "query_memory_limit", "max_iterations"]` in the options JSON | `minigraf_overridable_defaults()` (a JSON array) | `"transaction_chunk_facts"`, `"max_iterations"` | `minigraf_prepared_with_max_derived_facts`, `minigraf_prepared_with_query_memory_limit`, `minigraf_prepared_with_max_iterations` |
| Browser (`BrowserDb`) | none | none | none | `withMaxDerivedFacts`, `withQueryMemoryLimit`, `withMaxIterations` on `BrowserPreparedQuery` |

As in Rust, a missing override list means the default list and an empty one
refuses every override keyword; a list replaces the defaults rather than
adding to them. Counts are signed in the bindings, and a negative one is
`API-017`. The no-limit value of a setter is the one each binding already
uses for `query_memory_limit`: `i64::MAX` in Python, Java, Android and Swift,
`Number.MAX_SAFE_INTEGER` or more in Node, `SIZE_MAX` in C.

`BrowserDb` takes no open options, so it always runs with the defaults,
`Overridable::DEFAULTS` among them, and refuses `:query-memory-limit` in
query text. Its prepared queries' setters take a non-negative integer
number; at or above the platform's largest `usize` (2^32 − 1) it means no
limit, and a negative, fractional or non-finite number is `API-017`.
