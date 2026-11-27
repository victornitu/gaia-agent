# 05 — Tool system and tool contracts

## Shared conventions

- **Schemas** come from the `Args` type via schemars (`tools::schema`), so the schema the model sees and the decoder Rig applies cannot drift.
- **Errors** are `ToolError` values whose messages are written for the model. Each kind maps to a Rig `ToolErrorKind` (`InvalidArgs`, `NotFound`, `Provider`, `Network`, `Other`), and `Refused` maps to a Rig refusal. Messages contain no secrets or host paths.
- **Long content is paged.** A `PageView` returns `{source, title, content_type, total_chars, offset, text, next_offset?, matches?}`, capped at `MAX_TOOL_OUTPUT_CHARS` (12,000). With `find`, it returns up to 12 case-insensitive matches with 300 characters of context each.
- **Per-task state** lives in `TaskContext`: the prepared attachment, plus a `PageCache` of up to 64 documents so paging never refetches.
- **All outbound HTTP** goes through `SafeHttp` ([10-security](10-security-and-threat-model.md)).

---

## `web_search`

| | |
| --- | --- |
| Purpose | Find candidate sources |
| Input | `{query: string (1–400 chars), max_results?: 1–10 (default 6)}` |
| Output | `{query, results: [{title, url, snippet}]}` |
| Errors | `InvalidArgs` (query), `Network`, `Upstream` (provider status/body ≤300 chars) |
| Side effects | One paid API call to Tavily or Brave |
| Security | Fixed provider host; the key travels in a header and is redacted from traces |
| Limits | Response ≤ `MAX_DOWNLOAD_BYTES` |
| When to use | Discovering pages; never cite a snippet without opening the page |
| Registered | Only if a search key is configured |

Example: `{"query": "Malko Competition winners list"}` → `{"results":[{"title":"Malko Competition - Wikipedia","url":"https://en.wikipedia.org/...","snippet":"..."}]}`.

## `fetch_url`

| | |
| --- | --- |
| Purpose | Read a public page or file |
| Input | `{url, offset?, find?}` |
| Output | A `PageView`, or **an image block** for image URLs (≤5 MB) |
| Handles | HTML (html2text, tables kept, `<title>` extracted), PDF, text, JSON, CSV, xlsx/docx/pptx, zip listings |
| Errors | `Refused` (scheme, port, credentials, non-public IP or host, redirect to one), `InvalidArgs`, `NotFound` (404), `Network`, `Unavailable` (audio/video) |
| Security | `SafeHttp` and SSRF controls; at most 5 redirects, each re-validated; no proxy |
| Limits | 30 s timeout, 25 MiB, 2 retries for 429/5xx (honouring `Retry-After` ≤10 s) |
| Tests | `net::tests::*`, `agent::ssrf_attempts_from_the_model_are_refused`, `untrusted_page_content_is_returned_as_data`, `slow_tools_hit_the_task_timeout` |

Example: `{"url":"https://example.org/report.pdf","find":"veterinarian"}` → `{"source":"https://example.org/report.pdf","content_type":"application/pdf","total_chars":48210,"offset":0,"text":"…first 1,500 chars…","next_offset":1500,"matches":[{"offset":20341,"text":"…context…"}]}`.

## `wikipedia`

| | |
| --- | --- |
| Purpose | Search Wikipedia, or read an article **as it was on a date** |
| Input | `{action: "search" \| "page", query, as_of?: "YYYY-MM-DD", lang?: "en", offset?, find?}` |
| Output | search: `{query, results:[{title, snippet}]}`; page: a `PageView` whose title includes the revision id and timestamp, and whose source is `index.php?oldid=…` |
| How | MediaWiki Action API: `list=search`; for `as_of`, `prop=revisions&rvdir=older&rvstart=<date>T23:59:59Z&rvlimit=1` → `action=parse&oldid=` → HTML → text |
| Errors | `InvalidArgs` (date format, language code), `NotFound` (missing title or no revision before the date) |
| Security | The language code is validated `[a-z-]{2,12}` because it becomes part of the hostname |
| When to use | Any question about Wikipedia content, especially "the 2022 version" or "as of July 2023" |

## `calculator`

