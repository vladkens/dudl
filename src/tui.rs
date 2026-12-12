// Copyright (c) vladkens | MIT License | https://github.com/vladkens/dudl
//! Terminal UI: browse the tree by size while it is scanned, delete what takes space.

use std::collections::HashSet;
use std::ffi::CString;
use std::fs;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::Ordering::SeqCst;
use std::time::{Duration, Instant};

use ratatui::Frame;
use ratatui::crossterm::event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers};
use ratatui::layout::{Constraint, Flex, Layout, Margin, Rect};
use ratatui::style::{Color, Modifier, Style, Stylize};
use ratatui::text::{Line, Span};
use ratatui::widgets::{
  Block, BorderType, Cell, Clear, Padding, Paragraph, Row, Scrollbar, ScrollbarOrientation,
  ScrollbarState, Table, TableState,
};

use crate::scan::{NONE, Scan, Tree};

type Res<T> = Result<T, Box<dyn std::error::Error>>;

const BORDER: Color = Color::DarkGray;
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
  msg: String,
  /// Free and total bytes of the filesystem.
  disk: Option<(u64, u64)>,
  /// When the running scan started.
  started: Option<Instant>,
}

impl App {
  fn new(root: PathBuf, scan: Arc<Scan>) -> Self {
    let disk = disk_space(&root);
    let (marks, confirm, msg, started) =
      (HashSet::new(), None, String::new(), Some(Instant::now()));
    let (cur, sel, top, offset, page, sort) = (0, NONE, true, 0, 10, Sort::Size);
    Self { root, scan, cur, sel, top, offset, page, sort, marks, confirm, msg, disk, started }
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
        KeyCode::Char('y') | KeyCode::Enter => return Action::Delete,
        KeyCode::Char('n' | 'q') | KeyCode::Esc => self.confirm = None,
        _ => {}
      }

