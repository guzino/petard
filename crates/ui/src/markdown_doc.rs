// Copyright 2026 Guzino (https://github.com/guzino)
// SPDX-License-Identifier: Apache-2.0

//! Document Markdown for reading views (the Facts preview): CommonMark plus the GitHub
//! extensions (tables, task lists, strikethrough, footnotes), YAML front matter skipped.
//!
//! Parsing is `pulldown-cmark`; layout and colors are Petard's own (chat palette, syntax
//! colors from `chat::markdown`). Text stays selectable; links report clicks to the caller,
//! which decides whether a link opens a browser or another Facts item.

use crate::chat::palette;
use crate::chat::stream::markdown::{highlight_code_line, role_color, SyntaxLang};
use crate::theme::Tokens;
use eframe::egui::{
    self,
    text::{LayoutJob, TextFormat},
    CornerRadius, CursorIcon, FontId, Frame, Margin, Pos2, Rect, Sense, Shape, Stroke, Ui, Vec2,
};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use std::hash::{Hash, Hasher};
use std::sync::Arc;

const BODY_SIZE: f32 = 13.0;
const LINE_HEIGHT: f32 = 19.5;
const LIST_INDENT: f32 = 20.0;

/// Inline style flags for one run of text.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Style {
    pub bold: bool,
    pub italic: bool,
    pub strike: bool,
    pub code: bool,
    pub link: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Span {
    Text(String, Style),
    Break,
    Image { alt: String, url: String },
}

#[derive(Debug, Clone, PartialEq)]
pub struct Item {
    /// `Some(done)` for a task-list item.
    pub task: Option<bool>,
    pub blocks: Vec<Block>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum Block {
    Heading(u8, Vec<Span>),
    Paragraph(Vec<Span>),
    Quote(Vec<Block>),
    List {
        start: Option<u64>,
        items: Vec<Item>,
    },
    Code {
        lang: Option<String>,
        text: String,
    },
    Table {
        aligns: Vec<Alignment>,
        head: Vec<Vec<Span>>,
        rows: Vec<Vec<Vec<Span>>>,
    },
    Rule,
    Html(String),
    Footnote {
        label: String,
        blocks: Vec<Block>,
    },
}

/// What the reader did this frame.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocOutput {
    /// Destination of a clicked link or image (`https://...`, `docs/x.md`, `#anchor`).
    pub clicked_link: Option<String>,
}

// ── Parsing ────────────────────────────────────────────────────────────────────────────

enum Container {
    Root(Vec<Block>),
    Quote(Vec<Block>),
    List {
        start: Option<u64>,
        items: Vec<Item>,
    },
    Item(Item),
    Footnote(String, Vec<Block>),
}

#[derive(Default)]
struct TableBuild {
    aligns: Vec<Alignment>,
    head: Vec<Vec<Span>>,
    rows: Vec<Vec<Vec<Span>>>,
    row: Vec<Vec<Span>>,
    in_head: bool,
}

enum InlineKind {
    Paragraph,
    Heading(u8),
    Cell,
}

struct Builder {
    stack: Vec<Container>,
    inline: Option<(InlineKind, Vec<Span>)>,
    bold: u32,
    italic: u32,
    strike: u32,
    links: Vec<String>,
    image: Option<(String, String)>,
    code: Option<(Option<String>, String)>,
    html: Option<String>,
    table: Option<TableBuild>,
    in_metadata: bool,
}

impl Builder {
    fn style(&self) -> Style {
        Style {
            bold: self.bold > 0,
            italic: self.italic > 0,
            strike: self.strike > 0,
            code: false,
            link: self.links.last().cloned(),
        }
    }

    fn push_block(&mut self, b: Block) {
        match self.stack.last_mut() {
            Some(Container::Root(v)) | Some(Container::Quote(v)) => v.push(b),
            Some(Container::Footnote(_, v)) => v.push(b),
            Some(Container::Item(i)) => i.blocks.push(b),
            Some(Container::List { .. }) | None => {}
        }
    }

