# Vivido agent automation IPC

Native sockets and named pipes are supplied by `vivid_sdk::local_control`, shared
with compositor management. Vivido retains its version-2 framing, methods,
discovery, limits and terminal policy; the shared transport owns peer validation,
native deadlines and cancellation.

Vivido exposes an owner-only automation service on Linux, macOS, and Windows. It is intended for
agents, test runners, and local programs which need to control and observe both Vivido and terminal
applications running inside it. The service is available from windowed instances and from
[headless sessions](headless.md) alike; a headless session is the deterministic target for CI.

The CLI is the stable shell interface:

```sh
vivido msg capabilities
vivido msg list-windows
vivido msg inspect --window-id 42
vivido msg wait text 'ready>' --window-id 42
vivido msg key Enter --window-id 42
```

The canonical agent loop is discover → inspect → capture a sequence → act with an explicit wait →
follow trace → diagnose or bundle:

```sh
vivido list --all --json
vivido doctor --target vivido-1234 --json
vivido msg --target vivido-1234 diagnose --trace-limit 128
vivido msg --target vivido-1234 vivid trace --after 40 --follow --recovery-only
vivido debug-bundle --target vivido-1234 --output vivido-debug.zip
```

For a multi-step task, `run-plan` keeps one owner-verified IPC connection open for the complete
workflow. It reads JSON from standard input by default or from `--file PATH`, and emits compact
NDJSON events for the plan, each step, and final status:

```json
{
  "version": 1,
  "steps": [
    {
      "id": "inspect",
      "method": "inspect",
      "params": {"window_id": 42},
      "bind": {"target": "/window/window_id"}
    },
    {
      "id": "click",
      "method": "mouse",
      "params": {"action": {"click": {"button": "left", "position": {
        "relative_x": 0.5, "relative_y": 0.5, "mods": [], "route": "ui",
        "target": {"window_id": {"$ref": "target"}}
      }}}},
      "verify": {"window_id": {"$ref": "target"}, "frame_changed": true,
                 "screenshot": true, "timeout": 30000}
    }
  ]
}
```

Plans contain 1 through 256 bounded linear steps. `bind` maps a plan-local alias to a JSON Pointer
in that step's result; a later JSON value containing only `{"$ref":"alias"}` substitutes it. An
optional `when` compares one alias with an exact JSON `equals` value. `on_error` is `abort` by
default or `continue`. There are no loops, scripts, persistent aliases, or forward references.
Request parameters are not repeated in trace events. `--dry-run` validates without executing;
`--preflight` executes observation methods only and reports mutations or unavailable dependencies
as skipped.

Version 2 plans add an optional per-step `assert`, evaluated after a successful action and
failing the step like an action error under the same `on_error` policy. A text assertion waits
up to `timeout_ms` for `text_contains` in `window_id` (an ID or `{"$ref":alias}`), then checks
the last `lines_from_bottom` rows; a result assertion requires the JSON Pointer
`result_pointer` into the action result to equal `result_equals`. `--report junit --output
FILE` additionally writes a JUnit XML suite (named by the plan `name`, else the file stem),
and `--report sarif --output FILE` writes a SARIF 2.1.0 log with one result per step
(failed steps are `error`/`fail`, skipped steps `none`/`notApplicable`), for CI integration;
the NDJSON events still go to stdout.

`vivido test --session NAME --file plan.json` runs a plan inside an ephemeral headless session
of its own: it spawns the session (with `--headless-size` and an optional `-- SHELL...`
program for the first window), executes with `run-plan` semantics, and shuts the session down
afterwards. A failing run writes a private `<step>.metadata.json` under `--artifacts-dir`
(default `vivido-test-artifacts`). It records the window ID, grid dimensions and observed
screen, frame and output sequences. `--keep-failed` retains the session for inspection.
An omitted session name defaults to `vivido-test-<pid>`. Explicit names must be unused.

`vivido test --deterministic` starts from a fresh configuration, uses a 12-point Menlo
(macOS), Consolas (Windows) or DejaVu Sans Mono (Linux) face, and sets `LC_ALL=C`,
`LANG=C`, `TZ=UTC`, `TERM=xterm-256color` and `COLORTERM=truecolor`. The headless
scale is 1.0. Choose geometry with `--headless-size` (default 100×30 cells). Install the
specified font and use the same OS, font revision and graphics backend for pixel comparisons.

Both runners accept `--on-failure-dump DIR` to write numeric metadata for each failed
step. For a trusted public fixture, add `--include-failure-content` to capture its actual
viewport PNG, grid JSON, last 64 KiB of raw transcript, and up to 128 presenter trace events.
Each file is limited to 16 MiB. Treat this directory as private. Plans declaring `secrets`
reject content-bearing dumps and screenshots before executing any steps. Their assertions
and bindings use the real results in memory. NDJSON, JUnit and SARIF disclose step identity
and success or failure while withholding result payloads and free-form failure excerpts.
Choose public names for suites, steps and files. Put secrets in a private plan file or stdin.
Command-line `--set` values are visible to process inspection.

