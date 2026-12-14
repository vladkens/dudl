// Copyright (c) vladkens | MIT License | https://github.com/vladkens/dudl
//! File viewer: the start of a file with its code colored in the terminal's own palette, or a hex
//! dump of a binary file.

use std::fs::File;
use std::io::{self, Read};
use std::ops::Range;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::crossterm::event::KeyCode;
use ratatui::layout::{Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span, StyledGrapheme};
use ratatui::widgets::{Paragraph, Scrollbar, ScrollbarOrientation, ScrollbarState};
use syntect::highlighting::{
  Color as Rgba, FontStyle, HighlightIterator, HighlightState, Highlighter, ScopeSelectors,
  Style as Scoped, StyleModifier, Theme, ThemeItem, ThemeSettings,
};
use syntect::parsing::{ParseState, ScopeStack, SyntaxSet};

use crate::tui::{BORDER, TEXT, dim, faint, fmt_size, frame, hints, left, right, text, tilde};

/// Bytes read from the start of a file: any source file whole, the start of a big log at once.
const CAP: usize = 1 << 20;
/// Bytes looked at for a NUL, as git and grep tell a binary file.
const SNIFF: usize = 8192;
/// Colors stop at a longer line, as in minified code: the parser takes it in one go, the UI waits.
const LONG: usize = 4096;
/// Bytes from the start of a text shown in color: a jump to the end of a bigger one shows plain at
/// once, not after seconds of parsing every line before it.
const DEEP: usize = 256 << 10;
const TAB: usize = 4;
/// Time a frame spends coloring lines, so a jump to the end of a big file keeps the keys live.
const BUDGET: Duration = Duration::from_millis(40);
/// The 16 colors of the terminal's palette, by their ANSI number.
const ANSI: [Color; 16] = [
  Color::Black,
  Color::Red,
  Color::Green,
  Color::Yellow,
  Color::Blue,
  Color::Magenta,
  Color::Cyan,
  Color::Gray,
  Color::DarkGray,
  Color::LightRed,
  Color::LightGreen,
  Color::LightYellow,
  Color::LightBlue,
  Color::LightMagenta,
  Color::LightCyan,
  Color::White,
];
/// Scopes and their ANSI colors, as bat's `ansi` theme; `None` is the terminal's text color.
const SCOPES: &[(&str, Option<u8>, FontStyle)] = &[
  ("comment, punctuation.definition.comment", Some(8), FontStyle::empty()),
  ("string, punctuation.definition.string", Some(2), FontStyle::empty()),
  ("constant.character.escape, string.regexp", Some(6), FontStyle::empty()),
  (
    "constant.numeric, constant.language, constant.character, support.constant",
    Some(6),
    FontStyle::empty(),
  ),
  ("keyword, storage", Some(5), FontStyle::empty()),
  ("keyword.operator, punctuation", None, FontStyle::empty()),
  ("variable.language", Some(1), FontStyle::empty()),
  (
    "entity.name.function, support.function, variable.function, support.macro",
    Some(4),
    FontStyle::empty(),
  ),
  (
    "entity.name.type, entity.name.class, entity.name.struct, entity.name.enum, \
     entity.name.trait, entity.name.union, support.type, support.class, \
     entity.other.inherited-class, storage.type.primitive",
    Some(3),
    FontStyle::empty(),
  ),
  ("meta.attribute, meta.annotation, entity.name.tag", Some(4), FontStyle::empty()),
  ("entity.other.attribute-name, meta.mapping.key string", Some(3), FontStyle::empty()),
  ("markup.heading, punctuation.definition.heading, entity.name.section", Some(4), FontStyle::BOLD),
  ("markup.bold", None, FontStyle::BOLD),
  ("markup.italic, markup.quote", None, FontStyle::ITALIC),
  ("markup.raw", Some(2), FontStyle::empty()),
  ("markup.underline.link, markup.link", Some(6), FontStyle::empty()),
  ("markup.list punctuation.definition.list_item", Some(3), FontStyle::empty()),
  ("markup.inserted", Some(2), FontStyle::empty()),
  ("markup.deleted", Some(1), FontStyle::empty()),
  ("meta.diff.range, meta.diff.header", Some(6), FontStyle::empty()),
  ("invalid", Some(1), FontStyle::empty()),
];

pub struct View {
  path: PathBuf,
  /// Bytes in the file; `body` holds at most `CAP` of them, from the start.
  len: u64,
  read: usize,
  body: Body,
  /// The first line, or hex row, on screen, from its row `sub` when it wraps.
  top: usize,
  sub: usize,
  /// Rows on screen, columns for a line and bytes in a hex row, in the last frame.
  page: usize,
  room: usize,
  per: usize,
}

