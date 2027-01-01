# Changelog

All notable changes to nnnyaz are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and the project uses
[semantic versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

### Added

- `--update` downloads the newest release archive for the current platform
  (Linux x86_64/aarch64, macOS Intel/Apple Silicon), checks its SHA-256
  checksum, and replaces the running binary. It prints a message and exits 0
  when the newest release is already installed. It uses `curl` (or `wget`) and
  `tar`.

- Graphics relay for Neovim: when `NNNYAZ_GRAPHICS_PORT`, `NNNYAZ_GRAPHICS_TOKEN`
  and `NNNYAZ_CELL_SIZE` are set, kitty and sixel preview frames are sent over a
  loopback socket to the `TonyLocP/nnnyaz.nvim` plugin, which forwards them to
  the outer terminal. `NNNYAZ_IMAGE_PROTOCOL=sixel` selects sixel in relay mode.
- A path argument that names a file now starts in its parent directory with the
  cursor on that file, matching Yazi and yazi.nvim.
- `<A-p>` properties/chmod overlay with an editable octal mode for the hovered
  entry or selection, undoable with `u`.
- `<A-d>` default-app menu built from configured openers. It writes first-match
  rules into both nnnyaz and Yazi configs inside marker-delimited blocks and
  updates the XDG default on Linux.
- `u` undo history for copy, move, rename, trash, symlink/hardlink, and chmod.
  Partial undos stay on the stack and never overwrite an existing destination.
- `Ctrl+y` in the rename prompt copies the selected text, or the whole edited
  name when nothing is selected, to the clipboard.
- `Esc` in the rename prompt enters a Vim-style normal mode with common
  motions, `d`/`c`/`y` operators, `p`/`P`, `r`, `u`, and `i`/`a`/`I`/`A`.
  `v`/`V` start a visual selection that the same motions extend and the
  operators act on. `Esc` again or `Ctrl+c` cancels; Enter still saves.

### Changed

- Text preview syntax highlighting uses the terminal's ANSI colors (the same
  ANSI tmTheme as Yazi), not the hard-coded Catppuccin Mocha theme.
- The Neovim plugin moved to `TonyLocP/nnnyaz.nvim`; the bundled
  `lua/nnnyaz/init.lua` and `plugin/nnnyaz.lua` were removed.
- Preview images are shared with `Arc` between the memory cache, the display
  state, and the background cache writer, so viewing and cache fills no longer
  deep-copy decoded pixels.
- The fallback preview cache now keeps at most 64 MiB (256 files) instead of
  512 files, evicting the oldest entries first.

### Fixed

- Neovim launches no longer stall for about two seconds waiting for terminal
  cell-size and graphics replies. nnnyaz skips those probes in a nested pty
  (Neovim's `:terminal`), and it skips the font and shared-memory probes
  entirely when image previews are disabled.
- `<A-d>` default-app changes keep utility openers such as `open`, `reveal`, and
  `set-wallpaper` from the rule they override, so they remain in `O`/`Shift+O`.
- The open-with menu shows opener descriptions such as `Doom Emacs` instead of
  internal names like `desktop_doom_emacs`.
- Delete confirmations now accept LF as Enter. Some terminals send LF rather
  than CR, which crossterm reports as Ctrl+J in raw mode; it previously
  canceled the prompt.
- Image previews inside tmux detect foot through tmux's client terminal name.
  The pane's `TERM`, DA1 reply, and inherited Kitty/Ghostty variables describe
  tmux or where the server started, so foot's Sixel support was previously
  missed or overridden and previews stayed disabled.
- The shipped fish wrapper enables tmux graphics passthrough only for the pane
  running nnnyaz and restores the previous setting on exit. A global
  `allow-passthrough` setting is no longer needed.

## [0.1.1] - 2026-11-20

### Added

- Help-search queries now use the rename prompt's editing keys: `Ctrl+W` word
  delete, `Ctrl+U`/`Ctrl+K` kills, `Ctrl+Z` undo, `Ctrl+A`/`Ctrl+E` movement,
  and shift-based selection.
- Confirmation prompts accept `Enter` as well as `y`.
- A CLI smoke test for `--help` and `--version`.
- Bash, zsh, and fish completions plus a man page, included in release
  archives.
- `--generate-config` prints a commented default `config.toml` to stdout.
- CI checks the declared MSRV (1.89) and audits dependencies with `cargo audit`.
- `--check-config` reports config warnings and exits 1 when any are found.
- A shipped fish wrapper (`wrappers/nnnyaz.fish`) provides cd-on-quit and defines
  the `f` alias while leaving `y` for yazi.

### Changed

- Session, marks, history, and cwd files are written atomically via a sibling
  temp file, so a crash cannot leave a truncated state file.
- The crate forbids `unsafe` code.
- Large directories collect entry metadata in parallel (bounded to 16 workers),
  preserving readdir order and all existing metadata-dependent behavior.
- The crate version is now 0.1.1.

## [0.1.0] - 2026-11-18

Initial release.

### Added

- Yazi-style modal navigation with `mgr`, prefix keymaps, tabs, marks, and
  nnn bookmarks.
- nnn startup and display flags, including sort, linemode, bookmarks,
  sessions, history, filtering, locking, and the picker.
- Native preview pane for text, images (Kitty and Sixel), PDFs, fonts,
  archives, hex dumps, and media, with an on-disk cache.
- Yazi-compatible `keymap.toml`, `[opener]`/`[open]` rules, `[help]`, and
  `[which]` configuration.
- TOML configuration plus an optional `init.lua` API.
- Trash with restore and empty, background tasks with progress and
  cancellation, bulk rename, and file operations.
- Picker mode for shell pipelines (`--chooser-file`, `-p`, `-0`).
- MIT license and third-party notices.

[Unreleased]: https://github.com/TonyLocP/nnnyaz/compare/v0.1.1...HEAD
[0.1.1]: https://github.com/TonyLocP/nnnyaz/releases/tag/v0.1.1
[0.1.0]: https://github.com/TonyLocP/nnnyaz/releases/tag/v0.1.0
