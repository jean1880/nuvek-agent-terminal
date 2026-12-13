//! Markdown → a small widget model (pure; no GTK).
//!
//! Assistant text is parsed with `pulldown-cmark` into [`Block`]s: runs of Pango markup for
//! prose (rendered as wrapping, selectable labels) and verbatim code (rendered in a monospace
//! source view). A message still streaming is parsed again only from its last settled block
//! ([`parse_from`]), and the widget layer touches only the blocks that changed.

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// Inline code background/foreground and link colour, in the active theme. Pango markup takes
/// no CSS names, so the colours are resolved when a message is parsed.
fn inline_code_colours() -> (String, String) {
    let chrome = crate::palette::current();
    (chrome.surface_strong.hex(), chrome.fg_strong.hex())
}

fn link_colour() -> String {
    crate::palette::current().info.hex()
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Block {
    /// Pango markup for one prose block.
    Text {
        markup: String,
        kind: TextKind,
    },
    /// A fenced or indented code block (verbatim text, trailing newline trimmed).
    Code {
        lang: Option<String>,
        text: String,
    },
    Rule,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TextKind {
    Paragraph,
    Heading(u8),
    Quote,
    List,
}

/// Escapes text for Pango markup.
pub fn escape(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            c => out.push(c),
        }
    }
    out
}

/// One open list level: `Some(n)` is ordered with the next number.
struct ListLevel {
    next: Option<u64>,
    item_has_text: bool,
    text_column: usize,
}

#[derive(Default)]
struct Builder {
    blocks: Vec<Block>,
    markup: String,
    kind: Option<TextKind>,
    lists: Vec<ListLevel>,
    quote_depth: usize,
    code: Option<(Option<String>, String)>,
    /// Table cells collected as plain text, rendered as an aligned monospace block.
    table: Option<Vec<Vec<String>>>,
    cell: Option<String>,
    /// How many links are open: Pango cannot nest one in another.
    link_depth: usize,
}

impl Builder {
    fn text_kind(&self) -> TextKind {
        if !self.lists.is_empty() {
            TextKind::List
        } else if self.quote_depth > 0 {
            TextKind::Quote
        } else {
            TextKind::Paragraph
        }
    }

    fn begin_text(&mut self, kind: TextKind) {
        if self.kind.is_none() {
            self.kind = Some(kind);
        }
    }

    fn flush_text(&mut self) {
        let markup = self.markup.trim_end().to_owned();
        self.markup.clear();
        if let Some(kind) = self.kind.take() {
            if !markup.trim().is_empty() {
                self.blocks.push(Block::Text { markup, kind });
            }
        }
    }

    fn push_inline(&mut self, s: &str) {
        if let Some(cell) = self.cell.as_mut() {
            cell.push_str(s);
            return;
        }
        let kind = self.text_kind();
        self.begin_text(kind);
        self.markup.push_str(s);
        if let Some(list) = self.lists.last_mut() {
            list.item_has_text |= !s.is_empty();
        }
    }

    fn push_markup(&mut self, s: &str) {
        if self.cell.is_some() {
            return; // Tables are plain text.
        }
        let kind = self.text_kind();
        self.begin_text(kind);
        self.markup.push_str(s);
        if let Some(list) = self.lists.last_mut() {
            list.item_has_text |= !s.is_empty();
        }
    }

    fn newline_in_block(&mut self) {
        if !self.markup.is_empty() && !self.markup.ends_with('\n') {
            self.markup.push('\n');
        }
    }
}

/// One short passage of markdown as a single label's Pango markup (reasoning paragraphs):
/// the same renderer as transcript messages, so `**Planning**` is bold with no markers. Every
/// piece of source text is escaped by [`parse`]; code blocks become escaped monospace, rules
/// nothing. Blocks are joined by line breaks.
pub fn passage_markup(markdown: &str) -> String {
    parse(markdown)
        .into_iter()
        .filter_map(|block| match block {
            Block::Text { markup, .. } => Some(markup),
            Block::Code { text, .. } => Some(format!("<tt>{}</tt>", escape(&text))),
            Block::Rule => None,
        })
        .collect::<Vec<_>>()
        .join("\n")
}

/// Where a parse of text that has grown may start again: the first `blocks` blocks are what the
/// first `bytes` bytes make, however the text goes on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Resume {
    pub bytes: usize,
    pub blocks: usize,
}

struct Parsed {
    blocks: Vec<Block>,
    resume: Option<Resume>,
    /// The text defines link references, which change text before them.
    defines: bool,
}