## Guarded actions

`vivido msg inspect -w ID` returns `window.act_incarnation`, `window.last_act_key` and
`window.sequences`. Submit JSON through `vivido msg act --file PATH` or stdin. For example:

```json
{
  "window_id": 1, "incarnation": "<act_incarnation>", "idempotency_key": 1,
  "expected_screen": 12,
  "actions": [{"typing": "answer"}, {"key": {"key": "Enter"}}],
  "wait": {"text": "Saved"}, "timeout": 5000
}
```

Supply the next consecutive key for that terminal and at least one exact published
`expected_screen` or `expected_frame` sequence. The event loop validates the target,
preconditions and entire batch before enqueuing one tagged PTY write. A batch holds up to
32 typing, mode-aware paste, or named key actions, with a total of 64 KiB encoded. Keys
accept a `mods` array. Wait for `"written"`, `"screen_change"`, `"frame"`, or a nonempty
literal `{"text":"…"}` of up to 1024 bytes. Observation waits require write completion and a
newer published screen or frame. Timeout is 1 ms through 24 hours. A timeout after acceptance
does not undo input. A successful receipt contains the completed write sequence, byte count,
screen and frame sequences, and the grant's source label for scoped input.

Retry the **same** request after connection loss. An in-flight retry returns `action_pending`.
The most recent completed receipt, including a timeout, is replayable. Reusing its key with
different parameters returns `idempotency_conflict`. Older keys return `stale_action`.
`stale_state` means a sequence changed before acceptance. Inspect and decide whether to apply
the action to the new state. Closing, resetting, or replacing the terminal changes its
incarnation, so an old target returns `stale_target`.

## Application semantic regions

A cooperating local application can publish its current viewport semantics using
`vivido msg publish-regions --file PATH` (or stdin) after observing its own window and
screen sequence. Bounds are zero-based cell rectangles relative to the visible grid.

```json
{
  "window_id": 1, "incarnation": "<act_incarnation>", "expected_screen": 12,
  "regions": [{"id":"save","role":"button","label":"Save",
    "bounds":{"column":0,"row":2,"columns":6,"rows":1},
    "state":["enabled"],"actions":["press"]}]
}
```

The publication replaces the complete set atomically. Up to 128 regions may have distinct
IDs and labels of up to 256 UTF-8 bytes without control characters. IDs, roles, states and
action names use 1–64 ASCII letters, digits, underscores, dots or hyphens. State and action
lists each hold up to eight items. Every rectangle must fit the current grid. Empty
publications clear the set. `vivido msg semantic-regions -w ID` returns the current screen
sequence and regions, or `published:false` after a screen change until the application
republishes. Action names describe affordances. Automation sends actual input through `act`.

## Scoped automation connections

The existing owner-verified endpoint remains the administrative interface. A trusted controller
can pass a time-limited, window-specific connection or proxy delegated requests through
`scoped-control`. A process with direct administrative socket access retains the owner's
authority. Use this boundary for delegated connections whose caller cannot independently open
the owner endpoint. Keep the credential in a private directory, including on Windows.

1. Write a grant specification such as
   `{"window_id":1,"incarnation":"<act_incarnation>","source":"worker-1","scopes":["observe","input"],"ttl_ms":30000}`.
   Invoke `vivido msg grant-control --file grant.json --output private/lease.json`. The command
   exclusively creates the credential and prints a public receipt with its numeric `id`.
2. Invoke `vivido msg scoped-control --lease private/lease.json --file request.json`,
   with, for example, `{"method":"control_status","params":{"window_id":1}}`. The protocol
   handshake takes `{"control":<credential>}` and confirms the window, incarnation and grant ID.
   Each request rechecks the live grant. A failed scoped handshake also denies subsequent requests.
3. Revoke with `vivido msg revoke-control --file revoke.json`, containing the receipt's
   `window_id`, `incarnation` and `id`. This cancels an outstanding scoped observation
   after any input already queued. Terminal reset, replacement and close invalidate every
   grant for that incarnation. Up to 16 live grants per target may last 1 ms through one hour.

| Scope | Permitted operations |
| --- | --- |
| `observe` | `control_status` (numeric sequences, IDs and last action key), `semantic_regions`, `get_text`, `get_grid`, `screenshot`, `transcript` |
| `input` | `act` with a write-completion wait. Other wait predicates also require `observe`. The timeout must fit within the remaining lease. |
| `lifecycle` | `reset_terminal`, `restart_terminal`, `close_window` |

Every scoped operation requires an explicit window ID at the method's normal parameter
location, including `target.window_id` for grid and transcript reads. Global methods,
subscriptions, host-claimed methods and delegation are owner operations. Set
`"sensitive":true` in a grant to withhold content-bearing reads and input even when those
scopes are present. Numeric status and explicitly granted lifecycle operations remain available.

## Endpoint discovery and targeting

On macOS and Linux, the default socket and session registry share the private directory
`$XDG_RUNTIME_DIR/vivido`, or `/tmp/vivido-UID` when that variable is unset. Vivido creates this
directory with mode `0700` and refuses an existing symlink or a directory accessible to another user.

