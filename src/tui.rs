// Copyright (c) vladkens | MIT License | https://github.com/vladkens/dudl
//! Terminal UI: browse the tree by size while it is scanned, delete what takes space.

use std::borrow::Cow;
use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
  Block, BorderType, Cell, Clear, Padding, Paragraph, Row, Scrollbar, ScrollbarOrientation,
  ScrollbarState, Table,
};

use crate::scan::{NONE, Scan, Tree};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

// the colors of macmon: the terminal's own palette, so dudl follows its theme
const BORDER: Color = Color::DarkGray;
/// Secondary text: totals, separators, zeros.
const DIM: Color = Color::DarkGray;
const TEXT: Color = Color::Reset;
/// The key in a hint or a button; no value uses cyan.
const KEY: Color = Color::Cyan;
/// The selected row or button: one gray bar in the text color, faint and colored text included.
const SELECTED: Style = Style::new().fg(TEXT).bg(Color::DarkGray).remove_modifier(Modifier::DIM);
const HINTS: [(&str, &str); 5] =
  [("space", "mark"), ("d", "delete"), ("s", "sort"), ("r", "rescan"), ("q", "quit")];
const SPINNER: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

#[derive(Clone, Copy, Debug, PartialEq)]
enum Sort {
  Size,
  Name,
  Items,
}

impl Sort {
  fn next(self) -> Self {
    match self {
      Sort::Size => Sort::Name,
      Sort::Name => Sort::Items,
      Sort::Items => Sort::Size,
    }
  }

  fn apply(self, tree: &mut Tree, id: usize) {
    let mut kids = std::mem::take(&mut tree.nodes[id].kids);
    let n = &tree.nodes;
    match self {
      Sort::Size => {
        kids.sort_by(|&a, &b| n[b].size.cmp(&n[a].size).then_with(|| n[a].name.cmp(&n[b].name)))
      }
      Sort::Name => kids.sort_by_cached_key(|&k| n[k].name.to_string_lossy().to_lowercase()),
      Sort::Items => {
        kids.sort_by(|&a, &b| n[b].items.cmp(&n[a].items).then(n[b].size.cmp(&n[a].size)))
      }
    }

    tree.nodes[id].kids = kids;
  }
}

#[derive(Debug, PartialEq)]
enum Action {
  None,
  Quit,
  Delete,
}

struct App {
  root: PathBuf,
  scan: Arc<Scan>,
  cur: usize,
  /// Id of the selected entry, `NONE` in an empty folder.
  sel: usize,
  /// The selection stays on the first entry, whichever it becomes, until a move.
  top: bool,
  offset: usize,
  page: usize,
  sort: Sort,
  marks: HashSet<usize>,
  confirm: Option<Vec<usize>>,
  /// The dialog's Yes button is selected, not No.
  yes: bool,
  msg: Span<'static>,
  /// Free and total bytes of the filesystem.
  disk: Option<(u64, u64)>,
  /// When the running scan started.
  started: Option<Instant>,
  /// How long the last scan took.
  took: Option<Duration>,
}

impl App {
  fn new(root: PathBuf, scan: Arc<Scan>) -> Self {
    let disk = disk_space(&root);
    let (marks, confirm, yes, msg, started, took) =
      (HashSet::new(), None, true, Span::default(), Some(Instant::now()), None);
    let (cur, sel, top, offset, page, sort) = (0, NONE, true, 0, 10, Sort::Size);
    Self {
      root,
      scan,
      cur,
      sel,
      top,
      offset,
      page,
      sort,
      marks,
      confirm,
      yes,
      msg,
      disk,
      started,
      took,
    }
  }

  /// Sorts the current folder, which the scan keeps changing, and keeps the selection in it.
  fn refresh(&mut self, tree: &mut Tree) {
    self.sort.apply(tree, self.cur);
    let kids = &tree.nodes[self.cur].kids;
    if self.top || !kids.contains(&self.sel) {
      self.sel = kids.first().copied().unwrap_or(NONE);
    }

    self.marks.retain(|x| kids.contains(x));
  }

  fn pos(&self, tree: &Tree) -> usize {
    tree.nodes[self.cur].kids.iter().position(|&x| x == self.sel).unwrap_or(0)
  }

