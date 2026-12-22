//! Candidate filtering — prefix vs fuzzy matching.

use super::model::FilterStrategy;

pub fn matches(strategy: FilterStrategy, candidate: &str, query: &str) -> bool {
    if query.is_empty() {
        return true;
    }
    // Upstream matches ALL suggestion names case-insensitively, flags
    // included: typing `-c` surfaces both `-C` and `-c` as distinct
    // options (verified against the installed upstream binary). A prior
    // change here special-cased flags as case-sensitive; that diverged
    // from upstream and has been reverted.
    match strategy {
        FilterStrategy::Default | FilterStrategy::Prefix => ci_starts_with(candidate, query),
        FilterStrategy::Fuzzy => {
            // Substring match — matches inshellisense's default fuzzy which
            // is really case-insensitive contains.
            ci_contains(candidate, query)
        }
    }
}

/// Prefix match of the lowercased strings, compared as they are lowercased:
/// collecting both into new strings cost two allocations per candidate per
/// keystroke (#233).
pub(crate) fn ci_starts_with(s: &str, prefix: &str) -> bool {
    let mut lowered = s.chars().flat_map(char::to_lowercase);
    prefix
        .chars()
        .flat_map(char::to_lowercase)
        .all(|p| lowered.next() == Some(p))
}

/// Substring match, compared the same way. Whatever `matches` accepts under
/// any strategy also passes this.
pub(crate) fn ci_contains(s: &str, query: &str) -> bool {
    query.is_empty()
        || s.char_indices()
            .any(|(at, _)| ci_starts_with(&s[at..], query))
}

/// How well the file name `name` matches what was typed of it, best first;
/// `None` when it does not. Both must be lowercase.
///
/// Names match by substring, as upstream does it. A query with wildcards also
/// matches as the shell would expand it, or would with more typed (#184).
pub(crate) fn path_match(name: &str, query: &str) -> Option<u8> {
    if name == query {
        Some(0)
    } else if name.starts_with(query) {
        Some(1)
    } else if name.contains(query) {
        Some(2)
    } else if !has_wildcard(query) || (name.starts_with('.') && !query.starts_with('.')) {
        None
    } else if glob_match(query, name) {
        Some(0)
    } else {
        glob_match(&format!("{query}*"), name).then_some(1)
    }
}

pub(crate) fn has_wildcard(pattern: &str) -> bool {
    pattern.contains(['*', '?', '['])
}

/// Match one path component against a shell pattern: `*`, `?`, `[a-z]`,
/// `[!a-z]`, and a backslash in front of any of their characters.
pub(crate) fn glob_match(pattern: &str, name: &str) -> bool {
    let pattern: Vec<char> = pattern.chars().collect();
    let name: Vec<char> = name.chars().collect();
    let (mut p, mut n) = (0, 0);
    // The last `*`, and where in `name` the rest of the pattern was tried.
    // Going back to an earlier `*` never finds more.
    let mut star: Option<(usize, usize)> = None;
    while n < name.len() {
        if pattern.get(p) == Some(&'*') {
            star = Some((p + 1, n));
            p += 1;
        } else if let Some(length) = pattern.get(p..).and_then(|rest| match_one(rest, name[n])) {
            p += length;
            n += 1;
        } else if let Some((after, from)) = star {
            star = Some((after, from + 1));
            (p, n) = (after, from + 1);
        } else {
            return false;
        }
    }
    pattern[p..].iter().all(|c| *c == '*')
}

