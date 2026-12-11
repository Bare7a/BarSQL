use barsql_core::{ConnectionConfig, DriverType, Value};

use super::session::{cut_short, inline_nulls, touches_rows};
use super::{MsOptions, MsTls, line_position};

fn config(host: &str, ssl_mode: &str) -> ConnectionConfig {
    ConnectionConfig {
        driver: DriverType::SqlServer,
        host: host.into(),
        username: "sa".into(),
        ssl_mode: ssl_mode.into(),
        ..Default::default()
    }
}

#[test]
fn options_take_a_named_instance_from_either_place() {
    let named = MsOptions::from_config(&config(r"db.example.com\SQLEXPRESS", "")).unwrap();
    assert_eq!((named.host.as_str(), named.instance.as_deref()), ("db.example.com", Some("SQLEXPRESS")));
    assert_eq!((named.port, named.tls, named.schema.as_str()), (1433, MsTls::Require, "dbo"));
    let field = MsOptions::from_config(&ConnectionConfig { instance: "DEV".into(), ..config("db", "strict") }).unwrap();
    assert_eq!((field.instance.as_deref(), field.tls), (Some("DEV"), MsTls::Strict));
    assert!(MsOptions::from_config(&config("db", "maybe")).is_err());

    let mut tunneled = config(r"db\SQLEXPRESS", "disable");
    tunneled.ssh.enabled = true;
    tunneled.ssh.host = "bastion".into();
    tunneled.ssh.username = "me".into();
    tunneled.ssh.password = "pw".into();
    tunneled.ssh.auth = "password".into();
    let error = MsOptions::from_config(&tunneled).unwrap_err();
    assert!(error.message.contains("named instance"), "{error:?}");
}

#[test]
fn an_errors_line_becomes_where_that_line_starts() {
    let sql = "SELECT 1;\n  SELECT nope;\nSELECT 3";
    assert_eq!(line_position(sql, 1), 1);
    assert_eq!(line_position(sql, 2), 13, "after the newline and the indent");
    assert_eq!(line_position(sql, 3), 26);
    assert_eq!(line_position(sql, 9), 0);
    assert_eq!(line_position(sql, 0), 0);
    assert_eq!(line_position("é;\nx", 2), 4, "counted in characters");
}

#[test]
fn null_parameters_are_written_in_and_the_rest_renumbered() {
    let sql = "UPDATE [t] SET [a] = @P1, [b] = @P2, [c] = '@P3' WHERE [id] = @P3 -- @P2";
    let params = [Value::Text("x".into()), Value::Null, Value::Int(7)];
    let (sql, kept) = inline_nulls(sql, &params);
    assert_eq!(sql, "UPDATE [t] SET [a] = @P1, [b] = NULL, [c] = '@P3' WHERE [id] = @P2 -- @P2");
    assert_eq!(kept, [Value::Text("x".into()), Value::Int(7)]);
    let untouched = inline_nulls("SELECT @P1", &[Value::Int(1)]);
    assert_eq!(untouched, ("SELECT @P1".to_string(), vec![Value::Int(1)]));
}

#[test]
fn only_a_run_cut_short_by_its_cancel_is_rewound() {
    use barsql_core::QueryError;
    assert!(!cut_short(true, &Ok(2)));
    assert!(cut_short(true, &Err(QueryError::cancelled())));
    assert!(!cut_short(false, &Err(QueryError::message("Invalid object name 't'."))));
}

#[test]
fn only_batches_that_can_change_rows_list_counts() {
    for batch in [
        "DECLARE @i int = 1; WHILE @i <= 3 BEGIN SET @i += 1 END",
        "DECLARE @n int; SELECT @n = COUNT(*) FROM sys.objects; SELECT @n AS n",
        "USE barsql_test; CREATE TABLE #t (id int); DROP TABLE #t",
        "-- EXEC p\nPRINT 'DELETE FROM t'",
        "SELECT [insert], @exec FROM #merge",
    ] {
        assert!(!touches_rows(batch), "{batch}");
    }
    for batch in [
        "DECLARE @n int = 5; UPDATE t SET n = @n",
        "SELECT * INTO #copy FROM t",
        "MERGE t USING s ON t.id = s.id WHEN MATCHED THEN DELETE;",
        "SELECT 1 EXECUTE p",
        "sp_who",
        "[dbo].[purge] 7",
        // Left as is: INTO also catches a cursor's FETCH, so its loop keeps the assignments' counts.
        "DECLARE c CURSOR FOR SELECT id FROM t; OPEN c; FETCH NEXT FROM c INTO @id",
    ] {
        assert!(touches_rows(batch), "{batch}");
    }
    let long = format!("DECLARE @i int = 1;{}", " ".repeat(1 << 20));
    assert!(touches_rows(&long), "too long to scan");
}