enum Body {
  Text(Box<Text>),
  Hex(Vec<u8>),
}

struct Text {
  src: String,
  /// Byte ranges of the lines in `src`, each with its `\n`.
  lines: Vec<Range<usize>>,
  syntax: &'static str,
  /// Colored lines from the first on, as far as the screen needed them.
  colored: Vec<Line<'static>>,
  /// Lines that show in color: those before the first one past `DEEP` or longer than `LONG`.
  reach: usize,
  /// The parser after the last colored line.
  state: (ParseState, HighlightState),
  /// Rows each line takes at `wide` columns, as far as they were measured; 0 when not yet.
  heights: Vec<usize>,
  wide: usize,
}

impl View {
  pub fn open(path: &Path) -> io::Result<Self> {
    let odd = || io::Error::other("not a regular file");
    if !std::fs::metadata(path)?.is_file() {
      return Err(odd());
    }

    // O_NONBLOCK, so a FIFO put in its place meanwhile cannot hang the UI; it is refused below
    let file = File::options().read(true).custom_flags(libc::O_NONBLOCK).open(path)?;
    let meta = file.metadata()?;
    if !meta.is_file() {
      return Err(odd());
    }

    let mut data = Vec::with_capacity(CAP.min(meta.len() as usize));
    file.take(CAP as u64).read_to_end(&mut data)?;
    Ok(Self::new(path.into(), meta.len(), data))
  }

  fn new(path: PathBuf, len: u64, data: Vec<u8>) -> Self {
    let read = data.len();
    let body = match decode(&data) {
      Some(src) => Body::Text(Box::new(Text::new(&path, src))),
      None => Body::Hex(data),
    };

    Self { path, len, read, body, top: 0, sub: 0, page: 1, room: 80, per: 16 }
  }

  /// Lines, or hex rows, in what was read.
  fn rows(&self) -> usize {
    match &self.body {
      Body::Text(x) => x.lines.len(),
      Body::Hex(x) => x.len().div_ceil(self.per),
    }
  }

  /// Lines on screen still to color: the next frames do it.
  pub fn busy(&self) -> bool {
    match &self.body {
      Body::Text(x) => self.top < x.reach && x.colored.len() < x.reach.min(self.top + self.page),
      Body::Hex(_) => false,
    }
  }

  /// Moves through the file on a key; `true` when the key goes back to the list.
  pub fn handle_key(&mut self, code: KeyCode) -> bool {
    let page = self.page.max(1) as isize;
    match code {
      KeyCode::Esc | KeyCode::Left | KeyCode::Char('h') => return true,
      KeyCode::Up | KeyCode::Char('k') => self.scroll(-1),
      KeyCode::Down | KeyCode::Char('j') => self.scroll(1),
      KeyCode::PageUp => self.scroll(-page),
      KeyCode::PageDown => self.scroll(page),
      KeyCode::Char('g') => (self.top, self.sub) = (0, 0),
      KeyCode::Char('G') => (self.top, self.sub) = self.last(),
      _ => {}
    }

    false
  }

  /// Moves by `by` rows on screen: into a wrapped line, then on to the next.
  pub fn scroll(&mut self, by: isize) {
    let mut n = if self.rows() == 0 { 0 } else { by.unsigned_abs() };
    while n > 0 {
      if by > 0 {
        let step = n.min(self.height(self.top) - 1 - self.sub);
        (self.sub, n) = (self.sub + step, n - step);
        if n == 0 || self.top + 1 >= self.rows() {
          break;
        }

        (self.top, self.sub, n) = (self.top + 1, 0, n - 1);
      } else {
        let step = n.min(self.sub);
        (self.sub, n) = (self.sub - step, n - step);
        if n == 0 || self.top == 0 {
          break;
        }

        self.top -= 1;
        (self.sub, n) = (self.height(self.top) - 1, n - 1);
      }
    }

    self.clamp();
  }

  /// Rows line, or hex row, `i` takes on screen.
  fn height(&mut self, i: usize) -> usize {
    let room = self.room;
    match &mut self.body {
      Body::Text(x) => x.height(i, room),
      Body::Hex(_) => 1,
    }
  }

  /// Where the screen starts with the end of the file at its bottom.
  fn last(&mut self) -> (usize, usize) {
    let mut rows = 0;
    for i in (0..self.rows()).rev() {
      let n = self.height(i);
      if rows + n >= self.page {
        return (i, rows + n - self.page);
      }

      rows += n;
    }

    (0, 0)
  }

