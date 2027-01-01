/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Windows regex bridge: POSIX ERE with no REG_NEWLINE. Use the same
 * engine for bootstrap pattern validation and generated programs. */
#include <stdint.h>
#include "ere/regex_impl.h"

int64_t sal_regex_valid(const char *pattern) {
    if (!pattern || !*pattern) return 1;
    llvm_regex_t compiled;
    if (llvm_regcomp(&compiled, pattern, REG_EXTENDED | REG_NOSUB)) return 0;
    llvm_regfree(&compiled);
    return 1;
}

int64_t sal_regex_match(const char *text, const char *pattern) {
    if (!pattern || !*pattern) return 1;
    llvm_regex_t compiled;
    if (llvm_regcomp(&compiled, pattern, REG_EXTENDED | REG_NOSUB)) return 0;
    int64_t matches = llvm_regexec(&compiled, text ? text : "", 0, NULL, 0) == 0;
    llvm_regfree(&compiled);
    return matches;
}
