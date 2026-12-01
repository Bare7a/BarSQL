# 📥 Import & Export

Load a **CSV** (or any delimited file) or a **JSON** file, or run a **`.sql` script**, from the ⬆ button in the Schema Explorer or a schema's or table's right-click menu.

The importer has four steps: **File**, **Preview**, **Columns** and **Import**. A SQL script needs only the first and the last.

- **Drop a file** onto it or browse for one. The format comes from the file (its extension, then its first few KB), and **Read as** changes it when the guess is wrong
- **Preview** shows the first rows as the import will read them, with the delimiter and other CSV options above them
- **Columns** maps each of the file's columns to a column of the table, with the types a new table gets
- **Import** sums up what will happen, then shows progress and the result: rows loaded, rows skipped and why, and **Open table** to see them
- **Next** (or Enter) walks the steps, and the import runs only from the last one, so its summary is always seen first. The step marks jump back, or ahead to any step the file has reached
- **Delete existing rows first** sits on the Import step beside the button it runs before, which then reads **Delete rows and import** in red

## CSV

- **Delimiter auto-detected** (`,` `;` tab `|`) - the one that splits every line the same way wins, so commas inside quoted values don't fool it; override it if you'd rather
- **Column mapping** - each source column shows its first value and the target column it loads into, with a warning when its values may not fit that column's type; blank the target to skip that column entirely
- **Import into an existing table**, optionally emptying it first, **or create a new one** with types inferred from the data (integer, decimal, boolean, date, timestamp, text) - each one editable before you commit to it, and named in your engine's own dialect
- Headers optional, `NULL` text configurable (`\N`, `NULL`, whatever your exporter writes), leading lines skippable for files with a preamble, whitespace trimmable
- **Empty fields keep their meaning**: a bare one is `NULL`, a quoted `""` is an empty string - the same convention Postgres `COPY … FORMAT csv` uses, and what lets a BarSQL CSV export load straight back in. In a numeric or date column, where `""` is never valid, both mean `NULL`
- The Import button says how many rows it will load once the file is counted
- UTF-8 BOMs stripped, ragged rows tolerated, and the preview warns when a file isn't UTF-8 (like Excel's Windows-1252 CSVs), whose unreadable characters would load as `�`
- **Bad rows are skipped and reported**, not fatal - or tick **stop at the first error** if you'd rather nothing partial lands
- Rows load in batches with live progress, and **Stop** ends a long run

## JSON

- **An array of objects**, as BarSQL's own JSON export writes, or **JSON Lines** with one object per line (mongoexport, BigQuery, log pipelines). Objects printed one after another over several lines, as `jq` prints them, load too
- **Each key is a column**, in the order the keys first appear. Rows don't need the same keys: a missing one loads as `NULL`
- **Nested objects and arrays load as JSON** into one column: `jsonb` on Postgres, `JSON` on MySQL, text elsewhere. A new table gets that type for them
- **Types come from the values**: whole numbers, decimals, booleans, dates and timestamps. Strings stay text even when they look like numbers, so `"007"` keeps its zeros
- **Numbers keep every digit**: they load as written, never through a float
- Files up to 64 MB are read whole to find their columns and count their rows. Bigger ones take their columns from the first 1,000 rows, and a key that only shows up later is named in the result rather than dropped silently
- **A bad row is skipped and reported** with its line number. In JSON Lines only that line is lost
- **A BarSQL JSON export loads back unchanged**, with one exception: a JSON `null` stored in a json column comes back as SQL `NULL`, because the export writes both as `null`

## SQL scripts

A `.sql` file runs statement by statement on one connection, so `SET`, temp tables and scripted transactions behave. You get a progress bar and a count - not thousands of result tabs. It's also how a [table backup](schema.md#-table-backups) comes back. The file must be UTF-8 (a BOM is fine); any other encoding is refused rather than loaded with `�` in place of what it can't read.

> Batches are committed as they go, so a stopped or failed import keeps the rows it had already
> loaded and tells you how many that was. Read-only connections refuse imports outright.

## 📤 Export

- **Text** / **CSV** / **JSON** / **Markdown** / **SQL INSERT** - SQL is written for the connection's own engine: its identifier quoting, `N''` strings and `1`/`0` booleans on SQL Server, and literals that read the same whatever the server's string settings
- Export all or **selected** rows and columns
- Copy to clipboard or **save to file**
- Remembers your last export format
- **CSV, JSON and SQL exports import back cleanly** - `NULL` stays apart from an empty string, and cells that spreadsheets would treat as formulas are guarded on the way out of a CSV and unguarded on the way in
