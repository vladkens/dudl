// Copyright (c) vladkens | MIT License | https://github.com/vladkens/dudl
//! Background scan of a directory into a shared tree of allocated sizes, which the UI reads while
//! the scan goes on.

use std::collections::HashMap;
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::{fs, io};

/// Parent of the root and of entries cut out of the tree.
pub const NONE: usize = usize::MAX;

/// Device and inode of a file.
type Inode = (u64, u64);

pub struct Node {
  pub name: OsString,
  /// Allocated bytes, the node itself and everything found inside so far.
  pub size: u64,
  /// Files and folders found inside so far, at any depth.
  pub items: u64,
  pub parent: usize,
  pub kids: Vec<usize>,
  /// Modification time in seconds since the epoch; of a folder, the newest of its own and of
  /// everything found inside so far.
  pub mtime: i64,
  pub is_dir: bool,
  /// A symlink, not followed.
  pub is_link: bool,
  /// A folder that could not be read.
  pub err: bool,
  /// A folder on another filesystem, not scanned.
  pub other_fs: bool,
  /// Bumped by `Tree::clear`, so a listing of the folder started before it is dropped.
  epoch: u32,
}

/// All nodes in one arena: ids stay valid while the UI sorts `kids` and the scan adds to them.
pub struct Tree {
  pub nodes: Vec<Node>,
  /// Files with more than one hard link.
  links: HashMap<Inode, Link>,
}

/// A file with more than one hard link: its first node in the tree holds its bytes, the others 0.
struct Link {
  size: u64,
  nodes: Vec<usize>,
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

