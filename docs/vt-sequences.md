# Vivido VT sequence support

This document maps the VT/ANSI escape sequences Vivido understands, using the
[Ghostty VT reference](https://ghostty.org/docs/vt/reference) as the comparison baseline. It
covers everything on that page, plus the sequences Vivido supports beyond it.

Status legend:

| Marker | Meaning |
|---|---|
| ✅ | Fully supported |
| ⚠️ | Parsed but partial — accepted on the wire, state or rendering is incomplete |
| ❌ | Not supported — sequence is consumed silently (never passed through) |

## How to read this

Vivido does not hand-roll a parser. It feeds PTY bytes through `vte` 0.15 with the `ansi`
adapter, then implements the `vte::ansi::Handler` trait in `src/terminal/term/mod.rs`. Support
is therefore decided in three places:

1. **`vte`'s state machine** (`vte::ansi`) — decides whether a sequence is dispatched at all.
   Sequences it does not know are consumed and dropped with a debug log; they never error.
   Application program commands (`ESC _ … ESC \`) are delivered to the handler in bulk; `Term`
   routes the ones that begin with `G` to the Kitty graphics state in `src/terminal/graphics/`
   and ignores the rest.
2. **`Term`'s `Handler` impl** (`src/terminal/term/mod.rs`) — decides what a dispatched
   sequence does. `vte`'s `Handler` trait gives every method an empty default, so a method
   Vivido does not override is a parse-only no-op.
3. **Pre-parser scanners** (`src/terminal/event_loop.rs`, `src/osc_notification.rs`) — intercept
   OSC 7 working-directory reports, OSC 9/99/777 desktop notifications, OSC 9;4 progress, DCS
   queries, and Vivid media
   anchors before `vte` sees them. The same scanner marks Kitty graphics commands so they stay
   out of the automation transcript; it does not interpret them, and they are still parsed by
   `vte` in stream order.

## Client compatibility and recovery

PTY applications are untrusted. On native Windows Vivido exports
`VIVIDO_INPUT_TRANSPORT=win32-console`; on Unix it exports
`VIVIDO_INPUT_TRANSPORT=pty-bytes`. A client must use this transport boundary when deciding how to
enable enhanced keyboard input. In particular, Vivido understanding Kitty keyboard escape
sequences does not imply that a Windows console library can enable or decode those sequences over
ConPTY.

Vivido ships a pinned Microsoft ConPTY runtime (see `windows/conpty/README.md`), which forwards
Kitty graphics APC commands that the system console host can silently discard. It loads the
matching DLL and helper from its executable directory, never from other terminal installations on
`PATH`: older console hosts can also discard enhanced key-release reports, leaving game controls
stuck. Clients reading enhanced input must still enable VT input and decode the
escape sequences themselves rather than relying on synthesized native key records.

If an application exits without leaving the alternate screen or disabling mouse, focus,
bracketed-paste, Kitty-keyboard, or synchronized-output modes, press `Ctrl+Shift+F12`. On
Windows the host-owned recovery prompt offers Reset Terminal, Restart Terminal, and Cancel; on
other platforms, and in headless sessions where nobody could answer a dialog, the message bar
names the equivalent `vivido msg reset-terminal` and `restart-terminal` commands instead. Reset discards
partial parser state and client-controlled modes, returns to the primary screen, clears the Vivid
scene, and preserves primary scrollback. Restart replaces the PTY while preserving the public
window identity and an embedding Vivida layout position. Neither action is triggered automatically
when a nested command exits, because ConPTY exposes the long-lived shell rather than a reliable
foreground-process lifecycle.

## Control characters (C0)

| Name | Code | Status | Notes |
|---|---|---|---|
| BEL | `0x07` | ✅ | Emits `Event::Bell`. |
| BS | `0x08` | ✅ | Cursor left, stops at column 0. |
| HT | `0x09` | ✅ | Next tab stop; honors configured charsets. |
| LF | `0x0A` | ✅ | Scrolls at bottom margin. Keeps the column unless LNM is set. |
| VT | `0x0B` | ✅ | Treated as LF. |
| FF | `0x0C` | ✅ | Treated as LF. |
| CR | `0x0D` | ✅ | Column 0. |
| SO | `0x0E` | ✅ | Invokes G1 charset. |
| SI | `0x0F` | ✅ | Invokes G0 charset. |
| SUB | `0x1A` | ⚠️ | Cancels an in-progress escape sequence; deliberately displays nothing (Alacritty/Kitty parity; xterm shows a replacement glyph). |
| ENQ | `0x05` | ✅ | Sends `terminal.answerback` to the application. The default is empty. Configure up to 20 UTF-8 bytes. |
| NUL and other unlisted controls | — | ❌ | Ignored. |
| DEL | `0x7F` | ❌ | Ignored. |

## ESC sequences

| Name | Sequence | Status | Notes |
|---|---|---|---|
| DECSC | `ESC 7` | ✅ | Saves position, attributes, charsets, active charset, pending wrap, and origin mode, separately for each screen. |
| DECRC | `ESC 8` | ✅ | |
| IND | `ESC D`, `0x84` | ✅ | |
| RI | `ESC M`, `0x8D` | ✅ | Scrolls down at top margin. |
| NEL | `ESC E`, `0x85` | ✅ | CR + LF. |
| HTS | `ESC H`, `0x88` | ✅ | Sets tab stop at cursor column. |
| SS2 / SS3 | `ESC N / ESC O`, `0x8E / 0x8F` | ✅ | Invokes the designated G2 or G3 set for one graphic character. |
| RIS | `ESC c` | ✅ | Full reset: grids, modes, tabs, title stack, selection, keyboard-mode stack. |
| DECKPAM | `ESC =` | ✅ | |
| DECKPNM | `ESC >` | ✅ | |
| DECALN | `ESC # 8` | ✅ | Fills screen with `E`, resets the margins, and homes the cursor. |
| DECID | `ESC Z` | ✅ | Replies like primary DA. |
| Charset designation | `ESC ( 0`, `ESC ) B`, … | ✅ | G0–G3 via `( ) * +`. Two charsets only: ASCII (`B`) and DEC Special Graphics / line drawing (`0`). |
| DECDHL/DECDWL/DECSWL | `ESC # 3/4/5/6` | ❌ | Double-height/width lines unsupported. |

## CSI — cursor movement

| Name | Sequence | Status | Notes |
|---|---|---|---|
| CUU / CUD | `CSI Pn A / B` | ✅ | |
| CUF / CUB | `CSI Pn C / D` | ✅ | |
| CNL / CPL | `CSI Pn E / F` | ✅ | |
| CUP / HVP | `CSI y ; x H / f` | ✅ | Origin-mode aware (relative to margins). |
| CHT / CBT | `CSI Pn I / Z` | ✅ | CBT stops at the left margin when no tab stop remains. |
| VPA | `CSI Py d` | ✅ | |
| VPR | `CSI Pn e` | ✅ | |
| HPA | `CSI Px \` | ✅ | |
| HPR | `CSI Pn a` | ✅ | |
| SCOSC / SCORC | `CSI s / CSI u` | ✅ | ANSI.SYS-style save/restore. With mode 69 enabled, `CSI s` sets or resets horizontal margins. |

## CSI — editing, erasing, scrolling

| Name | Sequence | Status | Notes |
|---|---|---|---|
| ICH | `CSI Pn @` | ✅ | |
| DCH | `CSI Pn P` | ✅ | |
| ECH | `CSI Pn X` | ✅ | |
| IL | `CSI Pn L` | ✅ | Only inside the scroll region. Returns the cursor to the left margin. |
| DL | `CSI Pn M` | ✅ | Only inside the scroll region. Returns the cursor to the left margin. |
| ED | `CSI Ps J` | ✅ | 0, 1, 2, 3 (3 clears scrollback). On Windows, ED 3 also invalidates the Vivid scene (ConPTY `cls` translation). |
| EL | `CSI Ps K` | ✅ | 0, 1, 2. |
| SU / SD | `CSI Pn S / T` | ✅ | |
| REP | `CSI Pn b` | ✅ | Repeats the preceding character. |
| TBC | `CSI Ps g` | ✅ | 0 (current), 3 (all). |
| Restore default tabs | `CSI ? 5 W` | ⚠️ | Dispatched by `vte`; Vivido does not implement `set_tabs`, so it is a no-op. |
| DECSCA | `CSI Ps " q` | ✅ | `1` protects subsequent text. `0` and `2` clear protection. |
| DECSED / DECSEL | `CSI ? Ps J / K` | ✅ | Selectively erases unprotected characters while keeping their rendition. Applies across the display or line. |
| DECSLRM | `CSI Pl ; Pr s` | ✅ | With mode 69 enabled, sets left/right columns for text wrapping and rectangular scrolling. Omitted margins select the full width. Narrow scrolls move text without adding scrollback. |

## CSI — modes

ANSI modes (`CSI Ps h/l`):

| Name | Mode | Status | Notes |
|---|---|---|---|
| IRM | 4 | ✅ | Insert mode shifts cells right. |
| LNM | 20 | ✅ | LF, VT, and FF also do CR, and Enter sends CR LF. |
| KAM, others | — | ❌ | Unknown ANSI modes are ignored. |

DEC private modes (`CSI ? Ps h/l`):

| Name | Mode | Status | Notes |
|---|---|---|---|
| DECCKM | 1 | ✅ | Application cursor keys. |
| DECCOLM | 3 | ⚠️ | Side effects only: resets margins, clears screen. No 80/132-column switch (grid size is unchanged). DECRPM reports *not supported*. |
| DECSCNM | 5 | ✅ | Swaps the default foreground and background across the viewport, including existing text. |
| DECOM | 6 | ✅ | Cursor coordinates are relative to the active margins. Set and reset home the cursor. |
| DECLRMM | 69 | ✅ | Enables DECSLRM. Reset restores full-width margins. |
| DECAWM | 7 | ✅ | On by default. |
| Cursor blink | 12 | ✅ | |
| DECTCEM | 25 | ✅ | Show/hide cursor; shown by default. |
| X11 mouse click | 1000 | ✅ | Mouse protocols are mutually exclusive. |
| Cell-motion mouse | 1002 | ✅ | |
| All-motion mouse | 1003 | ✅ | |
| Focus reporting | 1004 | ✅ | Sends `CSI I` / `CSI O`. |
| UTF-8 ext mouse | 1005 | ✅ | |
| SGR ext mouse | 1006 | ✅ | |
| Alternate scroll | 1007 | ✅ | On by default. |
| SGR **pixel** mouse | 1016 | ✅ | Vivido extension point beyond stock `vte`: coordinates reported in pixels. |
| Urgency hints | 1042 | ✅ | On by default. |
| Alt screen + cursor save | 1049 | ✅ | Swaps grids, resets alt contents on entry, restores cursor and keyboard-mode stack on exit. Emits `VividScreenSwap`. |
| Alt screen | 47 / 1047 | ❌ | Not mapped by `vte` 0.15; ignored. |
| Save/restore cursor | 1048 | ❌ | Ignored. Use `ESC 7/8` or `CSI s/u`. |
| urxvt ext mouse | 1015 | ❌ | Ignored. |
| Bracketed paste | 2004 | ✅ | Wraps pastes in `CSI 200~` … `CSI 201~` on input. |
| Synchronized output | 2026 | ✅ | Handled inside `vte`'s processor: output is batched until `CSI ? 2026 l` or a timeout, then rendered as one frame. DECRPM reports *reset*. |
| Color scheme reporting | 2031 | ✅ | Sends `CSI ? 997 ; Ps n` when a configuration update changes the terminal palette between light and dark. |
| In-band resize | 2048 | ✅ | Sends `CSI 48 ; rows ; cols ; height ; width t`, in pixels for the last two, each time the mode is enabled and whenever the grid or cell size changes. |

## CSI — identification and reports

| Name | Sequence | Status | Notes / reply |
|---|---|---|---|
| DA1 | `CSI c` | ✅ | `ESC[?6c` (VT102 w/ video). |
| DA2 | `CSI > c` | ✅ | `ESC[>0;{version};1c`; version derived from the crate version. |
| DA3 | `CSI = c` | ✅ | `DCS !|00000000 ST`. |
| XTVERSION | `CSI > q`, `CSI > 0 q` | ✅ | Replies `DCS > \| Vivido(version) ST`. |
| Color scheme query | `CSI ? 996 n` | ✅ | Replies `CSI ? 997 ; Ps n` with 1 for dark and 2 for light, based on the configured terminal background. |
| DSR | `CSI 5 n` | ✅ | `ESC[0n`. |
| CPR | `CSI 6 n` | ✅ | `ESC[{row};{col}R`. |
| DECRQM (private) | `CSI ? Ps $ p` | ✅ | Replies `CSI ? Ps ; Pm $ y` (0 unknown, 1 set, 2 reset) for every named mode plus 1016. |
| DECRQM (ANSI) | `CSI Ps $ p` | ✅ | IRM, LNM only; others reply 0. |
| DECSCUSR | `CSI Ps SP q` | ✅ | 0–6 → block/underline/beam × blinking. |
| XTSHIFTESCAPE | `CSI > Ps s` | ❌ | Unhandled. |
| Window ops | `CSI Ps t` | ⚠️ | 14 (pixel size, replies `CSI 4 ; h ; w t`), 16 (cell size in pixels, replies `CSI 6 ; h ; w t`), 18 (char size, replies `CSI 8 ; rows ; cols t`), 22/23 (title stack push/pop) are supported. Icon-only pushes and pops (`22 ; 1`, `23 ; 1`) do nothing, because there is no icon title. All other XTWINOPS (resize, iconify, raise, title query) are unhandled. |
| Bidirectional SCP | `CSI Ps ; Ps SP k` | ⚠️ | Dispatched by `vte`; `set_scp` is not implemented — no-op, no BiDi state. |

## SGR — character attributes (`CSI … m`)

| Attribute | Codes | Status | Notes |
|---|---|---|---|
| Reset | 0 | ✅ | |
| Bold / dim | 1 / 2 | ✅ | Cancel both via 22. |
| Italic | 3 / 23 | ✅ | |
| Underline styles | 4, 21, 4:2, 4:3, 4:4, 4:5 / 24 | ✅ | Single, double (21 or 4:2), undercurl, dotted, dashed; mutually exclusive. Underline color via 58/59 (incl. `58:2:r:g:b` colon form and `38`-style sub-params). |
| Slow/rapid blink | 5 / 6 / 25 | ✅ | Slow toggles every 500 ms and rapid every 160 ms. SGR 25 clears blink for subsequent text. |
| Reverse | 7 / 27 | ✅ | |
| Hidden | 8 / 28 | ✅ | |
| Strikethrough | 9 / 29 | ✅ | |
| Foreground | 30–37, 39, 90–97 | ✅ | |
| Background | 40–47, 49, 100–107 | ✅ | |
| 256-color / truecolor | `38;5;n`, `38;2;r;g;b` (and `48…`) | ✅ | Colon-separated variants accepted. |
| Overline | 53 | ❌ | Not parsed by `vte`. |

Full-width and zero-width (combining) characters are handled in the grid; wide glyphs that do
not fit at end-of-line get a leading spacer cell when DECAWM is on.

## OSC sequences

| Name | Number | Status | Notes |
|---|---|---|---|
| Title | 0, 2 | ✅ | `Event::Title`; OSC 0 behaves like 2 (no separate icon title). |
| Icon title | 1 | ❌ | |
| Palette set/query | 4 | ✅ | Set `rgb:`, `#rrggbb`, or `?` query (reply `OSC 4 ; idx ; rgb:…`). |
| Special colors | 5 | ❌ | |
| Current working directory | 7 | ✅ | Accepts bounded (8 KiB) `file://host/path` reports with a percent-decoded path. IPC `inspect` exposes `reported_directory` with host, path, and locality, and `directory_changed` carries the host and path. Local reports can set the new-window directory and resolve relative file hints. Foreign reports retain the shell’s directory namespace for display and automation. |
| Hyperlinks | 8 | ✅ | `id=` parameter honored; stored per cell; opened through hints. |
| Desktop notification | 9 | ✅ | Bounded (8 KiB) pre-parser; macOS/Windows notification workers; rate-limited. Gated by `terminal.osc_notifications` (default on). Numeric subfamilies (including `9;4` progress) are never notifications. |
| Progress state | 9;4 | ✅ | ConEmu states 0–4 with an optional percent (clamped to 100), drawn as a bar along the top edge; reports expire after 15 s. A Braille spinner in an OSC 0/2 title supplies busy fallback until the title returns to idle, including when an agent emits no OSC 9;4. Gated by `terminal.progress` (default on). Reported by IPC `inspect` and `progress_changed`. |
| Kitty notifications | 99 | ✅ | Payload assembly, `a=`, `f=`, `o=`, `u=`, `s=`, `i=`/`d=` (close, focus, query) subsets, bounded and rate-limited. |
| FG / BG / cursor color | 10, 11, 12 | ✅ | Set and `?` query; multiple colors per sequence accepted up to index 12. |
| Pointer / Tek / highlight colors | 13–19 | ❌ | |
| Kitty color protocol | 21 | ⚠️ | Set (`key=spec`), query (`key=?`), and reset (`key`) for `foreground`, `background`, `cursor`, and palette entries `0`–`255`. All queries in a request share one reply. Other keys, such as the selection colors, answer `unknown=` with the name in base64. |
| Pointer shape | 22 | ✅ | `vte` validates the shape; Term stores it and emits `MouseCursorDirty`. Precedence: message bar / hint highlight, then the app-requested shape, then the mouse-report arrow, then the text caret. Cleared by RIS. |
| Cursor shape | 50 | ✅ | `CursorShape=0/1/2` only. |
| Clipboard | 52 | ✅ | Writes base64-encoded UTF-8 text to every listed selector. A `?` query reads the first available selection in order. Supports `c` clipboard, `p` primary, `q` secondary, `s` preferred selection, and cut buffers `0`–`7`. An empty list means `s0`. See the policy and buffer details below. |
| Reset palette | 104 | ✅ | All indexes or a list. |
| Reset special colors | 105 | ❌ | |
| Reset FG / BG / cursor | 110, 111, 112 | ✅ | |
| Reset pointer/Tek/highlight | 113–119 | ❌ | |
| Shell integration | 133 | ✅ | `A` prompt start, `B` input start, `C` output start, and `D[;exit]` command finish. Prompt, input, and output ranges follow primary scrollback and reflow. Drives prompt navigation, output selection, IPC `inspect` and `wait`, and command-finish notifications. `N` and `I` are aliases for `A` and `B`. `P` reports a continuation prompt for lifecycle consumers. |
| Desktop notification | 777 | ✅ | `777 ; notify ; title ; body`. Shares the limits, rate limiting, and `terminal.osc_notifications` switch of OSC 9 and 99. Other commands are ignored. |
| Session color scheme (ConPTY) | 9;1 / 9;… variants | ❌ | |

OSC 52 follows [xterm’s selector assignments](https://invisible-island.net/xterm/ctlseqs/ctlseqs.html).
`s` uses the native primary selection where available and the system clipboard elsewhere.
Secondary selection, cut buffers, and the fallback for explicit `p` are stored per pane.
Each write or reply is limited to 1 MiB of UTF-8 text. An empty or non-base64 payload clears
the selected buffers. Read and write permissions are configured separately in `terminal.osc52`
(`allow`, `ask`, or `deny`). The default asks for reads and allows writes. A focused pane is
required, and `ask` opens one prompt for the entire request.

For OSC 133, use Ctrl+Shift+Page Up and Ctrl+Shift+Page Down to move between prompt rows.
Ctrl+Shift+Y selects the command output under the pointer or the latest visible output range.
The commands are also available in the command palette as Go to previous shell prompt,
Go to next shell prompt, and Select command output. IPC `inspect` includes up to 128 recent
`shell_zones` with grid coordinates. Zone boundaries include their cell side for output
that reaches the right margin. Optional shell metadata such as `aid`, `cl`, and `k` is ignored.

## DCS, APC, and media protocols

| Name | Sequence | Status | Notes |
|---|---|---|---|
| DECRQSS | `DCS $ q … ST` | ✅ | Intercepts before `vte`. Reports `m` (SGR), `r` (vertical margins), `s` (horizontal margins), `SP q` (cursor shape and blink, codes 1–6), `"p` (fixed conformance level), and `"q` (DECSCA). Other requests get the error reply `DCS 0 $ r ST`. Host-only hollow/hidden cursor shapes report block. Bodies bounded to 4 KiB, then resynchronized. |
| XTGETTCAP | `DCS + q … ST` | ✅ | Reports `TN=xterm-vivido`, `Co=256`, `RGB=8`, `Tc`, the live `cols` and `lines`, and the terminfo strings `Ms`, `Ss`, `Se`, `Smulx`, and `Setulc`. Each requested name gets its own reply, `DCS 0 + r name ST` when unknown. |
| XTSETTCAP | `DCS + p … ST` | ⚠️ | Parsed and hex-validated, then ignored — applications cannot change the identity. |
| tmux passthrough | `DCS tmux; … ST` | ✅ | Decodes doubled ESC bytes and dispatches complete payloads through the PTY pipeline. Limits are 64 KiB of decoded data per envelope and four nested layers. |
| Sixel | `DCS … q … ST` | ⚠️ | Consumed cleanly (never rendered as garbage); no decoder. |
| Kitty graphics | `APC G … ST` | ⚠️ | Still images. Transmit `a=t`/`a=T` directly (`t=d`) as 24-bit, 32-bit or PNG (`f=24/32/100`), optionally zlib-compressed (`o=z`) and chunked (`m`); place `a=p` with source rectangle (`x,y,w,h`), size in cells (`c,r`), cell offset (`X,Y`), z-index, placement id and `C=1`; delete `a=d` with every selector except frames; query `a=q`; image ids and numbers; replies honoring `q`. Unicode placeholders (`U=1` with `U+10EEEE` cells) for use through tmux. Images scroll, reflow and erase with the grid, and each screen has its own. Not supported, each answered with an error so applications fall back: file, temp-file and shared-memory transmission (`t=f/t/s`), animation (`a=f/a/c`), relative placements (`P/Q`). Limits: 8192 px per side, 320 MiB of decoded pixels per screen. See below. |
| **Vivid 1.5 anchors** | `ESC _ VIVID ; 3 ; … ST` (ConPTY path: bare `VIVID;3;…;VIVID-END`) | ✅ | The authenticated media anchor is the only escape Vivido adds to the PTY stream. The event loop accepts either bounded envelope so a remote Windows ConPTY hop can reach a macOS/Linux presenter, attaches the anchor to the cursor's grid position (`Event::VividMarker`), and drives the side-channel media pipeline (images/video/audio). Media bytes themselves never touch the PTY. |

### Kitty graphics notes

- **Z-index** follows the protocol: below `-1073741824` an image is drawn under cell
  backgrounds, other negative values under the text, zero and above over it.
- **Erasing.** `CSI 2 J` removes the images on screen. On the primary screen Vivido keeps the
  erased text in scrollback, and an image that sat among that text is kept there with it; one
  that would still be on screen is removed. `CSI 3 J` removes the images in scrollback. Erasing
  part of the screen or overwriting cells leaves images alone, as in Kitty.
- **Scrolling and resizing.** Images move with their lines into scrollback and are dropped when
  those lines are. Inside a scroll region an image is clipped at the margins. When the window is
  resized an image follows the cell it was placed on through the reflow.
- **Alternate screen.** It starts with no images each time it is entered, and what was drawn on
  it is released on leaving. Image ids on the two screens are unrelated.
- **Replacing in place.** A program that redraws an opaque image at exactly the same position
  with no image id, as a video player does for every frame, replaces the previous one instead of
  stacking on it. Nothing could ever have shown or addressed the covered image again.
- **Compressed replacements.** The previous image frame stays visible while replacement pixels
  decode outside the terminal lock, including after a synchronized erase-and-replace. Text, Vivid
  media, and the UI can still draw. Screen switches and resets discard the retained frame.
- **Sizes** are in physical pixels. `TIOCGWINSZ` reports the window's pixel size, and `CSI 14 t`
  and `CSI 16 t` report it and the cell size.

## Input-side protocols (what Vivido sends)

| Protocol | Status | Notes |
|---|---|---|
| DECCKM application cursor keys | ✅ | |
| DECKPAM/DECKPNM keypad modes | ✅ | |
| Bracketed paste | ✅ | Wraps on input when mode 2004 is set. |
| Focus in/out | ✅ | `CSI I` / `CSI O` under mode 1004. |
| Mouse encodings | ✅ | X10/legacy, UTF-8 extended, SGR extended; SGR reports switch to pixel coordinates under mode 1016. |
| Kitty keyboard protocol | ✅ | All five progressive-enhancement flags (disambiguate, event types, alternate keys, report-all-keys, associated text); `CSI = f;m u` set, `CSI > u` push, `CSI < u` pop, `CSI ? u` query; the alternate-keys flag also reports the US-layout key at the same position; per-screen mode stacks on the alternate screen. Always compiled in (`kitty_keyboard: true`). |
| modifyOtherKeys | ⚠️ | `CSI > 4 ; Pm m` and the `CSI ? 4 m` query are parsed by `vte` but Vivido keeps no state and sends no reply; key encoding is driven by the kitty protocol flags instead. |

## Deliberate behavioral notes

- Unknown CSI actions, OSC codes, and modes are always **consumed silently** (debug-logged),
  never echoed or passed through — a broken sequence cannot desynchronize the parser.
- OSC notification and DCS parsing is bounded and rate-limited; oversized payloads are
  discarded and the scanner resynchronizes at the next terminator.
- ED 2/3 and screen swaps flush pending grid scrolls and emit Vivid scene events so anchored
  media stays aligned with the text model.
- Alternate-screen swap preserves the primary screen's keyboard-mode stack and restores it on
  exit, matching the kitty keyboard protocol's expectations.
