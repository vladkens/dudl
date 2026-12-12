// Copyright (c) vladkens | MIT License | https://github.com/vladkens/dudl
//! Background scan of a directory into a shared tree of allocated sizes, which the UI reads while
//! the scan goes on.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicU64, AtomicUsize};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::{fs, io};

/// Parent of the root and of entries cut out of the tree.
pub const NONE: usize = usize::MAX;

pub struct Node {
  pub name: OsString,
  /// Allocated bytes, the node itself and everything found inside so far.
  pub size: u64,
  /// Files and folders found inside so far, at any depth.
  pub items: u64,
  pub parent: usize,
  pub kids: Vec<usize>,
  pub is_dir: bool,
  /// A folder that could not be read.
  pub err: bool,
  /// A folder on another filesystem, not scanned.
  pub other_fs: bool,
}

/// All nodes in one arena: ids stay valid while the UI sorts `kids` and the scan adds to them.
pub struct Tree {
  pub nodes: Vec<Node>,
}

impl Tree {
  /// Adds the deltas to `id` and every folder above it.
  pub fn add(&mut self, mut id: usize, size: i64, items: i64) {
    while id != NONE {
      let x = &mut self.nodes[id];
      x.size = x.size.saturating_add_signed(size);
      x.items = x.items.saturating_add_signed(items);
      id = x.parent;
    }
  }

  /// Takes `id` out of its folder; what the scan still finds below it no longer counts above it.
  pub fn detach(&mut self, id: usize) {
    let (parent, size, items) = (self.nodes[id].parent, self.nodes[id].size, self.nodes[id].items);
    if parent == NONE {
      return;
    }

    self.nodes[parent].kids.retain(|&x| x != id);
    self.add(parent, -(size as i64), -(items as i64 + 1));
    self.nodes[id].parent = NONE;
  }

  /// Empties folder `id` before scanning it again.
  pub fn clear(&mut self, id: usize) {
    for k in std::mem::take(&mut self.nodes[id].kids) {
      let (size, items) = (self.nodes[k].size, self.nodes[k].items);
      self.nodes[k].parent = NONE;
      self.add(id, -(size as i64), -(items as i64 + 1));
    }

    self.nodes[id].err = false;
  }

  pub fn path(&self, root: &Path, mut id: usize) -> PathBuf {
    let mut names = vec![];
    while id != 0 && id != NONE {
      names.push(&self.nodes[id].name);
      id = self.nodes[id].parent;
    }

    names.iter().rev().fold(root.to_path_buf(), |path, x| path.join(x))
  }
}

pub struct Scan {
  tree: Mutex<Tree>,
  /// Folders listed or waiting to be listed.
  pending: AtomicUsize,
  /// Folders that could not be read since the last `reset_errors`.
  pub errors: AtomicU64,
}

impl Scan {
  /// Starts scanning `root` in the background.
  pub fn new(root: &Path) -> io::Result<Arc<Self>> {
    let own = fs::symlink_metadata(root)?.blocks() * 512;
    let name = root.as_os_str().to_os_string();
    let node = Node {
      name,
      size: own,
      items: 0,
      parent: NONE,
      kids: vec![],
      is_dir: true,
      err: false,
      other_fs: false,
    };
    let tree = Mutex::new(Tree { nodes: vec![node] });
    let scan = Arc::new(Self { tree, pending: AtomicUsize::new(0), errors: AtomicU64::new(0) });
    scan.start(0, root.to_path_buf())?;
    Ok(scan)
  }

  /// Scans folder `id` at `path`, which must be empty in the tree, in the background.
  pub fn start(self: &Arc<Self>, id: usize, path: PathBuf) -> io::Result<()> {
    let job = Arc::new(Job::new(&path)?);
    self.spawn(job, id, path);
    Ok(())
  }

