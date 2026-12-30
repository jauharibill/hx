<img src="docs/logo.svg" width="96" height="96" alt="Helix logo">

# Helix

**A lightweight coding agent that runs fast on shared hosting.** Built in Rust as one `hx` binary: token-efficient agent loop, local prompt caching, chat channels (Telegram / Slack), and image attachments.

Lean by design: no framework, no auxiliary LLM calls, stable prompt prefix for provider prompt caching, and local pruning of old tool output.

## Install

Homebrew (Linux x86_64):

```sh
brew install jauharibill/tap/hx
brew upgrade jauharibill/tap/hx   # later, to update
```

Debian or Ubuntu (apt repository, Linux x86_64):

```sh
curl -fsSL https://helix.bill.web.id/deb/hx.asc \
  | sudo tee /usr/share/keyrings/hx.gpg >/dev/null
echo "deb [signed-by=/usr/share/keyrings/hx.gpg] https://helix.bill.web.id/deb stable main" \
  | sudo tee /etc/apt/sources.list.d/hx.list
sudo apt update && sudo apt install hx
sudo apt install --only-upgrade hx   # later, to update
```

Linux x86_64 (shared hosting and small VPSes too) or macOS, no root needed:

```sh
curl -fsSL https://helix.bill.web.id/install.sh | sh
```

It checks the SHA-256 and installs to `~/.local/bin` (set `HX_BIN_DIR` to change
that). Update later with `hx update`. On shared hosting you need SSH access.
The Linux binary is statically linked, so it does not depend on the server's
glibc version.

