# Sequence literals and fixed-size arrays — implementation plan

Status: draft; parser, bootstrap formatter and initial List inference/lowering in both compilers published. Not yet a supported language feature; execution tests and parity remain pending.

## Proposed surface

- `[e1, e2, ...]` (the ellipsis here denotes further comma-separated entries), including nesting, trailing commas and multiline expressions.
- Without an expected type a nonempty sequence produces `List[T]`; the element type must be consistent. An empty literal requires a concrete expected element type (including from an argument, a return, a field or an annotated binding). Reject heterogeneous elements rather than silently converting them.
- With expected `Array[T, N]`, the same syntax builds an inline fixed-length array. N is a nonnegative compile-time integer; length mismatch is E_TYPE. No implicit List/Array conversion. Zero length is valid.
- `[value; N]`: proposed repetition syntax. Evaluate value once; require Copy or an explicitly defined cloning operation (initial implementation Copy only); define effects and zero-length behavior before implementation.
- `[...xs, ...ys]`: proposed spread syntax; preserve order and use explicit ownership rules, not implicit cloning of an owned collection. Fixed arrays require statically known expanded lengths.
- `xs[i]`, `xs[i] = v`, nested places and iteration use existing ownership conventions; Copy values read by value, owned elements borrow or are explicitly moved by consuming iteration. Reject out-of-range constant indices when provable and check dynamic indices; panic effect only where required by existing effect rules.
- Distinguish prefix brackets, postfix indexing, explicit type arguments and `tensor[[...]]`. Preserve computed mapping keys.

## Sequence protocols

Follow the nominal mapping protocol model in `std/collections/mapping.sal`, with compiler-provided evidence for native containers and explicit opt-in for user-defined types. Do not equate the bracket syntax with a concrete runtime representation.

- `Sequence[T]`: `len(&self) -> Int`, `at(&self, index: Int) -> &T ! panic`. Zero-based positions, logical order; Copy reads produce values when appropriate. No mandatory random-access complexity guarantee.
- `MutableSequence[T]`: `at_mut(&mut self, index: Int) -> &mut T ! panic`, and replacement through the mutable place. Requires matching `Sequence[T]`; the old owned element is dropped exactly once. Does not imply resizing.
- `GrowableSequence[T]`: owned insertion/append, removal transferring ownership, and clearing. Requires matching sequence/mutable-sequence contracts. Specify allocation and failure effects per operation before finalizing signatures.
- `SequenceBuilder[T]`: opt-in literal construction for arbitrary owned dynamic sequence targets, including immutable persistent sequences; consuming builder operations analogous to `MappingBuilder` (`build_empty`, `build_append`). Each argument transfers ownership, in source order. No default requirement that a builder be a mutable or growable sequence. A target must also implement matching `Sequence[T]`.
- `IterableSequence[T]`: ordered traversal, borrowing elements from self and optionally a separate consuming iteration contract. Finalize cursor/iterator protocol and lifetime/effect signatures before adding it; do not require a heap-allocated `List` snapshot to traverse an inline array.

Native `List[T]` should supply read, mutable, growable, builder and iterable evidence. Native `Array[T, N]` supplies read, mutable and iterable evidence, not growable or the empty/append builder. Fixed-size construction is a separate compiler path until constant-length generic and fully initialized value construction are available; no fake partially initialized array or heap staging. Evaluate a future fixed-size builder contract separately. A custom type that only supplies Sequence can support indexing but cannot be a literal target; one that supplies SequenceBuilder can be an immutable literal target. No structural matching or implicit conversions. Preserve explicit borrowing, ownership, checked bounds and actual effects across all dispatch paths.

Both compilers must resolve the same nominal evidence and diagnostics; add protocol tests for missing contracts, wrong element type, immutable custom builders, generic bounds, imports, and borrowed vs consuming traversal. Test interoperability without weakening existing Mapping dispatch: a type claiming both contracts must resolve integer bracket access unambiguously or produce an explicit diagnostic. The native List/Array construction paths must not depend on dynamic dispatch or a heap allocation for scalar fixed arrays.

## Common Collection[T] abstraction

Separate generic borrowed traversal from positional access, resizing and construction. Collection is a semantic contract over elements, not necessarily a sequence; sets can iterate without indexing, and mappings expose entries (or explicit keys/values views), not implicitly values alone.

- A common borrowed traversal capability (cursor or iterator) should be shared by Collection, Sequence and set-like containers. Keep order defined by each container; unordered containers do not promise a stable order.
- Provided algorithms: len/is_empty (where length is available), each, any/all, find, fold/reduce, map and filter. Use generic callbacks and ordinary ownership rules, with borrowed input elements and an owned accumulator/output; no hidden clone. Define short circuit and empty input semantics. Reduce with an explicit initial accumulator returns it for an empty collection.
- A generic map/filter may return List[U] or List[T] as the initial portable default, with explicit allocation effect. A shape-preserving native Array map must return Array[U,N] without heap allocation for scalar results; array filter cannot generally preserve a fixed length. Prefer a separate shape-preserving or target-builder operation, not a falsely universal Self return type for map.
- Reuse the same implementations as existing List algorithms where possible. Do not introduce unconditional allocation or a heap snapshot for reduce, traversal or predicates. Preserve callback effects, checked bounds and specialization; do not make an effect-free generic signature hide allocation/panic/io by callbacks.
- SAL does not currently have a general protocol inheritance/associated-type mechanism for this design: start with independent nominal contracts and explicit matching evidence; investigate provided generic methods and effect propagation before finalizing the Collection signatures. Do not register native protocol evidence until method dispatch is actually implemented.

## Implementation stages

