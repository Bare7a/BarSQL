// `BarSQL --mcp`: an MCP server over stdio for the connections shared with AI assistants.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::fs::{self, OpenOptions};
use std::io::{self, BufRead, Write};
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use barsql_core::{ConnectionConfig, DriverType, ObjectKind, ObjectRef, QueryError, TableInfo};
use barsql_db::{ColumnMeta, ResultChunk};
use barsql_sql::{PlanNode, QueryPlan};
use futures_util::FutureExt as _;
use serde_json::{Value, json};
use tokio::sync::{oneshot, watch};

use crate::{BarApp, ChangeOutcome, RunEvent, lock};

// Newest first; other versions get the newest.
const PROTOCOLS: [&str; 4] = ["2025-11-25", "2025-06-18", "2025-03-26", "2024-11-05"];
const TOOLS: [&str; 8] = [
    "list_connections",
    "list_databases",
    "list_tables",
    "describe_table",
    "show_ddl",
    "run_query",
    "explain_query",
    "run_change",
];
const MAX_ROWS: usize = 200;
const MAX_CELL_CHARS: usize = 2_000;
// Rough cap on row bytes per answer, so wide rows can't flood the assistant's context.
const MAX_RESULT_BYTES: usize = 100_000;
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
// How long a stopped change gets to roll back before it's left running.
const STOP_GRACE: Duration = Duration::from_secs(5);
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const MAX_CONFIRM_CHARS: usize = 4_000;
const LOG_LIMIT: u64 = 1 << 20;

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;

const INSTRUCTIONS: &str = "Access to the databases the user shared from BarSQL. Start with list_connections, then \
    list_tables and describe_table before writing SQL in the connection's dialect. run_query only reads, and returns \
    at most 200 rows, so filter, aggregate or LIMIT in SQL. Only connections with canChange take run_change: preview \
    anything risky first.";
const NOTHING_SHARED: &str = "No connections are shared with AI assistants yet. In BarSQL, edit a connection and \
    tick \"Allow AI assistants (MCP)\".";
const CANCELLED: &str = "The call was cancelled before it ran.";

pub fn serve(data_dir: &Path, runtime: tokio::runtime::Handle) -> io::Result<()> {
    let bar = BarApp::open_for_mcp(data_dir, runtime)?;
    let (replies, outbox) = mpsc::channel::<Value>();
    // One writer, so replies from concurrent calls never interleave.
    std::thread::spawn(move || {
        let mut out = io::stdout().lock();
        for reply in outbox {
            if out.write_all(format!("{reply}\n").as_bytes()).and_then(|()| out.flush()).is_err() {
                return;
            }
        }
    });
    let server = Arc::new(Server::new(bar.clone(), data_dir.join("mcp.log"), replies));
    for line in io::stdin().lock().split(b'\n') {
        server.receive(&String::from_utf8_lossy(&line?));
    }
    // A stuck connection mustn't keep this process alive after the client quits.
    bar.runtime().block_on(async {
        let _ = tokio::time::timeout(STOP_GRACE, bar.shutdown()).await;
    });
    Ok(())
}

// An AppImage's mount goes away, so name its file. dunce drops the \\?\ prefix AI apps can't start on Windows.
pub fn setup_json() -> String {
    let install = crate::update::install();
    let command = match install.kind {
        crate::update::Kind::AppImage => install.target.clone(),
        _ => std::env::current_exe().map(|exe| dunce::canonicalize(&exe).unwrap_or(exe)).unwrap_or_default(),
    };
    let data = barsql_core::paths::data_dir();
    let setup = setup_for(&command, dunce::simplified(&data), |path| dunce::canonicalize(path).ok());
    serde_json::to_string_pretty(&setup).unwrap_or_default()
}

// Scoop runs each version from its own folder behind a `current` junction, and its cleanup deletes old folders.
fn setup_for(command: &Path, data: &Path, resolve: impl Fn(&Path) -> Option<PathBuf>) -> Value {
    let dir = command.parent().unwrap_or(command);
    let current =
        dir.parent().map(|app| app.join("current")).filter(|current| resolve(current).as_deref() == Some(dir));
    let stable = |path: &Path| match (&current, path.strip_prefix(dir)) {
        (Some(current), Ok(rest)) => current.join(rest),
        _ => path.to_path_buf(),
    };
    let server = json!({
        "command": stable(command),
        "args": ["--mcp"],
        "env": { "BARSQL_DATA_DIR": stable(data) },
    });
    json!({ "mcpServers": { "BarSQL": server } })
}

