# Hybrid dictionary syntax (JavaScript + Python)

Status: proposed / implementation in progress. This document tracks work; SPEC.md remains normative for implemented features.

Goal: JavaScript-style construction and access with Python-style iteration and comprehensions on any typed, owned implementation of the Mapping family; Dict[K,V] is the default, without dynamic typing, implicit shared ownership, or GC. Keep existing APIs compatible.

## Roadmap

- [ ] P0: generic Mapping[K,V], MutableMapping[K,V] and MappingBuilder[K,V] contracts, nominal conformance and compiler dispatch. Extend builtin impl validation for Dict, generic nominal impls, constrained functions and safe borrowed lookup/iteration. Keep generic dynamic dispatch out of the first cut.

- [ ] P1: literal entries per grammar below, typed empty {}, multiline/trailing commas, homogeneous contextual inference, nesting and duplicate keys (last value wins; evaluate every expression once left to right). Default Dict accepts String/Int/Symbol keys as today; custom implementations may accept other computed key types through their protocol. Effects from construction.
- [ ] P2: subscript and String-key dot read/write; absent direct read panics, assignment inserts/replaces. Copy values read by value; non-Copy values are borrowed; explicit clone or pop for ownership. Mutable subscript place supports nested fields/dicts; enforce loans and drops. Keep get(k) returning owned Option[V].
- [ ] P3: membership in/not in (non-consuming, comparison precedence), delete (return Bool like remove; absence is false), compound assignment (evaluate receiver/key once; no write on failure), len(d) where compatible with current builtins.
- [ ] P4: Dict insertion-order guarantee across runtime targets (not a Mapping requirement); replacement preserves position, removal/reinsertion appends, growth/clone preserves order. Keep average O(1) hash access where available.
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

## Protocol architecture

Syntax is selected by nominal, checked protocol conformance, not by the spelling of a type or a coincidentally named method. The ordinary non-mapping struct field and method syntax remains unchanged. Resolve a single unambiguous (K,V) pair from the receiver or contextual construction type; a conflicting conformance is E_TYPE. Lower operations to ordinary calls before ownership/effects/drops; do not bypass method effects or borrow lifetimes.

- Mapping[K,V]: len, has, borrowed required lookup (at). Indexing a missing key panics. Copy values can be read by value; otherwise the result borrows the map, never the temporary key. Safe optional borrowed get_ref is planned after nested reference lifetimes are supported and audited; preserve existing Dict.get owned Option behavior.
- MutableMapping[K,V]: put, remove, mutable required lookup (at_mut), clear. Require the matching Mapping[K,V] claim; until protocol inheritance is implemented, declare both explicitly. No mutating syntax on Mapping-only values.
- MappingBuilder[K,V]: static build_empty() -> Self and consuming build_insert(self, key: &K, value: V) -> Self. This supports both mutable and persistent/immutable builders without exposing mutation to read-only maps; implementations may reuse storage. Builder consumes value and must own any retained key. A typed literal uses the target builder, an untyped literal defaults to Dict. Evaluate every entry and build step once, in source order. The initial proposed signatures are in std/collections/mapping.sal; do not import into the prelude until conformance and runtime integration are ready.
- Iteration protocol extension: design a cursor or iterator with a lifetime tied to the receiver and O(n) traversal, without cloning whole maps or imposing ordinal lookup on hash/tree maps. Dict insertion order is a concrete implementation guarantee; other maps can use their natural order. Do not promise order in Mapping.
- MappingBuilder is independent of MutableMapping; an immutable map can construct itself. A future OrderedMapping may expose an explicit ordering guarantee.

Current compiler prerequisites (verified in SPEC.md and src/protocols.rs): parameterized protocol declarations and required statics with Self already exist, but generic nominal impls are rejected, built-in impls are limited to List and Mutex and cannot satisfy statics, generic any[P[...]] is unsupported, and protocol inheritance and bounded type-parameter syntax are not defined. Implement the necessary extensions incrementally in both compilers. Do not pretend generic dispatch works by hardcoding Dict or by using unchecked duck typing.

Example acceptance cases (target syntax, not current executable code):

```sal
let config: HashTable[String, Int] = {port: 80}
config.port = 8080
let statuses: TreeMap[Symbol, Int] = {:ok: 200}
let ids: HashTable[Int, String] = {[1]: "one"}
```

Include two non-Dict implementations in the acceptance suite, a Mapping-only implementation rejecting writes, a lookalike without a claim rejecting indexing, effects/ownership checks and an explicit typed builder test. Also test ordinary struct fields and generic calls unaffected by the new syntax.

## Bootstrap progress (not CI-validated)

- Generic struct instance and static methods now inherit the receiver's type parameters in desugaring. Generic init remains gated. Explicit calls such as Store.build_empty[String, Int]() and empty[Int]() bind all type arguments, even for zero value arguments, and monomorphization removes the type arguments from the specialized call.
- Required parameterized instance and static protocol claims on generic structs are parsed and checked against unerased signatures (including parameterized Self). Generic Drop, non-parameterized protocols, provided bodies and method-local generic parameters remain gated in this first cut.
- Concrete struct instances substitute protocol arguments, and module qualification traverses nominal claim arguments.
- Unit tests cover receiver parameters, signature mismatch, missing methods, specialization of claims and factory statics. Added five language conformance cases for explicit generic factories, nominal generic builder construction and invalid arguments. These are not yet executed; end-to-end dispatch, borrowed Dict lookup, full MappingBuilder integration and selfhost parity remain outstanding. Do not mark P0 complete until those are verified.

