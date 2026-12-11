use std::path::PathBuf;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};

use barsql_app::{BackupOutcome, BackupRequest};
use barsql_core::{ConnectionConfig, DriverType, ObjectKind, ObjectRef, QueryError, TableStructure};
use barsql_db::structure::StepFailure;
use barsql_sql::Dialect;
use barsql_sql::alter::{self, ConstraintKind};
use barsql_sql::ddl::terminate_statement;
use barsql_sql::structure::{ChangePlan, Warning};
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{InputEvent, InputState};
use gpui_kit::component::{ActiveTheme, Disableable, Sizable, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::file_dialogs::pick_save_path;
use crate::form;
use crate::i18n::{count, t, t_count, t_with};
use crate::modal::{self, Modal, SqlView};
use crate::spinner::Spinner;
use crate::state;
use crate::toast;
use crate::tokens::{ICON_XS, TEXT_SM};

type OnDone = Rc<dyn Fn(&Applied, &mut App)>;
// Asked when the change is confirmed. A message keeps the dialog open and says why.
pub type Guard = Rc<dyn Fn(&App) -> Option<SharedString>>;

pub struct Applied {
    pub connection_id: String,
    pub driver: DriverType,
    pub change: Change,
    // Empty unless the change is a rename.
    pub new_name: String,
    pub options: Options,
}

fn job_id(kind: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    format!("{kind}-{}", SEQ.fetch_add(1, Ordering::Relaxed) + 1)
}

#[derive(Debug, Clone, PartialEq)]
pub enum Change {
    RenameTable { schema: String, table: String, kind: ObjectKind },
    DropTable { schema: String, table: String, kind: ObjectKind },
    Truncate { schema: String, table: String },
    RenameColumn { schema: String, table: String, column: String },
    DropColumn { schema: String, table: String, column: String },
    DropObject { object: ObjectRef, constraint: ConstraintKind },
    CreateDatabase,
    RenameDatabase { database: String },
    DropDatabase { database: String },
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Options {
    pub cascade: bool,
    pub restart_identity: bool,
}

impl Change {
    fn name(&self) -> &str {
        match self {
            Self::RenameTable { table, .. } | Self::DropTable { table, .. } | Self::Truncate { table, .. } => table,
            Self::RenameColumn { column, .. } | Self::DropColumn { column, .. } => column,
            Self::DropObject { object, .. } => &object.name,
            Self::CreateDatabase => "",
            Self::RenameDatabase { database } | Self::DropDatabase { database } => database,
        }
    }

    fn renames(&self) -> bool {
        matches!(self, Self::RenameTable { .. } | Self::RenameColumn { .. } | Self::RenameDatabase { .. })
    }

    // A new database's name is typed, as a rename's is.
    fn named(&self) -> bool {
        self.renames() || matches!(self, Self::CreateDatabase)
    }

    // Cascade and Restart identity are for tables and what hangs off them.
    fn takes_options(&self) -> bool {
        !self.named() && !matches!(self, Self::DropDatabase { .. })
    }

    fn destroys(&self) -> bool {
        !self.named()
    }

    // The database's own pool closes first, since Postgres and SQL Server refuse while it has sessions.
    pub(crate) fn closes(&self, connection: &ConnectionConfig) -> Option<String> {
        match self {
            Self::RenameDatabase { database } | Self::DropDatabase { database } => {
                Some(connection.in_database(database).id)
            }
            _ => None,
        }
    }

    // None where the engine has no statement for it.
    pub fn sql(&self, driver: &DriverType, new_name: &str, options: Options) -> Option<String> {
        let Options { cascade, restart_identity } = options;
        match self {
            Self::RenameTable { schema, table, kind } => alter::rename_relation(driver, kind, schema, table, new_name),
            Self::DropTable { schema, table, kind } => Some(alter::drop_relation(driver, kind, schema, table, cascade)),
            Self::Truncate { schema, table } => {
                Some(alter::truncate_table(driver, schema, table, restart_identity, cascade))
            }
            Self::RenameColumn { schema, table, column } => {
                Some(alter::rename_column(driver, schema, table, column, new_name))
            }
            Self::DropColumn { schema, table, column } => {
                Some(alter::drop_column(driver, schema, table, column, cascade))
            }
            Self::DropObject { object, constraint } => alter::drop_object(driver, object, *constraint, cascade),
            Self::CreateDatabase => alter::create_database(driver, new_name),
            Self::RenameDatabase { database } => alter::rename_database(driver, database, new_name),
            Self::DropDatabase { database } => alter::drop_database(driver, database),
        }
    }

    pub fn supported(&self, driver: &DriverType) -> bool {
        self.sql(driver, self.name(), Options::default()).is_some()
    }

    fn title(&self, cx: &App) -> SharedString {
        let view = |kind: &ObjectKind| matches!(kind, ObjectKind::View | ObjectKind::MaterializedView);
        let key = match self {
            Self::RenameTable { kind, .. } if view(kind) => "renameView",
            Self::RenameTable { .. } => "renameTable",
            Self::DropTable { kind, .. } if view(kind) => "dropView",
            Self::DropTable { .. } => "dropTable",
            Self::Truncate { .. } => "truncateTable",
            Self::RenameColumn { .. } => "renameColumn",
            Self::DropColumn { .. } => "dropColumn",
            Self::DropObject { object, .. } => match object.kind {
                ObjectKind::Index => "dropIndex",
                ObjectKind::Constraint => "dropConstraint",
                ObjectKind::Trigger => "dropTrigger",
                ObjectKind::Procedure => "dropProcedure",
                _ => "dropFunction",
            },
            Self::CreateDatabase => "createDatabase",
            Self::RenameDatabase { .. } => "renameDatabase",
            Self::DropDatabase { .. } => "dropDatabase",
        };
        t(cx, &format!("schemaChange.{key}"))
    }

    fn description(&self, cx: &App) -> Option<SharedString> {
        let name = self.name();
        Some(match self {
            Self::RenameTable { .. }
            | Self::RenameColumn { .. }
            | Self::CreateDatabase
            | Self::RenameDatabase { .. } => {
                return None;
            }
            Self::DropDatabase { .. } => t_with(cx, "schemaChange.dropDatabaseDescription", &[("name", name)]),
            Self::DropTable { kind: ObjectKind::View | ObjectKind::MaterializedView, .. } => {
                t_with(cx, "schemaChange.dropViewDescription", &[("name", name)])
            }
            Self::DropTable { .. } => t_with(cx, "schemaChange.dropTableDescription", &[("name", name)]),
            Self::Truncate { .. } => t_with(cx, "schemaChange.truncateDescription", &[("name", name)]),
            Self::DropColumn { table, .. } => {
                t_with(cx, "schemaChange.dropColumnDescription", &[("name", name), ("table", table)])
            }
            Self::DropObject { .. } => t_with(cx, "schemaChange.dropObjectDescription", &[("name", name)]),
        })
    }

    fn confirm(&self, cx: &App) -> SharedString {
        match self {
            Self::CreateDatabase => t(cx, "common.create"),
            _ if self.renames() => t(cx, "common.rename"),
            Self::Truncate { .. } => t(cx, "schemaChange.truncate"),
            _ => t(cx, "schemaChange.drop"),
        }
    }

    fn done(&self, new_name: &str, cx: &App) -> SharedString {
        let name = self.name();
        match self {
            Self::CreateDatabase => t_with(cx, "schemaChange.created", &[("name", new_name)]),
            _ if self.renames() => t_with(cx, "schemaChange.renamed", &[("name", name), ("newName", new_name)]),
            Self::Truncate { .. } => t_with(cx, "schemaChange.truncated", &[("name", name)]),
            _ => t_with(cx, "schemaChange.dropped", &[("name", name)]),
        }
    }
}

// The running, error and stop state of a dialog that runs statements.
struct Statement {
    running: bool,
    error: Option<SharedString>,
    job: String,
}

enum Finished {
    Done,
    Failed(SharedString),
    Stopped,
}

impl Statement {
    fn new(kind: &str) -> Self {
        Self { running: false, error: None, job: job_id(kind) }
    }

    fn start<D: 'static>(&mut self, cx: &mut Context<D>) {
        self.running = true;
        self.error = None;
        cx.notify();
    }

    // Done closes the dialog, a failure stays on it.
    fn finish<D: 'static>(&mut self, finished: Finished, window: &mut Window, cx: &mut Context<D>) {
        self.running = false;
        match finished {
            Finished::Done => window.close_dialog(cx),
            Finished::Failed(error) => self.error = Some(error),
            Finished::Stopped => {}
        }
        cx.notify();
    }

    fn dismiss(&self, window: &mut Window, cx: &mut App) {
        if self.running {
            state::bar(cx).cancel_query(&self.job);
        }
        window.close_dialog(cx);
    }

    fn error(&self, cx: &App) -> Option<impl IntoElement + use<>> {
        self.error.clone().map(|error| form::error(error, cx).debug_selector(|| "change-error".into()))
    }
}

