// Copyright (c) vladkens | MIT License | https://github.com/vladkens/dudl
//! Moves a file or folder to the Trash: Finder's on macOS, the freedesktop.org one on Linux.

use std::io;
use std::path::{Path, PathBuf};

/// Moves the file or folder at `path` to the Trash of its disk, one rename, and returns where it
/// went. Finder can put it back.
#[cfg(target_os = "macos")]
pub fn trash(path: &Path) -> io::Result<PathBuf> {
  use std::ffi::{CStr, CString, OsString, c_char, c_void};
  use std::os::unix::ffi::{OsStrExt, OsStringExt};

  type Id = *mut c_void;
  type Sel = *const c_void;

  #[link(name = "Foundation", kind = "framework")]
  unsafe extern "C" {}

  #[link(name = "objc")]
  unsafe extern "C" {
    fn objc_getClass(name: *const c_char) -> Id;
    fn sel_registerName(name: *const c_char) -> Sel;
    fn objc_msgSend();
    fn objc_autoreleasePoolPush() -> *mut c_void;
    fn objc_autoreleasePoolPop(pool: *mut c_void);
  }

  /// objc_msgSend as a function of the method's own type: it takes the method's arguments as is.
  unsafe fn send<F: Copy>() -> F {
    // SAFETY: F is a function pointer type, the size of the address copied
    unsafe { std::mem::transmute_copy(&(objc_msgSend as *const ())) }
  }

  let is_dir = std::fs::symlink_metadata(path)?.is_dir();
  let raw = CString::new(path.as_os_str().as_bytes())?;

  // NSFileManager's trashItemAtURL, which also leaves what Finder's Put Back reads
  // SAFETY: each send is typed as its method, sent to what has it (nil returns nil); the pointers
  // live through the calls, and results are read before their autorelease pool is popped
  unsafe {
    let get: unsafe extern "C" fn(Id, Sel) -> Id = send();
    let url: unsafe extern "C" fn(Id, Sel, *const c_char, bool, Id) -> Id = send();
    let trash: unsafe extern "C" fn(Id, Sel, Id, *mut Id, *mut Id) -> bool = send();
    let chars: unsafe extern "C" fn(Id, Sel) -> *const c_char = send();
    let sel = |x: &CStr| sel_registerName(x.as_ptr());
    let bytes = |x: Id, method: &CStr| {
      let at = chars(x, sel(method));
      (!at.is_null()).then(|| CStr::from_ptr(at).to_bytes().to_vec())
    };

    let pool = objc_autoreleasePoolPush();
    let fm = get(objc_getClass(c"NSFileManager".as_ptr()), sel(c"defaultManager"));
    let nsurl = objc_getClass(c"NSURL".as_ptr());
    let make = sel(c"fileURLWithFileSystemRepresentation:isDirectory:relativeToURL:");
    let at = url(nsurl, make, raw.as_ptr(), is_dir, std::ptr::null_mut());

    let (mut to, mut err) = (std::ptr::null_mut(), std::ptr::null_mut());
    let res = match trash(fm, sel(c"trashItemAtURL:resultingItemURL:error:"), at, &mut to, &mut err)
    {
      true => bytes(to, c"fileSystemRepresentation")
        .map(|x| PathBuf::from(OsString::from_vec(x)))
        .ok_or_else(|| io::Error::other("the Trash did not say where it went")),
      false => {
        let text = bytes(get(err, sel(c"localizedDescription")), c"UTF8String");
        let text = text.map(|x| String::from_utf8_lossy(&x).into_owned());
        Err(io::Error::other(text.unwrap_or_else(|| "the Trash refused it".into())))
      }
    };

    objc_autoreleasePoolPop(pool);
    res
  }
}

/// Moves the file or folder at `path` to the Trash of its filesystem, one rename, and returns
/// where it went: the home Trash, or one at the top of another filesystem, as the desktops do
/// (https://specifications.freedesktop.org/trash-spec/1.0/).
#[cfg(not(target_os = "macos"))]
pub fn trash(path: &Path) -> io::Result<PathBuf> {
  use std::os::unix::fs::MetadataExt;

  let dev = std::fs::symlink_metadata(path)?.dev();
  let home = std::env::var_os("XDG_DATA_HOME")
    .map(PathBuf::from)
    .filter(|x| x.is_absolute())
    .or_else(|| Some(PathBuf::from(std::env::var_os("HOME")?).join(".local/share")))
    .ok_or_else(|| io::Error::other("no home folder"))?
    .join("Trash");

  // the home Trash may not exist yet: its disk is that of the folder it will be made in
  let near = home.ancestors().find(|x| x.exists()).unwrap_or(Path::new("/"));
  if std::fs::metadata(near)?.dev() == dev {
    return move_to(path, &home, None);
  }

  let top = top(path, dev);
  move_to(path, &top_trash(&top)?, Some(&top))
}

