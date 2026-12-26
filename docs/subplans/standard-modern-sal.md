# Modern SAL style in standard

Base: main at `8f7899d2a8fc61f1536aa4d9462777d867c4bb81`. Keep this work independent of compiler fixes.

## Work items

- [ ] Make existing cops safe on mapping literals, computed keys, nested maps,
  spreads, comprehensions, subscripts, membership, union and compound writes.
  First implementation: count braces in the Style/Method argument scanner;
  regression fixtures cover nested literals and the comma in pair iteration.
  Style/Method now also skips calls containing comments instead of deleting them.
- [ ] Audit shared tokenization and argument scanning (including Style/StdApi,
  strings, comments and multiline syntax). Style/StdApi now scans all three
  delimiter types, skips quoted strings, refuses comments in rewrites and
  checks exact arity (including zero-argument getcwd_str). StdApi now also
  skips qualified calls and local definitions. Method, StdApi and MapWrite
  now share one argument scanner with a stack of expected closing
  delimiters. It records the first two top-level commas, rejects mismatched
  nesting, empty/trailing arguments and comments, and ignores quoted
  delimiters. Existing generic-type scanning remains separate.
- [ ] Prefer idiomatic mapping literals, membership, iteration and comprehensions
  where equivalence can be proven. First rule: Style/EmptyMap rewrites an
  empty Dict constructor only when a same-line let annotation supplies the
  exact key/value types. Unannotated bindings and different type spellings
  stay untouched. Style/MapMembership converts unqualified dict_has with a
  bare receiver and literal key to parenthesized in/not in (only in files
  without imports or other uses of the builtin name that could shadow it).
  Style/MapDelete converts the same restricted dict_remove cases to a
  parenthesized delete expression, preserving the Bool result. Execution
  regression tests compile and run both input and output fixtures.
  Style/MapWrite converts dict_put to an indexed assignment only for a
  bare receiver and non-allocating literal key/value, as a standalone
  statement outside delimiters. This preserves the reverse evaluation
  order of assignment versus calls. Style/MapLiteral combines a typed empty
  literal and consecutive same-indent literal writes, retaining duplicate
  keys in source order. Comments, calculated operands, other statements and
  ambiguous block boundaries stop the rewrite. Style/MapComprehension
  recognizes a typed Dict[Int, Int] followed by a single indexed write in
  a constant integer range loop. Only the induction variable, integer
  constants, and simple pure arithmetic are supported. Empty ranges and
  execution equivalence are covered; calls, extra statements and comments
  stay untouched. Style/MapUnion converts an immediate standalone update
  on a freshly declared typed Dict literal into |= with a bare source map.
  Style/MapSpread folds an uncommented empty initializer and the same call
  into {...source}; it consumes the source once and keeps its entry order.
  Tests cover owned strings, duplicate keys, insertion order, comments and
  unproven receivers. General union expressions are deferred until type and
  move equivalence can be proven. Other operands keep
  the existing method conversion and its evaluation order. Preserve get/Option semantics, ownership,
  evaluation order, map type, duplicate keys and effects; do not mechanically
  replace get by indexing or owned snapshots by borrowed iteration.
- [ ] Evaluate modernizing the linter's own data structures with typed maps,
  methods and iteration. First internal changes: lexer indentation uses
  a real List stack instead of retained tombstones; patch index selection
  and greedy selection use range loops and a scalar edge instead of a
  recursive traversal and a one-element heap List. Preserve tie-breaking,
  ranges and ordering. The repeated-indent fixture exercises 256 sibling
  blocks. Patch application now assembles the selected non-overlapping
  positive-length spans from the original source in ascending order, with
  an accumulator and no full-file copy per patch. Zero-length or unusual
  spans keep the legacy path; range mapping and greedy selection remain
  unchanged. Regression tests cover many edits, nested fixes, UTF-8 bytes
  and ranged multipass edits. ConstFn now stores known and eligible names
  in typed Dict[String, Int] sets and uses membership rather than repeated
  linear searches. The candidate List still controls the fixed-point and
  diagnostic order; empty eligibility skips the token traversal entirely.
  A 64-element reverse dependency chain exercises the fixed point and
  idempotence. Method and StdApi share a token-based index of local fn
  declarations, including generic/extern declarations and whitespace in
  signatures. Mapping operator eligibility is indexed in one token pass
  instead of scanning the file per call. Method and StdApi traverse tokens
  iteratively in their original order. Tests cover shadowing and repeated
  calls with independent eligibility. UnusedBinding indexes lexical name
  occurrences per item with seen/repeated dictionary sets, including raw
  f-string interpolation names, and indexes local Drop declarations once
  per file. It retains the old conservative scope and last-statement checks.
  Tests cover isolated item scopes and 256 binding candidates. ConstFn
  uses a shared read-only Mapping[String, Int] membership helper; a test
  instantiates it for Dict and TreeMap. Keep the concrete Dict backend
  until benchmark evidence supports changing it.
