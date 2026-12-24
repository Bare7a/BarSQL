use std::path::Path;
use std::rc::Rc;

use barsql_app::path_defaults;
use barsql_core::capabilities::{DefaultSchema, Location};
use barsql_core::config::path_parts;
use barsql_core::conn_url::{UrlParts, connection_url, parse_connection_url};
use barsql_core::{
    ConfigError, ConnectionConfig, DriverType, ExtensionFailure, ExtensionFile, ExtensionsConfig, SshConfig,
};
use barsql_db::sqlite::default_entry_point;
use gpui_kit::assets::IconName as Lucide;
use gpui_kit::component::button::{Button, ButtonVariants};
use gpui_kit::component::input::{Input, InputState, Paste};
use gpui_kit::component::menu::{DropdownMenu, PopupMenu, PopupMenuItem};
use gpui_kit::component::tooltip::Tooltip;
use gpui_kit::component::{ActiveTheme, Disableable, Icon, Side, Sizable, WindowExt, h_flex, v_flex};
use gpui_kit::prelude::FluentBuilder as _;
use gpui_kit::*;

use crate::assets::engine_icon;
use crate::connections_panel::parse_color;
use crate::file_dialogs;
use crate::form::{self, LargeButton as _, SelectMenu, ToolButton};
use crate::i18n::{t, t_with};
use crate::modal::{self, Modal};
use crate::schema;
use crate::state;
use crate::toast;
use crate::tokens::{ICON_SM, ICON_XS, RADIUS, TEXT_BASE, TEXT_SM, TEXT_XS};

pub const DEFAULT_COLOR: &str = "#3b82f6";
// 500px. 480px fits two rows of 15 swatches with 2px to spare, and device-pixel rounding eats that at some zooms
// and display scales, like 125% at the default zoom.
const WIDTH: f32 = 38.462;
const DEFAULT_SSH_PORT: i64 = 22;
// Tailwind 500, then 700.
const COLORS: [&str; 30] = [
    "#ef4444", "#f97316", "#f59e0b", "#eab308", "#84cc16", "#22c55e", "#14b8a6", "#06b6d4", "#0ea5e9", "#3b82f6",
    "#6366f1", "#8b5cf6", "#a855f7", "#ec4899", "#64748b", "#b91c1c", "#c2410c", "#b45309", "#a16207", "#4d7c0f",
    "#15803d", "#0f766e", "#0e7490", "#0369a1", "#1d4ed8", "#4338ca", "#6d28d9", "#7e22ce", "#be185d", "#334155",
];

type OnSaved = Rc<dyn Fn(ConnectionConfig, &mut Window, &mut App)>;

pub fn new_connection() -> ConnectionConfig {
    ConnectionConfig {
        driver: DriverType::Sqlite,
        color: DEFAULT_COLOR.into(),
        host: "localhost".into(),
        port: 5432,
        username: "postgres".into(),
        ssl_mode: "disable".into(),
        schema: "public".into(),
        ..Default::default()
    }
}

// Locale keys for the copy that differs by driver.
struct DriverCopy {
    label: &'static str,
    database_placeholder: &'static str,
    database_hint: &'static str,
    schema_label: &'static str,
    schema_hint: Option<&'static str>,
}

const SCHEMA_COPY: DriverCopy = DriverCopy {
    label: "",
    database_placeholder: "connection.databasePlaceholder",
    database_hint: "connection.databaseHint",
    schema_label: "connection.defaultSchema",
    schema_hint: None,
};

// MySQL's schema is its database, so the field picks the database to browse.
const DATABASE_COPY: DriverCopy = DriverCopy {
    label: "",
    database_placeholder: "connection.databasePlaceholderMysql",
    database_hint: "connection.databaseHintMysql",
    schema_label: "connection.defaultSchemaMysql",
    schema_hint: Some("connection.defaultSchemaMysqlHint"),
};

fn copy(driver: &DriverType) -> DriverCopy {
    match driver {
        DriverType::Sqlite => DriverCopy { label: "connection.sqlite", ..SCHEMA_COPY },
        DriverType::Postgres => DriverCopy { label: "connection.postgres", ..SCHEMA_COPY },
        DriverType::MySql => DriverCopy { label: "connection.mysql", ..DATABASE_COPY },
        DriverType::Turso => DriverCopy { label: "connection.turso", ..SCHEMA_COPY },
        DriverType::ClickHouse => DriverCopy {
            label: "connection.clickhouse",
            database_placeholder: "connection.databasePlaceholderClickHouse",
            database_hint: "connection.databaseHintClickHouse",
            ..DATABASE_COPY
        },
        DriverType::SqlServer => DriverCopy {
            label: "connection.sqlserver",
            database_placeholder: "connection.databasePlaceholderSqlServer",
            database_hint: "connection.databaseHintSqlServer",
            ..SCHEMA_COPY
        },
        DriverType::Other(_) | DriverType::Unset => SCHEMA_COPY,
    }
}

// The engine's name, as the type picker shows it.
pub fn engine_name(driver: &DriverType, cx: &App) -> SharedString {
    match copy(driver).label {
        "" => driver.as_str().to_string().into(),
        label => t(cx, label),
    }
}

fn default_port(driver: &DriverType) -> i64 {
    driver.capabilities().default_port.map_or(5432, i64::from)
}

// What an empty default schema means for the driver.
fn default_schema(driver: &DriverType, database: &str) -> String {
    match driver.capabilities().default_schema {
        DefaultSchema::Named(name) => name.into(),
        DefaultSchema::Database => database.into(),
    }
}

// The plain and TLS ports of a server that serves them apart, like ClickHouse's 8123 and 8443.
fn tls_ports(driver: &DriverType) -> Option<(i64, i64)> {
    match driver {
        DriverType::ClickHouse => Some((8123, 8443)),
        DriverType::Sqlite
        | DriverType::Postgres
        | DriverType::MySql
        | DriverType::Turso
        | DriverType::SqlServer
        | DriverType::Other(_)
        | DriverType::Unset => None,
    }
}

// SQL Server always has a certificate, a self-made one if no other, so it encrypts from the start.
fn default_tls(driver: &DriverType) -> &'static str {
    match driver {
        DriverType::SqlServer => "require",
        DriverType::Sqlite
        | DriverType::Postgres
        | DriverType::MySql
        | DriverType::Turso
        | DriverType::ClickHouse
        | DriverType::Other(_)
        | DriverType::Unset => "disable",
    }
}

fn ssl_label(mode: &str) -> &'static str {
    match mode {
        "disable" => "connection.sslDisable",
        "verify-full" => "connection.sslVerifyFull",
        "strict" => "connection.sslStrict",
        _ => "connection.sslRequire",
    }
}

// Leading digits only. Zero or no digits gives the fallback.
fn parse_port(value: &str, fallback: i64) -> i64 {
    let digits: String = value.trim().chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<i64>().ok().filter(|port| *port != 0).unwrap_or(fallback)
}

fn config_problem(config: &ConnectionConfig, cx: &App) -> Option<SharedString> {
    let mut config = config.clone();
    config.normalize();
    Some(match config.check().err()? {
        ConfigError::UnsupportedDriver(driver) => {
            t_with(cx, "connection.driverUnsupported", &[("driver", driver.as_str())])
        }
        ConfigError::NotInThisBuild(driver) => {
            t_with(cx, "connection.driverNotInBuild", &[("driver", &t(cx, copy(&driver).label))])
        }
        ConfigError::FilePathRequired => t(cx, "connection.fileRequired"),
        ConfigError::UrlRequired => t(cx, "connection.urlRequired"),
        ConfigError::UrlScheme => t(cx, "connection.urlScheme"),
        ConfigError::HostRequired => t(cx, "connection.hostRequired"),
        ConfigError::DatabaseRequired(_) => t(cx, "connection.dbRequired"),
        ConfigError::UsernameRequired => t(cx, "connection.usernameRequired"),
        ConfigError::SshHostRequired => t(cx, "connection.sshHostRequired"),
        ConfigError::SshUsernameRequired => t(cx, "connection.sshUsernameRequired"),
        ConfigError::SshPortRange => t(cx, "connection.sshPortRange"),
        ConfigError::SshKeyRequired => t(cx, "connection.sshKeyRequired"),
        ConfigError::SshAuthMethod(method) => t_with(cx, "connection.sshAuthUnsupported", &[("method", &method)]),
    })
}

// Fields left over from another engine, secrets among them, aren't saved.
fn drop_hidden_fields(config: &mut ConnectionConfig) {
    let caps = config.driver.capabilities();
    if caps.location != Location::LocalFile {
        config.file_path.clear();
    }
    if caps.location != Location::Url {
        config.url.clear();
        config.auth_token.clear();
    }
    if caps.location != Location::Network {
        for field in [&mut config.host, &mut config.database, &mut config.username, &mut config.password] {
            field.clear();
        }
    }
    if !caps.ssh_tunnel {
        config.ssh = SshConfig::default();
    }
    if !caps.extensions {
        config.extensions = ExtensionsConfig::default();
    }
}

fn input(
    value: String,
    placeholder: SharedString,
    masked: bool,
    window: &mut Window,
    cx: &mut Context<ConnectionForm>,
) -> Entity<InputState> {
    cx.new(|cx| InputState::new(window, cx).default_value(value).placeholder(placeholder).masked(masked))
}

struct Fields {
    name: Entity<InputState>,
    file_path: Entity<InputState>,
    host: Entity<InputState>,
    port: Entity<InputState>,
    database: Entity<InputState>,
    username: Entity<InputState>,
    password: Entity<InputState>,
    schema: Entity<InputState>,
    url: Entity<InputState>,
    auth_token: Entity<InputState>,
    instance: Entity<InputState>,
    ssh_host: Entity<InputState>,
    ssh_port: Entity<InputState>,
    ssh_username: Entity<InputState>,
    ssh_password: Entity<InputState>,
    ssh_key_path: Entity<InputState>,
    ssh_passphrase: Entity<InputState>,
    ssh_known_hosts: Entity<InputState>,
}

struct Extension {
    file: ExtensionFile,
    entry_point: Entity<InputState>,
    entry_point_open: bool,
}

impl Extension {
    fn new(file: ExtensionFile, window: &mut Window, cx: &mut Context<ConnectionForm>) -> Self {
        let default = default_entry_point(Path::new(&file.path));
        let entry_point = input(file.entry_point.clone(), default.into(), false, window, cx);
        Self { file, entry_point, entry_point_open: false }
    }

    fn config(&self, cx: &App) -> ExtensionFile {
        ExtensionFile { entry_point: ConnectionForm::value(&self.entry_point, cx), ..self.file.clone() }
    }
}

pub struct ConnectionForm {
    // Keeps the id, folder and unknown fields for the save.
    original: ConnectionConfig,
    driver: DriverType,
    show_all_databases: bool,
    read_only: bool,
    confirm_changes: bool,
    mcp: bool,
    mcp_changes: bool,
    color: String,
    ssl_mode: String,
    ssh_enabled: bool,
    ssh_auth: String,
    ignore_host_key: bool,
    extensions_enabled: bool,
    extensions: Vec<Extension>,
    // The row the last Test couldn't load, and why.
    failed_extension: Option<(usize, SharedString)>,
    fields: Fields,
    error: Option<SharedString>,
    testing: bool,
    saving: bool,
    // Last listed databases and the server they came from.
    databases: Option<(String, Vec<String>)>,
    on_saved: OnSaved,
}