    /// Closes the current inline run into its block (implicit paragraphs in tight lists).
    fn flush_inline(&mut self) {
        if let Some((kind, spans)) = self.inline.take() {
            match kind {
                InlineKind::Paragraph if !spans.is_empty() => {
                    self.push_block(Block::Paragraph(spans))
                }
                InlineKind::Paragraph => {}
                InlineKind::Heading(level) => self.push_block(Block::Heading(level, spans)),
                InlineKind::Cell => {
                    if let Some(tb) = self.table.as_mut() {
                        tb.row.push(spans);
                    }
                }
            }
        }
    }

    fn push_span(&mut self, span: Span) {
        let spans = &mut self
            .inline
            .get_or_insert_with(|| (InlineKind::Paragraph, Vec::new()))
            .1;
        if let (Span::Text(text, style), Some(Span::Text(prev, prev_style))) =
            (&span, spans.last_mut())
        {
            if style == prev_style {
                prev.push_str(text);
                return;
            }
        }
        spans.push(span);
    }

    fn text(&mut self, text: &str) {
        if self.in_metadata {
            return;
        }
        if let Some((_, code)) = self.code.as_mut() {
            code.push_str(text);
            return;
        }
        if let Some(html) = self.html.as_mut() {
            html.push_str(text);
            return;
        }
        if let Some((_, alt)) = self.image.as_mut() {
            alt.push_str(text);
            return;
        }
        let style = self.style();
        self.push_span(Span::Text(text.to_string(), style));
    }

