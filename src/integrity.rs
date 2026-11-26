//! Benchmark-integrity policy: deterministic limits on what the agent may
//! reach while researching a benchmark question.
//!
//! The agent must find answers, not look them up. The privileged GAIA client
//! is never a model tool, but a general-purpose web tool could reach the
//! same resources (the scoring API, its attachment endpoint, published
//! answer sets, other students' solutions) by URL. This module closes the
//! routes that can be recognised mechanically:
//!
//! | Rule | Applies to |
//! | --- | --- |
//! | The configured scoring API origin and the course's scoring host are blocked | every model-directed URL and every redirect hop |
//! | All `*.hf.space` apps are blocked (running Spaces, including other students' agents) | same |
//! | On code and dataset hosts (Hugging Face Hub, GitHub, GitLab, Kaggle), paths naming the benchmark or the assignment are blocked | same, and search results |
//! | Anywhere, URLs combining "gaia" with answer, solution, benchmark, leaderboard or walkthrough are blocked | same, and search results |
//! | Search queries about benchmark answers or the assignment are refused | `web_search` |
//! | Search queries that copy a long stretch of the question verbatim are refused, unless the stretch is a quotation in the question | `web_search` |
//!
//! What it cannot do: classify arbitrary public pages. A blog post that
//! happens to discuss a question under an unrelated URL will not be caught.
//! The prompt states the policy so the model does not go looking, and every
//! source the agent reads is recorded for later contamination review. These
//! are the residual risks documented in `docs/10-security-and-threat-model.md`.

use url::Url;

/// The course's scoring service. Blocked even if `GAIA_API_URL` points
/// elsewhere (for example at a mock server in tests).
pub const COURSE_SCORING_HOST: &str = "agents-course-unit4-scoring.hf.space";

/// Hosts that serve code, datasets and notebooks.
const CODE_HOSTS: [&str; 9] = [
    "huggingface.co",
    "hf.co",
    "github.com",
    "raw.githubusercontent.com",
    "gist.github.com",
    "gist.githubusercontent.com",
    "gitlab.com",
    "kaggle.com",
    "www.kaggle.com",
];

/// Path fragments on code hosts that name the benchmark or the assignment.
const BENCHMARK_PATH_TERMS: [&str; 7] = [
    "gaia",
    "final_assignment",
    "final-assignment",
    "finalassignment",
    "unit4",
    "unit-4",
    "agents-course",
];

/// Words that, next to "gaia", indicate answers rather than, say, the
/// Gaia space telescope or the Gaia hypothesis.
const ANSWER_TERMS: [&str; 6] = [
    "answer",
    "solution",
    "benchmark",
    "leaderboard",
    "walkthrough",
    "ground-truth",
];

/// Shortest run of words copied from the question that counts as searching
/// for the question itself.
pub const MAX_VERBATIM_WORDS: usize = 8;

#[derive(Clone, Debug)]
pub struct IntegrityPolicy {
    /// Host and optional explicit port of the configured scoring API.
    scoring: Option<(String, Option<u16>)>,
}

impl Default for IntegrityPolicy {
    fn default() -> Self {
        Self::new(crate::config::DEFAULT_GAIA_API_URL)
    }
}

impl IntegrityPolicy {
    pub fn new(scoring_api_url: &str) -> Self {
        let scoring = Url::parse(scoring_api_url).ok().and_then(|url| {
            url.host_str()
                .map(|host| (host.to_ascii_lowercase(), url.port()))
        });
        Self { scoring }
    }

    /// A stable description of the rules, for the experiment identity.
    pub fn describe(&self) -> serde_json::Value {
        serde_json::json!({
            "version": 1,
            "scoring_host": self.scoring.as_ref().map(|(host, _)| host),
            "course_scoring_host": COURSE_SCORING_HOST,
            "code_hosts": CODE_HOSTS,
            "benchmark_path_terms": BENCHMARK_PATH_TERMS,
            "answer_terms": ANSWER_TERMS,
            "max_verbatim_words": MAX_VERBATIM_WORDS,
        })
    }

