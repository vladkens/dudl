// Copyright (c) vladkens | MIT License | https://github.com/vladkens/dudl
//! Background scan of a directory into a shared tree of allocated sizes, which the UI reads while
//! the scan goes on.

use std::collections::HashSet;
use std::ffi::OsString;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering::SeqCst;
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
  /// A symlink, not followed.
  pub is_link: bool,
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
      is_link: false,
      err: false,
      other_fs: false,
    };
    let tree = Mutex::new(Tree { nodes: vec![node] });
    let scan = Arc::new(Self { tree, pending: AtomicUsize::new(0) });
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
      Err(_) => tree.nodes[id].err = true,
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
    let entries = read_dir(path)?;
    let nodes = entries.into_iter().map(|x| {
      let other_fs = x.is_dir
        && (x.mount || !self.devs.contains(&x.dev) || self.skip.contains(&path.join(&x.name)));

      // a hard-linked file takes space once
      let first = x.is_dir
        || x.links < 2
        || self.seen.lock().unwrap_or_else(PoisonError::into_inner).insert((x.dev, x.ino));
      let size = if first && !other_fs { x.size } else { 0 };
      let (name, is_dir, is_link) = (x.name, x.is_dir, x.is_link);
      let (items, kids, err) = (0, vec![], false);
      Node { name, size, items, parent: NONE, kids, is_dir, is_link, err, other_fs }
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
    assert!(find(&tree, 0, "sym").is_link && !find(&tree, 0, "big").is_link);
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