trait StatementDialog: Render {
    fn statement(&self) -> &Statement;
    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>);
}

// Enter runs it; while it runs, Escape and the close button are off and Cancel stops it.
fn open_statement<D: StatementDialog>(
    dialog: Entity<D>,
    modal: impl Fn(&App) -> Modal + 'static,
    window: &mut Window,
    cx: &mut App,
) {
    window.open_dialog(cx, move |modal_dialog, window, cx| {
        let entry = dialog.clone();
        let running = dialog.read(cx).statement().running;
        modal(cx)
            .closable(!running)
            .build(modal_dialog, dialog.clone(), window, cx)
            .keyboard(!running)
            .overlay_closable(false)
            .on_ok(move |_, window, cx| {
                entry.update(cx, |dialog, cx| dialog.run(window, cx));
                false
            })
    });
}

struct ChangeDialog {
    connection: ConnectionConfig,
    change: Change,
    name: Option<Entity<InputState>>,
    options: Options,
    statement: Statement,
    guard: Option<Guard>,
    on_done: OnDone,
    sql: SqlView,
    _subscriptions: Vec<Subscription>,
}

impl ChangeDialog {
    fn new_name(&self, cx: &App) -> String {
        self.name.as_ref().map(|name| name.read(cx).value().trim().to_string()).unwrap_or_default()
    }