  /// Raises the newest change of `id` and every folder above it to `mtime`.
  fn touch(&mut self, mut id: usize, mtime: i64) {
    // a folder is never older than anything inside it, so the walk stops at the first as new
    while id != NONE && self.nodes[id].mtime < mtime {
      self.nodes[id].mtime = mtime;
      id = self.nodes[id].parent;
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
    self.relink();
  }

  /// Empties folder `id` before scanning it again; a listing of it still running is dropped.
  fn clear(&mut self, id: usize) {
    for k in std::mem::take(&mut self.nodes[id].kids) {
      let (size, items) = (self.nodes[k].size, self.nodes[k].items);
      self.nodes[k].parent = NONE;
      self.add(id, -(size as i64), -(items as i64 + 1));
    }

    let x = &mut self.nodes[id];
    (x.err, x.epoch) = (false, x.epoch.wrapping_add(1));
    self.relink();
  }

  /// Finds the newest change of folder `id` at `dir` and of every folder above it again, from
  /// their own times and their entries': after a rescan or a delete it may have gone back.
  pub fn retime(&mut self, mut id: usize, mut dir: &Path) {
    while id != NONE {
      let own = fs::symlink_metadata(dir).map_or(i64::MIN, |m| m.mtime());
      let kids = self.nodes[id].kids.iter().map(|&k| self.nodes[k].mtime);
      self.nodes[id].mtime = kids.fold(own, i64::max);
      (id, dir) = (self.nodes[id].parent, dir.parent().unwrap_or(dir));
    }
  }

  /// The bytes new node `id` of hard-linked file `key` shows: all for its first link in the tree,
  /// 0 for the others.
  fn link(&mut self, key: Inode, id: usize, size: u64) -> u64 {
    let x = self.links.entry(key).or_insert(Link { size, nodes: vec![] });
    x.nodes.push(id);
    if x.nodes.len() == 1 {
      x.size = size;
      return size;
    }

    // the file changed since the link that holds its bytes was listed
    let (holder, grown) = (x.nodes[0], size as i64 - x.size as i64);
    x.size = size;
    self.add(holder, grown, 0);
    0
  }

  /// Gives the bytes of hard-linked files whose holding node left the tree to another of their
  /// links still in it.
  fn relink(&mut self) {
    let nodes = &self.nodes;
    let mut moved = vec![];
    for x in self.links.values_mut() {
      if x.nodes.first().is_none_or(|&n| attached(nodes, n)) {
        continue;
      }

      x.nodes.retain(|&n| attached(nodes, n));
      if let Some(&n) = x.nodes.first() {
        moved.push((n, x.size));
      }
    }

    for (id, size) in moved {
      self.add(id, size as i64, 0);
    }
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

/// Whether node `id` is in the tree: no folder above it was taken out.
fn attached(nodes: &[Node], mut id: usize) -> bool {
  loop {
    match id {
      0 => return true,
      NONE => return false,
      _ => id = nodes[id].parent,
    }
  }
}

pub struct Scan {
  tree: Mutex<Tree>,
  /// Folders listed or waiting to be listed.
  pending: AtomicUsize,
}

impl Scan {
  /// Starts scanning `root` in the background.
  pub fn new(root: &Path) -> io::Result<Arc<Self>> {
    let meta = fs::symlink_metadata(root)?;
    let name = root.as_os_str().to_os_string();
    let node = Node {
      name,
      size: meta.blocks() * 512,
      items: 0,
      parent: NONE,
      kids: vec![],
      mtime: meta.mtime(),
      is_dir: true,
      is_link: false,
      err: false,
      other_fs: false,
      epoch: 0,
    };
    let tree = Mutex::new(Tree { nodes: vec![node], links: HashMap::new() });
    let scan = Arc::new(Self { tree, pending: AtomicUsize::new(0) });
    scan.spawn(Arc::new(Job::new(root)?), 0, 0, root.to_path_buf());
    Ok(scan)
  }

  /// Empties folder `id` and scans it again at `path` in the background.
  pub fn rescan(self: &Arc<Self>, tree: &mut Tree, id: usize, path: PathBuf) -> io::Result<()> {
    tree.clear(id);
    tree.retime(id, &path);
    let job = Arc::new(Job::new(&path)?);
    self.spawn(job, id, tree.nodes[id].epoch, path);
    Ok(())
  }

  /// The tree, also after a scan thread panicked: the panic shows, the tree stays usable.
  pub fn tree(&self) -> MutexGuard<'_, Tree> {
    self.tree.lock().unwrap_or_else(PoisonError::into_inner)
  }

  pub fn busy(&self) -> bool {
    self.pending.load(SeqCst) > 0
  }

  /// Lists folder `id` at `path` in the background, then the folders in it; the listing counts
  /// only while the folder is still at `epoch`.
  fn spawn(self: &Arc<Self>, job: Arc<Job>, id: usize, epoch: u32, path: PathBuf) {
    self.pending.fetch_add(1, SeqCst);
    let scan = self.clone();
    rayon::spawn(move || scan.scan_dir(job, id, epoch, path));
  }

  fn scan_dir(self: Arc<Self>, job: Arc<Job>, id: usize, epoch: u32, path: PathBuf) {
    let listed = job.list(&path);
    let mut tree = self.tree();
    let mut dirs = vec![];

    // a rescan or a delete came first
    let stale = tree.nodes[id].epoch != epoch || !attached(&tree.nodes, id);
    match listed {
      _ if stale => {}
      Err(_) => tree.nodes[id].err = true,
      Ok(entries) => {
        let (mut size, mut newest, items) = (0, i64::MIN, entries.len() as i64);
        for (mut x, key) in entries {
          let kid = tree.nodes.len();
          x.parent = id;
          if let Some(key) = key {
            x.size = tree.link(key, kid, x.size);
          }

          if x.is_dir && !x.other_fs {
            dirs.push((kid, x.epoch, path.join(&x.name)));
          }

          size += x.size;
          newest = newest.max(x.mtime);
          tree.nodes[id].kids.push(kid);
          tree.nodes.push(x);
        }

        tree.add(id, size as i64, items);
        tree.touch(id, newest);
      }
    }

    drop(tree);
    for (kid, epoch, path) in dirs {
      self.spawn(job.clone(), kid, epoch, path);
    }

    self.pending.fetch_sub(1, SeqCst);
  }
}

/// Settings of one scan from a folder down.
struct Job {
  devs: Vec<u64>,
  skip: Vec<PathBuf>,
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

    Ok(Self { devs, skip })
  }

  /// Entries of the folder at `path` as nodes without a parent, a hard-linked file with its inode.
  fn list(&self, path: &Path) -> io::Result<Vec<(Node, Option<Inode>)>> {
    let entries = read_dir(path)?;
    let nodes = entries.into_iter().map(|x| {
      let other_fs = x.is_dir
        && (x.mount || !self.devs.contains(&x.dev) || self.skip.contains(&path.join(&x.name)));

      let key = (!x.is_dir && x.links > 1).then_some((x.dev, x.ino));
      let node = Node {
        name: x.name,
        size: if other_fs { 0 } else { x.size },
        items: 0,
        parent: NONE,
        kids: vec![],
        mtime: x.mtime,
        is_dir: x.is_dir,
        is_link: x.is_link,
        err: false,
        other_fs,
        epoch: 0,
      };
      (node, key)
    });

    Ok(nodes.collect())
  }
}

/// Fails when a folder below `path` is on another filesystem: `fs::remove_dir_all` would delete
/// its files too.
pub fn one_fs(path: &Path) -> io::Result<()> {
  let dev = fs::symlink_metadata(path)?.dev();
  let mut dirs = vec![path.to_path_buf()];
  while let Some(dir) = dirs.pop() {
    for x in read_dir(&dir)?.into_iter().filter(|x| x.is_dir) {
      if x.mount || x.dev != dev {
        return Err(io::Error::other("another filesystem is mounted inside"));
      }

      dirs.push(dir.join(&x.name));
    }
  }

  Ok(())
}

/// One entry of a folder as its listing tells it, symlinks not followed.
struct Entry {
  name: OsString,
  is_dir: bool,
  is_link: bool,
  dev: u64,
  ino: u64,
  links: u64,
  /// Allocated bytes.
  size: u64,
  mtime: i64,
  /// A folder another filesystem is mounted on.
  mount: bool,
}

/// Entries of the folder at `path`, one `stat` each; entries that can't be read are left out.
#[cfg(not(target_os = "macos"))]
fn read_dir(path: &Path) -> io::Result<Vec<Entry>> {
  let mut out = vec![];
  for e in fs::read_dir(path)?.flatten() {
    let Ok(meta) = e.metadata() else { continue };
    out.push(Entry {
      name: e.file_name(),
      is_dir: meta.is_dir(),
      is_link: meta.file_type().is_symlink(),
      dev: meta.dev(),
      ino: meta.ino(),
      links: meta.nlink(),
      size: meta.blocks() * 512,
      mtime: meta.mtime(),
      mount: false,
    });
  }

  Ok(out)
}

/// Entries of the folder at `path` with their attributes in batches, which is about twice as fast
/// as a `stat` for each; entries that can't be read are left out.
#[cfg(target_os = "macos")]
fn read_dir(path: &Path) -> io::Result<Vec<Entry>> {
  use std::cell::RefCell;
  use std::ffi::CString;
  use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
  use std::os::unix::ffi::{OsStrExt, OsStringExt};

  // <sys/attr.h> and <sys/vnode.h>, not in libc
  const ATTR_CMN_ERROR: u32 = 0x2000_0000;
  const VDIR: u32 = 2;
  const VLNK: u32 = 5;

  thread_local! {
    static BUF: RefCell<Vec<u8>> = RefCell::new(vec![0; 64 * 1024]);
  }

  let path = CString::new(path.as_os_str().as_bytes())?;
  // SAFETY: `path` is a NUL-terminated string
  let fd =
    unsafe { libc::open(path.as_ptr(), libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) };
  if fd < 0 {
    return Err(io::Error::last_os_error());
  }

  // SAFETY: `fd` was just opened and nothing else owns it
  let fd = unsafe { OwnedFd::from_raw_fd(fd) };
  let mut attrs = libc::attrlist {
    bitmapcount: libc::ATTR_BIT_MAP_COUNT,
    reserved: 0,
    commonattr: libc::ATTR_CMN_RETURNED_ATTRS
      | ATTR_CMN_ERROR
      | libc::ATTR_CMN_NAME
      | libc::ATTR_CMN_DEVID
      | libc::ATTR_CMN_OBJTYPE
      | libc::ATTR_CMN_MODTIME
      | libc::ATTR_CMN_FILEID,
    volattr: 0,
    dirattr: libc::ATTR_DIR_MOUNTSTATUS | libc::ATTR_DIR_ALLOCSIZE,
    fileattr: libc::ATTR_FILE_LINKCOUNT | libc::ATTR_FILE_ALLOCSIZE,
    forkattr: 0,
  };

  BUF.with_borrow_mut(|buf| {
    let mut out = vec![];
    loop {
      // SAFETY: `attrs` and `buf` stay valid during the call, and `buf.len()` is the buffer size
      let n = unsafe {
        let (list, data) = ((&raw mut attrs).cast(), buf.as_mut_ptr().cast());
        libc::getattrlistbulk(fd.as_raw_fd(), list, data, buf.len(), 0)
      };
      if n < 0 {
        return Err(io::Error::last_os_error());
      }

      if n == 0 {
        return Ok(out);
      }

      // each entry: its length, the attributes it has, then those in the order of their bits,
      // aligned to 4 bytes; the name is a reference to the bytes after them
      let mut at = 0;
      for _ in 0..n {
        let len = u32::from_ne_bytes(take(buf, at)) as usize;
        let mut x = at + 4;
        at += len;

        let mut next = |n: usize| {
          x += n;
          x - n
        };
        let [cmn, _, dir, file, _]: [u32; 5] =
          std::array::from_fn(|_| u32::from_ne_bytes(take(buf, next(4))));
        if cmn & ATTR_CMN_ERROR != 0 && u32::from_ne_bytes(take(buf, next(4))) != 0 {
          continue;
        }

        let mut e = Entry {
          name: OsString::new(),
          is_dir: false,
          is_link: false,
          dev: 0,
          ino: 0,
          links: 1,
          size: 0,
          mtime: 0,
          mount: false,
        };
        if cmn & libc::ATTR_CMN_NAME != 0 {
          let base = next(8);
          let start = base.saturating_add_signed(i32::from_ne_bytes(take(buf, base)) as isize);
          let len = u32::from_ne_bytes(take(buf, base + 4)) as usize;
          let name = &buf[start..start + len.saturating_sub(1)];
          e.name = OsString::from_vec(name.to_vec());
        }

        if cmn & libc::ATTR_CMN_DEVID != 0 {
          e.dev = i32::from_ne_bytes(take(buf, next(4))) as u64;
        }

        if cmn & libc::ATTR_CMN_OBJTYPE != 0 {
          let kind = u32::from_ne_bytes(take(buf, next(4)));
          (e.is_dir, e.is_link) = (kind == VDIR, kind == VLNK);
        }

        // a timespec: seconds, then nanoseconds
        if cmn & libc::ATTR_CMN_MODTIME != 0 {
          e.mtime = i64::from_ne_bytes(take(buf, next(16)));
        }

        if cmn & libc::ATTR_CMN_FILEID != 0 {
          e.ino = u64::from_ne_bytes(take(buf, next(8)));
        }

        if dir & libc::ATTR_DIR_MOUNTSTATUS != 0 {
          e.mount = u32::from_ne_bytes(take(buf, next(4))) & libc::DIR_MNTSTATUS_MNTPOINT != 0;
        }

        if dir & libc::ATTR_DIR_ALLOCSIZE != 0 {
          e.size = i64::from_ne_bytes(take(buf, next(8))).max(0) as u64;
        }

        if file & libc::ATTR_FILE_LINKCOUNT != 0 {
          e.links = u32::from_ne_bytes(take(buf, next(4))).into();
        }

        if file & libc::ATTR_FILE_ALLOCSIZE != 0 {
          e.size = i64::from_ne_bytes(take(buf, next(8))).max(0) as u64;
        }

        if !e.name.is_empty() {
          out.push(e);
        }
      }
    }
  })
}

/// `N` bytes of `buf` from `at`.
#[cfg(target_os = "macos")]
fn take<const N: usize>(buf: &[u8], at: usize) -> [u8; N] {
  let mut x = [0; N];
  x.copy_from_slice(&buf[at..at + N]);
  x
}

#[cfg(test)]
pub(crate) mod tests {
  use std::io::Write;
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