/// The top folder of filesystem `dev`, which `path` is on.
#[cfg(not(target_os = "macos"))]
fn top(path: &Path, dev: u64) -> PathBuf {
  use std::os::unix::fs::MetadataExt;

  let same = |x: &&Path| std::fs::metadata(x).is_ok_and(|m| m.dev() == dev);
  path.ancestors().skip(1).take_while(same).last().unwrap_or(path).to_path_buf()
}

/// The Trash at the top of a filesystem: `.Trash/UID` when the admin made `.Trash` a sticky
/// folder for all, else `.Trash-UID`.
#[cfg(not(target_os = "macos"))]
fn top_trash(top: &Path) -> io::Result<PathBuf> {
  use std::os::unix::fs::{DirBuilderExt, MetadataExt};

  // SAFETY: getuid has no preconditions and cannot fail
  let uid = unsafe { libc::getuid() };
  let shared = top.join(".Trash");
  let sticky =
    std::fs::symlink_metadata(&shared).is_ok_and(|m| m.is_dir() && m.mode() & libc::S_ISVTX != 0);
  // another user's folder or a symlink under the name is not ours to fill
  let ours = |x: &Path| std::fs::symlink_metadata(x).is_ok_and(|m| m.is_dir() && m.uid() == uid);
  let make = |x: &Path| std::fs::DirBuilder::new().mode(0o700).create(x);
  let dir = shared.join(uid.to_string());
  if sticky && (make(&dir).is_ok() || ours(&dir)) {
    return Ok(dir);
  }

  let dir = top.join(format!(".Trash-{uid}"));
  if let Err(e) = make(&dir)
    && e.kind() != io::ErrorKind::AlreadyExists
  {
    return Err(e);
  }

  match ours(&dir) {
    true => Ok(dir),
    false => Err(io::Error::other(format!("{} is not this user's Trash", dir.display()))),
  }
}

/// Moves `path` into Trash folder `dir`: its `.trashinfo` claims a free name first, then the
/// rename. A top Trash keeps the path from its `top`.
#[cfg(not(target_os = "macos"))]
fn move_to(path: &Path, dir: &Path, top: Option<&Path>) -> io::Result<PathBuf> {
  use std::ffi::OsStr;
  use std::io::Write;
  use std::os::unix::ffi::OsStrExt;
  use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};

  let (files, info) = (dir.join("files"), dir.join("info"));
  for x in [&files, &info] {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(x)?;
  }

  let name = path.file_name().ok_or_else(|| io::Error::other("no name to keep in the Trash"))?;

  // a file name has 255 bytes: room for `.trashinfo` and a number, cut where a character starts;
  // the info keeps the whole name
  let name = name.as_bytes();
  let mut cut = name.len().min(255 - ".trashinfo".len() - ".1000000".len());
  while cut < name.len() && cut > 0 && name[cut] & 0xC0 == 0x80 {
    cut -= 1;
  }

  let name = OsStr::from_bytes(&name[..cut]);
  let orig = top.and_then(|x| path.strip_prefix(x).ok()).unwrap_or(path);
  let text = format!("[Trash Info]\nPath={}\nDeletionDate={}\n", escape(orig), now());
  for n in 1u32.. {
    let mut free = name.to_os_string();
    if n > 1 {
      free.push(format!(".{n}"));
    }

    let to = files.join(&free);
    free.push(".trashinfo");
    let entry = info.join(free);
    let mut f =
      match std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(&entry) {
        Ok(f) => f,
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
        Err(e) => return Err(e),
      };

    // something left in files/ without its info still holds the name
    let res = match to.symlink_metadata() {
      Ok(_) => Err(io::ErrorKind::AlreadyExists.into()),
      Err(_) => f.write_all(text.as_bytes()).and_then(|()| std::fs::rename(path, &to)),
    };

    match res {
      Ok(()) => return Ok(to),
      Err(e) => {
        _ = std::fs::remove_file(&entry);
        if e.kind() != io::ErrorKind::AlreadyExists {
          return Err(e);
        }
      }
    }
  }

  Err(io::Error::other("no free name in the Trash"))
}

/// A path as a URL path: bytes other than letters, digits and `-._~/` as `%XX`.
#[cfg(not(target_os = "macos"))]
fn escape(path: &Path) -> String {
  use std::os::unix::ffi::OsStrExt;

  let keep = |b: u8| b.is_ascii_alphanumeric() || b"-._~/".contains(&b);
  let bytes = path.as_os_str().as_bytes().iter();
  bytes.map(|&b| if keep(b) { char::from(b).to_string() } else { format!("%{b:02X}") }).collect()
}

