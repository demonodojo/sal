# Sequence literals and fixed-size arrays — implementation plan

Status: draft; parser and bootstrap formatter groundwork only. This is not yet a supported language feature.

## Proposed surface

- `[e1, e2, ...]` (the ellipsis here denotes further comma-separated entries), including nesting, trailing commas and multiline expressions.
- Without an expected type a nonempty sequence produces `List[T]`; the element type must be consistent. An empty literal requires a concrete expected element type (including from an argument, a return, a field or an annotated binding). Reject heterogeneous elements rather than silently converting them.
- With expected `Array[T, N]`, the same syntax builds an inline fixed-length array. N is a nonnegative compile-time integer; length mismatch is E_TYPE. No implicit List/Array conversion. Zero length is valid.
- `[value; N]`: proposed repetition syntax. Evaluate value once; require Copy or an explicitly defined cloning operation (initial implementation Copy only); define effects and zero-length behavior before implementation.
- `[...xs, ...ys]`: proposed spread syntax; preserve order and use explicit ownership rules, not implicit cloning of an owned collection. Fixed arrays require statically known expanded lengths.
- `xs[i]`, `xs[i] = v`, nested places and iteration use existing ownership conventions; Copy values read by value, owned elements borrow or are explicitly moved by consuming iteration. Reject out-of-range constant indices when provable and check dynamic indices; panic effect only where required by existing effect rules.
- Distinguish prefix brackets, postfix indexing, explicit type arguments and `tensor[[...]]`. Preserve computed mapping keys.

## Implementation stages

- [x] Prefix brackets in bootstrap and selfhost parsers with a shared internal marker, source order and grouping; bootstrap formatter plus Rust parser/round-trip tests (not executed yet).
- [ ] Contextual type inference in both compilers. Handle nested literals, generic contexts, mixed literals and empty literals. Ensure marker cannot escape semantic lowering.
- [ ] Lower dynamic lists to existing allocation/push machinery, reserving exact capacity when available, with left-to-right, exactly-once evaluation in every expression position (including short-circuit, loops, lambdas, calls, and nested mapping literals). Preserve moves, drop flags, borrow checking and allocation effects; no new runtime ABI unless required.
- [ ] Resolve sequence indexing through the existing bracket dispatch rather than introducing conflicting syntax. Check reads, writes, nested places, references and evaluation order.
- [ ] Introduce the fixed-array type representation and nonnegative constant generic length in both compilers; type identity/mangling, substitution, layout/alignment/overflow, zero-sized values, Copy/drop/clone and ownership. Inline storage follows enclosing object's storage, not necessarily stack; no intrinsic heap allocation for scalar arrays. Avoid arbitrary length caps; reject nonrepresentable sizes.
- [ ] Implement code generation for LLVM and IR, safe dynamic bounds checking, verified bounds-check elimination, and array iteration. Validate all supported host/target layouts.
- [ ] Repetition, expansion, sequence protocols, standard integration, formatter/tooling and VS Code.
- [ ] Promote finalized semantics to SPEC.md. Add positive and negative language tests and ensure bootstrap/selfhost and LLVM/IR parity, memory, sanitizers and RSS gate. Keep [skip ci] during incremental development until instructed to activate CI; do not merge until authorized.

## Regression cases

- Empty with and without context; mixed element types; nested empty literals; literal in argument, return, field and generic specialization.
- Side-effecting elements, earlier moves followed by reads, short-circuit and loop reevaluation, drop of partially initialized owners, reassignment, nested maps and lists, arena export.
- Indexing with Copy and non-Copy elements, borrowed or mutable receivers, negative/oversized indices, replacement releases previous owner exactly once.
- Array lengths 0, 1, mismatch, large representable sizes, overflow, nested arrays, arrays of owning values; allocation-free scalar array construction and layout checks.
- Parser/formatter round trips with multiline entries, generic calls, computed map keys and tensors.