    // None while a typed name is empty or unchanged.
    fn sql(&self, cx: &App) -> Option<String> {
        let new_name = self.new_name(cx);
        if self.change.named() && (new_name.is_empty() || new_name == self.change.name()) {
            return None;
        }
        self.change.sql(&self.connection.driver, &new_name, self.options)
    }

    // A rename previews with the current name until a new one is typed. A new database waits for its name.
    fn preview(&self, cx: &App) -> Option<String> {
        let new_name = Some(self.new_name(cx)).filter(|n| !n.is_empty()).unwrap_or_else(|| self.change.name().into());
        if new_name.is_empty() {
            return None;
        }
        self.change.sql(&self.connection.driver, &new_name, self.options).map(|sql| terminate_statement(&sql))
    }

    fn refresh_sql(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let sql = self.preview(cx).unwrap_or_default();
        self.sql.show(&sql, window, cx);
    }

    // The tree catches up even if the dialog was closed while the statement ran.
    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.statement.running {
            return;
        }
        let Some(sql) = self.sql(cx) else { return };
        if let Some(why) = self.guard.as_ref().and_then(|guard| guard(cx)) {
            self.statement.error = Some(why);
            cx.notify();
            return;
        }
        self.statement.start(cx);
        let bar = state::bar(cx);
        let (id, job) = (self.connection.id.clone(), self.statement.job.clone());
        let closes = self.change.closes(&self.connection);
        let task = state::spawn(cx, async move {
            if let Some(pool) = closes {
                bar.disconnect(&pool).await;
            }
            bar.execute_statement(&id, &job, &sql).await
        });
        let applied = Applied {
            connection_id: self.connection.id.clone(),
            driver: self.connection.driver.clone(),
            change: self.change.clone(),
            new_name: self.new_name(cx),
            options: self.options,
        };
        let on_done = self.on_done.clone();
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            if let Some(Ok(())) = &result {
                cx.update(|_, cx| {
                    on_done(&applied, cx);
                    toast::success(applied.change.done(&applied.new_name, cx), cx);
                })
                .ok();
            }
            let finished = match result {
                Some(Ok(())) => Finished::Done,
                Some(Err(error)) if !error.cancelled => Finished::Failed(message(&error).into()),
                _ => Finished::Stopped,
            };
            this.update_in(cx, |dialog, window, cx| dialog.statement.finish(finished, window, cx)).ok();
        })
        .detach();
    }

    fn option(
        &self,
        id: &'static str,
        checked: bool,
        label: &str,
        hint: &str,
        flip: fn(&mut Options),
        cx: &mut Context<Self>,
    ) -> Div {
        v_flex()
            .child(
                form::checkbox(id, checked, t(cx, label), self.statement.running, cx)
                    .debug_selector(move || id.into())
                    .on_click(cx.listener(move |dialog, _, window, cx| {
                        if !dialog.statement.running {
                            flip(&mut dialog.options);
                            dialog.statement.error = None;
                            dialog.refresh_sql(window, cx);
                            cx.notify();
                        }
                    })),
            )
            .child(form::hint(t(cx, hint), cx).pl(rems(2.)))
    }
}