  fn select(&mut self, tree: &Tree, pos: usize) {
    self.top = false;
    let kids = &tree.nodes[self.cur].kids;
    self.sel = kids.get(pos.min(kids.len().saturating_sub(1))).copied().unwrap_or(NONE);
  }

  fn handle_key(&mut self, key: KeyEvent) -> Action {
    let code = match key.code {
      KeyCode::Char(c) => KeyCode::Char(latin(c)),
      x => x,
    };

    if self.confirm.is_some() {
      match code {
        KeyCode::Char('y') => return Action::Delete,
        KeyCode::Enter if self.yes => return Action::Delete,
        KeyCode::Char('n' | 'q') | KeyCode::Esc | KeyCode::Enter => self.confirm = None,
        KeyCode::Left | KeyCode::Right | KeyCode::Tab | KeyCode::BackTab => self.yes = !self.yes,
        KeyCode::Char('h' | 'l') => self.yes = !self.yes,
        _ => {}
      }

      return Action::None;
    }

    let scan = self.scan.clone();
    let mut tree = scan.tree();
    self.refresh(&mut tree);
    self.msg = Span::default();

    let pos = self.pos(&tree);
    match code {
      KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Action::Quit,
      KeyCode::Char('q') => return Action::Quit,
      KeyCode::Up | KeyCode::Char('k') => self.select(&tree, pos.saturating_sub(1)),
      KeyCode::Down | KeyCode::Char('j') => self.select(&tree, pos + 1),
      KeyCode::PageUp => self.select(&tree, pos.saturating_sub(self.page)),
      KeyCode::PageDown => self.select(&tree, pos + self.page),
      KeyCode::Home | KeyCode::Char('g') => self.select(&tree, 0),
      KeyCode::End | KeyCode::Char('G') => self.select(&tree, usize::MAX),
      KeyCode::Right | KeyCode::Enter | KeyCode::Char('l') => self.open(&mut tree),
      KeyCode::Left | KeyCode::Backspace | KeyCode::Char('h') => self.back(&tree),
      KeyCode::Esc if !self.marks.is_empty() => self.marks.clear(),
      KeyCode::Esc => self.back(&tree),
      KeyCode::Char(' ') => self.mark(&tree, pos),
      KeyCode::Char('d') | KeyCode::Delete => self.ask_delete(&tree),
      KeyCode::Char('s') => self.sort = self.sort.next(),
      KeyCode::Char('r') => self.rescan(&mut tree),
      _ => {}
    }

    Action::None
  }

  fn open(&mut self, tree: &mut Tree) {
    let Some(x) = tree.nodes.get(self.sel) else { return };
    if !x.is_dir {
      return;
    }

    if x.other_fs {
      self.msg = faint("Another filesystem, not scanned: run dudl on it");
      return;
    }

    if x.err {
      self.msg = faint("No access to this folder");
      return;
    }

    (self.cur, self.sel, self.top, self.offset) = (self.sel, NONE, true, 0);
    self.marks.clear();
    self.refresh(tree);
  }

  fn back(&mut self, tree: &Tree) {
    let parent = tree.nodes[self.cur].parent;
    if parent != NONE {
      (self.cur, self.sel, self.top) = (parent, self.cur, false);
      self.marks.clear();
    }
  }

  fn mark(&mut self, tree: &Tree, pos: usize) {
    if self.sel == NONE {
      return;
    }

    if !self.marks.remove(&self.sel) {
      self.marks.insert(self.sel);
    }

    self.select(tree, pos + 1);
  }

  fn ask_delete(&mut self, tree: &Tree) {
    let picked =
      |x: &usize| if self.marks.is_empty() { *x == self.sel } else { self.marks.contains(x) };
    let kids = tree.nodes[self.cur].kids.iter().copied();
    let targets: Vec<usize> = kids.filter(picked).filter(|&x| !tree.nodes[x].other_fs).collect();
    if !targets.is_empty() {
      (self.confirm, self.yes) = (Some(targets), true);
    }
  }

  fn rescan(&mut self, tree: &mut Tree) {
    tree.clear(self.cur);
    self.marks.clear();
    self.top = true;
    match self.scan.start(self.cur, tree.path(&self.root, self.cur)) {
      Ok(()) => _ = self.started.get_or_insert_with(Instant::now),
      Err(e) => self.msg = warn(format!("Cannot rescan: {e}")),
    }
  }

