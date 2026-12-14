## v0.1.0 – 2026-12-14

### Features

- Added `dudl [PATH]`, a terminal UI that scans a folder in the background and lists what is inside by size while the scan runs, without leaving its filesystem; sizes are allocated space as `du` counts it, a hard-linked file once (#1)
- Added a fast scan: on macOS through `getattrlistbulk`, 2.7 million files in about 7 s (#1)
- Added the items, age, share and size of each entry next to its name, the free disk space and the scan's time above the list, and the open folder with its size below it (#4, #8)
- Added moving with the arrows or `h` `j` `k` `l`, sorting by size, name or item count, a rescan of the open folder, and the mouse to sort, select and open (#1, #4, #7)
- Added deleting the selected entry after a confirmation, for good or to the Trash, with the selection kept in place; a folder with another filesystem mounted inside is not removed (#1, #5, #9)
- Added an info panel under the list with the owner, permissions and dates of the selection (#4)
- Added a file viewer: code colored in the terminal's colors with long lines wrapped, a binary file as a hex dump, a big file by its first megabyte (#6)
- Added copying the path, through the terminal on Linux so it works over ssh, and showing the entry in Finder on macOS (#1)
- Added keys that work in a Russian or Ukrainian layout (#1)
- Added installation with Homebrew on Apple silicon Macs, `brew install vladkens/tap/dudl`, and with a script on Linux (#2, #3)

**Full Changelog**: https://github.com/vladkens/dudl/commits/v0.1.0
