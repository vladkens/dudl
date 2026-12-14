# dudl

A terminal UI for macOS and Linux that scans a folder in the background, lists what is inside by size while the scan goes on, and deletes what the person picks, or moves it to the Trash, after a confirmation. Agents carry out each change end to end by following this file.

Each fact has one source, which this file points to: what dudl does is `readme.md` and `dudl --help`, dependencies `Cargo.toml`, checks the `Makefile`.

## Scope

- Hosts: macOS and Linux. Sizes are allocated space, as `du` counts it, and a scan stays on the filesystem it starts on.
- Nothing is deleted without a confirmation in the UI.
- Prefer a small own routine to a dependency. Change dependencies only with `cargo add` / `cargo remove` / `cargo upgrade`, never by hand.

## Code

- Start every `.rs` file with the line `// Copyright (c) vladkens | MIT License | https://github.com/vladkens/dudl`, then a `//!` doc whose first sentence says what the file does.
- Comment only what the code can't say: platform quirks, measured numbers, ordering that matters. Write code that reads like the code around it.
- Every `unsafe` block has a `// SAFETY:` line.
- The UI follows vladkens/macmon: a screen has a line above and one below with titles and key hints on them and no sides, a window over it a rounded box; `dudl vX` on the right of the top line, ANSI colors only so it follows the terminal theme.

## Tests

- `make check` (format; clippy with warnings denied; rust-lint's rules) and `make test` run before every commit.
- Unit-test what breaks silently: sizes, the totals after a delete or a rescan, keys, what the screen shows.
- The proof of a UI change is the binary in a real terminal. Delete only inside a scratch folder.

## Workflow

- Every change reaches `main` through a pull request from a `feat/<name>` branch; the person reviews and squash-merges it.
- Before committing, run `make check` and `make test`. `make prepare` rewrites files: not a check.
- Make each commit one meaningful change a person can check: one short lowercase line, no body, docs updated in the same commit.
- Ask the person only when what dudl does must change, a dependency is needed, or the request is ambiguous. Otherwise decide and say so in your report.
- Keep docs to `readme.md`, `dudl --help`, the rustdoc and `AGENTS.md`. No progress journals, run logs or disclaimer paragraphs.
