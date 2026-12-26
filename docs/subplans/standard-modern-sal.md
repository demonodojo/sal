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
  checks exact arity (including zero-argument getcwd_str). Tests pending.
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
  order of assignment versus calls. Other operands keep
  the existing method conversion and its evaluation order. Preserve get/Option semantics, ownership,
  evaluation order, map type, duplicate keys and effects; do not mechanically
  replace get by indexing or owned snapshots by borrowed iteration.
- [ ] Evaluate modernizing the linter's own data structures with typed maps,
  methods and iteration; benchmark before changing hot paths.
- [ ] Add implicit shared-self style support only after compiler PR #41 lands
  and its syntax is supported by both compilers. Keep mutable and consuming
  receivers explicit.
- [ ] Update style documentation; ensure JSON spans, ranged fixes, comment
  preservation, idempotence and semantic regression tests.
- [ ] Validate with cargo test --test standard -- --test-threads=1, standard
  check on changed SAL sources, then the full CI gate on the exact final SHA.
  Do not merge without authorization or relax existing tests.

## Validation

Changes have not been executed locally. CI for e0573f9 was queued (run 51930305689) before the indexed-write change. Keep the work items open until
the corresponding tests pass.