  fn clamp(&mut self) {
    if self.rows() == 0 {
      (self.top, self.sub) = (0, 0);
      return;
    }

    self.top = self.top.min(self.rows() - 1);
    self.sub = self.sub.min(self.height(self.top) - 1);
    (self.top, self.sub) = (self.top, self.sub).min(self.last());
  }

  pub fn draw(&mut self, f: &mut Frame) {
    let area = f.area();
    let width = usize::from(area.width);
    let block = frame();
    let inner = block.inner(area).inner(Margin::new(1, 0));

    // 16 bytes a hex row as `hexdump -C`, 8 when that doesn't fit
    let per = if inner.width >= 78 { 16 } else { 8 };
    if let Body::Hex(_) = self.body {
      self.top = self.top * self.per / per;
    }

    self.per = per;

    let gutter = match &self.body {
      Body::Text(x) => x.lines.len().to_string().len() + 3,
      Body::Hex(_) => 0,
    };

    self.page = usize::from(inner.height).max(1);
    self.room = usize::from(inner.width).saturating_sub(gutter);
    self.clamp();
    let (lines, end) = match &mut self.body {
      Body::Text(x) => x.screen(self.top, self.sub, self.page, self.room),
      Body::Hex(x) => {
        let end = x.len().div_ceil(per).min(self.top + self.page);
        ((self.top..end).map(|i| hex_row(x, i * per, per)).collect(), end)
      }
    };

    // as the list: the path left with what it is dim, `dudl vX` right; the version gives way first,
    // then the path keeps its end
    let size = match self.len > self.read as u64 {
      true => format!("first {} of {}", fmt_size(self.read as u64), fmt_size(self.len)),
      false => fmt_size(self.len),
    };

    let kind = match &self.body {
      Body::Text(x) => x.syntax,
      Body::Hex(_) => "binary",
    };

    let info = format!(" · {size} · {kind}");
    let version = format!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    let path = tilde(&self.path);
    let need = 8 + path.chars().count() + info.chars().count() + version.chars().count();
    let version = if need <= width { version } else { String::new() };
    let room = width.saturating_sub(8 + info.chars().count() + version.chars().count());
    let path = crate::tui::shorten(&path, room);

    let rows = self.rows();
    let at = match &self.body {
      _ if rows == 0 => "empty file".into(),
      Body::Text(_) => format!("lines {}–{end} of {rows}", self.top + 1),
      Body::Hex(x) => format!(
        "bytes {}–{} of {}",
        self.top * per,
        x.len().min(end * per),
        fmt_size(x.len() as u64)
      ),
    };

    let mut block = block
      .title(left(vec![text(path), dim(info)]))
      .title_bottom(left(vec![faint(at)]))
      .title_bottom(right(hints(&[("esc", "close")])));
    if !version.is_empty() {
      block = block.title(right(vec![text(version)]));
    }

    f.render_widget(block, area);
    f.render_widget(Paragraph::new(lines), inner);

    // over the right border: the thumb alone
    let (last, _) = self.last();
    if last > 0 && self.page >= 3 {
      let mut state = ScrollbarState::new(last + 1).position(self.top);
      let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(None)
        .thumb_symbol("┃")
        .style(BORDER)
        .thumb_style(TEXT);
      let rows = Rect { y: inner.y, height: inner.height, ..area };
      f.render_stateful_widget(bar, rows, &mut state);
    }
  }
}

impl Text {
  fn new(path: &Path, src: String) -> Self {
    let set = syntaxes();
    let name = path.file_name().and_then(|x| x.to_str()).unwrap_or_default();
    let ext = path.extension().and_then(|x| x.to_str()).unwrap_or_default();
    let syntax = set
      .find_syntax_by_extension(name)
      .or_else(|| set.find_syntax_by_extension(ext))
      .or_else(|| set.find_syntax_by_first_line(src.lines().next().unwrap_or_default()))
      .unwrap_or_else(|| set.find_syntax_plain_text());

    let mut lines = vec![];
    let mut at = 0;
    for (i, _) in src.match_indices('\n') {
      lines.push(at..i + 1);
      at = i + 1;
    }

    if at < src.len() {
      lines.push(at..src.len());
    }

    let plain = syntax.name == set.find_syntax_plain_text().name;
    let reach = match plain {
      true => 0,
      false => lines.iter().position(|x| x.end > DEEP || x.len() > LONG).unwrap_or(lines.len()),
    };

    let high = HighlightState::new(&Highlighter::new(theme()), ScopeStack::new());
    let state = (ParseState::new(syntax), high);
    let heights = vec![0; lines.len()];
    Self { src, lines, syntax: &syntax.name, colored: vec![], reach, state, heights, wide: 0 }
  }