  /// The tree, also after a scan thread panicked: the panic shows, the tree stays usable.
  pub fn tree(&self) -> MutexGuard<'_, Tree> {
    self.tree.lock().unwrap_or_else(PoisonError::into_inner)
  }

  pub fn busy(&self) -> bool {
    self.pending.load(SeqCst) > 0
  }

  fn spawn(self: &Arc<Self>, job: Arc<Job>, id: usize, path: PathBuf) {
    self.pending.fetch_add(1, SeqCst);
    let scan = self.clone();
    rayon::spawn(move || scan.scan_dir(job, id, path));
  }

  fn scan_dir(self: Arc<Self>, job: Arc<Job>, id: usize, path: PathBuf) {
    let listed = job.list(&path);
    let mut tree = self.tree();
    let mut dirs = vec![];

    match listed {
      Err(_) => {
        tree.nodes[id].err = true;
        self.errors.fetch_add(1, SeqCst);
      }
      Ok(entries) => {
        let size: u64 = entries.iter().map(|x| x.size).sum();
        let items = entries.len() as i64;
        for mut x in entries {
          let kid = tree.nodes.len();
          x.parent = id;
          if x.is_dir && !x.other_fs {
            dirs.push((kid, path.join(&x.name)));
          }

          tree.nodes[id].kids.push(kid);
          tree.nodes.push(x);
        }

        tree.add(id, size as i64, items);
      }
    }

    drop(tree);
    for (kid, path) in dirs {
      self.spawn(job.clone(), kid, path);
    }

    self.pending.fetch_sub(1, SeqCst);
  }

  pub fn reset_errors(&self) {
    self.errors.store(0, SeqCst);
  }
}

/// Settings of one scan from a folder down.
struct Job {
  devs: Vec<u64>,
  skip: Vec<PathBuf>,
  seen: Mutex<HashSet<(u64, u64)>>,
}

impl Job {
  /// Stays on the filesystem of `root`, like `du -x`.
  fn new(root: &Path) -> io::Result<Self> {
    let mut devs = vec![fs::metadata(root)?.dev()];
    let mut skip = vec![];

    // APFS: `/` is the sealed system volume, `/Users` and others are firmlinks into the data
    // volume, which is also mounted at /System/Volumes/Data
    if cfg!(target_os = "macos") {
      let data = Path::new("/System/Volumes/Data");
      devs.extend([Path::new("/"), data].iter().filter_map(|x| Some(fs::metadata(x).ok()?.dev())));
      if !root.starts_with(data) {
        skip.push(data.to_path_buf());
      }
    }

    Ok(Self { devs, skip, seen: Mutex::default() })
  }

  /// Entries of the folder at `path` as nodes without a parent.
  fn list(&self, path: &Path) -> io::Result<Vec<Node>> {
    let mut out = vec![];
    for e in fs::read_dir(path)?.flatten() {
      let Ok(meta) = e.metadata() else { continue };
      let is_dir = meta.is_dir();
      let other_fs = is_dir && (!self.devs.contains(&meta.dev()) || self.skip.contains(&e.path()));

      // a hard-linked file takes space once
      let first = is_dir
        || meta.nlink() < 2
        || self
          .seen
          .lock()
          .unwrap_or_else(PoisonError::into_inner)
          .insert((meta.dev(), meta.ino()));
      let size = if first && !other_fs { meta.blocks() * 512 } else { 0 };
      let name = e.file_name();
      out.push(Node {
        name,
        size,
        items: 0,
        parent: NONE,
        kids: vec![],
        is_dir,
        err: false,
        other_fs,
      });
    }

    Ok(out)
  }
}

#[cfg(test)]
pub(crate) mod tests {
  use std::os::unix::fs::PermissionsExt;
  use std::time::Duration;

  use super::*;

  /// An empty directory for a test, removed first if a previous run left it.
  pub(crate) fn tmp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("dudl-test-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir.canonicalize().unwrap()
  }

  pub(crate) fn wait(scan: &Scan) {
    while scan.busy() {
      std::thread::sleep(Duration::from_millis(1));
    }
  }

