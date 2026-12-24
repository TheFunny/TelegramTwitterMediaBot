//! Page selection syntax (`#p2`, `#p1-4`, `#p5-`, `#p-3`, `#p1,3,5-8`) and
//! per-chat maximum page cap resolution for multi-media posts.

use std::collections::HashSet;

/// Minimum and maximum allowed values for `/max_pages <n>`.
pub(crate) const MIN_MAX_PAGES: u16 = 1;
pub(crate) const MAX_MAX_PAGES: u16 = 100;

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum PageSpec {
    /// One 1-based page number (`#p2`).
    Single(usize),
    /// Inclusive 1-based range (`#p1-4`, `#p5-`, `#p-3`).
    Range(Option<usize>, Option<usize>),
}

/// Parsed `#p...` page selector attached to a post link.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PageSelection {
    specs: Vec<PageSpec>,
}

/// Result of applying an optional [`PageSelection`] and per-chat `max_pages`
/// cap to a post with `total` media items.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PagePlan {
    /// Deliver all items unchanged in original order.
    All,
    /// Deliver a non-empty subset of 0-based original indices.
    Subset {
        indices: Vec<usize>,
        total: usize,
        truncated_by_limit: bool,
    },
    /// An explicit `#p...` selection matched zero pages within `1..=total`.
    OutOfRange { total: usize },
}

fn parse_positive_page(s: &str) -> Option<usize> {
    if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<usize>().ok().filter(|&n| n >= 1)
}

impl PageSelection {
    /// Parses a `#p...` / `#P...` selector (e.g. `#p2`, `#p1-4`, `#p5-`,
    /// `#p-3`, `#p1,3,5-8`).
    pub(crate) fn parse(raw: &str) -> Option<Self> {
        let rest = raw.trim().strip_prefix('#')?.strip_prefix(['p', 'P'])?;
        if rest.is_empty() {
            return None;
        }
        let mut specs = Vec::new();
        for part in rest.split(',') {
            if part.is_empty() {
                return None;
            }
            if let Some((start_raw, end_raw)) = part.split_once('-') {
                // Reject multiple hyphens in one segment (e.g. `1-2-3`).
                if end_raw.contains('-') {
                    return None;
                }
                let start = if start_raw.is_empty() {
                    None
                } else {
                    Some(parse_positive_page(start_raw)?)
                };
                let end = if end_raw.is_empty() {
                    None
                } else {
                    Some(parse_positive_page(end_raw)?)
                };
                if start.is_none() && end.is_none() {
                    return None;
                }
                if let (Some(lo), Some(hi)) = (start, end)
                    && lo > hi
                {
                    return None;
                }
                specs.push(PageSpec::Range(start, end));
            } else {
                specs.push(PageSpec::Single(parse_positive_page(part)?));
            }
        }
        (!specs.is_empty()).then_some(Self { specs })
    }

    /// Resolves 1-based page specs against `total` pages into deduplicated
    /// 0-based indices in `[0, total)`, preserving first-appearance order.
    pub(crate) fn resolve(&self, total: usize) -> Vec<usize> {
        if total == 0 {
            return Vec::new();
        }
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for spec in &self.specs {
            match *spec {
                PageSpec::Single(page) => {
                    if page >= 1 && page <= total {
                        let idx = page - 1;
                        if seen.insert(idx) {
                            out.push(idx);
                        }
                    }
                }
                PageSpec::Range(start, end) => {
                    let lo = start.unwrap_or(1);
                    let hi = end.unwrap_or(total).min(total);
                    if lo >= 1 && lo <= hi {
                        for page in lo..=hi {
                            let idx = page - 1;
                            if seen.insert(idx) {
                                out.push(idx);
                            }
                        }
                    }
                }
            }
        }
        out
    }

