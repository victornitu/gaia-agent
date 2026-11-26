//! Extracting and conservatively normalising the final answer.
//!
//! # The answer protocol
//!
//! The model ends its reply with a line `FINAL ANSWER: <answer>`. The
//! protocol is line-oriented and parsed on the original string, so no byte
//! offset is ever carried between differently transformed copies of the text
//! (Unicode case mapping can change byte lengths: `İ` is 2 bytes, its
//! lowercase `i̇` is 3).
//!
//! * A **marker line** starts, after optional markdown decoration (`*`, `_`,
//!   `#`, `>`, `-`, spaces), with `final answer` in any ASCII case, optional
//!   closing emphasis, and a colon. "My final answer: 4" in the middle of a
//!   sentence is prose, not a marker.
//! * The answer is the rest of the marker line, or the next non-empty line if
//!   the marker line ends at the colon.
//! * **Several markers** with the same answer are accepted; markers with
//!   different answers are [`Extraction::Ambiguous`] and nothing is
//!   submitted, because guessing which one the model meant would be a
//!   probabilistic decision hidden in deterministic code.
//!
//! Exact-match scoring makes formatting part of correctness, but changing an
//! answer's meaning to chase a score would be wrong. [`normalize`] therefore
//! only removes presentation the model added *around* the answer.

/// The outcome of looking for the answer line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Extraction {
    Answer(String),
    /// No marker line.
    Missing,
    /// A marker with nothing after it.
    Empty,
    /// Marker lines with different answers.
    Ambiguous(Vec<String>),
}

impl Extraction {
    pub fn answer(&self) -> Option<&str> {
        match self {
            Self::Answer(answer) => Some(answer),
            _ => None,
        }
    }
}

const MARKER: &str = "final answer";

/// The text after the marker on a marker line, or `None` if `line` is not a
/// marker line. All slicing happens at ASCII boundaries of `line` itself.
fn marker_rest(line: &str) -> Option<&str> {
    let body = line.trim_start_matches(|c: char| c.is_whitespace() || "*_#>-".contains(c));
    let head = body.get(..MARKER.len())?;
    if !head.eq_ignore_ascii_case(MARKER) {
        return None;
    }
    let after = body[MARKER.len()..].trim_start_matches(['*', '_', ' ']);
    let rest = after.strip_prefix(':')?;
    Some(rest.trim_start_matches(['*', '_']).trim())
}

/// Find the final answer in a model reply.
pub fn extract(output: &str) -> Extraction {
    let lines: Vec<&str> = output.lines().collect();
    let mut answers: Vec<String> = Vec::new();
    let mut empty_marker = false;
    for (index, line) in lines.iter().enumerate() {
        let Some(rest) = marker_rest(line) else {
            continue;
        };
        let answer = if rest.is_empty() {
            lines[index + 1..]
                .iter()
                .map(|line| line.trim())
                .find(|line| !line.is_empty() && marker_rest(line).is_none())
        } else {
            Some(rest)
        };
        match answer {
            Some(answer) => answers.push(answer.to_owned()),
            None => empty_marker = true,
        }
    }
    let mut distinct = answers.clone();
    distinct.dedup();
    distinct.sort();
    distinct.dedup();
    match distinct.len() {
        0 if empty_marker => Extraction::Empty,
        0 => Extraction::Missing,
        1 => Extraction::Answer(answers.remove(0)),
        _ => Extraction::Ambiguous(answers),
    }
}

/// The answer, if the reply contains exactly one (possibly repeated) answer.
pub fn extract_final_answer(output: &str) -> Option<String> {
    match extract(output) {
        Extraction::Answer(answer) => Some(answer),
        _ => None,
    }
}

