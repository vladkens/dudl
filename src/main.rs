// Copyright (c) vladkens | MIT License | https://github.com/vladkens/dudl
//! dudl (disk usage, deep look) finds what takes space and deletes it. Parses the command line
//! and starts the UI.

mod scan;
mod trash;
mod tui;
mod view;

use std::path::PathBuf;
use std::process::ExitCode;

const HELP: &str = concat!(
  "dudl ",
  env!("CARGO_PKG_VERSION"),
  ": see what fills your disk and delete it, in a terminal UI

Usage: dudl [PATH]

Scans PATH (the current folder by default) without leaving its filesystem
and lists what is inside, biggest first.

Keys:
  ↑↓ j k     move              d       delete or Trash, after a confirmation
  → l        open, view file   e       show in Finder (macOS)
  ← h        back              c       copy the path
  g G        first, last       s       sort by size, name, items
  i          info panel        r       rescan this folder
  esc        close panel       q       quit
                               ?       keys and mouse

Mouse: click a header to sort, a row to select, the selected folder to open;
the wheel moves the selection.

Options:
  -h, --help     Print help
  -V, --version  Print version

Docs: ",
  env!("CARGO_PKG_REPOSITORY")
);

fn main() -> ExitCode {
  let path = match parse_args() {
    Ok(x) => x,
    Err(code) => return code,
  };

  let root = match path.canonicalize() {
    Ok(x) if x.is_dir() => x,
    Ok(_) => return fail(&format!("{}: not a folder", path.display())),
    Err(e) => return fail(&format!("{}: {e}", path.display())),
  };

  match tui::run(root) {
    Ok(()) => ExitCode::SUCCESS,
    Err(e) => fail(&e.to_string()),
  }
}

/// The folder to scan, or the exit code once help, the version or a usage error is printed.
fn parse_args() -> Result<PathBuf, ExitCode> {
  let mut path = None;
  for arg in std::env::args_os().skip(1) {
    match arg.to_str() {
      Some("-h" | "--help") => return Err(show(HELP)),
      Some("-V" | "--version") => return Err(show(&format!("dudl {}", env!("CARGO_PKG_VERSION")))),
      Some(x) if x.starts_with('-') && x.len() > 1 => {
        return Err(usage(&format!("unknown option {x}")));
      }
      _ if path.is_some() => return Err(usage("give one path")),
      _ => path = Some(PathBuf::from(&arg)),
    }
  }

  Ok(path.unwrap_or_else(|| ".".into()))
}

fn show(text: &str) -> ExitCode {
  println!("{text}");
  ExitCode::SUCCESS
}

fn usage(text: &str) -> ExitCode {
  eprintln!("dudl: {text}, see dudl --help");
  ExitCode::from(2)
}

fn fail(text: &str) -> ExitCode {
  eprintln!("dudl: {text}");
  ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn help_fits_80_columns() {
    assert!(HELP.starts_with(&format!("dudl {}: ", env!("CARGO_PKG_VERSION"))));
    assert!(HELP.ends_with("Docs: https://github.com/vladkens/dudl"));
    for x in HELP.lines() {
      assert!(x.chars().count() <= 80, "wider than 80 columns: {x}");
    }
  }
}
