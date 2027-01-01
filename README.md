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
                   # in `hx chat`: /update and /update check (Esc cancels)
```

### Onboarding: `hx init`

```bash
curl -fsSL https://helix.bill.web.id/install.sh | sh
hx init
```

`hx init` is a guided setup with three steps; every menu has a **Back** entry:

1. **Model** — pick how to connect: an API key provider (see `hx connect` below), a
   **Claude subscription** (Pro/Max: browser login on claude.ai, paste the code back), or
   a **ChatGPT subscription** (Plus/Pro, same login as the Codex CLI; the browser redirects
   to `localhost:1455`, or paste the redirect URL on a headless box). A one-word test
   request is sent; if it fails you can connect again or keep it anyway.
   Subscription tokens are stored in `~/.hx/auth.json` (0600) and refreshed automatically,
   never in `config.toml`. Providers: `claude_subscription`, `codex`.
2. **Channels** — Telegram, Slack, both, or skip. Tokens are verified against the
   Telegram/Slack API; on failure choose retry with a new token, use it anyway, or go
   back to the previous menu. Backing out discards that channel's half-entered values.
3. **Save** — review the summary, save, or go back. With channels, the gateway service is
   started and checked; if it is not running the last log lines are shown with a retry.

On a re-run, every value already in the config (model login or API key, bot tokens) is
offered as **keep the current value / replace it** — shown masked (`sk-a…wxyz`).
`hx init --template [--force]` writes the commented default config instead.

`hx connect` (or `hx connect provider`) connects with an API key: choose a provider such as Anthropic, OpenAI, OpenRouter, DeepSeek, Groq, Ollama, a local proxy, or a custom OpenAI-compatible endpoint. Saved `[[custom_providers]]` entries appear in the same picker, and the last row creates a new one (name, dialect, url, key, model). It lists models from the provider, lets you pick one, and saves the config to `~/.hx/config.toml` with `0600` permissions. `hx setup` opens a channel menu: Telegram, Slack, or both; `hx setup telegram`, `hx setup slack`, and `hx setup channels` skip the menu. `hx init --template` writes the commented default template if you prefer editing manually.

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
| `[[preset]]` | named models: `hx run --model opus "..."` or `/models opus` in chat |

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

`hx chat` is full screen. From top to bottom: a header (session, folder,
model, and any MCP server that needs attention), the log with its own scroll
(mouse wheel, PgUp/PgDn), whatever is waiting for you, a rule that doubles as
the **context gauge**, the prompt, and one row of hints. An empty chat opens on
a start screen: the armed permission, the state of each MCP server, and the
last session you can resume.

Every tool call is one row: what ran, on what, the result and the time. A
running call shows its full command, wrapped, and the command types itself out
one character per frame — it keeps reading out after the call finishes, so a
run is visible as it happens (a very long command speeds up instead of taking
more than a few seconds). A run of more than five calls folds its oldest into
`12 earlier steps`; file writes stay visible. Clicking a tool row, or pressing Cmd+O on macOS (Ctrl+O
elsewhere), shows every call with its output (up to 40 lines each); do it
again to fold.

A file write also shows its diff under the call, in every permission mode:
removed lines on red, added lines on green, the words that changed on a
stronger shade, and the code itself coloured. Up to 24 rows are shown, or 400
after pressing the same key. Credential files (`.env`, keys) are never shown.

An approval takes **one key**: `y` allows, `n` or Esc denies, Enter alone
denies. File writes show their diff first, and a long command or diff scrolls
with PgUp/PgDn. An approval can appear while you are typing, so letters only
count as an answer once the keyboard has rested for 0.6 s; until then they go
into your draft.

The input box is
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
While a turn runs, the rows above the gauge show what it is doing, for how
long, and what waits behind it (`steer`, `queued`). A steered or queued message
joins the log the moment the agent reads it, and a half-typed one is still in
the prompt when the turn ends. `Esc` still interrupts the running turn (cancelling the model
request and signalling a running shell); pressing `Esc` a second time while it
is still stopping force-stops the process group. `Ctrl+C` on an empty draft does
the same; with text typed it just discards the draft. On a pipe or non-terminal
stdout it degrades to plain lines, so `hx chat | tee log.txt` and CI keep
working.

Want the chat in the normal terminal instead — text you can select and copy,
and that stays in the scrollback? Run `hx chat --plain`, or set `HX_PLAIN=1`
(for example in `~/.zshrc`). Plain mode prints the same log lines, tool calls
included, but has no slash-command popup, context gauge or typing during a turn.

Two commands cover the same ground from the keyboard:

- `/queue [show|clear|drop]` — inspect what is waiting behind the turn,
  drop the next one, or empty the list. Queued prompts always run before the
  input box is read again, strictly one at a time, oldest first.
- `/steer <text>` — the typed form of `Ctrl+S`. With no turn running it is
  simply sent as a prompt.

Switching or clearing the session (`/new`, `/clear`, `/session`) drops the
queue along with the transcript, and `/quit` reports what it dropped, so a
message can never leak into another session.

### Permission, keys and gauge

The permission sits in the prompt itself: **plan** yellow, **ask** blue,
**yolo** red. **Shift+Tab** cycles it (plan → ask → yolo → plan) and the engine
arms it immediately. `Ctrl+P` shows or hides the key list.

The gauge is the rule above the prompt. It thickens as the context fills, and
its tick marks where older messages get summarised. It moves **live while a turn
streams** (an estimate pushed at most every 250 ms and refined by the provider's
own token counts as soon as they arrive). The numbers are on the hint row:

```
━━━━━━━━━━━━━━━━━━━━───────────────────────────┼───────────

 ask  Ask anything, or type / for commands