- [x] Prefix brackets in bootstrap and selfhost parsers with a shared internal marker, source order and grouping; bootstrap formatter plus Rust parser/round-trip tests (not executed yet).
- [ ] Contextual type inference in both compilers. Initial support for inferred nonempty lists and explicitly contextual empty/nested lists is implemented in both compilers (unvalidated). Handle nested literals, generic contexts, mixed literals and empty literals. Ensure marker cannot escape semantic lowering.
- [ ] Lower dynamic lists to existing allocation/push machinery (initial lowering in both compilers uses ordinary list_new/list_push; capacity optimization and validation pending), reserving exact capacity when available, with left-to-right, exactly-once evaluation in every expression position (including short-circuit, loops, lambdas, calls, and nested mapping literals). Preserve moves, drop flags, borrow checking and allocation effects; no new runtime ABI unless required.
- [ ] Resolve sequence indexing through the existing bracket dispatch rather than introducing conflicting syntax. Check reads, writes, nested places, references and evaluation order.
- [ ] Introduce the fixed-array type representation and nonnegative constant generic length in both compilers; type identity/mangling, substitution, layout/alignment/overflow, zero-sized values, Copy/drop/clone and ownership. Inline storage follows enclosing object's storage, not necessarily stack; no intrinsic heap allocation for scalar arrays. Avoid arbitrary length caps; reject nonrepresentable sizes.
- [ ] Implement code generation for LLVM and IR, safe dynamic bounds checking, verified bounds-check elimination, and array iteration. Validate all supported host/target layouts.
- [ ] Define and validate sequence protocol contracts and compiler-provided evidence for List/Array; contextual custom builders and nominal dispatch in both compilers.
- [ ] Common Collection traversal and provided map/reduce/filter/predicate operations; migrate existing List algorithms without regressions and design array shape-preserving map.
- [ ] Repetition, expansion, standard integration, formatter/tooling and VS Code.
- [ ] Promote finalized semantics to SPEC.md. Add positive and negative language tests and ensure bootstrap/selfhost and LLVM/IR parity, memory, sanitizers and RSS gate. Keep [skip ci] during incremental development until instructed to activate CI; do not merge until authorized.

## Regression cases

- Empty with and without context; mixed element types; nested empty literals; literal in argument, return, field and generic specialization.
- Side-effecting elements, earlier moves followed by reads, short-circuit and loop reevaluation, drop of partially initialized owners, reassignment, nested maps and lists, arena export.
- Indexing with Copy and non-Copy elements, borrowed or mutable receivers, negative/oversized indices, replacement releases previous owner exactly once.
- Array lengths 0, 1, mismatch, large representable sizes, overflow, nested arrays, arrays of owning values; allocation-free scalar array construction and layout checks.
- Parser/formatter round trips with multiline entries, generic calls, computed map keys and tensors.

## Checkpoint: initial List language regression fixtures

- Added direct argument context to bootstrap inference (ordinary and explicit generic calls, non-generic struct fields and function values). The selfhost ordinary function path already propagates expected types; remaining constructor/function-value contexts and generic corner cases need parity tests.
- Both compilers now infer from a nonempty list when its expected List element contains an unresolved generic placeholder. Empty unresolved lists are still errors.
- Collection expansion shares allocation-effect accounting and comprehension traversal.
- Added language fixtures for ordered element evaluation, empty return/argument contexts, nested lists, moved strings, short-circuit evaluation, heterogeneous values, missing context and allocation effects. None has been run yet.

## Checkpoint: nominal sequence construction

- Added five explicit contracts in `std/collections/sequence.sal` (borrowed iteration only for now; consuming traversal remains separate). Growth initially exposes push, pop and clear, not arbitrary insertion/removal.
- Both compilers resolve a custom literal target by matching Sequence[T] and SequenceBuilder[T], with no MutableSequence requirement; consuming build_empty/build_append calls replace the owning temporary after each element. Native List retains its dedicated path.
- Native protocol evidence, generic dispatch for built-in types, mutable/growable/iterable relationship checks and bracket/iteration dispatch are still pending. No runtime claims are registered ahead of their implementation.
- All changes remain unvalidated; tests and parity must be executed before merging.

## Checkpoint: reuse the existing Collection protocol

The prelude already contained Collection[T], with provided map/reduce/filter/each/any/all/count implementations for List. No parallel Collection protocol or second set of algorithms is introduced.

- Separated legacy List mutation requirements (set/push/pop) into ListMutation[T]. List still has all its concrete methods and claims both protocols. A generic function relying on mutation under a Collection bound must now request the separate capability; this is an intentional draft API change.
- Added provided is_empty and find_index (first matching position or -1, with no element cloning). Existing filter keeps its documented clone behavior; a genuinely borrowing find and general cursor traversal are still to be designed.
- Added nominal evidence from explicit generic builtin impl headers, with parameter substitution in both compilers. This avoids inventing evidence for unimplemented sequence operations. Generic dispatch and module visibility need execution tests.
- Collection currently still requires dense get/len traversal, and generic map returns List[U]. The cursor migration and shape-preserving Array map remain pending. No new callback-effect system was introduced.

## Checkpoint: initial native List bracket operations

- Both compilers have an initial direct List adapter for scalar reads and element replacement (including owned replacement) through existing list_get/list_set operations. Index must be an owned Int. Shared receivers cannot be written. Runtime bounds checks are reused.
- Assignment shares RHS-before-place lowering, including computed indices before the exclusive receiver loan. Mapping membership, deletion, unions and dot access are not extended to List.
- Pending: borrowed non-scalar reads, explicit index loans, compound updates, nested/mixed paths, temporary receivers, nominal Sequence/MutableSequence selection, fixed Array representation, and bounds-effect parity. Existing get/set remain available.
- New fixtures have not been executed.

## Checkpoint: borrowed List elements and compound updates