  fn delete(&mut self, targets: &[usize]) {
    let scan = self.scan.clone();
    let paths: Vec<PathBuf> = {
      let tree = scan.tree();
      targets.iter().map(|&x| tree.path(&self.root, x)).collect()
    };

    // without the lock, so the scan goes on while a big folder is removed
    let results: Vec<_> = paths
      .iter()
      .map(|x| if x.is_dir() { fs::remove_dir_all(x) } else { fs::remove_file(x) })
      .collect();

    let mut tree = scan.tree();
    let (mut freed, mut done, mut errs) = (0, 0, vec![]);
    for ((&id, path), res) in targets.iter().zip(paths).zip(results) {
      if let Err(e) = res {
        errs.push(format!("{}: {e}", tree.nodes[id].name.to_string_lossy()));

        // a folder may be half deleted: scan what is left
        if tree.nodes[id].is_dir {
          tree.clear(id);
          if scan.start(id, path).is_ok() {
            self.started.get_or_insert_with(Instant::now);
          }
        }

        continue;
      }

      freed += tree.nodes[id].size;
      done += 1;
      tree.detach(id);
    }

    self.marks.clear();
    self.disk = disk_space(&self.root);
    self.msg = match errs.as_slice() {
      [] => faint(format!("Deleted {done} {}, freed {}", plural(done, "item"), fmt_size(freed))),
      [e] => warn(format!("Freed {}, failed {e}", fmt_size(freed))),
      [e, ..] => warn(format!("Freed {}, failed {e} and {} more", fmt_size(freed), errs.len() - 1)),
    };
  }

  // MARK: Drawing

  fn draw(&mut self, f: &mut Frame) {
    let scan = self.scan.clone();
    let mut tree = scan.tree();
    self.refresh(&mut tree);

    let busy = scan.busy();
    if !busy && let Some(started) = self.started.take() {
      (self.disk, self.took) = (disk_space(&self.root), Some(started.elapsed()));
    }

    let area = f.area();
    let cur = &tree.nodes[self.cur];
    // as in macmon: the folder left with its totals dim, `dudl vX` right; the version gives way
    // first
    let info = format!(" · {} · {} items", fmt_size(cur.size), fmt_count(cur.items));
    let version = format!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    let path = tilde(&tree.path(&self.root, self.cur));
    let width = area.width as usize;
    let need = 8 + path.chars().count() + info.chars().count() + version.chars().count();
    let version = if need <= width { version } else { String::new() };
    let room = width.saturating_sub(8 + info.chars().count() + version.chars().count());
    let path = shorten(&path, room);

    let status = match self.started {
      _ if !self.msg.content.is_empty() => self.msg.clone(),
      Some(t) => {
        let spin = SPINNER[(t.elapsed().as_millis() / 100) as usize % SPINNER.len()];
        faint(format!("{spin} scanning {:.1} s", t.elapsed().as_secs_f64()))
      }
      None => {
        let free = self.disk.map(|(free, _)| format!("{} free", fmt_size(free)));
        let took = self.took.map(|x| format!("scan {:.1} s", x.as_secs_f64()));
        faint(free.into_iter().chain(took).collect::<Vec<_>>().join(" · "))
      }
    };

    // the status gives way to the hints, with a dash between them: `╰─ status ─ hints ─╯`
    let hints = hints(&HINTS);
    let room = width.saturating_sub(9 + hints.iter().map(Span::width).sum::<usize>());
    let mut block = frame().title(left(vec![text(path), dim(info)])).title_bottom(right(hints));
    if room >= 8 && !status.content.is_empty() {
      let status = Span::styled(shorten_end(&status.content, room), status.style);
      block = block.title_bottom(left(vec![status]));
    }

    if !version.is_empty() {
      block = block.title(right(vec![text(version)]));
    }

    let inner = block.inner(area);
    f.render_widget(block, area);

    let h = (inner.height as usize).saturating_sub(1).max(1);
    self.page = h.saturating_sub(1).max(1);
    let pos = self.pos(&tree);
    if pos < self.offset {
      self.offset = pos;
    } else if pos >= self.offset + h {
      self.offset = pos + 1 - h;
    }

    // one blank cell between the columns and each border, as in macmon
    self.draw_rows(f, &tree, inner.inner(Margin::new(1, 0)), busy);
    let kids = &tree.nodes[self.cur].kids;
    if let Some(at) =
      kids.iter().position(|&x| x == self.sel).and_then(|x| x.checked_sub(self.offset))
      && at < h
    {
      // from border to border, so the row reads as one bar
      let row = Rect { y: inner.y + 1 + at as u16, height: 1, ..inner };
      f.buffer_mut().set_style(row, SELECTED);
    }

    // over the right border: `↑` and `↓` at the ends, the thumb between them
    if kids.len() > h && h >= 3 {
      let mut state = ScrollbarState::new(kids.len() - h + 1).position(self.offset);
      let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(Some("↑"))
        .end_symbol(Some("↓"))
        .track_symbol(None)
        .thumb_symbol("┃")
        .style(BORDER)
        .thumb_style(TEXT);
      let rows = Rect { y: inner.y + 1, height: h as u16, ..area };
      f.render_stateful_widget(bar, rows, &mut state);
    }

    if let Some(targets) = &self.confirm {
      draw_confirm(f, &tree, targets, self.yes);
    }
  }