The endpoint is an owner-only Unix socket with mode `0600` on Unix, and a named pipe with an
owner-and-SYSTEM-only DACL on Windows. Both ends verify the peer's process owner in addition to the
endpoint's mode or ACL, and the Windows pipe rejects remote clients. `--socket PATH` therefore takes
a filesystem path on Unix and a pipe path on Windows. Vivido limits the server to 32 active
connections. The service is offered when `general.ipc_socket` is enabled, which is the default;
`--socket` and `--headless` enable it regardless of configuration. Every headed process also
enables and registers this endpoint: `--automation-name NAME` chooses its name, otherwise it is
`vivido-PID`. `vivido list` retains its legacy headless-only text output; `vivido list --all
--json` discovers both headed and headless instances on every platform.

`vivido msg` resolves its endpoint in this order:

1. `--socket PATH`;
2. `--target NAME`, else inherited `VIVIDO_SESSION` — an explicitly named registered instance never
   silently falls through to a different instance, so a name that is not running is an error;
3. inherited `VIVIDO_SOCKET`, if it still connects;
4. the only live headless session, when there is exactly one;
5. on Unix, the newest live windowed instance on the current display.

Window-targeted CLI commands then resolve their window in this order:

1. `--window-id ID`;
2. inherited `VIVIDO_WINDOW_ID`;
3. the currently focused Vivido window.

Use `list-windows` when a caller did not inherit the per-window environment. An explicit missing ID
returns `window_not_found`; a command requiring the focused fallback returns `no_focused_window`
when no Vivido window is focused. A headless session has no operating-system focus, so pass an
explicit `--window-id` there whenever more than one window exists. `subscribe --all` intentionally
bypasses target resolution.

## Version 2 wire protocol

The endpoint carries newline-delimited UTF-8 JSON. Each frame is one JSON value followed by `\n`.
Request frames are limited to 1 MiB and reply/event frames to 16 MiB.

Every connection must begin with `hello`:

```json
{"version":2,"id":1,"method":"hello","params":{}}
```

The response advertises the server version, protocol version, whether this instance is headless,
its optional session and `automation_name`, methods, event kinds, stable error codes, and limits
(including `max_conpty_windows`: 64 on Windows, where the desktop heap bounds concurrent ConPTY
sessions per process, and null where ConPTY does not exist):

```json
{"version":2,"id":1,"ok":true,"result":{"server_version":"0.0.0","protocol_version":2,"headless":true,"session":"build","methods":[],"event_kinds":[],"limits":{}}}
```

The additive `method_capabilities` array classifies every method as `observe`, `input`, `window`,
`config`, `process`, `lifecycle`, or `extension`, and records `mutating` and `host_claimed` flags.
The original `methods` array remains the compatibility authority. An unclassified host claim is a
mutating `extension`.

`headless` is `false` and `session` is `null` for a windowed instance. `automation_name` addresses
either form uniformly. All are fixed at startup.

A legacy raw enum frame, malformed first frame, non-`hello` first request, or unsupported version
gets a structured error and the connection closes. There is no compatibility mode for the former
unversioned protocol and no version-1 compatibility mode.

Subsequent requests use the same envelope:

```json
{"version":2,"id":17,"method":"inspect","params":{"window_id":42}}
```

Correlated success and failure envelopes are:

```json
{"version":2,"id":17,"ok":true,"result":{}}
{"version":2,"id":17,"ok":false,"error":{"code":"window_not_found","message":"..."}}
```

Request IDs are scoped to a connection. Up to 64 may be active at once. Reusing an active ID
returns `duplicate_request_id`; an ID may be reused after its response. Requests are full duplex:
responses may arrive out of order, but a connection has one serialized writer so JSON frames never
interleave. Programs must correlate responses by `id` and distinguish event frames by their
`subscription_id` field.

Stable protocol errors are `unsupported_version`, `invalid_request`, `invalid_params`,
`duplicate_request_id`, `limit_exceeded`, `window_not_found`, `no_focused_window`, `unsupported`,
`invalid_state`, `timeout`, `sequence_gap`, `pty_closed`, `resize_mismatch`, `focus_denied`,
`regex_invalid`, `subscription_overflow`, and `client_fault`. Errors may include a `data` object with recovery
details.

## Common JSON conventions

CLI flags are converted to snake-case JSON fields. Commands using a common target encode it as
`"target":{"window_id":42}`; `get-text`, `screenshot`, `focus`, `inspect`, and subscriptions use
`window_id` directly. Omit the ID or send `null` for the focused fallback.

Input routes are `application` and `ui`. The default `application` route bypasses Vivido bindings,
search, hints, selection, clipboard actions, and local shortcuts, while honoring terminal cursor,
keypad, bracketed-paste, Kitty keyboard, and mouse modes. The `ui` route deliberately runs through
Vivido's normal input processor. Its modifier state is scoped to the request and cannot leave
physical modifiers pressed.

## Methods and CLI commands

### Basic and existing commands

