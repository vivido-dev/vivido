# OSC 7 and OSC 22 support

Design notes for the two VT additions described in [`vt-sequences.md`](vt-sequences.md):
**OSC 7** (shell working directory) and **OSC 22** (pointer shape).

## Context

The VT-sequence audit found both unimplemented: `vte` 0.15 does not dispatch OSC 7 at all,
and OSC 22 is parsed by `vte` but landed in Vivido's unimplemented
`Handler::set_mouse_cursor_icon` no-op. With them, shells can report their current directory
— which works on Windows and reflects shell-tracked state where the
`foreground_process_path` OS probe fails or returns `None` — and applications can request a
pointer shape such as `progress` during long operations.

## Design

- **Parser reuse.** OSC 7 is captured by widening `OscNotificationParser`
  (`src/osc_notification.rs`) to a general `OscMessage` output. The existing scanner already
  handles split reads, OSC-inside-DCS nesting, BEL/ST terminators, 8 KiB bounding with
  resynchronization, and a nested-`vte` top-level confirmation; duplicating it would be
  strictly worse. The scanner is observe-only — bytes still reach `vte`, which swallows
  OSC 7 harmlessly.
- **Host validation.** Reports retain their URI host. An empty host, `localhost`, or this
  machine's hostname (ASCII case-insensitive) identifies a directory eligible for local launches.
  Other hosts identify the remote shell's directory namespace for UI labels and IPC automation.
- **URL shape.** The `file://` scheme is matched case-insensitively. The path starts at the
  first slash after the authority and is percent-decoded to control-free UTF-8.
- **Cursor precedence.** One shared resolver decides the visible pointer:
  message bar → highlighted hint → application OSC 22 shape → mouse-report arrow (`Default`)
  → `Text`. The application shape outranks the mouse-report arrow because the primary OSC 22
  users are TUI applications that also enable mouse reporting. `vte::ansi::CursorIcon` and
  `winit::window::CursorIcon` are the same `cursor-icon` crate type, so `src/terminal/`
  stores the re-exported form and stays winit-free.
- **Reset.** `RIS` clears both states; it also emits `MouseCursorDirty` now, fixing a
  pre-existing staleness where resetting mouse-report modes never refreshed the pointer.
- **Events.** A changed OSC 7 report emits `Event::WorkingDirectory`. IPC forwards it as
  `directory_changed` with the host and path.

## Consumers

- Interactive `pwsh` and Windows PowerShell launches install an OSC 7 prompt hook after profiles
  load. It calls the existing prompt and reports the current filesystem directory at each prompt;
  profile files are not edited. Explicit scripts, commands, and noninteractive launches are left
  unchanged.

- `WindowContext::display_directory` preserves the shell-reported namespace for labels, including
  WSL paths such as `/home/dev/project` that Windows cannot use as native launch directories.
  Vivida refreshes automatic tab labels from this value as directory reports arrive.

- IPC `inspect` exposes the reported host, path, and locality in `reported_directory`.
  The `current_directory` field shows the reported path and falls back to the foreground-process
  probe when the shell has yet to report one.
- New windows inherit a usable local OSC 7 directory before falling back to the probe.
- Relative file hyperlinks, `file:` hints, and `./` or `../` paths resolve against a usable local OSC 7 directory.
  File hints that would require resolving a foreign host's path are skipped.

## Verification

From `vivido/`:

```sh
cargo fmt --all --check
cargo check --workspace --all-targets
cargo test --workspace --all-targets
cargo clippy --workspace --all-targets -- -D warnings
```

Manual smoke: `printf '\e]22;progress\a'` / `printf '\e]22;text\a'`;
`printf '\e]7;file://%s%s\a' "$HOST" "$PWD"` then IPC `inspect` → `current_directory` (a
subscribed client sees `directory_changed`). A `vvssh` report appears in `reported_directory` with
`local: false`.