// Adds the detail, which often names the object in the way.
fn message(error: &QueryError) -> String {
    if error.detail.is_empty() { error.message.clone() } else { format!("{}\n{}", error.message, error.detail) }
}

impl StatementDialog for ChangeDialog {
    fn statement(&self) -> &Statement {
        &self.statement
    }

    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        ChangeDialog::run(self, window, cx);
    }
}

impl Render for ChangeDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let dialect = Dialect::for_driver(&self.connection.driver);
        let truncate = matches!(self.change, Change::Truncate { .. });
        let mut body = modal::body().children(self.change.description(cx).map(|d| modal::description(d, cx)));
        if let Some(name) = &self.name {
            let field = div().debug_selector(|| "change-name".into()).child(form::input(name, window, cx));
            let label = if self.change.renames() { "schemaChange.newName" } else { "schemaChange.name" };
            body = body.child(form::group(t(cx, label), field, cx));
        }
        if dialect.cascade && self.change.takes_options() {
            let hint = if truncate { "schemaChange.cascadeTruncateHint" } else { "schemaChange.cascadeHint" };
            let cascade = self.option(
                "change-cascade",
                self.options.cascade,
                "schemaChange.cascade",
                hint,
                |options| options.cascade = !options.cascade,
                cx,
            );
            body = body.child(cascade);
        }
        if dialect.restart_identity && truncate {
            body = body.child(self.option(
                "change-restart-identity",
                self.options.restart_identity,
                "schemaChange.restartIdentity",
                "schemaChange.restartIdentityHint",
                |options| options.restart_identity = !options.restart_identity,
                cx,
            ));
        }
        if !self.sql.is_empty() {
            body = body.child(form::group(t(cx, "schemaChange.sql"), self.sql.element(1, 0.4, window, cx), cx));
        }
        let body = body.children(self.statement.error(cx));
        let ready = self.sql(cx).is_some() && !self.statement.running;
        let danger = self.change.destroys();
        v_flex().child(body).child(
            modal::footer(cx)
                .child(
                    Button::new("change-cancel")
                        .large()
                        .label(t(cx, "common.cancel"))
                        .on_click(cx.listener(|dialog, _, window, cx| dialog.statement.dismiss(window, cx))),
                )
                .child(
                    Button::new("change-confirm")
                        .large()
                        .debug_selector(|| "change-confirm".into())
                        .map(|button| if danger { button.danger().outline() } else { button.primary() })
                        .label(self.change.confirm(cx))
                        .disabled(!ready)
                        .on_click(cx.listener(|dialog, _, window, cx| dialog.run(window, cx))),
                ),
        )
    }
}