  fn draw_rows(&self, f: &mut Frame, tree: &Tree, area: Rect, busy: bool) {
    let cur = &tree.nodes[self.cur];
    if cur.kids.is_empty() {
      let text = match () {
        _ if cur.err => "no access",
        _ if busy => "scanning…",
        _ => "empty folder",
      };

      let [area] = Layout::vertical([Constraint::Length(1)]).flex(Flex::Center).areas(area);
      f.render_widget(Line::from(dim(text)).centered(), area);
      return;
    }

    // bold; the sorted column in the text color with its order, the others dim
    let head = |x: Option<Sort>, name: &str| {
      let (color, name) = match x {
        Some(Sort::Name) if self.sort == Sort::Name => (TEXT, format!("{name} ↑")),
        Some(x) if self.sort == x => (TEXT, format!("{name} ↓")),
        _ => (DIM, name.into()),
      };

      Span::styled(name, Style::new().fg(color).add_modifier(Modifier::BOLD))
    };
    let header = Row::new([
      Cell::from(""),
      Cell::from(Line::from(head(Some(Sort::Size), "SIZE")).right_aligned()),
      Cell::from(Line::from(head(None, "%")).right_aligned()),
      Cell::from(Line::from(head(Some(Sort::Items), "ITEMS")).right_aligned()),
      Cell::from(head(Some(Sort::Name), "NAME")),
    ]);

    let total = cur.size.max(1) as f64;
    let rows = cur.kids.iter().skip(self.offset).take(area.height as usize).map(|&id| {
      let x = &tree.nodes[id];
      let marked = self.marks.contains(&id);
      let share = x.size as f64 / total;
      let (size, pct) = match x.size {
        _ if x.other_fs => (dim("-"), dim("-")),
        0 => (dim("0B"), dim("0.0")),
        _ => {
          let color = gradient(share);
          (
            Span::styled(fmt_size(x.size), color),
            Span::styled(format!("{:.1}", share * 100.0), color),
          )
        }
      };

      let items = match x.items {
        _ if !x.is_dir || x.other_fs => Span::default(),
        0 => dim("0"),
        n => text(fmt_count(n)),
      };

      let name = x.name.to_string_lossy();
      let name = if x.is_dir { format!("{name}/") } else { name.into_owned() };
      let name = Span::styled(name, if marked { Color::Yellow } else { TEXT });
      let target = match x.is_link {
        true => fs::read_link(tree.path(&self.root, id)).ok(),
        false => None,
      };

      let note = match (x.other_fs, x.err, target) {
        (true, ..) => dim("  other filesystem"),
        (_, true, _) => warn("  no access"),
        (.., Some(target)) => dim(format!(" → {}", tilde(&target))),
        _ => Span::default(),
      };

      Row::new([
        Cell::from(if marked { Span::styled("●", Color::Yellow) } else { Span::default() }),
        Cell::from(Line::from(size).right_aligned()),
        Cell::from(Line::from(pct).right_aligned()),
        Cell::from(Line::from(items).right_aligned()),
        Cell::from(Line::from(vec![name, note])),
      ])
    });

    let widths = [
      Constraint::Length(1),
      Constraint::Length(6),
      Constraint::Length(5),
      Constraint::Length(7),
      Constraint::Fill(1),
    ];
    f.render_widget(Table::new(rows, widths).header(header), area);
  }
}