/// The local time as the Trash keeps it: `2026-12-14T21:05:10`.
#[cfg(not(target_os = "macos"))]
fn now() -> String {
  // SAFETY: a null pointer asks time only for its result
  let t = unsafe { libc::time(std::ptr::null_mut()) };
  // SAFETY: tm is plain data, all zeros is a valid value
  let mut tm: libc::tm = unsafe { std::mem::zeroed() };
  // SAFETY: both pointers are valid for the call
  unsafe { libc::localtime_r(&t, &mut tm) };
  let (year, mon, day) = (tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday);
  format!("{year}-{mon:02}-{day:02}T{:02}:{:02}:{:02}", tm.tm_hour, tm.tm_min, tm.tm_sec)
}

#[cfg(test)]
pub(crate) mod tests {
  use std::fs;

  use super::*;
  use crate::scan::tests::tmp;

  #[test]
  fn moves_a_file_and_a_folder_to_the_trash() {
    let dir = tmp("trash");
    fs::write(dir.join("a.txt"), b"x").unwrap();
    fs::create_dir(dir.join("b")).unwrap();
    fs::write(dir.join("b/c"), b"y").unwrap();
    std::os::unix::fs::symlink(dir.join("a.txt"), dir.join("link")).unwrap();

    let a = trash(&dir.join("a.txt")).unwrap();
    let b = trash(&dir.join("b")).unwrap();
    let link = trash(&dir.join("link")).unwrap();
    assert!(!dir.join("a.txt").exists() && !dir.join("b").exists());
    assert_eq!(fs::read(&a).unwrap(), b"x");
    assert_eq!(fs::read(b.join("c")).unwrap(), b"y");
    assert!(link.symlink_metadata().unwrap().is_symlink());

    // the real Trash: only what this test put there goes
    for x in [&a, &b, &link] {
      untrash(x);
    }

    assert!(trash(&dir.join("gone")).is_err());
    fs::remove_dir_all(&dir).unwrap();
  }

  /// Takes `x` out of the Trash for good, with what the freedesktop Trash keeps beside it.
  pub(crate) fn untrash(x: &Path) {
    match x.symlink_metadata().unwrap().is_dir() {
      true => fs::remove_dir_all(x).unwrap(),
      false => fs::remove_file(x).unwrap(),
    }

    if cfg!(not(target_os = "macos")) {
      let mut info = x.parent().unwrap().with_file_name("info").join(x.file_name().unwrap());
      info.as_mut_os_string().push(".trashinfo");
      fs::remove_file(info).unwrap();
    }
  }

  #[cfg(not(target_os = "macos"))]
  #[test]
  fn keeps_where_it_came_from_as_the_spec_says() {
    let dir = tmp("trashinfo");
    let trash = dir.join("Trash");
    for name in ["a b%.txt", "a b%.txt"] {
      fs::write(dir.join(name), b"x").unwrap();
      move_to(&dir.join(name), &trash, None).unwrap();
    }

    let info = fs::read_to_string(trash.join("info/a b%.txt.trashinfo")).unwrap();
    let path = format!("Path={}/a%20b%25.txt\n", escape(&dir));
    assert!(info.starts_with("[Trash Info]\n") && info.contains(&path), "{info}");
    assert!(info.lines().any(|x| x.starts_with("DeletionDate=20") && x.len() == 32), "{info}");

    // a second one of the same name gets a number, a top Trash a path from its top
    assert!(
      trash.join("files/a b%.txt.2").exists() && trash.join("info/a b%.txt.2.trashinfo").exists()
    );
    fs::create_dir(dir.join("sub")).unwrap();
    move_to(&dir.join("sub"), &trash, Some(&dir)).unwrap();
    let info = fs::read_to_string(trash.join("info/sub.trashinfo")).unwrap();
    assert!(info.contains("\nPath=sub\n"), "{info}");

    // a long name is cut to fit beside `.trashinfo`, at a character
    let long = format!("{}{}", "a".repeat(236), "é".repeat(9));
    fs::write(dir.join(&long), b"x").unwrap();
    let to = move_to(&dir.join(&long), &trash, None).unwrap();
    assert_eq!(to.file_name().unwrap(), &long[..236]);
    let info = fs::read_to_string(trash.join(format!("info/{}.trashinfo", &long[..236]))).unwrap();
    assert!(info.contains("%C3%A9%C3%A9\n"), "{info}");

    // the top of the filesystem a path is on
    let top = top(&dir, std::os::unix::fs::MetadataExt::dev(&fs::metadata(&dir).unwrap()));
    assert!(dir.starts_with(&top));
    fs::remove_dir_all(&dir).unwrap();
  }
}
