use barsql_core::{QueryError, SqlDialect};
use barsql_sql::structure::Step;

use crate::{Cancel, Session};

const PAUSE_FOREIGN_KEYS: &str = "PRAGMA foreign_keys = OFF";

#[derive(Debug, Clone)]
pub struct StepFailure {
    pub error: QueryError,
    // Index of the failing step, so also the count of steps that completed before it.
    pub step: usize,
    pub sql: String,
    // True where nothing rolls the completed steps back (MySQL, ClickHouse): they stay applied.
    pub completed_kept: bool,
}

impl StepFailure {
    pub fn completed(&self) -> usize {
        self.step
    }
}

// Runs the steps on one session. A failure rolls back and restores the pragmas, as SQLite tabs share a connection.
pub async fn apply(session: &mut Session, steps: &[Step], cancel: &Cancel) -> Result<(), QueryError> {
    apply_steps(session, steps, cancel).await.map_err(|failure| failure.error)
}

// Like apply, but names the step that failed or was cancelled.
pub async fn apply_steps(session: &mut Session, steps: &[Step], cancel: &Cancel) -> Result<(), StepFailure> {
    let Err((step, error)) = run(session, steps, cancel).await else { return Ok(()) };
    let sqlite_recovery: &[&str] = match paused_foreign_keys(steps) {
        true => &["ROLLBACK", "PRAGMA legacy_alter_table = OFF", "PRAGMA foreign_keys = ON"],
        false => &["ROLLBACK"],
    };
    let recovery: &[&str] = match session.driver().dialect() {
        Some(SqlDialect::Postgres) => &["ROLLBACK"],
        Some(SqlDialect::Sqlite) => sqlite_recovery,
        Some(SqlDialect::TSql) => &["IF @@TRANCOUNT > 0 ROLLBACK TRANSACTION"],
        Some(SqlDialect::MySql | SqlDialect::ClickHouse) | None => &[],
    };
    // Recovery runs uncancelled, even for a cancelled plan, and its own errors don't matter.
    for sql in recovery {
        let _ = session.buffered(sql, &Cancel::new()).await;
    }
    Err(StepFailure { error, step, sql: steps[step].sql.clone(), completed_kept: recovery.is_empty() })
}

async fn run(session: &mut Session, steps: &[Step], cancel: &Cancel) -> Result<(), (usize, QueryError)> {
    for (index, step) in steps.iter().enumerate() {
        let result = session.buffered(&step.sql, cancel).await.map_err(|error| (index, error))?;
        if step.expect_no_rows && result.rows() > 0 {
            return Err((index, QueryError::message("Rows break a foreign key after the rebuild")));
        }
    }
    Ok(())
}

fn paused_foreign_keys(steps: &[Step]) -> bool {
    let spaced = |sql: &str| sql.split_whitespace().collect::<Vec<_>>().join(" ");
    steps.iter().any(|step| spaced(&step.sql).eq_ignore_ascii_case(PAUSE_FOREIGN_KEYS))
}

#[cfg(test)]
mod tests {
    use barsql_core::{ConnectionConfig, DriverType};

    use super::*;
    use crate::Engine;

    #[tokio::test]
    async fn a_failure_names_the_step_and_how_many_ran() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("steps.db").display().to_string();
        let cfg = ConnectionConfig { driver: DriverType::Sqlite, file_path: path, ..Default::default() };
        let engine = Engine::connect(&cfg).await.unwrap();
        let steps = ["BEGIN", "CREATE TABLE a (x)", "INSERT INTO missing VALUES (1)", "COMMIT"].map(Step::sql);
        let mut session = engine.session().await.unwrap();
        let failure = apply_steps(&mut session, &steps, &Cancel::new()).await.unwrap_err();
        assert_eq!((failure.step, failure.completed()), (2, 2));
        assert_eq!(failure.sql, "INSERT INTO missing VALUES (1)");
        assert!(failure.error.message.contains("missing"), "{:?}", failure.error);
        assert!(!failure.completed_kept, "SQLite rolls the CREATE back");
    }
}
