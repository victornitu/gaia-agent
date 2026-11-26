//! Paging and searching long text so large documents fit the context window.
//!
//! Tools never dump a whole web page into the conversation. They return a
//! window of at most `max_chars` characters plus the offset of the next
//! window, or snippets around a search term. The model decides what to read;
//! Rust decides how much it may read at once.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use serde::Serialize;

/// A window into a longer text.
#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct TextWindow {
    pub total_chars: usize,
    pub offset: usize,
    pub text: String,
    /// Offset to pass to read the next window, if there is more.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub next_offset: Option<usize>,
}

/// Characters `[offset, offset + max_chars)` of `text`, by `char`, never
/// splitting a UTF-8 sequence.
pub fn window(text: &str, offset: usize, max_chars: usize) -> TextWindow {
    let total_chars = text.chars().count();
    let offset = offset.min(total_chars);
    let slice: String = text.chars().skip(offset).take(max_chars).collect();
    let end = offset + slice.chars().count();
    TextWindow {
        total_chars,
        offset,
        text: slice,
        next_offset: (end < total_chars).then_some(end),
    }
}

#[derive(Clone, Debug, Serialize, PartialEq)]
pub struct Snippet {
    /// Character offset of the match; pass it (minus some context) as
    /// `offset` to read around it.
    pub offset: usize,
    pub text: String,
}

/// Case-insensitive matches of `needle` with `context` characters around
/// each, at most `max_hits`.
pub fn find(text: &str, needle: &str, context: usize, max_hits: usize) -> Vec<Snippet> {
    let needle = needle.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }
    let chars: Vec<char> = text.chars().collect();
    let lowered: Vec<char> = chars
        .iter()
        .map(|c| c.to_lowercase().next().unwrap_or(*c))
        .collect();
    let pattern: Vec<char> = needle.chars().collect();
    let mut hits = Vec::new();
    let mut index = 0;
    while index + pattern.len() <= lowered.len() && hits.len() < max_hits {
        if lowered[index..index + pattern.len()] == pattern[..] {
            let start = index.saturating_sub(context);
            let end = (index + pattern.len() + context).min(chars.len());
            hits.push(Snippet {
                offset: index,
                text: chars[start..end].iter().collect(),
            });
            index += pattern.len().max(1);
        } else {
            index += 1;
        }
    }
    hits
}

/// Truncate to `max_chars`, marking the cut.
pub fn truncate(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max_chars).collect();
    cut.push_str("\n…[truncated]");
    cut
}

/// Documents fetched during one task, keyed by a source identifier, so that
/// paging through a document does not refetch it.
#[derive(Default)]
pub struct PageCache {
    pages: Mutex<HashMap<String, Arc<CachedPage>>>,
}

#[derive(Debug)]
pub struct CachedPage {
    pub source: String,
    pub title: Option<String>,
    pub content_type: String,
    pub text: String,
}

impl PageCache {
    const MAX_PAGES: usize = 64;

    pub fn get(&self, key: &str) -> Option<Arc<CachedPage>> {
        self.pages.lock().ok()?.get(key).cloned()
    }

    pub fn insert(&self, key: String, page: CachedPage) -> Arc<CachedPage> {
        let page = Arc::new(page);
        if let Ok(mut pages) = self.pages.lock() {
            if pages.len() >= Self::MAX_PAGES {
                pages.clear();
            }
            pages.insert(key, page.clone());
        }
        page
    }
}

/// The page view returned by reading tools: either a window or search hits.
#[derive(Clone, Debug, Serialize)]
pub struct PageView {
    pub source: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    pub content_type: String,
    #[serde(flatten)]
    pub window: TextWindow,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<Vec<Snippet>>,
}

impl PageView {
    pub fn of(page: &CachedPage, offset: usize, max_chars: usize, find_text: Option<&str>) -> Self {
        let (window, matches) = match find_text.map(str::trim).filter(|needle| !needle.is_empty()) {
            Some(needle) => {
                let hits = find(&page.text, needle, 300, 12);
                // Return the snippets and a short head of the page for orientation.
                (window(&page.text, offset, max_chars.min(1_500)), Some(hits))
            }
            None => (window(&page.text, offset, max_chars), None),
        };
        Self {
            source: page.source.clone(),
            title: page.title.clone(),
            content_type: page.content_type.clone(),
            window,
            matches,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn windows_page_through_text_without_splitting_characters() {
        let text = "héllo wörld ✓ done";
        let first = window(text, 0, 7);
        assert_eq!(first.text, "héllo w");
        assert_eq!(first.next_offset, Some(7));
        let second = window(text, 7, 100);
        assert_eq!(second.text, "örld ✓ done");
        assert_eq!(second.next_offset, None);
        assert_eq!(window(text, 1_000, 5).text, "");
    }

    #[test]
    fn find_is_case_insensitive_and_bounded() {
        let text = "Alpha beta ALPHA gamma alpha";
        let hits = find(text, "alpha", 2, 2);
        assert_eq!(hits.len(), 2);
        assert_eq!(hits[0].offset, 0);
        assert_eq!(hits[1].offset, 11);
        assert!(find(text, "  ", 2, 5).is_empty());
    }

    #[test]
    fn truncation_marks_the_cut() {
        assert_eq!(truncate("abc", 5), "abc");
        assert_eq!(truncate("abcdef", 3), "abc\n…[truncated]");
    }
}