- `hello {}`: required handshake. `vivido msg capabilities` prints its `result` as JSON.
- `ping {}` / `vivido msg ping`: liveness request; returns `{"pong":true}`.
- `reset_terminal {"window_id":ID}` / `vivido msg reset-terminal`: discards partial parser state,
  returns to the primary screen, clears client-controlled input modes and the Vivid scene, and
  resumes a quarantined PTY. Primary scrollback and the stable window ID are preserved.
- `restart_terminal {"window_id":ID}` / `vivido msg restart-terminal`: transactionally creates a
  replacement PTY and Vivid service from the pane's retained launch options. The window ID and any
  embedding Vivida workspace/tab/split position remain stable; a failed replacement leaves the
  existing quarantined pane available for another recovery attempt.
- `quit {}`: shuts the whole instance down, closing every window. For a headless session this is
  the graceful stop, and it lets the daemon remove its own endpoint and registry; `vivido
  kill-session` is the forceful alternative.
- `close_window {"window_id":ID,"force":false}` / `vivido msg close-window [-w ID] [--force]`:
  closes one window without stopping the instance, returning
  `{"window_id":ID,"closed":true,"forced":bool}`. Graceful close exits the terminal through the
  normal removal path; `--force` kills the child process group first for children that ignore
  hangup. Closing the last window of a headed instance exits it; a headless session keeps
  serving.
- `unsubscribe {"subscription_id":ID}`: wire-only cancellation for a subscription on the same
  connection.
- `create_window`: synchronously constructs a complete window and returns `{"window_id":ID}`.
  The CLI is `vivido msg create-window` with its existing window, command, directory, hold, title,
  class, and config options. `ipc_window_id` is optional and must be unique. Assigned IDs are small
  and monotonic within a process, starting at 1, and are never reused; a caller that names its own
  ID keeps it, and automatic assignment then steps past it. The value is opaque — discover it, never
  predict it — but it is deliberately small enough to be an agent-mesh address segment, which is a
  one-based `u32`. A window whose ID is outside that range works normally here and simply inherits
  no `AGENT_MESH_ADDRESS`. The response does not
  wait for the first rendered frame. In a headed Windows/Linux process this method creates and
  activates a tab in the existing top-level window; each tab's returned window ID remains its
  stable public identity. macOS and headless sessions retain their existing window semantics.
  `--vivid-target desktop` creates a `desktop-surface-v1` window
  instead of the default `terminal-surface-v1` one; a desktop window has no grid, no anchors, and no
  shell, so terminal-shaped methods do not apply to it.
- `config` and `get_config`: back the existing `config` and `get-config` commands. Configuration
  updates now always receive a correlated response. The special config ID `-1` means all/global.
- `typing {"text":"...","window_id":ID}`: writes literal UTF-8 bytes without paste handling or an
  appended Enter. Text is limited to 1 MiB. Success is sent only after every byte is written to the
  PTY master, with a five-second write timeout.
  `typing`, `key`, and `paste` accept CLI `--report`, which prints the resolved window, encoded byte
  count, input sequence, and successful PTY-write completion. It explicitly reports that
  application consumption was not observed.
- `get_text {"rows":N,"window_id":ID}`: returns `{"text":"..."}`. With no `rows`, text is the
  visible viewport at its current scroll position. `rows` accepts 1 through 1000 and reads newest
  physical rows at the live bottom, including scrollback. The CLI writes text exactly, without an
  added newline. Styling, cursor, media, search, and message overlays are excluded.
- `screenshot {"window_id":ID}`: returns the private PNG `path` together with `window_id`, captured
  `frame_sequence`, physical `width`/`height`, `scale_factor`, and cell metrics. The CLI prints only
  the path by default or the complete result with `--json`. The PNG is the last successfully
  presented client-area frame at physical
  resolution and includes terminal rendering, cursor, selection, Vivido overlays, and Vivid media.
  It excludes OS decorations and desktop content. Straight alpha is preserved. The persistent temp
  file has mode `0600` on Unix and lives in the per-user temporary directory on Windows; its caller
  owns cleanup. Headless sessions render offscreen and support this identically. A resize
  invalidates the stored frame until another
  frame is presented. Only one readback per window may run at once and raw allocation is capped at
  256 MiB.
- `vivido msg capture` is a client-side composite over existing methods. `--activate` first calls
  an advertised `vivida_activate_pane`, `--after-frame N` requires a newer frame, `--stable[=TIME]`
  waits for semantic screen stability (250 ms by default), and the final result is screenshot JSON.

### Host-claimed methods

An in-process host that embeds Vivido as a library — a shell that arranges terminals into its own
tabs, splits, or panels — serves this endpoint on Vivido's behalf and may claim methods. A claimed
request is handed to the host verbatim instead of being dispatched, so the host can answer from
state Vivido does not have, and can take over a built-in method: a host that claims `create_window`
places the new window in its own layout rather than letting Vivido build a top-level one.

Standalone Vivido is itself such a host on Windows and Linux. Its `list_windows` response reports
only the active tab as visible; focusing an inactive window ID selects and reveals that tab first,
and a resize preserves the requested terminal content size while resizing every tab consistently.