/// Parses markdown into blocks.
pub fn parse(markdown: &str) -> Vec<Block> {
    parse_resumable(markdown).blocks
}

/// Parses `text`, which goes on from the text `resume` came from, only from there: the number of
/// earlier blocks that stand, the blocks after them, and where to resume next time.
pub fn parse_from(text: &str, resume: Option<Resume>) -> (usize, Vec<Block>, Option<Resume>) {
    if let Some((from, tail)) = resume.and_then(|r| Some((r, text.get(r.bytes..)?))) {
        let parsed = parse_resumable(tail);
        if !parsed.defines {
            let next = parsed.resume.map_or(from, |r| Resume {
                bytes: from.bytes + r.bytes,
                blocks: from.blocks + r.blocks,
            });
            return (from.blocks, parsed.blocks, Some(next));
        }
    }
    let parsed = parse_resumable(text);
    (0, parsed.blocks, parsed.resume)
}

/// Whether the top-level block starting at byte `start` closes everything before it for good:
/// it begins a line after a blank one, and its own first line is all there (a line half
/// written may yet continue a list).
fn settles(text: &str, start: usize) -> bool {
    let (before, after) = text.split_at(start);
    let blank_line = before
        .strip_suffix('\n')
        .and_then(|b| b.rfind('\n').map(|at| &b[at + 1..]))
        .is_some_and(|line| line.trim().is_empty());
    blank_line && after.contains('\n')
}

fn parse_resumable(markdown: &str) -> Parsed {
    let options =
        Options::ENABLE_TABLES | Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    let mut b = Builder::default();
    let parser = Parser::new_ext(markdown, options);
    let defines = parser.reference_definitions().iter().next().is_some();
    let mut resume = None;
    let mut depth = 0usize;
    for (event, range) in parser.into_offset_iter() {
        // An HTML block's text joins the next one's, so no parse may start at one.
        let opens =
            depth == 0 && matches!(&event, Event::Start(tag) if !matches!(tag, Tag::HtmlBlock));
        match &event {
            Event::Start(_) => depth += 1,
            Event::End(_) => depth = depth.saturating_sub(1),
            _ => {}
        }
        match event {
            Event::Start(tag) => start(&mut b, tag),
            Event::End(tag) => end(&mut b, tag),
            Event::Text(text) => {
                if let Some((_, code)) = b.code.as_mut() {
                    code.push_str(&text);
                } else if let Some(cell) = b.cell.as_mut() {
                    cell.push_str(&text);
                } else {
                    b.push_inline(&escape(&text));
                }
            }
            Event::Code(code) => {
                if let Some(cell) = b.cell.as_mut() {
                    cell.push_str(&code);
                } else if b.link_depth == 0 && agent_kit::editor::code_location(&code).is_some() {
                    // A file location in code (`src/a.rs:12`) is a link that opens it in the
                    // editor (`agent_kit::editor::file_link` reads the href back); never inside
                    // another link.
                    let (bg, _) = inline_code_colours();
                    b.push_markup(&format!(
                        "<a href=\"{}\"><span font_family=\"monospace\" bgcolor=\"{bg}\" fgcolor=\"{}\">\u{2009}{}\u{2009}</span></a>",
                        escape(&code),
                        link_colour(),
                        escape(&code)
                    ));
                } else {
                    let (bg, fg) = inline_code_colours();
                    b.push_markup(&format!(
                        "<span font_family=\"monospace\" bgcolor=\"{bg}\" fgcolor=\"{fg}\">\u{2009}{}\u{2009}</span>",
                        escape(&code)
                    ));
                }
            }
            Event::SoftBreak => b.push_inline(" "),
            Event::HardBreak => b.push_inline("\n"),
            Event::Rule => {
                b.flush_text();
                b.blocks.push(Block::Rule);
            }
            Event::TaskListMarker(done) => {
                b.push_inline(if done { "☑ " } else { "☐ " });
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                if let Some((_, code)) = b.code.as_mut() {
                    code.push_str(&html);
                } else {
                    b.push_inline(&escape(&html));
                }
            }
            Event::FootnoteReference(r) => b.push_inline(&escape(&format!("[{r}]"))),
            Event::InlineMath(m) | Event::DisplayMath(m) => b.push_inline(&escape(&m)),
        }
        // The block's start has flushed what came before it.
        if opens && !defines && settles(markdown, range.start) {
            resume = Some(Resume {
                bytes: range.start,
                blocks: b.blocks.len(),
            });
        }
    }
    // Streaming text may stop mid-block: whatever is open is flushed as it stands.
    if let Some((lang, text)) = b.code.take() {
        b.blocks.push(Block::Code {
            lang,
            text: text.trim_end_matches('\n').to_owned(),
        });
    }
    b.flush_text();
    Parsed {
        blocks: b.blocks,
        resume,
        defines,
    }
}