    /// Canonical display form (e.g. `#p1-4`, `#p1,3,5-8`) for `/debug` and
    /// inline cache keys.
    pub(crate) fn display(&self) -> String {
        let body = self
            .specs
            .iter()
            .map(|spec| match spec {
                PageSpec::Single(n) => n.to_string(),
                PageSpec::Range(Some(a), Some(b)) => format!("{a}-{b}"),
                PageSpec::Range(Some(a), None) => format!("{a}-"),
                PageSpec::Range(None, Some(b)) => format!("-{b}"),
                PageSpec::Range(None, None) => unreachable!(),
            })
            .collect::<Vec<_>>()
            .join(",");
        format!("#p{body}")
    }
}

/// Extracts a `#p...` selector immediately following a URL on the same line
/// (skipping horizontal spaces/tabs only, never crossing newlines).
pub(crate) fn extract_following_selection(tail: &str) -> Option<PageSelection> {
    let trimmed = tail.trim_start_matches([' ', '\t']);
    if !trimmed.starts_with("#p") && !trimmed.starts_with("#P") {
        return None;
    }
    let after_prefix = &trimmed[2..];
    let body_len = after_prefix
        .bytes()
        .take_while(|b| b.is_ascii_digit() || matches!(b, b'-' | b','))
        .count();
    if body_len == 0 {
        return None;
    }
    let end = 2 + body_len;
    // Reject trailing alphanumeric letters such as `#p1abc`.
    if let Some(next_ch) = trimmed[end..].chars().next()
        && next_ch.is_alphanumeric()
    {
        return None;
    }
    PageSelection::parse(&trimmed[..end])
}

/// Splits an inline `#p...` fragment from a URL (e.g. `.../artworks/123#p1-4`)
/// if present.
pub(crate) fn strip_url_page_fragment(url: &str) -> (&str, Option<PageSelection>) {
    if let Some((base, frag)) = url.rsplit_once('#') {
        let candidate = format!("#{frag}");
        if let Some(sel) = PageSelection::parse(&candidate) {
            return (base, Some(sel));
        }
    }
    (url, None)
}

/// Splits a single command or inline query string like
/// `https://www.pixiv.net/artworks/123 #p1-4` (or `...123#p1-4`) into its URL
/// and optional [`PageSelection`].
pub(crate) fn split_url_and_selection(input: &str) -> (&str, Option<PageSelection>) {
    let trimmed = input.trim();
    if trimmed.is_empty() {
        return ("", None);
    }
    if let Some(ws_idx) = trimmed.find(char::is_whitespace) {
        let raw_url = &trimmed[..ws_idx];
        let rest = &trimmed[ws_idx..];
        let (clean_url, frag_sel) = strip_url_page_fragment(raw_url);
        if let Some(sel) = extract_following_selection(rest) {
            return (clean_url, Some(sel));
        }
        return (clean_url, frag_sel);
    }
    strip_url_page_fragment(trimmed)
}

/// Resolves which 0-based media indices to send for a post with `total` items.
/// Explicit `#p...` selections take precedence over the chat's `max_pages` cap.
pub(crate) fn resolve_page_plan(
    total: usize,
    selection: Option<&PageSelection>,
    max_pages: Option<u16>,
) -> PagePlan {
    if total == 0 {
        return PagePlan::All;
    }
    if let Some(sel) = selection {
        let indices = sel.resolve(total);
        if indices.is_empty() {
            return PagePlan::OutOfRange { total };
        }
        if indices.len() == total && indices.iter().enumerate().all(|(i, &idx)| i == idx) {
            return PagePlan::All;
        }
        return PagePlan::Subset {
            indices,
            total,
            truncated_by_limit: false,
        };
    }
    if let Some(limit) = max_pages {
        let cap = limit as usize;
        if cap > 0 && total > cap {
            return PagePlan::Subset {
                indices: (0..cap).collect(),
                total,
                truncated_by_limit: true,
            };
        }
    }
    PagePlan::All
}

