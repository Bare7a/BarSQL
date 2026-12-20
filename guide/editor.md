# 🧠 SQL Editor

- **Tabbed** workspace with drag-and-drop tabs and **session restore**
- A native code editor with tree-sitter highlighting, code folding, find & replace and dark/light themes
- **Smart autocomplete** - fuzzy matching, context-aware (`SELECT` / `FROM` / `JOIN` / `WHERE` / `UPDATE` / `DELETE` / `INSERT`), `schema.table.column` dot completion, quoted identifiers, aliases and CTEs
- Built-in **`JOIN` snippets** where a join fits
- **Function completion and hover** for every engine - each dialect's built-in functions (from about 150 on SQLite to over 400 on ClickHouse) plus the server's own (user functions, extensions, ClickHouse combinators like `sumIf`), each with its signatures, return type and a short description
- **Procedure completion** - `CALL` on PostgreSQL and MySQL / MariaDB, and `EXEC` on SQL Server, offer the server's procedures (with SQL Server's own `sp_` ones), qualified with their schema when they need it; `CALL` adds the parentheses, `EXEC` leaves them out
- Driver-correct identifier quoting (PostgreSQL, MySQL, SQLite, SQL Server `[brackets]`, ClickHouse)
- **VS Code-style multiple cursors** - `Ctrl/⌘+D` adds a cursor at the next occurrence of the word or selection, `Ctrl/⌘+Shift+L` at every one, `Ctrl/⌘+K Ctrl/⌘+D` skips one and `Ctrl/⌘+U` takes the last back
- **Occurrence highlighting** - the word at the caret, or the selected text, is marked wherever else it appears
- **VS Code-style line commands** - copy, cut and paste whole lines, move and duplicate lines, toggle comments
- **Run selection** (`Ctrl/⌘+Enter`) - with nothing selected it runs the statement under the caret, briefly highlighting it / **run all** (`Ctrl/⌘+Shift+Enter`) / **stop** long-running queries
- **Query parameters** - `:name` placeholders ask for their values before a run (values are SQL, so quote text; empty means `NULL`) and the last values come back next time. Casts like `::int`, strings and comments are left alone
- **Every-row guard** - an `UPDATE` or `DELETE` without a `WHERE` asks before it runs
- **Go to definition** (`F12` or `⌘/Ctrl`-click) - an alias or CTE jumps to where the query declares it, and a table (or a column's table) opens in the grid
- **Go to line** (`Ctrl+G`, on macOS too) - a line, or `line:column`
- **Errors point at the problem** - the word where a run failed is underlined in the editor, even when the engine names an unknown column without saying where. When a table or column the schema has is close to that name, **Did you mean …?** comes with a button that swaps it in
- **Streaming results** - rows render as the driver yields them
- **Multi-statement scripts** - run several `;`-separated statements at once; they execute in order on one connection, so temp tables, `SET` and scripted `BEGIN` / `COMMIT` hold. SQL Server scripts run batch by batch, split on `GO` (`GO 3` runs a batch three times)
- **Messages tab** - PostgreSQL notices, MySQL warnings, SQL Server `PRINT` and `RAISERROR` output, grouped under the statement that raised them, with levels and codes; it opens by itself when a run returns nothing else
- **Multiple result outputs** - a script or stored procedure that returns several result sets shows each in its own switchable result tab, query plans included; a failing statement reports its error and stops the run
- **Pinned transactions** per tab - run `BEGIN` / `COMMIT` / `ROLLBACK` as SQL or from the toolbar; queries run inside the open transaction until you commit or roll back (on every engine that holds one: not ClickHouse or Turso). Closing the tab, quitting or restarting for an update asks before rolling it back. On macOS so do the Dock's Quit, logging out and shutting down, which BarSQL cancels to ask. Renaming a connection or moving it to a folder keeps it open; disconnecting, or changing how it connects, rolls its tabs' transactions back and says so. Savepoints you make last until the transaction ends, across runs
- **Another database for the tab** - on a connection with **Show all databases** on, the database button in the toolbar moves the tab to another of the server's databases, and suggestions follow it there. It waits while the tab has an open transaction or staged edits
- **Query plan viewer** (`Ctrl/⌘+Shift+E`) - see below
- **Relational algebra graph** (`Ctrl/⌘+Shift+R`) - see below
- **Query builder tabs** (`Ctrl/⌘+Shift+B`) - see below
- `UPDATE` / `DELETE` / `INSERT` with **`RETURNING`** flow back to the Results Grid
- Gutter icons to run individual statements
- Right-click menu with run, explain, **relational algebra**, **open in builder**, go to definition, **change all occurrences**, toggle comment and **format SQL**
- **Remappable keyboard shortcuts**

## 🧭 Query Plan Viewer

**Explain** (`Ctrl/⌘+Shift+E`) plans the statement under the cursor and shows the engine's plan as one tree, whichever database you're on. Nothing runs - the numbers are the planner's estimates. **Explain analyze** (`Ctrl/⌘+Shift+A`, or the menu on the toolbar's Explain button) _executes_ the statement instead and reports what really happened: measured rows, real timings, loop counts.