- [ ] Add implicit shared-self style support only after compiler PR #41 lands
  and its syntax is supported by both compilers. Keep mutable and consuming
  receivers explicit.
- [ ] Update style documentation; ensure JSON spans, ranged fixes, comment
  preservation, idempotence and semantic regression tests.
- [ ] Validate with cargo test --test standard -- --test-threads=1, standard
  check on changed SAL sources, then the full CI gate on the exact final SHA.
  Do not merge without authorization or relax existing tests.

## Validation

CI run 51930305689 at e0573f9: area-standard passed 55 tests; kernels and drops failed standalone runtime linkage (sal_mask_select_count, sal_tensor_select_into), tracked by PR #40. Run 51930907598 at bc8e7a8e: area-standard passed 61 tests. Run 51931306506 at 77a78f16: area-standard passed 66 tests, including union/spread, indentation stack and patch selection. Run 51931627644 at 2d316728: area-standard passed 70 tests, including patch assembly and shared scanning. Run 51931957834 at 7c576e96: area-standard passed 73 tests, including ConstFn sets and symbol indexing. Run 51932374339 at d5ac7a91: the Dict/TreeMap generic helper regression passed, but area-standard failed to compile the linter (E_TYPE mapping key type mismatch at cop_unusedbinding.sal:22, borrowed String in indexed write). ub_note_name now takes the already-owned token slice by value, so indexed writes have an owned String key, with no added clone. Run 51932671853 at 92cf2a9e: area-standard passed 76 tests, including the owned-key fix, UnusedBinding and generic Mapping helper. Kernels/drops/rest still have the separate runtime linkage failure. Keep the work items open until
the corresponding tests pass.

## Reproducible standard benchmark

Use the same compiler and flags on the same host, with separate checkout
directories. Compare 7c576e96 (all mapping rules and symbol indexing) with the
final optimization revision; do not compare against the pre-feature baseline
because the expected fixes differ. Build each native linter directly, e.g.:

```sh
cargo build --release --locked --bin sal
target/release/sal build --release standard/main.sal -o /tmp/standard-before
# In the other checkout, with the same compiler and flags:
target/release/sal build --release standard/main.sal -o /tmp/standard-after
python3 benches/standard.py --before /tmp/standard-before --after /tmp/standard-after \
  --before-rev 7c576e96 --after-rev "$(git rev-parse HEAD)" \
  --runs 7 --output target/bench/standard/comparison.json
```

The runner validates exact output bytes before accepting any sample, warms both
binaries, alternates measurement order and records elapsed milliseconds and GNU
time peak RSS in KiB. It excludes wrapper/compiler startup. The first measured result is recorded below.

The experimental `standard benchmark` workflow runs on changes to this PR's
standard sources or benchmark harness. It checks out the pinned baseline and
exact candidate head, compiles both native linters with the candidate compiler,
and uploads the JSON measurements and a self-check log. It measures elapsed
time, user+system CPU time, and peak RSS. The self-check records diagnostics without rewriting files and now requires
all standard/*.sal sources to have zero findings.
This is separate from the existing full CI gate and does not relax its tests.


### Measured result (2026-12-26)

Workflow run 51932671892, artifact 17906066815. Baseline
`7c576e967900c8ae91de39927cc577fe61705f3b`; candidate
`92cf2a9e3efd327fab2eb94aac748ebb45fce900`. Linux
7.0.0-1024-azure x86_64, glibc 2.43, seven samples per revision and
size, release builds with the same compiler, exact output verified.
CPU model was not reported. Wall and CPU time are medians, RSS is
the maximum across the seven measurements (KiB).

| Groups | Input bytes | Wall ms before/after | CPU ms before/after | Peak RSS before/after | Speedup |
| ---: | ---: | ---: | ---: | ---: | ---: |
| 64 | 7041 | 18.50 / 5.64 | 10 / <10 | 2668 / 2668 | 3.28x |
| 256 | 28629 | 226.19 / 17.50 | 220 / 10 | 4940 / 4972 | 12.93x |
| 1024 | 115485 | 3472.55 / 69.06 | 3460 / 50 | 13472 / 13672 | 50.28x |

The small CPU sample is below GNU time's reporting resolution (0.01 s).
The largest workload has approximately 1.5% higher peak RSS and 98% lower
wall time. These are measurements of the synthetic mixed-binding workload,
not a general guarantee for all source files. Retain Dict indexes; a switch
to TreeMap has no demonstrated benefit here.

Self-audit at 92cf2a9e: 14/15 source files clean, one Style/Elsif finding
in std_arg1. The subsequent change applies that correction and makes the
audit strict. Its validation is pending.
