# Changes — AGENTS.md agent memory (targeted for v0.12.5)

## New: AGENTS.md standing instructions & persistent memory

The agent now loads markdown files as a knowledge base / rules / persona /
persistent memory, injected into the system prompt on every turn.

### Files injected (in order)
- `~/.hx/AGENTS.md` — global memory, applies in every project
- `<workdir>/AGENTS.md` — project rules
- `<workdir>/AGENTS.local.md` — persistent notes (written by `remember`)
- `<workdir>/CLAUDE.md` — alias; used only when no `AGENTS.md` sits next to it

Missing files are skipped, empty files ignored, duplicate paths deduped.
Each file is clipped to `[agents] max_file_bytes` (default 16 KB) with a
marker for the dropped tail, so a large file cannot burn context.
The prompt section shows which file each rule came from and states that the
guardrails win on conflict.

### Prompt order (persona → memory → skills → guardrails)
```
default_system()  (persona, hardcoded)
  + AGENTS.md memory section      (new)
  + skills index                  (existing)
  + guardrails section            (existing, always last / authoritative)
```

### New tool: `remember`
- Appends `- note` to `[agents] memory_file` (default `AGENTS.local.md`).
- Creates the file + `## Notes` section when needed; appends into an existing
  section; dedupes exact lines; collapses multi-line notes to one bullet;
  refuses to grow the file past the byte cap.
- Guarded like any write: blocked in `plan`, approval in `ask`, allowed in
  `yolo`.

### New CLI / chat commands
- `hx memory` — show which memory files are loaded and their content.
- `hx memory "note text"` — append a note to `AGENTS.local.md`.
- `/memory` (chat) — same, interactive.

### Config
```toml
[agents]
enabled = true
files = ["~/.hx/AGENTS.md", "AGENTS.md", "AGENTS.local.md", "CLAUDE.md"]
memory_file = "AGENTS.local.md"
max_file_bytes = 16384
```
Defaults match the template; `files = []` restores the defaults.

### Files changed
- `src/agents.rs` (new) — discovery, prompt section, `append_note`, tests (14)
- `src/config.rs` — `[agents]` section + template + defaults
- `src/engine.rs` — load memory at startup, inject into system prompt, wire
  `remember` into the tool registry
- `src/tools.rs` — `remember` tool spec + execution
- `src/guard.rs` — permission handling for `remember`
- `src/repl.rs` — `/memory` command
- `src/tui.rs` — slash-command entry
- `src/main.rs` — `hx memory` subcommand
- `README.md` — `[agents]` config row + "Agent memory" section

### Tests
167 passing (was 152): 14 new in `agents`, 1 new engine injection test.

### Not included (parallel work, separate PR)
- `hx chat` always-new-session behavior (`src/session.rs` + README hunks) —
  left untouched in this branch.