/// Remove presentation without changing meaning:
///
/// * markdown emphasis or code spans wrapping the *whole* answer
///   (`**Paris**`, `` `Qd1+` ``);
/// * straight or typographic quotes wrapping the whole answer when the answer
///   contains no other quote of that kind (`"Extremely"`, but not
///   `"a" and "b"`);
/// * square brackets wrapping the whole answer: the GAIA answer template is
///   `FINAL ANSWER: [YOUR FINAL ANSWER]`, and models sometimes copy them;
/// * one trailing sentence period, but not one that ends an abbreviation
///   ("U.S.", "Jr.") or a number;
/// * runs of whitespace, collapsed to one space.
///
/// It never changes case, rounds, reorders, removes inner punctuation or
/// rewrites words. No rule refers to any particular question.
pub fn normalize(answer: &str) -> String {
    let mut text = answer.trim().to_owned();
    loop {
        let before = text.clone();
        for (open, close) in [
            ("**", "**"),
            ("__", "__"),
            ("`", "`"),
            ("\"", "\""),
            ("“", "”"),
            ("[", "]"),
        ] {
            if text.len() > open.len() + close.len()
                && text.starts_with(open)
                && text.ends_with(close)
            {
                let inner = &text[open.len()..text.len() - close.len()];
                if !inner.contains(open) && !inner.contains(close) {
                    text = inner.trim().to_owned();
                }
            }
        }
        if let Some(stripped) = strip_sentence_period(&text) {
            text = stripped;
        }
        if text == before {
            break;
        }
    }
    text.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strip one trailing period that ends a sentence, but not one that belongs
/// to an abbreviation ("U.S.", "Jr.", "e.g.").
fn strip_sentence_period(text: &str) -> Option<String> {
    let body = text.strip_suffix('.')?;
    let last_word = body
        .rsplit(|c: char| c.is_whitespace())
        .next()
        .unwrap_or(body);
    let is_abbreviation = last_word.contains('.')
        || (last_word.chars().count() <= 3
            && last_word.chars().next().is_some_and(char::is_uppercase)
            && body.split_whitespace().count() > 1);
    if is_abbreviation && body.parse::<f64>().is_err() {
        return None;
    }
    Some(body.trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_the_answer_line() {
        let output = "I checked two sources.\nFINAL ANSWER: Paris\n";
        assert_eq!(extract_final_answer(output).as_deref(), Some("Paris"));
        assert_eq!(
            extract_final_answer("**FINAL ANSWER:** b, e").as_deref(),
            Some("b, e")
        );
        assert_eq!(
            extract_final_answer("**Final answer**: 42").as_deref(),
            Some("42")
        );
        assert_eq!(
            extract_final_answer("FINAL ANSWER:\n\n  Rd5  \nbecause...").as_deref(),
            Some("Rd5")
        );
        assert_eq!(
            extract_final_answer("## Final Answer: 7").as_deref(),
            Some("7")
        );
    }

    #[test]
    fn markers_inside_prose_are_not_markers() {
        let output = "My draft final answer: 3 was wrong.\nOn reflection...\nFINAL ANSWER: 4";
        assert_eq!(extract(output), Extraction::Answer("4".into()));
        assert_eq!(
            extract("I will give the final answer: soon."),
            Extraction::Missing
        );
    }

    #[test]
    fn missing_empty_and_ambiguous_markers() {
        assert_eq!(extract("The answer is 4."), Extraction::Missing);
        assert_eq!(extract("FINAL ANSWER"), Extraction::Missing);
        assert_eq!(extract("FINAL ANSWER:   "), Extraction::Empty);
        assert_eq!(
            extract("FINAL ANSWER: 3\nFINAL ANSWER: 4"),
            Extraction::Ambiguous(vec!["3".into(), "4".into()])
        );
        assert_eq!(
            extract("FINAL ANSWER: 4\nchecked again\nFINAL ANSWER: 4"),
            Extraction::Answer("4".into())
        );
        // An empty marker followed by another marker does not borrow its line.
        assert_eq!(
            extract("FINAL ANSWER:\nFINAL ANSWER: 5"),
            Extraction::Answer("5".into())
        );
    }

    /// Regression for P2-03: the old code computed an offset in the
    /// lowercased string and sliced the original with it, which panicked or
    /// cut the wrong text when lowercasing changed byte lengths.
    #[test]
    fn unicode_before_the_marker_is_safe() {
        let output = "İİİİİİİİ explanation\nFINAL ANSWER: Paris";
        assert_eq!(extract_final_answer(output).as_deref(), Some("Paris"));
        let output = "ẞ straße ΣΑΣ\nFinal Answer: Zürich";
        assert_eq!(extract_final_answer(output).as_deref(), Some("Zürich"));
        // A non-ASCII character exactly where the marker would end.
        assert_eq!(extract("final answeŕ: x"), Extraction::Missing);
    }

    #[test]
    fn international_and_combining_answers_are_kept_exactly() {
        for answer in [
            "Zoë Saldaña",
            "Dvořák",
            "e\u{301}cole",
            "北京",
            "Ångström",
            "José María",
        ] {
            let output = format!("Evidence.\nFINAL ANSWER: {answer}");
            assert_eq!(extract_final_answer(&output).as_deref(), Some(answer));
            assert_eq!(normalize(answer), answer);
        }
    }

    #[test]
    fn adversarial_marker_syntax_does_not_panic() {
        for output in [
            ":",
            "FINAL ANSWER::",
            "FINAL ANSWER: : :",
            "*****",
            "final answer**",
            "FINAL ANSWER:\u{0}",
            "\u{feff}FINAL ANSWER: x",
            "FINAL ANSWER: \u{202e}gnp.exe",
            "> - # **final ANSWER**:   ok",
        ] {
            let _ = extract(output);
        }
        assert_eq!(
            extract("> - # **final ANSWER**:   ok"),
            Extraction::Answer("ok".into())
        );
    }

    /// A light property check without extra dependencies: for many
    /// generated strings, extraction never panics and any answer it returns
    /// is a substring of the input.
    #[test]
    fn extraction_never_panics_and_returns_substrings() {
        let alphabet: Vec<char> = "aFİi̇ẞ:*_ \n#>ñ北\u{301}AnSwEr.".chars().collect();
        let mut seed: u64 = 0x9e37_79b9_7f4a_7c15;
        for _ in 0..5_000 {
            let length = (seed % 40) as usize;
            let mut text = String::new();
            for _ in 0..length {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                text.push(alphabet[(seed % alphabet.len() as u64) as usize]);
            }
            if seed.is_multiple_of(3) {
                text.push_str("\nfinal answer: ");
            }
            if let Extraction::Answer(answer) = extract(&text) {
                assert!(text.contains(answer.as_str()), "{text:?} -> {answer:?}");
            }
            let _ = normalize(&text);
        }
    }

    #[test]
    fn normalization_removes_only_presentation() {
        assert_eq!(normalize("  **Paris**  "), "Paris");
        assert_eq!(normalize("`Qd1+`"), "Qd1+");
        assert_eq!(normalize("\"Extremely\""), "Extremely");
        assert_eq!(normalize("Paris."), "Paris");
        assert_eq!(normalize("89706.00"), "89706.00");
        assert_eq!(normalize("3.5."), "3.5");
        assert_eq!(
            normalize("broccoli,  celery, lettuce"),
            "broccoli, celery, lettuce"
        );
        assert_eq!(normalize("[1, 2, 3]"), "1, 2, 3");
    }

    #[test]
    fn normalization_preserves_meaningful_text() {
        assert_eq!(normalize("Washington, D.C."), "Washington, D.C.");
        assert_eq!(normalize("U.S."), "U.S.");
        assert_eq!(
            normalize("Martin Luther King Jr."),
            "Martin Luther King Jr."
        );
        assert_eq!(normalize("e4"), "e4");
        assert_eq!(normalize("0"), "0");
        assert_eq!(normalize("1,000"), "1,000", "numbers are not reformatted");
        assert_eq!(normalize("-5"), "-5");
        assert_eq!(normalize("3/4"), "3/4");
        assert_eq!(normalize("C++"), "C++");
        assert_eq!(normalize("Rd5+!"), "Rd5+!");
        assert_eq!(
            normalize("\"a\" and \"b\""),
            "\"a\" and \"b\"",
            "inner quotes are kept"
        );
        assert_eq!(
            normalize("[a] and [b]"),
            "[a] and [b]",
            "brackets that do not wrap the whole answer are kept"
        );
        assert_eq!(normalize("**bold** and **more**"), "**bold** and **more**");
    }

    #[test]
    fn markdown_and_multiline_replies() {
        let output = "## Evidence\n- source 1\n- source 2\n\n**FINAL ANSWER:** `right`\n\nThanks!";
        let raw = extract_final_answer(output).expect("answer");
        assert_eq!(raw, "`right`");
        assert_eq!(normalize(&raw), "right");
    }
}
