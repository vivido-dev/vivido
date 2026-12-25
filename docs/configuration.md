# Vivido configuration

Vivido reads a single [TOML](https://toml.io) configuration file at startup and (optionally)
reloads it live while running. Vivido began as a fork of Alacritty, so much of the syntax will be
familiar; this guide documents **only what Vivido actually supports**. Options that Alacritty ships
but Vivido has removed are listed under [Removed options](#removed-options) so an imported Alacritty
config does not surprise you.

Vivido has no vi mode, no X11/OpenGL backends, and no built-in box-drawing shim. Those knobs are
gone. In their place Vivido adds a GPU renderer (Vello/wgpu) and the Vivid Protocol 1.5 media side
channel, which is configured through the environment rather than this file — see
[Vivid media and the environment](#vivid-media-and-the-environment).

## Table of contents

- [File location and format](#file-location-and-format)
- [`general`](#general)
- [`env`](#env)
- [`window`](#window)
- [`scrolling`](#scrolling)
- [`font`](#font)
- [`colors`](#colors)
- [`bell`](#bell)
- [`selection`](#selection)
- [`cursor`](#cursor)
- [`terminal`](#terminal)
- [`file_drop`](#file_drop)
- [`message_bar`](#message_bar)
- [`mouse`](#mouse)
- [`hints`](#hints)
- [`keyboard`](#keyboard)
- [`debug`](#debug)
- [Vivid media and the environment](#vivid-media-and-the-environment)
- [Removed options](#removed-options)

## File location and format

Vivido looks for `vivido.toml` in the first of these locations that exists:

| Platform | Search order |
|---|---|
| Linux / BSD | `$XDG_CONFIG_HOME/vivido/vivido.toml`, then `$XDG_CONFIG_HOME/vivido.toml`, then `~/.config/vivido/vivido.toml`, then `~/.vivido.toml`, then `/etc/vivido/vivido.toml` |
| macOS | `$XDG_CONFIG_HOME/vivido/vivido.toml`, then the same fallbacks as Linux |
| Windows | `%USERPROFILE%\.config\vivido\vivido.toml`, then `%USERPROFILE%\vivido\vivido.toml` |

TOML is the only supported configuration format. Point Vivido at an explicit file with
`vivido --config-file <path>`.

Every section is optional; unset fields use the defaults documented below. A ready-to-copy,
fully-commented starter file with every default in place ships alongside this guide as
[`vivido.toml`](vivido.toml).

### Imports

Split configuration across files with `general.import`. Paths may be absolute, `~/`-relative, or
relative to the importing file. Later imports and the importing file override earlier ones. Imports
nest up to 5 levels deep.

```toml
[general]
import = [
  "~/.config/vivido/theme.toml",
  "~/.config/vivido/keys.toml",
]
```

### Live reload

With `general.live_config_reload = true` (the default), Vivido watches the loaded file(s) and
reapplies changes on save — no restart needed.

## `general`

Miscellaneous top-level options. They live under `[general]` to avoid TOML's usual root-level
key ordering pitfalls.

| Field | Type | Default | Description |
|---|---|---|---|
| `import` | array of strings | `[]` | Additional config files to merge in. See [Imports](#imports). |
| `working_directory` | string | *inherit* | Directory the shell starts in. Unset inherits Vivido's working directory. |
| `live_config_reload` | bool | `true` | Reapply the config automatically when the file changes. |
| `ipc_socket` | bool | `true` | Offer the automation IPC endpoint (`vivido msg …`). An owner-only Unix socket on Linux/macOS, an owner-only named pipe on Windows. `--socket` and `--headless` enable it regardless of this setting. |

```toml
[general]
live_config_reload = true
working_directory = "~/work"
```

## `message_bar`

Warnings and errors are shown in a footer that grows to fit the wrapped message text. Warnings are
dismissed automatically; errors remain until the `[X]` button is clicked or the
`ClearLogNotice` action is invoked.

| Field | Type | Default | Description |
|---|---|---|---|
| `warning_timeout` | integer (s) | `5` | Seconds before a warning is dismissed. `0` keeps warnings visible until dismissed manually. |

```toml
[message_bar]
warning_timeout = 5
```

## `env`

A table of environment variables exported to every process Vivido spawns. Useful for `TERM`,
`WINIT_*`, locale, and similar.

```toml
[env]
TERM = "vivido"
WINIT_X11_SCALE_FACTOR = "1.0"
```

Vivido uses the `vivido` terminfo entry when installed and falls back to `xterm-256color`. When
`vvssh` opens a remote login shell, it also falls back if the remote host does not have Vivido's
terminfo entry; SSH forwards `TERM`, but not a locally materialized terminfo database.

## `window`

| Field | Type | Default | Description |
|---|---|---|---|
| `dimensions` | `{ columns, lines }` | `{ 0, 0 }` | Initial size in cells. **Both** must be non-zero to take effect. |
| `position` | `{ x, y }` | *auto* | Startup position in physical pixels. Unset lets the window manager decide. |
| `padding` | `{ x, y }` | `{ 3, 3 }` | Blank space around the grid, in pixels (scaled by DPI). |
| `dynamic_padding` | bool | `false` | Distribute leftover space evenly as extra padding. |
| `decorations` | enum | `Full` | `Full`, `None`, `Transparent`, or `Buttonless`. |
| `opacity` | float `0.0`–`1.0` | `1.0` | Background opacity. Requires a compositor that honors it. |
| `blur` | bool | `false` | Request background blur (macOS and KDE Wayland). |
| `startup_mode` | enum | `Windowed` | `Windowed`, `Maximized`, `Fullscreen`, or `SimpleFullscreen`. |
| `title` | string | `"Vivido"` | Initial window title. |
| `dynamic_title` | bool | `true` | Let applications change the title via escape sequences. |
| `class` | `{ general, instance }` or string | `"Vivido"` | Wayland `app_id` / window class. A bare string sets `instance`. |
| `decorations_theme_variant` | enum | *system* | Force `Light` or `Dark` server-side decorations. |
| `resize_increments` | bool | `false` | Snap resizes to whole cells. |
| `option_as_alt` | enum | `None` | **macOS only.** Treat `OnlyLeft`, `OnlyRight`, `Both`, or `None` of the Option keys as Alt. |
| `level` | enum | `Normal` | `Normal` or `AlwaysOnTop`. |

```toml
[window]
padding = { x = 3, y = 3 }
opacity = 0.95
decorations = "Full"
startup_mode = "Windowed"

[window.dimensions]
columns = 120
lines = 32

[window.class]
general = "Vivido"
instance = "Vivido"
```

> On Linux, Vivido is Wayland-only. `option_as_alt` applies to macOS; window class maps to the
> Wayland `app_id`.

> In [headless mode](headless.md) there is no window manager and no monitor. `dimensions` still
> applies and still derives its pixel size from font metrics, and `padding` still affects the grid;
> `position`, `decorations`, `opacity`, `blur`, `startup_mode`, `level`, and
> `decorations_theme_variant` have nothing to act on. `--headless-size WIDTHxHEIGHTpx` bypasses
> `dimensions` and sets the render surface directly; the scale factor is fixed at 1.0.

## `scrolling`

| Field | Type | Default | Description |
|---|---|---|---|
| `history` | integer | `10000` | Scrollback lines retained. Maximum `100000`. |
| `multiplier` | integer | `3` | Lines scrolled per wheel/step increment. |
| `scrollbar` | boolean | `true` | Show the overlay scrollbar while scrolling, dragging it, or hovering its gutter. Never shown on the alternate screen or over pane overlays. |

```toml
[scrolling]
history = 50000
multiplier = 3
scrollbar = true
```

## `font`

Font size is in points. Style names (`"Regular"`, `"Bold"`, `"Italic"`, …) select faces within a
family; omit `style` to let the system pick.

| Field | Type | Default | Description |
|---|---|---|---|
| `normal` | `{ family, style }` | platform monospace | Base face. Family default: `monospace` (Linux), `Menlo` (macOS), `Consolas` (Windows). |
| `bold` | `{ family, style }` | derived from `normal` | Bold face; falls back to `normal.family`. |
| `italic` | `{ family, style }` | derived from `normal` | Italic face. |
| `bold_italic` | `{ family, style }` | derived from `normal` | Bold-italic face. |
| `size` | float | `11.25` | Font size in points. |
| `ligatures` | boolean | `true` | Shape compatible neighboring terminal cells using ligatures supplied by the selected font. |
| `offset` | `{ x, y }` | `{ 0, 0 }` | Extra spacing added around each cell. |
| `glyph_offset` | `{ x, y }` | `{ 0, 0 }` | Shift the glyph within its cell. |

```toml
[font]
size = 12.0
ligatures = true

[font.normal]
family = "JetBrains Mono"
style = "Regular"

[font.bold]
style = "Bold"
```

## `colors`

Colors are hex strings such as `"#1e1e2e"`. Cursor, selection, search, and hint fields also accept
the special values `"CellForeground"` and `"CellBackground"` to mirror the cell under them.

### Light theme

The bundled [Daylight theme](themes/daylight.toml) uses a warm off-white background, dark text,
readable ANSI colors, and matching selection, search, hint, and footer colors. It also requests
light window decorations.

Preview it from the Vivido repository directory:

```sh
vivido --config-file docs/themes/daylight.toml
```

To use it with your existing settings, copy `docs/themes/daylight.toml` to
`~/.config/vivido/themes/daylight.toml` (create the `themes` directory if needed). Add it to the
`import` array in your `vivido.toml`'s existing `[general]` section, or create that section:

```toml
[general]
import = ["themes/daylight.toml"]
```

Keep your other imports, placing Daylight after other themes. Colors and window settings in
`vivido.toml` override the imported theme, so remove any local overrides you want Daylight to
control. Imports are relative to `vivido.toml`, including on Windows. With live reload enabled,
saving the config applies the theme to running windows.

### Primary

```toml
[colors.primary]
foreground = "#d8d8d8"
background = "#181818"
# Optional overrides:
# bright_foreground = "#ffffff"   # used with draw_bold_text_with_bright_colors
# dim_foreground   = "#828482"
```

### Normal, bright, dim palettes

Each is the standard 8-color set (`black red green yellow blue magenta cyan white`). `dim` is
auto-derived if omitted.

```toml
[colors.normal]
black = "#181818"
red = "#ac4242"
green = "#90a959"
yellow = "#f4bf75"
blue = "#6a9fb5"
magenta = "#aa759f"
cyan = "#75b5aa"
white = "#d8d8d8"

[colors.bright]
black = "#6b6b6b"
# … red green yellow blue magenta cyan white …
```

### UI colors

| Field | Shape | Notes |
|---|---|---|
| `colors.cursor` | `{ text, cursor }` (aliases of `{ foreground, background }`) | Cursor glyph and box color. |
| `colors.selection` | `{ text, background }` | Selected text and highlight. |
| `colors.search.matches` | `{ foreground, background }` | All search matches. |
| `colors.search.focused_match` | `{ foreground, background }` | Currently focused match. |
| `colors.hints.start` | `{ foreground, background }` | First character of a hint label. |
| `colors.hints.end` | `{ foreground, background }` | Remaining hint label characters. |
| `colors.line_indicator` | `{ foreground, background }` | Scrollback/line indicator; unset follows the cell. |
| `colors.footer_bar` | `{ foreground, background }` | Search/message footer bar. |
| `colors.indexed_colors` | array of `{ index, color }` | Extend the 256-color palette; `index` must be `16`–`255`. |

### Toggles

| Field | Type | Default | Description |
|---|---|---|---|
| `colors.transparent_background_colors` | bool | `false` | Apply `window.opacity` to cells with an explicit background color too. |
| `colors.draw_bold_text_with_bright_colors` | bool | `false` | Render bold text using the bright palette. |

```toml
[colors.cursor]
text = "CellBackground"
cursor = "CellForeground"

[[colors.indexed_colors]]
index = 16
color = "#ff8700"
```

## `bell`

Vivido runs the configured visual and command bell regardless of focus. When the owning native
window is unfocused and urgency hints are enabled, Vivido also requests critical attention from
the operating system. On Wayland this rule applies to every tab in the window, including
background tabs. The compositor controls how it displays the request.

On macOS, the Dock also offers **New OS Window**, which opens a separate terminal in the home
directory. OSC 9;4 progress updates the Dock tile independently of the bell.

| Field | Type | Default | Description |
|---|---|---|---|
| `animation` | enum | `Linear` | Easing: `Ease`, `EaseOut`, `EaseOutSine`, `EaseOutQuad`, `EaseOutCubic`, `EaseOutQuart`, `EaseOutQuint`, `EaseOutExpo`, `EaseOutCirc`, `Linear`. |
| `duration` | integer (ms) | `0` | Flash length. `0` disables the visual bell. |
| `color` | hex string | `"#ffffff"` | Flash color. |
| `command` | string or `{ program, args }` | *none* | Command run when the bell rings. |

```toml
[bell]
animation = "EaseOutQuad"
duration = 100
color = "#ffffff"
command = { program = "paplay", args = ["/usr/share/sounds/freedesktop/stereo/bell.oga"] }
```

## `selection`

| Field | Type | Default | Description |
|---|---|---|---|
| `semantic_escape_chars` | string | *see below* | Characters that end a word for double-click selection. |
| `save_to_clipboard` | bool | `false` | Copy selections to the system clipboard automatically. |

```toml
[selection]
semantic_escape_chars = ",│`|:\"' ()[]{}<>\t"
save_to_clipboard = false
```

The default above keeps a path or `key=value` together as one word but splits a URL at its `:`.
Add `/`, `=`, or `;` to stop at them too, or remove `:` to keep URLs whole. See
[mouse selection](features.md#mouse-selection) for the gestures.

## `cursor`

| Field | Type | Default | Description |
|---|---|---|---|
| `style` | `{ shape, blinking }` or `shape` | `Block` / `Off` | `shape`: `Block`, `Underline`, `Beam`. `blinking`: `Never`, `Off`, `On`, `Always`. |
| `unfocused_hollow` | bool | `true` | Draw a hollow cursor when the window loses focus. |
| `thickness` | float `0.0`–`1.0` | `0.15` | Beam/underline thickness relative to the cell. |
| `blink_interval` | integer (ms) | `750` | Time between blinks (floor of 10 ms). |
| `blink_timeout` | integer (s) | `5` | Stop blinking after this idle time. `0` blinks forever. |

```toml
[cursor]
unfocused_hollow = true
thickness = 0.15

[cursor.style]
shape = "Block"
blinking = "Off"
```

## `terminal`

| Field | Type | Default | Description |
|---|---|---|---|
| `osc52` | `{ read, write }` | `{ read = "ask", write = "allow" }` | Whether programs may read and replace the clipboard through OSC 52; each is `allow`, `ask`, or `deny`. A missing key keeps its default. |
| `paste_protection` | bool | `true` | Ask before pasting text with line breaks or control characters into a program that has not enabled bracketed paste. |
| `osc_notifications` | bool | `true` | Allow OSC 9, OSC 99, and OSC 777 desktop notifications. |
| `progress` | bool | `true` | Show OSC 9;4 progress and activity reported by spinner titles. |
| `notify_on_command_finish` | enum | `Never` | Signal when a slow shell command finishes: `Never`, `Unfocused`, or `Always`. |
| `notify_on_command_finish_action` | `{ bell, notify }` | `{ bell = true, notify = false }` | How the finish signals: the normal bell, a desktop notification, or both. A missing key keeps its default. |
| `notify_on_command_finish_after` | integer (s) | `5` | How long a command must run before its finish signals. |
| `shell` | string or `{ program, args }` | *system* | Shell to launch instead of the login shell. |
| `shell_integration` | bool | `true` | Start bash, zsh, fish, and PowerShell with Vivido's integration loaded, so they report prompts, commands, and the working directory. |
| `typed_input` | bool | `false` | Enable authenticated Vivid typed input for an eligible direct macOS child at terminal launch. |

```toml
[terminal]
osc52 = { read = "ask", write = "allow" }
paste_protection = true
osc_notifications = true
progress = true
notify_on_command_finish = "Unfocused"
notify_on_command_finish_action = { bell = true, notify = true }
notify_on_command_finish_after = 5
shell = { program = "/usr/bin/fish", args = ["--login"] }
shell_integration = true
```

`ask` shows the text in question and waits for an answer; see
[paste protection](features.md#paste-protection-and-clipboard-prompts). Replacing the clipboard is
allowed by default because that is how editors copy over SSH; reading it asks because the clipboard
can hold a password. The older single-word values still work: `disabled`, `onlycopy`, `onlypaste`,
and `copypaste` mean `deny` or `allow` for each direction.

A finished command signals only when its runtime *exceeds* `notify_on_command_finish_after`, and
only when the shell emits OSC 133 integration markers — the runtime runs from the marker that starts
the command (`C`) to the finish marker (`D`), and a finish without a start never signals. The `bell`
channel rings exactly as `\x07` would (visual flash per [`bell`](#bell), urgency hint,
`bell.command`, and a `bell` automation event); the `notify` channel shows a desktop notification —
"Command Succeeded/Failed" with the runtime and exit code — which answers your own configuration
rather than a program request, so it works even with `osc_notifications = false`. Clicking it
focuses the terminal. See [command-finish notifications](features.md#command-finish-notifications).

`shell_integration` applies to a shell Vivido starts, whether the login shell, `shell`, or `-e`;
it never edits your startup files, and a changed value takes effect for the next terminal. See
[shell integration](features.md#shell-integration) for what each shell needs.

With `typed_input = true`, a direct macOS child can use `VIVIDO_TERMINAL_INPUT_ENDPOINT`
for both its Vivid control and interactive connections and explicitly offer `terminal-input-v1`.
Vivido checks the authenticated client's process identity, terminal mode, and focus, then drains
previous keyboard input before sending typed events. The optional launch policy prevents a process
inside the pane from injecting bytes into the PTY driver. Ordinary Vivid clients continue to use
`VIVID_ENDPOINT_CONTROL`. Plain OpenSSH session PTYs and Windows ConPTY use legacy PTY input.

For a direct `vrowser` command, a separate Seatbelt-protected process controls the PTY while the
browser uses its standard descriptors in its own session. This lets Chromium initialize its
helper sandboxes. Vrowser still requires `--typed-input` to request the typed lane.

To opt in over SSH, launch `vvssh --terminal-input` as the direct command in an opted-in macOS
pane. A matching `vvssh` on Linux starts and owns the application's PTY. The remote application
offers `terminal-input-v1` using `VIVIDO_TERMINAL_INPUT_ENDPOINT` for both connections and
`VIVIDO_TERMINAL_INPUT_ROOT_SECRET` for their authentication. The ordinary Vivid control and media
endpoints continue to name the macOS presenter. When the Linux helper is unavailable, vvssh opens
the usual OpenSSH session PTY.

## `file_drop`

| Field | Type | Default | Description |
|---|---|---|---|
| `paste_remote_path` | bool | `true` | After a remote receiver copies a dropped or pasted file, type its committed absolute remote path into the terminal. |

```toml
[file_drop]
paste_remote_path = true
```

`paste_remote_path` applies only to a drop that a remote `vvreceive` accepted over `vvssh`. It
makes the remote gesture end the way a local drag does — with the file's path typed at the
prompt — so an AI-agent CLI running on the remote host sees an image path and attaches it. The
path is shell-quoted only when it contains whitespace or shell metacharacters.

With the option off, Vivido does not offer the `file-drop-path-v1` profile, so the receiver never
sends a path and nothing is typed; the file is still copied. Turning it off takes effect
immediately, while turning it on applies to sessions started afterwards, because profiles are
negotiated once when a producer connects.

Dropping several files at once queues one path per file. Files that finish within the same frame
are typed in the order they were dropped; a slow transfer types its path whenever it lands.

Vivido accepts legacy iTerm2 notifications (`OSC 9 ; message ST`), urxvt notifications
(`OSC 777 ; notify ; title ; body ST`), and the core Kitty OSC 99
protocol for bounded title/body chunks, IDs, update/close, visibility policy, urgency, expiry,
sound, focus-on-click, and capability queries. Platform-specific fields are advertised only when
the desktop backend supports them. Icons, buttons, and callbacks into the PTY are not supported.

```sh
printf '\033]9;Build complete\007'
printf '\033]777;notify;Build;Complete\007'
printf '\033]99;;Build complete\033\\'
```

Programs report progress with ConEmu's `OSC 9 ; 4 ; state ; percent ST`. Vivido draws it as a
thin bar along the top edge of the terminal: `1` fills to the percent in the palette's blue, `2`
turns it red (error), `4` turns it yellow (paused), `3` shows a segment bouncing over a faint track
(busy, no percent), and `0` removes it. Error and pause keep the last percent when they carry
none. A bar with no new report for 15 seconds is removed, so a crashed tool does not leave one
behind. The bar works the same inside Vivida panes, and IPC `inspect` and the `progress_changed`
event report its state. `terminal.progress = false` turns it off.

Claude Code and Muse can report activity with a Braille spinner in their window title instead of
OSC 9;4. Vivido uses that as a busy fallback for both thinking and tool execution, without requiring
agent hooks or changing agent settings. The fallback stays visible through silent work and OSC
clears between tools, and ends when the title loses its spinner, the terminal resets, or its child
exits. Explicit percent, error, and pause reports take precedence while current. This also works
when `window.dynamic_title` is off. A program must report progress or a spinner title; elapsed
runtime alone does not start a bar, and a busy indicator does not imply a completion percentage.

Progress also shows outside the terminal. On Windows the window's taskbar button fills in the same
colour (paused and error use the shell's amber and red, and busy shows its moving indicator). On
macOS the Dock tile carries a badge — `42%`, `…` while busy, `42% ‖` when paused, `!` on error —
for the most urgent window; an error outranks a pause, which outranks running work, and among
running work the least complete wins. Vivida marks each tab with a thin strip in the same colours,
the sidebar badges each workspace, and its own taskbar button or Dock tile shows the most urgent
pane. Wayland has no portable taskbar progress, so on Linux only the in-window indicators appear.

```sh
printf '\033]9;4;1;42\007'   # 42 %
printf '\033]9;4;3\007'      # busy
printf '\033]9;4;0\007'      # remove
```

## `mouse`

| Field | Type | Default | Description |
|---|---|---|---|
| `hide_when_typing` | bool | `false` | Hide the pointer while typing. |
| `bindings` | array | see below | Custom mouse bindings; merged over the defaults. |

Each binding takes a `mouse` button (`Left`, `Middle`, `Right`, `Back`, `Forward`, `WheelUp`,
`WheelDown`, or a number), optional `mods` and `mode`, and exactly one of `action`, `command`, or
`chars`. Actions are the same set as [keyboard actions](#keyboard).

```toml
[mouse]
hide_when_typing = true

[[mouse.bindings]]
mouse = "Middle"
action = "PasteSelection"
```

Right-click pastes the clipboard when the terminal owns the mouse. With a mouse-reporting
application, Shift+right-click pastes through Vivido. This also works in an attached vvmux
pane, where an ordinary right-click belongs to the mux pane menu or its mouse-reporting program.

## `hints`

Regex hints match on-screen text (and OSC 8 hyperlinks) and let you open or act on it via keyboard
or mouse. This replaces Alacritty's vi-cursor-driven hint flow; Vivido hints work without a vi mode.

| Field | Type | Default | Description |
|---|---|---|---|
| `alphabet` | string | `"jfkdls;ahgurieowpq"` | Label keys. Must be at least 2 width-1 characters. |
| `enabled` | array of hint objects | one URL hint | The configured hints. |

Each hint object:

| Field | Type | Description |
|---|---|---|
| `regex` | string | Pattern to match. Optional if `hyperlinks = true`. |
| `hyperlinks` | bool | Also match OSC 8 hyperlinks. |
| `post_processing` | bool | Trim trailing punctuation and similar heuristics off matches. |
| `persist` | bool | Keep hint mode open after a selection. |
| `action` | enum | Built-in action: `Copy`, `Paste`, or `Select`. |
| `command` | string or `{ program, args }` | Pipe the match to a command instead of an `action`. |
| `mouse` | `{ enabled, mods }` | Enable pointer highlighting and its required modifiers. |
| `binding` | `{ key, mods, mode }` | Keyboard trigger for the hint. |

Provide exactly one of `action` or `command`. The default configuration is a single URL-opening hint
bound to `Control+Shift+O` (and mouse), opening with `xdg-open` (Linux), `open` (macOS), or the
shell on Windows. Plain-click opens a matching link in a normal terminal. Inside a mouse-reporting
application, hold Command on macOS or Ctrl+Shift on Linux and Windows while clicking the link.
A nonempty `mouse.mods` selects the chord explicitly. Ctrl alone remains reserved for block
selection when the terminal owns the mouse. Dragging cancels link activation.

A URL that an application or multiplexer broke at the right edge of the terminal is matched as one
link: it must fill its row, and the next row must start with URL text that fills the row or stands
alone on it.

```toml
[hints]
alphabet = "jfkdls;ahgurieowpq"

[[hints.enabled]]
regex = "[^ ]+\\.rs"
hyperlinks = false
post_processing = true
action = "Copy"
binding = { key = "R", mods = "Control|Shift" }
mouse = { enabled = true, mods = "Alt" }
```

## `keyboard`

Custom key bindings are merged over Vivido's defaults; a binding whose trigger matches a default
replaces it, and `action = "ReceiveChar"` (or `"None"`) neutralizes a default.

Each binding needs a `key`, optional `mods` and `mode`, and one of `action`, `chars`, or `command`.

- **`key`** — a character (`"a"`), a named key (`"F5"`, `"Home"`, `"PageUp"`, `"Enter"`), or a raw
  scancode.
- **`mods`** — `|`-joined subset of `Control`, `Shift`, `Alt`/`Option`, `Super`/`Command`. Case
  insensitive; `None` for no modifiers.
- **`mode`** — terminal modes such as `AppCursor`, `AppKeypad`, `Alt`, `Search`; prefix with `~` to
  require the mode be *off* (e.g. `~Search`).
- **`chars`** — literal bytes/escape to send.
- **`command`** — `{ program, args }` to spawn.

### Actions

Window / app: `Quit`, `Hide`, `HideOtherApplications` (macOS), `Minimize`, `ToggleFullscreen`,
`ToggleMaximized`, `ToggleSimpleFullscreen` (macOS), `SpawnNewInstance`, `CreateNewWindow`,
`CreateNewTab`, `SelectNextTab`, `SelectPreviousTab`, `SelectTab1`…`SelectTab9`,
`SelectLastTab`, `CheckForUpdates`.

Clipboard / selection: `Copy`, `Paste`, `CopySelection`, `PasteSelection`, `ClearSelection`.

Font: `IncreaseFontSize`, `DecreaseFontSize`, `ResetFontSize`.

Scrolling: `ScrollLineUp`, `ScrollLineDown`, `ScrollHalfPageUp`, `ScrollHalfPageDown`,
`ScrollPageUp`, `ScrollPageDown`, `ScrollToTop`, `ScrollToBottom`.

Search: `SearchForward`, `SearchBackward`. Inside search mode: `SearchFocusNext`,
`SearchFocusPrevious`, `SearchConfirm`, `SearchCancel`, `SearchClear`, `SearchDeleteWord`,
`SearchHistoryPrevious`, `SearchHistoryNext`.

Misc: `ToggleCommandPalette` (bound to `Ctrl+Shift+P`, `Command+Shift+P` on macOS; see
[the command palette](features.md#command-palette)), `TerminalRecovery`, `ClearHistory`,
`ExportScrollback`, `ClearLogNotice`, `ToggleMicrophone`, `NextMicrophone`, `ReceiveChar`, `None`.

`ClearHistory` (`Super+K`, or `Command+K` / Edit ▸ Clear on macOS) clears scrollback and the
active viewport locally, keeping the current input line at the top. It sends no input to the shell.

Bind `ExportScrollback` to open the visible text and retained history in a separate terminal
window. Vivido uses `$VISUAL`, then `$EDITOR`, then `vi` on Unix or `notepad` on Windows.
Whitespace separates the editor executable and arguments (for example, `code -w`).
The command receives the private temporary filename as its final argument. Closing the
editor window removes the file. The action has no default binding.

```toml
[[keyboard.bindings]]
key = "E"
mods = "Control|Shift"
action = "ExportScrollback"
```

> There is no vi mode, so vi-motion, vi-cursor, and vi-selection actions do not exist in Vivido.

### Default Windows/Linux app and tab bindings

| Keys | Action |
|---|---|
| `Ctrl+Shift+T` | Create and activate a tab |
| `Ctrl+Shift+U` | Check for Vivido updates |
| `Ctrl+Shift+P` | Open or close the command palette |
| `Ctrl+Shift+W` | Close the active tab |
| `Ctrl+Tab` / `Ctrl+Shift+Tab` | Select the next / previous tab, wrapping at either end |
| `Alt+1`…`Alt+8` | Select the matching tab from the left |
| `Alt+9` | Select the last tab |

On Windows and Linux, `CreateNewWindow` also creates a tab in the current Vivido window.
`SpawnNewInstance` is the action for another top-level OS window. Custom bindings replace these
defaults by trigger in the normal way.

### The tab strip's launch menu

Left-clicking `+` creates a tab immediately, running whatever the active tab runs. Left-clicking
the adjacent `˅` button opens a small menu of launch choices, which the pointer or the arrow keys select from,
`Enter` runs, and `Esc` or a click elsewhere dismisses.

What the menu offers depends on the platform:

| Platform | Entries |
|---|---|
| Linux | `New Tab`, and `New Window` for another top-level Vivido |
| Windows | `PowerShell` — `pwsh.exe` when it is installed, otherwise `powershell.exe` — and one `WSL: <distribution>` row per installed WSL distribution |

Windows probes for those programs once per session, so a distribution installed while Vivido is
running appears the next time it starts. A tab opened from the menu keeps its shell: clicking `+`
from a WSL tab opens another WSL tab.

macOS has no custom `+` or `˅` button — it uses native window tabbing — so the menu does not apply there.

### Default macOS tab bindings

| Keys | Action |
|---|---|
| `Command+T` | Create a new tab |
| `Command+Tab` / `Command+Shift+Tab` | Select the next / previous tab |
| `Command+1`…`Command+8` | Select the matching tab from the left |
| `Command+9` | Select the last tab |

When the native tab bar is visible, each reachable tab shows its shortcut at the right edge. With
more than nine tabs, the first eight show `⌘1`…`⌘8`, the last shows `⌘9`, and intervening tabs have
no number badge. The badges follow the current tab order after tabs are created, closed, or moved.

### Default search bindings

| Keys | Action |
|---|---|
| `Control+Shift+F` (`Command+F` on macOS) | Start a forward search |
| `Control+Shift+B` (`Command+B` on macOS) | Start a backward search |
| `F3` / `Shift+F3` | Next / previous match |
| `Enter` | Confirm the focused match as a selection |
| `Escape` | Cancel search |

```toml
[[keyboard.bindings]]
key = "N"
mods = "Control|Shift"
action = "SpawnNewInstance"

[[keyboard.bindings]]
key = "Return"
mods = "Alt"
action = "ToggleFullscreen"

# Disable a default:
[[keyboard.bindings]]
key = "V"
mods = "Control|Shift"
action = "ReceiveChar"
```

## `debug`

Diagnostics. Most users never touch these.

| Field | Type | Default | Description |
|---|---|---|---|
| `log_level` | enum | `Warn` | `Off`, `Error`, `Warn`, `Info`, `Debug`, `Trace`. |
| `print_events` | bool | `false` | Log window and input events. |
| `persistent_logging` | bool | `false` | Keep the log file after exit. |
| `render_timer` | bool | `false` | Overlay per-frame render time. |
| `highlight_damage` | bool | `false` | Tint redrawn (damaged) regions. |

```toml
[debug]
log_level = "Info"
render_timer = false
```

## Vivid media and the environment

Vivido is a **Vivid Protocol 1.5** terminal presenter: it decodes and composites images, video,
and audio delivered over an authenticated per-window side channel (see the project `README.md` and
`../vivid_protocol/vivid-protocol-1.5-spec.md`). This pathway is **not** configured through
`vivido.toml`. There are
no TOML knobs for codecs, buffering, flow limits, or endpoints — the presenter negotiates that at
runtime and keeps media bytes off the PTY.

What you interact with instead is the environment Vivido sets for programs it launches:

- `SHELL` (Windows) — the shell program Vivido actually launched, including a `-e` override. This
  lets nested terminal tools such as `vvmux` preserve the shell choice instead of falling back to
  `%COMSPEC%` (`cmd.exe`).
- `VIVID_ENDPOINT_CONTROL` — the private per-window control endpoint. Vivido exports this to its
  child shell automatically; 1.5 producers read it.
- `VIVID_ROOT_SECRET` — the per-window root authentication secret. **Never** print, log, copy into shell history,
  pass as a command argument, or commit it. Treat it like a password.
- `VIVID_ENDPOINT_REALTIME` — optional realtime-track discovery. If absent, producers use the
  bulk endpoint and then the control endpoint according to the 1.5 fallback order.
- `VIVID_ENDPOINT_BULK` — the bulk-track transport advertised by default by `vvssh` for remote
  sessions. `vvssh` exports a different private endpoint for `VIVID_ENDPOINT_REALTIME`, and gives
  each lane its own SSH TCP connection so bulk video cannot head-of-line block audio. Control
  always stays on `VIVID_ENDPOINT_CONTROL`. `vvssh --shared-media-transport` puts all Vivid traffic
  on one SSH connection. An active typed-input helper gets a dedicated terminal connection in
  that mode, so Vivid media cannot queue in front of terminal output on the same connection.
  Ordinary OpenSSH sessions in shared mode carry the terminal and Vivid traffic together.

For remote display, use the bundled `vvssh` wrapper rather than plain `ssh`, which does not forward
the media endpoint. See `docs/vivi-over-ssh.md`.

Rendering backend is fixed per platform and not configurable: Metal on macOS, DirectX 12 on
Windows, Vulkan on Linux (Wayland only).