    /// Whether the model may reach `url`. The error is shown to the model.
    pub fn check_url(&self, url: &Url) -> Result<(), String> {
        let host = url
            .host_str()
            .unwrap_or_default()
            .trim_end_matches('.')
            .to_ascii_lowercase();
        let denied = |what: &str| {
            Err(format!(
                "benchmark-integrity policy: {what} is not available to research tools"
            ))
        };
        if let Some((scoring, port)) = &self.scoring
            && is_same_or_subdomain(&host, scoring)
            && port.is_none_or(|port| url.port_or_known_default() == Some(port))
        {
            return denied("the scoring API");
        }
        if is_same_or_subdomain(&host, COURSE_SCORING_HOST) {
            return denied("the scoring API");
        }
        if host.ends_with(".hf.space") {
            return denied("a running Hugging Face Space");
        }
        let path = percent_decoded(url.path()).to_ascii_lowercase();
        let query = percent_decoded(url.query().unwrap_or_default()).to_ascii_lowercase();
        if CODE_HOSTS
            .iter()
            .any(|code_host| is_same_or_subdomain(&host, code_host))
            && BENCHMARK_PATH_TERMS.iter().any(|term| path.contains(term))
        {
            return denied("benchmark or assignment material on a code or dataset host");
        }
        let everything = format!("{host}{path}?{query}");
        if mentions_benchmark_answers(&everything) {
            return denied("a page about benchmark answers");
        }
        Ok(())
    }

    /// Whether `query` may be sent to the search provider while solving
    /// `question`. The error is shown to the model.
    pub fn check_search_query(&self, query: &str, question: &str) -> Result<(), String> {
        let lowered = query.to_lowercase();
        if mentions_benchmark_answers(&lowered)
            || lowered.contains("agents course")
            || lowered.contains("agents-course")
            || lowered.contains("final assignment")
            || lowered.contains("unit 4 ")
            || lowered.contains("hf.space")
        {
            return Err(
                "benchmark-integrity policy: searching for benchmark answers or for this \
                 assignment is not allowed; research the underlying subject instead"
                    .to_owned(),
            );
        }
        if let Some(run) = longest_shared_run(query, question)
            && run.len() >= MAX_VERBATIM_WORDS
            && !is_quoted_in(&run, question)
        {
            return Err(format!(
                "benchmark-integrity policy: the query copies {} consecutive words of the \
                 question; search for the facts you need (names, titles, dates) rather than \
                 for the question itself",
                run.len()
            ));
        }
        Ok(())
    }
}

fn is_same_or_subdomain(host: &str, base: &str) -> bool {
    host == base || host.ends_with(&format!(".{base}"))
}

fn percent_decoded(text: &str) -> String {
    url::form_urlencoded::parse(text.as_bytes())
        .map(|(key, value)| {
            if value.is_empty() {
                key.into_owned()
            } else {
                format!("{key}={value}")
            }
        })
        .collect::<Vec<_>>()
        .join("&")
}

fn mentions_benchmark_answers(text: &str) -> bool {
    text.contains("gaia") && ANSWER_TERMS.iter().any(|term| text.contains(term))
}

fn words(text: &str) -> Vec<String> {
    text.split(|c: char| !c.is_alphanumeric())
        .filter(|word| !word.is_empty())
        .map(str::to_lowercase)
        .collect()
}

/// The longest run of consecutive words that `query` and `question` share.
fn longest_shared_run(query: &str, question: &str) -> Option<Vec<String>> {
    let query = words(query);
    let question = words(question);
    let mut best: &[String] = &[];
    for start in 0..query.len() {
        for offset in 0..question.len() {
            let mut length = 0;
            while start + length < query.len()
                && offset + length < question.len()
                && query[start + length] == question[offset + length]
            {
                length += 1;
            }
            if length > best.len() {
                best = &query[start..start + length];
            }
        }
    }
    (!best.is_empty()).then(|| best.to_vec())
}

