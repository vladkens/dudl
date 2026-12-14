// Copyright (c) vladkens | MIT License | https://github.com/vladkens/dudl
//! Terminal UI: browse the tree by size while it is scanned, delete what takes space.

use std::borrow::Cow;
use std::ffi::{CStr, CString};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use std::{fs, thread};

use ratatui::Frame;
use ratatui::crossterm::event::{
  self, DisableMouseCapture, EnableMouseCapture, Event, KeyCode, KeyEvent, KeyEventKind,
  KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};
use ratatui::crossterm::execute;
use ratatui::layout::{Constraint, Flex, Layout, Margin, Position, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::symbols::border;
use ratatui::text::{Line, Span};
use ratatui::widgets::{
  Block, BorderType, Cell, Clear, Padding, Paragraph, Row, Scrollbar, ScrollbarOrientation,
  ScrollbarState, Table,
};

use crate::scan::{self, NONE, Node, Scan, Tree};
use crate::view::View;

type Res<T> = Result<T, Box<dyn std::error::Error>>;

// the colors of macmon: the terminal's own palette, so dudl follows its theme
pub(crate) const BORDER: Color = Color::DarkGray;
/// Secondary text: totals, separators, zeros.
const DIM: Color = Color::DarkGray;
pub(crate) const TEXT: Color = Color::Reset;
/// The key in a hint or a button; no value uses cyan.
const KEY: Color = Color::Cyan;
/// The selected row or button: one gray bar in the text color, faint and colored text included.
const SELECTED: Style = Style::new().fg(TEXT).bg(Color::DarkGray).remove_modifier(Modifier::DIM);
const FOLDER: Color = Color::Blue;
/// A value a row has none of: the items of a file, the size on another filesystem.
const DASH: &str = "–";
/// As in macmon: help first, then the keys used most; the rest is in the help window.
const HINTS: &[(&str, &str)] = &[("?", ""), ("q", "quit"), ("d", "delete"), ("s", "sort")];
/// The delete dialog's buttons; the first is selected when it opens.
const BUTTONS: [&str; 3] = ["Delete", "Trash", "No"];
/// The help window: keys and what they do; `e` is left out off macOS.
const KEYS: &[(&str, &str)] = &[
  ("↑↓ j k", "move"),
  ("PgUp PgDn", "move a page"),
  ("g G", "first, last"),
  ("→ l", "open a folder or view a file"),
  ("← h", "back"),
  ("d", "delete or Trash, after a confirmation"),
  ("i", "info panel: owner, permissions, dates"),
  ("esc", "close the panel or a window"),
  ("e", "show in Finder"),
  ("c", "copy the path"),
  ("s", "sort by size, name, items"),
  ("r", "rescan this folder"),
  ("q", "quit"),
  ("?", "this help"),
];
const MOUSE: &[(&str, &str)] = &[
  ("click", "a header sorts, a row selects"),
  ("click again", "opens the selected folder"),
  ("wheel", "moves the selection"),
];
/// Columns after the margin: ITEMS, AGE, %, SIZE, then NAME in the rest, one blank cell between
/// them; what decides is next to the name.
const WIDTHS: [u16; 4] = [7, 4, 5, 6];
/// Cells NAME keeps on a narrow terminal: AGE gives way first.
const NAME: u16 = 30;
const HOUR: i64 = 3600;
const DAY: i64 = 24 * HOUR;
/// The average Gregorian year, in seconds.
const YEAR: i64 = 31_556_952;
const MONTH: i64 = YEAR / 12;
/// Rows the selection moves for one step of the wheel.
const WHEEL: usize = 3;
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
      Sort::Size => kids.sort_by(|&a, &b| {
        n[b].size.cmp(&n[a].size).then_with(|| caseless(&n[a]).cmp(caseless(&n[b])))
      }),
      Sort::Name => kids.sort_by_cached_key(|&k| n[k].name.to_string_lossy().to_lowercase()),
      Sort::Items => kids.sort_by(|&a, &b| {
        let by = n[b].items.cmp(&n[a].items).then(n[b].size.cmp(&n[a].size));
        by.then_with(|| caseless(&n[a]).cmp(caseless(&n[b])))
      }),
    }

    tree.nodes[id].kids = kids;
  }
}

#[derive(Debug, PartialEq)]
enum Action {
  None,
  Quit,
  Trash,
  Delete,
  Reveal(PathBuf),
  Copy(PathBuf),
}

/// Where the last frame put what a click hits.
#[derive(Default)]
struct Hits {
  heads: Vec<(Sort, Rect)>,
  rows: Rect,
  /// The dialog's buttons, as in `BUTTONS`.
  buttons: [Rect; 3],
  /// The open help window.
  window: Rect,
}

/// The entry the info panel shows, with what was read of it when it was selected.
struct Info {
  id: usize,
  /// Permissions, owner, group and modification time, as label and value.
  lines: Vec<(&'static str, Span<'static>)>,
  /// Where a symlink points.
  target: Option<String>,
}

impl Info {
  fn read(tree: &Tree, root: &Path, id: usize) -> Self {
    let path = tree.path(root, id);
    let lines = match fs::symlink_metadata(&path) {
      Ok(meta) => vec![
        ("Permissions", text(fmt_mode(meta.mode()))),
        ("Owner", text(user_name(meta.uid()))),
        ("Group", text(group_name(meta.gid()))),
        ("Modified", text(fmt_time(meta.mtime()))),
      ],
      Err(e) => vec![("Error", warn(e.to_string()))],
    };

    let target = fs::read_link(&path).ok().map(|x| tilde(&x));
    Self { id, lines, target }
  }

  /// Label and value pairs after the path: the size, what was read, a folder's newest change.
  fn fields(&self, x: &Node) -> Vec<(&'static str, Span<'static>)> {
    let size = match x.is_dir {
      true => format!("{} · {} {}", fmt_size(x.size), fmt_count(x.items), plural(x.items, "item")),
      false => fmt_size(x.size),
    };

    let mut out = vec![("Size", text(size))];
    out.extend(self.lines.iter().cloned());
    if x.is_dir {
      out.push(("Newest inside", text(fmt_time(x.mtime))));
    }

    out
  }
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
  /// The entry the delete dialog asks about.
  confirm: Option<usize>,
  /// The dialog's selected button, in `BUTTONS`.
  button: usize,
  msg: Span<'static>,
  /// Free and total bytes of the filesystem.
  disk: Option<(u64, u64)>,
  /// When the running scan started.
  started: Option<Instant>,
  /// How long the last scan took.
  took: Option<Duration>,
  hits: Hits,
  /// The info panel under the list, while it is open; it follows the selection.
  info: Option<Info>,
  /// The help window is open.
  help: bool,
  /// The file open in the viewer, over the list.
  view: Option<View>,
}

impl App {
  fn new(root: PathBuf, scan: Arc<Scan>) -> Self {
    let disk = disk_space(&root);
    let (confirm, button, msg, started, took) =
      (None, 0, Span::default(), Some(Instant::now()), None);
    let (cur, sel, top, offset, page, sort, hits, info, help) =
      (0, NONE, true, 0, 10, Sort::Size, Hits::default(), None, false);
    Self {
      root,
      scan,
      cur,
      sel,
      top,
      offset,
      page,
      sort,
      confirm,
      button,
      msg,
      disk,
      started,
      took,
      hits,
      info,
      help,
      view: None,
    }
  }

  /// Sorts the current folder, which the scan keeps changing, and keeps the selection in it.
  fn refresh(&mut self, tree: &mut Tree) {
    self.sort.apply(tree, self.cur);
    let kids = &tree.nodes[self.cur].kids;
    if self.top || !kids.contains(&self.sel) {
      self.sel = kids.first().copied().unwrap_or(NONE);
    }
  }

  fn pos(&self, tree: &Tree) -> usize {
    tree.nodes[self.cur].kids.iter().position(|&x| x == self.sel).unwrap_or(0)
  }

  /// The selected entry, or the current folder when it is empty.
  fn picked(&self) -> usize {
    if self.sel == NONE { self.cur } else { self.sel }
  }

