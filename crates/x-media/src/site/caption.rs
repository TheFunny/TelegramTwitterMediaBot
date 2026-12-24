//! Caption formatting, placeholder substitution and HTML-safe truncation.

/// Telegram's caption length limit (UTF-16 code units) for HTML parse mode;
/// longer captions are rejected with a 400.
pub const MAX_CAPTION_CHARS: usize = 1024;

/// Placeholders accepted by user-supplied caption formats (`/set_format`) and
/// substituted by [`caption_from_fields`]. Single source of truth shared by the
/// parser/renderer and the bot's format validator.
pub const FORMAT_PLACEHOLDERS: [&str; 6] =
    ["url", "author", "author_url", "title", "content", "tags"];

/// Borrowed view of a post's raw (unescaped) placeholder values, used to render
/// a user-supplied caption format or build a debug report. HTML escaping is
/// applied once at render time inside [`caption_from_fields`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct CaptionFields<'a> {
    pub author: &'a str,
    pub author_url: &'a str,
    pub title: &'a str,
    pub content: &'a str,
    pub tags: &'a str,
}

/// The built-in caption for a post that has no user-supplied format: the
/// canonical URL, the author as a link, then the post's text after a colon.
/// The two URLs are escaped for an HTML attribute and the text as HTML text,
/// so site-supplied content cannot inject markup. Shared by the adapters whose
/// captions have exactly this shape (bilibili, misskey).
pub fn caption(url: &str, author_url: &str, author: &str, text: &str) -> String {
    let url = html_escape::encode_double_quoted_attribute(url);
    let author_url = html_escape::encode_double_quoted_attribute(author_url);
    let author = html_escape::encode_text(author);
    if text.is_empty() {
        return format!("{url}\n<a href=\"{author_url}\">{author}</a>");
    }
    format!(
        "{url}\n<a href=\"{author_url}\">{author}</a>: {}",
        html_escape::encode_text(text)
    )
}

/// The post's text as one string: title and content joined by a line break,
/// each only when it is non-empty. This is what the sites' built-in captions
/// show after the author line, and what the bot quotes when it is long.
pub fn compose_text(title: &str, content: &str) -> String {
    match (title.is_empty(), content.is_empty()) {
        (false, false) => format!("{title}\n{content}"),
        (false, true) => title.to_string(),
        (true, false) => content.to_string(),
        (true, true) => String::new(),
    }
}

fn is_hashtag_separator(c: char) -> bool {
    c.is_whitespace() || matches!(c, '-' | '–' | '—' | '‐' | '‑' | '−' | '－')
}

/// Normalizes a raw tag into a Telegram-safe `#tag` body by replacing
/// whitespace and hyphens with `_`, collapsing consecutive underscores, and
/// trimming leading `#` and leading/trailing `_`. Other punctuation (such as
/// `/`, `:`, `()`) is preserved as-is.
pub fn sanitize_hashtag(raw: &str) -> Option<String> {
    let trimmed = raw.trim().trim_start_matches('#');
    let mut out = String::with_capacity(trimmed.len());
    let mut prev_underscore = false;
    for ch in trimmed.chars() {
        if is_hashtag_separator(ch) || ch == '_' {
            if !out.is_empty() && !prev_underscore {
                out.push('_');
                prev_underscore = true;
            }
        } else {
            out.push(ch);
            prev_underscore = false;
        }
    }
    while out.ends_with('_') {
        out.pop();
    }
    (!out.is_empty()).then_some(out)
}

/// Formats an iterator of raw tags into space-separated `#tag` tokens using
/// [`sanitize_hashtag`], deduplicating case-insensitively while preserving
/// order and optionally capping the total count.
pub fn format_hashtags<S: AsRef<str>>(
    tags: impl IntoIterator<Item = S>,
    limit: Option<usize>,
) -> String {
    let cap = limit.unwrap_or(usize::MAX);
    if cap == 0 {
        return String::new();
    }
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for raw in tags {
        let Some(cleaned) = sanitize_hashtag(raw.as_ref()) else {
            continue;
        };
        if seen.insert(cleaned.to_lowercase()) {
            out.push(format!("#{cleaned}"));
            if out.len() >= cap {
                break;
            }
        }
    }
    out.join(" ")
}