- Initial persistent borrowed reads for owned String/Bytes and supported nested container values reuse ordinary list_get origin tracking. Require owned local receiver and inert Int index for now; arbitrary borrowed receivers, nominal elements and nested place traversal still require validation. Explicit index loans are not implemented.
- Direct numeric compound assignment lowers to one existing list_get(&mut xs, i) slot loan followed by RHS evaluation and dereferenced store. Computed index is evaluated once before the loan. No new runtime ABI. Borrowed/nested receivers remain deferred.
- Regression fixtures cover borrowed reads, conflicting live loans, numeric compound operations and single index evaluation. All are unexecuted.

## Checkpoint: nested native List scalar reads

- Initial nested List reads use a scoped chain of ordinary borrowed list_get locals, returning only a scalar. No fixed nesting-depth cap, heap snapshot, clone or new runtime ABI. Require an owned local root and indices that are Int literals or locals. Mixed mapping paths, escaping interior borrows, effectful indices, nested mutation and explicit index loans remain deferred until ownership/parity validation.
- Added direct two- and three-level fixtures plus invalid path cases; unexecuted.

## Checkpoint: nested native List replacement

- Initial nested writes in both compilers bind the RHS before acquiring exclusive List path loans, then use ordinary list_get mutable slots and list_set within a lexical block. No interior reference leaves the block, no clone or new runtime ABI, no fixed depth limit. Only owned local roots, pure List paths, Int literal/local indices and supported owned leaf types are enabled.
- Added scalar, three-level, RHS-read-before-write, owned String replacement and conflicting loan fixtures. All are unexecuted. Reborrow lowering, source spans, drop and backend parity need validation before broadening to effectful indices, borrowed roots, mixed paths and nested compound operations.

## Checkpoint: nominal positional bracket dispatch

- Both compilers select custom Sequence[T] claims for direct scalar reads and matching MutableSequence[T] claims for scalar replacement. Validate the concrete at/at_mut signatures (owned Int index, correct receiver and reference result, panic effect), not just method spelling. Reject receivers claiming both Mapping and Sequence for ambiguous brackets. Dot access and other mapping operations stay on their original path.
- Custom scalar replacement binds the RHS and index before taking the exclusive slot, then assigns through its dereferenced result. Native List path unchanged. Custom non-scalar, nested and compound operations, native protocol evidence and general iteration remain deferred. No runtime ABI added.
- New tests are unexecuted; check both compilers and ownership/effects before widening support.

## Checkpoint: checked inline-array layout foundation

- Added target-independent checked size/stride/alignment/index-offset arithmetic in bootstrap layout.rs and selfhost sem/array_layout.sal, without allocating storage. The caller supplies the target ABI element layout and maximum addressable object size; no arbitrary length cap. Zero-length arrays preserve element alignment; zero-sized elements have zero stride and still obey index bounds.
- Found and corrected an existing integer-token hazard: bootstrap silently converted out-of-range decimal magnitudes to zero, while selfhost multiplied unchecked. Both now reject magnitudes outside signed Int with a lexical diagnostic. The bound is the existing Int representation, not an array-specific policy; general signed-min literal spelling and general constant generics are separate issues.
- Fixed Array is not enabled as a language value. Type::Named currently takes only type arguments, unlike TypeArg::Dim for calls and tensor dimensions. A typed constant argument representation, parser/type-checker integration, storage, ownership, LLVM/IR lowering and parity remain necessary. No fake List-backed Array or temporary type encoding is exposed. Added layout and integer-range tests; not executed.

## Checkpoint: typed constant-length syntax foundation

- Added a dedicated FixedArrayType payload (element Type plus numeric length and span) and selfhost TFixedArrayType. The bootstrap constructor consumes the existing typed TypeArg::Type / TypeArg::Dim(Static) pair and rejects dynamic dimensions, type-valued lengths, missing/excess arguments and values outside Int range. Numeric lengths are not nominal names or encoded List arguments.
- Both frontends expose an isolated parse_fixed_array_type entry point, reusing normal element-type parsing and lexing. Bootstrap adds canonical source formatting, exact literal-count checking and checked layout delegation; selfhost adds exact count matching. Unit tests cover ordinary/nested existing element types, zero, maximum Int, malformed syntax, type/value distinction and count/layout failure. No tests executed.
- The normal executable Type enum and selfhost type-text consumers have not yet been migrated. The isolated parser does not make Array[T,N] legal in normal source declarations, does not yet support nested fixed arrays, and does not implement declared constant parameters such as N, constant expressions or generic inference. Next: integrate a dedicated Array variant through type traversal/substitution/qualification, enforce the type in both compilers, then enable native storage and code generation. Do not silently erase the length or lower to List.

## Checkpoint: constant length substitution foundation

- Introduced a separate FixedArrayLength (Literal or declared Parameter) and FixedArrayTemplate, with selfhost TFixedArrayTemplate. The isolated type parser accepts Array[T,N] only when N is explicitly supplied in the constant parameter scope; ordinary type names, unknown lengths, dynamic dimensions and expressions remain rejected. Concrete parse is now a specialization of this parser with empty constant scope.
- Added separate typed and signed-Int substitution environments, rejecting missing and negative bindings; zero is a valid explicit binding. Bootstrap exposes a canonical (element type text, length) specialization key and regression tests showing Array[List[Int],4] and Array[List[Int],8] retain different identities. Selfhost mirrors substitution and additionally validates parallel-list arity and duplicate constant bindings.
- This is type-template infrastructure, not general executable AST integration or source-level const declarations. Cannot safely add a new exhaustive Type variant across backends without build validation; normal Array value declarations remain disabled. No fake storage, no runtime allocation, no CI execution. Next: integrate the variant and type traversals under compile checks, then wire literal inference and ABI.

## Checkpoint: bootstrap AST integration, opt-in syntax only

