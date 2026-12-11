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
            candidate.to_lowercase().contains(&query.to_lowercase())
        }
    }
}

/// Prefix match of the lowercased strings, compared as they are lowercased:
/// collecting both into new strings cost two allocations per candidate per
/// keystroke (#233).
fn ci_starts_with(s: &str, prefix: &str) -> bool {
    let mut lowered = s.chars().flat_map(char::to_lowercase);
    prefix
        .chars()
        .flat_map(char::to_lowercase)
        .all(|p| lowered.next() == Some(p))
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