pub(crate) struct Server {
    bar: BarApp,
    log: PathBuf,
    replies: mpsc::Sender<Value>,
    next_tab: AtomicU64,
    running: Mutex<HashMap<String, Call>>,
    elicitation: AtomicBool,
    next_question: AtomicU64,
    questions: Mutex<HashMap<String, oneshot::Sender<Value>>>,
}

struct Call {
    tab: String,
    cancelled: watch::Sender<bool>,
}

impl Server {
    pub(crate) fn new(bar: BarApp, log: PathBuf, replies: mpsc::Sender<Value>) -> Self {
        Self {
            bar,
            log,
            replies,
            next_tab: AtomicU64::new(1),
            running: Mutex::default(),
            elicitation: AtomicBool::new(false),
            next_question: AtomicU64::new(1),
            questions: Mutex::default(),
        }
    }

    pub(crate) fn receive(self: &Arc<Self>, line: &str) {
        if line.trim().is_empty() {
            return;
        }
        let msg: Value = match serde_json::from_str(line) {
            Ok(msg) => msg,
            Err(err) => return self.error(Value::Null, PARSE_ERROR, &err.to_string()),
        };
        // 2025-03-26 allows batches; each message is answered on its own.
        match msg {
            Value::Array(batch) if batch.is_empty() => self.error(Value::Null, INVALID_REQUEST, "empty batch"),
            Value::Array(batch) => batch.into_iter().for_each(|msg| self.handle(msg)),
            msg => self.handle(msg),
        }
    }

    fn handle(self: &Arc<Self>, msg: Value) {
        let Some(method) = msg.get("method") else {
            // An answer to one of this server's questions.
            if msg.get("result").is_some() || msg.get("error").is_some() {
                let waiting = msg["id"].as_str().and_then(|id| lock(&self.questions).remove(id));
                if let Some(waiting) = waiting {
                    let _ = waiting.send(msg);
                }
                return;
            }
            return self.error(msg.get("id").cloned().unwrap_or_default(), INVALID_REQUEST, "not a JSON-RPC message");
        };
        let Some(method) = method.as_str() else {
            return self.error(
                msg.get("id").cloned().unwrap_or_default(),
                INVALID_REQUEST,
                "`method` must be a string",
            );
        };
        let Some(id) = msg.get("id").cloned() else {
            if method == "notifications/cancelled" {
                self.cancel(&msg["params"]["requestId"]);
            }
            return;
        };
        let params = &msg["params"];
        match method {
            "initialize" => {
                self.elicitation.store(params["capabilities"]["elicitation"].is_object(), Ordering::Relaxed);
                self.reply(id, initialize(params));
            }
            "ping" => self.reply(id, json!({})),
            "tools/list" => self.reply(id, json!({ "tools": tools() })),
            "tools/call" if TOOLS.contains(&params["name"].as_str().unwrap_or_default()) => {
                // Own tab, so calls don't cancel each other. Registered now, so an immediate cancel finds it.
                let tab = format!("mcp-{}", self.next_tab.fetch_add(1, Ordering::Relaxed));
                let (cancelled, watching) = watch::channel(false);
                lock(&self.running).insert(id.to_string(), Call { tab: tab.clone(), cancelled });
                let (server, params) = (self.clone(), params.clone());
                self.bar.runtime().spawn(async move { server.call(id, params, tab, watching).await });
            }
            "tools/call" => self.error(id, INVALID_PARAMS, &format!("unknown tool: {}", params["name"])),
            _ => self.error(id, METHOD_NOT_FOUND, &format!("method not found: {method}")),
        }
    }

    async fn call(self: Arc<Self>, id: Value, params: Value, tab: String, mut cancelled: watch::Receiver<bool>) {
        let tool = params["name"].as_str().unwrap_or_default();
        let args = &params["arguments"];
        let started = Instant::now();
        let result = if *cancelled.borrow() {
            Err(CANCELLED.into())
        } else {
            let run = AssertUnwindSafe(self.run(tool, args, &tab, cancelled.clone()))
                .catch_unwind()
                .map(|result| result.unwrap_or_else(|panic| Err(failed(QueryError::from_panic(panic)))));
            // Anything but a change, which rolls back by itself, stops at once, even before its query starts.
            // Err is a newer call taking the id, not a cancel.
            tokio::select! {
                result = run => result,
                Ok(_) = cancelled.wait_for(|stop| *stop), if tool != "run_change" => {
                    Err(failed(QueryError::cancelled()))
                }
            }
        };
        // Gives the connection back at once: SQLite has only one.
        self.bar.cleanup_tab(&tab).await;
        self.log(tool, args, started.elapsed(), &result);
        // Unless a newer call took the id.
        if let Entry::Occupied(call) = lock(&self.running).entry(id.to_string())
            && call.get().tab == tab
        {
            call.remove();
        }
        // A cancelled call gets no answer.
        if *cancelled.borrow() {
            return;
        }
        let (text, failed) = match result {
            Ok(text) => (text, false),
            Err(text) => (text, true),
        };
        self.reply(id, json!({ "content": [{ "type": "text", "text": text }], "isError": failed }));
    }