- Added Type::Array(FixedArrayTemplate) to the bootstrap AST. The opt-in parse_with_array_types tooling entry point parses arrays in full program syntax, and isolated parsing now supports nested arrays. Normal executable parsing is unchanged; infer rejects an Array type at the type-check boundary. No backend ABI or storage implied.
- Added formatting, span handling, structural equality, type substitution, nested constant resolution, qualification/renaming, deprecation traversal and lifetime traversal. Specialization/ownership/export paths conservatively keep arrays disabled rather than classifying them as one-slot values or Copy. Added bootstrap tests for nested lengths, constant specialization and opt-in program format/parse.
- Selfhost still has only isolated type-text parsing/substitution from earlier checkpoints. The new AST case requires compilation and exhaustive-match auditing before enabling normal source syntax, then corresponding selfhost type consumers and actual aggregate lowering. No tests run; no source-level const declarations or code generation enabled.

## Checkpoint: selfhost nested array type-text consumers

- Selfhost opt-in parser validates nested Array length slots, including inside ordinary generic type arguments. The array-specific substitution walker resolves constant slots independently from ordinary type substitutions, accepts explicit zero, checks numeric overflow and binding arity, and rejects undeclared, negative or duplicate constant bindings. A second constant-only pass handles array types inserted by type substitution without substituting ordinary types twice.
- Added a type-text guard that excludes unqualified Array[...] from ordinary executable inference/specialization, including nested occurrences; named types such as ArrayList and qualified names are not matched. Does not enable native array declarations, backend allocation, or ownership semantics. The bootstrap AST is still unvalidated.
- Regression fixture exercises nested substitutions, separate namespaces, injected array type arguments and invalid lengths. No compiler/test execution; retain [skip ci]. Next: backend aggregate representation and complete executable type integration, with full build/parity checks.

## Checkpoint: native local Int array IR / backend cut

- Added compiler-only IR constructors for local, fully initialized Array[Int,N] storage, checked read and replacement. The existing Call envelope carries reserved $array_i64_* names and immediate length, mirrored by selfhost. These are not runtime functions. Validate literal count and target object size before construction; do not generate calls from user source yet.
- Bootstrap LLVM general emitter expands the internal operations to native [N x i64] stack storage, GEP, load/store, and unsigned bounds branch before address calculation. Selfhost C emitter mirrors with int64_t[N], signed-index rejection via unsigned comparison, and the same panic message. Empty arrays have no backing allocation and every access traps. No List descriptor or heap allocator is used for these operations.
- Restricted to straight-line local Int arrays with already evaluated operands. Storage identity is internal and must not escape, be merged, or be passed to another call; no loop/conditional lifetime lowering, array-by-value ABI, owned elements or source-level activation. Add tests directly constructing bootstrap IR and asserting emitted LLVM. Full compile/test execution not performed. Next: executable local literal lowering and validation of storage lifetime, then larger ABI/ownership work.

## Checkpoint: experimental bootstrap local Array source path

- Added a restricted source lowering for explicit local `let xs: Array[Int,N] = [...]` declarations in ordinary non-generic straight-line functions. Validate concrete length and layout, require literal initialization, infer each element and index as exact Int, implement reads, RHS-first scalar replacement and constant len(). Source array names never denote the internal storage identity; reject whole-array use, aliasing, borrows, capture, unsupported calls, rebindings, frozen writes and remaining Array nodes outside the supported declaration. No heap effect for construction; accesses require panic effect.
- The ordinary compiler's inference, effects and IR lowering recognize the reserved internal operations; IR uses the native local Int array builders from the previous checkpoint. Public opt-in bootstrap API compile_local_int_array_source shares the normal compile_source pipeline after parsing and lowering; the normal CLI/file path and selfhost source lowering remain gated. Do not claim general array ABI/ownership yet. Tests exercise source-to-IR, errors, count, exact element/index type, effect and nonescape. All unexecuted; [skip ci] retained. Next: mirror source lowering in selfhost, verify build and parity, and then enable default syntax with lifetime/ABI coverage.

## Checkpoint: experimental selfhost local Array source lowering

- Added a selfhost opt-in parse_local_int_array_program path with a restricted transformation of fresh, explicit local Array[Int,N] literal bindings, reads, RHS-first scalar replacement and constant len(). Compiler-generated storage identities replace source array names; reject whole-array escape, aliasing, shadowing, borrow, frozen writes, unsupported control flow and invalid length/layout. This standalone selfhost path currently additionally rejects imports and type declarations.
- Added exact Int operand validation in selfhost inference, internal result types and panic effects, and IR expansion to the existing native local Int array builders (immediate length is not evaluated as an SSA value). The default parser and CLI remain gated. Bootstrap and selfhost implementations still require compilation and source/IR/backend parity tests; no CI run. Added a focused selfhost source-lowering fixture; do not infer general Array support from this checkpoint.

## Checkpoint: reserve local array slots once per function activation

- LLVM and selfhost C now collect fixed-size array initialization sites recursively through the IR branches, loops and switch arms, reserving their backing slots in the function prologue. The existing initialization instructions only write already evaluated values and establish the local handle, at the original execution point. A loop cannot grow the stack by repeatedly executing alloca for a fixed array. Zero-length sites still reserve no element storage.
- Slot names derive from unique IR destinations, not runtime iteration counters. This is safe only while handles cannot escape the declaration's lexical scope; source-level nested scope lowering remains gated until that property is enforced. Added a direct IR regression verifying prologue reservation before a branch and stores only in the branch. Tests unexecuted; no source-level default activation or CI run.

## Checkpoint: lexical scopes for experimental local Int arrays