/// Suggests the next `#p...` selector for the separate truncation notice
/// (e.g. `#p11-20` when 10 of 32 pages were sent, or `#p11` when 10 of 11).
pub(crate) fn next_page_hint(shown: usize, total: usize) -> String {
    let next_start = shown.saturating_add(1).min(total);
    let next_end = shown.saturating_add(shown.max(1)).min(total);
    if next_start >= next_end {
        format!("#p{next_start}")
    } else {
        format!("#p{next_start}-{next_end}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_single_range_open_and_combined_selectors() {
        assert_eq!(PageSelection::parse("#p2").unwrap().resolve(5), vec![1]);
        assert_eq!(
            PageSelection::parse("#P1-4").unwrap().resolve(10),
            vec![0, 1, 2, 3]
        );
        assert_eq!(
            PageSelection::parse("#p4-").unwrap().resolve(6),
            vec![3, 4, 5]
        );
        assert_eq!(
            PageSelection::parse("#p-3").unwrap().resolve(6),
            vec![0, 1, 2]
        );
        assert_eq!(
            PageSelection::parse("#p1,3,5-7,3").unwrap().resolve(6),
            vec![0, 2, 4, 5]
        );
        assert_eq!(
            PageSelection::parse("#p1,3,5-7").unwrap().display(),
            "#p1,3,5-7"
        );
        for bad in [
            "", "#p", "p1-4", "#p0", "#p-", "#p5-2", "#p1-2-3", "#p1,", "#p,1", "#p1a",
        ] {
            assert_eq!(PageSelection::parse(bad), None, "{bad:?}");
        }
    }

    #[test]
    fn extracts_following_and_fragment_selectors_without_crossing_newlines() {
        assert_eq!(
            extract_following_selection("  #p1-4 next text")
                .unwrap()
                .display(),
            "#p1-4"
        );
        assert_eq!(
            extract_following_selection(" #p2。").unwrap().display(),
            "#p2"
        );
        assert_eq!(extract_following_selection("\n#p1-4"), None);
        assert_eq!(extract_following_selection(" #p1abc"), None);

        let (u1, s1) = split_url_and_selection("https://www.pixiv.net/artworks/123 #p1-4");
        assert_eq!(u1, "https://www.pixiv.net/artworks/123");
        assert_eq!(s1.unwrap().display(), "#p1-4");

        let (u2, s2) = split_url_and_selection("https://www.pixiv.net/artworks/123#p2,5");
        assert_eq!(u2, "https://www.pixiv.net/artworks/123");
        assert_eq!(s2.unwrap().display(), "#p2,5");

        let (u3, s3) = split_url_and_selection("https://www.pixiv.net/artworks/123");
        assert_eq!(u3, "https://www.pixiv.net/artworks/123");
        assert_eq!(s3, None);
    }

    #[test]
    fn resolve_page_plan_prioritizes_explicit_selection_over_max_pages() {
        let sel = PageSelection::parse("#p11-15").unwrap();
        assert_eq!(
            resolve_page_plan(20, Some(&sel), Some(5)),
            PagePlan::Subset {
                indices: vec![10, 11, 12, 13, 14],
                total: 20,
                truncated_by_limit: false,
            }
        );

        let oob = PageSelection::parse("#p25-30").unwrap();
        assert_eq!(
            resolve_page_plan(20, Some(&oob), Some(5)),
            PagePlan::OutOfRange { total: 20 }
        );

        let full = PageSelection::parse("#p1-3").unwrap();
        assert_eq!(resolve_page_plan(3, Some(&full), Some(2)), PagePlan::All);

        assert_eq!(
            resolve_page_plan(32, None, Some(10)),
            PagePlan::Subset {
                indices: (0..10).collect(),
                total: 32,
                truncated_by_limit: true,
            }
        );
        assert_eq!(resolve_page_plan(8, None, Some(10)), PagePlan::All);
        assert_eq!(resolve_page_plan(32, None, None), PagePlan::All);

        assert_eq!(next_page_hint(10, 32), "#p11-20");
        assert_eq!(next_page_hint(10, 11), "#p11");
    }
}