    async fn run(
        &self,
        tool: &str,
        args: &Value,
        tab: &str,
        cancelled: watch::Receiver<bool>,
    ) -> Result<String, String> {
        self.bar.reload_connections().map_err(failed)?;
        let shared = self.bar.list_connections();
        if tool == "list_connections" {
            return Ok(list_connections(&shared));
        }
        let cfg = connection(&shared, args)?;
        if tool == "list_databases" {
            return self.list_databases(cfg).await;
        }
        let cfg = &in_database(cfg, args)?;
        match tool {
            "list_tables" => self.list_tables(cfg, args).await,
            "describe_table" => self.describe_table(cfg, args).await,
            "show_ddl" => self.show_ddl(cfg, args).await,
            "run_query" => self.run_query(cfg, args, tab).await,
            "explain_query" => self.explain_query(cfg, args, tab).await,
            "run_change" => self.run_change(cfg, args, tab, cancelled).await,
            _ => Err(format!("unknown tool: {tool}")),
        }
    }

    async fn list_databases(&self, cfg: &ConnectionConfig) -> Result<String, String> {
        if !cfg.shows_all_databases() {
            return Err(only_its_own(cfg));
        }
        let own = cfg.default_database();
        let listed = self.bar.database_list(&cfg.id).await.map_err(failed)?;
        let databases: Vec<Value> = listed
            .iter()
            .map(|db| json!({ "name": db.name, "default": db.name == own, "canConnect": db.can_connect, "system": db.system }))
            .collect();
        Ok(json!({ "databases": databases }).to_string())
    }

    async fn list_tables(&self, cfg: &ConnectionConfig, args: &Value) -> Result<String, String> {
        let schema = optional(args, "schema");
        let mut budget = MAX_RESULT_BYTES;
        if !schema.is_empty() {
            let tables = self.bar.list_tables(&cfg.id, schema).await.map_err(failed)?;
            return Ok(listed(json!({}), tables.iter(), &mut budget).to_string());
        }
        let bundle = self.bar.load_schema_data(&cfg.id).await.map_err(failed)?;
        let schemas: Vec<&str> = bundle.schemas.iter().map(|schema| schema.name.as_str()).collect();
        let (schemas, _) = fit(schemas, &mut budget);
        let tables = bundle.loaded_tables.iter().flat_map(|loaded| &loaded.tables);
        Ok(listed(json!({ "schemas": schemas }), tables, &mut budget).to_string())
    }

    // Views have no structure on some engines, and their columns still help.
    async fn describe_table(&self, cfg: &ConnectionConfig, args: &Value) -> Result<String, String> {
        let (schema, table) = (schema_of(args, cfg), required(args, "table")?);
        if let Ok(mut structure) = self.bar.table_structure(&cfg.id, &schema, table).await
            && !structure.columns.is_empty()
        {
            structure.create_sql.clear();
            return Ok(json!(structure).to_string());
        }
        let columns = self.bar.list_columns(&cfg.id, &schema, table).await.map_err(failed)?;
        if columns.is_empty() {
            return Err(format!("no table or view named {table} in schema {schema}"));
        }
        Ok(json!({ "schema": schema, "name": table, "columns": columns }).to_string())
    }

    async fn show_ddl(&self, cfg: &ConnectionConfig, args: &Value) -> Result<String, String> {
        let kind = optional(args, "kind");
        let object = ObjectRef {
            schema: schema_of(args, cfg),
            name: required(args, "name")?.into(),
            kind: if kind.is_empty() { ObjectKind::Table } else { ObjectKind::parse(kind) },
            table: optional(args, "table").into(),
            ..Default::default()
        };
        self.bar.object_ddl(&cfg.id, &object).await.map_err(failed)
    }

