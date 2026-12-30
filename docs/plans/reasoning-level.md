# Plan: reasoning level (off/low/medium/high) — hx + aswap

Status: DRAFT for review · 2026-12-30

## 1. Hasil investigasi (bukti)

| Layer | Kondisi sekarang | Bukti |
|---|---|---|
| hx 0.15.4 | Tidak mengirim parameter reasoning apa pun. Struct `Request` hanya punya `model, system, messages, tools, max_tokens`. | `src/model.rs:96`, `src/provider/openai.rs:218`, `src/provider/anthropic.rs:200` |
| aswap, dialek sama (OpenAI→OpenAI, Anthropic→Anthropic) | **Berhasil.** Body di-pass apa adanya, hanya `model` yang diganti (`rewriteModel`). | Unit probe `translateRequest`: `reasoning_effort:"high"` dan `thinking{budget_tokens:2048}` ikut keluar |
| aswap, lintas dialek (OpenAI↔Anthropic) | **Hilang.** `AnthropicToOpenAI` / `OpenAIToAnthropic` tidak memetakan `thinking` ↔ `reasoning_effort` (field ada di struct, tapi tidak disalin). | Unit probe: output tanpa field reasoning; `internal/proxy/convert.go:37,253` |
| aswap alias | `proxy_aliases` = `map[string][]string`, tanpa opsi per alias. | `internal/config/config.go:103` |
| Upstream (harbour/sumopod) | **Belum terverifikasi.** E2E gagal: `gpt-5.6-sol` di luar Agent Pass, lalu quota harbour habis (reset 08:49). `sumopod/*` (preset hx) tidak ada di provider aswap saat ini. | Respons error proxy |

Kesimpulan: hambatan utamanya ada di **hx** (tidak pernah mengirim). aswap cukup ditambal untuk jalur lintas dialek.

## 2. Desain

### Level & mapping (satu tabel, dipakai di dua repo)

| Level | OpenAI `reasoning_effort` | Anthropic `thinking.budget_tokens` |
|---|---|---|
| `off` / unset | field tidak dikirim (default provider) | field tidak dikirim |
| `low` | `"low"` | 2048 |
| `medium` | `"medium"` | 8192 |
| `high` | `"high"` | 24576 |

Mapping balik di aswap (Anthropic→OpenAI): `budget < 4096 → low`, `< 16384 → medium`, selain itu `high`; `type:"disabled"` → tidak dikirim.

### Prioritas di hx
`--reasoning` (CLI) > `/reasoning` (sesi REPL) > `[[preset]].reasoning` > `[model].reasoning` > unset.

## 3. Pekerjaan — hx

1. **Config** (`src/config.rs`): enum `ReasoningLevel { Off, Low, Medium, High }` (serde lowercase). Tambah `reasoning: Option<ReasoningLevel>` ke `ModelSection` dan `Preset`. Tambah juga di template `hx init` (dikomentari).
2. **Request** (`src/model.rs`): `Request.reasoning: Option<ReasoningLevel>`. Di-resolve di `engine.rs`/`agent.rs` sesuai prioritas di atas.
3. **OpenAI provider** (`src/provider/openai.rs`): kalau level ≠ off, set `body["reasoning_effort"]`.
4. **Anthropic provider** (`src/provider/anthropic.rs`): set `body["thinking"] = {type:"enabled", budget_tokens}`. Pastikan `max_tokens > budget_tokens`; kalau tidak, naikkan menjadi `budget + max_tokens` (aturan API). Jangan kirim `temperature` (hx memang belum mengirim, cukup dijaga).
5. **Respons**: parse delta `reasoning_content` (OpenAI) dan `thinking_delta` (Anthropic). Tampilkan redup/opsional di TUI, **jangan** simpan sebagai teks asisten.
   - ⚠️ Anthropic + tool use: thinking block (beserta `signature`) dari turn asisten terakhir **wajib** dikirim balik, kalau tidak API error. Perlu varian baru `Part::Thinking { text, signature }` di `model.rs` dan serialisasi di `anthropic.rs`. Ini bagian paling berisiko.
   - OpenAI-compat (mis. DeepSeek): jangan kirim balik `reasoning_content` di history (sebagian provider menolaknya).