## Runtime and borrowed lookup progress (not CI-validated)

- The shared C runtime now provides internal checked raw lookup, primitive mutable slot lookup and entry clearing. Clear releases keys and values through their existing glue exactly once, retains capacity and resets the table. The LLVM backend declares and emits the corresponding ABI.
- The bootstrap exposes the typed Dict.clear() method, classifies it as exclusive mutation rather than consumption, and accepts it in builtin protocol conformance. Language fixtures cover clearing/reusing a map, repeated clear, rejecting a shared receiver and rejecting a non-Dict receiver.
- The raw lookup and slot ABI are deliberately not SAL builtins; the bootstrap fallback rejects their names. Fixtures test that these cannot be invoked directly. The selfhost needs an equivalent audit before the feature is released.
- Next: type-directed borrowed lookup must distinguish Copy scalars, boxed referents, and unsupported mutable representations. A slot/handle must be tied to the receiver's lifetime, not the temporary key, and mutation/removal/clear/resize/drop must be prohibited while a loan is live. Do not expose at/at_mut or claim full Mapping conformance before the borrow checker and lowering agree. Replacing an owned slot must use drop-aware assignment, not a raw cell store.
- Linux and Soso share the C runtime implementation, but neither backend nor the new fixtures have been run in this batch.

## Scalar slot lookup (bootstrap, unvalidated)

- Added typed Dict.at and Dict.at_mut, returning shared/exclusive references for Int, Float, Bool and Symbol only. Required lookup has panic effect and uses the existing checked raw/cell ABI; the existing owned Option-returning get remains unchanged.
- The borrow checker's slot loan follows the receiver rather than the key. As an initial safety gate, only direct local bindings from a named owned local map are accepted (no parameters, borrowed receivers, field receivers, temporary maps, nested lookup expressions or returned calls). The gates are provisional, not the intended final Mapping semantics.
- The mutable scalar uses the existing cell get/set lowering; no owned value can be overwritten through this path. Shared scalars use SAL's existing shared scalar reference representation. Non-scalar values remain rejected until their representation, drop-aware assignment and loan behavior are audited.
- Added thirteen language fixtures: scalar read and write, release of the key, mutation/removal/drop conflicts (including clear, insert and overlapping mutable loans), missing panic effect, and restricted receiver/owned-value diagnostics. These fixtures have not been executed.
- Remaining: validate the new code and loan rules end to end, then extend to non-Copy values, reborrows, arbitrary places, nested expressions and contextual Mapping dispatch. Do not claim full builtin Mapping/MutableMapping conformance or expose these as completed general protocols yet. Selfhost remains pending.

## Shared owned lookup and nominal dispatch resolution (bootstrap, unvalidated)

- Shared Dict.at lookup now accepts String, Bytes, List and nested Dict values with supported builtin element representations. The shared handle is borrowed, not cloned; explicit clone remains available. Mutable lookup remains restricted to Int, Float, Bool and Symbol; nominal struct/enum representations and whole owned-slot replacement are not yet enabled.
- Receiver-origin checks now accept owned field paths rooted in a local owned variable as well as a named local. Reference paths, parameters, temporary receivers and nested lookup expressions remain gated. Parent moves, clear and replacement must conflict with a live field loan.
- Added nominal protocol resolution helpers that instantiate claim arguments from the actual receiver/target type, rather than assuming Dict or recognizing coincidentally named methods. MutableMapping must match Mapping on both K and V. Contextual MappingBuilder also requires matching Mapping, but does not require MutableMapping, so immutable builders remain possible.
- These resolution helpers are prerequisites for syntax dispatch; no literal or operator dispatch is wired up yet, and builtin claims still need explicit registration. Added unit tests for reordered parameters, incompatible claims and immutable builders, plus language fixtures for owned shared access and field loan conflicts.
- The previous scalar-only restrictions described above are superseded for shared builtin values and owned local field paths only. No tests or CI have been run. Selfhost remains pending.

## Mapping literals (bootstrap, unvalidated)

