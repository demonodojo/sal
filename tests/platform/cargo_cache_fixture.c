// SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
// Controlled Cargo protocol fixture. The archive is produced by a real
// Cargo build first; only the metadata response is simulated here. Cargo
// may replay diagnostics from a fresh unit, so test both responses.
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

static int has_pair(int argc, char **argv, const char *key, const char *value) {
    for (int i = 2; i + 1 < argc; ++i) {
        if (strcmp(argv[i], key) == 0 &&
            (!value || strcmp(argv[i + 1], value) == 0)) return 1;
    }
    return 0;
}

int main(int argc, char **argv) {
    const char *artifact = getenv("SAL_TEST_CARGO_ARTIFACT_JSON");
    const char *note = getenv("SAL_TEST_CARGO_NOTE");
    if (argc < 2 || strcmp(argv[1], "rustc") != 0 ||
        !has_pair(argc, argv, "--manifest-path", NULL) ||
        !has_pair(argc, argv, "--target-dir", NULL) ||
        !has_pair(argc, argv, "--crate-type", "staticlib") ||
        !has_pair(argc, argv, "--print", "native-static-libs") ||
        !artifact || !*artifact) {
        fputs("invalid cached Cargo fixture invocation\n", stderr);
        return 2;
    }
    if (puts(artifact) == EOF) return 3;
    if (note && *note &&
        fprintf(stderr, "note: native-static-libs: %s\n", note) < 0) return 4;
    return fflush(stdout) == EOF || fflush(stderr) == EOF ? 5 : 0;
}