    // Returning early drops the run; cleaning up its tab cancels the rest.
    async fn run_query(&self, cfg: &ConnectionConfig, args: &Value, tab: &str) -> Result<String, String> {
        let sql = required(args, "sql")?;
        let run = self.bar.execute_query_stream(&cfg.id, tab, sql).await.map_err(failed)?;
        let mut rows = Rows::default();
        let read = async {
            while let Ok(event) = run.events.recv().await {
                match event {
                    RunEvent::Meta { columns, .. } => rows = Rows::new(&columns),
                    RunEvent::Rows { chunk, .. } => {
                        if !rows.add(&chunk) {
                            break;
                        }
                    }
                    RunEvent::Result(result) => {
                        if let Some(error) = result.error {
                            return Err(failed(error));
                        }
                        // An EXPLAIN comes as a plan, without rows.
                        if let Some(plan) = &result.plan {
                            rows = Rows { plan: Some(plan_json(plan)), seen: true, ..Default::default() };
                        }
                    }
                    RunEvent::Done { error: Some(error), .. } => return Err(failed(error)),
                    _ => {}
                }
            }
            Ok(())
        };
        tokio::time::timeout(QUERY_TIMEOUT, read).await.map_err(|_| stopped())??;
        if cfg.driver == DriverType::Sqlite {
            rows.hide_path(cfg);
        }
        Ok(rows.to_text())
    }

    async fn explain_query(&self, cfg: &ConnectionConfig, args: &Value, tab: &str) -> Result<String, String> {
        let (sql, analyze) = (required(args, "sql")?, args["analyze"].as_bool().unwrap_or(false));
        let explain = self.bar.explain_query(&cfg.id, tab, sql, analyze);
        let stop = || {
            self.bar.cancel_query(tab);
        };
        let plan = stop_after(QUERY_TIMEOUT, explain, stop).await.ok_or_else(stopped)?;
        Ok(plan_json(&plan.map_err(failed)?).to_string())
    }

    async fn run_change(
        &self,
        cfg: &ConnectionConfig,
        args: &Value,
        tab: &str,
        mut cancelled: watch::Receiver<bool>,
    ) -> Result<String, String> {
        let sql = required(args, "sql")?;
        let (preview, all_rows) = (args["preview"] == true, args["allRows"] == true);
        self.bar.check_change(&cfg.id, sql, preview).map_err(failed)?;
        let unbounded = barsql_sql::unbounded_writes(&cfg.driver, sql);
        if !unbounded.is_empty() && !all_rows {
            let verbs = unbounded.join(" and ");
            return Err(format!(
                "{verbs} without a WHERE changes every row. Add a WHERE, or set allRows if that's meant."
            ));
        }
        if cfg.confirm_changes {
            self.confirm(cfg, sql, preview, &mut cancelled).await?;
        }
        // The client may have cancelled while the user decided.
        if *cancelled.borrow() {
            return Err(CANCELLED.into());
        }
        // Owned, so a change that won't stop can be left running instead of dropped halfway.
        let bar = self.bar.clone();
        let (id, job, sql, confirmed) = (cfg.id.clone(), tab.to_string(), sql.to_string(), cfg.confirm_changes);
        let mut apply = Box::pin(async move { bar.apply_change(&id, &job, &sql, preview, confirmed).await });
        // Biased: the change's first poll registers its job, so a cancel always finds it.
        let stop = tokio::select! {
            biased;
            outcome = &mut apply => return changed(outcome),
            () = cancellation(&mut cancelled) => "cancelled".to_string(),
            () = tokio::time::sleep(QUERY_TIMEOUT) => stopped(),
        };
        // A cancelled change rolls back before it returns.
        self.bar.cancel_query(tab);
        match tokio::time::timeout(STOP_GRACE, &mut apply).await {
            Ok(outcome) => changed(outcome).map_err(|error| format!("{stop}: {error}")),
            Err(_) => {
                self.bar.runtime().spawn(apply);
                Err(format!(
                    "{stop}, but the database hasn't stopped the change yet. Check what it changed before retrying."
                ))
            }
        }
    }