Claimed names appear in the `hello` handshake's `methods` array alongside Vivido's own, so
`capabilities` remains the single description of what an endpoint answers. Claiming a name Vivido
already advertises replaces its handler without duplicating the entry. Everything the host does not
claim behaves exactly as documented here.

Errors, limits, framing, request IDs, and subscriptions are unchanged: a claimed method is an
ordinary request that a different component answers. A host that never replies leaves the client
waiting until it disconnects, the same as any unanswered request.

### Mode-aware input and process control

- `key {"key":"Enter","mods":["Ctrl"],"repeat":1,"route":"application","target":{...}}`
  supports one Unicode scalar, Enter, Escape, Tab, Backspace, arrows, Home/End, Insert/Delete,
  PageUp/PageDown, F1-F35, and `Keypad0` through `Keypad9`, `KeypadDecimal`, `KeypadDivide`,
  `KeypadMultiply`, `KeypadSubtract`, `KeypadAdd`, `KeypadEnter`, and `KeypadEqual`. Modifiers are
  Ctrl, Alt, Shift, and Super; repeat is 1 through 1000. Application/UI PTY bytes use tagged write
  completion before success.
- `paste {"text":"...","route":"application","target":{...}}` accepts at most 1 MiB. Application
  paste uses Vivido's bracketed-paste filtering and newline normalization without entering local UI
  state. UI paste can instead update an active search.