| | |
| --- | --- |
| Input | `{operation: "evaluate" \| "days_between" \| "add_days", expression?, date?, other_date?, days?}` |
| Output | `{result: string}` |
| Semantics | Our own closed parser (R2-S06): `+ - * / % ^`, parentheses, `sqrt cbrt ln log log10 log2 exp abs floor ceil round trunc min max pow sin cos tan asin acos atan`, `pi`, `e`. Integers are exact 128-bit; `7/2 = 3.5` (exact when divisible); integer powers are exact; a decimal point or exponent makes the value f64. `^` is right-associative and binds tighter than unary minus. Dates are proleptic Gregorian, via chrono. |
| Errors | `InvalidArgs` (syntax, unknown names, division by zero, overflow, domain errors, non-finite results, missing fields, expressions over 2,000 chars or 64 nesting levels, bad dates) |
| Side effects | None; no variables persist between calls |
| Tests | `tools::calculator::tests` |

## `run_python`

| | |
| --- | --- |
| Input | `{code: string ≤100 kB}` |
| Output | `{exit_code, stdout (≤12k chars), stderr (≤4k chars), limit_exceeded?}` |
| Environment | CPython 3.12 (WASI), standard library only; `/data` holds the attachment read-only, plus one CSV per spreadsheet sheet |
| Isolation | No sockets in WASI preview 1; no host files outside `/data`; empty environment; `-I -S` flags |
| Limits | Fuel 2×10¹⁰ (≈ seconds of CPU), 256 MiB memory, 64 KiB per output stream, 30 s wall clock or the task deadline, whichever is first (per-store epoch callback, 50 ms tick), at most 2 interpreters at once; dropping the call stops the interpreter |
| Registered | Only when the interpreter file is present and its SHA-256 matches |
| Tests | `sandbox::tests` (12): network and file escape, path traversal, other tasks' files, environment, read-only `/data`, memory, CPU, output, concurrent deadlines, cancellation, recovery, missing or altered interpreter. Run on macOS arm64 and Linux arm64; see [11-testing](11-testing.md). |

## `read_attachment`

| | |
| --- | --- |
| Input | `{offset?, find?}` |
| Output | A `PageView` plus `size_bytes` and `python_sandbox_paths`, **or an image block** for images |
| Handles | text/code/CSV/JSON; spreadsheets (every sheet as CSV, exact values; xlsx streamed, ≤5,000 rows × 256 columns, ≤500,000 cells, truncation flagged); PDF; DOCX; PPTX (zip preflight: member count, declared sizes, compression ratio); zip (≤200 members, ≤64 MiB, no nested expansion); text ≤2 M chars; 60 s parse timeout; audio → Whisper transcript (cached per task, metered) |
| Errors | `NotFound` (no attachment), `Failed` (parse error, or transcription not configured) |
| Security | Files are identified by content; parsing happens in memory; parser panics are caught; files are never executed |

## `youtube_video`

| | |
| --- | --- |
| Input | `{url (youtube.com / youtu.be / shorts), question}` |
| Output | `{url (canonical), title?, channel?, analysis?, note?}` |
| How | oEmbed for metadata; **Gemini** (`VIDEO_MODEL`) receives the URL as a video part along with a focused question |
| Nature | **Probabilistic sub-call.** The answer is evidence, not ground truth |
| Security | The URL is canonicalised and the 11-character id validated; the video is never downloaded |
| Without a Gemini key | Metadata plus a note telling the model to look for a transcript elsewhere |

## `chess_analysis`

| | |
| --- | --- |
| Input | `{fen}` |
| Output | `{side_to_move, in_check, legal_moves[], checking_moves[], captures[], mate_in_1[], mate_in_2[], search_complete}` in SAN |
| How | `cozy-chess` (MIT) rules and validation; SAN naming and an exhaustive 3-ply mate-in-2 search are our own, on the blocking pool, capped at 2 million positions (`search_complete: false` when the cap is hit) |
| Errors | `InvalidArgs` (FEN syntax; illegal position: no or two kings, pawns on the back rank, the side not to move in check, bad castling rights) |
| Why it exists | Reading the board from an image is the model's job. Whether a move is legal or forces mate is a rules question, so a rules engine answers it. |

## Cross-cutting: integrity, metering and provenance

Added in the remediation pass ([17](17-independent-review-and-remediation.md)).

- **Integrity.** Every model-directed URL, and every redirect hop, passes `IntegrityPolicy` inside `SafeHttp`. The scoring API, running Spaces and recognisable benchmark-answer material are refused. `web_search` also refuses answer-hunting or question-copying queries, and withholds forbidden results (`withheld_by_policy`).
- **Metering.** Search, transcription and video calls are counted per task when attempted, capped (`AGENT_MAX_*_CALLS`) and priced only with operator estimates (`*_COST_USD_PER_CALL`).
- **Provenance.** Tools record what they read in `TaskContext::sources`, saved with the result.
- **Credentials.** Search API calls use `SafeHttp::api_client`, which follows no redirects.