    fn start(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Paragraph => {
                self.flush_inline();
                self.inline = Some((InlineKind::Paragraph, Vec::new()));
            }
            Tag::Heading { level, .. } => {
                self.flush_inline();
                self.inline = Some((InlineKind::Heading(level as u8), Vec::new()));
            }
            Tag::BlockQuote(_) => {
                self.flush_inline();
                self.stack.push(Container::Quote(Vec::new()));
            }
            Tag::CodeBlock(kind) => {
                self.flush_inline();
                let lang = match kind {
                    CodeBlockKind::Fenced(l) => {
                        let l = l.split_whitespace().next().unwrap_or("").to_string();
                        (!l.is_empty()).then_some(l)
                    }
                    CodeBlockKind::Indented => None,
                };
                self.code = Some((lang, String::new()));
            }
            Tag::HtmlBlock => {
                self.flush_inline();
                self.html = Some(String::new());
            }
            Tag::List(start) => {
                self.flush_inline();
                self.stack.push(Container::List {
                    start,
                    items: Vec::new(),
                });
            }
            Tag::Item => {
                self.flush_inline();
                self.stack.push(Container::Item(Item {
                    task: None,
                    blocks: Vec::new(),
                }));
            }
            Tag::FootnoteDefinition(label) => {
                self.flush_inline();
                self.stack
                    .push(Container::Footnote(label.to_string(), Vec::new()));
            }
            Tag::Table(aligns) => {
                self.flush_inline();
                self.table = Some(TableBuild {
                    aligns,
                    ..Default::default()
                });
            }
            Tag::TableHead => {
                if let Some(tb) = self.table.as_mut() {
                    tb.in_head = true;
                    tb.row.clear();
                }
            }
            Tag::TableRow => {
                if let Some(tb) = self.table.as_mut() {
                    tb.row.clear();
                }
            }
            Tag::TableCell => self.inline = Some((InlineKind::Cell, Vec::new())),
            Tag::Emphasis => self.italic += 1,
            Tag::Strong => self.bold += 1,
            Tag::Strikethrough => self.strike += 1,
            Tag::Link { dest_url, .. } => self.links.push(dest_url.to_string()),
            Tag::Image { dest_url, .. } => self.image = Some((dest_url.to_string(), String::new())),
            Tag::MetadataBlock(_) => self.in_metadata = true,
            _ => {}
        }
    }

    fn end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph | TagEnd::Heading(_) => self.flush_inline(),
            TagEnd::BlockQuote(_) => {
                self.flush_inline();
                if let Some(Container::Quote(blocks)) = self.stack.pop() {
                    self.push_block(Block::Quote(blocks));
                }
            }
            TagEnd::CodeBlock => {
                if let Some((lang, mut text)) = self.code.take() {
                    if text.ends_with('\n') {
                        text.pop();
                    }
                    self.push_block(Block::Code { lang, text });
                }
            }
            TagEnd::HtmlBlock => {
                if let Some(html) = self.html.take() {
                    let visible = strip_html_comments(&html);
                    if !visible.trim().is_empty() {
                        self.push_block(Block::Html(visible.trim().to_string()));
                    }
                }
            }
            TagEnd::List(_) => {
                self.flush_inline();
                if let Some(Container::List { start, items }) = self.stack.pop() {
                    self.push_block(Block::List { start, items });
                }
            }
            TagEnd::Item => {
                self.flush_inline();
                if let Some(Container::Item(item)) = self.stack.pop() {
                    if let Some(Container::List { items, .. }) = self.stack.last_mut() {
                        items.push(item);
                    }
                }
            }
            TagEnd::FootnoteDefinition => {
                self.flush_inline();
                if let Some(Container::Footnote(label, blocks)) = self.stack.pop() {
                    self.push_block(Block::Footnote { label, blocks });
                }
            }
            TagEnd::TableCell => self.flush_inline(),
            TagEnd::TableHead => {
                if let Some(tb) = self.table.as_mut() {
                    tb.head = std::mem::take(&mut tb.row);
                    tb.in_head = false;
                }
            }
            TagEnd::TableRow => {
                if let Some(tb) = self.table.as_mut() {
                    if !tb.in_head {
                        let row = std::mem::take(&mut tb.row);
                        tb.rows.push(row);
                    }
                }
            }
            TagEnd::Table => {
                if let Some(tb) = self.table.take() {
                    self.push_block(Block::Table {
                        aligns: tb.aligns,
                        head: tb.head,
                        rows: tb.rows,
                    });
                }
            }
            TagEnd::Emphasis => self.italic = self.italic.saturating_sub(1),
            TagEnd::Strong => self.bold = self.bold.saturating_sub(1),
            TagEnd::Strikethrough => self.strike = self.strike.saturating_sub(1),
            TagEnd::Link => {
                self.links.pop();
            }
            TagEnd::Image => {
                if let Some((url, alt)) = self.image.take() {
                    self.push_span(Span::Image { alt, url });
                }
            }
            TagEnd::MetadataBlock(_) => self.in_metadata = false,
            _ => {}
        }
    }
}

fn strip_html_comments(html: &str) -> String {
    let mut out = String::new();
    let mut rest = html;
    while let Some(start) = rest.find("<!--") {
        out.push_str(&rest[..start]);
        match rest[start..].find("-->") {
            Some(end) => rest = &rest[start + end + 3..],
            None => return out,
        }
    }
    out.push_str(rest);
    out
}