#[test]
fn a_loaded_index_keeps_whether_its_clustered() {
    let info = barsql_core::IndexInfo {
        name: "IX_users_status".into(),
        columns: vec!["status".into()],
        method: "clustered".into(),
        ..Default::default()
    };
    let index = super::schema::struct_index(info, String::new());
    assert_eq!((index.name.as_str(), index.method.as_str()), ("IX_users_status", "clustered"));
    assert_eq!(index.columns, ["status"]);
}

#[test]
fn connections_idle_a_while_are_checked_before_reuse() {
    use std::time::Duration;
    assert!(!super::needs_check(Duration::from_millis(200)));
    assert!(super::needs_check(Duration::from_secs(600)));
}

// As a cancel the server never acknowledged leaves it.
#[tokio::test]
async fn a_closed_connection_answers_with_an_error() {
    use std::sync::Arc;
    let options = MsOptions::from_config(&config("db", "")).unwrap();
    let engine = Arc::new(super::MsEngine {
        options,
        tunnel: None,
        idle: std::sync::Mutex::new(Vec::new()),
        permits: Arc::new(tokio::sync::Semaphore::new(1)),
    });
    let permit = engine.permits.clone().acquire_owned().await.unwrap();
    let mut lease = super::MsLease { engine, client: None, _permit: permit, reusable: false, broken: false };
    lease.close();
    let mut session = super::MsSession::new(lease);
    let run = session.buffered("BEGIN TRANSACTION", &crate::Cancel::new()).await;
    assert!(run.unwrap_err().message.contains("closed"));
    assert!(session.commit().await.unwrap_err().message.contains("closed"));
    assert!(session.execute_params("DELETE FROM t", &[]).await.is_err());
    assert!(session.is_broken() && !session.in_transaction());
}

// A login is a future of tens of kilobytes. Inline, it rode along in every catalog call, and debug builds gave each
// caller a stack slot for it, until deep calls ran out of stack.
#[test]
fn catalog_futures_leave_the_login_boxed() {
    use std::sync::Arc;
    let options = MsOptions::from_config(&config("db", "")).unwrap();
    let engine = Arc::new(super::MsEngine {
        options,
        tunnel: None,
        idle: std::sync::Mutex::new(Vec::new()),
        permits: Arc::new(tokio::sync::Semaphore::new(1)),
    });
    let object =
        barsql_core::ObjectRef { name: "t".into(), kind: barsql_core::ObjectKind::Table, ..Default::default() };
    assert!(std::mem::size_of_val(&engine.lease()) < 4096);
    assert!(std::mem::size_of_val(&engine.rows("SELECT 1", &[])) < 16 * 1024);
    assert!(std::mem::size_of_val(&engine.object_ddl(&object)) < 16 * 1024);
}

fn events(rx: &async_channel::Receiver<crate::event::ScriptEvent>) -> Vec<crate::event::ScriptEvent> {
    std::iter::from_fn(|| rx.try_recv().ok()).collect()
}

fn counted(rows: u64) -> super::capture::Token {
    use super::capture::{DONE_COUNT, Token};
    Token::Done { status: DONE_COUNT, rows }
}