  /// Rows from row `sub` of line `top` on, `page` of them at most, with a gutter of line numbers;
  /// lines not colored yet within the budget show plain until a later frame. Also the line after
  /// the last one on screen.
  fn screen(
    &mut self,
    top: usize,
    sub: usize,
    page: usize,
    room: usize,
  ) -> (Vec<Line<'static>>, usize) {
    if top < self.reach {
      self.color(top + page, BUDGET);
    }

    let gutter = self.lines.len().to_string().len();
    let (mut out, mut i) = (vec![], top);
    while out.len() < page && i < self.lines.len() {
      let skip = if i == top { sub } else { 0 };
      let rows = self.wrap(i, room, skip + page - out.len());
      for (k, row) in rows.into_iter().enumerate().skip(skip) {
        // the number on the first row of a line only
        let n = if k == 0 { (i + 1).to_string() } else { String::new() };
        let mut spans = vec![dim(format!("{n:>gutter$} ")), Span::styled("│ ", BORDER)];
        spans.extend(row);
        out.push(Line::from(spans));
      }

      i += 1;
    }

    (out, i)
  }

  /// Rows line `i` takes at `room` columns.
  fn height(&mut self, i: usize, room: usize) -> usize {
    if self.wide != room {
      self.heights.fill(0);
      self.wide = room;
    }

    if self.heights[i] == 0 {
      self.heights[i] = self.wrap(i, room, usize::MAX).len();
    }

    self.heights[i]
  }

  /// Line `i` in rows of `room` columns, `most` of them at most.
  fn wrap(&self, i: usize, room: usize, most: usize) -> Vec<Vec<Span<'static>>> {
    if let Some(line) = self.colored.get(i) {
      return wrap(line, room, most);
    }

    // a plain line cleaned only as far as the rows need, which a character wider than a row can
    // make further; a row takes 2 columns at least, as in `wrap`
    let mut max = most.saturating_add(1).saturating_mul(room.max(2));
    loop {
      let mut col = 0;
      let line = Line::from(text(clean(&self.src[self.lines[i].clone()], &mut col, max)));
      let rows = wrap(&line, room, most);
      if rows.len() >= most || col < max {
        return rows;
      }

      max = max.saturating_mul(2);
    }
  }

  /// Colors the lines up to `end`, for at most `budget`.
  fn color(&mut self, end: usize, budget: Duration) {
    let Self { src, lines, colored, reach, state: (parse, high), .. } = self;
    let (set, highlighter, start) = (syntaxes(), Highlighter::new(theme()), Instant::now());
    while colored.len() < end.min(*reach) && start.elapsed() < budget {
      let line = &src[lines[colored.len()].clone()];
      let Ok(ops) = parse.parse_line(line, set) else {
        *reach = colored.len();
        return;
      };

      let mut col = 0;
      let spans = HighlightIterator::new(high, &ops, line, &highlighter)
        .map(|(style, x)| Span::styled(clean(x, &mut col, usize::MAX), ansi(style)))
        .filter(|x| !x.content.is_empty());
      colored.push(Line::from(spans.collect::<Vec<_>>()));
    }
  }
}

fn syntaxes() -> &'static SyntaxSet {
  static SET: OnceLock<SyntaxSet> = OnceLock::new();
  SET.get_or_init(SyntaxSet::load_defaults_newlines)
}

/// `SCOPES` as a syntect theme: a color's alpha 0 marks an ANSI number in red, 1 the text color.
fn theme() -> &'static Theme {
  static THEME: OnceLock<Theme> = OnceLock::new();
  THEME.get_or_init(|| {
    let color = |x: Option<u8>| match x {
      Some(n) => Rgba { r: n, g: 0, b: 0, a: 0 },
      None => Rgba { r: 0, g: 0, b: 0, a: 1 },
    };

    let scopes = SCOPES.iter().map(|&(scope, x, font)| ThemeItem {
      scope: scope.parse::<ScopeSelectors>().expect("valid scope selector"),
      style: StyleModifier { foreground: Some(color(x)), background: None, font_style: Some(font) },
    });

    let settings = ThemeSettings { foreground: Some(color(None)), ..ThemeSettings::default() };
    Theme { settings, scopes: scopes.collect(), ..Theme::default() }
  })
}

