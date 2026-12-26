# ne-data

Collects daily market data into plain [Parquet](https://parquet.apache.org) files, in a folder or an S3 bucket. Any tool can read them.

**Status: being built.** It collects index members and daily prices, and computes one table from them. Company filings and news come next.

## How it works

- **Who is in an index**: `members/2026-03-06.json`, read anew every day, with sector, industry and weight. Prices follow it: a new member has its whole past the same day, and one that left keeps its files. `renames.json` joins the two names of a stock whose ticker changed.
- **One file per day**: `prices/2026-03-06.parquet`, one row per symbol. It holds the prices as they were traded that day. A later split changes nothing in it.
- **Each file says what is wrong with it.** The metadata entry `collector` names the symbols that are missing and those on which two sources disagree. Nothing is ever filled in with another day's number.
- **A new symbol gets its past once**: `history/ABC.parquet`, from Yahoo. When a symbol leaves your list, all its files stay.
- **One list of splits**: `splits.json`. A split that the prices don't show is named and not applied.
- **Readers get a computed table**: `panel/2026-03-06.parquet`, every symbol over the last 600 days, with splits and dividends taken out. It is made anew each time, so there is nothing to repair.
- **Index levels and rates**, such as the VIX: `levels.parquet`, each as one long series.
- **One command, at any time.** `prices` completes the last five weekdays. In the evening it adds today from Yahoo. The next morning it replaces that with the settled prices from Polygon and FRED. A run that failed is repaired by the next one.
- **One symbol can't stop the others.** A stock can join or leave the list at any time. What was collected stays.

## Use

Needs [rustup](https://rustup.rs) and `make`.

1. Copy `collector.example.toml` to `collector.toml`, and set the folder.
2. Put symbols that are in no index in `symbols.txt` in that folder.
3. `cargo run --release -- members`, then `cargo run --release -- prices`, then `cargo run --release -- panel` and `cargo run --release -- levels`

They log one JSON line per step, and exit with 1 if a source is down or more than 5% of the symbols have no price or no history. If the list of an index can't be had, its last one stays in use.

Daily files, histories and levels:

| Column | |
| --- | --- |
| `day`, `symbol` | |
| `open`, `high`, `low`, `close`, `vwap` | As traded, in the currency of the exchange |
| `volume` | Shares |
| `dividend` | Paid on each share. Who buys on this day or later doesn't get it |
| `source` | `yahoo` is an evening price, `polygon` and `fred` are settled |

A history counts all prices in the shares of one day, `shares_of` in its metadata.

The table:

| Column | |
| --- | --- |
| `trading_day`, `ticker` | |
| `open_raw`, `high_raw`, `low_raw`, `close_raw` | In the shares of the last day, as if each dividend had been invested in the same stock |
| `volume_raw` | In the shares of the last day |
| `dividends` | Divide a price by it to put the dividends back |
| `listed` | Whether the symbol is on your list today |

Yahoo offers no official service, and an index's list belongs to its owner. Check each vendor's terms before you use or publish its data.

`make check` runs what CI runs. [ARCHITECTURE.md](ARCHITECTURE.md) says what each module owns.