// `on_done` runs after the statement succeeds. The dialog stays open while it runs, and Cancel stops it.
pub fn open_change(
    connection: ConnectionConfig,
    change: Change,
    guard: Option<Guard>,
    window: &mut Window,
    cx: &mut App,
    on_done: impl Fn(&Applied, &mut App) + 'static,
) {
    let current = change.name().to_string();
    let named = change.named();
    let dialog = cx.new(|cx| {
        let name = named.then(|| cx.new(|cx| InputState::new(window, cx).default_value(current.clone())));
        let subscriptions = name
            .iter()
            .map(|name| {
                cx.subscribe_in(name, window, |dialog: &mut ChangeDialog, _, event: &InputEvent, window, cx| {
                    if matches!(event, InputEvent::Change) {
                        dialog.statement.error = None;
                        dialog.refresh_sql(window, cx);
                        cx.notify();
                    }
                })
            })
            .collect();
        let mut dialog = ChangeDialog {
            connection,
            change,
            name,
            options: Options::default(),
            statement: Statement::new("schema-change"),
            guard,
            on_done: Rc::new(on_done),
            sql: SqlView::wrapped(window, cx),
            _subscriptions: subscriptions,
        };
        dialog.refresh_sql(window, cx);
        dialog
    });
    let (title, danger) = {
        let dialog = dialog.read(cx);
        (dialog.change.title(cx), dialog.change.destroys())
    };
    let input = dialog.read(cx).name.clone();
    let modal = move |_: &App| Modal::new("schema-change", title.clone()).size(modal::Size::Sm).danger(danger);
    open_statement(dialog, modal, window, cx);
    if let Some(input) = input {
        window.defer(cx, move |window, cx| {
            input.update(cx, |state, cx| {
                state.focus(window, cx);
                state.select_all(window, cx);
            })
        });
    }
}

struct BackupDialog {
    connection: ConnectionConfig,
    schema: String,
    table: String,
    structure: bool,
    data: bool,
    picking: bool,
    progress: Option<usize>,
    job: String,
}

impl BackupDialog {
    fn ready(&self) -> bool {
        (self.structure || self.data) && !self.picking && self.progress.is_none()
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if !self.ready() {
            return;
        }
        self.picking = true;
        cx.notify();
        let picked = pick_save_path(&format!("{}.sql", self.table), cx);
        cx.spawn_in(window, async move |this, cx| {
            let path = picked.await;
            this.update_in(cx, |dialog, window, cx| {
                dialog.picking = false;
                match path {
                    Some(path) => dialog.write(path, window, cx),
                    None => cx.notify(),
                }
            })
            .ok();
        })
        .detach();
    }

    // Toasts even if the dialog was closed while writing.
    fn write(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.progress = Some(0);
        cx.notify();
        let request = BackupRequest {
            schema: self.schema.clone(),
            table: self.table.clone(),
            structure: self.structure,
            data: self.data,
            path: path.clone(),
        };
        let bar = state::bar(cx);
        let (id, job) = (self.connection.id.clone(), self.job.clone());
        let (sender, receiver) = async_channel::unbounded();
        let backup = state::spawn(cx, async move { bar.backup_table(&id, &job, request, sender).await });
        let file_name =
            path.file_name().map_or_else(|| path.display().to_string(), |n| n.to_string_lossy().into_owned());
        cx.spawn_in(window, async move |this, cx| {
            while let Ok(rows) = receiver.recv().await {
                this.update(cx, |dialog, cx| {
                    dialog.progress = Some(rows);
                    cx.notify();
                })
                .ok();
            }
            let outcome = backup.await;
            cx.update(|_, cx| finished(outcome.as_ref(), &file_name, cx)).ok();
            this.update_in(cx, |dialog, window, cx| {
                dialog.progress = None;
                if let Some(Ok(BackupOutcome { cancelled: false, .. })) = outcome {
                    window.close_dialog(cx);
                }
                cx.notify();
            })
            .ok();
        })
        .detach();
    }

    fn dismiss(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.progress.is_some() {
            state::bar(cx).cancel_query(&self.job);
            return;
        }
        window.close_dialog(cx);
    }