  pub(crate) fn scan(path: &Path) -> Arc<Scan> {
    let scan = Scan::new(path).unwrap();
    wait(&scan);
    scan
  }

  fn blocks(path: &Path) -> u64 {
    fs::symlink_metadata(path).unwrap().blocks() * 512
  }

  fn find<'a>(tree: &'a Tree, id: usize, name: &str) -> &'a Node {
    tree.nodes[id].kids.iter().map(|&k| &tree.nodes[k]).find(|x| x.name == name).unwrap()
  }

  #[test]
  fn sums_allocated_sizes() {
    let dir = tmp("sums");
    fs::create_dir_all(dir.join("a/b")).unwrap();
    fs::write(dir.join("one"), vec![1; 10_000]).unwrap();
    fs::write(dir.join("a/two"), vec![1; 100]).unwrap();
    fs::write(dir.join("a/b/three"), vec![1; 50_000]).unwrap();

    let sc = scan(&dir);
    let tree = sc.tree();
    let want: u64 =
      ["", "one", "a", "a/two", "a/b", "a/b/three"].iter().map(|x| blocks(&dir.join(x))).sum();
    assert_eq!(tree.nodes[0].size, want);
    assert_eq!(tree.nodes[0].items, 5);

    let a = find(&tree, 0, "a");
    assert!(a.is_dir);
    assert_eq!(a.items, 3);
    assert_eq!(
      a.size,
      ["a", "a/two", "a/b", "a/b/three"].iter().map(|x| blocks(&dir.join(x))).sum()
    );
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn counts_hard_links_once_and_skips_symlinks() {
    let dir = tmp("links");
    fs::write(dir.join("big"), vec![1; 200_000]).unwrap();
    fs::hard_link(dir.join("big"), dir.join("link")).unwrap();
    std::os::unix::fs::symlink(dir.join("big"), dir.join("sym")).unwrap();

    let sc = scan(&dir);
    let tree = sc.tree();
    let files: u64 = tree.nodes[0].kids.iter().map(|&k| tree.nodes[k].size).sum();
    assert_eq!(files, blocks(&dir.join("big")) + blocks(&dir.join("sym")));
    assert_eq!(tree.nodes[0].items, 3);
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn flags_unreadable_dirs() {
    // SAFETY: geteuid takes nothing and cannot fail
    if unsafe { libc::geteuid() } == 0 {
      return;
    }

    let dir = tmp("unreadable");
    fs::create_dir(dir.join("locked")).unwrap();
    fs::set_permissions(dir.join("locked"), fs::Permissions::from_mode(0o000)).unwrap();

    let sc = scan(&dir);
    assert!(find(&sc.tree(), 0, "locked").err);
    assert_eq!(sc.errors.load(SeqCst), 1);

    fs::set_permissions(dir.join("locked"), fs::Permissions::from_mode(0o755)).unwrap();
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn rescans_and_detaches_without_counting_twice() {
    let dir = tmp("rescan");
    fs::create_dir_all(dir.join("a/b")).unwrap();
    fs::write(dir.join("a/b/data"), vec![1; 100_000]).unwrap();
    fs::write(dir.join("keep"), vec![1; 10_000]).unwrap();

    let sc = scan(&dir);
    let (size, items) = {
      let tree = sc.tree();
      (tree.nodes[0].size, tree.nodes[0].items)
    };

    sc.tree().clear(0);
    sc.start(0, dir.clone()).unwrap();
    wait(&sc);

    let mut tree = sc.tree();
    assert_eq!((tree.nodes[0].size, tree.nodes[0].items), (size, items));

    let a = tree.nodes[0].kids.iter().copied().find(|&k| tree.nodes[k].name == "a").unwrap();
    let a_size = tree.nodes[a].size;
    tree.detach(a);
    assert_eq!(tree.nodes[0].size, size - a_size);
    assert_eq!(tree.nodes[0].items, 1);
    assert_eq!(tree.path(&dir, a), dir.join("a"));
    fs::remove_dir_all(&dir).unwrap();
  }
}