      return Action::None;
    }

    let scan = self.scan.clone();
    let mut tree = scan.tree();
    self.refresh(&mut tree);
    self.msg.clear();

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
      self.msg = "Another filesystem, not scanned: run dudl on it".into();
      return;
    }

    if x.err {
      self.msg = "No access to this folder".into();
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
      self.confirm = Some(targets);
    }
  }

  fn rescan(&mut self, tree: &mut Tree) {
    if !self.scan.busy() {
      self.scan.reset_errors();
    }

    tree.clear(self.cur);
    self.marks.clear();
    self.top = true;
    match self.scan.start(self.cur, tree.path(&self.root, self.cur)) {
      Ok(()) => _ = self.started.get_or_insert_with(Instant::now),
      Err(e) => self.msg = format!("Cannot rescan: {e}"),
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
      [] => format!("Deleted {done} {}, freed {}", plural(done, "item"), fmt_size(freed)),
      [e] => format!("Freed {}, failed {e}", fmt_size(freed)),
      [e, ..] => format!("Freed {}, failed {e} and {} more", fmt_size(freed), errs.len() - 1),
    };
  }

  // MARK: Drawing

  fn draw(&mut self, f: &mut Frame) {
    let scan = self.scan.clone();
    let mut tree = scan.tree();
    self.refresh(&mut tree);

    let busy = scan.busy();
    if !busy && let Some(started) = self.started.take() {
      self.disk = disk_space(&self.root);
      if self.msg.is_empty() {
        self.msg = format!("Scanned in {:.1} s", started.elapsed().as_secs_f64());
        let errors = scan.errors.load(SeqCst);
        if errors > 0 {
          let hint = if cfg!(target_os = "macos") { ": allow Full Disk Access" } else { "" };
          self.msg += &format!(", {errors} {} unreadable{hint}", plural(errors, "folder"));
        }
      }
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
      _ if !self.msg.is_empty() => self.msg.clone().yellow(),
      Some(t) => {
        let spin = SPINNER[(t.elapsed().as_millis() / 100) as usize % SPINNER.len()];
        format!("{spin} scanning {:.1} s", t.elapsed().as_secs_f64()).cyan()
      }
      None => match self.disk {
        Some((free, _)) => format!("{} free", fmt_size(free)).dim(),
        None => "".into(),
      },
    };

    let mut block = frame(BORDER)
      .title(left(BORDER, vec![path.into(), info.dim()]))
      .title_bottom(left(BORDER, vec![status]))
      .title_bottom(right(BORDER, hints(&HINTS)));
    if !version.is_empty() {
      block = block.title(right(BORDER, vec![version.into()]));
    }

    let inner = block.inner(area).inner(Margin::new(1, 0));
    f.render_widget(block, area);

    let h = (inner.height as usize).saturating_sub(1).max(1);
    self.page = h.saturating_sub(1).max(1);
    let pos = self.pos(&tree);
    if pos < self.offset {
      self.offset = pos;
    } else if pos >= self.offset + h {
      self.offset = pos + 1 - h;
    }

    self.draw_rows(f, &tree, inner, busy);
    let len = tree.nodes[self.cur].kids.len();
    if len > h {
      let mut state = ScrollbarState::new(len - h + 1).position(self.offset);
      let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(None)
        .thumb_symbol("┃")
        .thumb_style(Color::Reset);
      let rows = Rect { y: inner.y + 1, height: h as u16, ..area };
      f.render_stateful_widget(bar, rows, &mut state);
    }

    if let Some(targets) = &self.confirm {
      draw_confirm(f, &tree, targets);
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
      f.render_widget(Line::from(text).dim().centered(), area);
      return;
    }

    let arrow =
      |x: Sort, name: &str| if self.sort == x { format!("{name} ↓") } else { name.into() };
    let header = Row::new([
      Cell::from(""),
      Cell::from(Line::from(arrow(Sort::Size, "SIZE")).right_aligned()),
      Cell::from(""),
      Cell::from(Line::from("%").right_aligned()),
      Cell::from(Line::from(arrow(Sort::Items, "ITEMS")).right_aligned()),
      Cell::from(arrow(Sort::Name, "NAME")),
    ])
    .dim();

    let total = cur.size.max(1) as f64;
    let largest = cur.kids.iter().map(|&x| tree.nodes[x].size).max().unwrap_or(0).max(1) as f64;
    let rows = cur.kids.iter().skip(self.offset).take(area.height as usize).map(|&id| {
      let x = &tree.nodes[id];
      let marked = self.marks.contains(&id);
      let name = x.name.to_string_lossy();
      let name = match x.is_dir {
        true => Span::from(format!("{name}/")).blue().bold(),
        false => Span::from(name),
      };

      let name = if marked { name.yellow() } else { name };
      let note = match (x.other_fs, x.err) {
        (true, _) => "  other filesystem".dim(),
        (_, true) => "  no access".red(),
        _ => "".into(),
      };

      let items = if x.is_dir && !x.other_fs { fmt_count(x.items) } else { String::new() };
      let share = format!("{:.1}", x.size as f64 / total * 100.0);

      Row::new([
        Cell::from(if marked { "●".yellow() } else { " ".into() }),
        Cell::from(Line::from(fmt_size(x.size)).right_aligned()),
        Cell::from(bar(x.size as f64 / largest, 10).cyan()),
        Cell::from(Line::from(share).right_aligned().dim()),
        Cell::from(Line::from(items).right_aligned().dim()),
        Cell::from(Line::from(vec![name, note])),
      ])
    });

    let widths = [
      Constraint::Length(1),
      Constraint::Length(10),
      Constraint::Length(10),
      Constraint::Length(5),
      Constraint::Length(7),
      Constraint::Fill(1),
    ];
    // a background, not reverse video: bars and colors stay as they are; faint text would vanish
    let table = Table::new(rows, widths)
      .header(header)
      .row_highlight_style(Style::new().bg(Color::DarkGray).remove_modifier(Modifier::DIM));
    let sel = cur.kids.iter().position(|&x| x == self.sel).map(|x| x - self.offset);
    f.render_stateful_widget(table, area, &mut TableState::default().with_selected(sel));
  }
}

fn draw_confirm(f: &mut Frame, tree: &Tree, targets: &[usize]) {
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
    let name = if x.is_dir { name.blue().bold() } else { name.into() };
    lines.push(Line::from(vec![name, gap.into(), size.into()]));
  }

  if targets.len() > 8 {
    lines.push(Line::from(format!("… and {} more", targets.len() - 8)).dim());
  }

  lines.push(Line::from(""));
  lines.push(Line::from("This cannot be undone.").dim());

  let title = format!("Delete {n} {} · {}", plural(n, "item"), fmt_size(size));
  let block = frame(Color::Red)
    .title(left(Color::Red, vec![title.bold()]))
    .title_bottom(right(Color::Red, hints(&[("y", "yes"), ("n", "no")])))
    .padding(Padding::new(2, 2, 1, 0));
  let h = (lines.len() as u16 + 3).min(f.area().height);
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
          app.msg = "Deleting…".into();
          term.draw(|f| app.draw(f))?;
          app.delete(&targets);
        }
      }
    }
  })
}

// MARK: Helpers

/// A rounded box with titles in the default text color.
fn frame(border: Color) -> Block<'static> {
  Block::bordered()
    .border_type(BorderType::Rounded)
    .border_style(border)
    .title_style(Style::new().fg(Color::Reset))
}