6. **CLI/REPL**: flag `--reasoning <level>` di `run` dan `chat`; slash command `/reasoning [level]` (tanpa argumen = tampilkan level aktif); level tampil di status bar dan `hx doctor`.
7. **Tes**: unit body builder (4 level × 2 provider), invarian `max_tokens > budget`, round-trip thinking block di history, parse config dan preset.

## 4. Pekerjaan — aswap

1. **`convert.go` AnthropicToOpenAI**: petakan `req.Thinking` → `out.ReasoningEffort` (aturan threshold di atas). Hanya untuk `isReasoningModel(model)` atau selalu? → *Usul: selalu kirim; upstream yang tidak mendukung umumnya mengabaikan.* (perlu keputusan, lihat §6)
2. **`convert.go` OpenAIToAnthropic**: petakan `req.ReasoningEffort` → `out.Thinking`; naikkan `MaxTokens` kalau ≤ budget; buang `Temperature`/`TopP` saat thinking aktif (Anthropic menolak kombinasi tertentu).
3. **Respons lintas dialek**: pastikan thinking Anthropic → `reasoning_content` OpenAI (stream dan non-stream). Cek `stream.go` / `OpenAIToAnthropicResponse`; saat ini `convert.go:91` membuang thinking block di history.
4. **(Opsional, fase 2) Opsi per alias**: key baru `proxy_alias_options: { "<alias>": { "reasoning_effort": "high" } }` (tidak mengubah tipe `proxy_aliases`, jadi tetap back-compat). Diinjeksi hanya kalau client tidak mengirim sendiri. Ini memungkinkan agent lain (Claude Code/Codex) memilih level lewat nama model.
5. **Tes**: perluas `convert_test.go` (4 arah × level, invarian max_tokens) + tes injeksi alias.

## 5. Urutan & estimasi

| Fase | Isi | Estimasi |
|---|---|---|
| 0 | E2E upstream: kirim `reasoning_effort` low vs high ke 1 model OpenAI-compat + 1 Anthropic via aswap setelah quota reset; bandingkan `usage.completion_tokens`/reasoning tokens | 0.5 jam |
| 1 | hx: config + request + body builder OpenAI/Anthropic + CLI/REPL (tanpa thinking di history) | 0.5–1 hari |
| 2 | hx: `Part::Thinking` + round-trip signature untuk Anthropic + tool use | 0.5–1 hari |
| 3 | aswap: mapping lintas dialek + respons | 0.5 hari |
| 4 | aswap: `proxy_alias_options` (opsional) | 0.5 hari |

Fase 1 sudah berguna sendiri untuk jalur dialek-sama (setup saat ini: hx `openai_compat` → aswap → provider OpenAI-compat).

## 6. Keputusan yang perlu di-review

1. Nilai budget Anthropic (2048/8192/24576): OK, atau perlu `budget_tokens` eksplisit di config?
2. Saat `off`: omit field (usulan), atau kirim eksplisit `"none"`/`disabled`? Omit = perilaku default model; eksplisit = benar-benar mematikan.
3. aswap: injeksi `reasoning_effort` ke semua model, atau hanya yang `isReasoningModel`? Ada risiko upstream yang ketat menolak field yang tidak dikenal.
4. Reasoning text ditampilkan di TUI (redup, bisa di-toggle) atau disembunyikan total?
5. Fase 4 (opsi alias) perlu sekarang atau ditunda?

## 7. Risiko