/// Parses `markdown` into blocks (CommonMark + GFM tables, task lists, strikethrough,
/// footnotes; YAML front matter is dropped).
pub fn parse(markdown: &str) -> Vec<Block> {
    let opts = Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_FOOTNOTES
        | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut b = Builder {
        stack: vec![Container::Root(Vec::new())],
        inline: None,
        bold: 0,
        italic: 0,
        strike: 0,
        links: Vec::new(),
        image: None,
        code: None,
        html: None,
        table: None,
        in_metadata: false,
    };
    for ev in Parser::new_ext(markdown, opts) {
        match ev {
            Event::Start(tag) => b.start(tag),
            Event::End(tag) => b.end(tag),
            Event::Text(t) => b.text(&t),
            Event::Code(c) => {
                if b.image.is_some() {
                    b.text(&c);
                } else {
                    let mut style = b.style();
                    style.code = true;
                    b.push_span(Span::Text(c.to_string(), style));
                }
            }
            Event::Html(h) => b.text(&h),
            Event::InlineHtml(h) => {
                let tag = h.trim().to_ascii_lowercase();
                if tag.starts_with("<br") {
                    b.push_span(Span::Break);
                } else if !tag.starts_with("<!--") {
                    b.text(&h);
                }
            }
            Event::FootnoteReference(label) => {
                let mut style = b.style();
                style.link = Some(format!("#fn-{label}"));
                b.push_span(Span::Text(format!("[{label}]"), style));
            }
            Event::SoftBreak => b.text(" "),
            Event::HardBreak => b.push_span(Span::Break),
            Event::Rule => {
                b.flush_inline();
                b.push_block(Block::Rule);
            }
            Event::TaskListMarker(done) => {
                if let Some(Container::Item(item)) = b.stack.last_mut() {
                    item.task = Some(done);
                }
            }
            Event::InlineMath(m) | Event::DisplayMath(m) => b.text(&m),
        }
    }
    b.flush_inline();
    match b.stack.into_iter().next() {
        Some(Container::Root(blocks)) => blocks,
        _ => Vec::new(),
    }
}

// ── Rendering ──────────────────────────────────────────────────────────────────────────

/// Renders `markdown` into `ui`. The parse is cached per `id_salt` until the text changes.
pub fn render(ui: &mut Ui, t: &Tokens, id_salt: &str, markdown: &str) -> DocOutput {
    let blocks = cached_parse(ui.ctx(), id_salt, markdown);
    let mut out = DocOutput::default();
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 8.0;
        render_blocks(ui, t, &blocks, 0, id_salt, &mut out);
    });
    out
}

fn cached_parse(ctx: &egui::Context, id_salt: &str, markdown: &str) -> Arc<Vec<Block>> {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    markdown.hash(&mut h);
    let hash = h.finish();
    let id = egui::Id::new(("petard_markdown_doc", id_salt));
    if let Some((cached_hash, blocks)) = ctx.data(|d| d.get_temp::<(u64, Arc<Vec<Block>>)>(id)) {
        if cached_hash == hash {
            return blocks;
        }
    }
    let blocks = Arc::new(parse(markdown));
    ctx.data_mut(|d| d.insert_temp(id, (hash, Arc::clone(&blocks))));
    blocks
}

fn render_blocks(
    ui: &mut Ui,
    t: &Tokens,
    blocks: &[Block],
    depth: usize,
    salt: &str,
    out: &mut DocOutput,
) {
    for (idx, block) in blocks.iter().enumerate() {
        let salt = format!("{salt}/{depth}.{idx}");
        match block {
            Block::Heading(level, spans) => {
                if idx > 0 {
                    ui.add_space(6.0);
                }
                let size = heading_size(*level);
                let base = TextFormat {
                    font_id: FontId::proportional(size),
                    color: palette::TEXT_HEADING,
                    line_height: Some(size * 1.4),
                    ..Default::default()
                };
                inline(ui, t, spans, base, out);
            }
            Block::Paragraph(spans) => inline(ui, t, spans, body_format(), out),
            Block::Quote(children) => quote(ui, t, children, depth, &salt, out),
            Block::List { start, items } => list(ui, t, *start, items, depth, &salt, out),
            Block::Code { lang, text } => code_block(ui, t, lang.as_deref(), text, &salt),
            Block::Table { aligns, head, rows } => table(ui, t, aligns, head, rows, &salt, out),
            Block::Rule => {
                let (rect, _) =
                    ui.allocate_exact_size(Vec2::new(ui.available_width(), 9.0), Sense::hover());
                ui.painter().line_segment(
                    [
                        Pos2::new(rect.left(), rect.center().y),
                        Pos2::new(rect.right(), rect.center().y),
                    ],
                    Stroke::new(1.0_f32, palette::SURFACE_3),
                );
            }
            Block::Html(html) => {
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(html)
                            .monospace()
                            .size(11.5)
                            .color(palette::TEXT_MUTED),
                    )
                    .wrap(),
                );
            }
            Block::Footnote { label, blocks } => {
                ui.horizontal_top(|ui| {
                    ui.label(
                        egui::RichText::new(format!("[{label}]"))
                            .size(11.5)
                            .color(palette::TEXT_MUTED),
                    );
                    ui.vertical(|ui| render_blocks(ui, t, blocks, depth + 1, &salt, out));
                });
            }
        }
    }
}

