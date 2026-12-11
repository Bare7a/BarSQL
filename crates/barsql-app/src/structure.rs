use std::time::Instant;

use barsql_core::{QueryError, TableStructure};
use barsql_db::structure::StepFailure;
use barsql_sql::structure::ChangePlan;

use crate::BarApp;
use crate::connections::{SCHEMA_TIMEOUT, within};

impl BarApp {
    pub(crate) async fn table_structure_inner(
        &self,
        id: &str,
        schema: &str,
        table: &str,
    ) -> Result<TableStructure, QueryError> {
        let engine = self.engine(id).await?;
        within(SCHEMA_TIMEOUT, engine.table_structure(schema, table)).await
    }

    // Like execute_statement: a session of its own, cancellable as `job`, and one history entry for the script.
    // A failure before the first step has an empty `sql`.
    pub(crate) async fn apply_structure_inner(
        &self,
        connection_id: &str,
        job: &str,
        plan: &ChangePlan,
    ) -> Result<(), StepFailure> {
        let unstarted = |error| StepFailure { error, step: 0, sql: String::new(), completed_kept: false };
        let driver = self.config(connection_id).map_err(unstarted)?.driver;
        let script = plan.script(&driver);
        self.guard_execute(connection_id, &script).map_err(unstarted)?;
        let running = self.inner.jobs.start(job, connection_id);
        let cancel = running.cancel.clone();
        let started = Instant::now();
        let result = async {
            let engine = self.engine(connection_id).await.map_err(unstarted)?;
            let mut session = engine.session().await.map_err(unstarted)?;
            barsql_db::structure::apply_steps(&mut session, &plan.steps, &cancel).await
        }
        .await;
        drop(running);
        let error = result.as_ref().err().map(|failure| &failure.error);
        self.record_history(connection_id, &script, started.elapsed().as_millis() as i64, error);
        result
    }
}