- Bootstrap local-array transformation now recursively visits supported if/elsif/else, expression blocks and while loops. Each block inherits a copy of the visible array binding environment; declarations do not escape the declaring block, but reads/writes of visible outer arrays remain allowed. Selfhost mirrors the lexical traversal and detection for supported raw AST expressions, retaining the standalone-program restriction. No whole-array copy, alias, reference escape or aggregate ABI. Unsupported raw constructs are rejected or remain subject to the existing Array type gate.
- Since the previous checkpoint reserves each backing slot once at function entry, loop-local literal elements are initialized each iteration without repeated stack reservation. Added bootstrap source-to-IR regressions for loop-local initialization, outer/inner access and out-of-scope use; no tests executed. General lexical lifetime markers, borrowing and ownership, support for other element types, and validation are still pending. Both source paths remain opt-in.

## Checkpoint: bootstrap lexical element loans (experimental)

- The opt-in bootstrap source transformation accepts fresh explicit local let bindings of &xs[i] and &mut xs[i] (with optional matching &Int / &mut Int annotation). A hidden Int index is evaluated exactly once and bounds-checked at acquisition even if unused; dereferences become native array slot reads/replacement. This is a local capability, not a first-class reference/address ABI. Passing, returning, copying, rebinding or taking another reference to the capability is rejected.
- Conservative whole-array lexical exclusivity: multiple shared loans may coexist, any exclusive loan conflicts with every other loan and direct element access; any loan blocks direct writes. Frozen arrays cannot be borrowed exclusively. Loans are inherited in nested blocks and discarded when their declaring block ends; no NLL or disjoint-index proof yet. Len is constant metadata. Added positive and negative bootstrap source-to-IR regressions and eager bounds-check coverage. Selfhost equivalent remains next, and all prior code still requires compilation and full CI. No default activation, no CI execution.

## Checkpoint: selfhost lexical element loan parity cut

- Selfhost experimental local-array lowering now models shared/exclusive element loans as scoped capabilities with a single evaluated hidden Int index and an eager bounds-checking read at acquisition. Reads through the loan and writes through a mutable loan lower to the same reserved operations as bootstrap. No address ABI, copying, rebinding, escaping or reborrowing.
- Conservative whole-array lexical conflicts mirror bootstrap: any active loan blocks direct writes; exclusive loans block direct reads and all further loans; multiple shared loans coexist. Nested scopes inherit loans and discard their own declarations at exit. Frozen arrays cannot be borrowed exclusively. Optional annotation must be a single matching &Int or &mut Int. Added selfhost AST regression fixtures for both valid forms, conflicts and eager checks. No CI or compiler execution; ordinary paths still disabled. Next: verify all accumulated changes, then consider provably disjoint indices and other element types.

## Checkpoint: provably disjoint local Array element loans

- Both experimental frontends record an optional statically known index on each lexical loan. Two accesses to the same array conflict when either is exclusive/writing, except when both indices are syntactic nonnegative in-bounds integer literals and unequal. Distinct arrays remain independent. Direct reads/replacements use the same overlap test, so independent slots can be updated while another slot is borrowed.
- Unknown indices (including variables, calls and arithmetic) remain conservatively overlapping; no constant propagation or dynamic alias assertion is introduced. Every acquisition still evaluates its index once and performs a bounds check. Frozen arrays, escape prevention and lexical scope are unchanged. Existing conflict fixtures now exercise the same index, with new positive disjoint and negative unknown-index cases in both frontends. No compiler/test execution, no default activation. Next: generalize scalar representation and validate the accumulated implementation.

## Checkpoint: exact scalar element types for local Array storage

- Generalized the experimental local Array literal frontend in bootstrap and selfhost to Int, Float, Bool and Symbol, including indexed reads/replacements and scoped element loans. Reserved internal AST operations retain the exact element type via a closed type suffix; inference requires exact owned element type on initialization/replacement and Int for storage identity/index. Read result type matches the element; loan annotations must match its type and mutability. No implicit numeric or Bool conversion.
- Existing native contiguous i64 word storage is reused in both backends: scalar Float values already travel as f64 bit patterns in the scalar ABI, Bool and Symbol use word values. No additional conversion or boxing introduced by Array operations. This is the scalar word ABI, not a packed Bool layout or arbitrary aggregate ABI. Existing internal IR names remain stable. Tests added for scalar reads/replacements, typed loans, mismatches and index types; not executed. Default CLI paths still gated. Next: verify accumulated changes and design aggregate/owned element layout and destruction.

## Checkpoint: inline aggregate layout and static word projections

- Added recursive scalar-word aggregate layout for nested fixed arrays and non-generic scalar-only structs, with checked total size, field offsets, lengths and strides. The Rust descriptor stores one child layout per homogeneous array, not one record per element; it validates every dimension and field on projection. Selfhost mirrors checked word counts and projection arithmetic. Reject unknown/unresolved types, owning fields, custom Drop, reference/lifetime types, recursive by-value layouts and C layout; these require their own ABI/ownership work. Zero-length arrays still require a valid element layout.
- Added a compiler-only FixedWordAggregateLocal builder on the existing native contiguous stack IR, with checked static scalar field/index projections. No heap storage or pointer per element, no array-of-struct source lowering yet. Runtime dynamic multi-dimensional accesses will require a per-axis bounds check before linearization; checking only the final flat index is insufficient. Added bootstrap layout/IR and selfhost arithmetic tests. No compiler/test execution, default paths unchanged, [skip ci] retained. Next: connect nested literal inference and per-axis index lowering, then struct construction/projections and owned-element destruction.

## Checkpoint: bootstrap rectangular scalar literals and dynamic axis checks

- Experimental bootstrap source lowering accepts rectangular nested scalar literals, validates each dimension's literal count, flattens scalar leaves in evaluation order and keeps shape separate from the total word count. Root len() returns the outer length. Full-rank reads/replacements and element loans use a checked linear offset; partial subarray values remain disabled. Statically valid all-literal indices can fold to a flat slot and participate in disjoint-loan checks. Other indices remain conservative.
- Added internal Array axis operation with exact Int type and panic effect, lowered to an unsigned bounds check before multiplication/addition and final flat access. LLVM and selfhost C emitters support the new IR operation. Each axis is checked independently, including statically invalid indices and zero-length dimensions. Added bootstrap source-to-IR regressions for shape mismatch, invalid-axis checks, dynamic read/write and partial subarray rejection. Selfhost source lowering for nested literals and struct elements remains pending; no build or tests executed, [skip ci] retained.