- `drop_file {"path":"/abs/file","at":[COLUMN,ROW],"type_path":false,"timeout":MS,"target":{...}}`
  copies a local regular file to the Vivid receiver bound to a window, exactly as a drag would
  (`file-drop-v1`, automation origin). Vivido opens `path` itself — the client sends it absolute —
  without following a final link, and the receiver sees only the basename and length. Without
  `at` the window's target-wide binding receives it; `at` hit-tests a cell for a surface binding.
  The reply waits for the receiver's result: `{"result":"committed"|"already_committed",
  "basename","bytes","sha256","remote_path"}`, where `sha256` is what Vivido sent and
  `remote_path` is the committed absolute path when the receiver negotiated `file-drop-path-v1`.
  That path goes only to this caller: never to status, diagnostics, or logs. Nothing is typed
  unless `type_path` is true. Errors: `no_file_drop_binding` (never a fallback to typing a local
  path), `busy`, `file_drop_rejected`, `file_drop_failed` (with `data.result`),
  `file_drop_cancelled`, `file_drop_lost`, `timeout`. The window shows the same message-bar
  notice as a drag while the copy runs.
- `mouse {"action":{"move":POSITION}}` supports `move`, `click`, `double_click`, `down`, `up`,
  `drag`, `path`, and `scroll`. A position contains exactly one zero-based cell pair
  (`cell_column`,`cell_row`) or physical-pixel pair (`x`,`y`), plus `mods`, `route`, and `target`.
  Button actions add `button` (`left`, `middle`, or `right`). A path contains 2 through 1,000
  physical-pixel `{x,y}` points plus one button, modifier set, route, and target; it performs one
  press/move/release gesture in one request. Scroll adds finite `vertical` and `horizontal` amounts
  and is capped at 1000 reports. Application routing requires active terminal mouse reporting and
  the live-bottom viewport. SGR pixel mouse mode preserves exact physical coordinates; other mouse
  modes resolve them to terminal cells. UI routing can select text, invoke mouse bindings, follow
  links, or report to the application as normal UI input would without requiring OS focus.
  A position may instead contain `relative_x` and `relative_y`, both finite fractions from 0
  through 1; they are atomically mapped to the current physical client area. `mouse path
  --duration TIME` paces one gesture for 1 ms through 30 seconds, with at most one paced gesture per
  window. Vivido always releases the held button on completion, failure, disconnect, cancellation,
  or window loss. `--wait-frame` delays success until a frame newer than the pre-gesture frame and
  accepts the normal bounded `--timeout`. Omitting duration preserves the original one-write path.
- `resize {"columns":C,"rows":R,"width":null,"height":null,"target":{...}}` requests exact grid
  dimensions; replace the grid pair with `width`/`height` for exact physical client pixels. Grid
  size is at least 2 by 1 and must fit renderer and PTY limits. Only one resize per window is active.
  Success waits for both the OS size and terminal/PTY size; failure after five seconds is
  `resize_mismatch` with requested/actual details where available.
- `set_geometry {"x":X,"y":Y,"width":W,"height":H,"target":{...}}` moves the outer frame to a
  physical screen position, resizes the client area to exact physical pixels, or both. Each pair is
  all-or-nothing and at least one must be present. Unlike `resize`, it returns as soon as the
  requests are issued rather than waiting for the windowing system, because a caller driving a
  layout sends these continuously while dragging; subscribe to `moved` and `resized` for
  confirmation. The result reports the resulting `x`, `y`, `width`, and `height`, with a null
  position when the windowing system refuses to report one. Positioning a headless window returns
  `unsupported`, since it is on no screen.
- `set_visible {"visible":BOOL,"target":{...}}` maps or unmaps a window without destroying it.
  Mapping deliberately does not take the keyboard, so an external layout owner can reveal a window
  while its own stays focused.
- `set_level {"level":"normal"|"always_on_top"|"always_on_bottom","target":{...}}` sets stacking
  relative to other windows, including other applications'.
- `focus {"window_id":ID}` requests real operating-system activation. It succeeds only after an
  actual focused event and otherwise returns `focus_denied` after two seconds. Vivido never
  synthesizes terminal focus state. On Windows, the CLI makes a best-effort
  `AllowSetForegroundWindow` grant to the owner-verified server process before requesting focus;
  Windows foreground-lock rules may still deny activation. On Wayland, the request uses
  `xdg_activation_v1` to obtain and
  apply a compositor-approved client activation token when that protocol is available. A headless
  session has no compositor, so `focus` cannot succeed there.
- `signal {"signal":"INT","target":{...}}` accepts `INT`, `TERM`, `HUP`, `QUIT`, `TSTP`, `CONT`,
  `WINCH`, `KILL`, and `STOP`. It sends only the explicitly named signal to the current foreground
  process group, falling back to the PTY child group. KILL and STOP have no implicit aliases.

### Discovery and inspection

- `list_windows {}` returns `{"windows":[...]}` sorted by monotonic `creation_index`. Each entry
  contains window ID, title, focus/occlusion/visibility/hold state, grid/pixel dimensions, outer
  frame position, process state, and current screen/frame/output sequences.
- `inspect {"window_id":ID}` returns the list entry plus cell dimensions, scale, scrollback,
  display offset, primary/alternate screen, terminal mode names, cursor, selection, shell PID,
  live PTY telemetry (`pty_state`, session-wide `conpty_handles`, `system_memory_mb`, and
  `active_waiters_count`), foreground process group, optional executable basename/current
  directory, echo state, exit status, global event sequence, and effective automation limits.
  It never returns process
  arguments, environment values, Vivid root/resume secrets, channel authenticators, or derived
  capabilities. `current_directory` prefers the shell's OSC 7 report when its host is this
  machine and falls back to the foreground-process probe; over Windows OSC 7 is the only
  source. `running_program` names the program a user-initiated close would stop, or is null
  when the terminal sits at its shell prompt or has exited: on Unix the foreground process group
  when it is not the shell's, on Windows a direct child of the shell unless OSC 133 reports the
  prompt (`"a command"` when integration reports a command the shell runs in-process).
  `shell_integration` names the shell Vivido started with its integration loaded (`"bash"`,
  `"zsh"`, `"fish"`, or `"powershell"`), or is null when it loaded none, in which case prompt and
  command waits resolve only if the shell reports OSC 133 some other way.
  `message` is the message bar's current entry as `{"type":"info|warning|error","text":…}`, or
  null when the bar is empty, so a client can read notices such as the terminal-recovery hint
  that are drawn over the grid rather than written into it. `command_palette` is null while the
  palette is closed and otherwise `{"query":…,"matches":N,"selected":"Title"}`; drive it with
  UI-routed keys (`key p --mods Ctrl,Shift --route ui`, one `key` per typed character, then
  `Enter` or `Escape`). `clipboard_prompt` is null unless a paste or an OSC 52 request is waiting
  for an answer, and otherwise `{"kind":"paste|read|write","title":…,"highlighted":"Cancel"}`; it
  never includes the text. It takes UI-routed keys ahead of the palette: `Escape` refuses, and
  `Enter` takes the highlighted choice, which starts on refusing.
  It also reports `ime_cursor_area`, lightweight native-accessibility state, `vivid_overlay`
  resource/submission counters, and overlay render-cache passes, skips, and target allocations.
  These counters are cumulative and are intended for bounded acceptance and performance probes;
  they do not expose producer content or capability material.
- `list_windows`, `inspect`, and `diagnose` include `client_health` (`healthy`, `quarantined`, or
  `recovering`) and an optional bounded `last_client_fault` containing only an opaque fault ID,
  fault class, and fixed diagnostic text.
- `diagnose` captures window, renderer, presenter, track, flow, connection-health, and bounded
  recent-trace metadata in one event-loop turn. It does not wait for rendering or transport;
  asynchronous metrics carry an age.
- `vivido doctor --target NAME --json` combines registry identity, IPC responsiveness, renderer
  progress, and presenter health. `vivido debug-bundle` creates an owner-only, atomic versioned ZIP.
  Its default is metadata only; screenshot, grid, transcript, and bounded log content each require
  their corresponding explicit `--include-*` flag.

### Structured grid

`get_grid` defaults to the current viewport:

```json
{"target":{"window_id":42},"start_line":null,"row_count":null,"since_screen":null}
```

`start_line` and `row_count` must appear together and address signed physical lines from retained
scrollback through the live screen; `row_count` is 1 through 1000. `since_screen` is mutually
exclusive with an explicit range and returns current viewport row replacements changed after that
sequence.

The result contains `window_id`, `screen_sequence`, `full`, optional `gap`, grid dimensions,
returned signed bounds, history size, display offset, cursor, selection, screen name, terminal mode
names, a deduplicated style table, and row objects. Each physical row records its signed grid line,
optional viewport row, soft-wrap flag, and every physical cell. Cells contain text (including
combining characters), width 0/1/2, `character`, `continuation`, or `leading_wide_spacer` kind, and
a style ID. Styles use resolved RGBA foreground/background/underline colors, attributes, and
optional hyperlink ID/URI. Tabs, blank styled cells, wide spacers, combining characters, and wrap
flags remain explicit.

A delta unions all changed rows and intentionally coalesces intermediate states. History older than
the retained 1,024 screen changes, resize/reflow, screen swap, scroll-position change, or another
full invalidation returns a full viewport with gap metadata. Replies larger than 16 MiB fail with
`limit_exceeded` and are never truncated.

### State sequences and waits

Each window has monotonic `screen_sequence`, `frame_sequence`, and `output_offset`; the process has
a monotonic `event_sequence`.

- Screen sequence changes represent the visible terminal model: physical rows, cursor, selection,
  dimensions, display offset, screen, and terminal input modes. Cursor blink phase, visual-bell
  animation, search/message overlays, and Vivid media do not increment it.
- Frame sequence increments only after successful surface acquisition, rendering, and presentation.
- Output offset counts retained sanitized PTY bytes before ring eviction; it never resets.
- Event sequence orders replayable automation events across all windows.

Wait methods use a 30-second CLI default. `timeout` is milliseconds on the wire and accepts 1 ms
through 24 hours. CLI duration values accept bare milliseconds or `ms`, `s`, `m`, and `h` suffixes.

- `wait_text`: params are `text`, `regex`, `after_screen`, an optional scope (`line` or
  `rect`), and `common:{timeout,target}`. It searches current visible text immediately unless
  `after_screen` requires a newer screen. `line` restricts matching to one viewport row (`0` is
  the top, `-1` the bottom); `rect` restricts it to `COL,ROW,WIDTH,HEIGHT` from the visible
  top-left. An out-of-range scope matches nothing and stays pending rather than erroring.
- `wait_output`: params are `pattern`, mutually exclusive `regex`/`base64`, `after_offset`, and
  `common`. Without an offset it starts at the current output end and matches only future bytes.
  Matches may cross PTY read boundaries. An evicted explicit offset returns `sequence_gap`.
- `wait_screen_change`: params are `after_screen` and `common`. With no sequence it waits for the
  next change after registration.
- `wait_screen_stable`: adds `quiet` milliseconds. It completes after no semantic screen change for
  that duration; `after_screen` first requires at least one newer screen.
- `wait_frame`: params are `after_frame` and `common`; omitted means the next presented frame.
- `wait_exit`: params are `timeout` and `target`. Held windows with retained status return
  immediately; unheld windows complete from child exit before removal.
- `wait_prompt`: params are `timeout` and `target`; returns `{"ready":true,"generation":N}` when
  the shell sits at a prompt. `wait_command_finish`: params are `timeout` and `target`; resolves
  on the next command finish after registration and returns
  `{"status":"completed","exit_code":E,"elapsed_ms":M,"generation":N}`. Both require OSC 133
  shell integration markers, which Vivido's own integration provides in bash, zsh, fish, and
  PowerShell (see `shell_integration` in `inspect`): a shell that never emits them never resolves
  these waits, and a finish that already happened never resolves a later `wait_command_finish`,
  so register the wait before sending the command. The shell is at its
  prompt from `A` through `B` (where input begins) until `C` starts a command; `generation`
  counts `C` markers, so it names commands rather than prompts.

Regex patterns are limited to 8 KiB and use linear-time matching. Disconnecting cancels waits,
pending tagged input, resize/focus requests, and subscriptions immediately.

### Vivid Protocol 1.5 inspection

IPC v2 exposes the presenter without projecting 1.5 objects back into the removed source model:

- `vivid_sessions` and `vivid_surfaces` enumerate complete owners and stable surfaces.
- `vivid_surface_status` requires `session_id`, `context_id`, and `surface_id`.
- `vivid_tracks` enumerates immutable tracks.
- `vivid_track_status` adds `track_id` and returns track revision, channel generation, immutable
  kind/slot/mode/lane, lifecycle, generation-local milestones, media progress, cumulative and
  maximum flow counters, and playback state.
- `vivid_scene_status` requires `session_id` and returns surface-referencing nodes plus independent
  scene revision and target generation.
- `wait_vivid_track` requires the complete track identity, current `channel_generation`, condition,
  optional value, and millisecond `timeout`.

The CLI names those conditions `revision-after`, `milestones`, `presentation-after`, `pts-after`,
`clock-started`, `buffered-ended`, `channel-accepted`, `channel-detached`, and `track-lost`.
`vivid trace` reads or follows the bounded metadata journal (4,096 events or 2 MiB), with complete
owner filters, monotonic sequences, eviction gaps, recovery filtering, process/start anchors, and
no credentials, media bytes, or frame hashes.

A query without a selector retains its original oldest-first behavior. `--after SEQUENCE` reads
forward, `--tail --limit N` returns the newest matching events in chronological order, and
`--before SEQUENCE --limit N` returns the newest matches strictly before the cursor. An around
query uses independent bounded sides:

```sh
vivido msg vivid trace --around 420 --preceding 64 --following 16
```

The selectors are mutually exclusive, and follow mode accepts only the forward form. Every batch
contains a `selection` object describing how it was captured. `diagnose` uses tail selection, so
its trace is the newest `trace_limit` events rather than the oldest retained events.

Track control transitions emit one terminal applied or rejected event with the request ID, control
record sequence, record type, object ID, complete authenticated track identity when available, and
operation-specific before/after state. Covered operations are create, destroy, channel advance,
audio gain, play, pause, flush, and drain. Channel acceptance records the open request and record
sequence. Channel detachment records its clean/failed outcome, generation disposition, last record
metadata, and a typed bounded failure when present; a `track_lost` event repeats the complete
failure so it is independently diagnosable. Pre-authentication channel rejection never publishes
the claimed identity, authenticator, nonce, or other capability material.

There are no IPC v1 aliases for `vivid_sources`, `vivid_source_status`, `vivid_milestones`, or
`wait_vivid_source`. The wire service never returns root secrets, channel keys, authenticators, or
resume material through automation.

### Transcript and subscriptions

Each window retains a 1 MiB sanitized byte-exact PTY ring after Vivid marker envelopes and Kitty
graphics commands (`ESC _ G … ESC \`) have been removed. Image data is megabytes of base64 that
would otherwise push every line of real output out of the ring, so it is neither retained nor
announced as output. `transcript` params are `after_offset`, `max_bytes` (default 65536, maximum 1048576),
`raw`, and `target`. JSON results include oldest/start/returned-end/current-end offsets, a truncation
flag, and base64 data. An explicit evicted offset returns `sequence_gap`. `transcript --raw` decodes
and writes the exact bytes without a newline.

`subscribe` params are `window_id`, `all`, `events`, and `since_event`. A targeted subscription uses
the normal focused fallback; `all:true` receives every window plus process lifecycle events. The
acknowledgement returns `subscription_id` and current `event_sequence`. Up to 32 subscriptions exist
per process and each has at most 256 queued events.

Event frames have this shape:

```json
{"version":2,"subscription_id":7,"event_sequence":123,"window_id":42,"event":{"type":"screen_changed","data":{}}}
```

An event frame carries the same protocol version as requests and responses. Distinguish it by the
presence of `subscription_id`, not by `version`.

Kinds are `screen_changed`, `output`, `frame_presented`, `title_changed`, `directory_changed`,
`progress_changed`, `focus_changed`, `resized`, `moved`, `bell`, `child_exit`, `window_created`, `window_closed`, and
`overflow`, plus `client_fault` and `client_recovered`. The handshake's `event_kinds` is the
authority and is also the `--events` allowlist: a kind it does not list cannot be subscribed to by
name. A replayable `client_fault` contains the
window ID in the envelope and only `fault_id`, `class`, and `quarantined`; client bytes, panic
payloads, paths, and capability material are never included. `client_recovered` follows a completed
reset. Output data is split into
at most 64 KiB chunks with start/end offsets and base64 bytes. If a burst outruns the 1 MiB
transcript before the event loop can publish it, `overflow` identifies the lost half-open byte
range with `first_dropped_offset` and `end_dropped_offset` and gives the `oldest_offset` still
retained. Output subscribers receive this notice before the surviving bytes. Screen-change data contains current
row replacements. `directory_changed` fires when the local shell reports a new working directory
through OSC 7 and carries `{"directory":"/path"}`. `progress_changed` fires when an OSC 9;4
report or a program's spinner title changes the window's progress state or percent, or when a
stale report expires, the child exits, or terminal recovery clears progress, and carries
`{"state":"normal|error|indeterminate|paused|none","percent":42}`; `percent` is null for
`indeterminate` and `none`. `inspect` reports the same object as `progress`. The process replay ring is bounded by both 4 MiB and 4,096 events.

`since_event` atomically replays retained matching events before live delivery. If history is gone,
the first event is `overflow` with the gap and current window sequences so the client can recover
with `inspect` and `get-grid`. Slow clients never block the UI or PTY thread. A full subscription
queue collapses dropped detail into one overflow range before delivery resumes. Closing the socket
or pressing Ctrl-C cancels CLI subscriptions. Wire clients may send
`unsubscribe {"subscription_id":7}` on the same connection.

## CLI output contract

New structured observations, waits, transcript metadata, capabilities, and subscription events are
one compact JSON object per line. Controls are silent on success. `create-window` prints only the
new numeric ID, `get-text` prints exact text without a newline, `screenshot` prints one absolute path
with a newline unless `--json` requests its capture metadata, and `transcript --raw` prints exact
decoded bytes without a newline. Structured IPC errors make `vivido msg` exit nonzero and are
written to standard error.