Typing `EXPLAIN` yourself works the same way - **Run** recognises it and opens the plan viewer instead of dumping the engine's raw rows into the grid. Statements whose output already carries structure (any `FORMAT JSON`, MySQL's `EXPLAIN ANALYZE`, `EXPLAIN QUERY PLAN`) run exactly as typed; the rest are asked again in JSON. Name a format on purpose (`EXPLAIN (FORMAT TEXT)`, `FORMAT=TRADITIONAL`) or use SQLite's bytecode `EXPLAIN` and you get the raw rows, as asked.

Plans are outputs like any other, so a script can mix them freely - `SELECT …; EXPLAIN SELECT …;` gives you `Result 1 · Plan 1` as switchable tabs, each keeping its own state.

- **Heat map** over the tree - each node's bar is its own share of the run's time, cost or rows, so the expensive step is the one you see first; switch the metric to re-rank
- **Own vs. total** for time and cost, side by side - a node isn't flagged just because its children are slow. Loop counts are folded in, so a node inside a nested loop compares fairly to its siblings
- **Bad row estimates flagged** - when the measured count is 10x off the planner's guess, the node is marked with the factor: usually where a missing index or stale statistics hides
- **Full scans flagged** - a read of a whole table of 1,000 rows or more (Seq Scan, MySQL's ALL, SQL Server's table or clustered index scan) is marked, counting the rows it reads before its filter where the plan says, as an index on what it filters may let it skip most of them
- **Relations and indexes** called out per node, plus the filter or join condition behind it
- **Node details** - every field the engine reported (sort method, buffer hits, rows removed by filter, …), and the untouched engine output on a raw tab
- Per engine: PostgreSQL `EXPLAIN (ANALYZE, BUFFERS, FORMAT JSON)`, MySQL `EXPLAIN FORMAT=JSON` and `EXPLAIN ANALYZE`, MariaDB `ANALYZE FORMAT=JSON`, SQL Server's Showplan XML (`SET SHOWPLAN_XML` for an estimate, `SET STATISTICS XML` for actuals), SQLite and libSQL `EXPLAIN QUERY PLAN`, ClickHouse `EXPLAIN PLAN json = 1, indexes = 1` (plan shape and index use only - SQLite and ClickHouse report no cost or timings)
- **Analyzing a write never leaves data behind** - `EXPLAIN ANALYZE` executes the statement, so a write runs inside a transaction that is always rolled back (and says so). On a tab with an open transaction it runs there, exactly where a plain **Run** would have

## 🧮 Relational Algebra Graph