## Checkpoint: selfhost rectangular local scalar array source lowering

- Selfhost opt-in source path now retains a concrete rank/shape and total scalar word count, validates every nested literal dimension, and flattens scalar leaves in evaluation order. Root len() is the outer dimension. Index chains must select a full-rank scalar; partial subarray values cannot escape. Statically valid literal paths use flat constant slots for disjoint loans; all other paths remain conservative.
- Added checked axis operations in selfhost semantic inference, type text, effects and IR construction, targeting the existing C emitter's bounds branch. Dynamic index expressions are evaluated once in root-to-leaf order and checked individually before the final flat access. The selfhost uses Horner linearization, which is algebraically equivalent to bootstrap's suffix-stride sum for in-range indices, but may produce different IR text; exact parity still needs a follow-up and execution. Added source-lowering fixtures for nested literals, partial/malformed shapes, disjoint loans and dynamic index paths. No compiler/test execution, default paths unchanged, [skip ci] retained. Struct literals and owned aggregate ABI remain pending.

## Checkpoint: align selfhost dynamic linearization with bootstrap

- Replaced selfhost's prefix-product/Horner linearization with the same left-associated sum of individually checked indices multiplied by static suffix strides used in bootstrap. Reverse strides are computed once per lowering, using the validated suffix layout. A zero inner dimension yields zero outer strides; no potentially overflowing prefix product precedes its inevitable bounds failure. Zero-stride terms still evaluate and check the index. Static full-rank disjointness uses the same offset arithmetic.
- Added a regression ensuring both checks survive when an inner dimension has length zero. This removes the intentional formula discrepancy in the preceding checkpoint; actual IR text and runtime parity remain unverified. No build/test execution, no default activation, [skip ci] retained.

## Checkpoint: bootstrap local arrays of scalar-only structs

- Replaced shape-only binding metadata with the existing recursive inline word layout. Experimental bootstrap accepts direct positional struct constructors in array literals, recursively flattens fields in declaration/evaluation order (including nested arrays/structs where no residual unsupported declaration is needed), and emits a mixed initializer carrying compile-time scalar tags. Each leaf is type-checked exactly before lowering; tags are discarded in IR and only scalar words are stored. No intermediate heap struct is constructed. Local names shadowing a constructor are rejected.
- Field/index paths walk the actual layout and must end at a scalar. Each dynamic axis is checked before offset arithmetic; static field/axis paths can prove disjoint scalar loans even within one struct. Field reads/writes and loan annotations retain the selected field's type. Whole aggregate values, unknown fields, wrong constructors, owner/destructor/reference layouts and residual Array declarations outside the supported local cut are rejected. Added bootstrap source-to-IR tests for mixed fields, dynamic projection, disjoint loans and invalid fields/types/escape. Selfhost source parity and build/runtime verification remain pending. No default activation or CI execution; retain [skip ci].

## Checkpoint: selfhost local arrays of scalar-only structs

- Selfhost opt-in standalone path accepts scalar-only struct declarations and direct positional constructors in local array literals. Uses the existing checked word-count and field-offset layout to flatten fields in declaration order. Mixed initialization carries the same Int/Float/Bool/Symbol scalar tags as bootstrap, verifies exact field types, and drops tags at IR lowering. No struct heap objects are needed for the array elements.
- Full scalar projection walks array axes and struct fields, retaining the selected scalar type and independently checking dynamic axes. Fully literal field/index paths prove disjoint slots for lexical loans. Unknown fields, whole aggregate escape, wrong constructor/arity, owner/Drop layouts and Array fields in standalone structs remain rejected. Added duplicate field rejection in selfhost layout and AST regression fixture. Imports, aliases and general aggregate ABI are still gated. No compiler/test execution, default paths unchanged, [skip ci] retained. Next: ownership-aware element layout and destruction, but accumulated code requires compilation/parity verification.

## Checkpoint: ownership-aware String layout and dense cleanup IR

- Separate opt-in owned-word layout accepts String owner words, including mixed scalar structs and nested arrays, without admitting them to existing scalar-only source lowering. Existing scalar aggregate builder explicitly rejects owner layouts. Compact owner-count/ordinal-to-offset helpers in bootstrap and selfhost compute which String slots belong to an initialized word prefix; rollback can visit them in reverse construction order without expanding homogeneous arrays. This models contiguous initialization only, not arbitrary moved-out holes or a general Drop policy.
- Added internal dense Array[String,N] replacement and prefix-cleanup operations, mirrored in both backends. Replacement checks the index before releasing the previous String via existing sal_free, then writes the already evaluated new owner. Prefix cleanup validates the count before touching storage, visits live slots from the end, clears them and releases their owners with a constant-size emitted loop; zero does not access storage. Caller must supply already transferred owners and guarantee the prefix is live and not cleaned twice. No source-level String array activation or cleanup insertion yet. Mixed-owner IR destruction still needs recursive/strided glue and explicit liveness integration.
- Regression tests cover mixed layout, large/empty arrays, initialized prefix and direct LLVM output. Selfhost layout fixture added. No compile/test execution; retain [skip ci] and experimental gates. Next: integrate owner transfer, scope exit/return/break/try and replacement with existing drop elaboration; then activate only after build/parity/memory checks.

## Checkpoint: native partial String array construction IR