  fn target(&self, tree: &Tree) -> PathBuf {
    tree.path(&self.root, self.picked())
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

    // one key does one thing everywhere: q quits from a window too, Esc closes it
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    if code == KeyCode::Char('q') || code == KeyCode::Char('c') && ctrl {
      return Action::Quit;
    }

    if let Some(view) = &mut self.view {
      if view.handle_key(code) {
        self.view = None;
      }

      return Action::None;
    }

    if self.confirm.is_some() {
      match code {
        KeyCode::Char('y') => return Action::Delete,
        KeyCode::Enter => return self.press(self.button),
        KeyCode::Char('n') | KeyCode::Esc => self.confirm = None,
        KeyCode::Left | KeyCode::Char('h') => self.button = self.button.saturating_sub(1),
        KeyCode::Right | KeyCode::Char('l') => {
          self.button = (self.button + 1).min(BUTTONS.len() - 1)
        }
        _ => {}
      }

      return Action::None;
    }

    if self.help {
      if let KeyCode::Char('?') | KeyCode::Esc = code {
        self.help = false;
      }

      return Action::None;
    }

    let scan = self.scan.clone();
    let mut tree = scan.tree();
    self.refresh(&mut tree);
    self.msg = Span::default();

    let pos = self.pos(&tree);
    match code {
      KeyCode::Up | KeyCode::Char('k') => self.select(&tree, pos.saturating_sub(1)),
      KeyCode::Down | KeyCode::Char('j') => self.select(&tree, pos + 1),
      KeyCode::PageUp => self.select(&tree, pos.saturating_sub(self.page)),
      KeyCode::PageDown => self.select(&tree, pos + self.page),
      KeyCode::Char('g') => self.select(&tree, 0),
      KeyCode::Char('G') => self.select(&tree, usize::MAX),
      KeyCode::Right | KeyCode::Char('l') => self.open(&mut tree),
      KeyCode::Left | KeyCode::Char('h') => self.back(&tree),
      KeyCode::Esc => self.info = None,
      KeyCode::Char('d') => self.ask_delete(&tree),
      KeyCode::Char('i') if self.info.is_some() => self.info = None,
      KeyCode::Char('i') => self.info = Some(Info::read(&tree, &self.root, self.picked())),
      KeyCode::Char('?') => self.help = true,
      KeyCode::Char('e') if cfg!(target_os = "macos") => return Action::Reveal(self.target(&tree)),
      KeyCode::Char('c') => {
        self.msg = faint("Copied");
        return Action::Copy(self.target(&tree));
      }
      KeyCode::Char('s') => self.sort = self.sort.next(),
      KeyCode::Char('r') => self.rescan(&mut tree),
      _ => {}
    }

    Action::None
  }

  /// A click on a header sorts by it, on a row selects it, on the selected row opens it; the
  /// wheel moves the selection, or scrolls the viewer; in the dialog a click presses a button,
  /// outside the help window it closes it.
  fn handle_mouse(&mut self, m: MouseEvent) -> Action {
    let at = Position::new(m.column, m.row);
    let wheel = match m.kind {
      MouseEventKind::ScrollUp => -(WHEEL as isize),
      MouseEventKind::ScrollDown => WHEEL as isize,
      MouseEventKind::Down(MouseButton::Left) => 0,
      _ => return Action::None,
    };

    if let Some(view) = &mut self.view {
      view.scroll(wheel);
      return Action::None;
    }

    if self.confirm.is_some() {
      return match self.hits.buttons.iter().position(|x| x.contains(at)) {
        Some(i) if wheel == 0 => self.press(i),
        _ => Action::None,
      };
    }

    if self.help {
      if wheel == 0 && !self.hits.window.contains(at) {
        self.help = false;
      }

      return Action::None;
    }

    let scan = self.scan.clone();
    let mut tree = scan.tree();
    self.refresh(&mut tree);
    self.msg = Span::default();

    let pos = self.pos(&tree);
    if wheel != 0 {
      self.select(&tree, pos.saturating_add_signed(wheel));
    } else if let Some(&(sort, _)) = self.hits.heads.iter().find(|(_, x)| x.contains(at)) {
      self.sort = sort;
    } else if self.hits.rows.contains(at) {
      let i = self.offset + usize::from(at.y - self.hits.rows.y);
      match tree.nodes[self.cur].kids.get(i) {
        Some(&x) if x == self.sel => self.open(&mut tree),
        Some(_) => self.select(&tree, i),
        None => {}
      }
    }

    Action::None
  }