impl ConnectionForm {
    fn new(config: ConnectionConfig, on_saved: OnSaved, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let paths = path_defaults();
        let file_placeholder =
            if cfg!(windows) { "connection.filePlaceholderWindows" } else { "connection.filePlaceholderUnix" };
        let port = if config.port == 0 { default_port(&config.driver) } else { config.port };
        let schema = if config.schema.is_empty() {
            default_schema(&config.driver, &config.database)
        } else {
            config.schema.clone()
        };
        let ssh = &config.ssh;
        let ssh_port = if ssh.port == 0 { DEFAULT_SSH_PORT } else { ssh.port };
        let fields = Fields {
            name: input(config.name.clone(), t(cx, "connection.namePlaceholder"), false, window, cx),
            file_path: input(config.file_path.clone(), t(cx, file_placeholder), false, window, cx),
            host: input(config.host.clone(), SharedString::default(), false, window, cx),
            port: input(port.to_string(), SharedString::default(), false, window, cx),
            database: input(
                config.database.clone(),
                t(cx, copy(&config.driver).database_placeholder),
                false,
                window,
                cx,
            ),
            username: input(config.username.clone(), SharedString::default(), false, window, cx),
            password: input(config.password.clone(), SharedString::default(), true, window, cx),
            schema: input(schema, SharedString::default(), false, window, cx),
            url: input(config.url.clone(), t(cx, "connection.urlPlaceholder"), false, window, cx),
            auth_token: input(config.auth_token.clone(), t(cx, "connection.authTokenPlaceholder"), true, window, cx),
            instance: input(config.instance.clone(), t(cx, "connection.instancePlaceholder"), false, window, cx),
            ssh_host: input(ssh.host.clone(), t(cx, "connection.sshHostPlaceholder"), false, window, cx),
            ssh_port: input(ssh_port.to_string(), SharedString::default(), false, window, cx),
            ssh_username: input(ssh.username.clone(), SharedString::default(), false, window, cx),
            ssh_password: input(ssh.password.clone(), SharedString::default(), true, window, cx),
            ssh_key_path: input(ssh.key_path.clone(), paths.ssh_key.clone().into(), false, window, cx),
            ssh_passphrase: input(
                ssh.passphrase.clone(),
                t(cx, "connection.sshPassphrasePlaceholder"),
                true,
                window,
                cx,
            ),
            ssh_known_hosts: input(ssh.known_hosts.clone(), paths.ssh_known_hosts.into(), false, window, cx),
        };
        let extensions: Vec<Extension> =
            config.extensions.files.iter().map(|file| Extension::new(file.clone(), window, cx)).collect();
        Self {
            driver: config.driver.clone(),
            show_all_databases: config.show_all_databases,
            read_only: config.read_only,
            confirm_changes: config.confirm_changes,
            mcp: config.mcp,
            mcp_changes: config.mcp_changes,
            color: if config.color.is_empty() { DEFAULT_COLOR.into() } else { config.color.clone() },
            ssl_mode: if config.ssl_mode.is_empty() {
                default_tls(&config.driver).into()
            } else {
                config.ssl_mode.clone()
            },
            ssh_enabled: ssh.enabled,
            ssh_auth: if ssh.auth.is_empty() { "key".into() } else { ssh.auth.clone() },
            ignore_host_key: ssh.ignore_host_key,
            extensions_enabled: config.extensions.enabled,
            extensions,
            failed_extension: None,
            original: config,
            fields,
            error: None,
            testing: false,
            saving: false,
            databases: None,
            on_saved,
        }
    }

    fn paste_url(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        match clipboard_url(cx) {
            Some(parts) => self.fill_from_url(parts, window, cx),
            None => toast::error(t(cx, "connection.clipboardNotUrl"), cx),
        }
    }

    // Name has focus when the dialog opens, so a URL pasted there fills the form. Other text pastes as usual.
    fn paste_into_name(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        let Some(parts) = clipboard_url(cx) else { return };
        cx.stop_propagation();
        self.fill_from_url(parts, window, cx);
    }

    // Another server or login keeps nothing the URL leaves out: not the old password, token, port, instance or TLS.
    fn fill_from_url(&mut self, parts: UrlParts, window: &mut Window, cx: &mut Context<Self>) {
        let other_server = parts.other_server(&self.config(cx));
        let tls_given = parts.ssl_mode.is_some();
        if parts.driver != self.driver {
            self.set_driver(parts.driver.clone(), window, cx);
        } else if other_server && self.driver.capabilities().location == Location::Network {
            Self::set(&self.fields.port, &default_port(&self.driver).to_string(), window, cx);
        }
        if other_server {
            for field in [&self.fields.password, &self.fields.auth_token, &self.fields.instance] {
                Self::set(field, "", window, cx);
            }
        }
        let name = parts.name();
        let port_given = parts.port.is_some();
        let database = parts.database.clone();
        let mut config = self.config(cx);
        parts.apply(&mut config);
        let f = &self.fields;
        for (field, value) in [
            (&f.host, &config.host),
            (&f.username, &config.username),
            (&f.password, &config.password),
            (&f.instance, &config.instance),
            (&f.file_path, &config.file_path),
            (&f.url, &config.url),
            (&f.auth_token, &config.auth_token),
        ] {
            Self::set(field, value, window, cx);
        }
        Self::set(&f.port, &config.port.to_string(), window, cx);
        if let Some(database) = database {
            self.pick_database(&database, window, cx);
        }
        let caps = self.driver.capabilities();
        let mode = if tls_given && caps.tls_modes.contains(&config.ssl_mode.as_str()) {
            config.ssl_mode
        } else if other_server && caps.location == Location::Network {
            default_tls(&self.driver).into()
        } else {
            self.ssl_mode.clone()
        };
        match port_given {
            true => self.ssl_mode = mode,
            false => self.set_ssl_mode(mode, window, cx),
        }
        if let Some(name) = name
            && Self::value(&self.fields.name, cx).trim().is_empty()
        {
            Self::set(&self.fields.name, &name, window, cx);
        }
        cx.notify();
    }

    // A port left at the default follows TLS on and off.
    fn set_ssl_mode(&mut self, mode: String, window: &mut Window, cx: &mut Context<Self>) {
        self.ssl_mode = mode;
        if let Some((plain, tls)) = tls_ports(&self.driver) {
            let (from, to) = if self.ssl_mode == "disable" { (tls, plain) } else { (plain, tls) };
            if Self::value(&self.fields.port, cx) == from.to_string() {
                Self::set(&self.fields.port, &to.to_string(), window, cx);
            }
        }
    }

    fn copy_url(&self, cx: &mut Context<Self>) {
        if let Some(url) = connection_url(&self.config(cx)) {
            cx.write_to_clipboard(ClipboardItem::new_string(url));
            toast::success(t(cx, "toast.copiedClipboard"), cx);
        }
    }

    fn value(state: &Entity<InputState>, cx: &App) -> String {
        state.read(cx).value().to_string()
    }

    fn set(state: &Entity<InputState>, value: &str, window: &mut Window, cx: &mut App) {
        let value = value.to_string();
        state.update(cx, |state, cx| state.set_value(value, window, cx));
    }

    pub(crate) fn set_driver(&mut self, driver: DriverType, window: &mut Window, cx: &mut Context<Self>) {
        let caps = driver.capabilities();
        match caps.location {
            Location::Network => {
                Self::set(&self.fields.port, &default_port(&driver).to_string(), window, cx);
                Self::set(&self.fields.username, caps.default_user, window, cx);
                Self::set(&self.fields.schema, &default_schema(&driver, ""), window, cx);
                self.ssl_mode = default_tls(&driver).into();
            }
            // A URL server is usually reached over https with a real certificate.
            Location::Url => self.ssl_mode = "verify-full".into(),
            Location::LocalFile => {}
        }
        let placeholder = t(cx, copy(&driver).database_placeholder);
        self.fields.database.update(cx, |state, cx| state.set_placeholder(placeholder, window, cx));
        self.driver = driver;
        cx.notify();
    }

    // Raw form values, which is what Test sends.
    fn config(&self, cx: &App) -> ConnectionConfig {
        let f = &self.fields;
        let value = |state: &Entity<InputState>| Self::value(state, cx);
        ConnectionConfig {
            name: value(&f.name),
            driver: self.driver.clone(),
            color: self.color.clone(),
            file_path: value(&f.file_path),
            host: value(&f.host),
            port: parse_port(&value(&f.port), default_port(&self.driver)),
            database: value(&f.database),
            username: value(&f.username),
            password: value(&f.password),
            url: value(&f.url),
            auth_token: value(&f.auth_token),
            // A field only SQL Server shows.
            instance: if self.driver == DriverType::SqlServer { value(&f.instance) } else { String::new() },
            ssl_mode: self.ssl_mode.clone(),
            schema: value(&f.schema),
            show_all_databases: self.show_all_databases && self.driver.capabilities().all_databases,
            read_only: self.read_only,
            confirm_changes: self.confirm_changes,
            mcp: self.mcp,
            mcp_changes: self.mcp && self.mcp_changes && !self.read_only,
            ssh: SshConfig {
                enabled: self.ssh_enabled,
                host: value(&f.ssh_host),
                port: parse_port(&value(&f.ssh_port), DEFAULT_SSH_PORT),
                username: value(&f.ssh_username),
                auth: self.ssh_auth.clone(),
                password: value(&f.ssh_password),
                key_path: value(&f.ssh_key_path),
                passphrase: value(&f.ssh_passphrase),
                known_hosts: value(&f.ssh_known_hosts),
                ignore_host_key: self.ignore_host_key,
                ..self.original.ssh.clone()
            },
            extensions: ExtensionsConfig {
                enabled: self.extensions_enabled,
                files: self.extensions.iter().map(|extension| extension.config(cx)).collect(),
                ..self.original.extensions.clone()
            },
            ..self.original.clone()
        }
    }

    // Blanks the fields that don't pick a server, so editing them keeps the cached database list.
    fn server_key(&self, cx: &App) -> String {
        ConnectionConfig {
            name: String::new(),
            color: String::new(),
            database: String::new(),
            schema: String::new(),
            read_only: false,
            confirm_changes: false,
            ..self.config(cx)
        }
        .fingerprint()
    }

    // MySQL's browse database follows the database field while the two are equal.
    fn pick_database(&mut self, name: &str, window: &mut Window, cx: &mut Context<Self>) {
        let previous = Self::value(&self.fields.database, cx);
        Self::set(&self.fields.database, name, window, cx);
        let browses_database = self.driver.capabilities().default_schema == DefaultSchema::Database;
        if browses_database && Self::value(&self.fields.schema, cx) == previous {
            Self::set(&self.fields.schema, name, window, cx);
        }
        cx.notify();
    }

    // Lists databases with the credentials as entered when the menu opens. A failure closes the menu with a toast.
    fn database_picker(&self, cx: &mut Context<Self>) -> impl IntoElement + use<> {
        let form = cx.entity().downgrade();
        form::filter_button("conn-database-list", Icon::new(Lucide::Database))
            .debug_selector(|| "conn-database-list".into())
            .tooltip(t(cx, "connection.showDatabases"))
            .dropdown_menu_with_anchor(Anchor::TopRight, move |menu, window, cx| {
                let Some(form) = form.upgrade() else { return menu };
                let key = form.read(cx).server_key(cx);
                let cached =
                    form.read(cx).databases.as_ref().filter(|(server, _)| *server == key).map(|(_, l)| l.clone());
                if let Some(databases) = cached {
                    return database_items(menu, &databases, &form, cx);
                }
                let bar = state::bar(cx);
                let config = form.read(cx).config(cx);
                let task = state::spawn(cx, async move { bar.list_databases(config).await });
                let form = form.downgrade();
                cx.spawn_in(window, async move |menu, cx| {
                    let result = task.await;
                    menu.update_in(cx, |menu, window, cx| match result {
                        Some(Ok(databases)) => {
                            let Some(form) = form.upgrade() else { return };
                            form.update(cx, |form, _| form.databases = Some((key, databases.clone())));
                            menu.rebuild(window, cx, |menu, _, cx| database_items(menu, &databases, &form, cx));
                        }
                        Some(Err(error)) => {
                            toast::error_in(t(cx, "connection.databasesFailed"), error.message, cx);
                            cx.emit(DismissEvent);
                        }
                        None => {}
                    })
                    .ok();
                })
                .detach();
                menu.item(PopupMenuItem::new(t(cx, "connection.loadingDatabases")).disabled(true))
            })
    }