ctrl+p keys                              context 27k of 80k
```

Each turn ends with its own figures: `Done in 6.2s, 2 steps. 12k in (82%
cached), 1.1k out, 41 tok/s.` `/stats` has the session totals.

The terminal tab title is `⌬ HX | <session>` with no spinner — the terminal's
own busy indicator covers that. In the [Herdr](https://herdr.dev) desktop app
the tab and agent list also show the Helix logo: the glyph is built into the
binary and, when `~/.config/herdr-app` (or `$HERDR_APP_HOME`) exists, `hx chat`
writes it to `hx/helix.svg` there and adds an `hx-agent` entry to
`programs.json` (an entry you already wrote is kept).

### Colours

hx never paints over the terminal's own background. It uses 24-bit colour where
`COLORTERM` or the terminal's name announces it, the 256-colour palette for
`*-256color` (what an ssh session usually gets), and your own sixteen colours
otherwise. `NO_COLOR` turns colour off.

Set `HX_THEME=light` if you use a light terminal. Terminals that export
`COLORFGBG` (iTerm2, Konsole, rxvt) are detected.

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

Press `/` for every command at once, grouped by topic. Typing fades what does
not match, the arrows move, Tab fills the prompt and Enter runs the command.
Terminals smaller than 84x26 get a scrolling list instead. Enter and Tab use the bare command name —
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

Your prompt sits on its own band, with a blank row above and below it; the answer under it starts at the same
column. Everything in the log uses the full width of the
terminal, and text wraps between words.

Markdown tables in an answer are drawn as aligned box grids (`┌─┬─┐`):
columns size to their widest cell, `---:` right-aligns, `**`/backticks are
stripped, and a table wider than the log shrinks its widest columns and clips
cells with `…` instead of wrapping.

Section titles (`## …`) in an answer drop their hashes and render bold.

| Row | Look |
|---|---|
| your prompt | on a band |
| answer | default |
| tool call | yellow while it runs, green if it may have changed something, grey if it only read, red if it failed |
| code block | grey |
| system note | dim |
| error | red |