Release binaries and `.deb` packages are on the
[releases page](https://github.com/jauharibill/hx/releases/latest), with
SHA-256 checksums in `checksums.txt`. Every release also ships the signed apt
tree as release assets (`hx.asc`, `InRelease`, `Release`, `Release.gpg`,
`Packages`, `Packages.gz`, and the `.deb`), so a mirror or air-gapped setup can
point `apt` at the release download instead of the hosted repo. Linux assets
(`hx-linux-x86_64`, tarball, `.deb`) come from `scripts/release.sh` on the
homeserver; macOS assets (`hx-macos-aarch64`, `hx-macos-x86_64`) are built on a
Mac with `scripts/release-macos.sh` and uploaded to the same release, which is
what makes `hx update` work on macOS. A GitHub Actions workflow
(`.github/workflows/release-macos.yml`) runs that step automatically whenever a
release is published.

Build from source:

```sh
cargo build --release
cp target/release/hx ~/.local/bin/hx
```

Requires Rust stable. Single binary; the Linux release has no library
dependencies. If `hx` was installed by apt or Homebrew, upgrade it with
that package manager; `hx update` installs the release binary in place.

## Quick start

```sh
hx connect           # connect provider: pick provider, paste API key, choose model
hx connect provider  # same, with an explicit target
hx providers         # list built-in + saved custom providers (and who uses them)
hx providers add     # add a named custom provider without the wizard
hx setup             # channel menu: Telegram, Slack, or both
hx setup telegram    # Telegram bot wizard (verifies token)
hx setup slack       # Slack Socket Mode wizard (verifies tokens)
hx doctor          # checks config, key, provider reachability
hx run "say hi"    # one-shot
hx chat            # interactive REPL, always a new session (--resume S to continue one)
hx update          # check GitHub release and install the latest binary
hx update --check  # only report current vs latest
```

`hx connect` (or `hx connect provider`) connects with an API key (not subscription/OAuth): choose a provider such as Anthropic, OpenAI, OpenRouter, DeepSeek, Groq, Ollama, a local proxy, or a custom OpenAI-compatible endpoint. Saved `[[custom_providers]]` entries appear in the same picker, and the last row creates a new one (name, dialect, url, key, model). It lists models from the provider, lets you pick one, and saves the config to `~/.hx/config.toml` with `0600` permissions. `hx setup` opens a channel menu: Telegram, Slack, or both; `hx setup telegram`, `hx setup slack`, and `hx setup channels` skip the menu. `hx init` still writes the commented default template if you prefer editing manually.

## Config (`~/.hx/config.toml`)

| Section | What it does |
|---|---|
| `[model]` | `provider` (`openai_compat`, `anthropic`, or a `[[custom_providers]]` name), `model`, `base_url`, `api_key` / `api_key_env`, `stream_usage` |
| `[limits]` | `context_budget` (default 80k tokens), `context_window` (default 0 = use `context_budget`), `tool_output_limit` (chars), `max_steps` (default 200 tool-call rounds per turn), `max_tokens`, `bash_timeout_secs` (default 180 = 3 minutes), `image_max_bytes` (default 5 MB), `image_history_keep` (default 2), `auto_compact` (default true), `compact_threshold` (0.8), `compact_keep_recent` (6), `auto_title` (default true — retitle the session from the summary on each compaction) |
| `[tools]` | `enabled` list (`bash`, `read_file`, `write_file`, `edit_file`, `web_fetch`), `allow_shell`, `allow_shell_in_serve`, `workdir` |
| `[guardrails]` | `mode`: `plan` \| `ask` (default) \| `yolo` (legacy `permission` / `full-access` still accepted); credential/database guardrails always enforced |
| `[telegram]` | `enabled`, `bot_token` / `bot_token_env`, `allow_users` (numeric ids, empty = anyone) |
| `[slack]` | `enabled`, `bot_token` / `app_token` (+ `_env`), `allow_users`, `require_mention` |
| `[skills]` | `enabled`, `extra_dirs`; scans `~/.hx/skills` and `<workdir>/.hx/skills` for `SKILL.md` |
| `[agents]` | AGENTS.md memory: `enabled`, `files` (injected standing instructions), `memory_file` (where `remember` writes), `max_file_bytes` |
| `[[mcp.servers]]` | MCP servers: `name`, `transport` (`stdio` / `http` / `sse`), `command`/`args`/`env` or `url`/`headers`, `enabled_tools`, `disabled_tools`, `timeout_secs` |
| `[[custom_providers]]` | named providers: `name`, `dialect` (`openai_compat` / `anthropic`), `base_url`, `api_key` / `api_key_env`, `models` (picker hints), `stream_usage` — reference the name from `[model].provider` or `[[preset]].provider` |
| `[[preset]]` | named models: `hx run --model opus "..."` or `/model opus` in chat |

Any OpenAI-compatible endpoint works: LiteLLM / aswap proxy (`http://127.0.0.1:8787/v1`, model `round-robin`), OpenRouter, DeepSeek, Groq, Ollama, etc. `anthropic` provider talks to the native Messages API (with `cache_control`).

A `[[custom_providers]]` entry bundles a dialect + endpoint + key under a name, so switching providers is one line instead of four:

```toml
[[custom_providers]]
name = "aswap"
dialect = "openai_compat"          # or "anthropic"
base_url = "http://127.0.0.1:8787/v1"
api_key = ""                        # literal key, or…
api_key_env = "ASWAP_PROXY_TOKEN"   # …the env var holding it
models = ["round-robin"]            # shown by /models when listing fails
stream_usage = true

[model]
provider = "aswap"                  # [model].provider accepts the name
model = "round-robin"
```

The entry owns url/key/dialect; a non-empty `base_url` or `api_key` in `[model]` (or the preset) still overrides it, and `stream_usage` always comes from the entry. `hx providers add/remove` manage these entries from the CLI, and `hx connect` lists and edits them.

`--config <path>` or `$HX_CONFIG` overrides the config path; `$HX_STATE_DB` overrides the SQLite path.

## Guardrails & permissions

`hx` enforces a permission level and hard guardrails on every tool call. Default is `plan`. The older names `permission` (= `ask`) and `full-access` (= `yolo`) are still accepted in config and on the command line.

| Permission | Behavior |
|---|---|
| `plan` | Planning only: `read_file`, `web_fetch`, and **read-only** shell commands (`ls`, `cat`, `grep`, `find`, `git status/log/diff`, …) are allowed so the agent can gather facts. Writes, `edit_file`, mutating/unknown commands, and MCP tools are denied. |
| `ask` | Ask before every write or access (`read_file`, `write_file`, `edit_file`, `bash`, `web_fetch`, MCP tools). A denied call returns a guardrail error to the model. |
| `yolo` | No approval prompts for normal tools. A guardrail hit (secrets, database writes) is **asked, not auto-rejected** — see [Guardrail prompts](#guardrail-prompts). |

Default permission: `plan` (config `[guardrails] mode`, template default, and the agent default when no config is present). In chat, show or switch it with `/permissions` (or press **Shift+Tab**).

```toml
[guardrails]
mode = "ask"            # plan | ask | yolo
ask_timeout_secs = 30   # seconds an unanswered guardrail prompt waits (0 = hard-deny again)
ask_default = "deny"    # what happens when nobody answers: deny | allow
```

- Override per command: `hx --mode plan run "..."` or `hx chat --mode yolo` (also works after the subcommand). The flag stays `--mode` so existing scripts keep working; everywhere in chat and the UI it is called *permission*.

- Hard guardrails (every permission level, including `yolo`):
  - **Credentials:** never read, print, or exfiltrate credentials/secrets unless the user explicitly requested that credential. This covers `~/.ssh`, `~/.aws`, `.env*`, `~/.hx/config.toml`, `.netrc`, `.npmrc`, `.git-credentials`, cloud config paths, private-key files, secret env vars (`printenv`, `$..._TOKEN`, `$..._API_KEY`, etc.), and MCP inputs touching those paths. In `ask` you get an explicit warning prompt; in `yolo` the read is denied unless the user prompt names the credential (or asks with an explicit credential verb).
  - **Databases:** never write, update, delete, truncate, drop, or migrate a database. Database files (`.db`, `.sqlite`, `.sqlite3`, `.duckdb`, `.mdb`, …) cannot be written/edited; SQL mutations (`DROP`, `DELETE FROM`, `UPDATE ... SET`, `INSERT INTO`, `CREATE/ALTER TABLE`, `TRUNCATE`, `GRANT`, etc.), DB CLI scripts/stdin, Redis/Mongo writes, ORM migrations, and MCP database mutation tools are blocked at every permission level.
- Credentials may always be *read* (in every permission, `plan` included),
  but their values are redacted from `bash` / `read_file` output before the
  model, the chat transcript, or the session store ever see them. PEM blocks,
  known token prefixes (`sk-…`, `ghp_…`, `AKIA…`, JWTs), `user:pass@` URLs,
  `Bearer …` headers and `key = value` pairs whose key names a secret
  (`password`, `token`, `api_key`, `auth`, …) become `[redacted]`.
- If no interactive approver is available (for example Telegram/Slack `hx serve`), `ask` prompts are denied. Set `[guardrails] mode = "yolo"` explicitly if a channel should run tools without approval; `tools.allow_shell_in_serve` still gates `bash`. `plan` stays read-only (read-only shell commands included).

## Images

Attach a screenshot (a stack trace, an error dialog, a chart) and the agent can
read it and act on it — for example, paste a screenshot of a failing log and ask
it to diagnose and fix.

In `hx chat`:

```
› /image ~/Desktop/error.png
attached image: /Users/me/Desktop/error.png (1 attached, sent with your next message)
› why does this fail? fix it and run the tests
```

- `/image <path>` queues an image for the next message; `/image` lists the queue;
  `/image clear` drops it. Multiple images can be queued.
- Pasting just a path (`/tmp/err.png` or `"err.png"`) attaches it automatically
  and sends a default prompt describing the image.
- From the CLI: `hx run --image err.png "explain this error and patch the code"`
  (`--image` is repeatable).

Supported formats: PNG, JPEG, GIF, WebP (detected from magic bytes, not the file
extension). Limits come from `[limits]`: `image_max_bytes` (default 5 MB — larger
files are rejected with a message) and `image_history_keep` (default 2 — only the
most recent N images stay inline in the history, older ones are replaced by a
short text marker so they are not re-sent on every tool round).

Both providers carry images natively: OpenAI-compatible endpoints get
`image_url` data URLs, Anthropic gets base64 `image` blocks. `estimate_tokens`
charges a flat cost per image, so pruning and context budgeting stay accurate.
Attaching a credential-looking path (`~/.ssh`, `.env`, …) is blocked by the
credential guardrail.

## Chat UI

`hx chat` runs in a full-screen transcript box: a bordered log with its own
scroll (mouse wheel, PgUp/PgDn, arrows, End — long output does not rely on
terminal scrollback), a spinner while the agent works, and permission
prompts answered inline just above the input line. While a tool runs, its
row shows the full command (wrapped, with a live timer); when the batch
finishes it folds back to a summary (`✓ 3 commands, 1 read, 1 edit`).
Clicking a tool row — or pressing Cmd-O on macOS (Ctrl-O elsewhere) —
expands calls to show each command or path and its output (up to 40 lines
per call); click or press again to fold. Every step counts its
time: the waiting row cycles verbs (`Thinking…`, `Pondering…`, …, one every
3 s) beside a live `⠋ 12s` timer, and finished calls keep how long they took
(`✓ 1 command · 6s`; sub-second runs show decimals, `· 0.4s`, never a bare
`0s`). The input box is
multi-line: Enter sends, Shift+Enter (terminals with the kitty keyboard
protocol), Alt+Enter or Ctrl-J insert a line break, and pasted text keeps its
line breaks. ←/→ move the cursor, ↑/↓ move between input lines; on the
first/last line they recall older/newer submitted prompts (including a prompt
whose tool approval was denied, so it can be resent), and on a one-line input
with no history left they scroll the log. Home/End or Ctrl-A/Ctrl-E jump to
the line start/end, and the box grows up to 8 rows before it scrolls. While
the agent is working the input box **stays editable**: nothing is swallowed and
nothing is disabled. `Enter` **queues** the message (it runs as its own turn
after the current one), and `Ctrl+S` **steers** it into the turn in flight — the
instruction is appended to the conversation at the agent's next round, so the
work already done and the reply streamed so far are kept instead of discarded.
While a turn runs, one strip above the box shows what is waiting
(`⌛ 2 queued · 1 to steer (next: "use sqlite")`), a queued message gets its own
`queue` row in the log, and a steered one appears as a `you` row the moment the
agent reads it. `Esc` still interrupts the running turn (cancelling the model
request and signalling a running shell); pressing `Esc` a second time while it
is still stopping force-stops the process group. `Ctrl+C` on an empty draft does
the same; with text typed it just discards the draft. On a pipe or non-terminal
stdout it degrades to plain lines, so `hx chat | tee log.txt` and CI keep
working.

Two commands cover the same ground from the keyboard:

- `/queue [show|clear|drop]` — inspect what is waiting behind the turn,
  drop the next one, or empty the list. Queued prompts always run before the
  input box is read again, strictly one at a time, oldest first.
- `/steer <text>` — the typed form of `Ctrl+S`. With no turn running it is
  simply sent as a prompt.

Switching or clearing the session (`/new`, `/clear`, `/session`) drops the
queue along with the transcript, and `/quit` reports what it dropped, so a
message can never leak into another session.

### Status panel

When the terminal is wide enough (≥ 60 columns) a status panel is drawn on the
right: the **session** title, the working **folder**, the MCP
server list, and the active **permission**. The permission is coloured:
**plan** yellow, **ask** blue, **yolo** red. The **keys** block is hidden by
default — a single `ctrl+p  show keys` row sits at the bottom of the panel and
`Ctrl+P` toggles the full list (`shift+tab` permission, `shift/alt+enter` newline,
`pgup/pgdn` scroll, `cmd-o` (macOS) / `ctrl-o` or clicking a tool row expand/collapse tools, `ctrl-c` interrupt); it is
dropped when the panel is too short. The terminal tab title is
`⌬ HX | <session>` with no spinner — the terminal's own busy indicator covers that. In the [Herdr](https://herdr.dev) desktop app the tab and agent list
also show the Helix logo: the glyph is built into the binary and, when
`~/.config/herdr-app` (or `$HERDR_APP_HOME`) exists, `hx chat` writes it to
`hx/helix.svg` there and adds an `hx-agent` entry to `programs.json` (an entry
you already wrote is kept). The model updates live — switch with `/model` or `/connect` and the
panel follows on the next frame. Below ~60 columns the panel is hidden so
the transcript keeps the full width.

**Shift+Tab** at the chat prompt cycles the permission
(plan → ask → yolo → plan); the panel, footer and engine arm the new permission
immediately.

Below the input box, the footer shows the **context** meter, the last
prompt's **prompt-cache share** and **output speed** (`cache 82% · 41 tok/s`),
and the active model with its provider, on one row. Cache and speed are
**per prompt** — that prompt's own usage, not session totals (`/stats` has
those). While a prompt runs the old figures are hidden and the slot shows
`⠋ calculating… · esc 2x to interrupt` with the spinner; the new numbers
appear when it finishes. Switching session clears them too.

The **spinner** rides inline with the live row: the step in progress (the
reply being streamed, or a `thinking…` row while waiting for the model) is
prefixed with `⠋`, and a running tool carries its `⠋ 12s` counter. The log
box has no label column — each row is told apart by its colour alone.

The context meter is a 10-cell bar plus `used / max`. It updates **live while a
turn streams** (an estimate pushed at most every 250 ms and refined by the
provider's own token counts as soon as they arrive), so the percentage climbs as
the answer and tool output grow, not just after the turn settles:

```
████████░░ 38% · 53.8k / 128k · cache 82% · 41 tok/s · gpt-4o (openai_compat)
```

`used` is the estimate of the session's stored history (the same rough
four-chars-per-unit estimate auto-compact uses, with images at a flat cost).
`max` is `[limits] context_window` when set, otherwise the `[limits]
context_budget` that triggers compaction at 80% — so with the default config
the percentage is the share of the budget. Name the model's real window if you
want it to read as a true window:

```toml
[limits]
context_window = 128000
```

The meter refreshes after every turn and after `/compact`, `/clear`, `/new`,
`/sessions` and `/session`; `/status` prints the same numbers as a line.

The slash-command completion popup (press `/`) fills the input with Tab and runs
the highlighted command with Enter. Enter and Tab use the bare command name —
the `[name]` / `<path>` placeholders are hints shown in the popup, never
submitted as arguments.

### Input editing keys

| Key | Action |
|---|---|
| `Ctrl+U` (or `Cmd+Backspace` where the terminal passes it) | clear the whole input box |
| `Option+←` / `Option+→` (also `Ctrl+←/→`, `Esc b` / `Esc f`) | jump to the start of the previous / end of the next word |
| `Option+Backspace` / `Ctrl+W` | delete the word before the cursor |
| `Option+Delete` / `Alt+D` | delete the word after the cursor |
| `Ctrl+K` | delete to the end of the line |
| `Ctrl+A` / `Ctrl+E`, `Home` / `End`, `Cmd+←/→` | start / end of the line |

On macOS Terminal/iTerm2, Option must send Meta/Esc+ (Ghostty, kitty and
WezTerm do by default) for the Option shortcuts to reach hx.

### Log scopes and markup

Every transcript line carries a scope. The log is **one box**: rows span
the full interior width and the scope shows purely as colour — no gutter,
no label column. Answers (and their code blocks) sit two cells right of
the prompt, so the two never read as one block:

```
│ what does this stack trace mean?          ← bright cyan (user)
│ It is a **NullPointerException** in `parse()`.  ← default (hx)
│ ```java
│ at Foo.parse(Foo.java:42)                 ← cyan (code)
│ ✓ 1 command · 0.4s  (click or cmd-o expand)  ← green (tool, done)
│ 1.2s · 2 steps · in 840 (cache 0) / out 96 tokens  ← dim (system)
```

Your prompt sits on a `#3B3B5E` background band, inset two cells from the box
border, with two cells of padding left/right and one blank band row above and
below.

Markdown tables in an answer are drawn as aligned box grids (`┌─┬─┐`):
columns size to their widest cell, `---:` right-aligns, `**`/backticks are
stripped, and a table wider than the log shrinks its widest columns and clips
cells with `…` instead of wrapping.

Section titles (`## …`) in an answer drop their hashes, render bold and
cycle through a six-colour palette picked from the title's own text — the
same heading always gets the same colour, even after scrolling.

| Scope | Colour |
|---|---|
| user prompt | bright cyan, bold |
| agent answer | default |
| tool execution | yellow while running, green done, red failed |
| code block | cyan |
| system note | dim |
| error | bold red |

- One box, full-width rows: nothing is clipped and every row is exactly as
  wide as the frame.
- `**bold**`, `*italic*` and `` `code` `` from the model are rendered as real
  styling; fenced blocks (```` ``` ````) get their own scope. Markers that
  have no partner stay literal, so `2 * 3 = 6` is never mangled.
- On a pipe (no TTY), where colour is unavailable, the same scopes are
  printed as `label │ body`, with the markdown markers stripped.

### `/connect`, `/providers` and `/models`

`/connect` opens an interactive provider wizard inside the chat:

```
› /connect
  select · 1 of 8 · ↑↓ move · Enter pick · Esc cancel
  ▸ Anthropic (Claude API key)
    OpenAI
    OpenRouter
    …
  Base URL [https://api.anthropic.com]
  API key ••••••••••••
  12 model(s) available at this endpoint
  select · 1 of 12 · ↑↓ move · Enter pick · Esc cancel
  Save this provider as a preset? [Y/n]
  Preset name [anthropic-claude-api-key]
  connected · anthropic · claude-sonnet-4
```

- The catalog covers Anthropic, OpenAI, OpenRouter, DeepSeek, Groq, Ollama, a
  local LiteLLM proxy and any custom OpenAI-compatible endpoint. Saved
  `[[custom_providers]]` entries are listed too (pick one to edit its url/key);
  the last row creates a new named provider.
- The API key is never echoed (it shows as dots) and the models offered are the
  ones the endpoint actually reports.
- The result is written to `~/.hx/config.toml` as a new preset, so you can
  switch back to it later with `/models`.

`/providers` manages the providers you already have (adding a new one stays
with `/connect`). It lists the built-in provider `[model]` uses plus every
`[[custom_providers]]` entry (keys are only described: set / from env /
missing). Pick one, then:

- **use / change model** — pick one of its saved models or the ones the endpoint
  reports (or type an id); `[model]` is pointed at it and saved to config.
- **details** — dialect, base url, key source and which `[model]`/presets use it.
- **delete** — remove a custom entry from config (asks first). The active
  provider cannot be deleted; switch away first. Presets still pointing at a
  deleted provider are reported.

`/models` is a picker, not a list: it merges your saved presets with the models
the current provider exposes, and `↑`/`↓` moves, `Enter` picks, `Esc` cancels,
typing filters the list.

### Auto-compact

Long sessions used to run into the model context limit: the older part of the
conversation was simply dropped, so the agent forgot what it was doing. With
`[limits] auto_compact = true` (the default) hx now **summarises** the older
part of the chat instead of cutting it off:

- compaction starts when the history passes `compact_threshold` (default 80%)
  of `context_budget`
- the model is asked for a dense summary (decisions, facts, files touched,
  commands run, what is still open) without any tools
- the summary replaces the older messages, and the last `compact_keep_recent`
  messages (default 6) stay verbatim
- if the summary call fails, hx falls back to dropping the old messages rather
  than sending a request that would not fit
- the transcript shows `context at N% of the budget — compacting M older
  messages`

```
[limits]
auto_compact = true
compact_threshold = 0.8
compact_keep_recent = 6
auto_title = true
```

In chat you can also control it directly:

- `/compact` — summarise the older messages **now**, regardless of the
  threshold (or of `auto_compact = false`), and save the compacted history.
  It reports `compacted · 42 → 7 messages · ~61,000 → ~4,800 tokens`, or
  `nothing to compact` when the session is no longer than
  `compact_keep_recent`.
- `/autocompact` — show the current setting (on/off, threshold, budget,
  kept messages). `/autocompact on` / `/autocompact off` toggles it for the
  running chat and writes `auto_compact` back to `~/.hx/config.toml`.

A compaction that happens mid-turn now rewrites the stored session instead of
appending to it, so the next turn loads the compacted history.

### Session titles

Each session can have a short human title next to its key
(`hx chat · cli:chat-3 — Fix S3 upload retries`). hx can write it itself: on
every compaction (auto or `/compact`) the model reads the fresh conversation
summary and rewrites the title, so it follows the conversation as it drifts.
Turn that off with `auto_title = false` in `[limits]`.

- `/title` — show the current title
- `/title auto` — derive a title from the conversation now
- `/title <text>` — set it by hand · `/title clear` — remove it
- `hx title <session>` / `hx title <session> "text"` / `hx title <session> --auto`
  do the same from the shell.

Titles show in the window header, the side panel, `/session`, `/sessions`
and `hx sessions` (which falls back to the last-prompt preview when untitled).

### Command completion

Typing `/` opens a completion popup above the input line listing every chat
command with its arguments and a short description:

```
╭─ commands · 13 matches · ↑↓ select · Tab/Enter run · Esc close ─╮
▸ /menu            interactive menu (switch model, stats, update, ...)
  /model [name]    pick a model interactively, or switch by preset/model id
  /models          list current model and configured presets
  /permissions [p] show or switch the permission (plan | ask | yolo)
  /image <path>    attach an image (png/jpeg/gif/webp) to the next message
  …
╰──────────────────────────────────────────────────────────────────╯
```

- `↑` / `↓` move the highlight (wrapping around), `Tab` fills the input with
  the highlighted command, `Enter` runs it, `Esc` closes the popup.
- The list narrows as you type (`/im` → `/image`) and disappears once the
  input contains a space, so `/image /tmp/err.png` keeps working normally.
- `/help` prints the same list, so the popup and the help text never drift.

### Images in the chat channels

The Telegram and Slack channels accept image uploads too, so you can send a
screenshot of an error log straight from your phone or from Slack:

- **Telegram** — send a photo (the largest size is used) or an image document.
  The bot resolves the file through `getFile` and inlines it in the turn.
- **Slack** — upload a file with an `image/*` mime type; the bot downloads it
  with its own token and inlines it.

A caption becomes the prompt; without one the agent is asked to describe the
image and act on it. The size limit is the same `[limits] image_max_bytes` used
by the CLI, and non-image files are ignored.

## Skills

A skill is a folder containing `SKILL.md` with YAML frontmatter (`name`, `description`):

```
~/.hx/skills/<name>/SKILL.md
<workdir>/.hx/skills/<name>/SKILL.md
```

```markdown
---
name: review
description: Review a diff for bugs and risky changes
---
1. Read the diff.
2. List findings with file:line.
```

`hx` scans these folders at startup. The project skill overrides a global skill with the same name. Only a compact index (name, description, path) is added to the system prompt; the model loads the full `SKILL.md` with `read_file` when needed. Supporting files in the skill folder are read the same way. Add extra roots with `[skills] extra_dirs = ["..."]`, or disable with `enabled = false`. In chat, `/skills` lists what was found.

## Agent memory (AGENTS.md)

The agent can carry a persistent knowledge base, rules, persona, or memory across
sessions: just drop markdown files into the project (or your home) and they are
injected into the system prompt, before the skills index and the guardrails.
Claude Code's `CLAUDE.md` is picked up as an alias when no `AGENTS.md` sits next
to it.

```
~/AGENTS.md             # user-wide: every project, any agent tool
~/.hx/AGENTS.md          # hx's own internal rules
<workdir>/AGENTS.md      # project rules
<workdir>/AGENTS.local.md # persistent notes (the `remember` tool writes here)
<workdir>/CLAUDE.md      # alias, only used if AGENTS.md is absent
```

Injection order is fixed (user-wide → hx internal → project → local →
CLAUDE.md alias), missing
files are skipped, and each file is clipped to `[agents] max_file_bytes` (16 KB
default). Full control via config:

```toml
[agents]
enabled = true
files = ["~/AGENTS.md", "~/.hx/AGENTS.md", "AGENTS.md", "AGENTS.local.md", "CLAUDE.md"]
memory_file = "AGENTS.local.md"
max_file_bytes = 16384
```

For durable notes the agent has a `remember` tool that appends `- note` to
`memory_file` (creating the file and a `## Notes` section when needed, deduping
exact lines). You can do the same by hand: `hx memory "staging host is blue-7"`,
and `hx memory` (or `/memory` in chat) shows what is loaded right now — useful
to check what actually reached the prompt.

## MCP servers

`hx` is an MCP client. Servers are configured as `[[mcp.servers]]` tables; enabled servers connect lazily on the first turn.

```toml
[[mcp.servers]]
name = "filesystem"
transport = "stdio"                  # stdio | http | sse
command = "npx"
args = ["-y", "@modelcontextprotocol/server-filesystem", "/home/me/project"]
env = { SOME_TOKEN = "..." }
enabled_tools = []                   # empty = all tools
disabled_tools = []
timeout_secs = 30

[[mcp.servers]]
name = "remote"
transport = "http"                   # streamable HTTP; use "sse" for legacy SSE
url = "https://example.com/mcp"
headers = { Authorization = "Bearer ..." }
```

- Tools are registered as `mcp__<server>__<tool>` (sanitized; long names are shortened with a hash to fit the 64-char provider limit).
- `inputSchema` from the server becomes the tool schema; `tools/call` results are returned as text (non-text blocks are summarized) and clipped by `[limits] tool_output_limit`.
- `enabled_tools` is an allowlist when non-empty; `disabled_tools` always excludes matching raw tool names.
- A failed server logs a warning and does not block the rest of `hx`. In chat, `/mcp` lists connected servers and tools.

### Reloading changes

Edits to `config.toml` (models, presets, providers, `[[mcp.servers]]`), new or
changed skills (`SKILL.md`) and AGENTS.md-style memory files apply **without a
restart**. `hx chat` checks before every turn and reloads automatically; type
`/reload` to do it right away. `hx serve` checks before every inbound message.
MCP servers are reconnected only when `[mcp]` changed. The session's model and
permission are kept; a config that fails to parse is ignored (the running
one stays) and the error is shown.
- Transport details: `stdio` speaks newline-delimited JSON-RPC over stdin/stdout; `http` uses Streamable HTTP (JSON or SSE responses, `Mcp-Session-Id`); `sse` uses the legacy SSE endpoint event + POST flow.

## Sessions

Every conversation is stored in `~/.hx/state.db` and can be resumed later.

```sh
hx chat                      # always a brand-new session (cli:chat-N)
hx chat --resume fix-bug     # continue cli:fix-bug
hx chat --resume cli:fix-bug # full keys work too
hx sessions                  # list with msgs/turns/tokens/cache% and a preview
hx history fix-bug           # last 20 stored messages as plain text
hx history cli:fix-bug --limit 0   # everything
```

`hx chat` never silently reopens an old conversation: every bare invocation
starts a fresh `cli:chat-N` key. If you leave before sending a single prompt,
that empty session is discarded — nothing is written to the history. Use
`hx chat --resume <session>` (or `/sessions` inside the chat) to continue an
existing one.

In `hx chat`:

| command | what it does |
| --- | --- |
| `/sessions` | list sessions (current marked `*`, with msg count, time, preview) and switch to the one picked — arrow keys in the TUI, a number/name on a pipe |
| `/session` | show the current session, message/turn counts and model |
| `/session <name>` | switch to (or create) `cli:<name>` |
| `/session rename <new>` | rename the current session (refuses to overwrite an existing one) |
| `/session delete [name]` | delete a session after a yes/no confirmation |
| `/title [auto\|clear\|<text>]` | show, set, clear, or model-derive the session title |
| `/history [n\|all]` | print the stored history of the current session (default 20 messages) |
| `/new [name]` | start a fresh session (`cli:chat-N` if no name is given) and clear the log — the chat starts on a clean screen |
| `/clear` | clear this session's history (keeping the session) and wipe the log — starts fresh on a clean screen |

`/new` and `/clear` both wipe the on-screen log (`/clear` also deletes the
current session's stored history). For `/new`: the previous
session's lines disappear from the transcript box, the banner is re-printed with
the new session key, and the panel/footer (session, model, mode, context meter)
re-point to it. Nothing is deleted — the old history stays in `~/.hx/state.db`
and comes back with `/sessions` or `/session <old-name>`. Scrolling up after
`/new` shows only the new session's lines. Typing `/new <name>` for a session
that already exists resumes that history (context included) but still starts the
screen clean, and says how many stored messages were carried over.

`/menu` exposes the same things as `s` (sessions) and `h` (history).

Session keys: `cli:<name>` for chat and `run --session`, `run:<rand>` for
throwaway `hx run` calls, `tg:<chat_id>` for Telegram,
`slack:<channel>[:<thread_ts>]` for Slack. A bare name such as `fix-bug`
resolves to `cli:fix-bug` when no exact key matches.

## CLI

```
hx init [--force]                      write default config
hx connect [provider] [--force]        connect a provider: pick provider, API key, model
hx providers                           list built-in + custom providers, and who uses them
hx providers add --name N --base-url U [--dialect D] [--api-key K | --api-key-env E]
                                       [--model M]... [--use] [--no-stream-usage]
                                       add/replace a [[custom_providers]] entry (--use also points [model] at it)
hx providers remove N                  remove a [[custom_providers]] entry
hx setup [telegram|slack|channels] [--force]
                                       set up chat channels; no target = menu
hx [--mode plan|ask|yolo] <command>
hx run [--session S] [--model M] [--image PATH]... TEXT
                                       one-shot prompt (streams to stdout, tool log to stderr; asks when permission is ask)
hx chat [--resume S] [--model M]       REPL: /menu /model [name|pick] /models /permissions [plan|ask|yolo] /image /skills /mcp /reload /connect /providers /stats /sessions /session [name|rename|delete] /title [auto|clear|text] /history [n|all] /new [name] /clear /status /update /help /quit
hx update [--check] [--force]          check GitHub latest release; install binary in place (--force reinstalls)
hx serve [--channel telegram|slack|all] [--model M]
hx models                              list default + presets, key present?
hx skills                              list discovered skills (~/.hx/skills, project)
hx memory [note]                       show loaded AGENTS.md memory files, or append `note`
hx title S [TEXT|--auto]               show, set, or model-derive a session's title
hx mcp                                 connect configured MCP servers and list tools
hx sessions                            sessions with msgs/turns/tokens/cache% + preview
hx history KEY [--limit N]             print a session's stored messages (N=0 → all, default 20)
hx stats [--session KEY]               token totals + cache hit rate
hx reset --session KEY                 clear a session's history
hx doctor                              config + reachability probe
```

Session keys: `cli:<name>` for chat/run `--session`, `run:<rand>` for throwaway runs, `tg:<chat_id>` for Telegram, `slack:<channel>[:<thread_ts>]` for Slack — see [Sessions](#sessions).

## Channels

Fastest path: run the interactive wizard, then start the gateway.

```sh
hx setup telegram      # or: hx setup slack, hx setup channels (both)
hx doctor
hx --mode yolo serve --channel telegram   # or --mode plan for read-only
```

The wizard prints the setup steps, asks for tokens with hidden input,
verifies them live (Telegram `getMe`; Slack `apps.connections.open` and
`auth.test`), asks for the user allowlist (and `require_mention` for Slack),
then saves `~/.hx/config.toml` with `0600` permissions. Press Enter at a token
prompt to keep the current token (inline or from `bot_token_env` /
`app_token_env`). A token that fails verification is only saved after you
confirm.

`hx serve` has no interactive approver, so the default `ask` permission
denies every tool ask. Run serve with `--mode plan` (read-only tools) or
`--mode yolo` (tools without prompts; credential and database
guardrails still apply), or set `[guardrails] mode` in the config.

Manual setup:

### Telegram

1. Create a bot with @BotFather, copy the token.
2. In `~/.hx/config.toml`:
   ```toml
   [telegram]
   enabled = true
   bot_token_env = "HX_TELEGRAM_TOKEN"   # or bot_token = "..."
   allow_users = [123456789]             # your numeric Telegram user id
   ```
3. `export HX_TELEGRAM_TOKEN=...` and run `hx serve --channel telegram`.

`hx setup telegram` (or `slack`) does steps 2–3 for you: after saving it installs
`hx serve --channel <what you set up>` as a login/boot service (see
[Autostart](#autostart)); running setup again refreshes it.

Uses Bot API long polling (`getUpdates`), no public IP/webhook needed. Each chat is its own session; replies are chunked at 4000 chars. Shell tool is disabled in serve mode unless `tools.allow_shell_in_serve = true`.

### Slack (Socket Mode)

1. Create a Slack app (from scratch) for your workspace.
2. Enable **Socket Mode** → generate an app-level token with `connections:write` (`xapp-...`).
3. Bot token scopes: `chat:write`, `app_mentions:read`, `channels:history`, `groups:history`, `im:history`, `mpim:history`.
4. Event subscriptions: `message.channels`, `message.groups`, `message.im`, `message.mpim`. Install the app to the workspace and copy the bot token (`xoxb-...`).
5. In `~/.hx/config.toml`:
   ```toml
   [slack]
   enabled = true
   app_token_env = "HX_SLACK_APP_TOKEN"
   bot_token_env = "HX_SLACK_BOT_TOKEN"
   allow_users = ["U01234567"]   # empty = anyone in the workspace
   require_mention = true        # in channels; DMs are always answered
   ```
6. `export HX_SLACK_APP_TOKEN=xapp-... HX_SLACK_BOT_TOKEN=xoxb-...` and run `hx serve --channel slack`.

DMs get their own session; channel threads share a session per thread and replies go in-thread. Messages from bots are ignored; duplicate events are de-duplicated.

### Autostart

`hx setup telegram|slack|channels` installs the gateway as a service right
after saving, so it starts at login/boot and restarts if it exits:

- macOS: LaunchAgent `~/Library/LaunchAgents/id.web.bill.helix.serve.plist`
  (`RunAtLoad`, `KeepAlive`, 10 s throttle).
- Linux: systemd user unit `~/.config/systemd/user/hx-serve.service`
  (`Restart=always`); `loginctl enable-linger` is tried so it also runs at
  boot without a login.

Env vars the config points at (API key / token envs, `PATH`) are copied into
the service file, which is written `0600`. Log: `~/.hx/logs/serve.log`.

```sh
hx service status                       # also shown by `hx doctor`
hx service install --channel telegram   # refresh after changing env vars or the binary
hx service uninstall
```

## How it saves tokens & time

- **Stable prompt prefix** — system prompt is fixed per workdir; tools come after system, history after tools. Anthropic gets explicit `cache_control` breakpoints (system, last tool, last message); OpenAI-compatible providers cache automatically. `hx stats` shows the cache hit rate.
- **Local pruning first, LLM compaction when needed** — old tool results are collapsed to a one-line marker (last 4 kept) when a session exceeds `limits.context_budget`; past `compact_threshold` (or on `/compact`) the older chat is summarised by the model. Disable the summary call with `/autocompact off` or `auto_compact = false`.
- **Truncation is surfaced, not hidden** — when a reply is cut off at `limits.max_tokens`, the provider's `finish_reason` is read: the agent warns, keeps the text, drops the half-formed tool call, and continues where it stopped (3 cuts in a row → error). Hitting `limits.max_steps` emits a warning and the turn reports `step_limit_hit`, so the CLI/chat says the job may be unfinished instead of passing off the summary as a finished answer.
- **Tool output cap** — each tool result is clipped to `limits.tool_output_limit` chars (head + tail).
- **Minimal core** — small system prompt, 5 small tools, no memory/telemetry LLM calls (titles piggyback on compaction, or `/title auto`), no background agents.
- **Lean process** — Rust single binary; SQLite (WAL) in `~/.hx/state.db`.

## Memory use

![Bar chart, memory use of one chat session after one reply: Helix 3.6 MB, OpenCode 329 MB, Hermes 716 MB](docs/memory.svg)

| Tool | At the prompt | After one reply | Processes |
| --- | ---: | ---: | ---: |
| Helix 0.18.0 | 3.1 MB (3.0–3.1) | 3.6 MB (3.6–3.6) | 1 |
| OpenCode 2.7.0 | 317 MB (281–317) | 329 MB (286–332) | 2 |
| Hermes 1.0.1 | 619 MB (594–693) | 716 MB (700–803) | 2 |

Median of 5 runs (min–max), measured 2026-12-30 on an Apple M1 with 8 GB, macOS 27.
Linux numbers will differ. Each tool ran its interactive chat with a clean config, no
MCP servers and a local mock model that sends a one-word reply, so long sessions and
tool calls are not covered. The figure is the physical footprint ("Memory" in Activity
Monitor) of every process the tool starts: OpenCode's includes its background server,
and Hermes' includes the gateway it starts by itself (415 MB; the chat process alone
is 301 MB).

Run it yourself on a Mac with all three tools installed:

```sh
cargo build --release
scripts/bench-memory.py --hx target/release/hx
```

## Layout

```
src/main.rs        CLI (clap) — init/setup/run/chat/serve/models/sessions/stats/reset/doctor/update
src/repl.rs        interactive REPL: slash commands, /menu, /model picker, colored prompt
src/update.rs      GitHub release check + self-update binary installer
src/config.rs      config.toml load/save/resolve (defaults, presets, custom providers, env keys)
src/setup.rs       interactive wizards: hx connect (provider) and hx setup (Telegram/Slack)
src/connect.rs     provider catalog + shared connect wizard (built-in and named custom providers)
src/skills.rs      SKILL.md discovery/frontmatter parser + system prompt index
src/guard.rs       permission levels, approval prompts, credential/database guardrails
src/mcp.rs         MCP client: stdio, Streamable HTTP, legacy SSE, tool routing
src/model.rs       normalized Message / Part / ToolSpec / Usage
src/provider/      Provider trait + anthropic.rs (Messages API SSE) + openai.rs (Chat Completions SSE)
src/agent.rs       agent loop, tool rounds, prune_history, default_system
src/tools.rs       bash / read_file / write_file / edit_file / web_fetch + MCP tool routing
src/session.rs     SQLite store: sessions, messages, usage
src/engine.rs      ties config + provider + agent + store for a session key
src/channel/       channel kit (per-session locks, chunking) + telegram.rs + slack.rs
scripts/           release.sh + deb.py + apt.py (tarball, raw binary, .deb, signed apt repo) + release-macos.sh (macOS assets)
LICENSE            MIT
```

Tests: `cargo test` (unit tests for pruning, clipping, chunking, message conversion, config parsing, guardrails/permissions, skills, MCP stdio/HTTP mock servers).

## License

MIT — see `LICENSE`.