    // No window here, so the AI app asks the user.
    async fn confirm(
        &self,
        cfg: &ConnectionConfig,
        sql: &str,
        preview: bool,
        cancelled: &mut watch::Receiver<bool>,
    ) -> Result<(), String> {
        if !self.elicitation.load(Ordering::Relaxed) {
            return Err(format!(
                "{} asks before every change, and this AI app can't ask the user. Turn off \"Ask before running \
                 changes\" for it in BarSQL, or use an AI app that supports MCP elicitation.",
                cfg.name
            ));
        }
        // The user approves only what they're shown.
        let chars = sql.chars().count();
        if chars > MAX_CONFIRM_CHARS {
            return Err(format!(
                "This change is {chars} characters long, too long to show the user for approval (the limit is \
                 {MAX_CONFIRM_CHARS}). Split it into smaller changes."
            ));
        }
        let id = format!("barsql-{}", self.next_question.fetch_add(1, Ordering::Relaxed));
        let (answer, answered) = oneshot::channel();
        lock(&self.questions).insert(id.clone(), answer);
        let message = if preview {
            format!("Try this change on {} and roll it back?\n\n{sql}", cfg.label())
        } else {
            format!("Run this change on {}?\n\n{sql}", cfg.label())
        };
        let approve = json!({ "type": "boolean", "title": "Approve", "default": false });
        let schema = json!({ "type": "object", "properties": { "approve": approve }, "required": ["approve"] });
        let params = json!({ "message": message, "requestedSchema": schema });
        let _ =
            self.replies.send(json!({ "jsonrpc": "2.0", "id": id, "method": "elicitation/create", "params": params }));
        let reply = tokio::select! {
            reply = tokio::time::timeout(CONFIRM_TIMEOUT, answered) => Ok(reply.ok().and_then(Result::ok)),
            () = cancellation(cancelled) => Err(CANCELLED.to_string()),
        };
        // Unanswered: let the AI app take the question down.
        if lock(&self.questions).remove(&id).is_some() {
            let params = json!({ "requestId": id });
            let _ =
                self.replies.send(json!({ "jsonrpc": "2.0", "method": "notifications/cancelled", "params": params }));
        }
        let reply = reply?.unwrap_or_default();
        if let Some(error) = reply["error"]["message"].as_str() {
            return Err(format!("The AI app couldn't ask the user: {error}"));
        }
        let result = &reply["result"];
        if result["action"] == "accept" && result["content"]["approve"] == true {
            Ok(())
        } else {
            Err("The user didn't approve the change.".into())
        }
    }

    fn cancel(&self, request: &Value) {
        if let Some(call) = lock(&self.running).get(&request.to_string()) {
            call.cancelled.send_replace(true);
            self.bar.cancel_query(&call.tab);
        }
    }

    // One line per call in a single write, so concurrent calls and servers don't interleave.
    fn log(&self, tool: &str, args: &Value, took: Duration, result: &Result<String, String>) {
        let mut entry = json!({
            "at": barsql_core::clock::now_rfc3339(),
            "tool": tool,
            "arguments": args,
            "ms": took.as_millis() as u64,
        });
        match result {
            Err(error) => entry["error"] = json!(error),
            // Only a change's outcome: query results would be large.
            Ok(outcome) if tool == "run_change" => {
                entry["result"] = serde_json::from_str(outcome).unwrap_or_else(|_| json!(outcome));
            }
            Ok(_) => {}
        }
        if fs::metadata(&self.log).is_ok_and(|meta| meta.len() > LOG_LIMIT) {
            let _ = fs::rename(&self.log, self.log.with_extension("log.1"));
        }
        let mut options = OpenOptions::new();
        options.create(true).append(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        if let Ok(mut file) = options.open(&self.log) {
            let _ = file.write_all(format!("{entry}\n").as_bytes());
        }
    }

    fn reply(&self, id: Value, result: Value) {
        let _ = self.replies.send(json!({ "jsonrpc": "2.0", "id": id, "result": result }));
    }

    fn error(&self, id: Value, code: i64, message: &str) {
        let error = json!({ "code": code, "message": message });
        let _ = self.replies.send(json!({ "jsonrpc": "2.0", "id": id, "error": error }));
    }
}

// The last result set of a run, cut to the answer's limits.
#[derive(Default)]
struct Rows {
    columns: Vec<String>,
    types: Vec<String>,
    rows: Vec<Vec<barsql_core::Value>>,
    bytes: usize,
    truncated: bool,
    seen: bool,
    plan: Option<Value>,
}

impl Rows {
    fn new(columns: &[ColumnMeta]) -> Self {
        Self {
            columns: columns.iter().map(|column| column.name.clone()).collect(),
            types: columns.iter().map(|column| column.type_name.clone()).collect(),
            seen: true,
            ..Default::default()
        }
    }

    // False once a limit is reached.
    fn add(&mut self, chunk: &ResultChunk) -> bool {
        for row in 0..chunk.rows() {
            if self.rows.len() == MAX_ROWS || self.bytes > MAX_RESULT_BYTES {
                self.truncated = true;
                return false;
            }
            let values: Vec<_> = (0..chunk.columns()).map(|col| clip(chunk.cell(row, col).to_value())).collect();
            self.bytes += values.iter().map(|value| value.as_text().map_or(8, str::len)).sum::<usize>();
            self.rows.push(values);
        }
        true
    }