fn ansi(x: Scoped) -> Style {
  let fg = match x.foreground.a {
    0 => ANSI[usize::from(x.foreground.r) % 16],
    _ => TEXT,
  };

  let mut style = Style::new().fg(fg);
  for (font, modifier) in [
    (FontStyle::BOLD, Modifier::BOLD),
    (FontStyle::ITALIC, Modifier::ITALIC),
    (FontStyle::UNDERLINE, Modifier::UNDERLINED),
  ] {
    if x.font_style.contains(font) {
      style = style.add_modifier(modifier);
    }
  }

  style
}

/// The text in `data`, or `None` for a binary file: a NUL near the start, or more than one byte in
/// a hundred that is not UTF-8.
fn decode(data: &[u8]) -> Option<String> {
  if data[..data.len().min(SNIFF)].contains(&0) {
    return None;
  }

  let data = match std::str::from_utf8(data) {
    Ok(x) => return Some(x.into()),
    // a character cut at the end, by the cap
    Err(e) if e.error_len().is_none() => &data[..e.valid_up_to()],
    Err(_) => data,
  };

  let text = String::from_utf8_lossy(data);
  let bad = text.matches('\u{FFFD}').count();
  (bad <= data.len() / 100).then(|| text.into_owned())
}

/// `piece` of a line for the screen from column `col`, up to column `max`: a tab to spaces up to
/// the next stop, the line end dropped, any other control character to `·`, so no byte of the file
/// reaches the terminal as a sequence.
fn clean(piece: &str, col: &mut usize, max: usize) -> String {
  let mut out = String::with_capacity(piece.len());
  // a control character is a grapheme of its own: the text between them splits as on screen
  for run in piece.split_inclusive(char::is_control) {
    let ctl = run.chars().next_back().filter(|c| c.is_control());
    let text = &run[..run.len() - ctl.map_or(0, char::len_utf8)];
    for g in Span::raw(text).styled_graphemes(Style::new()) {
      if *col >= max {
        return out;
      }

      out.push_str(g.symbol);
      *col += width(g.symbol);
    }

    match ctl {
      _ if *col >= max => return out,
      None | Some('\n' | '\r') => {}
      Some('\t') => {
        let n = TAB - *col % TAB;
        out.extend(std::iter::repeat_n(' ', n));
        *col += n;
      }
      Some(_) => {
        out.push('·');
        *col += 1;
      }
    }
  }

  out
}

/// Columns a grapheme takes on screen, as ratatui measures them when it draws.
fn width(x: &str) -> usize {
  Span::raw(x).width()
}

/// `line` in rows of `room` columns, `most` of them at most: a word that doesn't fit goes to the
/// next row, a word longer than a row is cut where the row ends; an empty line is one empty row.
fn wrap(line: &Line<'static>, room: usize, most: usize) -> Vec<Vec<Span<'static>>> {
  // a wide character takes 2
  let room = room.max(2);
  let (mut rows, mut used) = (vec![vec![]], 0);
  'graphemes: for g in line.spans.iter().flat_map(|x| x.styled_graphemes(x.style)) {
    let n = width(g.symbol);
    // the word after the last space moves on, then the row is cut if it still doesn't fit; one
    // wider than a whole row stays on its own, cut by the screen
    while used + n > room && used > 0 {
      let row: &mut Vec<StyledGrapheme> = rows.last_mut().expect("a row");
      let at = row.iter().rposition(|x| x.symbol == " ").map_or(row.len(), |i| i + 1);
      let tail = row.split_off(at);
      if rows.len() == most {
        break 'graphemes;
      }

      used = tail.iter().map(|x| width(x.symbol)).sum();
      rows.push(tail);
    }

    used += n;
    rows.last_mut().expect("a row").push(g);
  }

  let spans = |row: Vec<StyledGrapheme>| {
    let mut out: Vec<Span<'static>> = vec![];
    for g in row {
      match out.last_mut() {
        Some(x) if x.style == g.style => x.content.to_mut().push_str(g.symbol),
        _ => out.push(Span::styled(g.symbol.to_string(), g.style)),
      }
    }

    out
  };

  rows.into_iter().map(spans).collect()
}

/// The row of `per` bytes at `at`, as `hexdump -C`: the offset, the bytes in groups of 8, then the
/// printable ones; zero bytes and the rest dim.
fn hex_row(data: &[u8], at: usize, per: usize) -> Line<'static> {
  let bytes = &data[at..data.len().min(at + per)];
  let mut spans = vec![dim(format!("{at:08x}  "))];
  for i in 0..per {
    let gap = if i % 8 == 7 { "  " } else { " " };
    spans.push(match bytes.get(i) {
      Some(0) => dim(format!("00{gap}")),
      Some(b) => text(format!("{b:02x}{gap}")),
      None => text(format!("  {gap}")),
    });
  }

  spans.push(dim("|"));
  for &b in bytes {
    spans.push(match b {
      0x20..0x7f => text(char::from(b).to_string()),
      _ => dim("."),
    });
  }

  spans.push(dim("|"));
  Line::from(spans)
}

