# SAL module security capabilities (SCS)

Status: proposal, not implemented.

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

Both Rust bootstrap (src/) and SAL selfhost (selfhost/) are first-class; maintain parity and test both at every relevant stage. LLVM IR/Clang pipeline must preserve module provenance and trusted boundaries. Inspect existing AST, resolver, effect checker, stdlib, runtime and build/cache paths before selecting concrete files. Keep each PR independently testable; feature-gate incomplete enforcement and never advertise it as secure before all mandatory gates are complete.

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

## Acceptance matrix

Compile-pass: pure module with omitted requires; declared direct operations with existing function effects; legal import graph; scoped subset; approved dependency. Compile-fail: missing/unknown/duplicate capability, brace syntax or malformed indentation, read-only module writing, missing indirect import grant, unused privileged import, alias/reexport bypass, privileged caller invoking an unprivileged malicious module, callback or function pointer with incompatible effects, unsafe or native entry without grant, malicious update when application already holds new capability, tampered/missing metadata and stale cached policy. Run-fail: dynamic path outside root, symlink escape, unauthorized DNS/endpoint, inherited handle or subprocess escape where mediation is supported. Exercise both compilers, supported targets, optimized and nonoptimized output, incremental builds and self-hosting. Property tests generate module graphs and verify every accepted edge satisfies the subset invariant.

## Rollout and limits

A temporary migration diagnostic or explicit experimental flag may assist adoption, but the final default is mandatory rejection, not warnings. Never silently approve inferred permissions. The guarantee is restricted to verified safe SAL and mediated resources within the trusted compiler/runtime/OS boundary; no claim to prevent misuse of granted resources, denial of service, side channels, or arbitrary native memory corruption. Build-time code execution also needs separate sandboxing if supported.

Optional future integration: export process-level aggregate capabilities for Soso or Linux isolation (Landlock/seccomp where suitable). Process-level policy complements but cannot replace module-level enforcement. Resource scope semantics, delegation and native isolation require design review before stabilization.