fn heading_size(level: u8) -> f32 {
    match level {
        1 => 21.0,
        2 => 17.5,
        3 => 15.0,
        4 => 13.5,
        _ => 12.5,
    }
}

fn body_format() -> TextFormat {
    TextFormat {
        font_id: FontId::proportional(BODY_SIZE),
        color: palette::TEXT_PRIMARY,
        line_height: Some(LINE_HEIGHT),
        ..Default::default()
    }
}

/// Lays out `spans` as one wrapped, selectable galley; links are hit-tested by character.
fn inline(ui: &mut Ui, _t: &Tokens, spans: &[Span], base: TextFormat, out: &mut DocOutput) {
    let mut job = LayoutJob::default();
    // (char range, destination) for every link run.
    let mut links: Vec<(std::ops::Range<usize>, String)> = Vec::new();
    let mut chars = 0usize;
    for span in spans {
        let (text, fmt, link) = match span {
            Span::Text(text, style) => {
                (text.clone(), span_format(&base, style), style.link.clone())
            }
            Span::Break => ("\n".to_string(), base.clone(), None),
            Span::Image { alt, url } => {
                let label = if alt.is_empty() {
                    "[image]".to_string()
                } else {
                    format!("[image: {alt}]")
                };
                let style = Style {
                    link: Some(url.clone()),
                    ..Default::default()
                };
                (label, span_format(&base, &style), Some(url.clone()))
            }
        };
        let n = text.chars().count();
        if let Some(dest) = link {
            links.push((chars..chars + n, dest));
        }
        chars += n;
        job.append(&text, 0.0, fmt);
    }
    if job.text.is_empty() {
        return;
    }
    job.wrap.max_width = ui.available_width().max(40.0);
    let galley = ui.fonts(|f| f.layout_job(job));
    let resp = ui.add(egui::Label::new(Arc::clone(&galley)).sense(Sense::click()));
    if links.is_empty() {
        return;
    }
    let link_at = |pos: Pos2| -> Option<&String> {
        let local = pos - resp.rect.min;
        if !galley.rect.expand(2.0).contains(local.to_pos2()) {
            return None;
        }
        let idx = galley.cursor_from_pos(local).ccursor.index;
        links
            .iter()
            .find(|(r, _)| r.contains(&idx))
            .map(|(_, dest)| dest)
    };
    if let Some(dest) = resp.hover_pos().and_then(link_at) {
        ui.ctx().set_cursor_icon(CursorIcon::PointingHand);
        let tip = dest.clone();
        resp.clone().on_hover_text_at_pointer(tip);
    }
    if resp.clicked() {
        if let Some(dest) = resp.interact_pointer_pos().and_then(link_at) {
            out.clicked_link = Some(dest.clone());
        }
    }
}

fn span_format(base: &TextFormat, style: &Style) -> TextFormat {
    let mut f = base.clone();
    if style.code {
        f.font_id = FontId::monospace(base.font_id.size * 0.9);
        f.color = palette::CODE_TEXT;
        f.background = palette::SURFACE_2;
    }
    if style.bold {
        f.color = palette::TEXT_HEADING;
    }
    if style.italic {
        f.italics = true;
    }
    if style.strike {
        f.strikethrough = Stroke::new(1.0_f32, palette::TEXT_SECONDARY);
        f.color = palette::TEXT_SECONDARY;
    }
    if style.link.is_some() {
        f.color = palette::VIOLET_TEXT;
        f.underline = Stroke::new(1.0_f32, palette::VIOLET_TEXT.gamma_multiply(0.45));
    }
    f
}