    fn test(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let config = self.config(cx);
        if let Some(problem) = config_problem(&config, cx) {
            toast::error(problem, cx);
            return;
        }
        self.testing = true;
        let bar = state::bar(cx);
        let task = state::spawn(cx, async move { bar.test_connection(config).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update(cx, |this, cx| {
                this.testing = false;
                let Some(result) = result else { return };
                this.mark_failed(result.as_ref().err().and_then(|error| error.extension.as_ref()));
                match result {
                    Ok(()) => toast::success(t(cx, "toast.connectionSuccess"), cx),
                    Err(error) => toast::error(error.message, cx),
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn busy(&self) -> bool {
        self.testing || self.saving
    }

    fn save(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.busy() {
            return;
        }
        let mut config = self.config(cx);
        drop_hidden_fields(&mut config);
        let problem = match config.name.trim().is_empty() {
            true => Some(t(cx, "connection.nameRequired")),
            false => config_problem(&config, cx),
        };
        if let Some(problem) = problem {
            self.error = Some(problem);
            cx.notify();
            return;
        }
        self.error = None;
        self.saving = true;
        config.database = config.database.trim().to_string();
        config.host = config.host.trim().to_string();
        config.schema = match config.driver.capabilities().location {
            Location::Network => Some(config.schema.trim())
                .filter(|s| !s.is_empty())
                .map_or_else(|| default_schema(&config.driver, &config.database), str::to_string),
            Location::LocalFile | Location::Url => String::new(),
        };
        let bar = state::bar(cx);
        let task = state::spawn(cx, async move { bar.save_connection(config).await });
        cx.spawn_in(window, async move |this, cx| {
            let result = task.await;
            let _ = this.update_in(cx, |this, window, cx| {
                this.saving = false;
                match result {
                    Some(Ok(saved)) => {
                        // That save closed the connection, so the schemas read through it load again.
                        if !this.original.id.is_empty() && !this.original.connects_like(&saved) {
                            let loaded = schema::loaded_family(&saved.id, cx);
                            schema::forget_family(&saved.id, cx);
                            for id in loaded {
                                schema::reload(&id, saved.driver.clone(), cx);
                            }
                        }
                        window.close_dialog(cx);
                        (this.on_saved.clone())(saved, window, cx);
                    }
                    Some(Err(error)) => this.error = Some(error.message.into()),
                    None => {}
                }
                cx.notify();
            });
        })
        .detach();
        cx.notify();
    }

    fn browse(&mut self, target: Browse, window: &mut Window, cx: &mut Context<Self>) {
        let pick = match target {
            Browse::Sqlite => file_dialogs::pick_sqlite_file(cx),
            Browse::SshKey => file_dialogs::pick_ssh_file(&t(cx, "dialog.pickSshKey"), cx),
            Browse::KnownHosts => file_dialogs::pick_ssh_file(&t(cx, "dialog.pickKnownHosts"), cx),
        };
        cx.spawn_in(window, async move |this, cx| {
            let Some(path) = pick.await else { return };
            let _ = this.update_in(cx, |this, window, cx| {
                let Some(path) = file_dialogs::path_text(&path, cx) else { return };
                match target {
                    Browse::Sqlite => {
                        Self::set(&this.fields.file_path, &path, window, cx);
                        if Self::value(&this.fields.name, cx).is_empty() {
                            let name = path.rsplit(['/', '\\']).next().filter(|n| !n.is_empty()).unwrap_or("SQLite");
                            Self::set(&this.fields.name, name, window, cx);
                        }
                    }
                    Browse::SshKey => Self::set(&this.fields.ssh_key_path, &path, window, cx),
                    Browse::KnownHosts => Self::set(&this.fields.ssh_known_hosts, &path, window, cx),
                }
            });
        })
        .detach();
    }

    fn select(
        &self,
        id: &'static str,
        current: SharedString,
        options: Vec<(SharedString, SharedString, Option<Icon>)>,
        pick: fn(&mut Self, SharedString, &mut Window, &mut Context<Self>),
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let this = cx.entity().downgrade();
        let chosen = options.iter().find(|(value, ..)| *value == current);
        let label = chosen.map_or(current.clone(), |(_, label, _)| label.clone());
        let button = match chosen.and_then(|(.., icon)| icon.clone()) {
            Some(icon) => form::select_with_icon(id, icon, label, cx),
            None => form::select(id, label, cx),
        };
        let icons = options.iter().any(|(.., icon)| icon.is_some());
        button
            .debug_selector(move || id.into())
            .select_menu(window, cx, move |mut menu, _, _| {
                // Icons take the left, so the check mark moves right.
                if icons {
                    menu = menu.check_side(Side::Right);
                }
                for (value, label, icon) in &options {
                    let (this, picked) = (this.clone(), value.clone());
                    let item =
                        PopupMenuItem::new(label.clone()).checked(*value == current).on_click(move |_, window, cx| {
                            let _ = this.update(cx, |form, cx| pick(form, picked.clone(), window, cx));
                        });
                    menu = menu.item(match icon {
                        Some(icon) => item.icon(icon.clone()),
                        None => item,
                    });
                }
                menu
            })
            .into_any_element()
    }

    fn toggle(
        &self,
        id: &'static str,
        checked: bool,
        label: &str,
        hint: &str,
        flip: fn(&mut Self),
        cx: &mut Context<Self>,
    ) -> Div {
        v_flex()
            .child(
                form::checkbox(id, checked, t(cx, label), false, cx)
                    .debug_selector(move || id.into())
                    .on_click(cx.listener(move |form, _, _, cx| {
                        flip(form);
                        cx.notify();
                    }))
                    .test_support(),
            )
            .child(form::hint(t(cx, hint), cx).pl(rems(2.)))
    }

    fn browse_row(
        &self,
        input: &Entity<InputState>,
        id: &'static str,
        target: Browse,
        window: &Window,
        cx: &mut Context<Self>,
    ) -> Div {
        h_flex().gap(rems(0.615)).child(form::input(input, window, cx).flex_1()).child(
            form::field_button(id)
                .debug_selector(move || id.into())
                .label(t(cx, "common.browse"))
                .on_click(cx.listener(move |form, _, window, cx| form.browse(target, window, cx))),
        )
    }
}

fn database_items(mut menu: PopupMenu, databases: &[String], form: &Entity<ConnectionForm>, cx: &App) -> PopupMenu {
    if databases.is_empty() {
        return menu.item(PopupMenuItem::new(t(cx, "connection.noDatabases")).disabled(true));
    }
    let current = ConnectionForm::value(&form.read(cx).fields.database, cx);
    for name in databases {
        let (form, pick) = (form.downgrade(), name.clone());
        menu = menu.item(PopupMenuItem::new(name.clone()).checked(*name == current).on_click(move |_, window, cx| {
            let _ = form.update(cx, |form, cx| form.pick_database(&pick, window, cx));
        }));
    }
    menu.scrollable(true)
}

#[cfg(test)]
impl ConnectionForm {
    pub(crate) fn editing_id(&self) -> &str {
        &self.original.id
    }
}

// Last opened dialog, for the scenario tests and the demo video.
#[cfg(any(all(test, feature = "e2e"), feature = "snapshot"))]
pub(crate) struct Opened(pub WeakEntity<ConnectionForm>);

#[cfg(any(all(test, feature = "e2e"), feature = "snapshot"))]
impl Global for Opened {}

#[cfg(any(all(test, feature = "e2e"), feature = "snapshot"))]
impl ConnectionForm {
    pub(crate) fn databases(&self) -> Option<&[String]> {
        self.databases.as_ref().map(|(_, databases)| databases.as_slice())
    }

    pub(crate) fn database(&self, cx: &App) -> String {
        Self::value(&self.fields.database, cx)
    }
}

#[derive(Clone, Copy)]
enum Browse {
    Sqlite,
    SshKey,
    KnownHosts,
}

fn clipboard_url(cx: &App) -> Option<UrlParts> {
    cx.read_from_clipboard().and_then(|item| item.text()).and_then(|text| parse_connection_url(&text))
}

// A selector for scenario tests and a scope for test lookups.
fn labelled(selector: &'static str, input: Input) -> Stateful<Div> {
    div().id(selector).debug_selector(move || selector.into()).child(input)
}

impl Render for ConnectionForm {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let driver_select = self.driver_select(window, cx);
        let behaviour = self.behaviour_section(cx);
        let mut body = modal::body()
            .child(
                form::group(
                    t(cx, "connection.name"),
                    labelled("conn-name", form::input(&self.fields.name, window, cx)),
                    cx,
                )
                .capture_action(cx.listener(Self::paste_into_name)),
            )
            .child(form::group(t(cx, "connection.driver"), driver_select, cx));
        body = match self.driver.capabilities().location {
            Location::LocalFile => self.file_fields(body, window, cx),
            Location::Url => self.url_fields(body, window, cx),
            _ => self.server_fields(body, window, cx),
        };
        let body = body
            .child(behaviour)
            .child(self.mcp_section(cx))
            .children(self.error.clone().map(|error| form::error(error, cx)));
        modal::scroll_content().child(modal::scroll_body(body)).child(self.footer(cx))
    }
}

impl ConnectionForm {
    fn driver_select(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let drivers = DriverType::KNOWN
            .iter()
            .filter(|d| d.is_supported())
            .map(|d| (d.as_str().to_string().into(), t(cx, copy(d).label), Some(engine_icon(d))))
            .collect();
        self.select(
            "conn-driver",
            self.driver.to_string().into(),
            drivers,
            |form, value, window, cx| form.set_driver(DriverType::parse(&value), window, cx),
            window,
            cx,
        )
    }

    fn behaviour_section(&self, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme().clone();
        let swatches = h_flex().flex_wrap().gap(rems(0.462)).children(COLORS.iter().map(|color| {
            let selected = self.color == *color;
            let value = color.to_string();
            div()
                .id(SharedString::from(format!("swatch-{color}")))
                .debug_selector(|| format!("swatch-{color}"))
                .size(rems(1.846))
                .rounded_full()
                .cursor_pointer()
                .bg(parse_color(color).unwrap_or(theme.primary))
                .border_2()
                .border_color(if selected { theme.background } else { transparent_black() })
                .when(selected, |el| {
                    el.shadow(vec![BoxShadow {
                        color: theme.primary,
                        offset: point(px(0.), px(0.)),
                        blur_radius: px(0.),
                        spread_radius: px(2.),
                        inset: false,
                    }])
                })
                .on_click(cx.listener(move |form, _, _, cx| {
                    form.color = value.clone();
                    cx.notify();
                }))
        }));
        let read_only = self.toggle(
            "conn-read-only",
            self.read_only,
            "connection.readOnly",
            "connection.readOnlyHint",
            |form| form.read_only = !form.read_only,
            cx,
        );
        let confirm_changes = self.toggle(
            "conn-confirm-changes",
            self.confirm_changes,
            "connection.confirmChanges",
            "connection.confirmChangesHint",
            |form| form.confirm_changes = !form.confirm_changes,
            cx,
        );
        form::section(cx).child(read_only).child(confirm_changes).child(form::group(
            t(cx, "connection.tabColor"),
            swatches,
            cx,
        ))
    }

    fn file_fields(&self, body: Div, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let file_row = self.browse_row(&self.fields.file_path, "browse-sqlite", Browse::Sqlite, window, cx);
        let body = body.child(form::group(t(cx, "connection.file"), file_row, cx));
        match self.driver.capabilities().extensions {
            true => body.child(self.extensions_section(window, cx)),
            false => body,
        }
    }

    fn url_fields(&self, body: Div, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let f = &self.fields;
        body.child(form::group(t(cx, "connection.url"), labelled("conn-url", form::input(&f.url, window, cx)), cx))
            .child(
                form::group(
                    t(cx, "connection.authToken"),
                    labelled("conn-auth-token", form::input(&f.auth_token, window, cx).mask_toggle()),
                    cx,
                )
                .child(form::hint(t(cx, "connection.authTokenHint"), cx)),
            )
            .child(form::group(t(cx, "connection.sslMode"), self.ssl_select(window, cx), cx))
            .child(self.ssh_section(window, cx))
            .child(form::hint(t(cx, "connection.sshUrlHint"), cx))
    }

    fn server_fields(&self, body: Div, window: &mut Window, cx: &mut Context<Self>) -> Div {
        let f = &self.fields;
        let driver_copy = copy(&self.driver);
        let ssl_select = self.ssl_select(window, cx);
        let database_hint = driver_copy.database_hint;
        let all_databases = self.driver.capabilities().all_databases.then(|| {
            self.toggle(
                "conn-all-databases",
                self.show_all_databases,
                "connection.showAllDatabases",
                "connection.showAllDatabasesHint",
                |form| form.show_all_databases = !form.show_all_databases,
                cx,
            )
        });
        let database_label = match all_databases.is_some() && self.show_all_databases {
            true => "connection.defaultDatabase",
            false => "connection.databaseName",
        };
        let schema_label = driver_copy.schema_label;
        body.child(form::row(
            form::group(t(cx, "connection.host"), labelled("conn-host", form::input(&f.host, window, cx)), cx),
            form::group(t(cx, "connection.port"), labelled("conn-port", form::input(&f.port, window, cx)), cx),
        ))
        .when(self.driver == DriverType::SqlServer, |el| {
            el.child(
                form::group(
                    t(cx, "connection.instance"),
                    labelled("conn-instance", form::input(&f.instance, window, cx)),
                    cx,
                )
                .child(form::hint(t(cx, "connection.instanceHint"), cx)),
            )
        })
        .child(
            form::group(
                t(cx, database_label),
                h_flex()
                    .gap(rems(0.615))
                    .child(labelled("conn-database", form::input(&f.database, window, cx)).flex_1())
                    .child(self.database_picker(cx)),
                cx,
            )
            .child(form::hint(t(cx, database_hint), cx)),
        )
        .children(all_databases)
        .child(form::row(
            form::group(
                t(cx, "connection.username"),
                labelled("conn-username", form::input(&f.username, window, cx)),
                cx,
            ),
            form::group(
                t(cx, "connection.password"),
                labelled("conn-password", form::input(&f.password, window, cx).mask_toggle()),
                cx,
            ),
        ))
        .child(form::row(
            form::group(t(cx, "connection.sslMode"), ssl_select, cx),
            form::group(t(cx, schema_label), form::input(&f.schema, window, cx), cx)
                .when_some(driver_copy.schema_hint, |el, hint| el.child(form::hint(t(cx, hint), cx))),
        ))
        .child(self.ssh_section(window, cx))
    }

    fn footer(&self, cx: &mut Context<Self>) -> Div {
        let location = self.driver.capabilities().location;
        let url_buttons = h_flex()
            .flex_1()
            .gap(rems(0.615))
            .child(
                Button::new("conn-paste-url")
                    .large_with_icon(Lucide::ClipboardPaste, t(cx, "connection.pasteUrlLabel"))
                    .tooltip(t(cx, "connection.pasteUrl"))
                    .debug_selector(|| "conn-paste-url".into())
                    .on_click(cx.listener(|form, _, window, cx| form.paste_url(window, cx))),
            )
            .when(location != Location::Url, |el| {
                el.child(
                    form::icon_button("conn-copy-url", Icon::new(Lucide::Copy), t(cx, "connection.copyUrl"))
                        .debug_selector(|| "conn-copy-url".into())
                        .disabled(connection_url(&self.config(cx)).is_none())
                        .on_click(cx.listener(|form, _, _, cx| form.copy_url(cx))),
                )
            });
        let (testing, busy) = (self.testing, self.busy());
        modal::footer(cx)
            .child(url_buttons)
            .child(
                Button::new("connection-cancel")
                    .large()
                    .label(t(cx, "common.cancel"))
                    .disabled(self.saving)
                    .on_click(|_, window, cx| window.close_dialog(cx)),
            )
            .child(
                Button::new("connection-test")
                    .debug_selector(|| "connection-test".into())
                    .map(|button| match testing {
                        true => {
                            button.large_with_spinner(t(cx, "common.test")).accessibility_label(t(cx, "common.testing"))
                        }
                        false => button.large().label(t(cx, "common.test")),
                    })
                    .disabled(busy)
                    .on_click(cx.listener(|form, _, window, cx| form.test(window, cx))),
            )
            .child(
                Button::new("connection-save")
                    .large()
                    .debug_selector(|| "connection-save".into())
                    .primary()
                    .label(t(cx, "common.save"))
                    .disabled(busy)
                    .on_click(cx.listener(|form, _, window, cx| form.save(window, cx))),
            )
    }

    fn ssl_select(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let ssl = self
            .driver
            .capabilities()
            .tls_modes
            .iter()
            .map(|mode| (mode.to_string().into(), t(cx, ssl_label(mode)), None))
            .collect();
        self.select(
            "conn-ssl",
            self.ssl_mode.clone().into(),
            ssl,
            |form, value, window, cx| {
                form.set_ssl_mode(value.to_string(), window, cx);
                cx.notify();
            },
            window,
            cx,
        )
    }

    fn ssh_section(&self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let f = &self.fields;
        let enabled = self.toggle(
            "conn-ssh",
            self.ssh_enabled,
            "connection.sshTunnel",
            "connection.sshTunnelHint",
            |form| form.ssh_enabled = !form.ssh_enabled,
            cx,
        );
        let mut section = form::section(cx).child(enabled);
        if !self.ssh_enabled {
            return section.into_any_element();
        }
        let auth = vec![
            ("key".into(), t(cx, "connection.sshAuthKey"), None),
            ("password".into(), t(cx, "connection.sshAuthPassword"), None),
            ("agent".into(), t(cx, "connection.sshAuthAgent"), None),
        ];
        let auth_select = self.select(
            "conn-ssh-auth",
            self.ssh_auth.clone().into(),
            auth,
            |form, value, _, cx| {
                form.ssh_auth = value.to_string();
                cx.notify();
            },
            window,
            cx,
        );
        section = section
            .child(form::row(
                form::group(t(cx, "connection.sshHost"), form::input(&f.ssh_host, window, cx), cx),
                form::group(t(cx, "connection.sshPort"), form::input(&f.ssh_port, window, cx), cx),
            ))
            .child(form::row(
                form::group(t(cx, "connection.sshUsername"), form::input(&f.ssh_username, window, cx), cx),
                form::group(t(cx, "connection.sshAuth"), auth_select, cx),
            ));
        section = match self.ssh_auth.as_str() {
            "password" => section.child(form::group(
                t(cx, "connection.sshPassword"),
                form::input(&f.ssh_password, window, cx).mask_toggle(),
                cx,
            )),
            "agent" => section.child(form::hint(t(cx, "connection.sshAuthAgentHint"), cx).mt_0()),
            _ => {
                let key_row = self.browse_row(&f.ssh_key_path, "browse-ssh-key", Browse::SshKey, window, cx);
                section.child(form::group(t(cx, "connection.sshKeyPath"), key_row, cx)).child(form::group(
                    t(cx, "connection.sshPassphrase"),
                    form::input(&f.ssh_passphrase, window, cx).mask_toggle(),
                    cx,
                ))
            }
        };
        section = section.child(self.toggle(
            "conn-ssh-ignore-host-key",
            self.ignore_host_key,
            "connection.sshIgnoreHostKey",
            "connection.sshIgnoreHostKeyHint",
            |form| form.ignore_host_key = !form.ignore_host_key,
            cx,
        ));
        if !self.ignore_host_key {
            let known_hosts_row =
                self.browse_row(&f.ssh_known_hosts, "browse-known-hosts", Browse::KnownHosts, window, cx);
            let hint = t_with(cx, "connection.sshKnownHostsHint", &[("path", &path_defaults().ssh_known_hosts)]);
            section = section
                .child(form::group(t(cx, "connection.sshKnownHosts"), known_hosts_row, cx).child(form::hint(hint, cx)));
        }
        section.into_any_element()
    }

    fn mcp_section(&self, cx: &mut Context<Self>) -> AnyElement {
        let enabled =
            self.toggle("conn-mcp", self.mcp, "connection.mcp", "connection.mcpHint", |form| form.mcp = !form.mcp, cx);
        let section = form::section(cx).child(enabled);
        if !self.mcp {
            return section.into_any_element();
        }
        // Read-only connections never take changes.
        let changes = form::checkbox(
            "conn-mcp-changes",
            self.mcp_changes && !self.read_only,
            t(cx, "connection.mcpChanges"),
            self.read_only,
            cx,
        )
        .debug_selector(|| "conn-mcp-changes".into())
        .when(!self.read_only, |checkbox| {
            checkbox.on_click(cx.listener(|form, _, _, cx| {
                form.mcp_changes = !form.mcp_changes;
                cx.notify();
            }))
        });
        let copy = Button::new("conn-mcp-setup")
            .debug_selector(|| "conn-mcp-setup".into())
            .large_with_icon(Icon::new(Lucide::Copy), t(cx, "connection.copyMcpSetup"))
            .on_click(|_, _, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(barsql_app::mcp::setup_json()));
                toast::success(t(cx, "toast.copiedMcpSetup"), cx);
            });
        section
            .child(v_flex().child(changes).child(form::hint(t(cx, "connection.mcpChangesHint"), cx).pl(rems(2.))))
            .child(h_flex().child(copy))
            .into_any_element()
    }

    fn extensions_section(&self, window: &Window, cx: &mut Context<Self>) -> AnyElement {
        let enabled = self.toggle(
            "conn-extensions",
            self.extensions_enabled,
            "connection.extensions",
            "connection.extensionsHint",
            |form| {
                form.extensions_enabled = !form.extensions_enabled;
                form.failed_extension = None;
            },
            cx,
        );
        let section = form::section(cx).child(enabled);
        if !self.extensions_enabled {
            return section.into_any_element();
        }
        let rows: Vec<Div> =
            self.extensions.iter().enumerate().map(|(ix, row)| self.extension_row(ix, row, window, cx)).collect();
        let theme = cx.theme();
        let label = t(cx, "connection.extensionsAdd");
        // As wide as the rows' remove buttons, so it sits right under them at any zoom.
        let plus = h_flex()
            .debug_selector(|| "conn-extension-plus".into())
            .w(rems(form::TOOL_REM))
            .justify_center()
            // Down onto the text's baseline.
            .child(Icon::new(Lucide::Plus).size(ICON_XS).relative().top(rems(0.05)));
        let add = Button::new("conn-extension-add")
            .debug_selector(|| "conn-extension-add".into())
            .ghost()
            .large()
            .pl(rems(0.461))
            .pr_0()
            .accessibility_label(label.clone())
            .child(h_flex().child(label).child(plus))
            .on_click(cx.listener(|form, _, window, cx| form.add_extensions(window, cx)));
        let empty = div()
            .pl(rems(0.461))
            .text_size(TEXT_SM)
            .text_color(theme.muted_foreground)
            .child(t(cx, "connection.extensionsEmpty"));
        let listed = !rows.is_empty();
        section
            .child(
                v_flex()
                    .rounded(RADIUS)
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .overflow_hidden()
                    .children(rows)
                    .child(
                        h_flex()
                            .py(rems(0.308))
                            .pl(rems(0.308))
                            .pr(rems(0.385))
                            .map(|el| match listed {
                                true => el.justify_end().border_t_1().border_color(theme.border),
                                false => el.justify_between().child(empty),
                            })
                            .child(add),
                    ),
            )
            .into_any_element()
    }

    // The entry point's field stays closed, since few extensions need one.
    fn extension_row(&self, ix: usize, row: &Extension, window: &Window, cx: &mut Context<Self>) -> Div {
        let theme = cx.theme();
        let (border, danger, muted) = (theme.border, theme.danger, theme.muted_foreground);
        let (folder, name) = path_parts(&row.file.path);
        let failed = self.failed_extension.as_ref().filter(|(row, _)| *row == ix).map(|(_, reason)| reason.clone());
        let icon = match failed {
            Some(_) => Icon::new(Lucide::TriangleAlert).text_color(danger),
            None => Icon::new(Lucide::Puzzle).text_color(muted),
        };
        let entry_point = Self::value(&row.entry_point, cx);
        let named = !row.entry_point_open && !entry_point.trim().is_empty();
        let tip = SharedString::from(row.file.path.clone());
        // Builds of a library differ in the end of their name and of their folder, so a long one keeps it.
        let line = || div().min_w_0().overflow_hidden().whitespace_nowrap();
        let file = v_flex()
            .id(("conn-extension-file", ix))
            .flex_1()
            .min_w_0()
            .child(line().text_ellipsis_middle().text_size(TEXT_BASE).child(name.to_string()))
            .child(
                h_flex()
                    .gap(rems(0.231))
                    .text_size(TEXT_XS)
                    .text_color(muted)
                    .child(line().text_ellipsis_start().child(home_relative(folder)))
                    .when(named, |el| {
                        let name = format!("· {}", entry_point.trim());
                        el.child(line().flex_none().max_w(relative(0.6)).text_ellipsis_middle().child(name))
                    }),
            )
            .tooltip(move |window, cx| Tooltip::new(tip.clone()).build(window, cx));
        let button = |id: &'static str, icon: Lucide, tip: &str| {
            Button::new((id, ix))
                .debug_selector(move || format!("{id}-{ix}"))
                .ghost()
                .tool_icon(Icon::new(icon).text_color(muted), ICON_XS)
                .w(rems(form::TOOL_REM))
                .px_0()
                .tooltip(t(cx, tip))
        };
        let edit = button("conn-extension-edit", Lucide::Pencil, "connection.extensionsEntryPoint")
            .on_click(cx.listener(move |form, _, window, cx| form.toggle_entry_point(ix, window, cx)));
        let remove = button("conn-extension-remove", Lucide::X, "connection.extensionsRemove")
            .on_click(cx.listener(move |form, _, _, cx| form.remove_extension(ix, cx)));
        let error = failed.map(|reason| {
            div()
                .debug_selector(move || format!("conn-extension-error-{ix}"))
                .text_size(TEXT_XS)
                .text_color(danger)
                .child(reason)
        });
        let field = row.entry_point_open.then(|| {
            let hint = t(cx, "connection.extensionsEntryPointHint");
            h_flex()
                .debug_selector(move || format!("conn-extension-entry-point-{ix}"))
                .gap(rems(0.615))
                .child(
                    div()
                        .id(("conn-extension-entry-point-label", ix))
                        .flex_none()
                        .text_size(TEXT_XS)
                        .text_color(muted)
                        .child(t(cx, "connection.extensionsEntryPoint"))
                        .tooltip(move |window, cx| Tooltip::new(hint.clone()).build(window, cx)),
                )
                .child(form::input(&row.entry_point, window, cx).flex_1())
        });
        // Under the name.
        let below = || div().pl(rems(ICON_SM.0 + 0.615)).pr(rems(0.385));
        v_flex()
            .debug_selector(move || format!("conn-extension-{ix}"))
            .when(ix > 0, |el| el.border_t_1().border_color(border))
            .pl(rems(0.769))
            .pr(rems(0.385))
            .py(rems(0.538))
            .gap(rems(0.462))
            .child(
                h_flex()
                    .gap(rems(0.615))
                    .child(icon.size(ICON_SM).flex_none())
                    .child(file)
                    .child(h_flex().flex_none().gap(rems(0.154)).child(edit).child(remove)),
            )
            .children(error.map(|error| below().child(error)))
            .children(field.map(|field| below().child(field)))
    }

    fn toggle_entry_point(&mut self, row: usize, window: &mut Window, cx: &mut Context<Self>) {
        let Some(row) = self.extensions.get_mut(row) else { return };
        row.entry_point_open = !row.entry_point_open;
        if row.entry_point_open {
            row.entry_point.clone().update(cx, |state, cx| state.focus(window, cx));
        }
        cx.notify();
    }

    // Opens the entry point when that's what failed.
    fn mark_failed(&mut self, failed: Option<&ExtensionFailure>) {
        let row = failed.and_then(|failed| self.extensions.iter().position(|row| row.file.path.trim() == failed.path));
        self.failed_extension = failed.zip(row).map(|(failed, row)| (row, sentence(&failed.reason)));
        if let Some((failed, row)) = failed.zip(row)
            && failed.entry_point
        {
            self.extensions[row].entry_point_open = true;
        }
    }

    // A file already listed isn't added again.
    fn add_extensions(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let pick = file_dialogs::pick_extension_files(cx);
        cx.spawn_in(window, async move |this, cx| {
            let picked = pick.await;
            if picked.is_empty() {
                return;
            }
            let _ = this.update_in(cx, |this, window, cx| {
                for picked in picked {
                    let Some(path) = file_dialogs::path_text(&picked, cx) else { continue };
                    if this.extensions.iter().all(|row| row.file.path != path) {
                        let file = ExtensionFile { path, ..Default::default() };
                        this.extensions.push(Extension::new(file, window, cx));
                    }
                }
                this.failed_extension = None;
                cx.notify();
            });
        })
        .detach();
    }

    fn remove_extension(&mut self, row: usize, cx: &mut Context<Self>) {
        if row < self.extensions.len() {
            self.extensions.remove(row);
        }
        self.failed_extension = None;
        cx.notify();
    }
}

// The engine's reasons follow "can't load extension x:". Alone on a row, they start a sentence.
fn sentence(text: &str) -> SharedString {
    let mut chars = text.chars();
    match chars.next() {
        Some(first) => format!("{}{}", first.to_uppercase(), chars.as_str()).into(),
        None => SharedString::default(),
    }
}

fn home_relative(folder: &str) -> String {
    let home = dirs::home_dir().map(|home| home.display().to_string()).filter(|home| !home.is_empty());
    match home.and_then(|home| folder.strip_prefix(&home).map(str::to_string)) {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '\\']) => format!("~{rest}"),
        _ => folder.to_string(),
    }
}

