/* Native C corpus for the Windows portable POSIX ERE backend.
 * Print the exact pattern and text on failure (including escaped newlines).
 */
#include <stdint.h>
#include <stdio.h>
int64_t sal_regex_valid(const char *);
int64_t sal_regex_match(const char *, const char *);

static void show(const char *s) {
    fputc('"', stderr);
    for (; *s; ++s) {
        if (*s == '\n') fputs("\\n", stderr);
        else if (*s == '\r') fputs("\\r", stderr);
        else fputc(*s, stderr);
    }
    fputc('"', stderr);
}

int main(void) {
    struct Case { const char *pattern, *text; int matches; };
    const struct Case cases[] = {
        {"^b", "bye", 1},
        {"^b", "abc", 0},
        {"b", "abc", 1},
        {"[[:digit:]]{2,3}", "id42", 1},
        {"^(ab|cd)+$", "abcdab", 1},
        {"^(ab|cd)+$", "abcdx", 0},
        {"a?b*", "", 1},
        {"^[^a-z]+$", "123", 1},
        {"a[.]b", "a.b", 1},
        {"a[.]b", "axb", 0},
        {"^foo$", "foo\n", 0},
        {"^a.b$", "a\nb", 1},
        {"^$", "", 1},
        {"^b", "a\nb", 0},
        {"b$", "b\nx", 0},
        {"^[[:space:]]$", "\n", 1},
        {"^[^x]$", "\n", 1},
        {"a\nb", "a\nb", 1},
        {"", "abc", 1}
    };
    for (size_t i = 0; i < sizeof(cases)/sizeof(*cases); ++i) {
        const struct Case *c = &cases[i];
        int64_t valid = sal_regex_valid(c->pattern);
        int64_t match = sal_regex_match(c->text, c->pattern);
        if (valid != 1 || match != c->matches) {
            fputs("regex corpus failure pattern=", stderr);
            show(c->pattern); fputs(" text=", stderr); show(c->text);
            fprintf(stderr, " valid=%d match=%d expected=%d\n",
                    (int)valid, (int)match, c->matches);
            return 1;
        }
    }
    const char *bad[] = {"(", "[", "[z-a]", "a{3,2}"};
    for (size_t i = 0; i < sizeof(bad)/sizeof(*bad); ++i) {
        if (sal_regex_valid(bad[i]) != 0 || sal_regex_match("a", bad[i]) != 0) {
            fputs("invalid regex accepted: ", stderr); show(bad[i]); fputc('\n', stderr);
            return 1;
        }
    }
    return 0;
}