fn quote(
    ui: &mut Ui,
    t: &Tokens,
    children: &[Block],
    depth: usize,
    salt: &str,
    out: &mut DocOutput,
) {
    let resp = Frame::NONE
        .inner_margin(Margin {
            left: 14,
            right: 0,
            top: 2,
            bottom: 2,
        })
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            render_blocks(ui, t, children, depth + 1, salt, out);
        });
    let r = resp.response.rect;
    ui.painter().rect_filled(
        Rect::from_min_size(r.min, Vec2::new(3.0, r.height())),
        CornerRadius::same(2),
        palette::VIOLET_TEXT.gamma_multiply(0.35),
    );
}

fn list(
    ui: &mut Ui,
    t: &Tokens,
    start: Option<u64>,
    items: &[Item],
    depth: usize,
    salt: &str,
    out: &mut DocOutput,
) {
    let marker_w = match start {
        Some(s) => {
            let last = s + items.len().saturating_sub(1) as u64;
            (last.to_string().len() as f32 * 7.5 + 10.0).max(LIST_INDENT)
        }
        None => LIST_INDENT,
    };
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 4.0;
        for (i, item) in items.iter().enumerate() {
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 0.0;
                let (slot, _) =
                    ui.allocate_exact_size(Vec2::new(marker_w, LINE_HEIGHT), Sense::hover());
                let c = Pos2::new(slot.left() + 7.0, slot.center().y);
                let p = ui.painter();
                match (item.task, start) {
                    (Some(done), _) => paint_task_box(p, c, done),
                    (None, Some(s)) => {
                        p.text(
                            Pos2::new(slot.right() - 6.0, slot.center().y),
                            egui::Align2::RIGHT_CENTER,
                            format!("{}.", s + i as u64),
                            FontId::proportional(BODY_SIZE),
                            palette::TEXT_SECONDARY,
                        );
                    }
                    (None, None) => paint_bullet(p, c, depth),
                }
                ui.vertical(|ui| {
                    ui.spacing_mut().item_spacing.y = 6.0;
                    render_blocks(ui, t, &item.blocks, depth + 1, &format!("{salt}.{i}"), out);
                });
            });
        }
    });
}

fn paint_bullet(p: &egui::Painter, c: Pos2, depth: usize) {
    let col = palette::TEXT_MUTED;
    match depth % 3 {
        0 => {
            p.circle_filled(c, 2.4, col);
        }
        1 => {
            p.circle_stroke(c, 2.4, Stroke::new(1.1_f32, col));
        }
        _ => {
            p.rect_filled(
                Rect::from_center_size(c, Vec2::splat(4.2)),
                CornerRadius::ZERO,
                col,
            );
        }
    }
}

fn paint_task_box(p: &egui::Painter, c: Pos2, done: bool) {
    let r = Rect::from_center_size(c, Vec2::splat(12.0));
    if done {
        p.rect_filled(
            r,
            CornerRadius::same(3),
            palette::VIOLET_TEXT.gamma_multiply(0.85),
        );
        p.add(Shape::line(
            vec![
                c + Vec2::new(-3.2, 0.2),
                c + Vec2::new(-0.9, 2.5),
                c + Vec2::new(3.4, -2.4),
            ],
            Stroke::new(1.6_f32, palette::INSET_BG),
        ));
    } else {
        p.rect_stroke(
            r,
            CornerRadius::same(3),
            Stroke::new(1.2_f32, palette::TEXT_MUTED),
            egui::StrokeKind::Inside,
        );
    }
}