// None or a config with an empty id is a new connection. Enter saves, as Save does.
pub fn open(
    config: Option<ConnectionConfig>,
    window: &mut Window,
    cx: &mut App,
    on_saved: impl Fn(ConnectionConfig, &mut Window, &mut App) + 'static,
) -> Entity<ConnectionForm> {
    let config = config.unwrap_or_else(new_connection);
    let editing = !config.id.is_empty();
    let on_saved: OnSaved = Rc::new(on_saved);
    let form = cx.new(|cx| ConnectionForm::new(config, on_saved, window, cx));
    #[cfg(any(all(test, feature = "e2e"), feature = "snapshot"))]
    cx.set_global(Opened(form.downgrade()));
    let handle = form.clone();
    let name = form.read(cx).fields.name.clone();
    window.open_dialog(cx, move |dialog, window, cx| {
        let title = t(cx, if editing { "connection.editTitle" } else { "connection.newTitle" });
        let entry = form.clone();
        // Closing mid-save would skip the sidebar and schema reloads that follow it.
        let saving = form.read(cx).saving;
        Modal::new("connection", title)
            .size(modal::Size::Rem(WIDTH))
            .closable(!saving)
            .build(dialog, form.clone(), window, cx)
            .keyboard(!saving)
            .overlay_closable(!saving)
            .on_ok(move |_, window, cx| {
                entry.update(cx, |form, cx| form.save(window, cx));
                false
            })
    });
    window.defer(cx, move |window, cx| name.update(cx, |state, cx| state.focus(window, cx)));
    handle
}