fn start(b: &mut Builder, tag: Tag) {
    match tag {
        Tag::Paragraph => {
            if b.lists.is_empty() {
                b.flush_text();
            } else if b.lists.last().is_some_and(|list| list.item_has_text) {
                let column = b.lists.last().map_or(0, |list| list.text_column);
                b.newline_in_block();
                b.push_markup(&" ".repeat(column));
            }
        }
        Tag::Heading { level, .. } => {
            b.flush_text();
            let n = match level {
                HeadingLevel::H1 => 1,
                HeadingLevel::H2 => 2,
                HeadingLevel::H3 => 3,
                HeadingLevel::H4 => 4,
                HeadingLevel::H5 => 5,
                HeadingLevel::H6 => 6,
            };
            b.begin_text(TextKind::Heading(n));
            let size = match n {
                1 => "x-large",
                2 => "large",
                _ => "medium",
            };
            b.markup
                .push_str(&format!("<span size=\"{size}\" weight=\"bold\">"));
        }
        Tag::BlockQuote(_) => {
            b.flush_text();
            b.quote_depth += 1;
        }
        Tag::CodeBlock(kind) => {
            b.flush_text();
            let lang = match kind {
                CodeBlockKind::Fenced(info) => info
                    .split(|c: char| c.is_whitespace() || c == ',')
                    .next()
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned),
                CodeBlockKind::Indented => None,
            };
            b.code = Some((lang, String::new()));
        }
        Tag::List(first) => {
            if b.lists.is_empty() {
                b.flush_text();
            } else {
                b.newline_in_block();
            }
            b.lists.push(ListLevel {
                next: first,
                item_has_text: false,
                text_column: 0,
            });
        }
        Tag::Item => {
            b.newline_in_block();
            let depth = b.lists.len().saturating_sub(1);
            let indent = "    ".repeat(depth);
            let bullet = match b.lists.last_mut() {
                Some(ListLevel { next: Some(n), .. }) => {
                    let s = format!("{n}.");
                    *n += 1;
                    s
                }
                _ => if depth == 0 { "•" } else { "◦" }.to_owned(),
            };
            let prefix = format!("{indent}{bullet} ");
            b.push_markup(&prefix);
            if let Some(list) = b.lists.last_mut() {
                list.item_has_text = false;
                list.text_column = prefix.chars().count();
            }
        }
        Tag::Emphasis => b.push_markup("<i>"),
        Tag::Strong => b.push_markup("<b>"),
        Tag::Strikethrough => b.push_markup("<s>"),
        Tag::Link { dest_url, .. } => {
            b.link_depth += 1;
            b.push_markup(&format!(
                "<a href=\"{}\"><span fgcolor=\"{}\">",
                escape(&dest_url),
                link_colour()
            ));
        }
        Tag::Image { .. } => b.push_markup("<i>[image: "),
        Tag::Table(_) => {
            b.flush_text();
            b.table = Some(Vec::new());
        }
        Tag::TableHead | Tag::TableRow => {
            if let Some(t) = b.table.as_mut() {
                t.push(Vec::new());
            }
        }
        Tag::TableCell => b.cell = Some(String::new()),
        Tag::FootnoteDefinition(_)
        | Tag::HtmlBlock
        | Tag::DefinitionList
        | Tag::DefinitionListTitle
        | Tag::DefinitionListDefinition
        | Tag::MetadataBlock(_)
        | Tag::Superscript
        | Tag::Subscript => {}
    }
}