/// The dialog before a delete, as macmon's popups: what goes and its sizes, Yes and No buttons.
fn draw_confirm(f: &mut Frame, tree: &Tree, targets: &[usize], yes: bool) {
  let size: u64 = targets.iter().map(|&x| tree.nodes[x].size).sum();
  let n = targets.len() as u64;
  let w = 56.min(f.area().width.saturating_sub(4));
  let room = (w as usize).saturating_sub(6);

  let mut lines = vec![];
  for &id in targets.iter().take(8) {
    let x = &tree.nodes[id];
    let size = fmt_size(x.size);
    let name = x.name.to_string_lossy();
    let name = if x.is_dir { format!("{name}/") } else { name.into_owned() };
    let name = shorten(&name, room.saturating_sub(size.len() + 2));
    let gap = " ".repeat(room.saturating_sub(name.chars().count() + size.len()));
    lines.push(Line::from(vec![text(name), gap.into(), text(size)]));
  }

  if targets.len() > 8 {
    lines.push(Line::from(dim(format!("… and {} more", targets.len() - 8))));
  }

  // the selected button a gray bar; the others with dim brackets, their letter a key
  let button = |label: &'static str, on: bool| match on {
    true => vec![Span::styled(format!("[ {label} ]"), SELECTED)],
    false => vec![dim("[ "), key(&label[..1]), faint(&label[1..]), dim(" ]")],
  };
  let mut buttons = button("Yes", yes);
  buttons.push("   ".into());
  buttons.extend(button("No", !yes));
  lines.extend([Line::from(""), Line::from(dim("This cannot be undone.")), Line::from("")]);
  lines.push(Line::from(buttons).centered());

  let title = format!("Delete {n} {}?", plural(n, "item"));
  let block = frame()
    .title(left(vec![heading(title)]))
    .title(right(vec![text(fmt_size(size))]))
    .padding(Padding::new(2, 2, 1, 1));
  let h = (lines.len() as u16 + 4).min(f.area().height);
  let area = centered(f.area(), w, h);
  f.render_widget(Clear, area);
  f.render_widget(Paragraph::new(lines).block(block), area);
}

pub fn run(root: PathBuf) -> Res<()> {
  let scan = Scan::new(&root)?;
  ratatui::run(|term| {
    let mut app = App::new(root, scan);
    loop {
      term.draw(|f| app.draw(f))?;
      let wait = if app.started.is_some() { 100 } else { 60_000 };
      if !event::poll(Duration::from_millis(wait))? {
        continue;
      }

      let Event::Key(key) = event::read()? else { continue };
      if key.kind != KeyEventKind::Press {
        continue;
      }

      match app.handle_key(key) {
        Action::None => {}
        Action::Quit => return Ok(()),
        Action::Delete => {
          let targets = app.confirm.take().unwrap_or_default();
          app.msg = faint("Deleting…");
          term.draw(|f| app.draw(f))?;
          app.delete(&targets);
        }
      }
    }
  })
}

// MARK: Helpers

/// A rounded box with titles in the default text color.
fn frame() -> Block<'static> {
  Block::bordered()
    .border_type(BorderType::Rounded)
    .border_style(BORDER)
    .title_style(Style::new().fg(TEXT))
}