  /// Sets the modification time of the file or folder at `path`, in seconds since the epoch.
  pub(crate) fn set_mtime(path: &Path, secs: u64) {
    let f = fs::File::open(path).unwrap();
    f.set_modified(std::time::UNIX_EPOCH + Duration::from_secs(secs)).unwrap();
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
    assert!(find(&tree, 0, "sym").is_link && !find(&tree, 0, "big").is_link);
    assert_eq!(tree.nodes[0].items, 3);
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn keeps_the_newest_change_inside_a_folder() {
    let dir = tmp("mtime");
    fs::create_dir_all(dir.join("a/b/c")).unwrap();
    fs::create_dir(dir.join("old")).unwrap();
    for x in ["a/b/c/new", "a/b/old", "old/file"] {
      fs::write(dir.join(x), b"x").unwrap();
    }

    for x in ["a/b/old", "a/b/c", "a/b", "a", "old/file", "old"] {
      set_mtime(&dir.join(x), 1_000_000_000);
    }

    set_mtime(&dir.join("a/b/c/new"), 1_500_000_000);

    let sc = scan(&dir);
    let tree = sc.tree();
    let node = |tree: &Tree, path: &str| {
      let kid =
        |id: usize, name| tree.nodes[id].kids.iter().copied().find(|&k| tree.nodes[k].name == name);
      path.split('/').fold(0, |id, name| kid(id, name).unwrap())
    };
    for (path, want) in [
      ("a", 1_500_000_000),
      ("a/b", 1_500_000_000),
      ("a/b/c", 1_500_000_000),
      ("a/b/c/new", 1_500_000_000),
      ("a/b/old", 1_000_000_000),
      ("old", 1_000_000_000),
      ("old/file", 1_000_000_000),
    ] {
      assert_eq!(tree.nodes[node(&tree, path)].mtime, want, "{path}");
    }

    assert!(tree.nodes[0].mtime >= 1_500_000_000);
    drop(tree);

    // the newest file goes back in time: a rescan of its folder lowers every folder above
    set_mtime(&dir.join("a/b/c/new"), 1_000_000_000);
    let mut tree = sc.tree();
    let c = node(&tree, "a/b/c");
    sc.rescan(&mut tree, c, dir.join("a/b/c")).unwrap();
    drop(tree);
    wait(&sc);

    let tree = sc.tree();
    for path in ["a", "a/b", "a/b/c", "a/b/c/new"] {
      assert_eq!(tree.nodes[node(&tree, path)].mtime, 1_000_000_000, "{path}");
    }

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

    // the listing of the first rescan ends after the second one starts
    let first = sc.tree().nodes[0].epoch;
    sc.rescan(&mut sc.tree(), 0, dir.clone()).unwrap();
    sc.spawn(Arc::new(Job::new(&dir).unwrap()), 0, first, dir.clone());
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

  #[test]
  fn keeps_hard_linked_bytes_on_a_link_in_the_tree() {
    let dir = tmp("relink");
    fs::create_dir_all(dir.join("a")).unwrap();
    fs::create_dir_all(dir.join("b")).unwrap();
    fs::write(dir.join("a/one"), vec![1; 200_000]).unwrap();
    fs::hard_link(dir.join("a/one"), dir.join("b/two")).unwrap();

    let sc = scan(&dir);
    let size = sc.tree().nodes[0].size;
    let id = |tree: &Tree, name: &str| {
      tree.nodes[0].kids.iter().copied().find(|&k| tree.nodes[k].name == name).unwrap()
    };
    let rescan = |name: &str| {
      let mut tree = sc.tree();
      let x = id(&tree, name);
      sc.rescan(&mut tree, x, dir.join(name)).unwrap();
      drop(tree);
      wait(&sc);
    };
    let sizes = || {
      let tree = sc.tree();
      let (a, b) = (id(&tree, "a"), id(&tree, "b"));
      (tree.nodes[0].size, find(&tree, a, "one").size + find(&tree, b, "two").size)
    };

    // the rescan of b leaves the bytes on a/one
    let file = blocks(&dir.join("a/one"));
    for name in ["a", "b"] {
      rescan(name);
      assert_eq!(sizes(), (size, file), "after a rescan of {name}");
    }

    let mut f = fs::OpenOptions::new().append(true).open(dir.join("a/one")).unwrap();
    f.write_all(&[1; 1_000_000]).unwrap();
    let (grown, file) = (blocks(&dir.join("a/one")) - file, blocks(&dir.join("a/one")));
    rescan("b");
    assert_eq!(sizes(), (size + grown, file), "after the file grew");

    let mut tree = sc.tree();
    let (a, b) = (id(&tree, "a"), id(&tree, "b"));
    tree.detach(a);
    assert_eq!(tree.nodes[0].size, size + grown - blocks(&dir.join("a")));
    assert_eq!(find(&tree, b, "two").size, file);
    fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn finds_other_filesystems_below_a_folder() {
    let dir = tmp("one-fs");
    fs::create_dir_all(dir.join("a/b")).unwrap();
    assert!(one_fs(&dir).is_ok());

    // mount points right inside
    let mounts = Path::new(if cfg!(target_os = "macos") { "/System/Volumes" } else { "/" });
    assert!(one_fs(mounts).is_err());
    fs::remove_dir_all(&dir).unwrap();
  }
}