- Added separate reserved storage and append operations for dense owned String arrays in bootstrap IR/LLVM and selfhost IR/C. Reserve creates a lexical backing slot in the function prologue, without reading, initializing or heap-allocating any element; zero capacity has no storage. Each construction starts with a caller-provided zero live prefix. The checked append stores a uniquely transferred owner into the next uninitialized slot without reading/freeing it, and returns the incremented prefix only after the store. Existing prefix cleanup can consume that prefix in reverse order.
- Added an LLVM emission regression for two initialized elements of a three-element array, checked indices, publication of the new prefix after each store, and no replacement free during append; layout rejection and zero-capacity reserve covered. Both compiler implementations remain uncompiled and untested. No source-level activation, no CI execution. The caller still must integrate prefix tracking with control-flow joins, owner transfer and general drop elaboration (normal scope exit, return, break, try); no arbitrary moved-out holes, custom Drop or array ABI is claimed. Retain [skip ci].

- Added the corresponding selfhost IR/C emission fixture: reserve/append/rollback, slot declaration before the first write, prefix updates after stores, checked cleanup, no previous-owner release during append and no zero-length backing slot. Fixture authored but not executed.

## Checkpoint: typed internal owner transfer operations

- Connected the existing dense owned Array reserve/append/replace/drop-prefix IR calls to compiler-internal AST inference, effect collection, type text and IR lowering in both compilers. Capacity remains a checked static Int immediate, storage and index/prefix are Int identities, and append/replace require an exact owned String (not a reference or a raw Int handle). Reserve and append return Int; replacement and cleanup return Unit. Checked operations carry panic, without an intrinsic allocation effect.
- Registered the final String operand as the only move in both ownership classifiers and the existing drop fact walkers (TransferBox, not TakeFields); all storage and length operands are reads for ownership purposes. Added bootstrap and selfhost move-classification regressions. These changes do not register an array guard in the live drop stack or expose source syntax. The frontend still must supply a valid dense prefix and prebind RHS/index when required, and arrange cleanup on all exits; do not activate String arrays yet. No compiler/test execution; retain [skip ci].

## Checkpoint: dense owned-array guards in common drop elaboration

- Both drop elaborators now register a fresh compiler-only reserve binding on the same live stack as existing owners, with static capacity metadata. The frontend contract is to declare the corresponding hidden prefix local (array_owned_prefix_name / owned_array_prefix_name) with zero before reserve and assign the returned prefix after each append. Cleanup reads the current prefix, not the initial value; zero is valid, and no separate Boolean flag or heap allocation is needed.
- Scope-end and explicit return release the guards interleaved with other live locals in reverse declaration order. Failing try uses the existing release snapshot, so a partially initialized guard is included before returning. Break is already desugared to structured exits before drop elaboration; integration is intended to reuse that path, not add a competing break handler. Guards do not escape or rebind; the metadata is per function, keyed by fresh compiler-generated names. Source lowering still does not generate these guard/prefix pairs, and no new source syntax is enabled. Build, parity and runtime validation remain pending; retain [skip ci].

- Added structural bootstrap regressions for reverse-order scope/return cleanup and failing-try release snapshots, and selfhost coverage of guard registration, zero capacity, nested-scope truncation and try release order. These tests are not execution or memory validation and have not been run.

## Checkpoint: opt-in dense String literal source construction

- The existing experimental local Array frontend now recognizes rank-one Array[String,N] only (both compilers). It checks concrete capacity and literal count, emits a fresh mutable zero prefix and a frozen backing identity, then one append assignment per element in written order. The new prefix is published only after that element has been evaluated and stored. The common drop elaborator registers the backing identity and reads the prefix on exit. Literal String storage uses the existing immutable string ABI (sal_free already ignores static literals); no heap allocation for backing storage.
- The recursive expression rewriter now accepts try with an unelaborated error path so an initializer can fail after earlier appends; source-to-runtime rollback is not validated. Owned source bindings only expose len(); reads, loans, replacement, whole-array escape, mixed-owner structs and nested owner arrays remain rejected. No default-path activation. Added bootstrap source-to-IR and selfhost AST regression fixtures (not executed), retain [skip ci].

- Added further bootstrap regressions for a failing try between appends, rejecting a second move of the same String, and break desugaring with cleanup inside the loop. Selfhost AST fixture checks that the try remains inside the second append, not evaluated ahead of the reservation. All regressions are authored, not run; end-to-end verification is still required.

## Checkpoint: dense String write-only replacement

- Both experimental frontends recognize direct subscript assignments on rank-one String arrays separately from scalar reads and lexical loans. The frozen/overlap check runs before accepting the target. Lowering binds the evaluated RHS to a fresh owned local, then evaluates the index exactly once into a separate local, then moves the RHS into the existing checked String replacement operation. The old slot is read and released only after the backend bounds check; the new owner replaces it and the dense prefix is unchanged.
- Keeping RHS and index as separate statements allows a failing try during index evaluation to see the new owner as live and the original array still intact. Selfhost preserves the removed subscript call position for move flags. No source reads, loans, slot moves, aggregate escape or public activation; bounds panic is the existing terminating runtime path, not unwinding. Added bootstrap source-to-IR and selfhost AST regression coverage for ordering and rejected projections/types, not executed. Retain [skip ci].

- Removed the accidental use of unsupported selfhost `continue` in the replacement branch; the scalar fallback is conditional on the owned target not being handled. Added a bootstrap regression requiring RHS release and prefix cleanup on a failing index try before replacement, with normal cleanup after replacement. No test execution.

## Checkpoint: String slot liveness and checked take IR