  /// Opens the selected folder in the list, or a file in the viewer.
  fn open(&mut self, tree: &mut Tree) {
    let Some(x) = tree.nodes.get(self.sel) else { return };
    if !x.is_dir {
      match View::open(&tree.path(&self.root, self.sel)) {
        Ok(view) => self.view = Some(view),
        Err(e) => self.msg = warn(format!("Cannot open {}: {e}", label(x))),
      }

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
    self.refresh(tree);
  }

  fn back(&mut self, tree: &Tree) {
    let parent = tree.nodes[self.cur].parent;
    if parent != NONE {
      (self.cur, self.sel, self.top) = (parent, self.cur, false);
    }
  }

  fn ask_delete(&mut self, tree: &Tree) {
    if tree.nodes.get(self.sel).is_some_and(|x| !x.other_fs) {
      (self.confirm, self.button) = (Some(self.sel), 0);
    }
  }

  /// What button `i` of the dialog does: Delete, Trash or No.
  fn press(&mut self, i: usize) -> Action {
    match i {
      0 => Action::Delete,
      1 => Action::Trash,
      _ => {
        self.confirm = None;
        Action::None
      }
    }
  }

  /// The info panel reads its entry again on the next frame.
  fn reread(&mut self) {
    if let Some(x) = &mut self.info {
      x.id = NONE;
    }
  }

  fn rescan(&mut self, tree: &mut Tree) {
    self.top = true;
    self.reread();
    let path = tree.path(&self.root, self.cur);
    match self.scan.rescan(tree, self.cur, path) {
      Ok(()) => _ = self.started.get_or_insert_with(Instant::now),
      Err(e) => self.msg = warn(format!("Cannot rescan: {e}")),
    }
  }

  /// Moves entry `id` to the Trash, or deletes it for good.
  fn delete(&mut self, id: usize, trash: bool) {
    let scan = self.scan.clone();
    let (path, name, is_dir) = {
      let tree = scan.tree();
      (tree.path(&self.root, id), label(&tree.nodes[id]), tree.nodes[id].is_dir)
    };

    let fail = |e: io::Error| match trash {
      true => warn(format!("Cannot move {name} to the Trash: {e}")),
      false => warn(format!("Cannot delete {name}: {e}")),
    };

    if is_dir && let Err(e) = scan::one_fs(&path) {
      self.msg = fail(e);
      return;
    }

    // without the lock, so the scan goes on while a big folder is removed; a symlink goes itself
    let res = match trash {
      true => crate::trash::trash(&path).map(Some),
      false => {
        if is_dir { fs::remove_dir_all(&path) } else { fs::remove_file(&path) }.map(|()| None)
      }
    };

    let mut tree = scan.tree();
    match res {
      Ok(to) => {
        let (before, parent) = (tree.nodes[0].size, tree.nodes[id].parent);
        let at = tree.nodes[self.cur].kids.iter().position(|&x| x == id);
        self.msg = match to {
          // one rename: the bytes stay on the disk, and in the tree when the Trash is in it
          Some(to) => {
            scan.moved(&mut tree, &self.root, id, &to);
            if scan.busy() {
              self.started.get_or_insert_with(Instant::now);
            }

            faint(format!("Moved {name} to {}", tilde(to.parent().unwrap_or(&to))))
          }
          // less than the entry's size when a hard link to a file in it stays elsewhere
          None => {
            tree.detach(id);
            let freed = before.saturating_sub(tree.nodes[0].size);
            faint(format!("Deleted {name}, freed {}", fmt_size(freed)))
          }
        };

        tree.retime(parent, path.parent().unwrap_or(&path));

        // the next entry takes its place, so the list stays where it was; sorted first, as the
        // bytes of a hard link can move to another entry
        if let Some(at) = at {
          self.sort.apply(&mut tree, self.cur);
          self.select(&tree, at);
        }
      }
      Err(e) => {
        self.msg = fail(e);

        // a folder may be half deleted: scan what is left; a failed rename moved nothing
        if is_dir && !trash && scan.rescan(&mut tree, id, path).is_ok() {
          self.started.get_or_insert_with(Instant::now);
        }
      }
    }

    self.disk = disk_space(&self.root);
    self.reread();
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

    if let Some(view) = &mut self.view {
      view.draw(f);
      return;
    }

    let area = f.area();
    let width = area.width as usize;

    // top left what stays while one moves: the free space and the scan, or a message; `dudl vX`
    // top right, as in macmon. The version gives way first, then the free space, so the scan time
    // stays whole
    let scan = match self.started {
      Some(t) => {
        let spin = SPINNER[(t.elapsed().as_millis() / 100) as usize % SPINNER.len()];
        dim(format!("{spin} scanning {:.1} s", t.elapsed().as_secs_f64()))
      }
      None => dim(format!("scan {:.1} s", self.took.unwrap_or_default().as_secs_f64())),
    };

    let mut top = match self.disk {
      _ if !self.msg.content.is_empty() => vec![self.msg.clone()],
      Some((free, total)) => {
        vec![
          text(format!("{} free", fmt_size(free))),
          dim(format!(" of {} · ", fmt_size(total))),
          scan,
        ]
      }
      None => vec![scan],
    };

    let version = format!("{} v{}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
    let need = 8 + top.iter().map(Span::width).sum::<usize>();
    let version = if need + version.chars().count() <= width { version } else { String::new() };
    let room = width.saturating_sub(8 + version.chars().count());
    if top.iter().map(Span::width).sum::<usize>() > room {
      top = top.split_off(top.len() - 1);
    }

    // bottom left the folder with its totals, where the eye is in a terminal: the totals give way
    // to the hints, then the path keeps its end, as `── path ─ hints ──`
    let hints = hints(HINTS);
    let low = width.saturating_sub(9 + hints.iter().map(Span::width).sum::<usize>());
    let cur = &tree.nodes[self.cur];
    let path = tilde(&tree.path(&self.root, self.cur));
    let items = plural(cur.items, "item");
    let totals = format!(" · {} · {} {items}", fmt_size(cur.size), fmt_count(cur.items));
    let here = match path.chars().count() + totals.chars().count() <= low {
      true => vec![text(path), dim(totals)],
      false => vec![text(shorten(&path, low))],
    };

    let mut block = rule().title_bottom(right(hints));
    if room >= 8 {
      block = block.title(left(fit(top, room)));
    }

    if low >= 8 {
      block = block.title_bottom(left(here));
    }

    if !version.is_empty() {
      block = block.title(right(vec![text(version)]));
    }

    let inner = block.inner(area);
    f.render_widget(block, area);

    // the info panel follows the selection under the list, when the list keeps 5 rows
    let panel = panel_height(area.width);
    let panel = if self.info.is_some() && inner.height >= panel + 6 { panel } else { 0 };
    let id = self.picked();
    if panel > 0 && self.info.as_ref().is_some_and(|x| x.id != id) {
      self.info = Some(Info::read(&tree, &self.root, id));
    }

    let inner = Rect { height: inner.height - panel, ..inner };

    let h = (inner.height as usize).saturating_sub(1).max(1);
    self.page = h.saturating_sub(1).max(1);
    let pos = self.pos(&tree);
    if pos < self.offset {
      self.offset = pos;
    } else if pos >= self.offset + h {
      self.offset = pos + 1 - h;
    }

    // the columns between the blank sides, the rows from edge to edge
    let rows = Rect { y: inner.y + 1, height: h as u16, ..area };
    let panel = Rect { y: inner.bottom(), height: panel, ..area };
    self.hits = Hits { rows, ..Hits::default() };
    self.draw_rows(f, &tree, inner, busy);
    let kids = &tree.nodes[self.cur].kids;
    if let Some(at) =
      kids.iter().position(|&x| x == self.sel).and_then(|x| x.checked_sub(self.offset))
      && at < h
    {
      // from edge to edge, so the row reads as one bar
      let row = Rect { y: inner.y + 1 + at as u16, height: 1, ..area };
      f.buffer_mut().set_style(row, SELECTED);
    }

    // over the right border: the thumb alone
    if kids.len() > h && h >= 3 {
      let mut state = ScrollbarState::new(kids.len() - h + 1).position(self.offset);
      let bar = Scrollbar::new(ScrollbarOrientation::VerticalRight)
        .begin_symbol(None)
        .end_symbol(None)
        .track_symbol(None)
        .thumb_symbol("┃")
        .style(BORDER)
        .thumb_style(TEXT);
      let rows = Rect { y: inner.y + 1, height: h as u16, ..area };
      f.render_stateful_widget(bar, rows, &mut state);
    }

    if !panel.is_empty()
      && let Some(info) = &self.info
    {
      draw_panel(f, &tree, &self.root, info, panel);
    }

    // windows over the list and the panel
    if let Some(id) = self.confirm {
      self.hits.buttons = draw_confirm(f, &tree, &self.root, id, self.button);
    }

    if self.help {
      self.hits.window = draw_help(f);
    }
  }

  fn draw_rows(&mut self, f: &mut Frame, tree: &Tree, area: Rect, busy: bool) {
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

    let age = WIDTHS.iter().map(|w| w + 1).sum::<u16>() + NAME <= area.width;
    // bold; the sorted column in the text color with its order, the others dim
    let head = |x: Option<Sort>, name: &str| {
      let (color, name) = match x {
        Some(Sort::Name) if self.sort == Sort::Name => (TEXT, format!("{name} ↑")),
        Some(x) if self.sort == x => (TEXT, format!("{name} ↓")),
        _ => (DIM, name.into()),
      };

      Span::styled(name, Style::new().fg(color).add_modifier(Modifier::BOLD))
    };

    let header = [
      Cell::from(Line::from(head(Some(Sort::Items), "ITEMS")).right_aligned()),
      Cell::from(Line::from(head(None, "AGE")).right_aligned()),
      Cell::from(Line::from(head(None, "%")).right_aligned()),
      Cell::from(Line::from(head(Some(Sort::Size), "SIZE")).right_aligned()),
      Cell::from(head(Some(Sort::Name), "NAME")),
    ];

    let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |x| x.as_secs() as i64);
    let total = cur.size.max(1) as f64;
    let rows = cur.kids.iter().skip(self.offset).take(area.height as usize).map(|&id| {
      let x = &tree.nodes[id];
      let share = x.size as f64 / total;
      let (size, pct) = match x.size {
        _ if x.other_fs => (dim(DASH), dim(DASH)),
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
        _ if !x.is_dir || x.other_fs => dim(DASH),
        0 => dim("0"),
        n => text(fmt_count(n)),
      };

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

      let when = if x.other_fs { dim(DASH) } else { dim(fmt_age(x.mtime, now)) };
      let name = if x.is_dir { Span::styled(label(x), FOLDER) } else { text(label(x)) };
      Row::new(shown(
        [
          Cell::from(Line::from(items).right_aligned()),
          Cell::from(Line::from(when).right_aligned()),
          Cell::from(Line::from(pct).right_aligned()),
          Cell::from(Line::from(size).right_aligned()),
          Cell::from(Line::from(vec![name, note])),
        ],
        age,
      ))
    });

    let widths: Vec<_> =
      shown(WIDTHS, age).map(Constraint::Length).chain([Constraint::Fill(1)]).collect();
    let cols = Layout::horizontal(&widths).spacing(1).split(Rect { height: 1, ..area });
    let sorts = [Some(Sort::Items), None, Some(Sort::Size), Some(Sort::Size), Some(Sort::Name)];
    let heads = shown(sorts, age).zip(cols.iter()).filter_map(|(x, &r)| Some((x?, r)));
    self.hits.heads = heads.collect();
    f.render_widget(Table::new(rows, widths).header(Row::new(shown(header, age))), area);
  }
}

/// `cols` without AGE, the second, when it gave way to the name.
fn shown<T>(cols: impl IntoIterator<Item = T>, age: bool) -> impl Iterator<Item = T> {
  cols.into_iter().enumerate().filter(move |x| age || x.0 != 1).map(|x| x.1)
}

/// Rows of the info panel: the divider, the path, then up to 6 fields, two to a row when the
/// panel is wide enough; the same for every entry, so the list doesn't jump.
fn panel_height(width: u16) -> u16 {
  let cols = if width >= 64 { 2 } else { 1 };
  2 + 6u16.div_ceil(cols)
}

/// The info panel in `area`, across the screen: a line as the ones above and below with the
/// entry's name, the path, then labels and values.
fn draw_panel(f: &mut Frame, tree: &Tree, root: &Path, info: &Info, area: Rect) {
  let x = &tree.nodes[info.id];
  let w = usize::from(area.width);
  f.buffer_mut().set_string(area.x, area.y, "─".repeat(w), BORDER);
  let name = shorten_end(&label(x), w.saturating_sub(8));
  let title = Rect { x: area.x + 1, width: area.width.saturating_sub(2), height: 1, ..area };
  f.render_widget(left(vec![heading(name)]), title);
  f.render_widget(right(hints(&[("esc", "close")])), title);

  // the margins of the list, labels as wide as `Newest inside` and a blank
  let body = Rect { y: area.y + 1, height: area.height - 1, ..area }.inner(Margin::new(1, 0));
  let fields = info.fields(x);
  let cols = if area.width >= 64 { 2 } else { 1 };
  let col = usize::from(body.width) / cols;
  // a symlink's target after its path, as in the list
  let mut path = tilde(&tree.path(root, info.id));
  if let Some(target) = &info.target {
    path = format!("{path} → {target}");
  }

  let path = shorten(&path, usize::from(body.width).saturating_sub(14));
  let mut lines = vec![Line::from(vec![faint(format!("{:<14}", "Path")), text(path)])];
  for row in fields.chunks(cols) {
    let mut spans = vec![];
    for (k, v) in row {
      let (value, w) = (shorten(&v.content, col.saturating_sub(15)), col.saturating_sub(14));
      let value = format!("{value:<w$}");
      spans.extend([faint(format!("{k:<14}")), Span::styled(value, v.style)]);
    }

    lines.push(Line::from(spans));
  }

  f.render_widget(Paragraph::new(lines), body);
}

/// The help window (`?`): the keys, then the mouse. Returns where it is.
fn draw_help(f: &mut Frame) -> Rect {
  let keys = KEYS.iter().filter(|x| x.0 != "e" || cfg!(target_os = "macos"));
  let mut lines: Vec<_> =
    keys.map(|&(k, what)| Line::from(vec![key(format!("{k:<12}")), text(what)])).collect();
  lines.push(Line::default());
  lines
    .extend(MOUSE.iter().map(|&(k, what)| Line::from(vec![faint(format!("{k:<12}")), text(what)])));

  let w = 50.min(f.area().width.saturating_sub(4));
  let block = frame()
    .title(left(vec![heading("Keys")]))
    .title_bottom(right(hints(&[("esc", "close")])))
    .padding(Padding::new(2, 2, 1, 1));
  let area = centered(f.area(), w, (lines.len() as u16 + 4).min(f.area().height));
  f.render_widget(Clear, area);
  f.render_widget(Paragraph::new(lines).block(block), area);
  area
}

/// The dialog before a delete, as macmon's popups: the entry, its path and size, what the
/// selected button does, the buttons. Returns where the buttons are.
fn draw_confirm(f: &mut Frame, tree: &Tree, root: &Path, id: usize, button: usize) -> [Rect; 3] {
  let x = &tree.nodes[id];
  let size = fmt_size(x.size);
  let w = 60.min(f.area().width.saturating_sub(4));
  let room = usize::from(w).saturating_sub(6);
  let does = ["This cannot be undone", "The Trash can give it back", "Nothing changes"];
  let what = match x.is_dir {
    true => format!("{} {} inside. {}", fmt_count(x.items), plural(x.items, "item"), does[button]),
    false => does[button].into(),
  };

  let lines =
    vec![Line::from(text(shorten(&tilde(&tree.path(root, id)), room))), Line::from(dim(what))];

  // `─ Remove ` and `? ` on the left, ` size ─` on the right, a dash between, the corners
  let name = shorten_end(&label(x), usize::from(w).saturating_sub(16 + size.len()));
  let block = frame()
    .title(left(vec![heading(format!("Remove {name}?"))]))
    .title(right(vec![text(size)]))
    .padding(Padding::new(2, 2, 1, 1));
  let area = centered(f.area(), w, 8.min(f.area().height));
  let inner = block.inner(area);
  f.render_widget(Clear, area);
  f.render_widget(block, area);
  f.render_widget(Paragraph::new(lines), inner);

  // centred below a blank row, 3 apart; the selected button a gray bar, the others with dim
  // brackets, No's letter a key
  let y = inner.y + 3;
  let wide = BUTTONS.iter().map(|x| x.len() as u16 + 7).sum::<u16>() - 3;
  let mut at = inner.x + inner.width.saturating_sub(wide) / 2;
  let mut rects = [Rect::default(); 3];
  for (i, label) in BUTTONS.into_iter().enumerate() {
    let line = match i {
      _ if i == button => Line::from(Span::styled(format!("[ {label} ]"), SELECTED)),
      2 => Line::from(vec![dim("[ "), key(&label[..1]), faint(&label[1..]), dim(" ]")]),
      _ => Line::from(vec![dim("[ "), faint(label), dim(" ]")]),
    };

    rects[i] = Rect::new(at, y, label.len() as u16 + 4, 1).intersection(inner);
    f.render_widget(line, rects[i]);
    at += label.len() as u16 + 7;
  }

  rects
}

pub fn run(root: PathBuf) -> Res<()> {
  let scan = Scan::new(&root)?;
  ratatui::run(|term| {
    let _mouse = Mouse::capture()?;
    let mut app = App::new(root, scan);
    loop {
      term.draw(|f| app.draw(f))?;
      // short while the viewer colors what a jump brought on screen
      let wait = match () {
        _ if app.view.as_ref().is_some_and(View::busy) => 1,
        _ if app.started.is_some() => 100,
        _ => 60_000,
      };

      if !event::poll(Duration::from_millis(wait))? {
        continue;
      }

      let action = match event::read()? {
        Event::Key(key) if key.kind == KeyEventKind::Press => app.handle_key(key),
        Event::Mouse(m) => app.handle_mouse(m),
        _ => continue,
      };

      match action {
        Action::None => {}
        Action::Quit => return Ok(()),
        Action::Trash | Action::Delete => {
          let Some(id) = app.confirm.take() else { continue };
          let trash = action == Action::Trash;
          app.msg = faint(if trash { "Moving to the Trash…" } else { "Deleting…" });
          term.draw(|f| app.draw(f))?;
          app.delete(id, trash);
        }
        Action::Reveal(path) => reveal(&path),
        Action::Copy(path) => copy(&path.to_string_lossy()),
      }
    }
  })
}

/// Shows `path` selected in Finder. Spawned without stdio and reaped on a thread, so the UI never
/// waits and no zombie stays.
fn reveal(path: &Path) {
  let mut open = Command::new("/usr/bin/open");
  open.arg("-R").arg(path).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
  if let Ok(mut child) = open.spawn() {
    thread::spawn(move || child.wait());
  }
}

/// Puts `text` on the clipboard with pbcopy, written and reaped on a thread as in `reveal`.
/// pbcopy reads its input in the locale's encoding, so the UTF-8 text gets a UTF-8 locale.
#[cfg(target_os = "macos")]
fn copy(text: &str) {
  let mut pbcopy = Command::new("/usr/bin/pbcopy");
  pbcopy.env("LC_ALL", "en_US.UTF-8").stdin(Stdio::piped());
  pbcopy.stdout(Stdio::null()).stderr(Stdio::null());
  if let Ok(mut child) = pbcopy.spawn() {
    let (stdin, text) = (child.stdin.take(), text.to_string());
    thread::spawn(move || {
      // closing stdin ends pbcopy's input
      stdin.map(|mut x| x.write_all(text.as_bytes()));
      child.wait()
    });
  }
}

/// Puts `text` on the clipboard through the terminal (OSC 52), which works over ssh too in the
/// terminals that support it.
#[cfg(not(target_os = "macos"))]
fn copy(text: &str) {
  let mut out = io::stdout();
  _ = write!(out, "\x1b]52;c;{}\x07", base64(text.as_bytes())).and_then(|_| out.flush());
}

#[cfg(not(target_os = "macos"))]
fn base64(data: &[u8]) -> String {
  const ABC: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
  let mut out = String::new();
  for chunk in data.chunks(3) {
    let n = chunk.iter().enumerate().fold(0, |n, (i, &b)| n | u32::from(b) << (16 - 8 * i));
    for i in 0..4 {
      out.push(if i <= chunk.len() { ABC[(n >> (18 - 6 * i) & 63) as usize] as char } else { '=' });
    }
  }

  out
}

/// Clicks and the wheel go to dudl while it lives, instead of selecting text in the terminal.
struct Mouse;

impl Mouse {
  fn capture() -> io::Result<Self> {
    execute!(io::stdout(), EnableMouseCapture)?;
    Ok(Self)
  }
}

impl Drop for Mouse {
  fn drop(&mut self) {
    _ = execute!(io::stdout(), DisableMouseCapture);
  }
}

// MARK: Helpers

/// A rounded box with titles in the default text color.
pub(crate) fn frame() -> Block<'static> {
  Block::bordered()
    .border_type(BorderType::Rounded)
    .border_style(BORDER)
    .title_style(Style::new().fg(TEXT))
}

