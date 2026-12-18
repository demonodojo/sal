# Python-style dictionaries

Status: proposed / implementation in progress. This document tracks work; SPEC.md remains normative for implemented features.

Goal: familiar Python syntax on the existing typed, owned Dict[K,V], without dynamic typing, implicit shared ownership, or GC. Keep existing APIs compatible.

## Roadmap

- [ ] P1: literal {k: v}, typed empty {}, multiline/trailing commas, homogeneous contextual inference, nesting and duplicate keys (last value wins; evaluate every expression once left to right). String/Int/Symbol keys as today. alloc effect.
- [ ] P2: subscript read/write; absent direct read panics, assignment inserts/replaces. Copy values read by value; non-Copy values are borrowed; explicit clone or pop for ownership. Mutable subscript place supports nested fields/dicts; enforce loans and drops. Keep get(k) returning owned Option[V].
- [ ] P3: membership in/not in (non-consuming, comparison precedence), del (panic on absent), compound assignment (evaluate receiver/key once; no write on failure), len(d) where compatible with current builtins.
- [ ] P4: insertion-order guarantee across runtime targets; replacement preserves position, removal/reinsertion appends, growth/clone preserves order. Keep average O(1) hash access where available.
- [ ] P5: non-consuming direct key iteration (explicitly document distinction from owned List iteration); items() borrowed pair iteration, no intermediate clones, mutation forbidden while loan active. Preserve current keys()/values() owned snapshots. Pair destructuring in for header.
- [ ] P6: get(k, default), pop(k), pop(k, default), popitem(), setdefault, update, clear, copy, fromkeys. Missing required pop/popitem panics; pop transfers value. Defaults eagerly evaluated, unused owned arguments dropped. Explicit clone requirements for non-consuming merge/copy.
- [ ] P7: dictionary comprehensions, optional filters, nesting; typed inference, ownership of yielded values, deterministic evaluation order.
- [ ] P8: union | and |=, literal ** unpacking; right wins, preserve order, explicit clone restrictions for non-Copy values. Consider Hash protocol separately after core completion.
- [ ] P9: audit docs, editor tooling, formatter, standard linter, bootstrap/selfhost parity, Linux/Soso runtime, diagnostics, memory and effects; full release gate only when requested.

## Implementation constraints

Braces delimit expressions only, never blocks. Preserve existing grammar for symbols (colon before a symbol name versus separator after a key), type arguments and bitwise operators. Do not silently change existing dictionary method signatures. Use existing effect system, ownership/drop glue, and region allocator. Reject invalid key types, mixed types without explicit Value variants, insufficient empty-literal context, invalid borrow/move and missing effects. No implicit deep copy for indexing. Preserve the existing key-copy behavior of put. For iterators, do not allow mutation while a borrowed slot is live; avoid invalidation during growth. Check all runtime targets and both compilers before marking a phase done.

## CI policy

Accumulate commits in one draft PR, every commit with [skip ci]. Do not manually trigger workflows or merge until requested. GitHub skip directives apply to push/pull_request but not all event types; do not disable repository-wide CI. Add tests alongside changes; expected-failure tests are explicitly marked until supported, and must be promoted once passing.

## Validation checklist

Positive and negative conformance cases for every syntax; evaluation order with side effects; duplicate key drops; empty/contextual inference; nested owned values, move/borrow and clone restrictions; absence and effect diagnostics; iterator invalidation; ordering after resize, removal and clone; formatter round-trip and parity; sanitizer/instrumentation and Soso target when CI is enabled.