/// If the first element of `pattern`, which is not `*`, matches `c`: how many
/// characters long it is.
fn match_one(pattern: &[char], c: char) -> Option<usize> {
    match *pattern.first()? {
        '?' => Some(1),
        '\\' if matches!(pattern.get(1), Some('*' | '?' | '[' | ']' | '\\')) => {
            (pattern[1] == c).then_some(2)
        }
        '[' => {
            let negated = matches!(pattern.get(1), Some('!' | '^'));
            let first = 1 + usize::from(negated);
            // A `]` right at the start is a member. Without an end, `[` is
            // just a character.
            let Some(end) = pattern
                .iter()
                .skip(first + 1)
                .position(|c| *c == ']')
                .map(|at| first + 1 + at)
            else {
                return (c == '[').then_some(1);
            };
            let mut members = &pattern[first..end];
            let mut found = false;
            while let Some(&low) = members.first() {
                if let [_, '-', high, ..] = *members {
                    found |= (low..=high).contains(&c);
                    members = &members[3..];
                } else {
                    found |= low == c;
                    members = &members[1..];
                }
            }
            (found != negated).then_some(end + 1)
        }
        literal => (literal == c).then_some(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn prefix_case_insensitive() {
        assert!(matches(FilterStrategy::Prefix, "Checkout", "ch"));
        assert!(matches(FilterStrategy::Prefix, "checkout", "Ch"));
        assert!(!matches(FilterStrategy::Prefix, "commit", "ch"));
    }

    /// The streaming comparison agrees with the previous implementation —
    /// lowercase each char into a new string, then compare — including chars
    /// whose lowercase form is longer (`İ`) and per-char sigma.
    #[test]
    fn prefix_match_equals_lowercase_then_compare() {
        let words = [
            "",
            "ch",
            "Checkout",
            "İstanbul",
            "i̇s",
            "ß",
            "SS",
            "-C",
            "日本",
            "ΣΑΣ",
            "σας",
            "σασ",
        ];
        let lower = |s: &str| s.chars().flat_map(char::to_lowercase).collect::<String>();
        for s in words {
            for p in words {
                let expected = lower(s).starts_with(&lower(p));
                assert_eq!(ci_starts_with(s, p), expected, "{s:?} / {p:?}");
            }
        }
    }

    #[test]
    fn wildcards_match_as_the_shell_expands_them() {
        for (pattern, name, expected) in [
            ("*.md", "readme.md", true),
            ("*.md", "readme.mdx", false),
            ("r*d", "readme.md", true),
            ("*a*b*c", "xxaxxbxbxc", true),
            ("*a*b*c", "xxaxxbxbx", false),
            ("a?c", "abc", true),
            ("a?c", "ac", false),
            ("[a-c]x", "bx", true),
            ("[a-c]x", "dx", false),
            ("[!a-c]x", "dx", true),
            ("[^a-c]x", "bx", false),
            ("[]]", "]", true),
            ("[a-]", "-", true),
            // No closing bracket: a plain character.
            ("a[b", "a[b", true),
            ("a[b", "ab", false),
            (r"a\*b", "a*b", true),
            (r"a\*b", "axb", false),
            ("*", "", true),
            ("", "", true),
            ("日*語", "日本語", true),
        ] {
            assert_eq!(glob_match(pattern, name), expected, "{pattern} / {name}");
        }
    }

    #[test]
    fn contains_covers_every_strategy() {
        let words = [
            "",
            "ch",
            "Checkout",
            "İstanbul",
            "ß",
            "-C",
            "日本",
            "ΣΑΣ",
            "σας",
        ];
        for s in words {
            for query in words {
                let contains = ci_contains(s, query);
                for strategy in [
                    FilterStrategy::Default,
                    FilterStrategy::Prefix,
                    FilterStrategy::Fuzzy,
                ] {
                    assert!(
                        contains || !matches(strategy, s, query),
                        "{s:?} / {query:?}"
                    );
                }
            }
        }
    }

    #[test]
    fn fuzzy_contains() {
        assert!(matches(FilterStrategy::Fuzzy, "git-checkout", "check"));
        assert!(!matches(FilterStrategy::Fuzzy, "git-commit", "check"));
    }

    #[test]
    fn flags_case_insensitive() {
        // Upstream matches flags case-insensitively: typing `-c` surfaces
        // both `-C` and `-c` as candidates, so both directions match.
        assert!(matches(FilterStrategy::Prefix, "-l", "-l"));
        assert!(matches(FilterStrategy::Prefix, "-L", "-l"));
        assert!(matches(FilterStrategy::Prefix, "-l", "-L"));
        // Long flags too.
        assert!(matches(FilterStrategy::Prefix, "--long", "--long"));
        assert!(matches(FilterStrategy::Prefix, "--Long", "--long"));
        // Fuzzy flag matches are case-insensitive as well.
        assert!(matches(FilterStrategy::Fuzzy, "--verbose", "-v"));
        assert!(matches(FilterStrategy::Fuzzy, "--Verbose", "-v"));
    }
}
