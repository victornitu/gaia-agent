# 07 — The GAIA scoring API

Base URL: `https://agents-course-unit4-scoring.hf.space` (`GAIA_API_URL`). The contract below was verified on 2026-11-26 against `/openapi.json` and live `GET` calls. `POST /submit` was **not** called.

| Endpoint | Request | Response | Our client |
| --- | --- | --- | --- |
| `GET /questions` | — | `[Question]` | `GaiaClient::questions` (2 retries on transient errors) |
| `GET /random-question` | — | `Question` | `GaiaClient::random_question` |
| `GET /files/{task_id}` | path: task id | attachment bytes | `GaiaClient::attachment` (task id must match `[A-Za-z0-9_-]+`; size-limited; 2 retries) |
| `POST /submit` | `Submission` | `ScoreResponse` or `{detail}` | `GaiaClient::submit` (**one** attempt; a timeout becomes `Uncertain`) |

```json
// Question (the Level field is capitalised; file_name is "" when there is no file)
{"task_id": "uuid", "question": "…", "Level": "1", "file_name": "uuid.xlsx"}
// Submission
{"username": "victornitu",
 "agent_code": "https://huggingface.co/spaces/victornitu/Final_Assignment_Template/tree/main",
 "answers": [{"task_id": "uuid", "submitted_answer": "…"}]}
// ScoreResponse
{"username": "…", "score": 35.0, "correct_count": 7, "total_attempted": 20, "message": "…", "timestamp": "…"}
```

Notes:

- `submitted_answer` accepts string, integer or number. We always send strings, which keeps exactly what the model wrote, such as `"89706.00"`, which a float would turn into `89706`.
- `agent_code` must be at least 10 characters. We additionally require `https://huggingface.co/spaces/...`.
- The client disables redirects: the scoring host is fixed, and following a redirect could send the submission elsewhere.
- **This API is never exposed to the model.** Only the CLI, the runner and the web handlers call it. General research tools cannot reach it either: the integrity policy refuses the configured scoring origin and the course host, directly and through redirects.
- **Submission outcomes** are classified by what they prove: a connection never made is `NotSent`; a 4xx is `Rejected` (not recorded); a timeout, lost connection, 5xx (the schema documents 500 as "failed to update dataset", which may follow a write), 3xx or unreadable 2xx is `Uncertain`. Only `NotSent` and `Rejected` allow another attempt without an explicit override.
- **`score`** has no documented unit or formula, and the server source is not public. It is shown verbatim next to ratios with explicit denominators (see [08](08-evaluation-framework.md#reading-the-scoring-response)).
