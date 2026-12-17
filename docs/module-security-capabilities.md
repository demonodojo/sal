# SAL module security capabilities (SCS)

Status: implementation in progress in [PR #25](https://github.com/demonodojo/sal/pull/25). Experimental audit and provenance only; mandatory security enforcement is not available. Tracking updated 2026-12-16 against `b02a61e`.

## Motivation and prior art

Prevent dependencies from gaining ambient authority merely because the application has it. Require explicit, transitive module declarations and independently approved dependency grants. Existing SAL function effects (`! io, alloc, panic, gpu, tpu`) are a natural foundation, but `io` alone does not distinguish filesystem, network or process operations. Preserve existing effect semantics and add a separate security dimension.

References:
- [Austral specification](https://austral-lang.org/spec/spec.html): linear capabilities and module trust.
- [Wyvern](https://github.com/wyvernlang/wyvern): capability-oriented modules and effects research.
- [Safe Haskell](https://ghc.gitlab.haskell.org/ghc/doc/users_guide/exts/safe_haskell.html): transitive module trust.
- [LavaMoat](https://lavamoat.github.io/): per-package authority policies and supply-chain protection.
- [Deno security](https://docs.deno.com/runtime/fundamentals/security/): runtime resource permissions, not equivalent to independent static module grants.

## Syntax

Each source module may contain one top-level `requires` block, before imports and other declarations. Use SAL's existing indentation tokens, spaces only, one capability per line; no braces, commas or colon. No module declaration is introduced. Absence of the block means an empty set. An empty block is unnecessary and rejected. Unknown or duplicate capabilities are errors. Example (proposed syntax):

```sal
requires
    fs.read
    net.connect

import "std/prelude.sal"
import "image_decoder.sal"

fn main() -> Int ! io, alloc
    0
```

A pure module simply omits the block. The grammar is conceptually REQUIRES NEWLINE INDENT capability (NEWLINE capability)* DEDENT; adapt newline handling to both existing parsers. Capability names are compiler-defined identifiers, not user-definable permissions. Later, literal resource constraints may use the same indentation:

```sal
requires
    fs.read("/etc/myapp/")
    fs.write("/var/log/myapp/")
    net.connect("api.example.com", 443)
    env.read("DATABASE_URL")
```

## Security contract

For every module M, D(M) is its declared capability set, U(M) its direct protected operations (including inferred indirect effects), and imports(M) its resolved direct imports. Require:

    U(M) subset D(M)
    for every N in imports(M): D(N) subset D(M)

Check declarations, not just reachable code or used exports; this includes unused imports, reexports, initializers, conditional imports active in the selected build and every target's resolved graph. Cycles, if supported, must satisfy every edge. Canonical module identities prevent aliases from changing authority. No caller-to-callee ambient privilege inheritance; operations retain lexical module ownership through lowering, inlining, generic instantiation and optimization. Separate compilation and linking must preserve and verify this contract.

SAL already has checked function effects. Keep these orthogonal: `! io` is necessary where currently required but never grants filesystem/network authority. Infer security effects from resolved intrinsic and function identities, not names. Calls, function values, closures, callbacks, interfaces and dynamic dispatch must carry conservative security effect bounds; reject unknown bounds in secure builds. A module may not invoke a privileged callback implicitly. Future explicit delegation must use unforgeable, attenuated, ownership-aware capability handles, with a separately specified delegated-effect contract. Initially reject delegation paths that cannot be verified.

## Capability registry

Initial registry (implement only after auditing actual primitives): fs.read, fs.write, fs.delete, fs.metadata; net.connect, net.listen, net.dns; process.spawn, process.signal; env.read, env.write; stdio.read, stdio.write; clock, random, system.info, device.access; ffi, unsafe.memory, unsafe.syscall, unsafe.asm, dynamic.load. Ordinary safe computation and allocation do not grant OS authority. No implicit wildcard or sibling permissions; distinguish compiler/runtime-internal trusted operations from user-accessible authority. Audit std/prelude.sal carefully: strict import rules may require splitting privileged APIs into separate modules so ubiquitous pure imports remain empty.

## Independent application policy

Declarations are requests, not grants. A malicious upgrade could add a capability already held by its importer. Require independently controlled per-module/package ceilings in secure builds, e.g. sal.security.toml:

```toml
[application]
allow = ["fs.read", "net.connect"]

[dependencies.image_decoder]
allow = ["fs.read"]

[dependencies.http_client]
allow = ["net.connect"]
```

Manifest syntax illustrative; key by canonical package/version/module identity rather than ambiguous basename. Apply both application ceiling and independent dependency ceilings; missing external grants default to none. Dependencies cannot change the root policy. Record reviewed capabilities, provenance, source/artifact hashes and versions in sal.security.lock. Updates cannot silently expand grants; require explicit owner approval, independently of whether the root already holds the capability. No automatic policy enlargement by inference. Diagnostics should show missing capability, source location, dependency chain and policy origin.

## Resource-level enforcement

Start with coarse sets (bitsets), then add canonical resource scopes with explicit subset semantics. Unrestricted read covers restricted read, not write; directory matching is component-based rather than string prefix. Unknown runtime path/host requires a mandatory runtime guard, not a bypass. Filesystem mediation must resist symlinks, traversal, mount changes and TOCTOU (descriptor-relative safe opening, platform-appropriate primitives). Network checks cover actual connected endpoints, DNS rebinding, redirects, IPv4/IPv6 and inherited sockets; define hostname vs IP policies explicitly. Cover existing handles, environment names and subprocesses. Process spawning, native code, arbitrary pointers, raw syscalls, inline assembly and dynamic loading are trust boundaries; deny by default, do not claim coarse permission checks sandbox arbitrary native code. Where isolation cannot be guaranteed, reject secure builds or explicitly mark them outside the guarantee. No runtime fallback to unrestricted access.

## Implementation roadmap

Both Rust bootstrap (src/) and SAL selfhost (selfhost/) are first-class; maintain parity and test both at every relevant stage. LLVM IR/Clang pipeline must preserve module provenance and trusted boundaries. Inspect existing AST, resolver, effect checker, stdlib, runtime and build/cache paths before selecting concrete files. Keep implementation commits independently reviewable within PR #25; feature-gate incomplete enforcement and never advertise it as secure before all mandatory gates are complete.

- [ ] SCS01: agree specification, threat model, trusted computing base, inventory of all sensitive builtins/externs/runtime paths and compatibility strategy (this document).
- [ ] SCS02: canonical capability registry, bitsets, subset checks, error codes, unit tests.
- [ ] SCS03: indentation grammar, AST, source spans and parser parity; positive/negative syntax fixtures, formatter/linter support.
- [ ] SCS04: annotate resolved sensitive intrinsics, stdlib and runtime boundary; split prelude or privileged modules as required; fail closed on unknown native operations.
- [ ] SCS05: local declaration enforcement, initializers and generated code; compile-fail tests for each operation and effect interaction.
- [ ] SCS06: resolved module graph and transitive declaration checks, aliases/reexports/cycles/unused imports; dependency-chain diagnostics and graph property tests.
- [ ] SCS07: function security effects, indirect calls, closures, generics and dispatch; conservative bounds and bootstrap/selfhost parity. No privilege inheritance.
- [ ] SCS08: module interfaces, linking and artifact metadata; invalidate caches on policy/source/compiler changes, reject missing or untrusted metadata; verify IR provenance after transformations.
- [ ] SCS09: root-controlled manifest and independent module/package grants, default deny; reject self-grant and identity collision.
- [ ] SCS10: security lockfile, provenance and capability diffs; explicit approval workflow, reproducible locked CI.
- [ ] SCS11: capabilities list/tree/explain/audit/diff/export (JSON), declared vs inferred effects and policy source; stable diagnostics.
- [ ] SCS12: scoped resource grammar and subset algebra, literal validation and canonicalization.
- [ ] SCS13: mandatory runtime guards for dynamic resource values and handles; platform-specific safe filesystem/network mediation and fail-closed unsupported platforms.
- [ ] SCS14: explicit capability delegation design and implementation where safe; FFI/native/unsafe/dynamic loading and subprocess trust boundaries; prohibit unverified escape paths.
- [ ] SCS15: adversarial testing, fuzzing, optimized/unoptimized parity, audit all backends, compiler-time execution/build hooks, and runtime entry points. Verify that code generation cannot bypass enforcement.
- [ ] SCS16: migrate stdlib, examples, tests and tooling, enable strict enforcement by default on both compilers, document migration and security guarantees. No silent legacy bypass in secure mode.

## Implementation tracking (PR #25)

The roadmap checkboxes above are **completion gates**, not markers of activity. None is checked until its entire acceptance scope, including relevant bootstrap/selfhost validation, is satisfied. Status below records implementation present in the branch, not verified security.

| Block | Status | Landed in PR | Remaining acceptance work |
| --- | --- | --- | --- |
| SCS01 | Specification drafted | Threat model, syntax and acceptance matrix documented | Complete primitive inventory and threat-model review |
| SCS02 | Partial | Rust registry and bitsets; initial selfhost registry; unit tests | Selfhost parity, diagnostics, CI |
| SCS03 | Partial | Experimental indentation parser, source spans, scoped literals | Main AST/parser integration, formatter, linter, selfhost fixtures |
| SCS04 | Partial | Name-based intrinsic inventory; unclassified runtime reference report | Resolved identities, complete native inventory, prelude separation, fail closed |
| SCS05 | Experimental | Source scan of known sensitive operations and protocol bodies | Semantic checks on resolved operations, generated code and initializers; compile-fail tests |
| SCS06 | Experimental | Canonical import graph, coarse and scoped subset checks, file-based tests | Compiler integration, alias/reexport/cycle coverage and dependency-chain diagnostics |
| SCS07 | Partial | Generic and lambda derivation tracking; mixed-origin bodies invalidated | Security effects, indirect calls, dynamic dispatch, safe callbacks and parity |
| SCS08 | Partial | Provenance of qualified functions, generic copies, simple lambdas and unambiguous protocol defaults | Complete provenance through transformations, IR, linking, metadata and caches |
| SCS09 | Experimental | Owner TOML policy, independent canonical module grants and scoped ceilings | Package/version identity, trusted compiler integration, policy integrity |
| SCS10 | Experimental | SHA-256 source/policy snapshots, scoped permission diffs, explicit candidate and verify commands | Artifact provenance, portable identity, approval and locked CI |
| SCS11 | Experimental | CLI list (text/JSON), audit, snapshot, verify-lock | Tree/explain/diff/export, inferred effects, stable diagnostics |
| SCS12 | Experimental | Scoped grammar and algebra; filesystem, endpoint, environment and executable scopes; audit/policy/lock integration | Selfhost parity, runtime canonicalization, complete resource semantics |
| SCS13 | Not started | None | Mandatory runtime guards, safe filesystem/network mediation, unsupported platform denial |
| SCS14 | Not started | Preliminary FFI/unsafe vocabulary only (SCS02/04) | Delegation, native/unsafe escape-path controls, process isolation |
| SCS15 | Partial | Unit tests and import/policy/lock/provenance regression cases added | Run tests, adversarial/fuzz suite, all backends, build-time execution, optimized parity |
| SCS16 | Not started | None | Migrate stdlib and tools; enforce by default in both compilers only after acceptance gates |

### Immediate next steps

- [ ] Verify current CI and fix compilation/test regressions before adding enforcement.
- [ ] Add end-to-end provenance regression tests (imported generics, lifted lambdas, forwarded callbacks and protocol defaults).
- [ ] Integrate declarations into the main compiler AST and preserve them in formatting/serialization.
- [ ] Resolve operation identities and enforce local/import/policy checks on the actual compiler graph; reject unknown or mixed provenance in secure mode.
- [ ] Implement resource mediation and native trust boundaries, then complete selfhost parity and migration.

### Validation status

Unit and integration test cases have been added but their execution has not been confirmed. No claim is made that the branch builds, that native operations are isolated, or that ordinary compilation enforces SCS. Do not merge as a completed security feature until all acceptance gates pass. Scoped descriptors are lexical policy comparisons, not safe filesystem or socket authorization. Current lock identities are canonical absolute paths, not portable package identities.

## Acceptance matrix

Compile-pass: pure module with omitted requires; declared direct operations with existing function effects; legal import graph; scoped subset; approved dependency. Compile-fail: missing/unknown/duplicate capability, brace syntax or malformed indentation, read-only module writing, missing indirect import grant, unused privileged import, alias/reexport bypass, privileged caller invoking an unprivileged malicious module, callback or function pointer with incompatible effects, unsafe or native entry without grant, malicious update when application already holds new capability, tampered/missing metadata and stale cached policy. Run-fail: dynamic path outside root, symlink escape, unauthorized DNS/endpoint, inherited handle or subprocess escape where mediation is supported. Exercise both compilers, supported targets, optimized and nonoptimized output, incremental builds and self-hosting. Property tests generate module graphs and verify every accepted edge satisfies the subset invariant.

## Rollout and limits

A temporary migration diagnostic or explicit experimental flag may assist adoption, but the final default is mandatory rejection, not warnings. Never silently approve inferred permissions. The guarantee is restricted to verified safe SAL and mediated resources within the trusted compiler/runtime/OS boundary; no claim to prevent misuse of granted resources, denial of service, side channels, or arbitrary native memory corruption. Build-time code execution also needs separate sandboxing if supported.

Optional future integration: export process-level aggregate capabilities for Soso or Linux isolation (Landlock/seccomp where suitable). Process-level policy complements but cannot replace module-level enforcement. Resource scope semantics, delegation and native isolation require design review before stabilization.


## Continuation tracking (PR #26)

The Rust bootstrap now has an experimental restricted compilation path, explicit owner policy and reviewed lock, transitive conservative effects, provenance-bound cache identities, and object metadata checks before linking. These are not validated security guarantees. The default compiler and selfhost do not yet enforce this mode.

SCS13 resource mediation primitives now cover regular-file reading, exclusive creation, literal-IP TCP connect/listen and environment reads. Linux path opening rejects symbolic links and mount crossing without a fallback. SCS14 has initial explicit attenuation of resource authority. Generated code is not yet connected to these primitives; file deletion and existing-file mutation, DNS, hard-link and device boundaries, subprocess isolation, runtime provenance, and cross-platform enforcement remain open.

All original acceptance checkboxes remain open. CI and end-to-end validation are deferred until the accumulated implementation is ready for stabilization.


### Restricted backend and linker progress

The experimental executable route now checks the fused IR against a small scalar allowlist, rejects reserved runtime/entry symbols, rejects nonempty project Rust build hooks before invoking external build tools, and links Linux x86-64 scalar executables with a compiler-owned entry stub rather than the ordinary project runtime, Cargo crates or libc. Unmediated resource operations remain denied for executable builds. Native execution tests exercise the real compiler and verify that a project-supplied runtime cannot be compiled on this route.

This is not a complete native sandbox: compiler/toolchain and build-directory integrity are trusted, the LLVM/machine-code boundary still needs independent validation, and resource mediation, other targets, selfhost and mandatory enforcement remain open. No acceptance gate is closed until tests and review pass.

### First restricted runtime operation: monotonic clock

The Linux x86-64 experimental linker can now supply a fixed monotonic-clock operation. Only exact zero-argument `sal_now_ns` IR calls in functions whose original module has a validated `clock` declaration are admitted. The stub does not expose a generic syscall interface. The source verifier still checks import declarations and independent owner grants. Tests cover caller-authority noninheritance, invalid arguments at the IR boundary, stale policy and native execution. Filesystem, network, environment, standard I/O and other unmediated resources remain denied in restricted executable builds. Tests and independent backend review remain outstanding.


### Scalar standard output

Restricted code generation now uses a per-function authority map, derived from the validated lexical owner, instead of a clock-specific set. The exact one-argument `sal_print_i64` IR call is allowed with `stdio.write`; generic print dispatch, string output and arbitrary pointer/descriptor writes remain denied. The compiler-owned Linux x86-64 stub formats signed integers in a private bounded stack buffer and writes only to stdout (fd 1). Tests cover positive integer execution, module noninheritance and rejection of the string runtime. This is a partial implementation of stdio.write, not general I/O or a complete native sandbox. Validation is outstanding.


### Scoped operation requests

Source audits and transformed function checks now preserve literal paths for read_file, write_file, path_readable and realpath, and literal environment variable names for getenv. The conservative call graph propagates exact descriptors to a fixed point, without widening them to unrestricted capabilities. Dynamic arguments, unresolved references, malformed paths and interpolated arguments still require coarse authority until a runtime guard can mediate their actual values. The executable boundary continues to deny filesystem and environment operations even when the static checks pass. These are name-based conservative checks, not complete semantic resolution or runtime enforcement. Tests cover matching and nonmatching resources, recursive propagation and rejection before native code generation. Validation remains outstanding.


### Literal filesystem metadata

The experimental Linux x86-64 backend now admits a narrow form of `path_readable("/absolute/file")` with a validated `fs.metadata` declaration. The compiler derives the exact path from the lexical owner's verified requests, rewrites only an adjacent uniquely consumed IR string literal, and emits an argument-free reserved wrapper. The wrapper embeds pathname bytes and uses openat2 with no symlink, magic-link or mount crossing, followed by statx and faccessat2 on the same O_PATH descriptor. Only single-link regular files qualify. Unsupported kernels, special files, dynamic arguments, and other metadata operations fail closed; this is intentionally stricter than ordinary path_readable. Tests cover module ownership, literal reuse, scope mismatch and replacing a file with a symlink after compilation. File contents, writes, environment values and general pointer/string handling remain denied in restricted executables. Independent review and test execution are still required.


### Bounded resource snapshots and literal output

The Rust reference mediator now returns immutable byte snapshots (maximum 1 MiB) for file contents and Unix environment values. Indexed access checks bounds, UTF-8 conversion is fallible, and a missing environment value is distinct from an empty one. This representation has not yet been connected to the native SAL string ABI. File snapshots are copies, not atomic views of concurrently modified files; opening devices and hard-link races still require additional review.

Restricted native executables now also support exact literal print_str/eprint_str calls with stdio.write, by rewriting uniquely consumed IR literals into zero-argument, owner-checked wrappers. The wrappers contain immutable UTF-8 bytes and a fixed stdout/stderr descriptor; dynamic strings and caller-provided pointers remain denied. Tests cover stream separation, empty and non-ASCII literals, ownership, changed payload rejection, snapshot bounds and immutability. Full file/environment content mediation and native string ownership remain open; validation is outstanding.


### Snapshot handles and reference resource dispatch

The Rust mediator pins a regular single-link inode with O_PATH before opening it for data. Reopening uses a pinned procfs descriptor directory (verified filesystem type) and checks device/inode identity again; there is no fallback to the original pathname. This avoids initial device open handlers, but assumes a trusted procfs/mount namespace and does not eliminate all concurrent hard-link or content modification races.

A reference snapshot broker now uses lexical compiler provenance to authorize reads, then stores immutable snapshots under module-owned integer handles. Lookups, indexed reads, release and same-owner duplication are checked; stale handles are never reused, foreign handles fail, and global quotas default to 16 MiB and 1024 live handles (1 MiB per snapshot). The caller must be trusted dispatch, not a SAL-supplied owner or function name. Tests cover ownership across specialization, quota exhaustion, immutable file contents and missing grants. Native handle lowering, type separation from ordinary integers, per-owner quotas and runtime dispatch integration remain open; the executable gate still denies general file/environment content access. No CI acceptance gate is closed.


### Per-module quotas and scalar ABI checks

The reference snapshot table now accounts for live bytes and handles independently for each lexical module, in addition to global limits. Defaults are 4 MiB and 256 live handles per module, 16 MiB and 1024 globally, and 1 MiB per snapshot. Duplicates are charged at full logical size, zero-length values consume a handle, and releasing a handle returns its quota. The broker preflights handle capacity before resource acquisition. Raw word conversion is crate-private; the native SAL type system does not yet expose a distinct handle type.

Restricted executable compilation rejects non-scalar function signatures (including references, strings and aggregates) and adds an independent textual LLVM direct-call check against lexical runtime authority before object generation. This check is intentionally limited to compiler-generated LLVM and is not a full parser or machine-code verifier. Native snapshot lowering and general file/environment access remain blocked. Tests cover per-module and global quota exhaustion, foreign release, unsupported signatures and unauthorized LLVM calls. CI and independent validation remain outstanding.


### Automatic enforcement for opted-in projects

The compiler now discovers sal.security.toml and sal.security.lock in canonical ancestors of both the configured project root and the source path. Either marker opts the project in: an orphan marker, invalid marker, missing counterpart or conflicting roots fails closed. Normal check/build/run through compile_file automatically uses the installed policy and reviewed lock; explicit policy arguments cannot override the installed pair. Raw source/AST compilation and bootstrap IR export are denied for opted-in projects; the CLI also denies unsupported emit, parity, selfhost, test and JSON AST routes. Legacy graph resolution refuses protected dependencies, and independently protected projects cannot be composed implicitly. Candidate restricted snapshots use the discovered project root, even before a reviewed lock exists.

Tests cover discovery, missing markers, orphan locks, stale source, explicit override, raw AST/IR and legacy imports. This is opt-in enforcement, not mandatory enforcement for every SAL project. The project filesystem, compiler invocation and policy owner remain trusted; removing both markers, copying source into another unprotected project, or using a separate compiler is outside this mechanism. Concurrent mutation of security marker files is not fully addressed. CI validation and a secure composition model remain outstanding.


### Semantic call resolution

The actual Rust type checker now emits scoped call observations distinguishing direct builtins, user functions, native externs, constructors, callbacks and method calls. Restricted graph verification uses these observations to construct the transitive call graph, instead of guessing edges from a global name inventory. Unclassified builtins, unresolved user targets, native calls, callbacks and remaining method dispatch fail closed. Direct resource requests still use the conservative source/transformed scanner, so this is not yet a full replacement for name-based capability classification. The current restricted graph uses Linux inference; selfhost and other target parity are outstanding. Tests cover real inference, builtin name collisions and nested trace isolation. Native string/handle mediation is unchanged. No CI acceptance gate is closed.


### Resolved resource requests after rebase

The actual inference branch now attaches scoped builtin requests using its operands, and drops these requests when resolution selects a user function, constructor, callback or native extern instead. The restricted effect graph independently includes those requests, including calls synthesized during inference, and propagates them transitively. Literal environment names and filesystem paths remain scoped; dynamic or malformed operands retain unrestricted requirements. The conservative source scanner remains an additional gate, so name-collision false positives are not yet eliminated. Tests cover literal versus dynamic requests, transitive scope preservation, and callback classification without builtin authority. General callback dispatch, selfhost parity and native resource mediation remain open. No CI acceptance gate is closed.


### Resolved methods and indirect calls

The actual inference branches now record the selected function for statically resolved user methods (instance and static), distinguishing native externs. Builtin and generic method forwarding keeps the nested resolved call observation rather than adding an unresolved method wrapper. Dynamic protocol dispatch is explicitly identified and remains denied, as do unresolved callbacks and clone dispatch without a verified target. Semantically discovered transitive requests also undergo the native-isolation check, independently of declaration approval. Tests exercise instance and static resolution, forwarded trace preservation, method-to-caller capability propagation and rejection of unresolved callback effects. General indirect-call resolution and selfhost are not complete; validation remains outstanding.


### Statically specialized callback provenance

Callback specialization now records every contributing definition for a copied or forwarded body. A generated body receives module-level authority only when all contributors have known provenance in the same canonical module. Mixed-module and unknown contributors remain denied. Lifted lambdas retain the caller definition's provenance, independently of the copied callee. Restricted specialization checks the actual type-resolved user call at the original call site and rejects flow-ambiguous local lambda bindings and multiple callback parameters. Ordinary compilation retains its legacy specialization behavior. Tests cover contributor collection, same-module versus foreign/unknown contributors, and local binding rejection. Forwarded-body substitution is still conservative and requires further semantic review; general callback values and dynamic protocol dispatch are not enabled. Native file/environment handles, selfhost parity and CI validation remain outstanding.


### Scalar environment read runtime

The experimental restricted Linux x86-64 backend now implements env_len(name) and env_byte(name, index), returning scalar Int values. The name must be a verified exact literal in restricted native code. The byte index is zero-based; bytes are unsigned, length counts UTF-8 bytes rather than characters, and -1 reports missing values, invalid indexes or resource-limit failure. Empty values have length zero. The initial process environment is accessed by a compiler-owned wrapper that receives no string pointer from SAL; the wrapper matches the entire name followed by '=' and bounds the scan to 65536 entries and 1 MiB per value. The environment is not modified. The ordinary runtime has corresponding scalar builtins. The IR and LLVM gates check the wrapper against its defining function's authority, and tests cover exact scopes, foreign ownership, absent/empty values, non-ASCII bytes and invalid indexes. General getenv strings, resource handles, dynamic names in restricted executables, selfhost parity and file-content mediation remain open. No CI acceptance gate is closed; these commits intentionally carry [skip ci] pending combined validation.


### Scalar file-content mediation

The experimental restricted Linux x86-64 backend now admits file_len(path) and file_byte(path, index) under independently verified fs.read scopes. The path must be a validated absolute literal, the index is zero-based, and -1 reports missing files, denied access, invalid indices or an exceeded 1 MiB file-size limit. Each call observes the file anew; these operations are not immutable snapshots. A compiler-embedded, freestanding native mediator pins the inode via openat2 with no symlink, magic-link or mount crossing; checks regular-file type, link count and size; verifies procfs before reopening the pinned descriptor; compares inode and device identity; and uses pread for a single byte. It closes all descriptors on success and failure. This assumes a trusted mount namespace and does not eliminate concurrent hard-link/content modification races. The ordinary runtime has corresponding scalar operations, without restricted path mediation. The general String-returning read_file/getenv ABI, persistent native snapshot handles, dynamic paths, network mediation and selfhost remain open. Tests cover ownership, exact scopes, byte values, oversized files, hard links and symlink replacement. All commits in this block intentionally use [skip ci]; no CI acceptance gate is closed.


### Exclusive file creation

The experimental restricted Linux x86-64 backend now admits file_create(path, data) under an independently verified fs.write scope. The path and contents must both be compile-time literals; the path must be a validated absolute file path and the payload is limited to 1 MiB. The native wrapper is bound to the exact authorized path/payload pair and lexical function owner. It accepts no caller-supplied pointer or length. The embedded mediator creates with openat2, O_CREAT|O_EXCL and mode 0600, disallowing symlinks, magic links and mount crossing. It checks the inode and size, handles short writes and EINTR, and returns 0 on success or -1 on failure. Existing files are never truncated or replaced. A failed write may leave a partially written new file; this operation is not transactional, does not promise durable storage, and does not attempt unsafe pathname rollback. The ordinary runtime has corresponding exclusive creation; Soso returns failure until its semantics are verified. General write_file, mutable file handles, deletion, dynamic paths/payloads, network mediation and selfhost remain open. Tests cover read/write scope separation, exact payload authorization, nonreplacement of existing files and links, and private permissions. All commits in this block carry [skip ci]; no CI acceptance gate is closed.


### Native TCP connectivity mediation

The experimental restricted Linux x86-64 backend now admits tcp_probe(host, port), returning 0 for a successful TCP connection and -1 for failure. Both operands must be compile-time literals within an independently verified net.connect scope. The compiler canonicalizes the numeric IP, emits an immutable sockaddr (IPv4 or IPv6) and binds the generated wrapper to the lexical owner's exact endpoint. No DNS, dynamic destination, IPv4-mapped IPv6 alias, unspecified/multicast address or scoped IPv6 link-local destination is admitted. The freestanding mediator uses a nonblocking, close-on-exec socket, a bounded 1000 ms poll and SO_ERROR verification, and closes the socket on every outcome. No caller-supplied pointer or socket descriptor crosses the restricted ABI. The ordinary Linux runtime supports the same numeric-address operation without project policy mediation; unsupported targets return failure. Tests cover exact endpoint scopes, owner separation, alternate ports/IPs, and real loopback connectivity and closure. This is a connectivity check, not a general TCP client: persistent sockets, data transfer, listening, DNS, rate limits and selfhost parity remain outstanding. OS routing and network namespace are trusted. All commits in this block use [skip ci]; no CI acceptance gate is closed.


### Persistent native TCP sessions

The restricted Linux x86-64 backend now supports tcp_open(host, port), tcp_send_byte(host, port, handle, byte), tcp_recv_byte(host, port, handle), and tcp_close(host, port, handle). Every operation requires an independently approved literal net.connect endpoint. Generated wrappers encode the canonical module identity from provenance, numeric endpoint and operation; only the integer handle and optional byte cross the restricted ABI. Functions within the same lexical module may use its sessions when they also have the endpoint scope. A private native table rejects foreign modules, different endpoints, invalid and stale IDs, and never recycles IDs. It limits live sessions to 64 per process and eight per module, with 1 MiB sent and 1 MiB received per session. Socket descriptors and pointers are never exposed. Nonblocking I/O has a single bounded 1000 ms poll; send suppresses SIGPIPE. Open returns a positive ID, successful send/close return 0, receive returns a byte 0–255, -2 for EOF, and -1 for errors, timeout or quota exhaustion. The reference ABI uses integer IDs (not yet a distinct SAL type); an ID is not a transferable capability. The native table assumes single-threaded execution, which the restricted executable gate currently enforces. Ordinary runtime session operations explicitly return -1 until verified module dispatch is available there. Tests cover IR owner/operation checks, a SAL-to-loopback exchange, and an independent C mediator harness testing cross-module/endpoint denial, stale IDs and per-module quota. DNS, listening, bulk data transfer, rate limits, explicit delegation, selfhost and mandatory enforcement remain open. All changes intentionally carry [skip ci]; no CI acceptance gate is closed.


### Inline parent-to-child import authorization

The reviewed Rust parser accepts inline import grants, after the optional alias:

```sal
requires
    fs.read("/data/")
    net.connect("127.0.0.1", 8080)

import "files.sal" allow fs.read("/data/")
import "network.sal" as net allow net.connect("127.0.0.1", 8080)
```

Multiple descriptors use commas on the same line, with no braces or nested allow blocks. A bare import grants no capabilities in reviewed compilation. For every resolved import edge, require child.declared ⊆ edge.allow ⊆ parent.declared, in addition to independent owner policy, the application ceiling and local/transitive operation checks. All incoming edges must pass separately; aliases do not merge grants. The full source hash in the lock covers the exact allowance text. A wider project policy cannot override a narrower parent grant. The reviewed source AST preserves the clauses and their spans; legacy AST parsing rejects them. Source audit and transformed graph loading verify grants before constructing runtime authority. Formatting of these files is temporarily refused until the formatter can retain the syntax. Existing protected projects must add explicit allowances to imports of capable modules and regenerate/review their lock; ordinary legacy projects are unaffected. Tests cover sibling isolation, parent ceilings, default-empty grants, aliases and malformed lists. Selfhost parity, structured lock reporting of edge grants, and CI validation remain outstanding. The interrupted native TCP listener implementation is not yet complete. All changes in this block use [skip ci].