    // PRAGMA database_list names the file; list_connections shows only its name.
    fn hide_path(&mut self, cfg: &ConnectionConfig) {
        let given = barsql_db::sqlite::SqliteConnectOptions::from_config(cfg).path.to_string_lossy().into_owned();
        let file = given.get(..5).filter(|scheme| scheme.eq_ignore_ascii_case("file:")).map_or(&*given, |_| {
            let path = &given[5..];
            path.strip_prefix("//").filter(|rest| rest.starts_with('/')).unwrap_or(path)
        });
        let name = database_name(cfg);
        // SQLite names the file with its links resolved, such as macOS's /private/var for /var.
        let resolved = dunce::canonicalize(file).unwrap_or_default();
        let mut paths: Vec<String> = [resolved, std::path::absolute(file).unwrap_or_default(), PathBuf::from(file)]
            .iter()
            .map(|path| path.to_string_lossy().into_owned())
            .filter(|path| !path.is_empty() && *path != name)
            .collect();
        paths.sort_by_key(|path| std::cmp::Reverse(path.len()));
        for value in self.rows.iter_mut().flatten() {
            if let barsql_core::Value::Text(text) = value {
                for path in &paths {
                    if text.contains(path.as_str()) {
                        *text = text.replace(path.as_str(), &name);
                    }
                }
            }
        }
    }

    fn to_text(&self) -> String {
        if !self.seen {
            return "The statement returned no rows.".into();
        }
        if let Some(plan) = &self.plan {
            return plan.to_string();
        }
        let mut answer = json!({ "columns": self.columns, "types": self.types, "rows": self.rows });
        if self.truncated {
            answer["note"] = json!(format!(
                "Only the first {} rows are shown. Filter, aggregate or LIMIT in SQL to see the rest.",
                self.rows.len()
            ));
        }
        answer.to_string()
    }
}

fn plan_json(plan: &QueryPlan) -> Value {
    let (mut nodes, mut budget, mut shown) = (json!(plan.nodes), MAX_RESULT_BYTES, 0);
    if let Value::Array(nodes) = &mut nodes {
        prune(nodes, &mut budget, &mut shown);
    }
    let mut answer = json!({
        "explainSql": plan.explain_sql,
        "analyzed": plan.analyzed,
        "totalCost": plan.total_cost,
        "planningMs": plan.planning_ms,
        "executionMs": plan.execution_ms,
        "nodes": nodes,
    });
    let total = node_count(&plan.nodes);
    if shown < total {
        answer["note"] = json!(format!("Only the first {shown} of {total} plan nodes are shown."));
    }
    answer
}

fn node_count(nodes: &[PlanNode]) -> usize {
    nodes.iter().map(|node| 1 + node_count(&node.children)).sum()
}

// Keeps plan nodes in pre-order while they fit, so a cut plan keeps its top.
fn prune(nodes: &mut Vec<Value>, budget: &mut usize, shown: &mut usize) {
    let mut kept = 0;
    for node in nodes.iter_mut() {
        let children = node.as_object_mut().and_then(|node| node.remove("children"));
        let size = node.to_string().len() + 1;
        if size > *budget {
            *budget = 0;
            break;
        }
        (*budget, *shown, kept) = (*budget - size, *shown + 1, kept + 1);
        if let Some(Value::Array(mut children)) = children {
            prune(&mut children, budget, shown);
            if !children.is_empty() {
                node["children"] = Value::Array(children);
            }
        }
    }
    nodes.truncate(kept);
}

// Items in order while they fit the budget, and how many there were.
fn fit<T: serde::Serialize>(items: impl IntoIterator<Item = T>, budget: &mut usize) -> (Vec<Value>, usize) {
    let (mut kept, mut total) = (Vec::new(), 0);
    for item in items {
        total += 1;
        if kept.len() + 1 < total {
            continue;
        }
        let value = json!(item);
        let size = value.to_string().len() + 1;
        if size > *budget {
            *budget = 0;
            continue;
        }
        *budget -= size;
        kept.push(value);
    }
    (kept, total)
}

fn listed<'a>(mut answer: Value, tables: impl IntoIterator<Item = &'a TableInfo>, budget: &mut usize) -> Value {
    let (tables, total) = fit(tables, budget);
    let shown = tables.len();
    answer["tables"] = Value::from(tables);
    if shown < total {
        answer["note"] = json!(format!(
            "Only {shown} of {total} tables are listed. Pass a schema, or query the catalog with run_query, to see \
             the rest."
        ));
    }
    answer
}