    fn part(
        &self,
        id: &'static str,
        checked: bool,
        label: &str,
        hint: &str,
        flip: fn(&mut Self),
        cx: &mut Context<Self>,
    ) -> Div {
        let busy = self.progress.is_some();
        v_flex()
            .child(form::checkbox(id, checked, t(cx, label), busy, cx).debug_selector(move || id.into()).on_click(
                cx.listener(move |dialog, _, _, cx| {
                    if dialog.progress.is_none() {
                        flip(dialog);
                        cx.notify();
                    }
                }),
            ))
            .child(form::hint(t(cx, hint), cx).pl(rems(2.)))
    }
}

fn finished(outcome: Option<&Result<BackupOutcome, QueryError>>, file_name: &str, cx: &mut App) {
    match outcome {
        Some(Ok(BackupOutcome { rows, cancelled: false })) => {
            let formatted = count(cx, *rows);
            let vars = [("formatted", formatted.as_str()), ("fileName", file_name)];
            toast::success(t_count(cx, "schemaChange.backedUp", *rows as i64, &vars), cx);
        }
        Some(Ok(BackupOutcome { cancelled: true, .. })) => toast::info(t(cx, "schemaChange.backupStopped"), cx),
        Some(Err(error)) => toast::error_in(t(cx, "schemaChange.backupFailed"), &error.message, cx),
        None => {}
    }
}

impl Render for BackupDialog {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let writing = self.progress.is_some();
        let theme = cx.theme();
        let status = self.progress.map(|rows| {
            h_flex()
                .gap(rems(0.462))
                .text_size(TEXT_SM)
                .text_color(theme.muted_foreground)
                .child(Spinner::new(ICON_XS))
                .child(t_with(cx, "schemaChange.backupProgress", &[("formatted", &count(cx, rows))]))
        });
        let description = t_with(cx, "schemaChange.backupDescription", &[("name", &self.table)]);
        let structure = self.part(
            "backup-structure",
            self.structure,
            "schemaChange.backupStructure",
            "schemaChange.backupStructureHint",
            |dialog| dialog.structure = !dialog.structure,
            cx,
        );
        let data = self.part(
            "backup-data",
            self.data,
            "schemaChange.backupData",
            "schemaChange.backupDataHint",
            |dialog| dialog.data = !dialog.data,
            cx,
        );
        let ready = self.ready();
        v_flex()
            .child(
                modal::body().child(modal::description(description, cx)).child(structure).child(data).children(status),
            )
            .child(
                modal::footer(cx)
                    .child(
                        Button::new("backup-dismiss")
                            .large()
                            .debug_selector(|| "backup-dismiss".into())
                            .label(t(cx, if writing { "export.stop" } else { "common.cancel" }))
                            .on_click(cx.listener(|dialog, _, window, cx| dialog.dismiss(window, cx))),
                    )
                    .child(
                        Button::new("backup-save")
                            .large()
                            .debug_selector(|| "backup-save".into())
                            .primary()
                            .label(t(cx, "schemaChange.backupSave"))
                            .disabled(!ready)
                            .on_click(cx.listener(|dialog, _, window, cx| dialog.save(window, cx))),
                    ),
            )
    }
}

// The structure a plan was made from, which the table must still have when it applies.
#[derive(Clone)]
pub struct Snapshot {
    pub schema: String,
    pub table: String,
    pub structure: TableStructure,
}

enum ApplyFailure {
    Changed,
    Query(QueryError),
    Step(StepFailure),
}

impl ApplyFailure {
    // The steps that ran before it and stayed applied.
    fn kept(&self) -> usize {
        match self {
            ApplyFailure::Step(failure) if failure.completed_kept => failure.completed(),
            _ => 0,
        }
    }
}

// Names the statement that failed and, where the engine kept them, how many ran before it.
pub(crate) fn step_message(failure: &StepFailure, total: usize, cx: &App) -> String {
    let mut text = message(&failure.error);
    if !failure.sql.is_empty() {
        let (step, total) = ((failure.step + 1).to_string(), total.to_string());
        let vars = [("step", step.as_str()), ("total", total.as_str()), ("sql", failure.sql.as_str())];
        text = format!("{}\n{text}", t_with(cx, "structure.stepFailed", &vars));
    }
    if failure.completed_kept && failure.completed() > 0 {
        text = format!("{text}\n{}", t_count(cx, "structure.stepsKept", failure.completed() as i64, &[]));
    }
    text
}

