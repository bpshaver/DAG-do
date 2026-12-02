//! Matching task titles against a search query.
//!
//! Two modes, chosen by the query itself:
//!
//! - **Fuzzy** (the default) is fzf-style subsequence matching, case-insensitive.
//!   `dsch` finds "design schema". This is what makes a search box worth having
//!   over a substring filter — you type the shape of a name, not its spelling.
//! - **Exact**, written with a leading `!`, is a case-*sensitive* substring.
//!   `!Foobar` finds "Foobarbaz" but not "foobar" and not "football bar". It is
//!   the escape hatch for when fuzzy matching is too generous.
//!
//! Case sensitivity is the deliberate difference between them: fuzzy is for
//! finding something quickly, exact is for saying precisely what you mean.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Fuzzy,
    Exact,
}

/// Split a query into its mode and the term to match on.
///
/// A trailing `!` is accepted and discarded too, so `!term` and `!term!` both
/// work — the marks are a delimiter either way, and guessing wrong about which
/// spelling was meant would silently search for a literal `!`.
pub fn parse(query: &str) -> (Mode, &str) {
    let trimmed = query.trim();
    match trimmed.strip_prefix('!') {
        Some(rest) => (Mode::Exact, rest.strip_suffix('!').unwrap_or(rest).trim()),
        None => (Mode::Fuzzy, trimmed),
    }
}

/// Whether `title` matches `query`, in whichever mode the query asks for.
///
/// An empty term matches everything — including a bare `!`, so the screen does
/// not blank out between typing the mark and the word after it.
pub fn matches(query: &str, title: &str) -> bool {
    score(query, title).is_some()
}

/// How well `title` matches `query`, higher is better. `None` is no match.
///
/// The filter behind `s` only needs [`matches`], but the add-field's picker has
/// to put the likeliest candidate first — so the weighting that was always
/// computed is now returned rather than thrown away.
pub fn score(query: &str, title: &str) -> Option<i32> {
    match parse(query) {
        (Mode::Exact, "") => Some(0),
        (Mode::Exact, term) => {
            let at = title.find(term)?;
            // The two signals a substring hit offers, weighted the same way
            // fuzzy weights them: earlier is better, shorter is better.
            Some(-(at as i32) - (title.chars().count() as i32 / 8))
        }
        (Mode::Fuzzy, term) => fuzzy_score(term, title),
    }
}

/// Ranking score for a fuzzy match, higher is better.
fn fuzzy_score(term: &str, title: &str) -> Option<i32> {
    if term.is_empty() {
        return Some(0);
    }

    // Lowercase both once rather than per comparison. `char` comparison rather
    // than bytes so non-ASCII titles behave.
    let needle: Vec<char> = term.to_lowercase().chars().collect();
    let hay: Vec<char> = title.to_lowercase().chars().collect();

    let mut total = 0;
    let mut streak = 0;
    let mut at = 0usize;

    for (nth, wanted) in needle.iter().enumerate() {
        let found = hay[at..].iter().position(|c| c == wanted)? + at;

        // Reward runs of adjacent characters and matches at a word start, so
        // "ds" prefers "design schema" over "adds".
        if found == at && at > 0 {
            streak += 1;
            total += 5 + streak;
        } else {
            streak = 0;
            let at_boundary =
                found == 0 || hay.get(found - 1).is_some_and(|c| !c.is_alphanumeric());
            total += if at_boundary { 8 } else { 1 };

            // Every break after the first character costs, or six letters each
            // landing on a word start would beat one six-letter run: "p a r s e
            // r" outranked "fix the parser tests" for "parser", which is the
            // wrong suggestion to put first. The first character is exempt —
            // where the match *starts* is not a gap.
            if nth > 0 {
                total -= 3;
            }
        }

        at = found + 1;
    }

    // Shorter titles that satisfy the same query are the better match.
    Some(total - (hay.len() as i32 / 8))
}

#[cfg(test)]
mod tests {
    use super::*;

    // ---- the reported behaviour --------------------------------------------

    #[test]
    fn exact_mode_is_a_case_sensitive_substring() {
        assert!(matches("!Foobar", "Foobarbaz"), "substring, so a prefix counts");
        assert!(!matches("!Foobar", "foobar"), "case must match exactly");
        assert!(
            !matches("!Foobar", "football bar"),
            "substring, not subsequence"
        );
    }

    #[test]
    fn fuzzy_would_have_matched_all_three() {
        // Which is precisely why the exact mode is worth having.
        assert!(matches("Foobar", "Foobarbaz"));
        assert!(matches("Foobar", "foobar"));
        assert!(matches("Foobar", "football bar"));
    }

    #[test]
    fn the_marks_may_wrap_the_term_or_just_lead_it() {
        assert_eq!(parse("!term"), (Mode::Exact, "term"));
        assert_eq!(parse("!term!"), (Mode::Exact, "term"));
        assert_eq!(parse("  ! term !  "), (Mode::Exact, "term"));
        assert_eq!(parse("term"), (Mode::Fuzzy, "term"));
    }