/// The screen: a line above and one below with the titles on them, blank sides, so the rows get
/// the width; titles sit as on a box.
pub(crate) fn rule() -> Block<'static> {
  let (line, side) = ("─", " ");
  frame().border_set(border::Set {
    top_left: line,
    top_right: line,
    bottom_left: line,
    bottom_right: line,
    vertical_left: side,
    vertical_right: side,
    ..border::ROUNDED
  })
}

/// A title on the left of a border: `╭─ text ──`.
pub(crate) fn left(spans: Vec<Span<'static>>) -> Line<'static> {
  let mut line = vec![Span::styled("─ ", BORDER)];
  line.extend(spans);
  line.push(" ".into());
  Line::from(line)
}

/// A title on the right of a border: `── text ─╮`.
pub(crate) fn right(spans: Vec<Span<'static>>) -> Line<'static> {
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
/// before it, a key without a label stands alone (`?`).
pub(crate) fn hints(items: &[(&'static str, &'static str)]) -> Vec<Span<'static>> {
  let mut spans = vec![];
  for (i, &(k, label)) in items.iter().enumerate() {
    if i > 0 {
      spans.push(dim(" | "));
    }

    match label.find(k) {
      _ if label.is_empty() => spans.push(key(k)),
      Some(at) if k.len() == 1 => {
        spans.extend([faint(&label[..at]), key(k), faint(&label[at + 1..])])
      }
      _ => spans.extend([key(k), faint(format!(" {label}"))]),
    }
  }

  spans
}

// MARK: Theme

pub(crate) fn text(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, TEXT)
}

pub(crate) fn dim(x: impl Into<Cow<'static, str>>) -> Span<'static> {
  Span::styled(x, DIM)
}

/// The text color made faint, which reads the same in light and dark themes: labels, status.
pub(crate) fn faint(x: impl Into<Cow<'static, str>>) -> Span<'static> {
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

/// `spans` in at most `room` cells: the one that doesn't fit ends in `…`, the rest is left out.
fn fit(spans: Vec<Span<'static>>, room: usize) -> Vec<Span<'static>> {
  let mut left = room;
  let mut out = vec![];
  for x in spans {
    let n = x.content.chars().count();
    if n > left {
      out.push(Span::styled(shorten_end(&x.content, left), x.style));
      break;
    }

    left -= n;
    out.push(x);
  }

  out
}

/// A name's bytes without case, for ties: ASCII only, so a sort allocates nothing.
fn caseless(x: &Node) -> impl Iterator<Item = u8> + '_ {
  x.name.as_encoded_bytes().iter().map(u8::to_ascii_lowercase)
}

/// The end of `text` in at most `room` chars: the end of a path matters more than its start.
pub(crate) fn shorten(text: &str, room: usize) -> String {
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

/// The name of group `gid`, or the number when it has none.
fn group_name(gid: u32) -> String {
  let mut buf = vec![0; 16 * 1024];
  // SAFETY: group is plain data, all zeros is a valid value
  let mut gr: libc::group = unsafe { std::mem::zeroed() };
  let mut found = std::ptr::null_mut();
  // SAFETY: the pointers are valid for the call and `buf.len()` is the size of `buf`
  let rc = unsafe { libc::getgrgid_r(gid, &mut gr, buf.as_mut_ptr(), buf.len(), &mut found) };
  if rc != 0 || found.is_null() {
    return gid.to_string();
  }

  // SAFETY: on success the name is a NUL-terminated string in `buf`
  unsafe { CStr::from_ptr(gr.gr_name) }.to_string_lossy().into_owned()
}

/// The name of user `uid`, or the number when it has none.
fn user_name(uid: u32) -> String {
  let mut buf = vec![0; 16 * 1024];
  // SAFETY: passwd is plain data, all zeros is a valid value
  let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
  let mut found = std::ptr::null_mut();
  // SAFETY: the pointers are valid for the call and `buf.len()` is the size of `buf`
  let rc = unsafe { libc::getpwuid_r(uid, &mut pw, buf.as_mut_ptr(), buf.len(), &mut found) };
  if rc != 0 || found.is_null() {
    return uid.to_string();
  }

  // SAFETY: on success the name is a NUL-terminated string in `buf`
  unsafe { CStr::from_ptr(pw.pw_name) }.to_string_lossy().into_owned()
}

/// The name of an entry, a folder with `/` after it.
fn label(x: &Node) -> String {
  let name = x.name.to_string_lossy();
  if x.is_dir { format!("{name}/") } else { name.into_owned() }
}

pub(crate) fn tilde(path: &Path) -> String {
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
pub(crate) fn fmt_size(bytes: u64) -> String {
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

/// Type and permissions as `ls -l` shows them: `drwxr-xr-x`, `lrwxr-xr-x`; setuid, setgid and
/// sticky turn the x into `s` or `t`, or `S` or `T` without it.
fn fmt_mode(mode: u32) -> String {
  let mode = mode as libc::mode_t;
  let kind = match mode & libc::S_IFMT {
    libc::S_IFDIR => 'd',
    libc::S_IFLNK => 'l',
    libc::S_IFCHR => 'c',
    libc::S_IFBLK => 'b',
    libc::S_IFIFO => 'p',
    libc::S_IFSOCK => 's',
    _ => '-',
  };

  let mut out = String::from(kind);
  for (shift, bit, on) in
    [(6, libc::S_ISUID, 's'), (3, libc::S_ISGID, 's'), (0, libc::S_ISVTX, 't')]
  {
    let rwx = mode >> shift;
    out.push(if rwx & 4 != 0 { 'r' } else { '-' });
    out.push(if rwx & 2 != 0 { 'w' } else { '-' });
    out.push(match (rwx & 1 != 0, mode & bit != 0) {
      (true, true) => on,
      (false, true) => on.to_ascii_uppercase(),
      (true, false) => 'x',
      (false, false) => '-',
    });
  }

  out
}

/// How long before `now` time `t` was, in at most 4 cells: `now` under an hour and for a time
/// ahead, then `5h`, `12d`, `11mo`, `3y`.
fn fmt_age(t: i64, now: i64) -> String {
  match now.saturating_sub(t) {
    x if x < HOUR => "now".into(),
    x if x < DAY => format!("{}h", x / HOUR),
    x if x < 2 * MONTH => format!("{}d", x / DAY),
    x if x < 2 * YEAR => format!("{}mo", x / MONTH),
    x => format!("{}y", x / YEAR),
  }
}

/// Time `t` in local time to the minute: `2026-12-07 19:24`.
fn fmt_time(t: i64) -> String {
  // SAFETY: tm is plain data, all zeros is a valid value
  let mut tm: libc::tm = unsafe { std::mem::zeroed() };
  // SAFETY: both pointers are valid for the call
  unsafe { libc::localtime_r(&t, &mut tm) };
  let (year, mon, day) = (tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday);
  format!("{year}-{mon:02}-{day:02} {:02}:{:02}", tm.tm_hour, tm.tm_min)
}

#[cfg(test)]
mod tests {
  use std::os::unix::fs::{MetadataExt, PermissionsExt};

  use ratatui::Terminal;
  use ratatui::backend::TestBackend;

  use super::*;
  use crate::scan::tests::{scan, set_mtime, tmp};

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

  fn click(app: &mut App, kind: MouseEventKind, at: Position) -> Action {
    let modifiers = KeyModifiers::NONE;
    app.handle_mouse(MouseEvent { kind, column: at.x, row: at.y, modifiers })
  }

  /// Seconds since the epoch of a local time, so a test holds in any time zone.
  fn local(year: i32, mon: i32, day: i32, hour: i32, min: i32) -> i64 {
    // SAFETY: tm is plain data, all zeros is a valid value
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    (tm.tm_year, tm.tm_mon, tm.tm_mday, tm.tm_hour, tm.tm_min) =
      (year - 1900, mon - 1, day, hour, min);
    tm.tm_isdst = -1;
    // SAFETY: `tm` is a valid place to read and write
    unsafe { libc::mktime(&mut tm) }
  }

  fn screen(app: &mut App, width: u16) -> String {
    screen_of(app, width, 12)
  }

  fn screen_of(app: &mut App, width: u16, height: u16) -> String {
    let mut term = Terminal::new(TestBackend::new(width, height)).unwrap();
    term.draw(|f| app.draw(f)).unwrap();
    term.backend().buffer().content.iter().map(|x| x.symbol()).collect()
  }

  /// The color of the cell `at` cells into the first place `text` shows.
  fn color_of(app: &mut App, text: &str, at: usize) -> Color {
    let mut term = Terminal::new(TestBackend::new(160, 12)).unwrap();
    term.draw(|f| app.draw(f)).unwrap();
    let cells = &term.backend().buffer().content;
    let want: Vec<String> = text.chars().map(String::from).collect();
    let mut runs = cells.windows(want.len());
    let i = runs.position(|x| x.iter().zip(&want).all(|(x, w)| x.symbol() == w)).unwrap();
    cells[i + at].fg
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

    // a file opens in the viewer over the list, and back is at the same place
    press(&mut a, &[KeyCode::Down, KeyCode::Right]);
    let small = a.sel;
    assert!(a.view.is_some() && a.cur == 0);
    assert!(screen(&mut a, 80).contains("small · 1B · Plain Text"));
    assert_eq!(press(&mut a, &[KeyCode::Char('j'), KeyCode::Char('р')]), Action::None);
    assert_eq!((a.view.is_none(), a.cur, a.sel), (true, 0, small));

    // q quits from the viewer too, Esc closes it
    press(&mut a, &[KeyCode::Right]);
    let ctrl_c = KeyEvent::new(KeyCode::Char('c'), KeyModifiers::CONTROL);
    assert_eq!(a.handle_key(ctrl_c), Action::Quit);
    assert_eq!(press(&mut a, &[KeyCode::Char('q')]), Action::Quit);
    press(&mut a, &[KeyCode::Esc]);
    assert!(a.view.is_none());

    press(&mut a, &[KeyCode::Up, KeyCode::Right]);
    assert_eq!(a.cur, big);
    assert_eq!(names(&mut a), ["data"]);

    // arrows and their letters move, the other keys don't
    press(&mut a, &[KeyCode::Backspace, KeyCode::Esc, KeyCode::Home]);
    assert_eq!(a.cur, big);
    press(&mut a, &[KeyCode::Left]);
    assert_eq!((a.cur, a.sel), (0, big));

    press(&mut a, &[KeyCode::Char('s'), KeyCode::Down]);
    assert_eq!(a.sort, Sort::Name);
    assert_eq!(names(&mut a), ["big", "small"]);
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn sorts_equal_sizes_by_name_without_case() {
    let dir = tmp("ties");
    for name in ["b", "C", "a"] {
      fs::write(dir.join(name), b"x").unwrap();
    }

    let mut a = app(&dir);
    assert_eq!(names(&mut a), ["a", "b", "C"]);
    press(&mut a, &[KeyCode::Char('s'), KeyCode::Char('s')]);
    assert_eq!((a.sort, names(&mut a)), (Sort::Items, vec!["a".into(), "b".into(), "C".into()]));
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn deletes_only_after_confirm() {
    let dir = tmp("delete");
    fs::create_dir(dir.join("junk")).unwrap();
    fs::write(dir.join("junk/a"), vec![1; 100_000]).unwrap();
    fs::write(dir.join("junk/b"), vec![1; 100_000]).unwrap();
    fs::write(dir.join("keep"), b"x").unwrap();
    for x in ["junk/a", "junk/b", "junk", "keep", ""] {
      set_mtime(&dir.join(x), 1_000_000_000);
    }

    let mut a = app(&dir);
    let before = a.scan.tree().nodes[0].size;
    press(&mut a, &[KeyCode::Char('d'), KeyCode::Char('n')]);
    assert!(a.confirm.is_none());
    press(&mut a, &[KeyCode::Char('d'), KeyCode::Esc]);
    assert!(a.confirm.is_none());

    // the buttons: Delete, Trash, No; the arrows stop at the ends
    let right = KeyCode::Right;
    assert_eq!(
      press(&mut a, &[KeyCode::Char('d'), right, right, right, KeyCode::Enter]),
      Action::None
    );
    assert!(a.confirm.is_none());
    assert!(dir.join("junk").exists());

    press(&mut a, &[KeyCode::Char('d'), right, KeyCode::Char('h'), KeyCode::Char('h')]);
    assert_eq!((a.button, press(&mut a, &[KeyCode::Enter])), (0, Action::Delete));
    a.confirm = None;
    assert_eq!(press(&mut a, &[KeyCode::Char('d'), KeyCode::Char('y')]), Action::Delete);
    let id = a.confirm.take().unwrap();
    a.delete(id, false);
    assert!(!dir.join("junk").exists());
    assert_eq!(names(&mut a), ["keep"]);

    let tree = a.scan.tree();
    assert_eq!(tree.nodes[0].items, 1);
    assert!(tree.nodes[0].size + 200_000 <= before);
    // the delete changed the folder: its newest change is now
    assert_eq!(tree.nodes[0].mtime, fs::metadata(&dir).unwrap().mtime());
    assert_eq!(
      a.msg.content,
      format!("Deleted junk/, freed {}", fmt_size(before - tree.nodes[0].size))
    );
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn moves_to_the_trash_one_arrow_away() {
    let dir = tmp("totrash");
    let name = format!("dudl-test-{}", std::process::id());
    fs::write(dir.join(&name), vec![1; 100_000]).unwrap();
    fs::write(dir.join("keep"), b"x").unwrap();

    // the Trash is one arrow away from Delete
    let mut a = app(&dir);
    let before = a.scan.tree().nodes[0].size;
    let keys = [KeyCode::Char('d'), KeyCode::Char('l'), KeyCode::Enter];
    assert_eq!(press(&mut a, &keys), Action::Trash);
    let id = a.confirm.take().unwrap();
    a.delete(id, true);
    assert!(!dir.join(&name).exists());
    assert_eq!(names(&mut a), ["keep"]);
    assert!(a.scan.tree().nodes[0].size + 100_000 <= before);

    // the message says where it went
    let to = a.msg.content.strip_prefix(&format!("Moved {name} to ")).unwrap();
    let to = PathBuf::from(to.replacen('~', &std::env::var("HOME").unwrap(), 1)).join(&name);
    assert_eq!(fs::metadata(&to).unwrap().len(), 100_000);
    crate::trash::tests::untrash(&to);
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn keeps_the_place_in_the_list_after_a_delete() {
    let dir = tmp("place");
    for (name, size) in [("a", 400_000), ("b", 300_000), ("c", 200_000), ("d", 100_000)] {
      fs::write(dir.join(name), vec![1; size]).unwrap();
    }

    let mut a = app(&dir);
    let delete = |a: &mut App, keys: &[KeyCode]| {
      press(a, keys);
      assert_eq!(press(a, &[KeyCode::Char('d'), KeyCode::Char('y')]), Action::Delete);
      let id = a.confirm.take().unwrap();
      a.delete(id, false);
      let names = names(a);
      (names.clone(), names[a.pos(&a.scan.tree())].clone())
    };

    // the next entry takes the place of one in the middle, the one above of the last
    assert_eq!(
      delete(&mut a, &[KeyCode::Down]),
      (vec!["a".into(), "c".into(), "d".into()], "c".into())
    );
    assert_eq!(delete(&mut a, &[KeyCode::Down]), (vec!["a".into(), "c".into()], "c".into()));

    // the other link of a deleted file gets its bytes and moves up into its place
    fs::hard_link(dir.join("a"), dir.join("e")).unwrap();
    let mut a = app(&dir);
    let (names, sel) = delete(&mut a, &[KeyCode::Home]);
    assert_eq!((names.len(), sel), (2, names[0].clone()));
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn deletes_inside_a_folder_and_a_symlink_not_its_target() {
    let dir = tmp("inside");
    fs::create_dir_all(dir.join("sub/kept")).unwrap();
    fs::write(dir.join("sub/kept/data"), vec![1; 300_000]).unwrap();
    std::os::unix::fs::symlink(dir.join("sub/kept"), dir.join("sub/link")).unwrap();

    let mut a = app(&dir);
    let before = a.scan.tree().nodes[0].size;
    press(&mut a, &[KeyCode::Right, KeyCode::Down, KeyCode::Char('d'), KeyCode::Enter]);
    let id = a.confirm.take().unwrap();
    a.delete(id, false);
    assert_eq!(names(&mut a), ["kept"]);
    assert!(dir.join("sub/kept/data").exists());

    let tree = a.scan.tree();
    assert_eq!((tree.nodes[0].size, tree.nodes[0].items), (before, 3));
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn mouse_sorts_selects_opens_and_answers_the_dialog() {
    let dir = tmp("mouse");
    fs::create_dir(dir.join("big")).unwrap();
    fs::write(dir.join("big/data"), vec![1; 200_000]).unwrap();
    fs::write(dir.join("small"), b"x").unwrap();

    let mut a = app(&dir);
    let (left, wheel) = (MouseEventKind::Down(MouseButton::Left), MouseEventKind::ScrollDown);
    screen(&mut a, 80);
    let name = a.hits.heads.iter().find(|x| x.0 == Sort::Name).unwrap().1.as_position();
    click(&mut a, left, name);
    assert_eq!((a.sort, names(&mut a)), (Sort::Name, vec!["big".into(), "small".into()]));

    let rows = a.hits.rows.as_position();
    let small = Position { y: rows.y + 1, ..rows };
    click(&mut a, left, small);
    assert_eq!(a.scan.tree().nodes[a.sel].name, "small");
    click(&mut a, left, Position { y: rows.y + 5, ..rows });
    assert_eq!(a.scan.tree().nodes[a.sel].name, "small", "a click below the rows does nothing");

    click(&mut a, left, rows);
    let big = a.sel;
    click(&mut a, left, rows);
    assert_eq!(a.cur, big, "a click on the selected folder opens it");

    press(&mut a, &[KeyCode::Left]);
    click(&mut a, wheel, rows);
    assert_eq!(a.scan.tree().nodes[a.sel].name, "small");

    press(&mut a, &[KeyCode::Char('d')]);
    screen(&mut a, 80);
    let at = a.hits.buttons.map(|x| x.as_position());
    assert_eq!(click(&mut a, wheel, at[1]), Action::None);
    assert_eq!(click(&mut a, left, at[2]), Action::None);
    assert!(a.confirm.is_none());
    for (i, want) in [(0, Action::Delete), (1, Action::Trash)] {
      press(&mut a, &[KeyCode::Char('d')]);
      screen(&mut a, 80);
      assert_eq!(click(&mut a, left, at[i]), want);
    }

    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn copies_the_path_and_shows_it_in_finder() {
    let dir = tmp("copy");
    fs::create_dir(dir.join("empty")).unwrap();

    let mut a = app(&dir);
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::Copy(dir.join("empty")));
    assert_eq!(a.msg.content, "Copied");
    let finder =
      if cfg!(target_os = "macos") { Action::Reveal(dir.join("empty")) } else { Action::None };
    assert_eq!(press(&mut a, &[KeyCode::Char('e')]), finder);

    // in an empty folder, the folder
    press(&mut a, &[KeyCode::Right]);
    assert_eq!(press(&mut a, &[KeyCode::Char('c')]), Action::Copy(dir.join("empty")));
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
    assert!(shown.contains("     0B link → folder/data"), "{shown}");
    assert!(shown.contains("   ITEMS  AGE     % SIZE ↓ NAME"), "{shown}");
    assert!(shown.starts_with("── ") && shown.contains(" free of "), "{shown}");
    assert!(shown.contains(&format!("dudl v{} ──", env!("CARGO_PKG_VERSION"))), "{shown}");
    assert!(shown.contains(&format!("── {} · ", tilde(&dir))), "{shown}");
    assert!(shown.contains(" · 3 items ─") && shown.contains("─ ? | quit | delete | sort ──"));

    // the version gives way first, then the free space, so the scan time stays whole
    let narrow = screen(&mut a, 20);
    assert!(narrow.starts_with("── scan 0.") && !narrow.contains("scan 0…"), "{narrow}");

    // a message takes the top; the path keeps its end
    a.msg = text("Deleted node_modules/, freed 1.5G");
    let shown = screen(&mut a, 20);
    assert!(shown.starts_with("── Deleted nod… ─"), "{shown}");
    let low = hints(HINTS).iter().map(Span::width).sum::<usize>() + 9 + 10;
    let shown = screen(&mut a, low as u16);
    let tail: String = dir.to_string_lossy().chars().rev().take(9).collect();
    let tail: String = tail.chars().rev().collect();
    assert!(shown.contains(&format!("── …{tail} ─")), "{shown}");

    // the help window: every key, Finder on macOS only
    press(&mut a, &[KeyCode::Char('?')]);
    let shown = screen_of(&mut a, 80, 24);
    assert!(shown.contains("─ Keys ") && shown.contains("?           this help"), "{shown}");
    assert_eq!(shown.contains("show in Finder"), cfg!(target_os = "macos"));
    assert_eq!(press(&mut a, &[KeyCode::Enter]), Action::None);
    assert!(a.help);
    press(&mut a, &[KeyCode::Esc]);
    assert!(!a.help);
    assert_eq!(press(&mut a, &[KeyCode::Char('?'), KeyCode::Char('q')]), Action::Quit);
    screen(&mut a, 80);
    click(&mut a, MouseEventKind::Down(MouseButton::Left), Position::new(0, 0));
    assert!(!a.help);

    // what the selected button does; only No has a key letter, Delete's key is `y`
    press(&mut a, &[KeyCode::Char('d')]);
    let shown = screen(&mut a, 160);
    assert!(shown.contains("─ Remove folder/? ─"), "{shown}");
    assert!(shown.contains("1 item inside. This cannot be undone"), "{shown}");
    assert!(shown.contains("[ Delete ]   [ Trash ]   [ No ]"), "{shown}");
    press(&mut a, &[KeyCode::Right]);
    assert!(screen(&mut a, 160).contains("1 item inside. The Trash can give it back"));
    assert_eq!((color_of(&mut a, "[ No ]", 2), color_of(&mut a, "[ Delete ]", 2)), (KEY, TEXT));
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn puts_the_size_next_to_the_name_and_drops_age_when_narrow() {
    let dir = tmp("age");
    fs::create_dir_all(dir.join("old/a")).unwrap();
    fs::create_dir_all(dir.join("fresh/b/c")).unwrap();
    fs::write(dir.join("old/a/file"), b"x").unwrap();
    fs::write(dir.join("fresh/b/c/file"), b"x").unwrap();
    let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap().as_secs();
    for x in ["old/a/file", "old/a", "old", "fresh/b/c", "fresh/b", "fresh"] {
      set_mtime(&dir.join(x), now - 5 * 366 * 86_400);
    }

    set_mtime(&dir.join("fresh/b/c/file"), now - 3 * 86_400);

    let mut a = app(&dir);
    // 2 blank sides, 26 cells of ITEMS AGE % SIZE, 30 kept for NAME
    let cases = [
      (58, "  ITEMS  AGE     % SIZE ↓ NAME", vec!["2", "5y"], vec!["3", "3d"]),
      (57, "  ITEMS     % SIZE ↓ NAME", vec!["2"], vec!["3"]),
    ];
    for (width, head, old, fresh) in cases {
      let shown = screen(&mut a, width);
      let lines: Vec<String> =
        shown.chars().collect::<Vec<_>>().chunks(width.into()).map(String::from_iter).collect();
      assert!(lines[1].contains(head), "{width}: {}", lines[1]);

      // the first cells, then % and SIZE, then the name
      for (name, want) in [("old/", old), ("fresh/", fresh)] {
        let row = lines.iter().find(|x| x.contains(name)).unwrap();
        let cells: Vec<_> = row.split_whitespace().collect();
        assert_eq!((&cells[..want.len()], cells[want.len() + 2]), (&want[..], name), "{row}");
      }

      let cell = |r: Rect| {
        lines[r.y as usize].chars().skip(r.x.into()).take(r.width.into()).collect::<String>()
      };
      let heads: Vec<_> =
        a.hits.heads.iter().map(|&(x, r)| format!("{x:?} {}", cell(r).trim())).collect();
      assert_eq!(heads, ["Items ITEMS", "Size %", "Size SIZE ↓", "Name NAME"], "{width}");
    }

    // AGE does not sort
    screen(&mut a, 60);
    let left = MouseEventKind::Down(MouseButton::Left);
    click(&mut a, left, Position::new(12, 1));
    assert_eq!(a.sort, Sort::Size);
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn shows_info_under_the_list_and_follows_the_selection() {
    let dir = tmp("info");
    fs::create_dir(dir.join("folder")).unwrap();
    fs::write(dir.join("folder/file"), vec![1; 10_000]).unwrap();
    std::os::unix::fs::symlink("folder/file", dir.join("link")).unwrap();
    fs::set_permissions(dir.join("folder/file"), fs::Permissions::from_mode(0o640)).unwrap();
    fs::set_permissions(dir.join("folder"), fs::Permissions::from_mode(0o755)).unwrap();
    set_mtime(&dir.join("folder/file"), local(2025, 3, 3, 9, 5) as u64);
    set_mtime(&dir.join("folder"), local(2024, 1, 2, 3, 4) as u64);
    let meta = fs::metadata(dir.join("folder/file")).unwrap();
    let (owner, group) = (user_name(meta.uid()), group_name(meta.gid()));
    let path = format!("info-{}/folder", std::process::id());

    let mut a = app(&dir);
    press(&mut a, &[KeyCode::Char('s'), KeyCode::Char('i')]);
    let shown = screen_of(&mut a, 80, 24);
    let folder = [
      "── folder/ ─",
      &format!("{path} "),
      "· 1 item ",
      "Permissions   drwxr-xr-x",
      &format!("Owner         {owner}"),
      &format!("Group         {group}"),
      "Modified      2024-01-02 03:04",
      "Newest inside 2025-03-03 09:05",
    ];
    for want in folder {
      assert!(shown.contains(want), "{want}: {shown}");
    }

    // too short a terminal keeps the list; the delete dialog stays over the panel
    assert!(!screen(&mut a, 80).contains("Permissions"));
    press(&mut a, &[KeyCode::Char('d')]);
    let shown = screen_of(&mut a, 80, 14);
    assert!(shown.contains("[ Delete ]") && shown.contains("── folder/"), "{shown}");
    press(&mut a, &[KeyCode::Char('n')]);

    // the keys still move, and the panel follows
    press(&mut a, &[KeyCode::Down]);
    let shown = screen_of(&mut a, 80, 24);
    assert!(shown.contains("── link ─") && shown.contains("Permissions   l"), "{shown}");
    assert!(shown.contains("/link → folder/file"), "{shown}");

    press(&mut a, &[KeyCode::Up, KeyCode::Right]);
    let shown = screen_of(&mut a, 80, 24);
    let size = format!("Size          {} ", fmt_size(meta.blocks() * 512));
    for want in ["── file ─", &size, "Permissions   -rw-r-----", "2025-03-03 09:05"] {
      assert!(shown.contains(want), "{want}: {shown}");
    }

    // the panel alone, without the bottom line's totals
    let rows: Vec<String> =
      shown.chars().collect::<Vec<_>>().chunks(80).map(String::from_iter).collect();
    let at = rows.iter().position(|x| x.starts_with("── file")).unwrap();
    let panel = rows[at..rows.len() - 1].concat();
    assert!(!panel.contains("item") && !panel.contains("Newest") && !panel.contains(" → "));

    // Esc closes it and stays in the folder; `i` and its Cyrillic key turn it on and off
    press(&mut a, &[KeyCode::Esc]);
    assert!(a.info.is_none() && a.cur != 0);
    press(&mut a, &[KeyCode::Left, KeyCode::Char('ш')]);
    assert!(a.cur == 0 && a.info.is_some());
    press(&mut a, &[KeyCode::Char('i')]);
    assert!(a.info.is_none() && !screen_of(&mut a, 80, 24).contains("Permissions"));

    // in an empty folder it shows the folder, read again on a rescan
    fs::create_dir(dir.join("empty")).unwrap();
    press(&mut a, &[KeyCode::Char('r')]);
    while a.scan.busy() {
      thread::sleep(Duration::from_millis(5));
    }

    press(&mut a, &[KeyCode::Char('g'), KeyCode::Right, KeyCode::Char('i')]);
    assert!(screen_of(&mut a, 80, 24).contains("── empty/ ─"));
    fs::set_permissions(dir.join("empty"), fs::Permissions::from_mode(0o700)).unwrap();
    press(&mut a, &[KeyCode::Char('r')]);
    assert!(screen_of(&mut a, 80, 24).contains("Permissions   drwx------"));
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn formats_modes_like_ls() {
    let modes = [
      (0o040755, "drwxr-xr-x"),
      (0o120755, "lrwxr-xr-x"),
      (0o100644, "-rw-r--r--"),
      (0o041777, "drwxrwxrwt"),
      (0o041770, "drwxrwx--T"),
      (0o104755, "-rwsr-xr-x"),
      (0o106644, "-rwSr-Sr--"),
      (0o102711, "-rwx--s--x"),
      (0o010600, "prw-------"),
    ];
    for (mode, want) in modes {
      assert_eq!(fmt_mode(mode), want, "{mode:o}");
    }
  }

  #[test]
  fn formats_ages_and_times() {
    let now = 2_000_000_000;
    let ages = [
      (-60, "now"),
      (HOUR - 1, "now"),
      (HOUR, "1h"),
      (DAY - 1, "23h"),
      (DAY, "1d"),
      (2 * MONTH - 1, "60d"),
      (2 * MONTH, "2mo"),
      (2 * YEAR - 1, "23mo"),
      (2 * YEAR, "2y"),
      (100 * YEAR, "100y"),
    ];
    for (age, want) in ages {
      assert_eq!(fmt_age(now - age, now), want, "{age}");
    }

    assert_eq!(fmt_time(local(2026, 12, 7, 19, 24)), "2026-12-07 19:24");
    assert_eq!(fmt_time(local(2020, 3, 3, 9, 5)), "2020-03-03 09:05");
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

  #[cfg(not(target_os = "macos"))]
  #[test]
  fn encodes_base64() {
    for (text, want) in [("", ""), ("f", "Zg=="), ("fo", "Zm8="), ("foo", "Zm9v"), ("/ü", "L8O8")]
    {
      assert_eq!(base64(text.as_bytes()), want);
    }
  }
}