// SSMS shows "(1 row affected)" for the UPDATE before the SELECT's rows.
#[tokio::test]
async fn a_batch_with_result_sets_still_lists_its_counts() {
    use crate::event::ScriptEvent;
    let (tx, rx) = async_channel::unbounded();
    let mut batch = super::session::Batch::new("UPDATE t SET a = 1; SELECT a FROM t", 0, 100, &tx, true);
    batch.absorb(vec![counted(1)]).await;
    batch.open(&[tiberius::Column::new("a".into(), tiberius::ColumnType::Int4)]).await;
    batch.absorb(vec![counted(0)]).await;
    let run = batch.finish(Ok(())).await;
    assert_eq!((run.sets, run.error), (1, None));
    let texts: Vec<String> = events(&rx)
        .into_iter()
        .flat_map(|event| match event {
            ScriptEvent::Messages { messages, .. } => messages.into_iter().map(|m| m.text).collect(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(texts, ["(1 row affected)"]);
}

// A loop of millions of statements keeps a bounded list, though every count adds up and every message is counted.
#[tokio::test]
async fn counts_and_errors_past_the_message_cap_are_only_counted() {
    use super::capture::Token;
    use crate::event::{MAX_MESSAGES, ScriptEvent};
    let (tx, rx) = async_channel::unbounded();
    let mut batch = super::session::Batch::new("WHILE 1 = 1 UPDATE t SET a = 1", 0, 100, &tx, true);
    let n = 3 * MAX_MESSAGES;
    batch.absorb((0..n).map(|_| counted(2)).collect()).await;
    batch.absorb((0..n).map(|i| Token::Error { code: 50000, message: i.to_string() }).collect()).await;
    assert_eq!(batch.held(), (MAX_MESSAGES, MAX_MESSAGES + 1));
    let run = batch.finish(Err(barsql_core::QueryError::message("0"))).await;
    assert!(run.error.is_some());
    let (mut kept, mut dropped) = (0, 0);
    for event in events(&rx) {
        if let ScriptEvent::Messages { messages, dropped: past, .. } = event {
            kept += messages.len();
            dropped += past;
        }
    }
    assert_eq!((kept, dropped), (MAX_MESSAGES, 2 * n - 1 - MAX_MESSAGES));

    let (tx, _rx) = async_channel::unbounded();
    let mut batch = super::session::Batch::new("WHILE 1 = 1 UPDATE t SET a = 1", 0, 100, &tx, false);
    batch.absorb((0..n).map(|_| counted(2)).collect()).await;
    let run = batch.finish(Ok(())).await;
    assert_eq!(run.sets, 1);
}

// PRINT … WITH NOWAIT shows while the statement still runs, and the captured tokens are handed on.
#[tokio::test]
async fn output_reaches_the_messages_while_a_statement_runs() {
    use super::capture::{Token, take};
    use super::session::{Batch, FLUSH, pump};
    use std::sync::Mutex;
    let (tx, rx) = async_channel::unbounded();
    let tokens = Mutex::new(Vec::new());
    let mut batch = Batch::new("PRINT 'hi'", 0, 100, &tx, true);
    let flush = std::pin::pin!(tokio::time::sleep(FLUSH));
    let running = async {
        tokens.lock().unwrap().push(Token::Info("hi".into()));
        for _ in 0..50 {
            if let Ok(event) = rx.try_recv() {
                return Some(event);
            }
            tokio::time::sleep(FLUSH / 2).await;
        }
        None
    };
    let seen = pump(running, &tokens, &mut batch, flush, &crate::Cancel::new()).await.expect("not cancelled");
    let Some(crate::event::ScriptEvent::Messages { messages, .. }) = seen else { panic!("{seen:?}") };
    assert_eq!(messages[0].text, "hi");
    assert!(take(&tokens).is_empty());
}

// One query's rows give every index of the table, so table DDL needs no query per index.
#[test]
fn indexes_keep_descending_keys_and_columnstore_ones_are_written() {
    let row = |cells: [&str; 7]| cells.iter().map(|c| Some(c.to_string())).collect::<Vec<_>>();
    let rows = [
        row(["CCI_t", "0", "0", "clustered columnstore", "", "[a], [b]", ""]),
        row(["IX_t_recent", "0", "1", "nonclustered", "[at] DESC, [id]", "[note]", "([at]>'2020-01-01')"]),
        row(["NCCI_t", "0", "0", "nonclustered columnstore", "", "[a], [b]", "([a]>(0))"]),
        row(["PK_t", "1", "1", "clustered", "[id] DESC", "", ""]),
        row(["XML_skipped", "0", "0", "xml", "", "", ""]),
    ];
    let indexes = super::schema::index_definitions("[dbo].[t]", &rows);
    let ddl: Vec<(&str, bool, &str)> = indexes.iter().map(|i| (i.name.as_str(), i.primary, i.ddl.as_str())).collect();
    assert_eq!(
        ddl,
        [
            ("CCI_t", false, "CREATE CLUSTERED COLUMNSTORE INDEX [CCI_t] ON [dbo].[t];"),
            (
                "IX_t_recent",
                false,
                "CREATE UNIQUE INDEX [IX_t_recent] ON [dbo].[t] ([at] DESC, [id]) INCLUDE ([note]) \
                 WHERE ([at]>'2020-01-01');"
            ),
            (
                "NCCI_t",
                false,
                "CREATE NONCLUSTERED COLUMNSTORE INDEX [NCCI_t] ON [dbo].[t] ([a], [b]) WHERE ([a]>(0));"
            ),
            ("PK_t", true, "ALTER TABLE [dbo].[t] ADD CONSTRAINT [PK_t] PRIMARY KEY CLUSTERED ([id] DESC);"),
        ]
    );
}