// Runs a Structure tab's plan after showing it. A refusal keeps the dialog open with the server's message.
struct ApplyDialog {
    connection: ConnectionConfig,
    plan: ChangePlan,
    snapshot: Option<Snapshot>,
    statement: Statement,
    on_done: Rc<dyn Fn(&mut App)>,
    on_failed: OnFailed,
    sql: SqlView,
}

type OnFailed = Rc<dyn Fn(usize, &mut App)>;

impl StatementDialog for ApplyDialog {
    fn statement(&self) -> &Statement {
        &self.statement
    }

    fn run(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.statement.running {
            return;
        }
        self.statement.start(cx);
        let bar = state::bar(cx);
        let (id, job, plan) = (self.connection.id.clone(), self.statement.job.clone(), self.plan.clone());
        let snapshot = self.snapshot.clone();
        let task = state::spawn(cx, async move {
            if let Some(Snapshot { schema, table, structure }) = snapshot {
                let now = bar.table_structure(&id, &schema, &table).await.map_err(ApplyFailure::Query)?;
                if now != structure {
                    return Err(ApplyFailure::Changed);
                }
            }
            bar.apply_structure(&id, &job, &plan).await.map_err(ApplyFailure::Step)
        });
        let (on_done, on_failed) = (self.on_done.clone(), self.on_failed.clone());
        let total = self.plan.steps.len();
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            match &result {
                Some(Ok(())) => cx.update(|_, cx| on_done(cx)).ok(),
                Some(Err(failure)) => cx.update(|_, cx| on_failed(failure.kept(), cx)).ok(),
                None => None,
            };
            // Stopped partway, after the dialog closed.
            if let Some(Err(ApplyFailure::Step(failure))) = &result
                && failure.error.cancelled
                && failure.completed_kept
                && failure.completed() > 0
            {
                cx.update(|_, cx| toast::info(t_count(cx, "structure.stepsKept", failure.completed() as i64, &[]), cx))
                    .ok();
            }
            this.update_in(cx, |dialog, window, cx| {
                let finished = match result {
                    Some(Ok(())) => Finished::Done,
                    Some(Err(ApplyFailure::Changed)) => Finished::Failed(t(cx, "structure.changedSince")),
                    Some(Err(ApplyFailure::Query(error))) if !error.cancelled => {
                        Finished::Failed(message(&error).into())
                    }
                    Some(Err(ApplyFailure::Step(failure))) if !failure.error.cancelled => {
                        Finished::Failed(step_message(&failure, total, cx).into())
                    }
                    _ => Finished::Stopped,
                };
                dialog.statement.finish(finished, window, cx);
            })
            .ok();
        })
        .detach();
    }
}

impl Render for ApplyDialog {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let warning =
            |kind: Warning, key: &str| self.plan.warnings.contains(&kind).then(|| modal::description(t(cx, key), cx));
        let body = modal::body()
            .children(warning(Warning::Rebuild, "structure.rebuildWarning"))
            .children(warning(Warning::NotAtomic, "structure.notAtomicWarning"))
            .child(form::group(t(cx, "schemaChange.sql"), self.sql.element(6, 0.6, window, cx), cx))
            .children(self.statement.error(cx));
        v_flex().child(body.debug_selector(|| "structure-apply-sql".into())).child(
            modal::footer(cx)
                .child(
                    Button::new("change-cancel")
                        .large()
                        .debug_selector(|| "change-cancel".into())
                        .label(t(cx, "common.cancel"))
                        .on_click(cx.listener(|dialog, _, window, cx| dialog.statement.dismiss(window, cx))),
                )
                .child(
                    Button::new("change-confirm")
                        .large()
                        .debug_selector(|| "change-confirm".into())
                        .primary()
                        .label(t(cx, "structure.applyConfirm"))
                        .disabled(self.statement.running)
                        .on_click(cx.listener(|dialog, _, window, cx| dialog.run(window, cx))),
                ),
        )
    }
}