// None past `limit`. Stopped while still polled, since dropping it would drop its server-side cancel.
async fn stop_after<F: Future>(limit: Duration, work: F, stop: impl FnOnce()) -> Option<F::Output> {
    let mut work = std::pin::pin!(work);
    if let Ok(done) = tokio::time::timeout(limit, &mut work).await {
        return Some(done);
    }
    stop();
    let _ = tokio::time::timeout(STOP_GRACE, work).await;
    None
}

fn clip(value: barsql_core::Value) -> barsql_core::Value {
    match value {
        barsql_core::Value::Text(text) => barsql_core::Value::Text(shorten(text, MAX_CELL_CHARS)),
        other => other,
    }
}

fn shorten(mut text: String, max_chars: usize) -> String {
    if let Some((end, _)) = text.char_indices().nth(max_chars) {
        text.truncate(end);
        text.push('…');
    }
    text
}

fn initialize(params: &Value) -> Value {
    let asked = params["protocolVersion"].as_str().unwrap_or_default();
    json!({
        "protocolVersion": PROTOCOLS.into_iter().find(|version| *version == asked).unwrap_or(PROTOCOLS[0]),
        "capabilities": { "tools": {} },
        "serverInfo": { "name": "BarSQL", "version": crate::VERSION },
        "instructions": INSTRUCTIONS,
    })
}

fn tools() -> Value {
    let connection = json!({ "type": "string", "description": "A connection id from list_connections." });
    let database = json!({
        "type": "string",
        "description": "A database from list_databases, on a connection whose allDatabases is true. Defaults to the \
                        connection's own."
    });
    let schema =
        json!({ "type": "string", "description": "Schema name. Defaults to the connection's default schema." });
    let sql = json!({ "type": "string", "description": "One read-only statement in the connection's SQL dialect." });
    let kinds = ["table", "view", "materialized view", "function", "procedure", "trigger", "index"];
    Value::from(vec![
        tool(
            "list_connections",
            "List connections",
            Access::Reads,
            "List the database connections the user shared with AI assistants. Every other tool takes a connection id \
             from this list.",
            json!({}),
            &[],
        ),
        tool(
            "list_databases",
            "List databases",
            Access::Reads,
            "List the databases on the server of a connection whose allDatabases is true. Other tools reach one of \
             them through their database argument.",
            json!({ "connection": connection }),
            &["connection"],
        ),
        tool(
            "list_tables",
            "List tables",
            Access::Reads,
            "List tables and views. Without a schema, it also lists the names of all schemas.",
            json!({ "connection": connection, "database": database, "schema": schema }),
            &["connection"],
        ),
        tool(
            "describe_table",
            "Describe table",
            Access::Reads,
            "Describe a table or view: its columns with types, nullability and defaults, and for a table its primary \
             key, indexes, foreign keys and checks.",
            json!({ "connection": connection, "database": database, "schema": schema, "table": { "type": "string" } }),
            &["connection", "table"],
        ),
        tool(
            "show_ddl",
            "Show DDL",
            Access::Reads,
            "Show the CREATE statement of a table, view, function, procedure, trigger or index.",
            json!({
                "connection": connection,
                "database": database,
                "schema": schema,
                "name": { "type": "string" },
                "kind": { "type": "string", "enum": kinds, "description": "Defaults to table." },
                "table": { "type": "string", "description": "The table a trigger or index belongs to." },
            }),
            &["connection", "name"],
        ),
        tool(
            "run_query",
            "Run query",
            Access::Reads,
            "Run read-only SQL and return the rows of its last result, at most 200. Statements that change data or \
             schema are refused.",
            json!({ "connection": connection, "database": database, "sql": sql }),
            &["connection", "sql"],
        ),
        tool(
            "explain_query",
            "Explain query",
            Access::Reads,
            "Show how the database would run a read-only statement. With analyze, the statement runs and the plan \
             includes actual rows and timings.",
            json!({ "connection": connection, "database": database, "sql": sql, "analyze": { "type": "boolean" } }),
            &["connection", "sql"],
        ),
        // Always listed, as some clients never fetch the list again.
        tool(
            "run_change",
            "Run change",
            Access::Writes,
            "Change data or schema (INSERT, UPDATE, DELETE, CREATE, ALTER...) on a connection whose canChange is true. \
             It runs in one transaction where the database has them, and reports the rows affected. Set preview to run \
             it and roll it back. An UPDATE or DELETE without a WHERE needs allRows.",
            json!({
                "connection": connection,
                "database": database,
                "sql": { "type": "string", "description": "The change in the connection's SQL dialect, with no \
                         BEGIN, COMMIT or ROLLBACK." },
                "preview": { "type": "boolean", "description": "Run it, report what it would change, and roll back." },
                "allRows": { "type": "boolean", "description": "Confirms an UPDATE or DELETE that has no WHERE." },
            }),
            &["connection", "sql"],
        ),
    ])
}

