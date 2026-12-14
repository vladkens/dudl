# dudl

**Disk usage, deep look: find what takes space and delete it.**

dudl scans a folder on macOS or Linux, lists what is inside by size while the scan goes on, and deletes what you pick, or moves it to the Trash, after a confirmation. Work in progress.

## Install

Install the latest release on macOS (Apple Silicon) or Linux (x86_64, arm64) with one command:

```sh
curl -fsSL https://raw.githubusercontent.com/vladkens/dudl/main/scripts/install.sh | sh
```

It checks the download's SHA-256 and puts `dudl` into `/usr/local/bin` if you may write there, else into `~/.local/bin`, without sudo. For another release or folder, set `DUDL_VERSION=v0.1.0` or `DUDL_INSTALL_DIR=DIR` before `sh`; `DUDL_VERSION=dev` takes the build of main.

## Use

```sh
dudl [PATH]
```

Scans PATH (the current folder by default) without leaving its filesystem and lists what is inside, biggest first. The list fills in while the scan goes on, and keys work from the start, in a Russian or Ukrainian layout too.

- `↑↓` or `j` `k` move, `g` `G` jump to the first or last entry
- `→` `l` open a folder or view a file, `←` `h` go back
- `d` delete for good or move to the Trash, after a confirmation
- `c` copy the path, `e` show in Finder on macOS
- `i` an info panel under the list that follows the selection: owner, permissions, dates; `Esc` closes it, the help and the delete dialog
- `s` sort by size, name or item count, `r` rescan the folder, `q` quit, `?` all keys
- mouse: click a header to sort, a row to select, the selected folder to open

Each row shows the items inside (a dash for a file), the age, the share of the folder and the size, next to the name. A folder's age is that of the newest change anywhere inside it; on a narrow terminal the age gives way to the name. The line above the list shows the free disk space and how long the scan took, the one below the open folder with its size and item count.

A file opens in a viewer: code colored in the terminal's own colors with long lines wrapped, a binary file as a hex dump, a big file by its first megabyte. `←` `h` or `Esc` close it.

Sizes are allocated space, as `du` counts it: a hard-linked file counts once, a symlink shows where it points and is not followed. A folder with another filesystem mounted inside is not removed. On Linux the path is copied through the terminal (OSC 52), over ssh too, and the Trash is the one desktops use (`~/.local/share/Trash`, or `.Trash-UID` at the top of another filesystem), which nothing empties on a server. On macOS, give the terminal Full Disk Access to read every folder.

## Build

```sh
make build   # target/release/dudl
```

## License

MIT