// `on_done` runs once the plan has applied, `on_failed` when it was refused, failed or stopped, with the steps kept.
pub fn open_structure_apply(
    connection: ConnectionConfig,
    plan: ChangePlan,
    snapshot: Option<Snapshot>,
    window: &mut Window,
    cx: &mut App,
    on_done: impl Fn(&mut App) + 'static,
    on_failed: impl Fn(usize, &mut App) + 'static,
) {
    let dialog = cx.new(|cx| {
        let mut sql = SqlView::wrapped(window, cx);
        sql.show(&plan.script(&connection.driver), window, cx);
        ApplyDialog {
            connection,
            plan,
            snapshot,
            statement: Statement::new("structure"),
            on_done: Rc::new(on_done),
            on_failed: Rc::new(on_failed),
            sql,
        }
    });
    let modal = |cx: &App| Modal::new("structure-apply", t(cx, "structure.applyTitle")).size(modal::Size::Xl);
    open_statement(dialog, modal, window, cx);
}

pub fn open_backup(connection: ConnectionConfig, schema: String, table: String, window: &mut Window, cx: &mut App) {
    let dialog = cx.new(|_| BackupDialog {
        connection,
        schema,
        table,
        structure: true,
        data: true,
        picking: false,
        progress: None,
        job: job_id("backup"),
    });
    window.open_dialog(cx, move |modal_dialog, window, cx| {
        let busy = dialog.read(cx).progress.is_some();
        let entry = dialog.clone();
        Modal::new("backup", t(cx, "schemaChange.backupTitle"))
            .size(modal::Size::Sm)
            .closable(!busy)
            .build(modal_dialog, dialog.clone(), window, cx)
            .keyboard(!busy)
            .overlay_closable(!busy)
            .on_ok(move |_, window, cx| {
                entry.update(cx, |dialog, cx| dialog.save(window, cx));
                false
            })
    });
}

#[cfg(test)]
mod tests {
    use barsql_core::{ConnectionConfig, DriverType, ObjectKind, ObjectRef};
    use barsql_sql::alter::ConstraintKind;

    use super::{Change, Options};

    fn object(kind: ObjectKind) -> ObjectRef {
        ObjectRef { schema: "main".into(), name: "thing".into(), kind, table: "t".into(), args: String::new() }
    }

    #[test]
    fn the_menus_offer_only_what_the_engine_can_do() {
        let lite = DriverType::Sqlite;
        let view = Change::RenameTable { schema: "main".into(), table: "v".into(), kind: ObjectKind::View };
        assert!(!view.supported(&lite) && view.supported(&DriverType::Postgres));
        let constraint =
            Change::DropObject { object: object(ObjectKind::Constraint), constraint: ConstraintKind::Check };
        assert!(!constraint.supported(&lite) && constraint.supported(&DriverType::MySql));
        let index = Change::DropObject { object: object(ObjectKind::Index), constraint: ConstraintKind::Other };
        assert!(index.supported(&lite));
        let truncate = Change::Truncate { schema: "main".into(), table: "t".into() };
        assert_eq!(truncate.sql(&lite, "", Options::default()).as_deref(), Some(r#"DELETE FROM "t""#));
    }

    #[test]
    fn a_database_rename_or_drop_closes_its_pool_first() {
        let server = ConnectionConfig {
            id: "server".into(),
            driver: DriverType::Postgres,
            database: "forum".into(),
            show_all_databases: true,
            ..Default::default()
        };
        let rename = Change::RenameDatabase { database: "sales".into() };
        let drop = Change::DropDatabase { database: "sales".into() };
        assert!(rename.supported(&DriverType::ClickHouse) && !rename.supported(&DriverType::MySql));
        assert!(Change::CreateDatabase.supported(&DriverType::MySql) && !Change::CreateDatabase.supported(&lite()));
        assert_eq!(rename.closes(&server).as_deref(), Some("server/sales"));
        assert_eq!(drop.closes(&server).as_deref(), Some("server/sales"));
        assert_eq!(Change::CreateDatabase.closes(&server), None);
        assert!(drop.destroys() && !drop.takes_options(), "red, without Cascade");
        assert!(!Change::CreateDatabase.destroys() && !rename.destroys());
    }

    fn lite() -> DriverType {
        DriverType::Sqlite
    }
}