fn end(b: &mut Builder, tag: TagEnd) {
    match tag {
        TagEnd::Paragraph => {
            if b.lists.is_empty() {
                b.flush_text();
            }
        }
        TagEnd::Heading(_) => {
            b.markup.push_str("</span>");
            b.flush_text();
        }
        TagEnd::BlockQuote(_) => {
            b.flush_text();
            b.quote_depth = b.quote_depth.saturating_sub(1);
        }
        TagEnd::CodeBlock => {
            if let Some((lang, text)) = b.code.take() {
                b.blocks.push(Block::Code {
                    lang,
                    text: text.trim_end_matches('\n').to_owned(),
                });
            }
        }
        TagEnd::List(_) => {
            b.lists.pop();
            if let Some(parent) = b.lists.last_mut() {
                parent.item_has_text = true;
            } else {
                b.flush_text();
            }
        }
        TagEnd::Item => {}
        TagEnd::Emphasis => b.push_markup("</i>"),
        TagEnd::Strong => b.push_markup("</b>"),
        TagEnd::Strikethrough => b.push_markup("</s>"),
        TagEnd::Link => {
            b.link_depth = b.link_depth.saturating_sub(1);
            b.push_markup("</span></a>");
        }
        TagEnd::Image => b.push_markup("]</i>"),
        TagEnd::TableCell => {
            if let (Some(cell), Some(row)) =
                (b.cell.take(), b.table.as_mut().and_then(|t| t.last_mut()))
            {
                row.push(cell.trim().to_owned());
            }
        }
        TagEnd::Table => {
            if let Some(rows) = b.table.take() {
                b.blocks.push(Block::Code {
                    lang: Some("table".to_owned()),
                    text: render_table(&rows),
                });
            }
        }
        TagEnd::TableHead
        | TagEnd::TableRow
        | TagEnd::FootnoteDefinition
        | TagEnd::HtmlBlock
        | TagEnd::DefinitionList
        | TagEnd::DefinitionListTitle
        | TagEnd::DefinitionListDefinition
        | TagEnd::MetadataBlock(_)
        | TagEnd::Superscript
        | TagEnd::Subscript => {}
    }
}

