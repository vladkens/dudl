<div align="center">

<img src="docs/brand/header.png" alt="dudl" width="600" />

**See what fills your disk and delete it, in a terminal**

[<img src="https://badges.ws/github/release/vladkens/dudl" alt="version" />](https://github.com/vladkens/dudl/releases)
[<img src="https://badges.ws/github/license/vladkens/dudl" alt="license" />](https://github.com/vladkens/dudl/blob/main/LICENSE)
[<img src="https://badges.ws/badge/-/buy%20me%20a%20coffee/ff813f?icon=buymeacoffee&label" alt="donate" />](https://buymeacoffee.com/vladkens)

</div>

dudl (disk usage, deep look) lists what fills a folder by size while the scan is still running, so you can open, look into and delete the biggest things at once. It runs on macOS and Linux, servers over ssh too, like ncdu or gdu.

<div align="center">
  <img src="https://github.com/vladkens/dudl/blob/assets/dudl-v0.1.webp?raw=true" alt="dudl in a terminal: open folders, delete a cache, view a file, sort" />
</div>

## 🌟 Features

- ⚡ **A fast scan**: 2.7 million files in about 7 s on a Mac, the list fills in as it goes
- 📊 Items, age, share and size by each name; a folder's age is its newest change
- 🗑️ **Delete for good or move to the Trash**, always after a confirmation
- 👀 **A file viewer**: code in the terminal's colors, long lines wrapped, binaries in hex
- 🔎 An info panel under the list with the owner, permissions and dates of the selection
- ⌨️ Arrows or `h` `j` `k` `l` and the mouse; keys work in Russian and Ukrainian layouts
- 🎨 **Your terminal's colors**: dudl uses only its theme's ANSI colors
- 🐧 On a Linux server, `c` copies a path through the terminal, over ssh too
- 🦀 One Rust binary

Requires macOS on Apple silicon, or Linux on x86-64 or arm64.

## 📥 Installation

Install with [Homebrew](https://brew.sh/):

```sh
brew install vladkens/tap/dudl
```

On Linux, or on a Mac without Homebrew:

```sh
curl -fsSL https://raw.githubusercontent.com/vladkens/dudl/main/scripts/install.sh | sh
```

The script checks the download's SHA-256 and puts `dudl` into `/usr/local/bin` if you may write there, else into `~/.local/bin`, without sudo. `DUDL_VERSION=v0.1.0` or `DUDL_INSTALL_DIR=DIR` before `sh` picks another release or folder; `DUDL_VERSION=dev` takes the build of main.

<details>
<summary>Build from the sources</summary>

```sh
git clone https://github.com/vladkens/dudl && cd dudl
make build   # target/release/dudl
```

</details>

## 🚀 Usage

```sh
dudl [PATH]   # the current folder by default
```

- `↑↓` or `j` `k` move, `g` `G` jump to the first or last entry
- `→` `l` open a folder or view a file, `←` `h` go back
- `d` delete for good or move to the Trash, after a confirmation
- `i` the info panel, `c` copy the path, `e` show in Finder on macOS
- `s` sort by size, name or item count, `r` rescan, `Esc` close a window, `q` quit
- mouse: click a header to sort, a row to select, the selected folder to open

`?` in dudl and `dudl --help` list all keys.

Sizes are allocated space, as `du` counts it: a hard-linked file counts once, and a symlink shows where it points and is not followed. A folder with another filesystem mounted inside is not removed. On Linux the Trash is the one desktops use (`~/.local/share/Trash`, or `.Trash-UID` at the top of another filesystem), which nothing empties on a server. On macOS, give the terminal Full Disk Access to read every folder.

## 🔍 See also

- [ncdu](https://dev.yorhel.nl/ncdu), the classic disk usage browser in a terminal
- [gdu](https://github.com/dundee/gdu), a fast one in Go
- [dua](https://github.com/Byron/dua-cli), an interactive one in Rust
- [dust](https://github.com/bootandy/dust), a tree of the biggest folders in Rust

## 🤝 Contributing

Pull requests are welcome, including ones made with agents: point yours at [AGENTS.md](AGENTS.md).

## 📝 License

Distributed under the [MIT License](LICENSE).