**Relational algebra** (`Ctrl/⌘+Shift+R`, or the menu on the toolbar's Explain button) draws the selected text, or the statement under the cursor, as a tree of relational algebra operators in the results, where a plan would show. On a builder tab's canvas it draws the whole query. Nothing runs - BarSQL reads the query itself, in your database's dialect, and the graph stays until the next run.

Tables sit along the bottom, and each operator above what it reads: ⋈ joins, × products, σ selections, γ groupings, π projections, δ distinct, τ sorts, `limit`, ρ renames for subqueries and CTEs, and ∪ ∩ − for set operations. A CTE is drawn where it's used.

- **Boxes say what they do** - projections, groupings and sorts list their items as pills, a selection puts each condition of its `AND` on its own row, and a join names its kind (`LEFT`, `CROSS APPLY`, …) in its header with its condition below. Tables show their estimated rows where the engine keeps them
- **Hover for the columns** - rest the pointer on a box and a card beside it lists the columns that come out of it, with their types
- **Click to find it in the query** - the text a box comes from is marked in the editor in the box's colour, and the caret moves there. Moving the caret or typing clears the mark; if the statement itself changed since the graph was drawn, the click says so
- **Get around** as in the ER diagram - drag to pan, zoom with the buttons, `⌘/Ctrl`+scroll or a pinch, and the fit button to see it all. Search finds operators and tables by name or by any text in their boxes, and Enter or Shift+Enter steps through the hits
- **Save as SVG** writes the graph as drawn
- Only a single query can be drawn - a `SELECT` with its `WITH` and set operations, or a `VALUES` list. Anything else, or text it can't read, says why

## 🧱 Query Builder

**Builder** on the toolbar (`Ctrl/⌘+Shift+B`, also in the right-click menu) opens the selection, or the statement under the cursor, in a **builder tab** of its own: its tables as cards, its joins as lines between their columns, and what it picks, filters, groups and sorts in a panel beside them. It's a copy - the query tab keeps its SQL, and neither changes the other after. With nothing there, or from another kind of tab, it opens an empty builder, and **Open in builder** in a table's right-click menu starts one with that table.

**Builder | SQL** on a builder tab's toolbar (or `Ctrl/⌘+Shift+B` there) swaps the canvas for the query's SQL, to read or edit, with **Copy** and **Open in editor**, which puts it in a new query tab to save. Edits redraw the canvas when you switch back; SQL it can't show greys it out and says why, with **Edit SQL** to fix it. On the canvas, **Run**, **Explain** and **Relational algebra** take the whole query, with the results below as in a query tab, and Undo (`Ctrl/⌘+Z`) steps back through your changes, edits to the SQL included.

- **Add tables** by dragging them from the schema tree onto the canvas, or from **Add table**. A table with a foreign key to one already there joins it on that key
- **Pick columns** by clicking them; with none picked it's `*`. Drag a column onto another table's column to join on them, and click a join's label to make it `LEFT`, `RIGHT` or `FULL`, or to remove it
- **Compact cards** - a table read from the SQL lists its keys and the columns the query uses; the row under them lists the rest, or fewer again. One you add lists every column
- **Right-click a column** to aggregate it (`COUNT`, `COUNT DISTINCT`, `SUM`, `AVG`, `MIN`, `MAX`), sort by it or filter on it. An aggregate groups by the other picked columns
- **The panel** lists the picked columns in order (drag to reorder) with their aggregates and names, then `DISTINCT`, the filters (a column, an operator and a value, or any SQL condition), the grouping and its group filters, the sort, and how many rows to return and skip. Values are SQL, so text goes in quotes
- **Each engine's own SQL** - names are quoted only where they need it, and the rows to return become `LIMIT` and `OFFSET`, or `TOP` and `OFFSET … FETCH` on SQL Server
- **Reads what you write** - a `SELECT` with its joins, `WHERE`, `GROUP BY`, `HAVING`, `ORDER BY` and limit comes apart onto the canvas, and expressions it doesn't take apart keep their SQL. A statement it can't show, like a `UNION`, a `WITH` or a subquery in `FROM`, says why and opens no tab. Comments inside the statement are dropped once the builder rewrites it
- Drag a card by its header to move it, or let **Arrange** lay them out; zoom and pan as in the ER diagram. Drag the panel's edge to widen it (a double-click puts it back), or hide it to give the canvas its room. A builder tab comes back with its cards where you left them, on the view it showed

## 📚 Query Library & History

- **Saved queries** - name, filter, sort, link tabs with dirty-state tracking
- Save, update, rename (`F2`) and delete from the sidebar or toolbar, or **Save as** (`Ctrl/⌘ + Shift + S`) a copy
- **Shared folders** - link a folder of `.sql` files, such as a Git repo's `sql/`, from the Saved panel's options menu (**Add shared folder…**), and its files list beside your own queries, one group per folder. Saving can go to the folder (one file per query, `/` in a name makes a subfolder), a query moves between your library and a folder from its menu, and renaming one renames its file. BarSQL only writes the files; commit and pull them with Git. When the window comes back, it reads what changed: a tab with no unsaved edits reloads its file, one with edits asks first, and one whose file was deleted or moved says so (saving writes it again). Which connections show a folder is kept on each machine, never in the folder
- **Per-connection query history** with success/error and duration, filterable to the failed runs
- Clear history per connection or delete individual entries