fn code_block(ui: &mut Ui, t: &Tokens, lang: Option<&str>, text: &str, salt: &str) {
    let syntax = SyntaxLang::from_tag(lang);
    let mut job = LayoutJob::default();
    let font = FontId::monospace(11.8);
    for (i, line) in text.lines().enumerate() {
        if i > 0 {
            job.append(
                "\n",
                0.0,
                TextFormat::simple(font.clone(), palette::CODE_TEXT),
            );
        }
        for (piece, role) in highlight_code_line(syntax, line) {
            job.append(
                &piece,
                0.0,
                TextFormat {
                    font_id: font.clone(),
                    color: role_color(role, t),
                    line_height: Some(17.0),
                    ..Default::default()
                },
            );
        }
    }
    job.wrap.max_width = f32::INFINITY;
    Frame::NONE
        .fill(palette::INSET_BG)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(12, 9))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            if let Some(l) = lang.filter(|l| !l.is_empty()) {
                ui.label(
                    egui::RichText::new(l)
                        .monospace()
                        .size(10.5)
                        .color(palette::TEXT_MUTED),
                );
            }
            egui::ScrollArea::horizontal()
                .id_salt(("markdown_doc_code", salt))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    ui.add(egui::Label::new(job).extend());
                });
        });
}

fn table(
    ui: &mut Ui,
    t: &Tokens,
    aligns: &[Alignment],
    head: &[Vec<Span>],
    rows: &[Vec<Vec<Span>>],
    salt: &str,
    out: &mut DocOutput,
) {
    let cols = head.len().max(rows.iter().map(Vec::len).max().unwrap_or(0));
    if cols == 0 {
        return;
    }
    let avail = ui.available_width();
    let col_w = ((avail - 12.0 * cols as f32) / cols as f32).clamp(80.0, 360.0);
    Frame::NONE
        .fill(palette::SURFACE_1)
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::symmetric(10, 8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            egui::ScrollArea::horizontal()
                .id_salt(("markdown_doc_table", salt))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    egui::Grid::new(("markdown_doc_grid", salt))
                        .spacing(Vec2::new(12.0, 6.0))
                        .min_col_width(40.0)
                        .max_col_width(col_w)
                        .striped(false)
                        .show(ui, |ui| {
                            let cell =
                                |ui: &mut Ui, spans: &[Span], header: bool, out: &mut DocOutput| {
                                    let mut base = body_format();
                                    if header {
                                        base.color = palette::TEXT_HEADING;
                                    }
                                    ui.set_max_width(col_w);
                                    inline(ui, t, spans, base, out);
                                };
                            for c in 0..cols {
                                let _ = aligns.get(c);
                                match head.get(c) {
                                    Some(spans) => cell(ui, spans, true, out),
                                    None => {
                                        ui.label("");
                                    }
                                }
                            }
                            ui.end_row();
                            for row in rows {
                                for c in 0..cols {
                                    match row.get(c) {
                                        Some(spans) => cell(ui, spans, false, out),
                                        None => {
                                            ui.label("");
                                        }
                                    }
                                }
                                ui.end_row();
                            }
                        });
                });
        });
}

#[cfg(test)]
mod tests {
    use super::*;

    fn text_of(spans: &[Span]) -> String {
        spans
            .iter()
            .map(|s| match s {
                Span::Text(t, _) => t.clone(),
                Span::Break => "\n".into(),
                Span::Image { alt, .. } => format!("[{alt}]"),
            })
            .collect()
    }

