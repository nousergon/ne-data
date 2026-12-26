# Architecture

One row per module. A new module adds its row.

| Module | The one thing it owns |
| --- | --- |
| `src/main.rs` | The commands, one JSON log line per key step with the run id, and exit 1 on failure |
| `src/config.rs` | The settings file, and finding a key without storing it |
| `src/prices.rs` | The job that completes the last days of prices, and when a day is good enough |
| `src/merge.rs` | Which of two prices for the same symbol and day we keep |
| `src/bar.rs` | One symbol's day, and the file that holds a day of them |
| `src/sources/` | One file per vendor: its address, and its answer as bars |
| `src/http.rs` | Asking, trying again, and errors that can't hold a key |
| `src/store.rs` | Reading and replacing files in a folder or in S3 |

Prices are stored as traded, and splits will be a list of their own that a reader applies. The usual alternative, storing prices already adjusted, means rewriting every old file at each split, and that is where wrong prices come from.
