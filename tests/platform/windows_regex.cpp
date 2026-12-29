/* Native: clang++ -std=c++17 tests/platform/windows_regex.cpp runtime/windows/regex.cpp -o windows_regex.exe */
#include <cassert>
#include <cstdint>
#include <initializer_list>
extern "C" int64_t sal_regex_valid(const char *) noexcept;
extern "C" int64_t sal_regex_match(const char *, const char *) noexcept;

int main() {
    struct Case { const char *pattern; const char *text; bool matches; };
    const Case cases[] = {
        {"^b", "bye", true},
        {"^b", "abc", false},
        {"b", "abc", true},
        {"[[:digit:]]{2,3}", "id42", true},
        {"^(ab|cd)+$", "abcdab", true},
        {"^(ab|cd)+$", "abcdx", false},
        {"a?b*", "", true},
        {"^[^a-z]+$", "123", true},
        {"a[.]b", "a.b", true},
        {"a[.]b", "axb", false},
        {"^foo$", "foo\n", false},
        {"^a.b$", "a\nb", true},
        {"^$", "", true}
    };
    for (const auto &c : cases) {
        assert(sal_regex_valid(c.pattern) == 1);
        assert(sal_regex_match(c.text, c.pattern) == c.matches);
    }
    for (const char *bad : {"(", "[", "[z-a]", "a{3,2}"}) {
        assert(sal_regex_valid(bad) == 0);
        assert(sal_regex_match("a", bad) == 0);
    }
    return 0;
}
