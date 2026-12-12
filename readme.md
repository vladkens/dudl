# dudl

**Disk usage, deep look: find what takes space and delete it.**

dudl scans a folder on macOS or Linux, lists what is inside by size while the scan goes on, and deletes what you pick after a confirmation. Work in progress.

## Use

```sh
dudl [PATH]
```

Scans PATH (the current folder by default) without leaving its filesystem and lists what is inside, biggest first. The list fills in while the scan goes on, and keys work from the start, in a Russian or Ukrainian layout too.

- `↑↓` or `j` `k` move, `g` `G` jump to the first or last entry
- `→` `l` `Enter` open a folder, `←` `h` `Backspace` go back
- `space` mark, `d` delete the marked entries or the selected one after you press `y`
- `s` sort by size, name or item count, `r` rescan the folder, `q` quit

Sizes are allocated space, as `du` counts it: a hard-linked file counts once, a symlink shows where it points and is not followed. On macOS, give the terminal Full Disk Access to read every folder.

## Build

```sh
make build   # target/release/dudl
```

## License

MIT