/// Whether `run` lies inside a quotation in `question`: searching for a
/// quoted title or line is ordinary research.
fn is_quoted_in(run: &[String], question: &str) -> bool {
    let joined = run.join(" ");
    let mut quoted = Vec::new();
    for (open, close) in [('"', '"'), ('“', '”'), ('\'', '\'')] {
        let mut rest = question;
        while let Some(start) = rest.find(open) {
            let after = &rest[start + open.len_utf8()..];
            let Some(end) = after.find(close) else {
                break;
            };
            quoted.push(words(&after[..end]).join(" "));
            rest = &after[end + close.len_utf8()..];
        }
    }
    quoted.iter().any(|quote| quote.contains(&joined))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn check(url: &str) -> Result<(), String> {
        IntegrityPolicy::default().check_url(&Url::parse(url).expect("url"))
    }

    #[test]
    fn scoring_api_and_spaces_are_blocked() {
        for url in [
            "https://agents-course-unit4-scoring.hf.space/questions",
            "https://agents-course-unit4-scoring.hf.space/files/00000000-0000-0000-0000-000000000000",
            "https://AGENTS-COURSE-UNIT4-SCORING.HF.SPACE./submit",
            "https://someone-final-assignment-template.hf.space/",
            "https://anything.hf.space/api",
        ] {
            assert!(check(url).is_err(), "{url}");
        }
    }

    #[test]
    fn a_custom_scoring_origin_is_blocked_by_host_and_port() {
        let policy = IntegrityPolicy::new("http://127.0.0.1:4545");
        let blocked = Url::parse("http://127.0.0.1:4545/files/x").expect("url");
        let other_port = Url::parse("http://127.0.0.1:4546/page").expect("url");
        assert!(policy.check_url(&blocked).is_err());
        assert!(policy.check_url(&other_port).is_ok());
    }

    #[test]
    fn benchmark_material_on_code_hosts_is_blocked() {
        for url in [
            "https://huggingface.co/datasets/gaia-benchmark/GAIA",
            "https://huggingface.co/datasets/someone/GAIA-validation-answers/resolve/main/x.json",
            "https://huggingface.co/spaces/someone/Final_Assignment_Template/blob/main/app.py",
            "https://github.com/someone/agents-course-unit4",
            "https://raw.githubusercontent.com/someone/repo/main/gaia_answers.json",
            "https://www.kaggle.com/code/someone/gaia-level-1",
            "https://huggingface.co/learn/agents-course/unit4/hands-on",
            "https://github.com/someone/repo/blob/main/%67aia.py",
        ] {
            assert!(check(url).is_err(), "{url}");
        }
    }

    #[test]
    fn answer_pages_anywhere_are_blocked() {
        for url in [
            "https://blog.example/gaia-benchmark-answers",
            "https://example.org/post?title=gaia+level+1+solutions",
            "https://medium.com/@x/how-i-passed-gaia-leaderboard",
        ] {
            assert!(check(url).is_err(), "{url}");
        }
    }

    #[test]
    fn legitimate_research_is_allowed() {
        for url in [
            "https://en.wikipedia.org/wiki/Gaia_(spacecraft)",
            "https://en.wikipedia.org/wiki/Gaia_hypothesis",
            "https://www.esa.int/Science_Exploration/Space_Science/Gaia",
            "https://huggingface.co/docs/transformers/index",
            "https://github.com/rust-lang/rust",
            "https://www.baseball-reference.com/teams/NYY/1977.shtml",
            "https://arxiv.org/abs/2311.12983",
            "https://pubchem.ncbi.nlm.nih.gov/compound/2244",
        ] {
            assert!(check(url).is_ok(), "{url}");
        }
    }

    const QUESTION: &str = "In the 2018 film whose title is \"The Quick Brown Fox Jumps Over The Lazy Dog Again\", which actor played the lead role in the second half of the movie?";

    #[test]
    fn answer_hunting_queries_are_refused() {
        let policy = IntegrityPolicy::default();
        for query in [
            "GAIA benchmark answers level 1",
            "gaia validation set solutions",
            "agents course final assignment answers",
            "hugging face unit 4 final assignment",
        ] {
            assert!(
                policy.check_search_query(query, QUESTION).is_err(),
                "{query}"
            );
        }
    }

    #[test]
    fn copying_the_question_is_refused_but_quotes_and_facts_are_not() {
        let policy = IntegrityPolicy::default();
        let copied = "which actor played the lead role in the second half of the movie";
        assert!(policy.check_search_query(copied, QUESTION).is_err());
        let quoted = "\"The Quick Brown Fox Jumps Over The Lazy Dog Again\" 2018 film cast";
        assert!(policy.check_search_query(quoted, QUESTION).is_ok());
        assert!(
            policy
                .check_search_query("2018 film lead actor cast list", QUESTION)
                .is_ok()
        );
        assert!(
            policy
                .check_search_query("Gaia spacecraft launch date", QUESTION)
                .is_ok()
        );
    }
}
