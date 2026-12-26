# ne-data

Collects daily market data into plain [Parquet](https://parquet.apache.org) files, in a folder or an S3 bucket. Any tool can read them.

**Status: being built.** It collects daily prices. Splits, long history and index members come next.

## How it works

- **One file per day**: `prices/2026-03-06.parquet`, one row per symbol. It holds the prices as they were traded that day. A later split changes nothing in it.
- **Each file says what is wrong with it.** The metadata entry `collector` names the symbols that are missing and those on which two sources disagree. Nothing is ever filled in with another day's number.
- **One command, at any time.** `prices` completes the last five weekdays. In the evening it adds today from Yahoo. The next morning it replaces that with the settled prices from Polygon and FRED. A run that failed is repaired by the next one.
- **One symbol can't stop the others.** A stock can join or leave the list at any time. What was collected stays.

## Use

Needs [rustup](https://rustup.rs) and `make`.

1. Copy `collector.example.toml` to `collector.toml`, and set the folder.
2. Put your symbols in `symbols.txt` in that folder.
3. `cargo run --release -- prices`

It logs one JSON line per step and exits with 1 if a source is down or more than 5% of the symbols have no price.

| Column | |
| --- | --- |
| `day`, `symbol` | |
| `open`, `high`, `low`, `close`, `vwap` | As traded, in the currency of the exchange |
| `volume` | Shares |
| `source` | `yahoo` is an evening price, `polygon` and `fred` are settled |

Yahoo offers no official service. Check each vendor's terms before you use or publish its data.

`make check` runs what CI runs. [ARCHITECTURE.md](ARCHITECTURE.md) says what each module owns.