- Parser accepts identifier and quoted String keys, direct native Symbol keys, bracketed computed keys, identifier shorthand, empty and nested literals, multiline entries and trailing commas. Bare numeric keys are rejected, never converted to strings. A private internal AST marker preserves evaluation order and is not source-callable. Formatter renders canonical quoted String keys, native symbols and bracketed computed keys.
- Inference determines K,V from the first pair for default Dict construction; explicit contextual owned targets must resolve matching Mapping and MappingBuilder claims. Typed local declarations, existing local assignments, function return/tail and nested value contexts supply the target. An empty literal without a target, incompatible key/value types and an unrelated target produce E_TYPE. Erased/unknown generic arguments and borrowed values are still gated.
- Initial literal expansion runs before specialization and ordinary ownership/effects analysis in both single-file and module-graph bootstrap compilation. Builtin Dict is the default construction adapter via dict_new/dict_put; custom nominal targets lower to their build_empty/build_insert methods, including immutable maps. The generated statements evaluate entries in source order; duplicate Dict keys use ordinary replacement. No raw runtime writes are introduced. A compile-boundary guard prevents an unlowered marker from reaching code generation.
- Initial lowering deliberately materializes direct local bindings, local assignments, direct return/tail values and nested literal values. Literals within arbitrary argument, condition, key or field-assignment expressions remain gated rather than hoisted across other effects. General contextual inference, safe temporary lifetimes, builder resolution after generic specialization, full Dict protocol registration and canonical protocol identity still need audit.
- Added parser, formatter and lowering unit tests and seventeen language fixtures for the agreed key grammar, nested and empty literals, duplicate keys, evaluation order, missing effects, invalid types and custom immutable FrozenBoolMap with Bool keys (not accepted by builtin Dict). The custom fixture exercises a distinct builder, not a wrapper around Dict. Tests have not been executed; do not mark P1 or P0 complete until validated, including selfhost, Linux and Soso parity.
- Indexing, membership, deletion, comprehensions, spread and iteration remain pending.

## Mapping read/write syntax (bootstrap, unvalidated)

- Parser and formatter now support receiver[key] and subscript assignment. A balanced bracket list followed by a call retains its existing generic-call meaning (including nested type arguments); indexed callable values are not enabled. Dot reads/writes are resolved contextually, only for String-key mappings. Existing physical fields take precedence over dot sugar; brackets disambiguate a key with the same spelling. A dotted method call remains a method, e.g. d.len() vs d.len.
- The preliminary type pass resolves the actual receiver's key/value arguments via Mapping (and MutableMapping for writes), rejects key/value mismatches and shared-receiver writes, and validates custom method signatures and effects before lowering. Ordinary fields/methods are unchanged. Unlowered access markers cannot proceed through ordinary inference.
- Scalar Dict reads lower to a typed, non-consuming dict_index builtin using the checked raw lookup ABI. They return a copy (Int, Float, Bool, Symbol), with panic on a missing key. Supported non-scalar Dict reads lower to dict_at and retain its loan restrictions. Assignment uses the existing drop-aware dict_put, never writes a raw handle or slot. Custom scalar reads lower to a dereference of the concrete at call, custom writes to put; these are ordinary calls and pass normal effects/borrow/specialization checks.
- Initial conservative scope: stable receiver places for reads and assignments, direct local bindings for non-scalar Dict lookup, simple keys for borrowed Dict lookup, and no non-scalar custom borrowed lookup yet. Copied reads reserve a shared receiver loan during key evaluation; writes reserve an exclusive loan during key/value evaluation, so a RHS that also reads the same receiver may currently be rejected. Relaxation to two-phase mutation and nested-place traversal requires ownership validation. No compound assignment, explicit subscript borrows, membership or delete yet. Default Dict still uses its builtin adapter; complete nominal builtin registration and canonical protocol identity remain open.
- Added 21 language fixtures and parser/formatter/lowering unit tests: scalar read/write, computed key evaluated once, borrowed String, key/method and physical-field behavior, existing generic calls, effects, wrong types, receiver move and shared write diagnostics, immutable FrozenBoolMap and mutable PairMap (Bool keys independent of Dict), invalid lookalike contracts. All are unexecuted. Selfhost remains pending; P2 is not complete.

## Membership and deletion operators (bootstrap, unvalidated)