/// Parses the tag name and kind of an HTML tag slice (`<...>`), returning
/// `(lowercased_name, is_closing, is_self_closing)`. Returns `None` if `raw`
/// does not have a valid ASCII tag name.
fn parse_html_tag(raw: &str) -> Option<(String, bool, bool)> {
    let inner = raw.strip_prefix('<')?.strip_suffix('>')?.trim();
    let (is_close, rest) = match inner.strip_prefix('/') {
        Some(rest) => (true, rest.trim_start()),
        None => (false, inner),
    };
    let name_end = rest
        .find(|c: char| !c.is_ascii_alphanumeric())
        .unwrap_or(rest.len());
    let name = &rest[..name_end];
    if name.is_empty() {
        return None;
    }
    let name = name.to_ascii_lowercase();
    let self_closing = !is_close && (inner.ends_with('/') || name == "br");
    Some((name, is_close, self_closing))
}

/// Scans an atomic HTML character entity (`&...;`) starting at `html` (`&`).
/// Returns the byte length of the entity if valid.
fn scan_html_entity(html: &str) -> Option<usize> {
    let after = html.strip_prefix('&')?;
    for (idx, ch) in after.char_indices() {
        if idx > 12 {
            return None;
        }
        if ch == ';' {
            return (idx > 0).then_some(1 + idx + 1);
        }
        if !ch.is_ascii_alphanumeric() && ch != '#' {
            return None;
        }
    }
    None
}

/// Truncates HTML to at most `max_utf16` UTF-16 code units, appending `'…'` when
/// cut. Keeps `<...>` tags and `&...;` entities atomic and closes any open
/// tags in reverse order so Telegram never rejects malformed HTML.
pub fn truncate_html(html: &str, max_utf16: usize) -> String {
    if max_utf16 == 0 {
        return String::new();
    }
    if html.encode_utf16().count() <= max_utf16 {
        return html.to_string();
    }
    let budget = max_utf16 - 1;
    let mut out = String::with_capacity(html.len().min(max_utf16 * 3));
    let mut open_tags: Vec<String> = Vec::new();
    let mut closing_utf16: usize = 0;
    let mut used_utf16: usize = 0;
    let mut pos: usize = 0;
    let bytes = html.as_bytes();

    while pos < html.len() {
        if bytes[pos] == b'<'
            && bytes
                .get(pos + 1)
                .is_some_and(|b| *b == b'/' || b.is_ascii_alphabetic())
            && let Some(rel_gt) = html[pos + 1..].find('>')
        {
            let end = pos + 1 + rel_gt + 1;
            let raw_tag = &html[pos..end];
            if let Some((name, is_close, self_closing)) = parse_html_tag(raw_tag) {
                let tok_utf16 = raw_tag.encode_utf16().count();
                if is_close {
                    if let Some(match_idx) = open_tags.iter().rposition(|t| t == &name) {
                        let popped_cost: usize =
                            open_tags[match_idx..].iter().map(|t| t.len() + 3).sum();
                        let new_closing = closing_utf16 - popped_cost;
                        if used_utf16 + tok_utf16 + new_closing <= budget {
                            out.push_str(raw_tag);
                            used_utf16 += tok_utf16;
                            closing_utf16 = new_closing;
                            open_tags.truncate(match_idx);
                            pos = end;
                            continue;
                        }
                        break;
                    }
                    if used_utf16 + tok_utf16 + closing_utf16 <= budget {
                        out.push_str(raw_tag);
                        used_utf16 += tok_utf16;
                        pos = end;
                        continue;
                    }
                    break;
                } else if self_closing {
                    if used_utf16 + tok_utf16 + closing_utf16 <= budget {
                        out.push_str(raw_tag);
                        used_utf16 += tok_utf16;
                        pos = end;
                        continue;
                    }
                    break;
                } else {
                    let close_cost = name.len() + 3;
                    if used_utf16 + tok_utf16 + closing_utf16 + close_cost <= budget {
                        out.push_str(raw_tag);
                        used_utf16 += tok_utf16;
                        closing_utf16 += close_cost;
                        open_tags.push(name);
                        pos = end;
                        continue;
                    }
                    break;
                }
            }
        }

        if bytes[pos] == b'&'
            && let Some(ent_len) = scan_html_entity(&html[pos..])
        {
            let tok = &html[pos..pos + ent_len];
            let tok_utf16 = tok.encode_utf16().count();
            if used_utf16 + tok_utf16 + closing_utf16 <= budget {
                out.push_str(tok);
                used_utf16 += tok_utf16;
                pos += ent_len;
                continue;
            }
            break;
        }

        let ch = html[pos..].chars().next().expect("non-empty tail");
        let ch_utf16 = ch.len_utf16();
        if used_utf16 + ch_utf16 + closing_utf16 <= budget {
            out.push(ch);
            used_utf16 += ch_utf16;
            pos += ch.len_utf8();
        } else {
            break;
        }
    }

    if pos < html.len() {
        out.push('…');
        for tag in open_tags.into_iter().rev() {
            out.push_str("</");
            out.push_str(&tag);
            out.push('>');
        }
    }
    out
}