#[cfg(test)]
mod tests {
    use barsql_core::{ConnectionConfig, DriverType, ExtensionFailure, ExtensionFile, ExtensionsConfig};
    use gpui_kit::component::input::InputState;

    use super::{COLORS, ConnectionForm, DEFAULT_COLOR, Extension, Fields, new_connection, open, parse_port};
    use crate::file_dialogs::Stub;

    #[test]
    fn ports_parse_leading_digits_with_a_fallback() {
        assert_eq!(parse_port("5433", 5432), 5433);
        assert_eq!(parse_port(" 3307abc", 3306), 3307);
        assert_eq!(parse_port("", 5432), 5432);
        assert_eq!(parse_port("0", 22), 22);
        assert_eq!(parse_port("x1", 22), 22);
    }

    use std::cell::RefCell;
    use std::rc::Rc;

    use gpui_kit::component::{Root, WindowExt as _};
    use gpui_kit::test::TestWindowExt as _;
    use gpui_kit::{AppContext as _, ClipboardItem, Entity, TestAppContext, VisualTestContext};

    use crate::i18n::I18n;
    use crate::test_support::{Env, chord, settle};

    struct Blank;

    impl gpui_kit::Render for Blank {
        fn render(&mut self, _: &mut gpui_kit::Window, _: &mut gpui_kit::Context<Self>) -> impl gpui_kit::IntoElement {
            use gpui_kit::Styled as _;
            gpui_kit::div().size_full()
        }
    }

    fn window(cx: &mut TestAppContext) -> &mut VisualTestContext {
        let window = cx.add_window(|window, cx| Root::new(cx.new(|_| Blank), window, cx));
        VisualTestContext::from_window(window.into(), cx).into_mut()
    }

    fn open_form(
        config: Option<ConnectionConfig>,
        cx: &mut VisualTestContext,
    ) -> (Entity<ConnectionForm>, Rc<RefCell<Vec<ConnectionConfig>>>) {
        let saved = Rc::new(RefCell::new(Vec::new()));
        let sink = saved.clone();
        let form = cx.update(|window, cx| open(config, window, cx, move |config, _, _| sink.borrow_mut().push(config)));
        (form, saved)
    }

    fn fill(
        form: &Entity<ConnectionForm>,
        field: fn(&Fields) -> &Entity<InputState>,
        value: &str,
        cx: &mut VisualTestContext,
    ) {
        cx.update(|window, cx| {
            let state = field(&form.read(cx).fields).clone();
            ConnectionForm::set(&state, value, window, cx);
        });
    }

    fn error(form: &Entity<ConnectionForm>, cx: &mut VisualTestContext) -> Option<String> {
        cx.update(|_, cx| form.read(cx).error.clone().map(|e| e.to_string()))
    }