/// A title on the left of a border: `╭─ text ──`.
fn left(border: Color, spans: Vec<Span<'static>>) -> Line<'static> {
  let mut line = vec![Span::styled("─ ", border)];
  line.extend(spans);
  line.push(" ".into());
  Line::from(line)
}

/// A title on the right of a border: `── text ─╮`.
fn right(border: Color, spans: Vec<Span<'static>>) -> Line<'static> {
  let mut line = vec![Span::raw(" ")];
  line.extend(spans);
  line.push(Span::styled(" ─", border));
  Line::from(line).right_aligned()
}

/// An area `w` by `h` in the middle of `area`.
fn centered(area: Rect, w: u16, h: u16) -> Rect {
  let [area] = Layout::horizontal([Constraint::Length(w)]).flex(Flex::Center).areas(area);
  let [area] = Layout::vertical([Constraint::Length(h)]).flex(Flex::Center).areas(area);
  area
}

/// Key hints joined by `|`: a letter key is lit inside its label (`quit`), other keys go before it.
fn hints(items: &[(&'static str, &'static str)]) -> Vec<Span<'static>> {
  let mut spans = vec![];
  for (i, &(key, label)) in items.iter().enumerate() {
    if i > 0 {
      spans.push(Span::styled(" | ", BORDER));
    }

    match label.find(key) {
      Some(at) if key.len() == 1 => {
        spans.extend([label[..at].dim(), key.cyan().bold(), label[at + 1..].dim()])
      }
      _ => spans.extend([key.cyan().bold(), format!(" {label}").dim()]),
    }
  }

  spans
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

fn fmt_size(bytes: u64) -> String {
  const UNITS: [&str; 5] = ["KiB", "MiB", "GiB", "TiB", "PiB"];
  if bytes < 1024 {
    return format!("{bytes} B");
  }

  let mut v = bytes as f64 / 1024.0;
  let mut i = 0;
  while v >= 1024.0 && i < UNITS.len() - 1 {
    v /= 1024.0;
    i += 1;
  }

  format!("{v:.1} {}", UNITS[i])
}

fn fmt_count(n: u64) -> String {
  match n {
    0..1_000 => n.to_string(),
    1_000..1_000_000 => format!("{:.1}k", n as f64 / 1e3),
    _ => format!("{:.1}M", n as f64 / 1e6),
  }
}

/// A bar `width` cells wide, filled to `ratio` in eighths of a cell.
fn bar(ratio: f64, width: usize) -> String {
  const PARTS: [char; 7] = ['▏', '▎', '▍', '▌', '▋', '▊', '▉'];
  let eighths = (ratio.clamp(0.0, 1.0) * (width * 8) as f64).round() as usize;
  let mut s = "█".repeat(eighths / 8);
  if !eighths.is_multiple_of(8) {
    s.push(PARTS[eighths % 8 - 1]);
  }

  format!("{s:<width$}")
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

  fn screen(app: &mut App) -> String {
    let mut term = Terminal::new(TestBackend::new(160, 12)).unwrap();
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
    assert!(dir.join("junk").exists());

    assert_eq!(press(&mut a, &[KeyCode::Char('d'), KeyCode::Char('y')]), Action::Delete);
    let targets = a.confirm.take().unwrap();
    a.delete(&targets);
    assert!(!dir.join("junk").exists());
    assert_eq!(names(&mut a), ["keep"]);

    let tree = a.scan.tree();
    assert_eq!(tree.nodes[0].items, 1);
    assert!(tree.nodes[0].size + 200_000 <= before);
    assert!(a.msg.starts_with("Deleted 1 item, freed"));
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

    let mut a = app(&dir);
    let text = screen(&mut a);
    assert!(text.contains("folder/"), "{text}");
    assert!(text.contains("SIZE ↓"), "{text}");
    assert!(text.contains(&format!("dudl v{} ─╮", env!("CARGO_PKG_VERSION"))), "{text}");
    assert!(text.contains("mark | delete | sort | rescan | quit ─╯"), "{text}");
    assert!(text.contains("Scanned in"), "{text}");

    press(&mut a, &[KeyCode::Char('d')]);
    let text = screen(&mut a);
    assert!(text.contains("─ Delete 1 item · "), "{text}");
    assert!(text.contains("yes | no ─╯"), "{text}");
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn formats_numbers() {
    for (bytes, want) in [(0, "0 B"), (1023, "1023 B"), (1536, "1.5 KiB"), (5 << 30, "5.0 GiB")] {
      assert_eq!(fmt_size(bytes), want);
    }

    for (n, want) in [(999, "999"), (1_500, "1.5k"), (2_300_000, "2.3M")] {
      assert_eq!(fmt_count(n), want);
    }

    assert_eq!(bar(0.5, 4), "██  ");
    assert_eq!(bar(1.0 / 16.0, 2), "▏ ");
  }
}