// Permission hints for the AI app. Every tool stays in the user's databases, so none is open-world.
#[derive(Clone, Copy)]
enum Access {
    Reads,
    Writes,
}

// Newer clients show the tool's title, older ones its annotations'.
fn tool(name: &str, title: &str, access: Access, description: &str, properties: Value, required: &[&str]) -> Value {
    let mut annotations = match access {
        Access::Reads => json!({ "readOnlyHint": true, "openWorldHint": false }),
        Access::Writes => {
            json!({ "readOnlyHint": false, "destructiveHint": true, "idempotentHint": false, "openWorldHint": false })
        }
    };
    annotations["title"] = json!(title);
    json!({
        "name": name,
        "title": title,
        "description": description,
        "inputSchema": { "type": "object", "properties": properties, "required": required },
        "annotations": annotations,
    })
}

fn list_connections(shared: &[ConnectionConfig]) -> String {
    let listed: Vec<Value> = (shared.iter())
        .map(|cfg| {
            json!({
                "id": cfg.id,
                "name": cfg.name,
                "engine": cfg.driver.as_str(),
                "database": database_name(cfg),
                "defaultSchema": cfg.default_browse_schema(),
                "allDatabases": cfg.shows_all_databases(),
                "canChange": cfg.mcp_changes,
            })
        })
        .collect();
    if listed.is_empty() { NOTHING_SHARED.into() } else { Value::from(listed).to_string() }
}

fn connection<'a>(shared: &'a [ConnectionConfig], args: &Value) -> Result<&'a ConnectionConfig, String> {
    let id = required(args, "connection")?;
    (shared.iter().find(|cfg| cfg.id == id))
        .ok_or_else(|| format!("no shared connection has the id {id}; list_connections lists them"))
}

// Another database only where the user lists them all. Within it, the login's own rights decide what's reachable.
fn in_database(cfg: &ConnectionConfig, args: &Value) -> Result<ConnectionConfig, String> {
    match optional(args, "database") {
        "" => Ok(cfg.clone()),
        database if cfg.shows_all_databases() => Ok(cfg.in_database(database)),
        _ => Err(only_its_own(cfg)),
    }
}

fn only_its_own(cfg: &ConnectionConfig) -> String {
    format!("{} shares only its own database. The user can turn on Show all databases for it in BarSQL.", cfg.name)
}

// Resolves on cancel; never once the call is unregistered.
async fn cancellation(cancelled: &mut watch::Receiver<bool>) {
    if cancelled.wait_for(|cancelled| *cancelled).await.is_err() {
        std::future::pending::<()>().await;
    }
}

// A SQLite file's name, never its path.
fn database_name(cfg: &ConnectionConfig) -> String {
    if cfg.driver != DriverType::Sqlite {
        return cfg.database.clone();
    }
    Path::new(&cfg.file_path).file_name().map(|name| name.to_string_lossy().into_owned()).unwrap_or_default()
}

fn required<'a>(args: &'a Value, key: &str) -> Result<&'a str, String> {
    Some(optional(args, key)).filter(|value| !value.is_empty()).ok_or_else(|| format!("`{key}` is required"))
}

fn optional<'a>(args: &'a Value, key: &str) -> &'a str {
    args[key].as_str().map(str::trim).unwrap_or_default()
}

fn schema_of(args: &Value, cfg: &ConnectionConfig) -> String {
    match optional(args, "schema") {
        "" => cfg.default_browse_schema(),
        schema => schema.into(),
    }
}

fn changed(outcome: Result<ChangeOutcome, QueryError>) -> Result<String, String> {
    outcome.map(|outcome| json!(outcome).to_string()).map_err(failed)
}

fn failed(error: QueryError) -> String {
    error.message
}

fn stopped() -> String {
    format!("stopped after {} seconds", QUERY_TIMEOUT.as_secs())
}

#[cfg(test)]
mod tests;
