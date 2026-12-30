# Portable POSIX ERE engine

Imported from LLVM llvmorg-20.1.8, `llvm/lib/Support/`.
Source: https://github.com/llvm/llvm-project/tree/llvmorg-20.1.8/llvm/lib/Support
These files derive from OpenBSD libc's Henry Spencer regex implementation.
Original copyright and license notices are preserved in each source file.
LLVM's Apache-2.0 WITH LLVM-exception license also applies to LLVM contributions;
see the repository's LICENSE.

Original Git blobs:
- `regcomp.c`: `daa41eb4912ef47f70c249778f94f5b47a88f414`
- `regexec.c`: `bd5e72d4c522074587a39c5093e65007af660e09`
- `regerror.c`: `1d67c9a2b03b172ee2d5d0128bc1f48ac2508638`
- `regfree.c`: `dc2b4af90fa746b47974ba12ec24f7b173d132ac`
- `regstrlcpy.c`: `8b68afdf75f16af34a067d9eaa53b60abbc2ba4a`
- `regengine.inc`: `f23993abc6e7e7107edbfe02c146fe59252ab747`
- `regex_impl.h`: `8f0c532205edc3ea547740e4b585d3a6ed7dec52`
- `regex2.h`: `19d14cd14abbbd507e617d3f7ce9b169316c21ef`
- `regutils.h`: `49a975cd2703e702904e1bf3ed2f2d96aeafddcf`

Local adaptations only:
- Replace LLVM-generated config/compiler includes with the Clang fallthrough attribute.
- Use pointer-sized match offsets on LLP64 and namespace public symbols with sal_ere_.

SAL uses REG_EXTENDED | REG_NOSUB (no REG_NEWLINE). The same C ABI
serves the Windows Rust bootstrap and all generated Windows programs. No
dependency on the host C++ standard library or an external regex DLL.
The POSIX hosts retain their existing system regcomp/regexec.
