# Hybrid dictionary syntax (JavaScript + Python)

Status: proposed / implementation in progress. This document tracks work; SPEC.md remains normative for implemented features.

Goal: JavaScript-style construction and access with Python-style iteration and comprehensions on the existing typed, owned Dict[K,V], without dynamic typing, implicit shared ownership, or GC. Keep existing APIs compatible.

## Roadmap

- [ ] P1: literal entries per grammar below, typed empty {}, multiline/trailing commas, homogeneous contextual inference, nesting and duplicate keys (last value wins; evaluate every expression once left to right). String/Int/Symbol keys as today. alloc effect.
- [ ] P2: subscript and String-key dot read/write; absent direct read panics, assignment inserts/replaces. Copy values read by value; non-Copy values are borrowed; explicit clone or pop for ownership. Mutable subscript place supports nested fields/dicts; enforce loans and drops. Keep get(k) returning owned Option[V].
- [ ] P3: membership in/not in (non-consuming, comparison precedence), delete (return Bool like remove; absence is false), compound assignment (evaluate receiver/key once; no write on failure), len(d) where compatible with current builtins.
- [ ] P4: insertion-order guarantee across runtime targets; replacement preserves position, removal/reinsertion appends, growth/clone preserves order. Keep average O(1) hash access where available.
- [ ] P5: non-consuming direct key iteration (explicitly document distinction from owned List iteration); items() borrowed pair iteration, no intermediate clones, mutation forbidden while loan active. Preserve current keys()/values() owned snapshots. Pair destructuring in for header.
- [ ] P6: get(k, default), pop(k), pop(k, default), popitem(), setdefault, update, clear, copy, fromkeys. Missing required pop/popitem panics; pop transfers value. Defaults eagerly evaluated, unused owned arguments dropped. Explicit clone requirements for non-consuming merge/copy.
- [ ] P7: dictionary comprehensions, optional filters, nesting; typed inference, ownership of yielded values, deterministic evaluation order.
- [ ] P8: union | and |=, literal ... spread; right wins, preserve order, explicit clone restrictions for non-Copy values. Consider Hash protocol separately after core completion.
- [ ] P9: audit docs, editor tooling, formatter, standard linter, bootstrap/selfhost parity, Linux/Soso runtime, diagnostics, memory and effects; full release gate only when requested.

## Agreed literal grammar

```text
dict_literal ::= "{" [dict_entry ("," dict_entry)* [","]] "}"
dict_entry   ::= IDENT ":" expr | STRING ":" expr | SYMBOL ":" expr
               | "[" expr "]" ":" expr | IDENT | "..." expr
```

- `{port: 8080}` and `{"port": 8080}`: literal String key. Identifier keys never read a variable.
- `{:ok: 200, :error: 500}` and `{:"some name": 1}`: literal Symbol keys, unchanged from SAL symbol syntax.
- `{[1]: "one", [2]: "two"}`: Int keys. A bare numeric key is E_PARSE, never coerced to String.
- `{[key]: value}`: evaluate the key expression exactly once, preserving its type. `{name}` abbreviates `{name: name}`; value ownership follows put.
- `{...defaults, port: 8080}`: spread in P8. Proposed ownership: spread an owned dictionary by move; explicitly clone to retain it. Borrowed spread requires a separately specified copy operation; never implicitly deep-copy a borrowed dictionary.
- `{[x]: x * x for x in 0..10}`: comprehension in P7, same key grammar.
- `d.port` is String-key indexing; `d.len()` remains a method call even if key "len" exists. Symbols use `d[:ok]`; other dynamic keys use brackets. No conversion between key types. No JS prototypes.
- `delete d.port` / `delete d[key]` remove an entry; keep existing remove API. Destructuring is deferred until ownership and missing-key behavior are specified.

Lexing: a colon following a complete key must be a separator, including whitespace before it and no whitespace after it. A leading symbol colon is part of the key; a following colon is the separator. Preserve symbol values such as `{state: :ok}` and nested literals; braces are grouping delimiters, not suites.

## Implementation constraints

Braces delimit expressions only, never blocks. Preserve existing grammar for symbols (colon before a symbol name versus separator after a key), type arguments and bitwise operators. Do not silently change existing dictionary method signatures. Use existing effect system, ownership/drop glue, and region allocator. Reject invalid key types, mixed types without explicit Value variants, insufficient empty-literal context, invalid borrow/move and missing effects. No implicit deep copy for indexing. Preserve the existing key-copy behavior of put. For iterators, do not allow mutation while a borrowed slot is live; avoid invalidation during growth. Check all runtime targets and both compilers before marking a phase done.

## CI policy

Accumulate commits in one draft PR, every commit with [skip ci]. Do not manually trigger workflows or merge until requested. GitHub skip directives apply to push/pull_request but not all event types; do not disable repository-wide CI. Add tests alongside changes; expected-failure tests are explicitly marked until supported, and must be promoted once passing.

## Validation checklist

Positive and negative conformance cases for every syntax; evaluation order with side effects; duplicate key drops; empty/contextual inference; nested owned values, move/borrow and clone restrictions; absence and effect diagnostics; iterator invalidation; ordering after resize, removal and clone; formatter round-trip and parity; sanitizer/instrumentation and Soso target when CI is enabled.
