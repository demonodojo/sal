/* SPDX-License-Identifier: Apache-2.0 WITH LLVM-exception
 * Experimental MSVC regex backend: the C++ standard extended grammar is
 * POSIX ERE, not ECMAScript. Both bootstrap validation and the generated
 * program call the same implementation. Keep exceptions inside C++.
 * Full parity with regcomp/regexec is an explicit native test gate. */
#include <cstdint>
#include <locale>
#include <regex>

static std::regex compile_ere(const char *pattern) {
    std::regex expression;
    expression.imbue(std::locale::classic());
    expression.assign(pattern ? pattern : "", std::regex_constants::extended |
                                               std::regex_constants::nosubs);
    return expression;
}

extern "C" int64_t sal_regex_valid(const char *pattern) noexcept {
    try {
        (void)compile_ere(pattern);
        return 1;
    } catch (const std::regex_error &) {
        return 0;
    } catch (...) {
        return 0;
    }
}

extern "C" int64_t sal_regex_match(const char *text, const char *pattern) noexcept {
    try {
        auto expression = compile_ere(pattern);
        return std::regex_search(text ? text : "", expression) ? 1 : 0;
    } catch (const std::regex_error &) {
        return 0;
    } catch (...) {
        return 0;
    }
}
