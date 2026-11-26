//! Extracting and conservatively normalising the final answer.
//!
//! Exact-match scoring makes formatting part of correctness, but changing an
//! answer's meaning to chase a score would be wrong. Normalisation therefore
//! only removes presentation the model added around the answer: markdown
//! emphasis, wrapping quotes or backticks, a trailing sentence period, and
//! whitespace. It never rounds numbers, reorders lists or rewrites words.

/// The text after the last `FINAL ANSWER:` marker, if any.
pub fn extract_final_answer(output: &str) -> Option<String> {
    let lower = output.to_lowercase();
    // Markers like `**FINAL ANSWER:**` put emphasis around the colon.
    let marker = "final answer";
    let start = lower.rfind(marker)?;
    let rest = &output[start + marker.len()..];
    let rest = rest.trim_start_matches(['*', '_', ' ']);
    let rest = rest.strip_prefix(':')?;
    let answer = rest.trim_start_matches(['*', '_']).trim();
    // Keep only the first non-empty line: anything after is commentary.
    let first_line = answer
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    Some(first_line.to_owned())
}

/// Remove presentation without changing meaning.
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
                && !text[open.len()..text.len() - close.len()].contains(open)
            {
                text = text[open.len()..text.len() - close.len()].trim().to_owned();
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
        || (last_word.len() <= 3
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
    fn extracts_the_last_answer_line() {
        let output = "I checked two sources.\nFINAL ANSWER: Paris\n";
        assert_eq!(extract_final_answer(output).as_deref(), Some("Paris"));
        let output = "draft FINAL ANSWER: 3\nOn reflection...\nFinal Answer: 4";
        assert_eq!(extract_final_answer(output).as_deref(), Some("4"));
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
    }

    #[test]
    fn missing_marker_is_none() {
        assert_eq!(extract_final_answer("The answer is 4."), None);
        assert_eq!(extract_final_answer("FINAL ANSWER"), None);
        assert_eq!(extract_final_answer("FINAL ANSWER:   "), None);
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
        assert_eq!(
            normalize("\"a\" and \"b\""),
            "\"a\" and \"b\"",
            "inner quotes are kept"
        );
    }
}