/// Truncates a caption to at most [`MAX_CAPTION_CHARS`] UTF-16 code units,
/// appending an ellipsis when cut without splitting HTML tags or entities.
pub fn truncate_caption(caption: &str) -> String {
    truncate_html(caption, MAX_CAPTION_CHARS)
}

/// Renders a user-supplied caption format from raw (unescaped) field values
/// with HTML escaping applied once in a single pass. An empty format returns
/// `built_in` truncated. The result is truncated to [`MAX_CAPTION_CHARS`]
/// (Telegram's caption limit for HTML parse mode).
pub fn caption_from_fields(
    format: &str,
    built_in: &str,
    url: &str,
    fields: CaptionFields<'_>,
) -> String {
    if format.is_empty() {
        return truncate_caption(built_in);
    }
    let escaped = html_escape::encode_text(format);
    let url = html_escape::encode_text(url);
    let author = html_escape::encode_text(fields.author);
    let author_url = html_escape::encode_text(fields.author_url);
    let title = html_escape::encode_text(fields.title);
    let content = html_escape::encode_text(fields.content);
    let tags = html_escape::encode_text(fields.tags);
    let mut rendered = String::with_capacity(escaped.len());
    let mut rest = escaped.as_ref();
    while let Some(open) = rest.find('{') {
        rendered.push_str(&rest[..open]);
        let after = &rest[open + 1..];
        let Some(close) = after.find('}') else {
            rendered.push('{');
            rest = after;
            continue;
        };
        let token = &after[..close];
        let replacement = match token {
            "url" => Some(url.as_ref()),
            "author" => Some(author.as_ref()),
            "author_url" => Some(author_url.as_ref()),
            "title" => Some(title.as_ref()),
            "content" => Some(content.as_ref()),
            "tags" => Some(tags.as_ref()),
            _ => None,
        };
        match replacement {
            Some(value) => rendered.push_str(value),
            None => {
                rendered.push('{');
                rendered.push_str(token);
                rendered.push('}');
            }
        }
        rest = &after[close + 1..];
    }
    rendered.push_str(rest);
    truncate_caption(&rendered)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caption_from_fields_substitutes_and_escapes() {
        // Both the format string and raw field values are HTML-escaped once
        // inside `caption_from_fields`.
        let out = caption_from_fields(
            "<b>see</b> {author} at {url} — {title}: {content} {tags}",
            "",
            "https://x.com/u/status/1",
            CaptionFields {
                author: "A & B",
                author_url: "https://x.com/u",
                title: "hello <world>",
                content: "the & body",
                tags: "#a & #b",
            },
        );
        assert_eq!(
            out,
            "&lt;b&gt;see&lt;/b&gt; A &amp; B at https://x.com/u/status/1 — hello &lt;world&gt;: the &amp; body #a &amp; #b"
        );
        // Empty format keeps the built-in caption untouched.
        assert_eq!(
            caption_from_fields(
                "",
                "built-in",
                "u",
                CaptionFields {
                    author: "a",
                    author_url: "au",
                    title: "t",
                    content: "c",
                    tags: "g",
                },
            ),
            "built-in"
        );
    }

    #[test]
    fn compose_text_joins_title_and_content() {
        assert_eq!(compose_text("标题", "正文"), "标题\n正文");
        assert_eq!(compose_text("标题", ""), "标题");
        assert_eq!(compose_text("", "正文"), "正文");
        assert_eq!(compose_text("", ""), "");
    }

    #[test]
    fn truncate_caption_keeps_short_text() {
        assert_eq!(truncate_caption("short"), "short");
        // Exactly at the limit: untouched.
        let exact = "x".repeat(MAX_CAPTION_CHARS);
        assert_eq!(truncate_caption(&exact), exact);
    }

    #[test]
    fn truncate_caption_cuts_long_text_with_ellipsis() {
        let long = "x".repeat(MAX_CAPTION_CHARS + 100);
        let out = truncate_caption(&long);
        assert!(
            out.chars().count() <= MAX_CAPTION_CHARS,
            "len {}",
            out.chars().count()
        );
        assert!(out.ends_with('…'));
    }

    #[test]
    fn truncate_caption_does_not_split_an_html_entity() {
        for (long, expected) in [
            (
                "a".repeat(MAX_CAPTION_CHARS - 4) + "&amp;bbbb",
                "a".repeat(MAX_CAPTION_CHARS - 4) + "…",
            ),
            (
                "a".repeat(MAX_CAPTION_CHARS - 6) + "&amp;bbbb",
                "a".repeat(MAX_CAPTION_CHARS - 6) + "&amp;…",
            ),
        ] {
            let out = truncate_caption(&long);
            assert_eq!(out, expected);
            assert!(out.chars().count() <= MAX_CAPTION_CHARS, "{out:?}");
        }
    }

    #[test]
    fn truncate_caption_counts_utf16_and_preserves_html_tags() {
        // 1. CJK: 1030 chars must keep 1023 + '…' (1024 chars), not ~341.
        let cjk = "界".repeat(MAX_CAPTION_CHARS + 10);
        let out = truncate_caption(&cjk);
        assert_eq!(out.chars().count(), MAX_CAPTION_CHARS);
        assert_eq!(out, format!("{}…", "界".repeat(MAX_CAPTION_CHARS - 1)));

        // 2. Surrogate-pair emojis: 600 emojis = 1200 UTF-16 code units -> must
        //    truncate to <= 1024 UTF-16 units (511 emojis + '…').
        let emojis = "🩷".repeat(600);
        let out = truncate_caption(&emojis);
        assert!(
            out.encode_utf16().count() <= MAX_CAPTION_CHARS,
            "utf16 len: {}",
            out.encode_utf16().count()
        );
        assert_eq!(out, format!("{}…", "🩷".repeat(511)));

        // 3. Cut inside an open HTML tag closes the tag cleanly instead of
        //    slicing `<a href="...">` or leaving it unclosed.
        let link_prefix = format!("<a href=\"{}\">", "x".repeat(MAX_CAPTION_CHARS - 30));
        let linked = format!("{link_prefix}{}</a>", "y".repeat(40));
        let out = truncate_caption(&linked);
        assert!(out.starts_with(&link_prefix), "{out}");
        assert!(out.ends_with("…</a>"), "{out}");
        assert_eq!(out.matches("<a ").count(), out.matches("</a>").count());

        // 4. Cut inside `<blockquote expandable>...</blockquote>` closes it.
        let quoted = format!("<blockquote expandable>{}</blockquote>", "z".repeat(1050));
        let out = truncate_caption(&quoted);
        assert!(out.ends_with("…</blockquote>"), "{out}");
        assert_eq!(
            out.matches("<blockquote").count(),
            out.matches("</blockquote>").count()
        );
    }

    #[test]
    fn caption_from_fields_substitutes_in_single_pass() {
        let out = caption_from_fields(
            "{author}: {title} | {content} | {tags} | {unknown} | {unclosed",
            "",
            "https://x.com/u/status/1",
            CaptionFields {
                author: "literal {title}",
                author_url: "https://x.com/u",
                title: "literal {content}",
                content: "body",
                tags: "#tag",
            },
        );
        assert_eq!(
            out,
            "literal {title}: literal {content} | body | #tag | {unknown} | {unclosed"
        );
    }

    #[test]
    fn truncate_html_handles_zero_nested_self_closing_and_bare_symbols() {
        assert_eq!(truncate_html("<b>hello</b>", 0), "");
        assert_eq!(truncate_html("a", 1), "a");
        assert_eq!(truncate_html("ab", 1), "…");
        assert_eq!(truncate_html("<b>hello</b>", 1), "…");

        // Nested open tags close in strict reverse order.
        let nested = "<b><a href=\"https://x.com\">0123456789abcdef</a></b>";
        let cut = truncate_html(nested, 40);
        assert!(cut.ends_with("…</a></b>"), "{cut}");
        assert!(cut.encode_utf16().count() <= 40, "{cut}");

        // Self-closing `<br/>` and `<br>` are never pushed onto the open-tag stack.
        let with_br = "ab<br/>cd<br>efghij";
        let cut = truncate_html(with_br, 15);
        assert!(cut.contains("<br/>"), "{cut}");
        assert!(!cut.contains("</br>"), "{cut}");
        assert!(cut.ends_with('…'), "{cut}");

        // Bare `<`, bare `&`, and overlong pseudo-entities degrade to normal characters.
        assert_eq!(truncate_html("1 < 2 & 3 > 0", 8), "1 < 2 &…");
        let overlong_entity = "&verylongnotanentity;xyz";
        let cut = truncate_html(overlong_entity, 10);
        assert_eq!(cut, "&verylong…");
    }

    #[test]
    fn sanitize_and_format_hashtags_replaces_spaces_and_hyphens_and_dedupes() {
        assert_eq!(
            sanitize_hashtag("Blue Archive").as_deref(),
            Some("Blue_Archive")
        );
        assert_eq!(sanitize_hashtag("R-18").as_deref(), Some("R_18"));
        assert_eq!(
            sanitize_hashtag("  ##Foo - Bar\u{3000}Baz—Qux__ ").as_deref(),
            Some("Foo_Bar_Baz_Qux")
        );
        // Non-hyphen punctuation stays untouched.
        assert_eq!(
            sanitize_hashtag("Fate/Grand Order").as_deref(),
            Some("Fate/Grand_Order")
        );
        assert_eq!(
            sanitize_hashtag("hoshino_(blue_archive)").as_deref(),
            Some("hoshino_(blue_archive)")
        );
        for empty in ["", "   ", "###", "---", " _ - _ "] {
            assert_eq!(sanitize_hashtag(empty), None, "{empty:?}");
        }

        assert_eq!(
            format_hashtags(
                [
                    "AI",
                    "Blue Archive",
                    "blue_archive",
                    "R-18",
                    "ai",
                    "---",
                    "solo"
                ],
                None
            ),
            "#AI #Blue_Archive #R_18 #solo"
        );
        assert_eq!(format_hashtags(["a", "b", "c"], Some(2)), "#a #b");
        assert_eq!(format_hashtags(["a", "b"], Some(0)), "");
    }
}