    #[test]
    fn parses_front_matter_headings_emphasis_links_and_code() {
        let md = "---\ntitle: x\n---\n# Title\n\nSome **bold**, *it*, ~~gone~~, `code` and [a link](https://x.dev).\n\n```rust\nfn main() {}\n```\n";
        let blocks = parse(md);
        assert_eq!(blocks.len(), 3, "{blocks:#?}");
        assert!(matches!(&blocks[0], Block::Heading(1, s) if text_of(s) == "Title"));
        let Block::Paragraph(spans) = &blocks[1] else {
            panic!("paragraph: {blocks:#?}")
        };
        let find = |needle: &str| {
            spans
                .iter()
                .find_map(|s| match s {
                    Span::Text(t, st) if t == needle => Some(st.clone()),
                    _ => None,
                })
                .unwrap_or_else(|| panic!("{needle} in {spans:#?}"))
        };
        assert!(find("bold").bold);
        assert!(find("it").italic);
        assert!(find("gone").strike);
        assert!(find("code").code);
        assert_eq!(find("a link").link.as_deref(), Some("https://x.dev"));
        assert!(
            matches!(&blocks[2], Block::Code { lang: Some(l), text } if l == "rust" && text == "fn main() {}")
        );
    }

    #[test]
    fn parses_nested_and_task_lists_quotes_tables_and_footnotes() {
        let md = "- a\n  - nested\n- [x] done\n- [ ] todo\n\n3. three\n4. four\n\n> quoted\n> > deeper\n\n| A | B |\n|---|:-:|\n| 1 | 2 |\n\nNote[^n].\n\n[^n]: The note.\n\n<!-- hidden -->\n\n---\n";
        let blocks = parse(md);
        let Block::List { start: None, items } = &blocks[0] else {
            panic!("{blocks:#?}")
        };
        assert_eq!(items.len(), 3);
        assert!(matches!(&items[0].blocks[1], Block::List { items, .. } if items.len() == 1));
        assert_eq!(items[1].task, Some(true));
        assert_eq!(items[2].task, Some(false));
        assert!(matches!(&blocks[1], Block::List { start: Some(3), items } if items.len() == 2));
        assert!(
            matches!(&blocks[2], Block::Quote(inner) if matches!(inner.last(), Some(Block::Quote(_))))
        );
        assert!(
            matches!(&blocks[3], Block::Table { head, rows, aligns } if head.len() == 2 && rows.len() == 1 && aligns[1] == Alignment::Center)
        );
        assert!(blocks
            .iter()
            .any(|b| matches!(b, Block::Footnote { label, .. } if label == "n")));
        assert!(
            !blocks.iter().any(|b| matches!(b, Block::Html(_))),
            "comments hidden"
        );
        assert!(matches!(blocks.last(), Some(Block::Rule)));
    }

    #[test]
    fn renders_a_document_and_reports_link_clicks() {
        let ctx = egui::Context::default();
        let t = Tokens::default();
        let md = "# Doc\n\n[docs/other.md](docs/other.md)\n\n- item\n\n| a |\n|---|\n| b |\n";
        let run = |events: Vec<egui::Event>| {
            let mut out = DocOutput::default();
            let full = ctx.run(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, Vec2::new(600.0, 400.0))),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    egui::CentralPanel::default().show(ctx, |ui| {
                        out = render(ui, &t, "doc", md);
                    });
                },
            );
            (out, full)
        };
        let (_, full) = run(vec![]);
        let link_pos = full
            .shapes
            .iter()
            .find_map(|c| match &c.shape {
                Shape::Text(ts) if ts.galley.text() == "docs/other.md" => {
                    Some(ts.pos + ts.galley.rect.center().to_vec2())
                }
                _ => None,
            })
            .expect("link painted");
        let click = vec![
            egui::Event::PointerMoved(link_pos),
            egui::Event::PointerButton {
                pos: link_pos,
                button: egui::PointerButton::Primary,
                pressed: true,
                modifiers: egui::Modifiers::NONE,
            },
            egui::Event::PointerButton {
                pos: link_pos,
                button: egui::PointerButton::Primary,
                pressed: false,
                modifiers: egui::Modifiers::NONE,
            },
        ];
        let (out, _) = run(click);
        assert_eq!(out.clicked_link.as_deref(), Some("docs/other.md"));
    }
}