- Upstream reseller (harbour/sumopod) bisa saja mengabaikan field reasoning. Fase 0 wajib sebelum mengklaim fitur jalan.
- Thinking Anthropic + tool use tanpa round-trip signature → error 400. Karena itu fase 2 harus selesai sebelum `reasoning` diaktifkan untuk provider `anthropic`. Sementara itu, tolak `reasoning` + `anthropic` di config dengan error yang jelas.
- `max_tokens` default hx 4096 terlalu kecil untuk `high` di OpenAI (reasoning tokens ikut dihitung) → beri peringatan atau naikkan otomatis saat level `high`.

## 8. Addendum: dukungan provider lain (cek docs resmi, 2026-12-30)

| Provider | On/off | Level | Catatan |
|---|---|---|---|
| OpenAI | — | `reasoning_effort` low/medium/high | standar |
| Anthropic | `thinking{type,budget_tokens}` | budget token | signature wajib dikirim balik saat ada tool use |
| DeepSeek | `thinking{type:enabled/disabled}` (extra_body) | `reasoning_effort` low/high/max (Anthropic: `output_config.effort`) | default on/high; thinking menolak `temperature`; `reasoning_content` di history diabaikan |
| Qwen (DashScope) | `enable_thinking` true/false (extra_body) | `reasoning_effort` (Qwen3.8+); model lama pakai `thinking_budget` | ada model "thinking-only" yang tidak bisa dimatikan |
| Z.ai (GLM) | `thinking{type:enabled/disabled}` | **tidak ada level** (hanya on/off) | GLM-5.3+ selalu berpikir; `clear_thinking:false` → `reasoning_content` wajib dikirim balik |

Implikasi desain: satu `reasoning_effort` tidak cukup. hx perlu **profil dialek reasoning** per provider/preset (`reasoning_style = "openai" | "anthropic" | "deepseek" | "qwen" | "zai"`), dengan auto-deteksi dari nama model. Untuk provider yang hanya on/off, `low` = off, `medium`/`high` = on. Round-trip `reasoning_content` menjadi wajib untuk Z.ai (preserved thinking) dan dibuang untuk DeepSeek.

## 9. Addendum: level dinamis (tanpa hardcode level per model)

- API provider (`GET /v1/models` DeepSeek/Qwen/Z.ai) **tidak** mengembalikan info kapabilitas reasoning, hanya `id/object/owned_by`. Jadi probe langsung ke provider tidak bisa diandalkan.
- Sumber data yang bisa dipakai: **models.dev `api.json`** (katalog yang sama dengan `~/.aswap/catalog.json`). Per model ada `reasoning`, `reasoning_options` (`toggle` | `effort{values}` | `budget_tokens{min}`), dan `interleaved.field`. Contoh: deepseek-v4-flash → toggle + effort[low,high,max]; glm-5.4 → effort[low,high,max]; qwen3.6-plus → toggle + budget_tokens; gpt-5.4 → effort[none..xhigh].
- Desain hibrida:
  1. **Level & validasi = data-driven** dari katalog (cache lokal plus refresh berkala, mis. `hx models --refresh`). `/reasoning` menampilkan nilai yang valid untuk model aktif; level di luar daftar dipetakan ke nilai terdekat.
  2. **Encoding ke wire = adapter kecil per dialek** (bukan per model): `effort` → `reasoning_effort` (OpenAI-compat) atau `output_config.effort` (Anthropic); `toggle` → `thinking{type}` (DeepSeek/Z.ai/Anthropic) atau `enable_thinking` (Qwen); `budget_tokens` → `thinking.budget_tokens` atau `thinking_budget` (Qwen). Dialek ditentukan dari provider id / field `npm` katalog. Override manual per preset tetap ada.
  3. **Round-trip history** dari `interleaved.field`: ada → kirim balik `reasoning_content`; tidak ada → buang.
  4. Fallback kalau model tidak ada di katalog: tanpa reasoning, kecuali di-set manual di preset.
- Risiko: katalog pihak ketiga bisa terlambat atau salah → error 400 dari provider ditangkap, lalu retry sekali tanpa field reasoning disertai peringatan.