#[cfg(test)]
mod tests {
  use ratatui::Terminal;
  use ratatui::backend::TestBackend;

  use super::*;

  fn screen(view: &mut View, width: u16, height: u16) -> Terminal<TestBackend> {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|f| view.draw(f)).unwrap();
    term
  }

  fn shown(term: &Terminal<TestBackend>) -> String {
    term.backend().buffer().content.iter().map(|x| x.symbol()).collect()
  }

  /// The color of the first cell showing `word`.
  fn color_of(term: &Terminal<TestBackend>, word: &str) -> Color {
    let buf = term.backend().buffer();
    let all = shown(term);
    let at = all.find(word).unwrap_or_else(|| panic!("{word} not in {all}"));
    let i = all[..at].chars().count();
    buf.content[i].fg
  }

  /// The color of the code on the row of line `n`.
  fn color_at(term: &Terminal<TestBackend>, n: usize) -> Color {
    let (all, row) = (shown(term), format!(" {n} │ "));
    let at = all.find(&row).unwrap_or_else(|| panic!("line {n} not in {all}"));
    term.backend().buffer().content[all[..at].chars().count() + row.chars().count()].fg
  }

  #[test]
  fn colors_code_with_the_terminal_palette() {
    let src = "// greet\nfn main() {\n  let x = \"hi\";\n  println!(\"{x}\", 42);\n}\n";
    let mut v = View::new("main.rs".into(), src.len() as u64, src.into());
    let mut term = screen(&mut v, 60, 10);
    // the first lines of a language take its parser's start, which a busy machine can slow down
    while v.busy() {
      term = screen(&mut v, 60, 10);
    }

    let all = shown(&term);
    assert!(all.contains(&format!("main.rs · {}B · Rust", src.len())), "{all}");
    assert!(all.contains("1 │ // greet") && all.contains("lines 1–5 of 5"), "{all}");

    let want = [
      ("// greet", Color::DarkGray),
      ("fn", Color::Magenta),
      ("main(", Color::Blue),
      ("\"hi\"", Color::Green),
      ("42", Color::Cyan),
      ("x =", TEXT),
    ];
    for (word, color) in want {
      assert_eq!(color_of(&term, word), color, "{word}");
    }

    // a heading with its `#`
    let src = "# Title\n";
    let mut v = View::new("a.md".into(), src.len() as u64, src.into());
    assert_eq!(color_of(&screen(&mut v, 40, 5), "# Title"), Color::Blue);
  }

  #[test]
  fn keeps_control_characters_from_the_terminal() {
    let src = "a\x1b[31mb\tc\x07\r\n\x1b]0;title\x07\n";
    let mut v = View::new("x.txt".into(), src.len() as u64, src.into());
    let all = shown(&screen(&mut v, 40, 6));
    assert!(all.contains("1 │ a·[31mb c·"), "{all}");
    assert!(all.contains("2 │ ·]0;title·"), "{all}");
    assert!(!all.chars().any(|c| c.is_control()), "{all:?}");

    // in colored code too
    let src = "let a = \"\x1b[2J\";\n";
    let mut v = View::new("x.rs".into(), src.len() as u64, src.into());
    let all = shown(&screen(&mut v, 40, 6));
    assert!(all.contains("\"·[2J\"") && !all.chars().any(|c| c.is_control()), "{all:?}");
  }

  #[test]
  fn wraps_a_long_line() {
    // 40 columns less the frame, its margins and the gutter `1 │ `
    let room = 40 - 4 - 4;
    for name in ["a.txt", "a.rs"] {
      let src = format!("{}\n{}\n", "a".repeat(room), "b".repeat(room + 1));
      let mut v = View::new(name.into(), src.len() as u64, src.into());
      let all = shown(&screen(&mut v, 40, 6));
      let want = format!("│ 1 │ {} ││ 2 │ {} ││   │ b ", "a".repeat(room), "b".repeat(room));
      assert!(all.contains(&want) && all.contains("lines 1–2 of 2"), "{name}: {all}");
    }

    // by columns: a CJK character or an emoji takes two, a tab stop counts them
    for (name, wide) in
      [("a.txt", "界"), ("a.md", "界"), ("a.txt", "♥\u{fe0f}"), ("a.md", "♥\u{fe0f}")]
    {
      let src = format!("{wide}\tx\n{}\n", wide.repeat(room / 2 + 1));
      let mut v = View::new(name.into(), src.len() as u64, src.into());
      let all = shown(&screen(&mut v, 40, 6));
      let row = format!("{wide} ").repeat(room / 2);
      let want = format!("│ 1 │ {wide}   x ");
      let want = [want, format!("│ 2 │ {row} │"), format!("│   │ {wide}  ")];
      assert!(want.iter().all(|x| all.contains(x)), "{name} {wide}: {all}");
    }
  }

  #[test]
  fn wraps_at_a_space_or_where_a_row_ends() {
    let wide = "\u{17d8}";
    assert_eq!(width(wide), 3);
    let rows = wrap(&Line::from(format!("a{wide}bc")), 2, usize::MAX);
    let rows: Vec<String> =
      rows.iter().map(|x| x.iter().map(|x| x.content.as_ref()).collect()).collect();
    assert_eq!(rows, ["a", wide, "bc"]);

    // at a space, when the row has one
    let rows = wrap(&Line::from("one two  three averyveryverylongword"), 10, usize::MAX);
    let rows: Vec<String> =
      rows.iter().map(|x| x.iter().map(|x| x.content.as_ref()).collect()).collect();
    assert_eq!(rows, ["one two  ", "three ", "averyveryv", "erylongwor", "d"]);

    // the same rows when fewer are asked for, a word moved on cut if it still doesn't fit
    for (line, most, want) in
      [("one two  three", 1, vec!["one two  "]), (" abcdefghi界", 9, vec![" ", "abcdefghi", "界"])]
    {
      let rows = wrap(&Line::from(line), 10, most);
      let rows: Vec<String> =
        rows.iter().map(|x| x.iter().map(|x| x.content.as_ref()).collect()).collect();
      assert_eq!(rows, want, "{line}");
    }

    // a plain line has its text for every row on screen
    let src = format!("{}ab\n", wide.repeat(4));
    let v = View::new("a.txt".into(), src.len() as u64, src.clone().into());
    let Body::Text(t) = &v.body else { panic!() };
    assert_eq!(t.wrap(0, 2, 5).len(), 5);

    // a terminal too narrow for any text
    let mut v = View::new("a.txt".into(), src.len() as u64, src.into());
    assert!(shown(&screen(&mut v, 8, 6)).contains("1 │"));
  }

  #[test]
  fn scrolls_through_a_wrapped_line() {
    // 4 rows of 32 columns: the long line takes 5
    let src = format!("short\n{}\nend\n", "x".repeat(32 * 5));
    let mut v = View::new("a.txt".into(), src.len() as u64, src.into());
    let all = shown(&screen(&mut v, 40, 6));
    assert!(all.contains("1 │ short") && all.contains("lines 1–2 of 3"), "{all}");

    let at = |v: &mut View, k: char| {
      v.handle_key(KeyCode::Char(k));
      (v.top, v.sub)
    };

    assert_eq!([at(&mut v, 'j'), at(&mut v, 'j'), at(&mut v, 'k')], [(1, 0), (1, 1), (1, 0)]);

    // the end at the bottom: the last 3 rows of the long line, then the last line
    assert_eq!(at(&mut v, 'G'), (1, 2));
    let all = shown(&screen(&mut v, 40, 6));
    assert!(all.contains("│   │ xxx") && all.contains("3 │ end"), "{all}");
    assert!(!all.contains("short"), "{all}");
    assert_eq!(at(&mut v, 'j'), (1, 2));
    v.scroll(-4);
    assert_eq!((v.top, v.sub), (0, 0));

    // wider, the long line takes 4 rows and the end moves up
    v.handle_key(KeyCode::Char('G'));
    screen(&mut v, 50, 6);
    assert_eq!((v.top, v.sub), (1, 1));
    assert!(v.handle_key(KeyCode::Char('h')) && v.handle_key(KeyCode::Esc));
    assert!(v.handle_key(KeyCode::Left) && !v.handle_key(KeyCode::Char('q')));
  }

  #[test]
  fn dumps_a_binary_file_in_hex() {
    let mut data = b"\x7fELF\x02\x01\x01\x00".to_vec();
    data.extend(b"\x00\x00hello\x00\x00\x00ab");
    let mut v = View::new("bin".into(), data.len() as u64, data);
    let all = shown(&screen(&mut v, 90, 6));
    let want = "00000000  7f 45 4c 46 02 01 01 00  00 00 68 65 6c 6c 6f 00  |.ELF......hello.|";
    assert!(all.contains(want), "{all}");
    assert!(all.contains("00000010  00 00 61 62 ") && all.contains("|..ab|"), "{all}");
    assert!(all.contains("bin · 20B · binary") && all.contains("bytes 0–20 of 20B"), "{all}");

    // 8 a row when 16 don't fit, the top row at the same byte
    v.top = 1;
    let all = shown(&screen(&mut v, 60, 6));
    assert!(all.contains("│ 00000010  00 00 61 62"), "{all}");
    v.top = 1;
    let all = shown(&screen(&mut v, 60, 6));
    assert!(all.contains("│ 00000008  00 00 68 65 6c 6c 6f 00  |..hello.|"), "{all}");

    // text that is mostly not UTF-8 is binary too, a cut character is not
    assert!(decode(&[0xff; 200]).is_none());
    assert_eq!(decode("añ".as_bytes()[..2].as_ref()).as_deref(), Some("a"));
  }

  #[test]
  fn reads_the_start_of_a_big_file() {
    let dir = crate::scan::tests::tmp("view");
    let path = dir.join("big.log");
    let line = "2026-12-13 03:00:00 info something happened\n";
    std::fs::write(&path, line.repeat(3 * CAP / line.len())).unwrap();

    let mut v = View::open(&path).unwrap();
    assert_eq!(v.read, CAP);
    let all = shown(&screen(&mut v, 100, 8));
    assert!(all.contains("big.log · first 1M of 3M · Plain Text"), "{all}");

    // a FIFO is refused, not waited on
    let fifo = dir.join("fifo");
    let c = std::ffi::CString::new(fifo.to_str().unwrap()).unwrap();
    // SAFETY: `c` is a NUL-terminated path
    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o644) }, 0);
    assert_eq!(View::open(&fifo).err().unwrap().to_string(), "not a regular file");

    // nor is a socket or a device opened
    let sock = dir.join("sock");
    let _listen = std::os::unix::net::UnixListener::bind(&sock).unwrap();
    for x in [sock.as_path(), Path::new("/dev/null")] {
      assert_eq!(View::open(x).err().unwrap().to_string(), "not a regular file", "{x:?}");
    }

    std::fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn scrolls_and_colors_a_jump_lazily() {
    let src = "fn f() -> u32 {\n  1 + 2\n}\n".repeat(8_000);
    let mut v = View::new("big.rs".into(), src.len() as u64, src.into());
    screen(&mut v, 60, 12);
    while v.busy() {
      screen(&mut v, 60, 12);
    }

    let Body::Text(t) = &v.body else { panic!() };
    assert_eq!(t.colored.len(), 10);

    let keys = [KeyCode::Char('j'), KeyCode::PageDown, KeyCode::PageDown, KeyCode::Char('k')];
    for k in keys {
      assert!(!v.handle_key(k));
    }

    assert_eq!(v.top, 20);
    v.handle_key(KeyCode::Char('G'));
    assert_eq!(v.top, 24_000 - 10);

    // the end shows at once, plain, then in color
    let all = shown(&screen(&mut v, 60, 12));
    assert!(all.contains("lines 23991–24000 of 24000") && all.contains("24000 │ }"), "{all}");
    while v.busy() {
      screen(&mut v, 60, 12);
    }

    let term = screen(&mut v, 60, 12);
    assert_eq!(color_of(&term, "fn"), Color::Magenta);
    v.scroll(-3);
    assert_eq!(v.top, 24_000 - 13);

    // a resize keeps the line on top
    screen(&mut v, 100, 12);
    assert_eq!(v.top, 24_000 - 13);
    assert!(v.handle_key(KeyCode::Esc));
  }

  #[test]
  fn stops_colors_where_they_get_slow() {
    let unit = "let a = 1;\n";
    let deep = DEEP / unit.len();
    let long = format!("{unit}let b = {}1;\n{unit}", "1 + ".repeat(LONG));
    for (src, last) in [(unit.repeat(deep + 1000), deep), (long, 1)] {
      let mut v = View::new("a.rs".into(), src.len() as u64, src.into());

      // the end shows plain at once
      v.handle_key(KeyCode::Char('G'));
      let term = screen(&mut v, 60, 12);
      assert!(!v.busy() && color_at(&term, v.rows()) == TEXT);

      // the lines before the slow one in color
      v.top = last - 1;
      screen(&mut v, 60, 12);
      while v.busy() {
        screen(&mut v, 60, 12);
      }

      let term = screen(&mut v, 60, 12);
      assert_eq!((color_at(&term, last), color_at(&term, last + 1)), (Color::Magenta, TEXT));
    }
  }
}