    #[test]
    fn a_bare_mark_does_not_blank_the_screen() {
        // Typed on the way to `!something`; matching nothing mid-keystroke would
        // make the canvas flash empty.
        assert!(matches("!", "anything"));
        assert!(matches("!!", "anything"));
    }

    #[test]
    fn exact_terms_keep_their_inner_spaces() {
        assert!(matches("!foo bar", "a foo bar here"));
        assert!(!matches("!foo bar", "foobar"));
    }

    // ---- fuzzy -------------------------------------------------------------

    #[test]
    fn an_empty_query_matches_everything() {
        assert!(matches("", "anything at all"));
        assert!(matches("   ", "anything at all"));
    }

    #[test]
    fn characters_may_be_spread_through_the_title() {
        assert!(matches("dsch", "design schema"));
        assert!(matches("bapi", "build API"));
        assert!(matches("gc", "graph canvas"));
    }

    #[test]
    fn order_matters() {
        assert!(matches("ds", "design schema"));
        assert!(!matches("sd", "design schema"), "wrong order is not a match");
    }

    #[test]
    fn fuzzy_ignores_case_in_both_directions() {
        assert!(matches("API", "build api"));
        assert!(matches("api", "build API"));
    }

    #[test]
    fn missing_characters_do_not_match() {
        assert!(!matches("zzz", "design schema"));
        assert!(!matches("designs", "design"), "query longer than the title");
    }

    #[test]
    fn a_contiguous_hit_beats_a_scattered_one() {
        let tight = fuzzy_score("schema", "schema").unwrap();
        let loose = fuzzy_score("schema", "s c h e m a spread out").unwrap();
        assert!(tight > loose, "tight={tight} loose={loose}");
    }

    #[test]
    fn a_word_start_beats_a_mid_word_hit() {
        let boundary = fuzzy_score("c", "graph canvas").unwrap();
        let inside = fuzzy_score("c", "reconcile").unwrap();
        assert!(boundary > inside, "boundary={boundary} inside={inside}");
    }

    #[test]
    fn non_ascii_titles_do_not_panic_or_mismatch() {
        assert!(matches("caf", "café renovation"));
        assert!(matches("é", "café renovation"));
        assert!(!matches("xé", "café renovation"));
        assert!(matches("!café", "café renovation"));
    }
}

#[cfg(test)]
mod ranking_tests {
    use super::*;

    fn best<'a>(query: &str, titles: &[&'a str]) -> Vec<&'a str> {
        let mut scored: Vec<(i32, &str)> = titles
            .iter()
            .filter_map(|t| score(query, t).map(|s| (s, *t)))
            .collect();
        scored.sort_by_key(|a| std::cmp::Reverse(a.0));
        scored.into_iter().map(|(_, t)| t).collect()
    }

    #[test]
    fn scoring_and_matching_never_disagree() {
        // `matches` is defined in terms of `score`, and this is the property that
        // makes that safe: a scored title is a matching one.
        for (query, title) in [
            ("dsch", "design schema"),
            ("zzz", "design schema"),
            ("!Foobar", "foobar"),
            ("!Foobar", "Foobarbaz"),
            ("", "anything"),
            ("!", "anything"),
        ] {
            assert_eq!(
                matches(query, title),
                score(query, title).is_some(),
                "{query:?} against {title:?}"
            );
        }
    }

    #[test]
    fn the_tightest_match_is_offered_first() {
        assert_eq!(
            best("parser", &["fix the parser tests", "parser", "p a r s e r"]),
            vec!["parser", "fix the parser tests", "p a r s e r"]
        );
    }

    #[test]
    fn one_run_beats_the_same_letters_scattered_over_word_starts() {
        // The case the gap penalty exists for. Without it, every letter landing
        // on a word boundary out-scored a single contiguous hit, and the picker
        // put the nonsense title first.
        let run = score("parser", "fix the parser tests").unwrap();
        let scattered = score("parser", "p a r s e r").unwrap();
        assert!(run > scattered, "run={run} scattered={scattered}");
    }

    #[test]
    fn an_exact_query_prefers_the_earlier_hit() {
        assert_eq!(
            best("!Sprint", &["planning for Sprint 2", "Sprint 2"]),
            vec!["Sprint 2", "planning for Sprint 2"]
        );
    }

    #[test]
    fn an_exact_query_still_refuses_a_case_mismatch() {
        assert_eq!(score("!Sprint", "sprint 2"), None);
    }

    #[test]
    fn an_empty_query_scores_everything_equally() {
        // It matches everything, so no ordering is claimed: the picker's own
        // minimum length keeps this off the screen anyway.
        assert_eq!(score("", "one"), Some(0));
        assert_eq!(score("  ", "another"), Some(0));
    }
}