- Parser supports `key in map`, `key not in map` at comparison precedence (SAL's existing left-associative comparison grammar), and contextual prefix `delete map[key]` / `delete map.name`. Ordinary functions/bindings named delete or not are not globally reserved. The formatter preserves operator spelling and membership precedence.
- Membership resolves Mapping.has independently of the value's lookup representation. It returns Bool without requiring alloc or panic on absence. Builtin Dict lowers to a key-first typed adapter over the existing hash lookup; both operands are read, never consumed. The C runtime and LLVM ABI preserve argument order, with the key evaluated once before the stable receiver. Negation uses the ordinary Boolean Not, and && / || retain their short-circuit semantics.
- Delete resolves MutableMapping.remove, returns Bool indicating whether an entry was present, and is false for an absent key. It uses existing drop-aware removal, not raw storage writes. Shared receivers and Mapping-only receivers are rejected; an ordinary structural field cannot be deleted. Stable receiver paths and the existing conservative borrow rules apply.
- Custom implementations dispatch through checked has/remove signatures, including Bool-key maps that do not use Dict internally. Custom membership currently requires an inert key expression or an explicitly bound local, so receiver-first method lowering cannot reorder effectful keys. Custom deletion retains the key restrictions of custom assignment. General temporaries and nested places remain gated.
- Added 19 language fixtures and parser/formatter/lowering unit tests: membership for String/Int/Symbol, precedence, short circuit, key ownership and evaluation order, missing entries, repeated deletion, shared and live-loan conflicts, ordinary delete function compatibility, custom mutable/immutable maps and a fake protocol signature. Neither compilation nor tests have been run. Selfhost remains pending, as do compound assignments, nested mutation, iteration and complete nominal Dict registration.

## Arithmetic compound assignment (bootstrap, unvalidated)

- The lexer/parser recognize `+=`, `-=`, `*=`, `/=` and `%=` as single operators, retaining the target exactly once in a statement marker. The formatter round-trips the syntax. Dot and subscript targets must resolve to MutableMapping, not an ordinary physical struct field. General compound assignment on non-map variables/fields is not part of this initial implementation.
- Preliminary inference checks that the receiver implements the mutation contract and that both operands have the same Int or Float type (remainder is Int-only). String concatenation and bitwise compound operators remain pending.
- Lowering binds a checked mutable slot through Dict.at_mut or the concrete nominal at_mut method and assigns the arithmetic result through that reference. A missing entry panics before RHS evaluation rather than inserting a default entry. The update happens after arithmetic evaluation, using ordinary scalar assignment. A computed scalar key is evaluated once into a temporary before lookup; a stable receiver is used once for slot acquisition. Inert owned keys are lent without moving them.
- The intended safety invariant is a live exclusive loan until the final store, including RHS evaluation. Mutation of the same map during the RHS, overlapping existing loans and shared receivers must be rejected. This relies on the existing at_mut cell ABI and ordinary borrow checker; their correctness has not yet been validated. Nested slots, borrowed receivers and computed non-scalar keys are conservatively gated. In this initial version an effectful computed scalar key is materialized before obtaining the stable receiver's slot; full general receiver/key evaluation and two-phase borrowing remain pending.
- Added twelve language fixtures (arithmetic, Float, computed key once, custom PairMap, rejection of immutable FrozenBoolMap, type/effect/borrow diagnostics) and parser, formatter and lowering unit tests. No tests or CI have been run. Selfhost remains pending, as do missing-key runtime execution checks, nested mutation, iteration and full nominal Dict registration.

## Nested scalar map access (bootstrap, unvalidated)

- Initial two-level builtin Dict access supports reads and simple writes such as `d.server.port`, `d["server"]["port"] = 42` and `d[1][:ok] = 42`. Intermediate mutation is inferred as an exclusive place, not as the ordinary shared lookup. Existing physical fields retain priority.
- The lowering uses compiler-private, typed nested lookup/store calls under a single shared/exclusive root loan. The C runtime resolves the owned inner Dict, reads a scalar or calls ordinary dict_put on that inner dictionary; it does not return the interior handle or directly replace an owned slot. The inner map must already exist; simple assignment may insert a leaf key. Lookup of a missing intermediate entry or missing leaf on read panics. Nested store requires alloc and panic effects. LLVM, ownership, borrow and drop classifications have been extended for the new calls.
- Runtime names are blocked from the source-callable fallback; only compiler-generated markers are accepted by the typed path. This is a conservative temporary builtin adapter, NOT a completed general nominal Mapping implementation. Custom mapping chains, deeper paths, non-scalar leaf values, nested delete/compound operations and arbitrary effectful keys/RHS remain pending. Initial accepted keys and RHS are inert literals or local bindings, so the batched lookup does not move arbitrary side effects across a missing-entry check. No implicit cloning or exposure of mutable handles to source code.
- Added fourteen language fixtures and an AST lowering unit test covering dot/subscript reads and writes, insertion, retained scalar copies, mixed key kinds, type and effect diagnostics, conflicting root loans, shared receivers, runtime symbol visibility and the current conservative restrictions. Neither compilation nor tests have been run. Verify all lifetime, representation, allocation and ABI assumptions in the release gate; selfhost parity remains pending.

## Arbitrary-depth builtin paths and nested predicates (bootstrap, unvalidated)

- Supersedes the previous two-level limit for builtin Dict chains. The mapping lowering collects all intermediate keys in source order and recursively infers mutable receivers. Every step must be a fully applied owned Dict with a valid key type; arbitrary-depth scalar reads, insertion and replacement are lowered under one shared/exclusive loan of the physical root.
- LLVM expands the typed private path into a sequence of checked raw lookups followed by the existing scalar lookup, put, has or remove. Intermediate handles stay internal to the emitted sequence, not in source-visible variables. No variable-length runtime ABI is required. The former two-level C helpers are retained for now but no longer used by this LLVM expansion.
- Added nested in/not in and delete. Missing intermediate entries panic; missing final keys return false for membership and deletion. Delete uses ordinary drop-aware removal and permits owned leaf values. All keys are lent. Nested membership/removal require panic for traversal but no allocation solely for the operation. Nested simple stores still require scalar leaf values and alloc/panic.
- The evaluation-order gate remains: physical stable roots and inert keys/RHS. Custom Mapping paths, nested compound updates, general borrowed interior handles, owned leaf replacement and effectful traversal expressions remain open. The lowering is still a provisional builtin adapter, not general nominal protocol dispatch. Source-level access to unchecked raw storage remains forbidden.
- Added nine language fixtures, promoted the previously gated three-level fixture to a positive case, and added a lowering unit test checking mixed-key path order and root loan kind. No compilation or tests have been run. Verify LLVM lowering, ownership, effects, and Linux/Soso runtime behavior before closing the phase; selfhost parity remains pending.

## Nested arithmetic compound updates (bootstrap, unvalidated)

- Extends the scalar compound assignment path to arbitrary-depth builtin Dict chains, including mixed String, Int and Symbol keys. Preliminary inference treats every intermediate receiver as mutable and validates the leaf's arithmetic type. Int supports all five arithmetic operators, Float all except remainder.
- The compiler-private nested slot marker traverses the path once using the existing checked raw lookup ABI and obtains a scalar cell via sal_dict_borrow_slot. It binds that cell to a synthetic local before evaluating the RHS and uses ordinary dereference/arithmetic/assignment lowering. Missing intermediate or final keys panic at acquisition, before RHS evaluation. The operation itself does not insert or allocate a new entry.
- The slot loan originates at the original owned map (or its owned physical field), not the intermediate handle or any key. Borrow checking uses the same direct-local-binding restrictions as Dict.at_mut and is intended to keep that exclusive root loan through the final store. The ownership/drop passes classify all path keys and the receiver as borrowed. No raw slot marker is source-callable. No new runtime ABI is necessary.
- Added twelve language cases covering arithmetic, deep mixed keys, Float, one RHS evaluation, release of the slot loan, conflicting removal/clear and existing loans, shared receivers, invalid types, panic effect and the existing inert-path gate. Added a unit test asserting exactly one slot acquisition before the RHS and a store through the same reference. The tests and compiler build have not been executed.
- Remaining limitations: only owned stable builtin roots, inert path keys, scalar arithmetic leaves; arbitrary effectful key expressions, nested nominal Mapping dispatch, reborrows, owned value replacement, selfhost and full validation remain pending. The intended loan/ABI invariants are not claimed verified until actual execution.

## Nested owned value replacement (bootstrap, unvalidated)

- Extends arbitrary-depth builtin Dict assignment to named owned String, Bytes, List and Dict values with supported recursive builtin element types. The destination must be a named owned local map, the path keys inert and the replacement a named owned local. Ref payloads, nominal types, field moves, fresh RHS expressions, borrowed roots, parameters, and @arena/keep functions remain gated.
- A separate compiler-private owned store marker distinguishes the borrowed root and all path keys from the final consuming operand. Inference validates each key and the full leaf type. LLVM uses the existing checked intermediate lookups and ordinary sal_dict_put at the leaf; replacement releases the old value using the inner dictionary's existing value glue, while insertion transfers the new value. No raw owned slot store, implicit clone, or new runtime ABI is used.
- Ownership, borrow checking and drops distinguish the moved final operand from the retained path keys. The root is exclusively lent during the store; a live loan on either the root or replacement must reject the transfer, and later use of the moved replacement must be diagnosed. Cross-arena export to an actual inner map requires separate work before removing the arena restrictions.
- Added twelve language fixtures covering String/List/Dict replacement, insertion and deletion, retained keys, use-after-move, live loans, borrowed receivers/values, parameter roots and type mismatches. Added compiler unit tests for the type gate, lowering and move/drop classification. Two additional language fixtures now cover Bytes replacement (including payload verification) and insertion/deletion/clear. Both remain unexecuted. No build, tests or CI have been run.
- Remaining: general owned RHS expressions and nested borrowed reads, actual cross-arena export, nominal nested Mapping dispatch, effectful paths, insertion ordering, iteration, selfhost and end-to-end memory validation. The intended ownership invariants require execution before this phase can be closed.

## Nested shared owned reads (bootstrap, unvalidated)

- Introduces a private nested shared lookup marker for supported String, Bytes, List and Dict leaves, traversing builtin Dict paths with inert keys and a stable owned root. The marker returns a shared reference and reuses the checked raw lookup ABI rather than cloning the leaf. The existing direct local initializer and owned receiver restrictions apply.
- Extends type inference, borrow provenance, effects, ownership, drops and LLVM dispatch. The intended loan originates at the root and excludes keys; no new runtime ABI is introduced.
- Nine fixtures cover dynamic/static strings, Bytes, List, Dict, root clear, leaf replacement/deletion conflicts and key lifetime. No build or tests have run; validate before considering this safe or complete. Custom mapping chains and general reborrows remain gated.


## Independent TreeMap implementation (additional acceptance target)

Supersedes the HashMap proposal: Dict already uses hashing. Add a standard-library TreeMap[K,V] backed by a balanced B-tree, not a wrapper around Dict. Dict remains the default literal target and guarantees insertion order after P4; TreeMap iterates in ascending key order. Both use the same Mapping family without compiler name checks for TreeMap.

- T0: define a nominal Ord protocol with compare(&self, other: &Self) -> Int (negative, zero, positive). Require a pure total order; compare == 0 defines key identity. Start with Int and lexicographic String adapters; Symbol ordering must be explicitly specified, not pointer order. Float is excluded until a total ordering policy (including NaN and signed zero) is chosen. Add checked generic constraints/evidence and builtin conformance as necessary, without unchecked method-name dispatch.
- T1: implement a B-tree in SAL with minimum degree t >= 2, initially t = 4 for exercising split/merge paths. Each node stores ordered key/value entries and child references or owned node indices. Every non-root node has t-1..2t-1 entries; internal nodes have one more child than entries; all leaves have the same depth. Root may be empty only for an empty tree, or shrinks after deletion. Use bounded in-node search. Audit generic storage, node ownership, move-out, insertion and removal primitives before selecting the final layout. No Dict internally.
- T2: implement lookup, insertion/replacement, node splitting, borrowing from siblings, merging, root contraction and clear. Replacement retains the existing key and releases the previous value exactly once. Moves during restructuring must not implicitly clone values. Test ascending/descending/random keys, duplicate keys, every split/merge case, empty root and invariants after every operation.
- T3: implement Mapping, MutableMapping, MappingBuilder via ordinary nominal dispatch. Shared/exclusive lookup loans originate at the tree, not the key or a temporary node. Block mutation, structural changes and drop during live loans. Start with scalar values if necessary; do not advertise generic ownership support until audited.
- T4: add ordered borrowed iteration, min/max, lower/upper bound and range traversal as separate TreeMap APIs. Consider a separate SortedMapping protocol after the general cursor contract; insertion order is not sorted order. No allocation or cloning of entire maps to implement borrowed iteration. Aim for O(log n + k) range traversal.
- T5: run the same literal/access/membership/delete/compound/clear/iteration/comprehension fixtures for Dict and TreeMap; assert each implementation's distinct order. Add custom ordered key tests and rejection of missing ordering evidence, loan conflicts, drops and structural invariants. Keep FrozenBoolMap/PairMap as additional small nominal cases.
- T6: explicit standard-library import first; document O(log n) worst-case search/insertion/deletion for fixed node capacity, O(n) traversal, ordering semantics, ownership and effect contracts. Validate bootstrap, selfhost, Linux and Soso.

T0 initial increment (unvalidated): added overflow-safe Int comparison and a concrete OrderedInt nominal Ord implementation as a conformance example. The initial primitive extension pass now permits explicit required instance methods in the local protocol module, rejects builtin overrides and checks the ordinary nominal signature. Int claims Ord directly; OrderedInt remains an independent nominal fixture. Generic bounds/evidence, primitive dynamic dispatch, statics and provided bodies remain pending. String now explicitly claims Ord, using a SAL bytewise lexicographic comparison over borrowed strings and explicit lengths; no allocation or pointer comparison. Added fixtures for empty strings, prefixes, differing bytes, UTF-8 bytes and direct primitive method dispatch. Embedded NUL behavior requires a dedicated fixture using the supported literal escape or byte construction API. All remain unvalidated. Added positive comparison and nominal-method fixtures; no compiler or CI execution.

Prioritize the independent map before completing general iteration/comprehensions. The node layout and degree are provisional engineering choices; do not add special syntax or unsafe raw storage to bypass generic language limitations. Keep commits in PR #33 with [skip ci] until the requested validation gate.


### Generic protocol constraints: implementation contract

Target syntax (not yet accepted by the compiler):

```sal
struct TreeMap[K: Ord, V]
    size: Int

fn compare_keys[K: Ord](a: &K, b: &K) -> Int
    a.compare(b)

fn example[T: Ord + Clone](value: T) -> T
    value
```

Clone above is illustrative, not an existing nominal protocol requirement.

- G0: introduce structured bounds attached to generic declarations; preserve existing parameter names and lifetime parameters separately. Parse colon and plus only in declaration parameter lists, not type applications. Initially accept nominal protocol names and parameterized protocol claims; reject bounds on lifetimes, duplicate parameters/bounds, unknown protocols, wrong arity and unsupported declaration forms. Format and qualify bounds and substitute their type arguments.
- G1: maintain bound evidence through module environments, generic receiver method desugaring and AST serialization. Do not encode constraints inside parameter-name strings. Generic declarations must preserve bounds after cloning/qualification; specialization may erase them only after successful validation.
- G2: validate explicit and inferred concrete arguments at every function call and struct instantiation, even if the body never invokes a constrained operation. Nominal claims only; a coincidentally named method is not evidence. Forwarding a type parameter requires evidence entailed by its own bounds. Reject ambiguous/incompatible claims.
- G3: resolve calls on abstract constrained receivers using the protocol signature with Self and protocol arguments substituted. Resolve to ordinary concrete methods when specializing, with effects and ownership checked again. Reject ambiguous methods across bounds. Do not use any[P] boxing as an implementation shortcut.
- G4: ensure imported protocols are identified canonically rather than by their short names, and test module boundaries, renamed imports, generic method inheritance, explicit/inferred arguments, nested generic types, forwarded bounds, formatter and serialization. Bootstrap/selfhost parity remains a release gate.

G0 initial increment (unvalidated): added a serializable GenericBound node with structured protocol claims, and a declaration-list parser supporting colon/plus and parameterized protocol arguments. The ordinary parser explicitly rejects nonempty bounds until declaration storage and semantic enforcement are wired up. Added unit tests for structured syntax, invalid lists and fail-closed behavior. Declaration fields on FnDef/StructDef, signature retention and syntax-only formatting are now added. The normal parse path and inference reject bounded declarations until enforcement exists. G1 initial increment (unvalidated): instance/static methods inherit their receiver's structured bounds, and qualification/renaming traverse protocol argument types while protecting generic parameter identities in those arguments. Added tests for both paths. G2 initial increment (unvalidated): TypeEnv records explicit primitive protocol claims from local and flattened imported modules; concrete evidence checks nominal struct/enum/primitive claims and substitutes generic receiver arguments. Added a reusable concrete-bound validator and unit coverage for missing evidence and missing arguments. The concrete validator is now wired into explicit and inferred ordinary function calls before recording specialization (including the generic-return fast path). Unit tests cover accepted and rejected concrete arguments and missing bindings. It relies on the existing protocol-validation stage for checked signatures. The global bounded-declaration gate remains closed; canonical protocol identity, abstract forwarding, generic builtin evidence and other dispatch-path integration remain pending. G2 constructor increment (unvalidated): inferred struct constructors now validate bound evidence before recording a concrete instance, and the named-type well-formedness path checks bounds on explicit struct applications. Bounded constructors cannot use the existing Unknown fallback; added unit coverage for valid and invalid key arguments and arity. The specialization rewrite still needs an independent audit before the global gate is opened. The ordinary parser and inference gates remain closed.

Implementation audit: FnDef, StructDef and other declaration nodes currently store Vec<String> type parameters, with lifetimes handled separately or by a prefix. Parser parse_type_params is shared by functions, structs, enums, frames and protocol declarations. The formatter joins these names directly; specialization uses them as substitution keys. A separate structured bounds field requires updating construction sites, module qualification, method receiver inheritance and specialization. Do not enable parsing that silently discards constraints or accept bounded programs before semantic enforcement exists.

## Implementation constraints

Braces delimit expressions only, never blocks. Preserve existing grammar for symbols (colon before a symbol name versus separator after a key), type arguments and bitwise operators. Do not silently change existing dictionary method signatures. Use existing effect system, ownership/drop glue, and region allocator. Reject invalid key types, mixed types without explicit Value variants, insufficient empty-literal context, invalid borrow/move and missing effects. No implicit deep copy for indexing. Preserve the existing key-copy behavior of put. For iterators, do not allow mutation while a borrowed slot is live; avoid invalidation during growth. Check all runtime targets and both compilers before marking a phase done.

## CI policy

Accumulate commits in one draft PR, every commit with [skip ci]. Do not manually trigger workflows or merge until requested. GitHub skip directives apply to push/pull_request but not all event types; do not disable repository-wide CI. Add tests alongside changes; expected-failure tests are explicitly marked until supported, and must be promoted once passing.

## Validation checklist

Positive and negative conformance cases for every syntax; evaluation order with side effects; duplicate key drops; empty/contextual inference; nested owned values, move/borrow and clone restrictions; absence and effect diagnostics; iterator invalidation; ordering after resize, removal and clone; formatter round-trip and parity; sanitizer/instrumentation and Soso target when CI is enabled.

G2 forwarding increment (unvalidated): a scoped bound validator now accepts abstract arguments only with matching explicit caller evidence, including substituted protocol arguments, and prevents a generic parameter from inheriting claims of a homonymous concrete type. Ordinary function-call validation uses the caller scope. The existing generic-body erasure still loses abstract type identities, so full forwarding and constructor integration require the G3 abstract typing pass. The compilation gate remains closed.

G3 initial increment (unvalidated): bounded function-body inference preserves abstract parameter names and resolves shared, non-generic instance methods solely from caller constraints. The resolver substitutes Self and protocol arguments, rejects missing/ambiguous methods and mismatched arguments/effects, and deliberately leaves calls unlowered until concrete specialization. Added direct inference tests for Ord.compare and ambiguous claims. The normal parser/inference gate is still closed; symbolic specialization recording, receiver ownership and lifetime validation, forwarding through constructors, canonical protocol identities and concrete lowering remain to be integrated.

### Implicit protocol parameters (approved extension)

A protocol in a direct parameter type is syntactic sugar for a fresh nominally constrained generic parameter: `fn read(x: &Ord)` means `fn read[T: Ord](x: &T)`. Each occurrence creates an independent parameter, so `fn f(a: &Ord, b: &Ord)` does not prove that the two values have the same concrete type. For a method such as Ord.compare with Self in its argument, use a shared explicit parameter: `fn compare[T: Ord](a: &T, b: &T)`. Owned, shared and exclusive parameter forms preserve their ownership modes. `any[P]` remains explicit dynamic dispatch; protocol shorthand does not create an existential or allocate a box. Parameterized protocols retain their type arguments; explicit generic parameters shadow protocol names. Return positions and nested storage do not acquire implicit existential semantics.

Initial increment (unvalidated): added a normalization pass for direct named protocol parameters and one reference wrapper, with fresh compiler-only type names, nominal claims, arity diagnostics and unit tests. Runs with the visible protocol environment in single-program and module preparation, but fails closed until G2/G3 are fully integrated. Qualified protocol identities, method-local generics in the module path, source-level formatting and explicit specialization argument policy need further coverage before enabling the syntax.

G3 symbolic-recording increment (unvalidated): function specialization records now distinguish symbolic caller parameters (including nested applications) from concrete types; constructor records likewise defer symbolic instantiations. Struct-bound checks use caller evidence for abstract parameters. Added tests for explicit/inferred recording and forwarding into bounded structs. The normal compilation gate remains closed; concrete bound discharge, struct rewrite checks, canonical protocol identity and full dispatch integration are still pending.

G3 concrete-specialization increment (unvalidated): function copies now revalidate concrete nominal evidence before cache reuse or instantiation, reject missing concrete arguments for constrained callees instead of falling back to erasure, and remove discharged bounds from the resulting function. Struct instantiation similarly checks bounds before registering or reusing an instance, propagates diagnostics through recursive type rewriting and restores the original program, context and instance table on error. The original generic declarations retain their constraints. Added focused unit tests for accepted/rejected evidence and discharged metadata. No builds or tests have run; ordinary compilation remains gated. Concrete method dispatch in specialized bodies, the cross-module canonical identity audit and TreeMap integration remain pending.

G3 integrity correction: removed an accidental duplicated section of protocols.rs introduced during shorthand normalization; preserved the scoped struct-bound validation and all new tests. Verified top-level function names are unique and earlier definitions retained by source inspection. Build/test validation still pending.

G3 concrete dispatch increment (unvalidated): each specialization round now lowers inference-checked method calls in concrete function bodies before renaming generic call targets, so a newly concrete field call cannot survive merely because rename_call_block only accepts identifiers. Abstract originals remain unchanged. Added an isolated regression that discharges Ord, creates an Int copy, checks the concrete protocol implementation and verifies direct Int__compare dispatch without any boxing, followed by inference of the lowered copy. Ordinary bounded compilation remains disabled; no tests have run.

G1 protocol identity increment (unvalidated): protocol definitions participate in the existing module export/link collision machinery; local and flat-imported nominal claim names are rewritten to their module link names before bound checking, and direct parameter shorthand follows those links while preserving explicit generic shadowing. Added isolated tests for homonymous protocol identities and flat reference rewriting. Qualified bound syntax and aliased-protocol environment/implementation evidence, remaining type positions, and full graph regression tests still need integration. The bounded compilation gate stays closed.

G1 qualified-claim increment (unvalidated): source protocol claims accept alias.P and retain type arguments; module linking resolves qualified claims using the protocol-specific export namespace, and canonical declarations/explicit implementations are available from transitive imports including alias paths. Added declaration-level visibility checks for bare protocol names and unit coverage for alias qualification and rejection of missing qualifiers. Local body annotation/any visibility, aliased nominal type evidence and end-to-end module tests remain to audit; the bounded compilation gate stays closed. No tests run.


## Continuation after PR #33

PR #33 merged with the bounded compilation gate still closed. Continue from main in a new draft PR with incremental [skip ci] commits. Priorities:
1. Audit and fix build/CI regressions from the merged bootstrap changes.
2. Finish protocol namespace visibility inside function bodies, including annotations and aliased imports; add graph-level positive and negative regressions.
3. Validate complete bound declarations and ensure concrete method dispatch, ownership, effects and specialization are enforced before enabling either explicit bounds or protocol parameter shorthand.
4. Implement independent ordered TreeMap in SAL using a B-tree, with nominal Mapping/MutableMapping/MappingBuilder conformance.
5. Add shared Dict/TreeMap syntax and ownership tests; complete selfhost and Linux/Soso parity, then run CI and stabilize.

No claim of passing tests is made by this checkpoint.

Post-merge CI triage (run 50537886162): semantics had one obsolete generic receiver rejection test; rest had two shared failures from parsing a leading borrow after a dedented if as binary AND; language conformance also reported that parser failure, missing ordering imports (runner starts in target/test-lang), and generic static builder dispatch. The first two root causes and source-relative ordering imports have targeted fixes in PR #36. Generic static builder dispatch and remaining CI jobs still need review. Fixes not rerun yet.

Post-merge generic factory fix (unvalidated): preliminary method resolution and function monomorphization may defer an erased Unknown Dict key in an original generic body. Ordinary inference and every concrete specialization still reject unsupported keys. Added positive static factory and negative Bool/Unknown key regressions. This targets the reported build_empty error; confirmation awaits CI.

Post-merge selfhost CI triage (run 50537886162, area-selfhost-rest): 30 tests passed, 2 failed (language conformance and repository-program parity). Reported gaps include dictionary literal/index parsing, generic receiver claims and Ord primitive receiver checks. Initial selfhost primitive conformance increment allows only instance methods required by an explicit local primitive impl, rejects builtin overrides and static/provided requirements, and reuses nominal signature checks. Existing Ord positive and primitive negative fixtures cover the intended behavior. This is not yet a complete selfhost port: dispatch, exact origin behavior and remaining syntax still require validation. No tests rerun.
