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

## Derived-write budgets

`update` requires `:max-work` and `:max-writes`, each a nonnegative integer literal
or a slot bound to an integer. It runs only in an explicit native Rust write
transaction. The limits apply to one statement; exhaustion leaves its staged
state unchanged and the transaction usable.

`:max-work` charges one unit for each:

- Stored fact version inspected in committed, pending (including WAL replay),
  staged or large-transaction working storage. Dead versions, lookahead, shadow
  sets, value maps, keyword probes and cost/order probes count.
- Intermediate candidate examined by an operator, including rejected derived
  rows, residual join rejections and every repeated or cached probe examination.
- Template instantiation attempted, before deduplication.

Dictionary enumeration also counts. Index routing, exact dictionary point
lookups and a fixed number of prefix-end probes per range do not. One counter
covers all operators, correlated rewinds, negation/disjunction bodies and recursive
rounds. Discovery stops when the next charge would exceed the cap (QRY-016).
Applying an accepted delta and flushing earlier statements during promotion are
outside discovery. Counts can differ by plan and representation.

`:max-writes` limits distinct instantiated facts after deduplication, counting
assertions plus retractions, even retractions of absent facts (QRY-017). Neither
cap reserves storage in proportion to its value. Zero succeeds only when the
corresponding work or write count is zero; an empty match may still require work.
The write cap is checked after discovery, so an assert/retract conflict (QRY-018)
takes precedence regardless of binding order. Discovery continues past the write
cap under the work counter and memory meter; work, memory or other discovery
errors can stop it before a conflict is found.

Template attributes must resolve to a Keyword other than a pseudo-attribute.
They may be constants, `$slot` parameters or bound variables, including variables
bound to Keyword values in a pattern's value position. For example,
`:where [?e :destination ?attribute] :assert [[?e ?attribute 7]]` writes the
attribute named by the stored `:destination` value. Other resolved types and
pseudo-attributes fail with QRY-020.

`:query-memory-limit`, or the database setting when omitted, estimates retained
operator state, bindings, delta and deduplication state (QRY-012). Its existing
override gate applies. It is **not a total statement-memory ceiling**. Discovery
temporaries charge records or candidates before retaining them, so their entry
counts are bounded by charged work. Their byte use also depends on entry/payload
size, simultaneous representations, container overhead and the meter's existing
fixed-batch exclusions. Already-resident staged indexes and working trees are
transaction storage, not query memory.

Staged reads use incrementally maintained indexes. Pending/staged bound-value
probes may inspect all pending/staged facts of the selected attribute
([#762](https://github.com/project-minigraf/minigraf/issues/762)); unrelated
attributes do not require rebuilding those structures. Ordinary queries have no
work counter.

The work/write caps take `BindValue::Val(Value::Integer(n))`, `n >= 0`;
a negative literal or bound value is PRS-115, a wrong bind type API-024,
and a missing binding API-022. Values saturate to `usize::MAX` on 32-bit
systems. They are required statement budgets, not overrides of database
settings. `:max-derived-facts` and `:max-iterations` retain their query
meaning and `allow_overrides` gate; `:max-results` is not accepted in updates.
`:valid-from`/`:valid-to` slots take only `BindValue::Timestamp`.

Durable and large working-tree bound-value probes remain target-local under
same-attribute growth. Discovery/validation errors leave earlier statements
readable and the transaction usable. Storage failures while applying,
promoting or finalizing the accepted delta retain failed-handle semantics:
commit is refused, earlier completed statements remain readable and rollback
is available. No part of the failed statement is committed.

Maintaining staged read indexes moves work to statement acceptance. The
10,000 one-fact statement fixture measured 38.0–42.3% higher staging medians
than `de068550d`; this is a known cost for many small statements, not a claim
about every workload. See the [measurements](testing/944-derived-writes.md#staging-cost).
