# Licensing

The default license for original SAL materials is `Apache-2.0 WITH LLVM-exception`. This covers the Rust bootstrap, self-hosted compiler, C runtime, standard library, tools, editor integration and documentation, unless otherwise noted. Third-party code retains its own terms. See the complete [license](../LICENSE.txt) and [NOTICE](../NOTICE).

## Compiled programs

Users may choose their own application license. Merely running the SAL compiler does not place application code under SAL's license. The LLVM exception waives specific Apache section 4 conditions for qualifying portions embedded in object code as a result of compilation; it does not waive every license obligation, apply automatically to unrelated dependencies, or relicense separately distributed runtime source or libraries. Preserve third-party obligations, including those of system libraries or optional accelerator components when applicable.

## Rationale

SAL targets native code through LLVM IR and Clang and incorporates its own runtime and standard library. The Apache patent grant and standardized LLVM exception provide a permissive policy suited to both open-source and proprietary applications. The exception text is taken from the Apache-with-LLVM-exceptions portion of https://github.com/llvm/llvm-project/blob/main/llvm/LICENSE.TXT, not LLVM's third-party or legacy notices.

## Distributions and provenance

Distribute the applicable license and notice with compiler/tool releases and separately distributed SAL libraries. Review direct and transitive dependencies and any bundled third-party source, preserve applicable notices, and generate the complete third-party license bundle before distribution. The adoption of this policy is not a completed provenance or dependency audit. Verify rights in all contributions before merging. Existing pinned revisions and releases are not automatically updated by downstream projects; update to a licensed revision and verify their distribution obligations separately.