/// A title on the left of a border: `╭─ text ──`.
fn left(spans: Vec<Span<'static>>) -> Line<'static> {
  let mut line = vec![Span::styled("─ ", BORDER)];
  line.extend(spans);
  line.push(" ".into());
  Line::from(line)
}

/// A title on the right of a border: `── text ─╮`.
fn right(spans: Vec<Span<'static>>) -> Line<'static> {
  let mut line = vec![Span::raw(" ")];
  line.extend(spans);
  line.push(Span::styled(" ─", BORDER));
  Line::from(line).right_aligned()
}

/// An area `w` by `h` in the middle of `area`.
fn centered(area: Rect, w: u16, h: u16) -> Rect {
  let [area] = Layout::horizontal([Constraint::Length(w)]).flex(Flex::Center).areas(area);
  let [area] = Layout::vertical([Constraint::Length(h)]).flex(Flex::Center).areas(area);
  area
}

/// Key hints joined by a dim `|`: a letter key is lit inside its label (`quit`), other keys go
/// before it.
fn hints(items: &[(&'static str, &'static str)]) -> Vec<Span<'static>> {
  let mut spans = vec![];
  for (i, &(k, label)) in items.iter().enumerate() {
    if i > 0 {
      spans.push(dim(" | "));
    }

    match label.find(k) {
      Some(at) if k.len() == 1 => {
        spans.extend([faint(&label[..at]), key(k), faint(&label[at + 1..])])
      }
      _ => spans.extend([key(k), faint(format!(" {label}"))]),
    }
  }

  spans
}

// MARK: Theme

fn text(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, TEXT)
}

fn dim(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, DIM)
}

/// The text color made faint, which reads the same in light and dark themes: labels, status.
fn faint(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, Style::new().fg(TEXT).add_modifier(Modifier::DIM))
}

fn heading(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, Style::new().fg(TEXT).add_modifier(Modifier::BOLD))
}

fn key(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, KEY)
}

fn warn(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, Color::Red)
}

/// Green up to a third of the folder, yellow up to two thirds, red above: macmon's load colors.
fn gradient(share: f64) -> Color {
  match share {
    x if x <= 1.0 / 3.0 => Color::Green,
    x if x <= 2.0 / 3.0 => Color::Yellow,
    _ => Color::Red,
  }
}

/// The Latin letter on the same key of a Russian or Ukrainian layout, so keys work in either.
fn latin(c: char) -> char {
  const NATIVE: &str = "йцукенгшщзхъфывапролджэячсмитьбюіїє";
  const LATIN: &str = "qwertyuiop[]asdfghjkl;'zxcvbnm,.s]'";
  let lower = c.to_lowercase().next().unwrap_or(c);
  match NATIVE.chars().zip(LATIN.chars()).find(|&(x, _)| x == lower) {
    Some((_, x)) if c.is_uppercase() => x.to_ascii_uppercase(),
    Some((_, x)) => x,
    None => c,
  }
}

/// The end of `text` in at most `room` chars: the end of a path matters more than its start.
fn shorten(text: &str, room: usize) -> String {
  let n = text.chars().count();
  if n <= room {
    return text.into();
  }

  format!("…{}", text.chars().skip(n + 1 - room.max(1)).collect::<String>())
}

/// The start of `text` in at most `room` chars.
fn shorten_end(text: &str, room: usize) -> String {
  if text.chars().count() <= room {
    return text.into();
  }

  let head: String = text.chars().take(room.saturating_sub(1)).collect();
  format!("{}…", head.trim_end())
}

/// Free and total bytes of the filesystem holding `path`.
fn disk_space(path: &Path) -> Option<(u64, u64)> {
  let path = CString::new(path.as_os_str().as_bytes()).ok()?;
  // SAFETY: statvfs is plain data, all zeros is a valid value
  let mut st: libc::statvfs = unsafe { std::mem::zeroed() };
  // SAFETY: `path` is a NUL-terminated string and `st` a valid place to write to
  if unsafe { libc::statvfs(path.as_ptr(), &mut st) } != 0 {
    return None;
  }

  let unit = st.f_frsize as u64;
  Some((st.f_bavail as u64 * unit, st.f_blocks as u64 * unit))
}

fn tilde(path: &Path) -> String {
  let home = std::env::var_os("HOME").map(PathBuf::from);
  match home.as_deref().and_then(|x| path.strip_prefix(x).ok()) {
    Some(rest) if rest.as_os_str().is_empty() => "~".into(),
    Some(rest) => format!("~/{}", rest.display()),
    None => path.display().to_string(),
  }
}

fn plural(n: u64, word: &str) -> String {
  if n == 1 { word.into() } else { format!("{word}s") }
}