/// Renders table rows as aligned plain text with a rule under the header.
fn render_table(rows: &[Vec<String>]) -> String {
    let cols = rows.iter().map(Vec::len).max().unwrap_or(0);
    let mut widths = vec![0usize; cols];
    for row in rows {
        for (i, cell) in row.iter().enumerate() {
            widths[i] = widths[i].max(cell.chars().count());
        }
    }
    let mut out = String::new();
    for (r, row) in rows.iter().enumerate() {
        let line: Vec<String> = (0..cols)
            .map(|i| {
                let cell = row.get(i).map(String::as_str).unwrap_or("");
                let pad = widths[i].saturating_sub(cell.chars().count());
                format!("{cell}{}", " ".repeat(pad))
            })
            .collect();
        out.push_str(line.join("  │  ").trim_end());
        out.push('\n');
        if r == 0 && rows.len() > 1 {
            let rule: Vec<String> = widths.iter().map(|w| "─".repeat(*w)).collect();
            out.push_str(&rule.join("──┼──"));
            out.push('\n');
        }
    }
    out.trim_end_matches('\n').to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn list_continuations_align_with_the_item_text_column() {
        assert_eq!(
            parse("- first\n\n  second"),
            [text("• first\n  second", TextKind::List)]
        );
        assert_eq!(
            parse("9. first\n\n   second\n10. next\n\n    last"),
            [text(
                "9. first\n   second\n10. next\n    last",
                TextKind::List
            )]
        );
        assert_eq!(
            parse("- outer\n  - first\n\n    second"),
            [text("• outer\n    ◦ first\n      second", TextKind::List)]
        );
    }

    #[test]
    fn a_loose_list_item_keeps_its_paragraphs_apart() {
        assert_eq!(
            parse("-\n  - child\n\n  after"),
            [text("• \n    ◦ child\n  after", TextKind::List)]
        );
        assert_eq!(
            parse("- first\n\n  second\n- next"),
            [text("• first\n  second\n• next", TextKind::List)]
        );
        assert_eq!(
            parse("- outer\n  - first\n\n    second\n  - next"),
            [text(
                "• outer\n    ◦ first\n      second\n    ◦ next",
                TextKind::List
            )]
        );
    }

    fn text(markup: &str, kind: TextKind) -> Block {
        Block::Text {
            markup: markup.to_owned(),
            kind,
        }
    }

    #[test]
    fn paragraphs_with_inline_styles_and_escaping() {
        let blocks = parse("Hello **bold** _it_ ~~gone~~ a < b & c\n\nSecond");
        assert_eq!(
            blocks,
            vec![
                text(
                    "Hello <b>bold</b> <i>it</i> <s>gone</s> a &lt; b &amp; c",
                    TextKind::Paragraph
                ),
                text("Second", TextKind::Paragraph),
            ]
        );
    }

    #[test]
    fn inline_code_is_monospace_and_escaped() {
        let blocks = parse("run `a<b>`");
        let Block::Text { markup, .. } = &blocks[0] else {
            panic!("expected text: {blocks:?}")
        };
        assert!(markup.contains("font_family=\"monospace\""));
        assert!(markup.contains("a&lt;b&gt;"));
    }

    #[test]
    fn headings_and_rules() {
        let blocks = parse("# Title\n\n---\n\n### Small");
        assert_eq!(
            blocks,
            vec![
                text(
                    "<span size=\"x-large\" weight=\"bold\">Title</span>",
                    TextKind::Heading(1)
                ),
                Block::Rule,
                text(
                    "<span size=\"medium\" weight=\"bold\">Small</span>",
                    TextKind::Heading(3)
                ),
            ]
        );
    }

    #[test]
    fn fenced_code_keeps_language_and_text_verbatim() {
        let blocks = parse("Before\n\n```rust title\nfn a() -> u8 { 1 < 2 }\n```\nAfter");
        assert_eq!(
            blocks,
            vec![
                text("Before", TextKind::Paragraph),
                Block::Code {
                    lang: Some("rust".into()),
                    text: "fn a() -> u8 { 1 < 2 }".into()
                },
                text("After", TextKind::Paragraph),
            ]
        );
    }

    #[test]
    fn unclosed_fence_while_streaming_is_still_code() {
        let blocks = parse("```py\nprint(1)\npri");
        assert_eq!(
            blocks,
            vec![Block::Code {
                lang: Some("py".into()),
                text: "print(1)\npri".into()
            }]
        );
    }

    #[test]
    fn lists_are_one_block_with_bullets_numbers_and_nesting() {
        let blocks = parse("- one\n- two\n  - deep\n\n1. first\n2. second\n- [x] done");
        assert_eq!(
            blocks,
            vec![
                text("• one\n• two\n    ◦ deep", TextKind::List),
                text("1. first\n2. second", TextKind::List),
                text("• ☑ done", TextKind::List),
            ]
        );
    }

    #[test]
    fn links_and_quotes() {
        let blocks = parse("> quoted [site](https://x.test/?a=1&b=2)");
        let Block::Text { markup, kind } = &blocks[0] else {
            panic!("expected text")
        };
        assert_eq!(*kind, TextKind::Quote);
        assert!(markup.starts_with("quoted <a href=\"https://x.test/?a=1&amp;b=2\">"));
        assert!(markup.ends_with("site</span></a>"));
    }

    #[test]
    fn path_line_links_become_editor_links_and_urls_do_not() {
        let markup = |md: &str| match parse(md).as_slice() {
            [Block::Text { markup, .. }] => markup.clone(),
            other => panic!("expected one text block: {other:?}"),
        };
        // Code naming a file and line is a link whose href reads back as that location.
        let m = markup("see `src/a.rs:12` here");
        assert!(m.contains("<a href=\"src/a.rs:12\">"), "{m}");
        assert!(m.ends_with("</span></a> here"), "{m}");
        // Code that names no file stays code; so does a URL in code.
        for code in [
            "`x = 1`",
            "`localhost:8080`",
            "`https://example.com/a.rs:1`",
        ] {
            assert!(!markup(code).contains("<a "), "{code}");
        }
        // Escaped like the rest: a hostile name cannot close the attribute.
        let m = markup("`a\"><b>x.rs:1`");
        assert!(!m.contains("\"><b>"), "{m}");
        // Never a link inside a link.
        let m = markup("[`src/a.rs:1`](https://example.com)");
        assert_eq!(m.matches("<a ").count(), 1, "{m}");
        // Links keep their href: a path one is read as a file, a web one is not.
        let m = markup("[x](src/b.rs#L9) [y](https://example.com/b.rs:9)");
        assert!(m.contains("href=\"src/b.rs#L9\""), "{m}");
        assert!(agent_kit::editor::file_link("src/b.rs#L9").is_some());
        assert!(agent_kit::editor::file_link("https://example.com/b.rs:9").is_none());
    }

    #[test]
    fn tables_render_as_aligned_monospace() {
        let blocks = parse("| a | bb |\n|---|---|\n| ccc | d |");
        assert_eq!(
            blocks,
            vec![Block::Code {
                lang: Some("table".into()),
                text: "a    │  bb\n─────┼────\nccc  │  d".into()
            }]
        );
    }

    #[test]
    fn earlier_blocks_are_stable_while_streaming() {
        let a = parse("Para one.\n\nPara tw");
        let b = parse("Para one.\n\nPara two is longer");
        assert_eq!(a[0], b[0]);
        assert_ne!(a[1], b[1]);
    }

    #[test]
    fn empty_input_has_no_blocks() {
        assert!(parse("").is_empty());
        assert!(parse("   \n\n").is_empty());
    }

    #[test]
    fn passage_markup_renders_reasoning_markdown_and_escapes_the_rest() {
        // Codex summaries arrive as markdown; the markers must not show.
        assert_eq!(
            passage_markup("**Planning** the listing"),
            "<b>Planning</b> the listing"
        );
        // Plain-text safe: markup in the source is text, not Pango.
        let hostile = passage_markup("<span foreground='red'>x</span> & **y**");
        assert!(!hostile.contains("<span"), "{hostile}");
        assert!(hostile.contains("&lt;span") && hostile.contains("&amp;"));
        assert!(hostile.contains("<b>y</b>"));
        assert_eq!(passage_markup("```\na < b\n```"), "<tt>a &lt; b</tt>");
        assert_eq!(passage_markup(""), "");
    }

    #[test]
    fn escape_covers_markup_characters() {
        assert_eq!(
            escape("<a href='x'>&\""),
            "&lt;a href=&#39;x&#39;&gt;&amp;&quot;"
        );
    }

    /// Streams `text` in the pieces ending at `cuts` and checks each step against a full parse.
    /// Returns how many of them resumed part-way.
    fn streams_as_parsed_whole(text: &str, cuts: impl Iterator<Item = usize>) -> usize {
        let (mut blocks, mut resume, mut resumed) = (Vec::new(), None, 0);
        for end in cuts {
            let so_far = &text[..end];
            let (kept, tail, next) = parse_from(so_far, resume);
            resumed += usize::from(kept > 0);
            blocks.truncate(kept);
            blocks.extend(tail);
            resume = next;
            assert_eq!(blocks, parse(so_far), "{so_far:?}");
        }
        resumed
    }

    const PIECES: &[&str] = &[
        "Some *prose* with `code` and `src/a.rs:3`.\n",
        "```rust\nfn a() {}\n\nfn b() {}\n```\n",
        "~~~\nx\n\ny\n~~~\n",
        "- one\n",
        "- two\n\n  more of two\n",
        "  ```\nin an item\n",
        "1. first\n\n2. second\n",
        "> quoted\n> ```\n> code\n",
        "> more\n",
        "| a | b |\n|---|---|\n| 1 | 2 |\n",
        "# Heading\n",
        "Title\n===\n",
        "    indented\n\n    code\n",
        "<!-- a\n\nb -->\n",
        "<div>\n",
        "<pre>\n\nraw\n",
        "</pre>\n",
        "***\n",
        "[ref] and [other][ref]\n",
        "[ref]: https://example.com\n",
        "2\n",
        ". not a list\n",
        "é ü 界\n",
        "```\n",
        "\n",
    ];

    #[test]
    fn a_streamed_reply_parses_as_the_whole_one_does() {
        let mut seed = 0x9e37_79b9_u64;
        let mut roll = move |n: usize| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            (seed % n as u64) as usize
        };
        let mut resumed = 0;
        for _ in 0..1500 {
            let mut text = String::new();
            for _ in 0..2 + roll(8) {
                text.push_str(PIECES[roll(PIECES.len())]);
                if roll(2) == 0 {
                    text.push('\n');
                }
            }
            let ends: Vec<usize> = text
                .char_indices()
                .map(|(at, c)| at + c.len_utf8())
                .collect();
            // Every character in turn, then pieces of random size.
            resumed += streams_as_parsed_whole(&text, ends.iter().copied());
            let mut at = 0;
            let mut chunks = Vec::new();
            while at < ends.len() {
                at = (at + 1 + roll(24)).min(ends.len());
                chunks.push(ends[at - 1]);
            }
            streams_as_parsed_whole(&text, chunks.into_iter());
        }
        assert!(resumed > 1000, "{resumed}");
    }

    #[test]
    fn a_growing_code_block_is_parsed_from_its_fence() {
        let text = "Intro\n\n```rust\nfn a() {}\n\nfn b() {}\n\nfn c() {}\n";
        let (_, blocks, resume) = parse_from(text, None);
        assert_eq!(
            resume,
            Some(Resume {
                bytes: 7,
                blocks: 1
            })
        );
        let grown = format!("{text}fn d() {{}}\n");
        let (kept, tail, _) = parse_from(&grown, resume);
        assert_eq!((kept, tail.len(), blocks.len()), (1, 1, 2));
    }
}