- `**bold**` and `*italic*` from the model render bold, `` `code` `` in blue; fenced blocks (```` ``` ````) get their own scope. Markers that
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

Titles show in the header, `/session`, `/sessions`
and `hx sessions` (which falls back to the last-prompt preview when untitled).

### Command completion

Typing `/` opens a completion popup above the input line listing every chat
command with its arguments and a short description:

```
╭─ commands · 12 matches · ↑↓ select · Tab/Enter run · Esc close ─╮
▸ /menu            interactive menu (switch model, stats, update, ...)
  /models [name]   pick a model interactively, or switch by preset/model id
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
the new session key, and the header and gauge (session, model, mode, context meter)
re-point to it. Nothing is deleted — the old history stays in `~/.hx/state.db`
and comes back with `/sessions` or `/session <old-name>`. Scrolling up after
`/new` shows only the new session's lines. Typing `/new <name>` for a session
that already exists resumes that history (context included) but still starts the
screen clean, and says how many stored messages were carried over.

`/menu` exposes the same things as `s` (sessions) and `h` (history).

Session keys: `cli:<name>` for chat and `run --session`, `run:<rand>` for
throwaway `hx run` calls, `tg:<chat_id>[:<name>]` for Telegram,
`slack:<channel>[:<thread_ts>]` for Slack. A bare name such as `fix-bug`
resolves to `cli:fix-bug` when no exact key matches.

## CLI

```
hx init [--template [--force]]         guided setup (model + channels); --template writes default config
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
hx chat [--resume S] [--model M]       REPL: /menu /models [name] /permissions [plan|ask|yolo] /image /skills /mcp /reload /connect /providers /stats /sessions /session [name|rename|delete] /title [auto|clear|text] /history [n|all] /new [name] /clear /status /update /help /quit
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

Session keys: `cli:<name>` for chat/run `--session`, `run:<rand>` for throwaway runs, `tg:<chat_id>[:<name>]` for Telegram, `slack:<channel>[:<thread_ts>]` for Slack — see [Sessions](#sessions).

## Desktop (web UI)

`hx desktop` runs Helix in a desktop window: a local web UI over the same engine, sessions, config and models as the terminal UI.

```bash
hx desktop                          # opens an app window (Chrome --app, else default browser)
hx desktop --no-open --port 7900    # just print the URL
hx desktop --workdir ~/code/app --model deepseek --mode ask
```

- **Local only**: binds `127.0.0.1`; every request needs a random per-launch token (it's in the printed/opened URL). Without it you get `401`.
- **Self-contained**: HTML/CSS/JS are embedded in the binary. No npm, no CDN, no external network assets. The bundled fonts (Geist, Geist Mono, Niphra Serif) are under the SIL Open Font License; the texts are in `assets/desktop/fonts/`.
- **Sessions sidebar**: your terminal sessions, the same ones `hx chat` uses (`cli:` keys), so a chat started in either place continues in the other. Telegram, Slack and one-shot `hx run` sessions are not shown. Grouped by day, with search (⌘K / Ctrl+K). You can create, switch, rename (click the title) and clear. The bin on a chat deletes it, the bin on a day deletes the chats listed under it; both ask first.
- **Chat**: answers stream live over SSE. Markdown and code blocks render, and tool calls fold out; a file write shows its diff. Usage is shown per turn, and a meter shows how full the context is. A **Stop** button cancels the turn.
- **Permission mode**: switch plan / ask / yolo under the message box, between turns. It applies to every session of the window until it closes and is not saved to the config.
- **Approvals**: in `ask` mode, tool calls that need permission appear as allow/deny cards.
- **Commands**: type `/` for `/compact`, `/clear`, `/new`, `/rename`, `/delete`, `/plan`, `/ask`, `/yolo`, `/image` and `/update`.
- **Model picker** per session (presets and `[[custom_providers]]`). Images can be pasted, picked, or dropped anywhere in the window.
- **Updates**: **Update** at the bottom of the sidebar (or `/update`) looks for a new release, installs it and restarts hx on the same port, so the window comes back by itself. Nothing is checked until you ask.
- Light/dark theme follows the OS. API keys are never sent to the page.

| Flag | Default | |
|---|---|---|
| `--port` | `7878` | port on 127.0.0.1 |
| `--no-open` | off | print the URL only |
| `--workdir` | `[tools] workdir`, else cwd | where the agent's tools run |
| `--model` | config default | model for sessions with none stored |
| `--mode` | config | `plan` \| `ask` \| `yolo` |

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

The bot has a command menu (type `/` in the chat). It is registered by
`hx setup telegram` and again whenever `hx serve` starts, from the same list the
chat prompt uses: `/models`, `/reasoning`, `/sessions`, `/session`, `/new`,
`/title`, `/history`, `/clear`, `/skills`, `/compact`, `/memory` (show only),
`/stats`, `/status`, `/mcp` and `/help`. Pickers are inline buttons; `/clear` and
`/session delete` ask first. The model, reasoning level and active session are
kept per chat, and a chat only sees its own sessions. Commands that need the
terminal or are risky from a chat (`/connect`, `/permissions`, `/update`, …) stay
in `hx chat`. With an empty `allow_users`, anyone who finds the bot can use it.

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

Without a service manager the same gateway can run in the background; the log
goes to `~/.hx/logs/serve.log` and the pid/argv to `~/.hx/serve.daemon`:

```sh
hx serve daemon                         # start in background (foreground `hx serve` is unchanged)
hx serve status                         # exit 1 when nothing is running
hx serve restart                        # re-read config.toml: models, presets, providers, tokens
hx serve stop
```

`hx serve restart` works for both: a service-managed gateway is kickstarted,
a background one is restarted with the same argv. Env vars and the binary path
are baked into the service file, so after changing those use
`hx service install` instead.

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
src/repl.rs        interactive REPL: slash commands, /menu, /models picker, colored prompt
src/update.rs      GitHub release check + self-update binary installer
src/config.rs      config.toml load/save/resolve (defaults, presets, custom providers, env keys)
src/setup.rs       interactive wizards: hx connect (provider) and hx setup (Telegram/Slack)
src/connect.rs     provider catalog + shared connect wizard (built-in and named custom providers)
src/skills.rs      SKILL.md discovery/frontmatter parser + system prompt index
src/frame.rs       chat screen layout and colours
src/diff.rs        file diffs shown in approvals and in the log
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