/// Bytes in the most readable unit, as macmon: `512B`, `64K`, `286M`, `1.5G`, `128G`, `2.0T`. The
/// unit follows the rounded value, so 1023.9 MiB reads `1.0G`.
fn fmt_size(bytes: u64) -> String {
  const UNITS: [&str; 5] = ["K", "M", "G", "T", "P"];
  if bytes < 1024 {
    return format!("{bytes}B");
  }

  let mut v = bytes as f64 / 1024.0;
  let mut i = 0;
  while v >= 1023.5 && i < UNITS.len() - 1 {
    v /= 1024.0;
    i += 1;
  }

  // tenths from `G` on, up to `99.9`
  match (i, v) {
    (0 | 1, _) => format!("{v:.0}{}", UNITS[i]),
    (_, v) if v < 99.95 => format!("{v:.1}{}", UNITS[i]),
    _ => format!("{v:.0}{}", UNITS[i]),
  }
}

/// A count in at most 4 chars: `999`, `8.8k`, `597k`, `1.1M`, `12M`.
fn fmt_count(n: u64) -> String {
  match n {
    0..1_000 => n.to_string(),
    1_000..9_950 => format!("{:.1}k", n as f64 / 1e3),
    9_950..999_500 => format!("{:.0}k", n as f64 / 1e3),
    999_500..9_950_000 => format!("{:.1}M", n as f64 / 1e6),
    _ => format!("{:.0}M", n as f64 / 1e6),
  }
}

#[cfg(test)]
mod tests {
  use ratatui::Terminal;
  use ratatui::backend::TestBackend;

  use super::*;
  use crate::scan::tests::{scan, tmp};

  fn app(dir: &Path) -> App {
    App::new(dir.to_path_buf(), scan(dir))
  }

  fn press(app: &mut App, keys: &[KeyCode]) -> Action {
    let mut last = Action::None;
    for &k in keys {
      last = app.handle_key(KeyEvent::new(k, KeyModifiers::NONE));
    }

    last
  }

  fn names(app: &mut App) -> Vec<String> {
    let scan = app.scan.clone();
    let mut tree = scan.tree();
    app.refresh(&mut tree);
    let kids = &tree.nodes[app.cur].kids;
    kids.iter().map(|&x| tree.nodes[x].name.to_string_lossy().into_owned()).collect()
  }

