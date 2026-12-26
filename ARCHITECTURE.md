# Architecture

One row per module. A new module adds its row.

| Module | The one thing it owns |
| --- | --- |
| `src/main.rs` | The commands, one JSON log line per key step with the run id, and exit 1 on failure |
| `src/config.rs` | The settings file, and finding a key without storing it |
| `src/members.rs` | Who is on our list, who joined, left or has a new name, and when a list is broken |
| `src/prices.rs` | The job that completes the last days of prices, and when a day is good enough |
| `src/merge.rs` | Which of two prices for the same symbol and day we keep |
| `src/history.rs` | A symbol's past from before we collected it: when to fetch it, and in whose shares it is |
| `src/splits.rs` | The list of splits, and whether one really happened |
| `src/levels.rs` | The long series of index levels and rates |
| `src/panel.rs` | The table that readers use: splits and dividends taken out, and what looks wrong in it |
| `src/bar.rs` | One symbol's day, and the file that holds many of them |
| `src/sources/` | One file per vendor: its address, and its answer as what we keep |
| `src/http.rs` | Asking, trying again, and errors that can't hold a key |
| `src/fake.rs` | The internet, for tests |
| `src/store.rs` | Reading and replacing files in a folder or in S3 |

Prices are stored as traded, splits are a list of their own, and the table for readers is computed from both. The usual alternative, storing prices already adjusted, means rewriting every old file at each split, and that is where wrong prices come from.