    #[gpui_kit::test]
    fn saving_validates_then_stores_the_trimmed_connection(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let cx = window(cx);
        let (form, saved) = open_form(None, cx);
        form.update_in(cx, |form, window, cx| form.save(window, cx));
        assert_eq!(error(&form, cx).as_deref(), Some("Connection name is required."));
        fill(&form, |f| &f.name, "Notes", cx);
        form.update_in(cx, |form, window, cx| form.save(window, cx));
        assert_eq!(error(&form, cx).as_deref(), Some("Database file is required."));

        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Postgres, window, cx));
        form.update_in(cx, |form, window, cx| form.save(window, cx));
        assert!(error(&form, cx).unwrap().starts_with("Database name is required"));
        fill(&form, |f| &f.database, "  forum  ", cx);
        fill(&form, |f| &f.host, " db.local ", cx);
        fill(&form, |f| &f.schema, "   ", cx);
        form.update_in(cx, |form, window, cx| form.save(window, cx));
        settle(cx, |_| !saved.borrow().is_empty());
        let stored = saved.borrow()[0].clone();
        assert_eq!((stored.database.as_str(), stored.host.as_str()), ("forum", "db.local"));
        assert_eq!((stored.schema.as_str(), stored.port, stored.username.as_str()), ("public", 5432, "postgres"));
        assert!(!stored.id.is_empty());
        assert!(env.bar.list_connections().iter().any(|c| c.id == stored.id && c.name == "Notes"));
    }

    #[gpui_kit::test]
    fn server_url_and_ssh_problems_are_translated(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        cx.update(|_, cx| cx.set_global(I18n::new("de")));
        let (form, saved) = open_form(None, cx);
        let save = |cx: &mut VisualTestContext| {
            form.update_in(cx, |form, window, cx| form.save(window, cx));
            error(&form, cx).unwrap_or_default()
        };
        fill(&form, |f| &f.name, "Prod", cx);
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Postgres, window, cx));
        fill(&form, |f| &f.database, "shop", cx);
        fill(&form, |f| &f.host, "  ", cx);
        assert_eq!(save(cx), "Host ist erforderlich.");
        fill(&form, |f| &f.host, "db.local", cx);
        fill(&form, |f| &f.username, "", cx);
        assert_eq!(save(cx), "Benutzername ist erforderlich.");
        fill(&form, |f| &f.username, "app", cx);
        form.update(cx, |form, _| form.ssh_enabled = true);
        assert_eq!(save(cx), "SSH-Host ist erforderlich.");
        form.update_in(cx, |form, window, cx| form.test(window, cx));
        let toasts = cx.update(|_, cx| crate::toast::messages(cx));
        assert!(toasts.iter().any(|(_, text)| text == "SSH-Host ist erforderlich."), "{toasts:?}");

        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Turso, window, cx));
        fill(&form, |f| &f.url, "ftp://db.local", cx);
        assert_eq!(save(cx), "Die Datenbank-URL muss mit libsql://, https://, http://, wss:// oder ws:// beginnen.");
        assert!(saved.borrow().is_empty());
    }

    fn paste(text: &str, cx: &mut VisualTestContext) {
        cx.update(|window, cx| {
            cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
            window.click("conn-paste-url", cx);
        });
    }

    fn driver(form: &Entity<ConnectionForm>, cx: &mut VisualTestContext) -> DriverType {
        form.read_with(cx, |form, _| form.driver.clone())
    }

    fn values(
        form: &Entity<ConnectionForm>,
        fields: &[fn(&Fields) -> &Entity<InputState>],
        cx: &mut VisualTestContext,
    ) -> Vec<String> {
        cx.update(|_, cx| fields.iter().map(|field| ConnectionForm::value(field(&form.read(cx).fields), cx)).collect())
    }

    #[gpui_kit::test]
    fn a_pasted_url_fills_the_form_and_the_form_copies_back_without_its_password(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, saved) = open_form(None, cx);
        let login: [fn(&Fields) -> &Entity<InputState>; 5] =
            [|f| &f.name, |f| &f.host, |f| &f.port, |f| &f.username, |f| &f.password];
        paste("mysql://app:s3cret@db.local:3307/shop?ssl-mode=REQUIRED", cx);
        assert_eq!(driver(&form, cx), DriverType::MySql);
        assert_eq!(values(&form, &login, cx), ["shop", "db.local", "3307", "app", "s3cret"]);
        assert_eq!(form.read_with(cx, |form, _| form.ssl_mode.clone()), "require");
        cx.update(|window, cx| window.click("conn-copy-url", cx));
        let copied = cx.update(|_, cx| cx.read_from_clipboard().and_then(|item| item.text()));
        assert_eq!(copied.as_deref(), Some("mysql://app@db.local:3307/shop?ssl-mode=REQUIRED"));
        paste("mysql://bob@db2.local/hr", cx);
        assert_eq!(
            values(&form, &login, cx),
            ["shop", "db2.local", "3306", "bob", ""],
            "nothing of the old login stays"
        );
        assert_eq!(form.read_with(cx, |form, _| form.ssl_mode.clone()), "disable", "nor its TLS");
        assert!(saved.borrow().is_empty());
    }

    #[gpui_kit::test]
    fn a_clipboard_without_a_url_fills_nothing_and_says_so(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, _) = open_form(None, cx);
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Postgres, window, cx));
        fill(&form, |f| &f.host, "db.local", cx);
        for text in ["", "not a url", "https://mydb-org.turso.io"] {
            paste(text, cx);
            assert_eq!(values(&form, &[|f| &f.host], cx), ["db.local"], "{text}");
        }
        assert_eq!(driver(&form, cx), DriverType::Postgres);
        let toasts = cx.update(|_, cx| crate::toast::messages(cx));
        let said = "The clipboard doesn't hold a connection URL or string BarSQL can read";
        assert!(toasts.iter().any(|(_, text)| text == said), "{toasts:?}");
        assert_eq!(error(&form, cx), None, "nothing inline");
    }

    #[gpui_kit::test]
    fn copy_waits_for_something_to_copy(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, _) = open_form(None, cx);
        let copy = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string("before".into()));
                window.click("conn-copy-url", cx);
                let disabled = window.find("conn-copy-url").disabled() == Some(true);
                (cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default(), disabled)
            })
        };
        assert_eq!(copy(cx), ("before".into(), true), "a SQLite form with no file yet");
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Postgres, window, cx));
        fill(&form, |f| &f.host, "", cx);
        assert_eq!(copy(cx), ("before".into(), true), "a server with no host");
        fill(&form, |f| &f.host, "db.local", cx);
        let (copied, disabled) = copy(cx);
        assert!(copied.starts_with("postgres://postgres@db.local:5432") && !disabled, "{copied}");
    }

    #[gpui_kit::test]
    fn a_running_test_says_so_to_screen_readers(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, _) = open_form(None, cx);
        let name = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                window.render_frame(cx);
                window.find("connection-test").label().map(str::to_string)
            })
        };
        assert_eq!(name(cx).as_deref(), Some("Test"));
        form.update(cx, |form, cx| {
            form.testing = true;
            cx.notify();
        });
        assert_eq!(name(cx).as_deref(), Some("Testing connection"));
    }

    #[gpui_kit::test]
    fn the_url_buttons_have_names_for_screen_readers(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        open_form(None, cx);
        cx.update(|window, cx| {
            window.render_frame(cx);
            for id in ["conn-paste-url", "conn-copy-url"] {
                assert!(window.find(id).label().is_some_and(|label| !label.is_empty()), "{id}");
            }
        });
    }

    #[gpui_kit::test]
    fn a_url_pasted_into_name_fills_the_form(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, _) = open_form(None, cx);
        let paste_into_name = |text: &str, cx: &mut VisualTestContext| {
            cx.update(|window, cx| {
                cx.write_to_clipboard(ClipboardItem::new_string(text.to_string()));
                let name = form.read(cx).fields.name.clone();
                name.update(cx, |state, cx| state.focus(window, cx));
            });
            cx.simulate_keystrokes(&format!("{} {}", chord("mod-a"), chord("mod-v")));
        };
        paste_into_name("postgres://app@db.local:5433/forum", cx);
        assert_eq!(driver(&form, cx), DriverType::Postgres);
        let login: [fn(&Fields) -> &Entity<InputState>; 4] = [|f| &f.name, |f| &f.host, |f| &f.port, |f| &f.username];
        assert_eq!(values(&form, &login, cx), ["forum", "db.local", "5433", "app"]);
        paste_into_name("Forum (prod)", cx);
        assert_eq!(values(&form, &[|f| &f.name, |f| &f.host], cx), ["Forum (prod)", "db.local"], "text stays text");
        paste_into_name("ftp://files.local", cx);
        assert_eq!(values(&form, &[|f| &f.name], cx), ["ftp://files.local"], "so does a URL BarSQL doesn't read");
        assert_eq!(driver(&form, cx), DriverType::Postgres);
        let toasts = cx.update(|_, cx| crate::toast::messages(cx));
        assert!(toasts.is_empty(), "{toasts:?}");
    }

    // German's labels are the longest, and its "Verbindung wird getestet" the longest of all.
    #[gpui_kit::test]
    fn the_footer_fits_in_german_while_a_test_runs(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        cx.update(|_, cx| cx.set_global(I18n::new("de")));
        let shop = ConnectionConfig {
            name: "Shop".into(),
            driver: DriverType::Postgres,
            host: "db.local".into(),
            database: "shop".into(),
            ..Default::default()
        };
        let (form, _) = open_form(Some(shop), cx);
        form.update(cx, |form, cx| {
            form.testing = true;
            cx.notify();
        });
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let mut bounds = |selector: &'static str| cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}"));
        let (paste, name) = (bounds("conn-paste-url"), bounds("conn-name"));
        let (save, close) = (bounds("connection-save"), bounds("modal-close"));
        assert!(paste.left() >= name.left() - gpui_kit::px(0.5), "{paste:?} vs {name:?}");
        assert!(save.right() <= close.right() + gpui_kit::px(0.5), "{save:?} vs {close:?}");
        assert_eq!(paste.size.height, save.size.height, "as tall as the buttons beside it");
        assert_eq!(paste.top(), save.top(), "on one row");
    }

    #[gpui_kit::test]
    fn turso_pastes_but_has_no_url_to_copy(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, _) = open_form(None, cx);
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Turso, window, cx));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("conn-copy-url").is_none());
        assert!(cx.debug_bounds("conn-paste-url").is_some());
        paste("libsql://mydb-org.turso.io?authToken=abc", cx);
        assert_eq!(values(&form, &[|f| &f.url, |f| &f.auth_token], cx), ["libsql://mydb-org.turso.io", "abc"]);
        paste("postgres://app@db9/x", cx);
        assert_eq!(driver(&form, cx), DriverType::Postgres, "a URL for another engine leaves Turso");
    }

    #[gpui_kit::test]
    fn a_pasted_url_follows_the_forms_own_rules(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, _) = open_form(None, cx);
        paste("sqlite:///Users/me/app.db", cx);
        assert_eq!(values(&form, &[|f| &f.name, |f| &f.file_path], cx), ["app.db", "/Users/me/app.db"]);
        paste("clickhouse://default:pw@ch.example.com/analytics?secure=true", cx);
        assert_eq!(values(&form, &[|f| &f.port], cx), ["8443"], "TLS takes its port");
        paste("clickhouse://default@ch2.example.com:8123/default", cx);
        assert_eq!(values(&form, &[|f| &f.port], cx), ["8123"]);
        assert_eq!(form.read_with(cx, |form, _| form.ssl_mode.clone()), "disable", "another server, TLS unsaid");
        cx.update(|window, cx| window.close_dialog(cx));
        let mysql = ConnectionConfig {
            name: "Shop".into(),
            driver: DriverType::MySql,
            host: "db.local".into(),
            username: "root".into(),
            database: "shop".into(),
            schema: "shop".into(),
            ..Default::default()
        };
        let (form, _) = open_form(Some(mysql), cx);
        paste("mysql://root@db.local/billing", cx);
        assert_eq!(values(&form, &[|f| &f.database, |f| &f.schema], cx), ["billing", "billing"]);
    }

    #[gpui_kit::test]
    fn a_paste_keeps_the_login_only_for_the_same_server(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let sales = ConnectionConfig {
            name: "Sales".into(),
            driver: DriverType::SqlServer,
            host: "SQLPROD01".into(),
            port: 14330,
            instance: "INST1".into(),
            username: "sa".into(),
            password: "pw".into(),
            ..Default::default()
        };
        let (form, _) = open_form(Some(sales), cx);
        paste(r"jdbc:sqlserver://sqlprod01\INST1;databaseName=Reports", cx);
        assert_eq!(
            values(&form, &[|f| &f.password, |f| &f.port], cx),
            ["pw", "14330"],
            "the same server in other case"
        );
        paste("sqlserver://sa@sqlprod01%5CINST2/master", cx);
        assert_eq!(values(&form, &[|f| &f.password, |f| &f.instance], cx), ["", "INST2"], "another instance");
    }

    #[gpui_kit::test]
    fn a_mysql_browse_database_defaults_to_the_connection_database(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, saved) = open_form(None, cx);
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::MySql, window, cx));
        let defaults = cx.update(|_, cx| {
            let f = &form.read(cx).fields;
            (
                ConnectionForm::value(&f.port, cx),
                ConnectionForm::value(&f.username, cx),
                ConnectionForm::value(&f.schema, cx),
            )
        });
        assert_eq!(defaults, ("3306".to_string(), "root".to_string(), String::new()));
        fill(&form, |f| &f.name, "Shop", cx);
        fill(&form, |f| &f.database, "shop", cx);
        form.update_in(cx, |form, window, cx| form.save(window, cx));
        settle(cx, |_| !saved.borrow().is_empty());
        assert_eq!(saved.borrow()[0].schema, "shop");
    }

    #[gpui_kit::test]
    fn editing_keeps_the_id_folder_and_unknown_fields(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let mut original = env.connection;
        original.folder_id = "f1".into();
        original.extra.insert("futureField".into(), serde_json::json!(true));
        let cx = window(cx);
        let (form, saved) = open_form(Some(original.clone()), cx);
        fill(&form, |f| &f.name, "Renamed", cx);
        form.update_in(cx, |form, window, cx| form.save(window, cx));
        settle(cx, |_| !saved.borrow().is_empty());
        let stored = saved.borrow()[0].clone();
        assert_eq!((stored.id, stored.folder_id, stored.name), (original.id, "f1".to_string(), "Renamed".to_string()));
        assert_eq!(stored.extra.get("futureField"), Some(&serde_json::json!(true)));
    }

    // At 11px and 17px on the 2x test screen, device-pixel rounding pushed a row's last swatch out of a 480px dialog.
    #[gpui_kit::test]
    fn the_colours_fit_in_two_rows_at_any_zoom(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        for zoom in [10., 11., 13., 17.] {
            cx.update(|window, cx| crate::theme::set_zoom(zoom, window, cx));
            open_form(None, cx);
            cx.run_until_parked();
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let tops: Vec<_> = COLORS
                .iter()
                .map(|color| cx.debug_bounds(Box::leak(format!("swatch-{color}").into_boxed_str())).map(|b| b.top()))
                .collect();
            assert!(tops.iter().all(Option::is_some), "every swatch is drawn at {zoom}px");
            assert!(tops[..15].iter().all(|top| *top == tops[0]), "the first 15 share a row at {zoom}px");
            assert!(
                tops[15..].iter().all(|top| *top == tops[15] && *top > tops[0]),
                "the rest fill one more at {zoom}px"
            );
            cx.update(gpui_kit::component::WindowExt::close_dialog);
            cx.run_until_parked();
        }
    }

    #[gpui_kit::test]
    fn a_picked_database_fills_the_field(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, _) = open_form(None, cx);
        let fields = |form: &Entity<ConnectionForm>, cx: &mut VisualTestContext| {
            cx.update(|_, cx| {
                let f = &form.read(cx).fields;
                (ConnectionForm::value(&f.database, cx), ConnectionForm::value(&f.schema, cx))
            })
        };
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::MySql, window, cx));
        form.update_in(cx, |form, window, cx| form.pick_database("shop", window, cx));
        assert_eq!(fields(&form, cx), ("shop".to_string(), "shop".to_string()));
        fill(&form, |f| &f.schema, "reports", cx);
        form.update_in(cx, |form, window, cx| form.pick_database("blog", window, cx));
        assert_eq!(fields(&form, cx), ("blog".to_string(), "reports".to_string()));
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Postgres, window, cx));
        form.update_in(cx, |form, window, cx| form.pick_database("forum", window, cx));
        assert_eq!(fields(&form, cx), ("forum".to_string(), "public".to_string()));
    }

    #[gpui_kit::test]
    fn the_database_list_is_kept_per_server(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, _) = open_form(None, cx);
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Postgres, window, cx));
        let key = |cx: &mut VisualTestContext| cx.update(|_, cx| form.read(cx).server_key(cx));
        let first = key(cx);
        fill(&form, |f| &f.name, "Renamed", cx);
        fill(&form, |f| &f.database, "other", cx);
        assert_eq!(key(cx), first);
        fill(&form, |f| &f.host, "db.example.com", cx);
        assert_ne!(key(cx), first);
    }

    fn extension_paths(form: &Entity<ConnectionForm>, cx: &mut VisualTestContext) -> Vec<String> {
        cx.update(|_, cx| form.read(cx).extensions.iter().map(|row| row.file.path.clone()).collect())
    }

    fn listed(path: &str) -> ExtensionFile {
        ExtensionFile { path: path.into(), ..Default::default() }
    }

    fn with_extensions(connection: ConnectionConfig, paths: &[&str]) -> ConnectionConfig {
        let files = paths.iter().map(|path| listed(path)).collect();
        ConnectionConfig { extensions: ExtensionsConfig { enabled: true, files, ..Default::default() }, ..connection }
    }

    fn click(selector: &'static str, cx: &mut VisualTestContext) {
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let at = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn")).center();
        cx.simulate_click(at, gpui_kit::Modifiers::none());
        cx.run_until_parked();
    }

    #[gpui_kit::test]
    fn picked_extensions_are_listed_removed_and_saved(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let cx = window(cx);
        let (form, saved) = open_form(Some(env.connection), cx);
        form.update(cx, |form, _| form.extensions_enabled = true);
        for path in ["/x/crsqlite.dylib", "/x/vec0.dylib", "/x/crsqlite.dylib"] {
            cx.update(|_, cx| cx.set_global(Stub(Some(path.into()))));
            form.update_in(cx, |form, window, cx| form.add_extensions(window, cx));
            cx.run_until_parked();
        }
        assert_eq!(extension_paths(&form, cx), ["/x/crsqlite.dylib", "/x/vec0.dylib"], "no file is listed twice");

        click("conn-extension-remove-0", cx);
        assert_eq!(extension_paths(&form, cx), ["/x/vec0.dylib"]);
        form.update_in(cx, |form, window, cx| form.save(window, cx));
        settle(cx, |_| !saved.borrow().is_empty());
        let stored = saved.borrow()[0].clone();
        assert_eq!(stored.active_extensions().collect::<Vec<_>>(), [&listed("/x/vec0.dylib")]);
    }

    #[gpui_kit::test]
    fn each_extension_keeps_its_own_entry_point(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let cx = window(cx);
        let config = with_extensions(env.connection, &["/x/libsqlitecompress.dylib", "/x/vec0.dylib"]);
        let (form, saved) = open_form(Some(config), cx);
        let placeholders: Vec<String> = cx.update(|_, cx| {
            let fields = form.read(cx).extensions.iter().map(|row| row.entry_point.read(cx).presentation());
            fields.map(|field| field.placeholder().to_string()).collect()
        });
        assert_eq!(placeholders, ["sqlite3_sqlitecompress_init", "sqlite3_vec_init"], "what an empty one stands for");

        click("conn-extension-edit-0", cx);
        cx.simulate_input("sqlite3_compress_init");
        click("conn-extension-edit-1", cx);
        cx.simulate_input("vec_start");
        cx.simulate_keystrokes("enter");
        settle(cx, |_| !saved.borrow().is_empty());
        let stored = saved.borrow()[0].clone();
        let entry_points: Vec<&str> = stored.active_extensions().map(|file| file.entry_point.as_str()).collect();
        assert_eq!(entry_points, ["sqlite3_compress_init", "vec_start"]);

        let (form, _) = open_form(Some(stored.clone()), cx);
        assert_eq!(form.read_with(cx, |form, cx| form.config(cx).extensions), stored.extensions, "shown again");
    }

    #[gpui_kit::test]
    fn the_dialog_keeps_its_keys_when_the_entry_point_goes(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let cx = window(cx);
        for button in ["conn-extension-edit-0", "conn-extension-remove-0"] {
            open_form(Some(with_extensions(env.connection.clone(), &["/x/crsqlite.dylib"])), cx);
            click("conn-extension-edit-0", cx);
            cx.simulate_input("crsql");
            click(button, cx);
            cx.update(|window, cx| window.draw(cx).clear(cx));
            assert!(cx.debug_bounds("conn-extension-entry-point-0").is_none(), "{button} closes it");
            cx.simulate_keystrokes("escape");
            assert!(!cx.update(|window, cx| window.has_active_dialog(cx)), "after {button}");
        }
    }

    #[gpui_kit::test]
    fn only_a_missing_entry_point_opens_the_field(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let cx = window(cx);
        let (form, _) = open_form(Some(with_extensions(env.connection, &["/x/a.dylib", "/x/b.dylib"])), cx);
        for (entry_point, open) in [(false, [false, false]), (true, [false, true])] {
            let failed = ExtensionFailure { path: "/x/b.dylib".into(), reason: "no".into(), entry_point };
            form.update(cx, |form, _| form.mark_failed(Some(&failed)));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            assert!(cx.debug_bounds("conn-extension-error-1").is_some());
            let fields = ["conn-extension-entry-point-0", "conn-extension-entry-point-1"];
            assert_eq!(fields.map(|field| cx.debug_bounds(field).is_some()), open, "entry point {entry_point}");
        }
    }

    #[gpui_kit::test]
    fn long_names_and_folders_leave_the_buttons_in_line(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let cx = window(cx);
        let long = format!("/{}libsqlitecompress-{}.dylib", "folder/".repeat(30), "3f9a8b7c".repeat(8));
        open_form(Some(with_extensions(env.connection, &["/x/a.dylib", "/x/b.dylib", &long])), cx);
        for zoom in [10., 13., 17.] {
            cx.update(|window, cx| crate::theme::set_zoom(zoom, window, cx));
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let mut bounds = |selector: &'static str| cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector}"));
            assert_eq!(bounds("conn-extension-1").size, bounds("conn-extension-2").size, "one line each at {zoom}px");
            for button in [
                ["conn-extension-edit-1", "conn-extension-edit-2"],
                ["conn-extension-remove-1", "conn-extension-remove-2"],
                ["conn-extension-remove-1", "conn-extension-plus"],
            ] {
                let [above, below] = button.map(&mut bounds);
                assert_eq!((above.left(), above.right()), (below.left(), below.right()), "{button:?} at {zoom}px");
            }
        }
    }

    #[cfg(unix)]
    #[gpui_kit::test]
    fn a_path_that_isnt_text_is_refused(cx: &mut TestAppContext) {
        use std::os::unix::ffi::OsStrExt;
        let env = Env::new(cx);
        let cx = window(cx);
        let (form, _) = open_form(Some(env.connection.clone()), cx);
        let path = std::path::PathBuf::from(std::ffi::OsStr::from_bytes(b"/x/\xffcrsqlite.dylib"));
        cx.update(|_, cx| cx.set_global(Stub(Some(path))));
        form.update_in(cx, |form, window, cx| form.add_extensions(window, cx));
        form.update_in(cx, |form, window, cx| form.browse(super::Browse::Sqlite, window, cx));
        cx.run_until_parked();
        assert!(extension_paths(&form, cx).is_empty());
        let file = cx.update(|_, cx| ConnectionForm::value(&form.read(cx).fields.file_path, cx));
        assert_eq!(file, env.connection.file_path, "the database file stays");
    }

    #[gpui_kit::test]
    fn a_test_that_cant_load_an_extension_marks_its_row(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let cx = window(cx);
        let config = with_extensions(env.connection, &["/nowhere/crsqlite.dylib", "/nowhere/vec0.dylib"]);
        let (form, _) = open_form(Some(config), cx);
        form.update_in(cx, |form, window, cx| form.test(window, cx));
        settle(cx, |cx| cx.update(|_, cx| !form.read(cx).testing));
        let failed = cx.update(|_, cx| form.read(cx).failed_extension.clone());
        assert_eq!(failed, Some((0, "File not found".into())));
        cx.update(|window, cx| window.draw(cx).clear(cx));
        let shown = ["conn-extension-error-0", "conn-extension-error-1", "conn-extension-entry-point-0"];
        assert_eq!(shown.map(|part| cx.debug_bounds(part).is_some()), [true, false, false]);
        let toasts = cx.update(|_, cx| crate::toast::messages(cx));
        assert!(
            toasts.iter().any(|(_, text)| text == "can't load extension crsqlite.dylib: file not found"),
            "{toasts:?}"
        );

        click("conn-extension-remove-0", cx);
        assert_eq!(cx.update(|_, cx| form.read(cx).failed_extension.clone()), None, "the mark goes with the row");
    }

    #[gpui_kit::test]
    fn a_save_that_reconnects_drops_the_cached_schema(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let id = env.connection.id.clone();
        let cx = window(cx);
        let loaded = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| crate::schema::get(cx, &id).is_some_and(|entry| entry.schemas().is_some()))
        };
        type Change = fn(&mut ConnectionForm, &mut gpui_kit::Window, &mut gpui_kit::Context<ConnectionForm>);
        let edit = |change: Change, cx: &mut VisualTestContext| {
            let stored = env.bar.list_connections().into_iter().find(|c| c.id == id).unwrap();
            let (form, saved) = open_form(Some(stored), cx);
            form.update_in(cx, |form, window, cx| {
                change(form, window, cx);
                form.save(window, cx);
            });
            settle(cx, |_| !saved.borrow().is_empty());
        };
        // Env's connection skipped the dialog, whose first save fills in its defaults.
        edit(|_, _, _| {}, cx);
        cx.update(|_, cx| crate::schema::ensure_loaded(&id, DriverType::Sqlite, cx));
        settle(cx, |cx| loaded(cx));
        edit(|form, _, _| form.color = "#ef4444".into(), cx);
        assert!(loaded(cx), "a new colour keeps it");
        edit(
            |form, window, cx| {
                form.extensions_enabled = true;
                form.extensions.push(Extension::new(listed("/x/crsqlite.dylib"), window, cx));
            },
            cx,
        );
        assert!(!loaded(cx), "new extensions drop it");
    }

    #[gpui_kit::test]
    fn a_save_that_reconnects_loads_a_loaded_schema_again(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let id = env.connection.id.clone();
        let cx = window(cx);
        let loaded = |cx: &mut VisualTestContext| {
            cx.update(|_, cx| crate::schema::get(cx, &id).is_some_and(|entry| entry.schemas().is_some()))
        };
        let edit = |change: fn(&mut ConnectionForm), cx: &mut VisualTestContext| {
            let stored = env.bar.list_connections().into_iter().find(|c| c.id == id).unwrap();
            let (form, saved) = open_form(Some(stored), cx);
            form.update(cx, |form, _| change(form));
            form.update_in(cx, |form, window, cx| form.save(window, cx));
            settle(cx, |_| !saved.borrow().is_empty());
        };
        edit(|_| {}, cx);
        edit(|form| form.read_only = !form.read_only, cx);
        assert!(!env.bar.is_connected(&id) && !loaded(cx), "an unloaded connection stays closed");
        cx.update(|_, cx| crate::schema::ensure_loaded(&id, DriverType::Sqlite, cx));
        settle(cx, |cx| loaded(cx));
        edit(|form| form.read_only = !form.read_only, cx);
        settle(cx, |cx| loaded(cx));
        assert!(env.bar.is_connected(&id), "a loaded one connects again");
    }

    #[gpui_kit::test]
    fn only_sqlite_shows_extensions(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, _) = open_form(None, cx);
        let drawn = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.debug_bounds("conn-extensions").is_some()
        };
        assert!(drawn(cx));
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Postgres, window, cx));
        assert!(!drawn(cx));
    }

    #[gpui_kit::test]
    fn engines_with_databases_offer_to_show_them_all(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let server = ConnectionConfig {
            name: "Server".into(),
            driver: DriverType::Postgres,
            host: "127.0.0.1".into(),
            database: "forum".into(),
            username: "u".into(),
            ..Default::default()
        };
        let (form, saved) = open_form(Some(server), cx);
        let drawn = |cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            cx.debug_bounds("conn-all-databases")
        };
        let at = drawn(cx).expect("Postgres offers it").center();
        cx.simulate_click(at, gpui_kit::Modifiers::none());
        cx.run_until_parked();
        assert!(form.read_with(cx, |form, cx| form.config(cx).show_all_databases));
        form.update_in(cx, |form, window, cx| form.save(window, cx));
        settle(cx, |_| !saved.borrow().is_empty());
        assert!(saved.borrow()[0].show_all_databases);

        let (form, _) = open_form(None, cx);
        assert!(drawn(cx).is_none(), "a SQLite file has no other databases");
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Turso, window, cx));
        assert!(drawn(cx).is_none());
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::MySql, window, cx));
        assert!(drawn(cx).is_some());
    }

    #[gpui_kit::test]
    fn sharing_with_ai_assistants_offers_the_setup_and_is_saved(cx: &mut TestAppContext) {
        let env = Env::new(cx);
        let cx = window(cx);
        let (form, saved) = open_form(Some(env.connection), cx);
        let click = |selector: &'static str, cx: &mut VisualTestContext| {
            cx.update(|window, cx| window.draw(cx).clear(cx));
            let at = cx.debug_bounds(selector).unwrap_or_else(|| panic!("{selector} is not drawn")).center();
            cx.simulate_click(at, gpui_kit::Modifiers::none());
            cx.run_until_parked();
        };
        cx.update(|window, cx| window.draw(cx).clear(cx));
        assert!(cx.debug_bounds("conn-mcp-setup").is_none(), "the setup waits for sharing");
        click("conn-mcp", cx);
        click("conn-mcp-setup", cx);
        let copied = cx.read_from_clipboard().and_then(|item| item.text()).unwrap_or_default();
        assert!(copied.contains(r#""--mcp""#), "{copied}");
        let toasts = cx.update(|_, cx| crate::toast::messages(cx));
        assert!(toasts.iter().any(|(_, text)| text.starts_with("MCP setup copied")), "{toasts:?}");
        click("conn-mcp-changes", cx);
        form.update_in(cx, |form, window, cx| form.save(window, cx));
        settle(cx, |_| !saved.borrow().is_empty());
        let stored = saved.borrow()[0].clone();
        assert!(stored.mcp && stored.mcp_changes);

        let (form, saved) = open_form(Some(ConnectionConfig { read_only: true, ..stored }), cx);
        click("conn-mcp-changes", cx);
        assert!(form.read_with(cx, |form, cx| !form.config(cx).mcp_changes), "the box can't be ticked");
        form.update_in(cx, |form, window, cx| form.save(window, cx));
        settle(cx, |_| !saved.borrow().is_empty());
        assert!(!saved.borrow()[0].mcp_changes);
    }

    #[gpui_kit::test]
    fn fields_the_engine_hides_are_not_saved(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, saved) = open_form(None, cx);
        fill(&form, |f| &f.name, "Notes", cx);
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Postgres, window, cx));
        fill(&form, |f| &f.host, "db.prod", cx);
        fill(&form, |f| &f.database, "shop", cx);
        fill(&form, |f| &f.password, "secret", cx);
        fill(&form, |f| &f.ssh_password, "tunnel", cx);
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Turso, window, cx));
        fill(&form, |f| &f.auth_token, "token", cx);
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Sqlite, window, cx));
        fill(&form, |f| &f.file_path, "/tmp/notes.db", cx);
        form.update_in(cx, |form, window, cx| form.save(window, cx));
        settle(cx, |_| !saved.borrow().is_empty());
        let stored = saved.borrow()[0].clone();
        assert_eq!(stored.file_path, "/tmp/notes.db");
        let hidden = [&stored.host, &stored.database, &stored.username, &stored.password, &stored.auth_token];
        assert!(hidden.iter().all(|value| value.is_empty()), "{stored:?}");
        assert_eq!(stored.ssh, barsql_core::SshConfig::default());

        let (form, saved) = open_form(None, cx);
        fill(&form, |f| &f.name, "Edge", cx);
        fill(&form, |f| &f.file_path, "/tmp/edge.db", cx);
        form.update(cx, |form, _| form.extensions_enabled = true);
        form.update_in(cx, |form, window, cx| form.set_driver(DriverType::Turso, window, cx));
        fill(&form, |f| &f.url, "libsql://edge.turso.io", cx);
        fill(&form, |f| &f.auth_token, "token", cx);
        form.update_in(cx, |form, window, cx| form.save(window, cx));
        settle(cx, |_| !saved.borrow().is_empty());
        let stored = saved.borrow()[0].clone();
        assert_eq!((stored.url.as_str(), stored.auth_token.as_str()), ("libsql://edge.turso.io", "token"));
        assert!(stored.file_path.is_empty() && stored.host.is_empty() && !stored.extensions.enabled, "{stored:?}");
    }

    #[gpui_kit::test]
    fn a_save_in_flight_keeps_the_dialog_open(cx: &mut TestAppContext) {
        let _env = Env::new(cx);
        let cx = window(cx);
        let (form, _) = open_form(None, cx);
        let set_saving = |saving: bool, cx: &mut VisualTestContext| {
            form.update(cx, |form, cx| {
                form.saving = saving;
                cx.notify();
            });
            cx.update(|window, cx| window.draw(cx).clear(cx));
        };
        set_saving(true, cx);
        assert!(cx.debug_bounds("modal-close").is_none(), "no close button");
        cx.simulate_keystrokes("escape");
        assert!(cx.update(|window, cx| window.has_active_dialog(cx)), "Escape waits for the save");
        set_saving(false, cx);
        cx.simulate_keystrokes("escape");
        assert!(!cx.update(|window, cx| window.has_active_dialog(cx)));
    }

    #[test]
    fn a_new_connection_starts_with_the_defaults() {
        let fresh = new_connection();
        assert_eq!((fresh.driver, fresh.color.as_str(), fresh.port), (DriverType::Sqlite, DEFAULT_COLOR, 5432));
        assert_eq!(
            (fresh.host.as_str(), fresh.username.as_str(), fresh.schema.as_str()),
            ("localhost", "postgres", "public")
        );
        assert_eq!(COLORS.len(), 30);
    }
}