  fn screen(app: &mut App, width: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(width, 12)).unwrap();
    term.draw(|f| app.draw(f)).unwrap();
    term.backend().buffer().content.iter().map(|x| x.symbol()).collect()
  }

  #[test]
  fn opens_folders_and_goes_back() {
    let dir = tmp("nav");
    fs::create_dir(dir.join("big")).unwrap();
    fs::write(dir.join("big/data"), vec![1; 200_000]).unwrap();
    fs::write(dir.join("small"), b"x").unwrap();

    let mut a = app(&dir);
    assert_eq!(names(&mut a), ["big", "small"]);
    let big = a.sel;

    press(&mut a, &[KeyCode::Down, KeyCode::Enter]);
    assert_eq!(a.cur, 0, "a file does not open");

    press(&mut a, &[KeyCode::Up, KeyCode::Enter]);
    assert_eq!(a.cur, big);
    assert_eq!(names(&mut a), ["data"]);

    press(&mut a, &[KeyCode::Left]);
    assert_eq!((a.cur, a.sel), (0, big));

    press(&mut a, &[KeyCode::Char('s'), KeyCode::Down]);
    assert_eq!(a.sort, Sort::Name);
    assert_eq!(names(&mut a), ["big", "small"]);
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn deletes_only_after_confirm() {
    let dir = tmp("delete");
    fs::create_dir(dir.join("junk")).unwrap();
    fs::write(dir.join("junk/a"), vec![1; 100_000]).unwrap();
    fs::write(dir.join("junk/b"), vec![1; 100_000]).unwrap();
    fs::write(dir.join("keep"), b"x").unwrap();

    let mut a = app(&dir);
    let before = a.scan.tree().nodes[0].size;
    press(&mut a, &[KeyCode::Char('d'), KeyCode::Char('n')]);
    assert!(a.confirm.is_none());
    assert_eq!(press(&mut a, &[KeyCode::Char('d'), KeyCode::Right, KeyCode::Enter]), Action::None);
    assert!(a.confirm.is_none());
    assert!(dir.join("junk").exists());

    assert_eq!(press(&mut a, &[KeyCode::Char('d'), KeyCode::Char('y')]), Action::Delete);
    let targets = a.confirm.take().unwrap();
    a.delete(&targets);
    assert!(!dir.join("junk").exists());
    assert_eq!(names(&mut a), ["keep"]);

    let tree = a.scan.tree();
    assert_eq!(tree.nodes[0].items, 1);
    assert!(tree.nodes[0].size + 200_000 <= before);
    assert!(a.msg.content.starts_with("Deleted 1 item, freed"));
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn deletes_marked_entries_inside_a_folder() {
    let dir = tmp("marks");
    fs::create_dir(dir.join("sub")).unwrap();
    for (name, len) in [("a", 300_000), ("b", 200_000), ("c", 100_000)] {
      fs::write(dir.join("sub").join(name), vec![1; len]).unwrap();
    }

    let mut a = app(&dir);
    let before = a.scan.tree().nodes[0].size;
    press(&mut a, &[KeyCode::Enter, KeyCode::Char(' '), KeyCode::Char(' ')]);
    assert_eq!(a.marks.len(), 2);

    press(&mut a, &[KeyCode::Char('d'), KeyCode::Enter]);
    let targets = a.confirm.take().unwrap();
    a.delete(&targets);
    assert_eq!(names(&mut a), ["c"]);
    assert!(a.marks.is_empty());

    let tree = a.scan.tree();
    assert!(before - tree.nodes[0].size >= 500_000);
    assert_eq!(tree.nodes[0].items, 2);
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn keys_work_in_a_cyrillic_layout() {
    let dir = tmp("layout");
    fs::write(dir.join("file"), b"x").unwrap();

    let mut a = app(&dir);
    press(&mut a, &[KeyCode::Char('в')]);
    assert!(a.confirm.is_some());
    assert_eq!(press(&mut a, &[KeyCode::Char('т')]), Action::None);
    assert!(a.confirm.is_none());
    assert_eq!(press(&mut a, &[KeyCode::Char('й')]), Action::Quit);

    for (native, want) in [('ы', 's'), ('і', 's'), ('к', 'r'), ('н', 'y'), ('П', 'G'), ('x', 'x')]
    {
      assert_eq!(latin(native), want);
    }
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn draws_rows_hints_and_the_dialog() {
    let dir = tmp("draw");
    fs::create_dir(dir.join("folder")).unwrap();
    fs::write(dir.join("folder/data"), vec![1; 100_000]).unwrap();
    std::os::unix::fs::symlink("folder/data", dir.join("link")).unwrap();

    let mut a = app(&dir);
    let shown = screen(&mut a, 160);
    assert!(shown.contains("folder/"), "{shown}");
    assert!(shown.contains("link → folder/data"), "{shown}");
    assert!(shown.contains("SIZE ↓     %   ITEMS NAME"), "{shown}");
    assert!(shown.contains(&format!("dudl v{} ─╮", env!("CARGO_PKG_VERSION"))), "{shown}");
    assert!(shown.contains(" free · scan 0."), "{shown}");
    assert!(shown.contains("mark | delete | sort | rescan | quit ─╯"), "{shown}");

    // the status gives way to the hints
    a.msg = text("Deleted 12 items, freed 1.5G");
    let shown = screen(&mut a, 62);
    assert!(shown.contains("╰─ Deleted 12… ─ space mark | delete"), "{shown}");

    press(&mut a, &[KeyCode::Char('d')]);
    let shown = screen(&mut a, 160);
    assert!(shown.contains("─ Delete 1 item? ─"), "{shown}");
    assert!(shown.contains("[ Yes ]   [ No ]"), "{shown}");
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn formats_numbers() {
    let sizes = [
      (0, "0B"),
      (1023, "1023B"),
      (4096, "4K"),
      (286 << 20, "286M"),
      ((1 << 30) - (1 << 16), "1.0G"),
      (5 << 30, "5.0G"),
      (13_300 << 20, "13.0G"),
      (165_500 << 20, "162G"),
      (3 << 40, "3.0T"),
    ];
    for (bytes, want) in sizes {
      assert_eq!(fmt_size(bytes), want, "{bytes}");
    }

    let counts =
      [(999, "999"), (8_800, "8.8k"), (9_960, "10k"), (597_000, "597k"), (2_300_000, "2.3M")];
    for (n, want) in counts {
      assert_eq!(fmt_count(n), want);
    }
  }
}
