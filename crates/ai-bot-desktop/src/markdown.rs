use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// A styled inline text run parsed from Markdown.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InlineSpan {
    pub text: String,
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
    pub strikethrough: bool,
}

/// A lightweight semantic block parsed from assistant Markdown prose.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum MarkdownBlock {
    Heading {
        level: u8,
        spans: Vec<InlineSpan>,
    },
    Paragraph(Vec<InlineSpan>),
    BulletList(Vec<Vec<InlineSpan>>),
    OrderedList {
        start: u64,
        items: Vec<Vec<InlineSpan>>,
    },
    BlockQuote(Vec<InlineSpan>),
    CodeBlock {
        language: Option<String>,
        content: String,
    },
    Rule,
}

#[derive(Default)]
struct InlineStyleState {
    bold: bool,
    italic: bool,
    strikethrough: bool,
}

enum ActiveBlock {
    Heading(u8, Vec<InlineSpan>),
    Paragraph(Vec<InlineSpan>),
    BlockQuote(Vec<InlineSpan>),
    CodeBlock(Option<String>, String),
}

enum ActiveList {
    Bullet(Vec<Vec<InlineSpan>>),
    Ordered {
        start: u64,
        items: Vec<Vec<InlineSpan>>,
    },
}

/// Parses CommonMark + strikethrough text into lightweight renderable `MarkdownBlock`s.
pub fn parse_markdown(input: &str) -> Vec<MarkdownBlock> {
    let mut opts = Options::empty();
    opts.insert(Options::ENABLE_STRIKETHROUGH);

    let parser = Parser::new_ext(input, opts);
    let mut blocks: Vec<MarkdownBlock> = Vec::new();
    let mut style = InlineStyleState::default();
    let mut active_block: Option<ActiveBlock> = None;
    let mut active_list: Option<ActiveList> = None;
    let mut active_list_item: Option<Vec<InlineSpan>> = None;

    let push_span =
        |target: &mut Vec<InlineSpan>, text: String, span_style: &InlineStyleState, code: bool| {
            if text.is_empty() {
                return;
            }
            if let Some(last) = target.last_mut()
                && last.bold == span_style.bold
                && last.italic == span_style.italic
                && last.code == code
                && last.strikethrough == span_style.strikethrough
            {
                last.text.push_str(&text);
                return;
            }
            target.push(InlineSpan {
                text,
                bold: span_style.bold,
                italic: span_style.italic,
                code,
                strikethrough: span_style.strikethrough,
            });
        };

    for event in parser {
        match event {
            Event::Start(tag) => match tag {
                Tag::Heading { level, .. } => {
                    let lvl = match level {
                        HeadingLevel::H1 => 1,
                        HeadingLevel::H2 => 2,
                        HeadingLevel::H3 => 3,
                        HeadingLevel::H4 => 4,
                        HeadingLevel::H5 => 5,
                        HeadingLevel::H6 => 6,
                    };
                    active_block = Some(ActiveBlock::Heading(lvl, Vec::new()));
                }
                Tag::Paragraph => {
                    if active_list_item.is_none() && active_block.is_none() {
                        active_block = Some(ActiveBlock::Paragraph(Vec::new()));
                    }
                }
                Tag::BlockQuote(_) => {
                    active_block = Some(ActiveBlock::BlockQuote(Vec::new()));
                }
                Tag::CodeBlock(kind) => {
                    let lang = match kind {
                        CodeBlockKind::Fenced(info) => {
                            let trimmed = info.split_whitespace().next().unwrap_or("").trim();
                            (!trimmed.is_empty()).then(|| trimmed.to_owned())
                        }
                        CodeBlockKind::Indented => None,
                    };
                    active_block = Some(ActiveBlock::CodeBlock(lang, String::new()));
                }
                Tag::List(start) => {
                    active_list = Some(match start {
                        Some(n) => ActiveList::Ordered {
                            start: n,
                            items: Vec::new(),
                        },
                        None => ActiveList::Bullet(Vec::new()),
                    });
                }
                Tag::Item => {
                    active_list_item = Some(Vec::new());
                }
                Tag::Strong => style.bold = true,
                Tag::Emphasis => style.italic = true,
                Tag::Strikethrough => style.strikethrough = true,
                _ => {}
            },
            Event::End(tag_end) => match tag_end {
                TagEnd::Heading(_) => {
                    if let Some(ActiveBlock::Heading(level, spans)) = active_block.take() {
                        blocks.push(MarkdownBlock::Heading { level, spans });
                    }
                }
                TagEnd::Paragraph => {
                    if let Some(ActiveBlock::Paragraph(spans)) = active_block.take()
                        && !spans.is_empty()
                    {
                        blocks.push(MarkdownBlock::Paragraph(spans));
                    }
                }
                TagEnd::BlockQuote(_) => {
                    if let Some(ActiveBlock::BlockQuote(spans)) = active_block.take()
                        && !spans.is_empty()
                    {
                        blocks.push(MarkdownBlock::BlockQuote(spans));
                    }
                }
                TagEnd::CodeBlock => {
                    if let Some(ActiveBlock::CodeBlock(language, content)) = active_block.take() {
                        blocks.push(MarkdownBlock::CodeBlock {
                            language,
                            content: content.trim_end_matches('\n').to_owned(),
                        });
                    }
                }
                TagEnd::Item => {
                    if let Some(item) = active_list_item.take()
                        && let Some(list) = active_list.as_mut()
                    {
                        match list {
                            ActiveList::Bullet(items) => items.push(item),
                            ActiveList::Ordered { items, .. } => items.push(item),
                        }
                    }
                }
                TagEnd::List(_) => {
                    if let Some(list) = active_list.take() {
                        match list {
                            ActiveList::Bullet(items) if !items.is_empty() => {
                                blocks.push(MarkdownBlock::BulletList(items));
                            }
                            ActiveList::Ordered { start, items } if !items.is_empty() => {
                                blocks.push(MarkdownBlock::OrderedList { start, items });
                            }
                            _ => {}
                        }
                    }
                }
                TagEnd::Strong => style.bold = false,
                TagEnd::Emphasis => style.italic = false,
                TagEnd::Strikethrough => style.strikethrough = false,
                _ => {}
            },
            Event::Text(text) => {
                if let Some(ActiveBlock::CodeBlock(_, ref mut content)) = active_block {
                    content.push_str(&text);
                } else if let Some(item) = active_list_item.as_mut() {
                    push_span(item, text.into_string(), &style, false);
                } else if let Some(
                    ActiveBlock::Heading(_, spans)
                    | ActiveBlock::Paragraph(spans)
                    | ActiveBlock::BlockQuote(spans),
                ) = active_block.as_mut()
                {
                    push_span(spans, text.into_string(), &style, false);
                } else {
                    let mut spans = Vec::new();
                    push_span(&mut spans, text.into_string(), &style, false);
                    active_block = Some(ActiveBlock::Paragraph(spans));
                }
            }
            Event::Code(code) => {
                if let Some(item) = active_list_item.as_mut() {
                    push_span(item, code.into_string(), &style, true);
                } else if let Some(
                    ActiveBlock::Heading(_, spans)
                    | ActiveBlock::Paragraph(spans)
                    | ActiveBlock::BlockQuote(spans),
                ) = active_block.as_mut()
                {
                    push_span(spans, code.into_string(), &style, true);
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                let sep = if matches!(event, Event::HardBreak) {
                    "\n"
                } else {
                    " "
                };
                if let Some(item) = active_list_item.as_mut() {
                    push_span(item, sep.to_owned(), &style, false);
                } else if let Some(
                    ActiveBlock::Heading(_, spans)
                    | ActiveBlock::Paragraph(spans)
                    | ActiveBlock::BlockQuote(spans),
                ) = active_block.as_mut()
                {
                    push_span(spans, sep.to_owned(), &style, false);
                }
            }
            Event::Rule => {
                blocks.push(MarkdownBlock::Rule);
            }
            _ => {}
        }
    }

    if let Some(remaining) = active_block.take() {
        match remaining {
            ActiveBlock::Heading(level, spans) => {
                blocks.push(MarkdownBlock::Heading { level, spans });
            }
            ActiveBlock::Paragraph(spans) if !spans.is_empty() => {
                blocks.push(MarkdownBlock::Paragraph(spans));
            }
            ActiveBlock::BlockQuote(spans) if !spans.is_empty() => {
                blocks.push(MarkdownBlock::BlockQuote(spans));
            }
            ActiveBlock::CodeBlock(language, content) => {
                blocks.push(MarkdownBlock::CodeBlock {
                    language,
                    content: content.trim_end_matches('\n').to_owned(),
                });
            }
            _ => {}
        }
    }

    blocks
}

/// Concatenates inline spans into plain text (used for accessible summaries and headless snapshots).
pub fn spans_to_plain_text(spans: &[InlineSpan]) -> String {
    let mut out = String::new();
    for span in spans {
        out.push_str(&span.text);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_emphasis_lists_and_fenced_code() {
        let md = "\
## Summary

Hello **world** with *italic* and `inline_code`.

- First item
- Second **bold** item

```rust
fn main() {
    println!(\"hi\");
}
```
";
        let blocks = parse_markdown(md);
        assert_eq!(blocks.len(), 4);

        match &blocks[0] {
            MarkdownBlock::Heading { level, spans } => {
                assert_eq!(*level, 2);
                assert_eq!(spans_to_plain_text(spans), "Summary");
            }
            other => panic!("expected heading, got {other:?}"),
        }

        match &blocks[1] {
            MarkdownBlock::Paragraph(spans) => {
                assert!(spans.iter().any(|s| s.bold && s.text == "world"));
                assert!(spans.iter().any(|s| s.italic && s.text == "italic"));
                assert!(spans.iter().any(|s| s.code && s.text == "inline_code"));
            }
            other => panic!("expected paragraph, got {other:?}"),
        }

        match &blocks[2] {
            MarkdownBlock::BulletList(items) => {
                assert_eq!(items.len(), 2);
                assert_eq!(spans_to_plain_text(&items[0]), "First item");
                assert_eq!(spans_to_plain_text(&items[1]), "Second bold item");
            }
            other => panic!("expected bullet list, got {other:?}"),
        }

        match &blocks[3] {
            MarkdownBlock::CodeBlock { language, content } => {
                assert_eq!(language.as_deref(), Some("rust"));
                assert!(content.contains("fn main()"));
            }
            other => panic!("expected code block, got {other:?}"),
        }
    }
}