- Added an internal take operation with operands (storage, static capacity, initialized high-water prefix, index) and an owned String result. Both emitters validate the prefix and index before loading any word, reject an already moved slot, clear the word to zero, then hand the old owner to the caller without freeing it. The prefix is not decremented: destruction visits initialized words only, including zero tombstones (sal_free(0) is a no-op). Replacement can refill a hole without freeing a live owner there.
- Append and replacement reject null incoming owners before touching slot contents, reserving zero exclusively as a tombstone. Empty strings retain the runtime's existing nonnull immutable representation. Direct fully initialized IR builder callers must likewise supply nonnull unique owners; the experimental source path uses reserve/append. No extra per-slot allocation or arbitrary array limit. This representation is String-specific; do not generalize to types for which zero is a legitimate owner or custom Drop must run on every initialized value.
- Registered the new internal operation with inference, effects, ownership classification (all its operands are reads of scalar identities), IR lowering and selfhost fresh-result drop classification. The source frontend still rejects reading/moving/borrowing slots. Static place analysis and source integration are next; dynamic checked take is not a substitute for source borrow checking. No execution or CI, retain [skip ci].

- Added LLVM and selfhost C emission regressions for prefix validation before load, tombstone validation before clearing, move publication without a release, refilling the moved slot and dropping the unchanged high-water prefix. Also cover rejecting null new owners and one native backing allocation. Fixtures are authored, not executed.

## Checkpoint: static move facts for internal String slots

- Reuse existing move-flow branch joins, loop exposure/fixed-point handling, return and break control flow for compiler-only String take/replace operations. A synthetic place namespace separates array slots from ordinary Int storage identities. Exact integer indices are disjoint; an unknown index denotes the entire synthetic root, conservatively overlapping every slot. A literal replacement reinitializes only its exact slot; an unknown replacement establishes no definite slot liveness and cannot clear previous move facts. Fresh reserve resets that storage's slot state, including between loop iterations. Bootstrap limits synthetic facts to the diagnostics walk, not drop publication; selfhost's synthetic places contain a dot and are not ordinary locals in the exit/drop summaries.
- Removed bootstrap move-flow's eight-round loop cutoff: its finite set of syntactic moved places grows monotonically by union while definite facts shrink by intersection, so convergence needs no arbitrary iteration cap. This change and the selfhost one-pass loop exposure counterpart require regression/parity validation. Source extraction remains disabled; the frontend must preserve literal index evidence when generating replacements and integrate the loan rules. Dynamic reinitialization after an unknown move remains conservatively rejected for subsequent extraction, rather than assuming index equality. No compilation or tests run; retain [skip ci].

- Preserved literal index operands in both replacement lowerers so the exact-slot transfer facts survive AST lowering. Nonliteral indices remain prebound and evaluated exactly once after the RHS. Added bootstrap dataflow regressions and selfhost MoveFlow fixture for disjoint/same/dynamic indices, refilling, branch joins, loop exposure and fresh reservation. Scope cleanup only synthesizes an array root for compiler-generated storage names. Source take remains gated; tests not executed.

## Checkpoint: explicit local String slot extraction

- The opt-in source frontend now lowers a fresh explicit local binding, `let s = xs[i]` or `let s: String = xs[i]`, into checked take for rank-one String arrays in both compilers. This intentionally does not rewrite arbitrary expression contexts (including discarded reads, arguments, reference annotations or direct tail reads); otherwise a borrowed use could silently become a destructive move. Check frozen/lexical overlap rules as a write, preserve the original literal index or evaluate a dynamic index once, and pass the backing identity, capacity and initialized prefix.
- The ordinary String drop classification recognizes the take result as an owned value (bootstrap now explicit; selfhost already registered). Move-flow diagnoses repeated or maybe-moved takes; replacing an exact slot restores it. Source loans of owned slots, whole-array moves, aggregate escape and default compilation remain gated. No test execution or CI; retain [skip ci].

- Added source-level bootstrap and selfhost borrow-checker regressions for exact/dynamic index moves, slot reinsertion, branch joins, loop backedges and rejected reference bindings. Bootstrap also inspects IR for three independent extracted owner releases and one array-prefix release. Tests are authored, not executed; public activation remains gated.

## Required borrow semantics: Rust and SAL mapping parity

- Use the ordinary borrow checker and reference provenance model shared with Dict/TreeMap, not an array-specific lexical-only loan rule as the final implementation. The current experimental scalar lexical capability is a transitional restriction to replace, not the target semantics.
- Shared `&T` permits compatible shared access, never mutation, replacement, move or drop of an overlapping referent while the loan is live. Exclusive `&mut T` excludes overlapping independent accesses (including reads) while live; writes and reborrows through that capability obey ordinary ownership and lifetime rules. Do not move non-Copy values out through a borrowed slot. Owned replacement through an exclusive reference must drop the old value exactly once.
- Use last-use/control-flow-sensitive loan lifetime (NLL-style) as in existing SAL borrow checking. Allow access again after the last use when proven safe, even within the same lexical block. Track aliases, nested reborrows, returned references and function/method arguments via ordinary reference provenance. A slot reference borrows its backing array, not the temporary index, prefix counter or integer storage handle; never permit a reference to escape storage lifetime. Respect two-phase autoref where applicable, not a blanket relaxation of explicit exclusive borrows.
- Distinguish exact disjoint places only where non-overlap is proven soundly; otherwise dynamic indices overlap conservatively. Do not assume index inequality or promise Rust accepts all literal-index pairs directly. Preserve the same ownership guarantees as mapping loans; fixed storage can enable additional provably disjoint projections without weakening alias rules. Check slot initialization before granting a loan and preserve liveness facts through branches, loops, returns and try.
- Acceptance tests in both compilers: multiple shared loans, overlapping exclusive/shared rejection, exclusive reborrow suspension and resumption, mutation after last use, owner extraction/replacement/drop while a loan is live, provably disjoint versus unknown indices, no move through a reference, no dangling returned local reference, valid caller-tied reference lifetimes once ABI supports them, evaluation order, and drop/memory parity. Reuse existing Dict/TreeMap regressions as models. Keep unsupported reference contexts gated until validated; do not broaden default activation or relax existing mapping tests. No CI or tests run for this documentation checkpoint.
